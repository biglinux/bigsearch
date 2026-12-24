#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "text extraction is the one place the daemon runs other programs: \
              pdftotext (and, for big-docinfo, pdfinfo) for PDF, antiword for Word 97-2003, \
              under a CPU-time limit and a wall-clock backstop, with RLIMIT_CPU and RLIMIT_AS \
              set in pre_exec and stdout read through a hard cap (see run_capped)"
)]

use std::io::Read;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// Extract PDF text with `pdftotext -q -- <path> -`, no shell. Stdout is read
/// with a hard cap, never buffered whole, so a pathological text layer cannot
/// spike memory. `BIG_SEARCH_PDF_MAX_MB` optionally skips large inputs.
pub(crate) fn read_pdf(path: &Path) -> Option<String> {
    let cap = crate::extract::max_extract_bytes();
    let bytes = pdftotext_capped(path, cap, &[])?;
    text_layer(crate::extract::lossy_utf8(bytes), cap)
}

/// Pages read to describe a PDF. Its title, kind and date are in its opening,
/// where ten pages answer as well as the whole text and a long book costs no
/// more than a short one; past them, a signature on its last pages ("Goiânia,
/// 06 de janeiro de 2026") can carry the date.
const DESCRIBED_PAGES: u32 = 10;
const CLOSING_PAGES: u32 = 2;

/// The opening pages of a PDF, as [`read_pdf`] reads the whole, plus the title
/// it declares in its metadata, from the same `pdftotext` run: `-htmlmeta` puts
/// the metadata in an HTML head (escaped) and the text, unchanged, in a `<pre>`.
pub(crate) fn read_pdf_titled(path: &Path) -> Option<(String, Option<String>)> {
    let cap = crate::extract::max_extract_bytes();
    let opening = DESCRIBED_PAGES.to_string();
    let bytes = pdftotext_capped(path, cap, &["-htmlmeta", "-l", &opening])?;
    let html = String::from_utf8_lossy(&bytes);
    let (title, body) = split_html_meta(&html);
    let mut text = body.to_owned();
    // pdftotext ends every page with a form feed: as many as the pages read
    // means there may be more, and only then is the page count worth a process.
    let read = u32::try_from(text.matches('\u{000C}').count()).unwrap_or(u32::MAX);
    if read >= DESCRIBED_PAGES
        && let Some(pages) = page_count(path)
        && pages > DESCRIBED_PAGES
    {
        let first = (pages - CLOSING_PAGES + 1)
            .max(DESCRIBED_PAGES + 1)
            .to_string();
        let last = pages.to_string();
        if let Some(closing) = pdftotext_capped(path, cap, &["-f", &first, "-l", &last]) {
            text.push_str(&String::from_utf8_lossy(&closing));
        }
    }
    Some((text_layer(text, cap)?, title))
}

/// The number of pages `pdfinfo` reports.
fn page_count(path: &Path) -> Option<u32> {
    let report = run_capped("pdfinfo", path, 64 * 1024, &[])?;
    String::from_utf8_lossy(&report)
        .lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|n| n.trim().parse().ok())
}

/// Page 1 as `pdftotext -bbox-layout` lays it out: XHTML with a box for every
/// line and word, from which `prominent` reads type sizes. Capped like the text.
pub(crate) fn read_pdf_first_page_layout(path: &Path) -> Option<Vec<u8>> {
    let cap = crate::extract::max_extract_bytes();
    pdftotext_capped(path, cap, &["-f", "1", "-l", "1", "-bbox-layout"])
}

/// The metadata title and the text of `pdftotext -htmlmeta` output.
fn split_html_meta(html: &str) -> (Option<String>, &str) {
    let title = html
        .split_once("<title>")
        .and_then(|(_, rest)| rest.split_once("</title>"))
        .map(|(title, _)| unescape_html(title.trim()))
        .filter(|title| !title.is_empty());
    // The text may itself contain "</pre>": the block ends at the last one, or
    // at the end of the output when the cap cut it short.
    let body = html.split_once("<pre>\n").map_or("", |(_, rest)| {
        rest.rfind("</pre>").map_or(rest, |end| &rest[..end])
    });
    (title, body)
}

