//! Opening a path someone else controls: only a regular file, without waiting on a
//! FIFO, a device or another process's lease. It also tells a file with nothing to read
//! from one that could not be read.
use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

/// `path` opened for reading when it is a regular file, links followed; every reader of
/// a document opens it here. A `stat` taken before cannot see a FIFO renamed into place
/// since, and a plain open of one waits for a writer.
pub fn open(path: &Path) -> Option<OpenedFile> {
    match open_with(path, 0, OnLease::Fail) {
        Ok(file) => Some(OpenedFile(file)),
        Err(Unopened::NotAFile) => None,
        Err(fault) => {
            FAULT.set(Some(fault));
            None
        }
    }
}

thread_local! {
    /// What last kept a reader on this thread from its file's bytes.
    static FAULT: Cell<Option<Unopened>> = const { Cell::new(None) };
}

/// What `read` returns, or the fault that kept it from a file's bytes: the readers
/// themselves answer both cases as a file without text.
pub(crate) fn unless_faulted<T>(read: impl FnOnce() -> T) -> Result<T, Unopened> {
    FAULT.set(None);
    let answer = read();
    FAULT.take().map_or(Ok(answer), Err)
}

/// Records an `error` that is a shortage of descriptors, memory or processes; a program
/// that is not installed is no fault.
pub(crate) fn note_shortage(error: &io::Error) {
    if let fault @ Unopened::Busy = error.into() {
        FAULT.set(Some(fault));
    }
}

/// Its failed reads are reported by [`unless_faulted`].
pub(crate) struct OpenedFile(File);

impl Read for OpenedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).inspect_err(|error| {
            if error.kind() != io::ErrorKind::Interrupted {
                FAULT.set(Some(error.into()));
            }
        })
    }
}

/// A failed seek is no fault: a damaged archive asks for an offset before the start of
/// its file.
impl io::Seek for OpenedFile {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}

impl OpenedFile {
    pub fn size(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }
}

pub(crate) enum Unopened {
    /// It has no text.
    NotAFile,
    /// The person may not read it.
    Forbidden,
    /// The disk or the network failed.
    Unreadable,
    /// Under another process's write lease, no descriptor or memory free, or a stale
    /// network handle: a later pass may read it.
    Busy,
}

impl From<io::Error> for Unopened {
    fn from(error: io::Error) -> Self {
        Self::from(&error)
    }
}

impl From<&io::Error> for Unopened {
    fn from(error: &io::Error) -> Self {
        match error.raw_os_error() {
            Some(libc::EWOULDBLOCK | libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::ESTALE) => {
                Self::Busy
            }
            _ if error.kind() == io::ErrorKind::PermissionDenied => Self::Forbidden,
            _ => Self::Unreadable,
        }
    }
}

static PROC_FD_MISSING_REPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// What to do when another process holds a write lease on the file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnLease {
    /// Return [`Unopened::Busy`] at once.
    Fail,
    /// Wait for the holder to release it, which the kernel enforces within
    /// `/proc/sys/fs/lease-break-time` seconds.
    Wait,
}

/// `flags` apply to the first open of `path`, such as `O_NOFOLLOW`.
pub(crate) fn open_with(
    path: &Path,
    flags: libc::c_int,
    on_lease: OnLease,
) -> Result<File, Unopened> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    // `O_PATH` does not open the FIFO or the device itself.
    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(flags | libc::O_PATH)
        .open(path)?;
    if !handle.metadata()?.is_file() {
        return Err(Unopened::NotAFile);
    }
    let reopen_path = format!("/proc/self/fd/{}", handle.as_raw_fd());
    let reopened = if on_lease == OnLease::Wait {
        File::open(&reopen_path)
    } else {
        // It fails at once under a write lease and bars a new one while the file is open.
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&reopen_path)
            .and_then(wait_for_reads)
    };
    reopened.map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound
            && !PROC_FD_MISSING_REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            log::warn!("documents are skipped unread: /proc/self/fd is unavailable ({error})");
        }
        error.into()
    })
}

/// Clears `O_NONBLOCK`, which a FUSE server is told of and may answer with `EAGAIN`.
fn wait_for_reads(file: File) -> io::Result<File> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: the descriptor is open, and `F_SETFL` takes an integer.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
