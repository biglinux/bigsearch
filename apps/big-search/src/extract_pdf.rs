#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "text extraction is the one place the daemon runs other programs: \
              pdftotext (and, for big-docinfo, pdfinfo) for PDF, antiword for Word 97-2003, \
              under a CPU-time limit and a wall-clock backstop, with RLIMIT_CPU and RLIMIT_AS \
              set in pre_exec and stdout read through a hard cap (see run_capped)"
)]

use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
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
    text.truncate(text.floor_char_boundary(cap));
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
    let mut child = spawn_capped(program, path, options)?;
    let deadline = match Deadline::arm(&child, wall_deadline()) {
        Ok(deadline) => deadline,
        Err(error) => {
            crate::extract::note_shortage(&error);
            log::warn!("{program} stopped, no deadline can be set for it: {error}");
            kill_group(&child);
            let _ = child.wait();
            return None;
        }
    };
    let read = read_capped(&mut child, max_bytes);
    if !matches!(read, Ok((_, false))) {
        kill_group(&child);
    }
    let status = child.wait();
    deadline.reap();
    let (bytes, was_cut) = read.ok()?;
    let status = status.ok()?;
    // It fails alike on a damaged document and on a failing disk, which reading
    // the file here tells apart. A limit ends it by a signal, without a code.
    if !was_cut
        && status.code().is_some_and(|code| code != 0)
        && let Some(mut document) = crate::extract::open_regular(path)
    {
        let _ = std::io::copy(&mut document, &mut std::io::sink());
    }
    if bytes.is_empty() && !was_cut && !status.success() {
        return None;
    }
    Some(bytes)
}

/// The child's output up to `max_bytes`, and whether it had more.
fn read_capped(child: &mut Child, max_bytes: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
    if let Some(stdout) = child.stdout.take() {
        stdout.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    }
    let was_cut = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);
    Ok((bytes, was_cut))
}

/// `program` and `options` are fixed strings from this file, never caller input;
/// `path` follows `--`, so a file named "-f" stays a file.
fn spawn_capped(program: &'static str, path: &Path, options: &[&str]) -> Option<Child> {
    let mut command = Command::new(program);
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
        .stdin(Stdio::null())
        .process_group(0);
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
    command
        .spawn()
        .inspect_err(crate::extract::note_shortage)
        .ok()
}

/// Stops an extractor that hangs: a thread waits for its end and kills it, with
/// the processes it started, when a whole wait passes without progress.
///
/// One that a busy machine keeps waiting for a CPU, or a slow disk for its
/// file, is making progress and is left to `RLIMIT_CPU`.
struct Deadline {
    watcher: std::thread::JoinHandle<()>,
}

impl Deadline {
    fn arm(child: &Child, wait: Duration) -> std::io::Result<Self> {
        let pid = child.id().cast_signed();
        // SAFETY: plain integers; the child is not waited for yet, so `pid` is
        // still its own.
        let opened = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        if opened < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the kernel returned this descriptor just now, to no one else.
        let pidfd = unsafe { OwnedFd::from_raw_fd(opened as RawFd) };
        let watcher = std::thread::Builder::new()
            .name("pdf-deadline".to_owned())
            .spawn(move || watch_progress(&pidfd, pid, wait))?;
        Ok(Self { watcher })
    }

    /// To call once the child has ended, which ends the thread too.
    fn reap(self) {
        let _ = self.watcher.join();
    }
}

/// How far a process has come, as the kernel counts it. Its first thread alone,
/// all an extractor has.
#[derive(Default)]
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

impl Progress {
    /// Whether it did anything in a `wait` since `before`: ran or waited for a
    /// CPU for a hundredth of it, or read.
    fn moved_since(&self, before: &Self, wait: Duration) -> bool {
        self.wants_cpu
            || self.scheduled.saturating_sub(before.scheduled) >= wait / 100
            || self.bytes_read > before.bytes_read
    }
}

/// Whether the process of `pidfd` ended within `wait`.
fn ends_within(pidfd: &OwnedFd, wait: Duration) -> std::io::Result<bool> {
    let mut fds = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let milliseconds = libc::c_int::try_from(wait.as_millis()).unwrap_or(libc::c_int::MAX);
    loop {
        // SAFETY: one initialized pollfd, borrowed for the call.
        match unsafe { libc::poll(&mut fds, 1, milliseconds) } {
            0 => return Ok(false),
            1 => return Ok(true),
            _ => {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// Starting reads the program, so one that hangs from then on is killed after
/// the second `wait`.
fn watch_progress(pidfd: &OwnedFd, pid: libc::pid_t, wait: Duration) {
    let mut before = Progress::default();
    loop {
        match ends_within(pidfd, wait) {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                log::warn!("stopped a document extractor, its end cannot be awaited: {error}");
                break;
            }
        }
        let Some(now) = progress(pid) else { return };
        if !now.moved_since(&before, wait) {
            log::warn!("stopped a document extractor hung for {wait:?}");
            break;
        }
        before = now;
    }
    kill_process_group(pid);
}

fn kill_group(child: &Child) {
    kill_process_group(child.id().cast_signed());
}

/// `pid` leads a group of its own (`process_group(0)`). Ended an instant ago,
/// its number is given out again only after every other one.
fn kill_process_group(pid: libc::pid_t) {
    // SAFETY: plain integers.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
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
fn wall_deadline() -> Duration {
    Duration::from_secs(cpu_limit_secs().saturating_mul(3))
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
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Tests below change PATH and timeout variables, which every test in the
    /// crate shares: they hold the crate-wide lock.
    fn subprocess_env_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::test_env::env_lock()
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
    pub(crate) fn with_fake_pdftotext<T>(
        label: &str,
        script: &str,
        read: impl Fn(&Path) -> T,
    ) -> T {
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

    /// How `script` ends under a deadline of 300 ms. `pause` waits a tenth of a
    /// second without starting a process, whose time would count as progress.
    fn end_under_deadline(script: &str) -> std::process::ExitStatus {
        let mut child = Command::new("bash")
            .arg("-c")
            .arg(format!(
                "exec 3<> <(:)\npause() {{ read -r -t 0.1 -u 3; }}\n{script}\nexit 0"
            ))
            .process_group(0)
            .spawn()
            .unwrap();
        let deadline = Deadline::arm(&child, Duration::from_millis(300)).unwrap();
        let status = child.wait().unwrap();
        deadline.reap();
        status
    }

    /// A busy machine gives an idle-priority extractor little CPU, and a slow
    /// disk keeps it waiting for its file: neither is a hang.
    #[test]
    fn working_extractor_outlives_deadline() {
        for work in [
            "for ((i = 0; i < 10000; i++)); do :; done",
            "read -r line </etc/passwd",
        ] {
            let ended =
                end_under_deadline(&format!("for turn in {{1..12}}; do {work}; pause; done"));
            assert!(ended.success(), "{work}: {ended}");
        }
    }

    #[test]
    fn hung_extractor_killed_at_deadline() {
        use std::os::unix::process::ExitStatusExt;
        let ended = end_under_deadline("read -r -t 20 -u 3");
        assert_eq!(ended.signal(), Some(libc::SIGKILL));
    }
}