/// The five entities `pdftotext -htmlmeta` writes in metadata values.
fn unescape_html(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The text of a PDF, cut to the cap, or `None` when it has none (a scanned page).
fn text_layer(mut text: String, cap: usize) -> Option<String> {
    crate::extract::truncate_to_char_boundary(&mut text, cap);
    if text.trim().is_empty() {
        None // scanned / image-only PDF (no text layer) → name-only, opt-in OCR later
    } else {
        Some(text)
    }
}

fn pdftotext_capped(path: &Path, max_bytes: usize, options: &[&str]) -> Option<Vec<u8>> {
    if exceeds_pdf_input_cap(path) {
        return None;
    }
    run_capped("pdftotext", path, max_bytes, options)
}

/// The text of a Word 97-2003 document: `antiword -m UTF-8.txt -w 0 -- <path>`,
/// a paragraph per line. Same deadline, memory limit and cap as `pdftotext`.
pub(crate) fn read_word(path: &Path) -> Option<String> {
    let cap = crate::extract::max_extract_bytes();
    let bytes = run_capped("antiword", path, cap, &["-m", "UTF-8.txt", "-w", "0"])?;
    text_layer(crate::extract::lossy_utf8(bytes), cap)
}

/// Runs `program` (`pdftotext` to stdout, `pdfinfo` or `antiword`) on
/// `path` with a deadline, an address-space limit and capped output.
fn run_capped(
    program: &'static str,
    path: &Path,
    max_bytes: usize,
    options: &[&str],
) -> Option<Vec<u8>> {
    let (mut child, watchdog) = spawn_with_deadline(program, path, options)?;

    // Returning early here must still reap: `Child`'s drop does not wait, so a
    // bare `?` would leave a zombie (and the watchdog thread alive) until the
    // daemon exits, one per unreadable file.
    let Some(mut stdout) = child.stdout.take() else {
        kill_child_tree(&mut child);
        let _ = child.wait();
        if let Some(watchdog) = watchdog {
            watchdog.reap();
        }
        return None;
    };
    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
    if stdout
        .by_ref()
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        kill_child_tree(&mut child);
        let _ = child.wait();
        if let Some(watchdog) = watchdog {
            watchdog.reap();
        }
        return None;
    }

    let was_truncated = bytes.len() > max_bytes;
    if was_truncated {
        bytes.truncate(max_bytes);
        kill_child_tree(&mut child);
    }
    drop(stdout);

    let status = match child.wait() {
        Ok(status) => status,
        Err(_) => {
            if let Some(watchdog) = watchdog {
                watchdog.reap();
            }
            return None;
        }
    };
    if let Some(watchdog) = watchdog {
        watchdog.reap();
    }
    if !was_truncated && !status.success() && bytes.is_empty() {
        return None;
    }
    Some(bytes)
}

/// Spawns `program` with a wall-clock deadline: a pidfd watchdog, or `timeout(1)`.
fn spawn_with_deadline(
    program: &'static str,
    path: &Path,
    options: &[&str],
) -> Option<(Child, Option<SubprocessDeadline>)> {
    // Prefer one direct extractor process guarded by a pidfd. The capability
    // probe is not sufficient by itself: pidfd_open or watcher-thread creation
    // can still fail for this specific child under fd/thread pressure. In that
    // case, kill and reap the unguarded child before respawning through
    // timeout(1), so every successful spawn has a wall-clock deadline.
    let use_watchdog = pidfd_supported();
    let mut child = spawn_capped(program, path, !use_watchdog, options)?;
    let watchdog = if use_watchdog {
        match SubprocessDeadline::arm(&child, Duration::from_secs(wall_deadline_secs())) {
            Some(watchdog) => Some(watchdog),
            None => {
                kill_child_tree(&mut child);
                let _ = child.wait();
                child = spawn_capped(program, path, true, options)?;
                None
            }
        }
    } else {
        None
    };
    Some((child, watchdog))
}

