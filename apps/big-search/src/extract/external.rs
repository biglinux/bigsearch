//! Runs the programs that read PDF and Word 97-2003 documents: no shell, a limit on
//! memory and on CPU time, a deadline without progress, and a cap on what is read back.
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the one place that runs other programs, within those limits"
)]
use crate::regular_file;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// How much of a document that failed is read again, looking for a disk error: a PDF has
/// no limit of its own on its size.
const MAX_REREAD_BYTES: u64 = 64 << 20;

/// The output of `program` on `path`, up to `max_bytes`. `None` when it could not run,
/// or failed without writing anything.
pub(super) fn run_capped(
    program: &'static str,
    path: &Path,
    max_bytes: usize,
    options: &[&str],
) -> Option<Vec<u8>> {
    let mut child = spawn_capped(program, path, options)?;
    let deadline = match Deadline::arm(&child, wall_deadline()) {
        Ok(deadline) => deadline,
        Err(error) => {
            regular_file::note_shortage(&error);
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
    // A failure may be a damaged document, a limit or a failing disk: `regular_file`
    // notes the disk's error when the file is opened and read here.
    if !was_cut
        && !status.success()
        && let Some(document) = regular_file::open(path)
    {
        // A limit ends the program by a signal, without a code: reading the file could
        // then wait on the same stalled disk.
        if status.code().is_some() {
            let _ = io::copy(&mut document.take(MAX_REREAD_BYTES), &mut io::sink());
        }
    }
    if bytes.is_empty() && !was_cut && !status.success() {
        return None;
    }
    Some(bytes)
}

/// The child's output up to `max_bytes`, and whether it had more.
fn read_capped(child: &mut Child, max_bytes: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
    if let Some(stdout) = child.stdout.take() {
        stdout.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    }
    let was_cut = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);
    Ok((bytes, was_cut))
}

/// `path` follows `--`, so a file named `-f` stays a file.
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
    // SAFETY: the closure runs between fork and exec and calls only `setrlimit`, which
    // is async-signal-safe. A failure is returned, so no file is parsed without the
    // limits.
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
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
        .spawn()
        .inspect_err(regular_file::note_shortage)
        .ok()
}

/// Kills an extractor, and the processes it started, when a whole wait passes without
/// progress. Waiting for a CPU on a busy machine or for a slow disk is progress, which
/// `RLIMIT_CPU` bounds.
struct Deadline {
    watcher: std::thread::JoinHandle<()>,
}

impl Deadline {
    fn arm(child: &Child, wait: Duration) -> io::Result<Self> {
        let pid = child.id().cast_signed();
        // SAFETY: plain integers; the child is not waited for yet, so `pid` is still
        // its own.
        let opened = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        if opened < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the kernel returned this descriptor just now, to no one else.
        let pidfd = unsafe { OwnedFd::from_raw_fd(opened as RawFd) };
        let watcher = std::thread::Builder::new()
            .name("pdf-deadline".to_owned())
            .spawn(move || watch_progress(&pidfd, pid, wait))?;
        Ok(Self { watcher })
    }

    /// Call it once the child has ended, which ends the thread too.
    fn reap(self) {
        let _ = self.watcher.join();
    }
}

/// What the kernel counts for a process's first thread, the only one an extractor has.
#[derive(Default)]
struct Progress {
    /// Time run plus time waited for a CPU.
    scheduled: Duration,
    /// Bytes asked of files and pipes plus those a disk gave, mapped files included.
    bytes_read: u64,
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
    // Unreadable for a process that gave up its credentials, which then counts as no
    // bytes.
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
    /// Whether the process read anything, or ran or waited for a CPU for a hundredth of
    /// `wait`.
    fn moved_since(&self, before: &Self, wait: Duration) -> bool {
        self.wants_cpu
            || self.scheduled.saturating_sub(before.scheduled) >= wait / 100
            || self.bytes_read > before.bytes_read
    }
}

fn ends_within(pidfd: &OwnedFd, wait: Duration) -> io::Result<bool> {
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
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// Loading the program counts as progress, so one that hangs from the start is killed
/// after the second `wait`.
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

/// `pid` leads its own group (`process_group(0)`). A process that has just ended is no
/// hazard: the kernel reuses a pid only after going through all the others.
fn kill_process_group(pid: libc::pid_t) {
    // SAFETY: plain integers.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

/// `pdf_timeout_secs` scaled by the clock the indexer is held to
/// ([`crate::throttle::INDEXER_UTIL_MAX`]). A wall-clock limit would kill a PDF waiting
/// for its turn at idle priority and record it as having no text.
fn cpu_limit_secs() -> u64 {
    crate::settings::pdf_timeout_secs().saturating_mul(1024)
        / u64::from(crate::throttle::INDEXER_UTIL_MAX)
}

/// Catches what hangs without using CPU, such as a stalled network mount.
fn wall_deadline() -> Duration {
    Duration::from_secs(cpu_limit_secs().saturating_mul(3))
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