/// `program` and `options` are fixed strings from this file, never caller input;
/// `path` follows `--`, so a file named "-f" stays a file.
fn spawn_capped(
    program: &'static str,
    path: &Path,
    use_timeout_wrapper: bool,
    options: &[&str],
) -> Option<Child> {
    let mut command = if use_timeout_wrapper {
        let mut wrapped = Command::new("timeout");
        wrapped.arg(wall_deadline_secs().to_string()).arg(program);
        wrapped
    } else {
        Command::new(program)
    };
    let to_stdout = program == "pdftotext";
    if to_stdout {
        command.arg("-q");
    }
    command.args(options).arg("--").arg(path);
    if to_stdout {
        command.arg("-");
    }
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    #[cfg(unix)]
    {
        command.process_group(0);
        let address_space_cap = crate::settings::pdf_memory_limit_bytes();
        let cpu_seconds = cpu_limit_secs();
        // SAFETY: pre_exec runs post-fork/pre-exec in the child. setrlimit is
        // async-signal-safe, and a failed limit setup is propagated so an
        // arbitrary file is never parsed without the promised caps.
        unsafe {
            command.pre_exec(move || {
                let memory = libc::rlimit {
                    rlim_cur: address_space_cap,
                    rlim_max: address_space_cap,
                };
                // SIGXCPU at the limit, SIGKILL a second later if it is caught.
                let cpu = libc::rlimit {
                    rlim_cur: cpu_seconds,
                    rlim_max: cpu_seconds + 1,
                };
                if libc::setrlimit(libc::RLIMIT_AS, &memory) != 0
                    || libc::setrlimit(libc::RLIMIT_CPU, &cpu) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    command.spawn().ok()
}

/// Wall-clock deadline for one extraction subprocess, enforced through a pidfd:
/// a watcher thread polls the pidfd and SIGKILLs on expiry, unless the child
/// ran or waited for a CPU meanwhile: one kept waiting on a busy machine is left to
/// `RLIMIT_CPU`. The pidfd is a stable handle to that exact process: the
/// liveness wait cannot race a recycled PID, and the poll wakes as soon as the
/// child exits. On expiry the whole process group is killed, as
/// `timeout(1)` does: helpers the extractor forked die with it.
struct SubprocessDeadline {
    watcher: std::thread::JoinHandle<()>,
}

impl SubprocessDeadline {
    fn arm(child: &Child, timeout: Duration) -> Option<Self> {
        let child_pid = child.id() as libc::pid_t;
        // SAFETY: pidfd_open on the live child PID we just spawned and still own.
        let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, child_pid, 0u32) };
        if pidfd < 0 {
            return None;
        }
        let pidfd = pidfd as libc::c_int;
        let watcher = match std::thread::Builder::new()
            .name("big-search-pdf-deadline".to_owned())
            .spawn(move || watch_deadline(pidfd, child_pid, timeout))
        {
            Ok(watcher) => watcher,
            Err(error) => {
                // SAFETY: no watcher thread was created, so this scope still
                // owns the pidfd and must close it exactly once.
                unsafe {
                    libc::close(pidfd);
                }
                log::warn!("could not arm PDF deadline watchdog: {error}");
                return None;
            }
        };
        Some(Self { watcher })
    }

    /// Join the watcher (returns promptly: the pidfd polls readable once the
    /// child has exited, even after it was reaped).
    fn reap(self) {
        let _ = self.watcher.join();
    }
}

/// How far a process has come, as the kernel counts it. Its first thread alone,
/// all an extractor has.
struct Progress {
    /// The time it has run plus the time it has waited for a CPU.
    scheduled: Duration,
    /// Bytes asked of files and pipes, and those a disk gave, mapped files
    /// included: they grow while a slow disk keeps it waiting.
    bytes_read: u64,
    /// Whether it wants a CPU at this moment.
    wants_cpu: bool,
}

/// `None` once the process is gone.
fn progress(pid: libc::pid_t) -> Option<Progress> {
    let stats = std::fs::read_to_string(format!("/proc/{pid}/schedstat")).ok()?;
    let nanoseconds = stats
        .split_whitespace()
        .take(2)
        .map(|field| field.parse::<u64>().ok())
        .sum::<Option<u64>>()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The state follows the name, which may itself hold a parenthesis.
    let (_, after_name) = stat.rsplit_once(") ")?;
    // Unreadable for a process that gave up its credentials: it counts as none.
    let io = std::fs::read_to_string(format!("/proc/{pid}/io")).unwrap_or_default();
    let bytes_read = io
        .lines()
        .filter_map(|line| {
            line.strip_prefix("rchar: ")
                .or_else(|| line.strip_prefix("read_bytes: "))
        })
        .filter_map(|bytes| bytes.parse::<u64>().ok())
        .sum();
    Some(Progress {
        scheduled: Duration::from_nanos(nanoseconds),
        bytes_read,
        wants_cpu: after_name.starts_with('R'),
    })
}

/// Whether the process of `pidfd` has exited, asked without waiting.
fn has_exited(pidfd: libc::c_int) -> bool {
    let mut fds = libc::pollfd {
        fd: pidfd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll on one valid pidfd; the buffer outlives the call.
    unsafe { libc::poll(&mut fds, 1, 0) > 0 }
}

/// The watchdog thread body: SIGKILL the child's process group when a `timeout`
/// passes in which it neither ran nor waited for a CPU for a hundredth of that
/// and read nothing, then close the pidfd it owns. Starting reads the program, so
/// one that hangs from then on ends at the second. One that runs, however slowly,
/// ends at `RLIMIT_CPU`.
fn watch_deadline(pidfd: libc::c_int, child_pid: libc::pid_t, timeout: Duration) {
    let mut deadline = std::time::Instant::now() + timeout;
    let (mut scheduled_before, mut read_before) = (Duration::ZERO, 0);
    loop {
        let remaining_ms = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as libc::c_int;
        let mut fds = libc::pollfd {
            fd: pidfd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll on one valid pidfd; the buffer outlives the call.
        let rc = unsafe { libc::poll(&mut fds, 1, remaining_ms) };
        if rc == 0 {
            if let Some(now) = progress(child_pid)
                && (now.wants_cpu
                    || now.scheduled.saturating_sub(scheduled_before) >= timeout / 100
                    || now.bytes_read > read_before)
            {
                scheduled_before = now.scheduled;
                read_before = now.bytes_read;
                deadline = std::time::Instant::now() + timeout;
                continue;
            }
            if has_exited(pidfd) {
                break;
            }
            log::warn!("stopped a document extractor hung for {timeout:?}");
            // SAFETY: plain integers. The child was alive an instant ago, and
            // its pid, also its group's, is handed out again only after every
            // other pid; the pidfd names exactly that process.
            unsafe {
                libc::kill(-child_pid, libc::SIGKILL);
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd,
                    libc::SIGKILL,
                    0usize,
                    0u32,
                );
            }
            break;
        }
        if rc > 0 {
            break; // child exited
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            log::warn!("PDF deadline watchdog poll failed: {error}");
            // Fail closed: if the deadline mechanism itself becomes
            // unusable, terminate the exact child and its helpers.
            // SAFETY: as in the timeout branch above.
            unsafe {
                libc::kill(-child_pid, libc::SIGKILL);
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd,
                    libc::SIGKILL,
                    0usize,
                    0u32,
                );
            }
            break;
        }
    }
    // SAFETY: this thread owns the pidfd; closed exactly once.
    unsafe {
        libc::close(pidfd);
    }
}

/// Whether this kernel supports pidfds (Linux ≥ 5.3), probed once.
fn pidfd_supported() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        // SAFETY: probing pidfd_open on our own PID; the fd is closed at once.
        let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0u32) };
        if pidfd < 0 {
            return false;
        }
        // SAFETY: closing the probe fd we just opened.
        unsafe {
            libc::close(pidfd as libc::c_int);
        }
        true
    })
}

fn kill_child_tree(child: &mut Child) {
    #[cfg(unix)]
    // SAFETY: kill(2) takes plain integers; the child was spawned with
    // `process_group(0)`, so its pid is its own group and nothing else's.
    unsafe {
        let child_signal_group = child.id() as libc::pid_t;
        let _ = libc::kill(-child_signal_group, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
}

fn exceeds_pdf_input_cap(path: &Path) -> bool {
    let cap = crate::settings::pdf_max_input_bytes();
    cap > 0
        && std::fs::metadata(path)
            .map(|m| m.len() > cap)
            .unwrap_or(false)
}

/// CPU time an extractor may use: the configured seconds of work, scaled by
/// the clock the indexer is held to ([`crate::throttle::INDEXER_UTIL_MAX`]),
/// so the setting buys the same work as when it was a wall-clock limit.
///
/// The work is bounded by CPU time rather than wall-clock time because the
/// indexer runs at idle priority: on a busy machine a PDF waits its turn, and a
/// wall-clock limit would kill it there and record the file as having no text.
fn cpu_limit_secs() -> u64 {
    crate::settings::pdf_timeout_secs().saturating_mul(1024)
        / u64::from(crate::throttle::INDEXER_UTIL_MAX)
}

/// Wall-clock time after which an extractor that hangs without using CPU (a
/// stalled network mount) is stopped.
fn wall_deadline_secs() -> u64 {
    cpu_limit_secs().saturating_mul(3)
}

/// Full PDF text split into pages by the form-feed pdftotext emits per page.
/// Hand each page's text to `on_page`, one page at a time.
///
/// `pdftotext` separates pages with a form feed, so the pages are slices of the
/// one buffer it produced. Nothing is copied per page: a 3000-page document used
/// to become a `String` of the whole text and then a `String` per page on top of
/// it, for an answer that is a handful of page numbers.
pub(crate) fn for_each_pdf_page(path: &Path, on_page: &mut dyn FnMut(&str)) {
    let cap = crate::extract::max_extract_bytes();
    let Some(bytes) = pdftotext_capped(path, cap, &[]) else {
        return;
    };
    for page in String::from_utf8_lossy(&bytes).split('\u{000C}') {
        on_page(page);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Tests below change PATH and timeout variables, which every test in the
    /// crate shares: they hold the crate-wide lock.
    fn subprocess_env_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `PATH` with `bin` first, so its fake extractor wins.
    fn path_with(bin: &Path) -> String {
        std::env::var_os("PATH")
            .map(|path| format!("{}:{}", bin.display(), path.to_string_lossy()))
            .unwrap_or_else(|| bin.to_string_lossy().into_owned())
    }

    fn temporary_extract_dir(label: &str) -> crate::test_env::ScratchDir {
        crate::test_env::scratch_dir(&format!("lsearch-ex-{label}"))
    }

    fn temporary_executable_dir(label: &str) -> std::path::PathBuf {
        let base = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("lsearch-exec-{}-{label}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// What `read` gives for a PDF while `script` stands in for `pdftotext`,
    /// with a time setting of 1 s.
    fn with_fake_pdftotext<T>(label: &str, script: &str, read: impl Fn(&Path) -> T) -> T {
        let _env_guard = subprocess_env_guard();
        let dir = temporary_extract_dir(label);
        let bin = temporary_executable_dir(label);
        let fake_pdftotext = bin.join("pdftotext");
        std::fs::write(&fake_pdftotext, script).unwrap();
        std::fs::set_permissions(&fake_pdftotext, PermissionsExt::from_mode(0o755)).unwrap();
        let path = dir.join("document.pdf");
        std::fs::write(&path, b"%PDF fake").unwrap();
        let _path = crate::test_env::EnvVarGuard::set("PATH", &path_with(&bin));
        let _limit = crate::test_env::EnvVarGuard::set("BIG_SEARCH_PDF_TIMEOUT_SECS", "1");
        let answer = read(&path);
        let _ = std::fs::remove_dir_all(&bin);
        answer
    }

    /// The title is escaped in the HTML head; the text in `<pre>` is not.
    #[test]
    fn htmlmeta_splits_title_and_text() {
        let html = "<html><head>\n<title>Fish &amp; chips: &lt;a&gt; &quot;study&quot;</title>\n</head>\n<body>\n<pre>\nA & B </pre> C\n</pre>\n</body>\n</html>\n";
        let (title, body) = split_html_meta(html);
        assert_eq!(title.as_deref(), Some("Fish & chips: <a> \"study\""));
        assert_eq!(body, "A & B </pre> C\n");
        // No title, and output cut by the cap before the block closed.
        let (title, body) = split_html_meta("<head>\n<title></title>\n</head>\n<pre>\ncut sho");
        assert_eq!((title, body), (None, "cut sho"));
    }

    #[test]
    fn subprocess_stdout_capped_before_wait() {
        let _env_guard = subprocess_env_guard();
        let dir = temporary_extract_dir("pdfcap");
        let bin = temporary_executable_dir("pdfcap");
        let fake_pdftotext = bin.join("pdftotext");
        std::fs::write(
            &fake_pdftotext,
            "#!/bin/sh\ndd if=/dev/zero bs=1048576 count=2 2>/dev/null | tr '\\0' a\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&fake_pdftotext).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_pdftotext, permissions).unwrap();
        let path = dir.join("large-output.pdf");
        std::fs::write(&path, b"%PDF fake").unwrap();

        let _path = crate::test_env::EnvVarGuard::set("PATH", &path_with(&bin));
        let _limit = crate::test_env::EnvVarGuard::set("BIG_SEARCH_EXTRACT_MAX_MB", "1");

        let text = read_pdf(&path).unwrap();
        assert_eq!(text.len(), crate::extract::max_extract_bytes());
        assert!(text.bytes().all(|byte| byte == b'a'));

        let _ = std::fs::remove_dir_all(&bin);
    }

    /// A `.doc` is read by what it holds: OLE2 through `antiword` (argv checked by
    /// a fake one on PATH), RTF and PDF saved as `.doc` by their readers, text as
    /// text.
    #[test]
    fn doc_files_route_by_content() {
        let _env_guard = subprocess_env_guard();
        let dir = temporary_extract_dir("doc");
        let bin = temporary_executable_dir("doc");
        let fake_antiword = bin.join("antiword");
        std::fs::write(&fake_antiword, "#!/bin/sh\necho \"Relatório $*\"\n").unwrap();
        let mut permissions = std::fs::metadata(&fake_antiword).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_antiword, permissions).unwrap();
        let word = dir.join("-word.doc");
        let mut ole2 = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        ole2.resize(512, 0);
        std::fs::write(&word, ole2).unwrap();
        let rtf = dir.join("saved-as.doc");
        std::fs::write(
            &rtf,
            br"{\rtf1\ansi{\info{\title Ata}}Ata da reuni\'e3o\par}",
        )
        .unwrap();
        let other = dir.join("other.doc");
        std::fs::write(&other, b"PK\x03\x04\0\0 binary").unwrap();
        let pdf = dir.join("contract.doc");
        std::fs::write(&pdf, b"%PDF-1.4 source").unwrap();
        let named_text = dir.join("contract.txt");
        std::fs::write(&named_text, b"%PDF-1.4 source").unwrap();
        // What only looks like a PDF is still a text.
        let about_pdf = dir.join("header.txt");
        std::fs::write(&about_pdf, b"%PDF- opens every PDF").unwrap();
        let fake_pdftotext = bin.join("pdftotext");
        std::fs::write(
            &fake_pdftotext,
            "#!/bin/sh\ncase \"$*\" in *header.txt*) exit 1;; esac\necho 'Contrato'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_pdftotext, PermissionsExt::from_mode(0o755)).unwrap();
        let text = dir.join("README.DOC");
        std::fs::write(&text, b"Keymap notes\n").unwrap();

        let _path = crate::test_env::EnvVarGuard::set("PATH", &path_with(&bin));
        let word_text = crate::extract::content(&word);
        let rtf_described = crate::extract::described(&rtf);
        let other_text = crate::extract::content(&other);
        let plain_text = crate::extract::content(&text);
        let pdf_texts = [&pdf, &named_text].map(|path| crate::extract::content(path));
        let about_text = crate::extract::content(&about_pdf);

        assert_eq!(
            word_text.as_deref().map(str::trim_end),
            Some(format!("Relatório -m UTF-8.txt -w 0 -- {}", word.display()).as_str())
        );
        let rtf_described = rtf_described.expect("rtf text");
        assert!(rtf_described.text.contains("Ata da reunião"));
        assert_eq!(rtf_described.declared_title.as_deref(), Some("Ata"));
        assert!(other_text.is_none());
        assert_eq!(
            pdf_texts
                .each_ref()
                .map(|text| text.as_deref().map(str::trim)),
            [Some("Contrato"); 2]
        );
        assert_eq!(about_text.as_deref(), Some("%PDF- opens every PDF"));
        assert_eq!(plain_text.as_deref(), Some("Keymap notes\n"));
        let _ = std::fs::remove_dir_all(&bin);
    }

    /// Work is bounded by CPU time: an extractor that spins is stopped by
    /// RLIMIT_CPU (2 s for a 1 s setting at half clock), and the text it wrote
    /// first is kept. The loop ends by itself past that, so a missing limit
    /// shows in the text and not in a time the machine's load decides.
    #[test]
    fn spinning_extractor_stopped_by_cpu_time() {
        let text = with_fake_pdftotext(
            "pdfspin",
            "#!/bin/sh\necho 'first page'\ni=0\nwhile [ $i -lt 30000000 ]; do i=$((i+1)); done\necho 'last page'\n",
            read_pdf,
        );
        assert_eq!(text.as_deref(), Some("first page\n"));
    }

    /// Guards: bound: a hostile document's reader runs under the memory and CPU
    /// limits.
    #[test]
    fn extractor_runs_under_limits() {
        let text = with_fake_pdftotext("pdflimits", "#!/bin/sh\nulimit -v\nulimit -t\n", read_pdf);
        let memory_kib = crate::settings::pdf_memory_limit_bytes() / 1024;
        assert_eq!(text, Some(format!("{memory_kib}\n2\n")));
    }

    /// Slower than the wall-clock deadline (6 s) but at work: a busy machine
    /// gives an idle-priority extractor little CPU, and its text is still whole.
    #[test]
    fn slow_extractor_outlives_deadline() {
        let text = with_fake_pdftotext(
            "pdfslow",
            "#!/bin/bash\nfor pause in 1 2 3 4 5 6 7 8; do\n  i=0; while [ $i -lt 10000 ]; do i=$((i+1)); done\n  sleep 1\ndone\necho 'last page'\n",
            read_pdf,
        );
        assert_eq!(text.as_deref(), Some("last page\n"));
    }

    /// Waiting for a slow disk, it hardly runs, yet what it reads grows.
    #[test]
    fn reading_extractor_outlives_deadline() {
        let text = with_fake_pdftotext(
            "pdfread",
            "#!/bin/bash\nfor pause in 1 2 3 4 5 6 7 8; do\n  read -r line < \"$0\"\n  sleep 1\ndone\necho 'last page'\n",
            read_pdf,
        );
        assert_eq!(text.as_deref(), Some("last page\n"));
    }

    #[test]
    fn hung_extractor_killed_at_deadline() {
        let started = std::time::Instant::now();
        let text = with_fake_pdftotext("pdfhang", "#!/bin/sh\nsleep 60\n", read_pdf);
        let elapsed = started.elapsed();
        assert!(text.is_none(), "hung extractor must yield no text");
        assert!(
            elapsed < Duration::from_secs(30),
            "deadline not enforced: took {elapsed:?}"
        );
    }
}
