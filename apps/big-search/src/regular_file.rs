//! Opening a file someone else controls: only a regular one, without waiting on
//! a FIFO, a device or another process's lease, and telling a file with nothing
//! to read from one that could not be read.
use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

/// `path` opened for reading when it is a regular file, a link followed: the
/// readers' one way to a file's bytes. A `stat` taken before cannot see a FIFO
/// renamed into place since, and a plain open of one waits for a writer.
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
    /// What last kept a reader on this thread from the bytes of its file.
    static FAULT: Cell<Option<Unopened>> = const { Cell::new(None) };
}

/// What `read` gives, or the fault that kept it from the bytes of a file, which
/// the readers themselves answer like a file without text.
pub(crate) fn unless_faulted<T>(read: impl FnOnce() -> T) -> Result<T, Unopened> {
    FAULT.set(None);
    let answer = read();
    FAULT.take().map_or(Ok(answer), Err)
}

/// Notes for [`unless_faulted`] an `error` that is a shortage of descriptors,
/// memory or processes. A program that is not installed is none.
pub(crate) fn note_shortage(error: &io::Error) {
    if let fault @ Unopened::Busy = error.into() {
        FAULT.set(Some(fault));
    }
}

/// A regular file whose failed reads [`unless_faulted`] reports.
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

/// A failed seek is no fault: a damaged archive asks for an offset before the
/// start of its file.
impl io::Seek for OpenedFile {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}

impl symphonia::core::io::MediaSource for OpenedFile {
    fn is_seekable(&self) -> bool {
        self.0.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.0.byte_len()
    }
}

impl OpenedFile {
    pub fn size(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }
}

/// What kept a file from being opened or read to its end.
pub(crate) enum Unopened {
    /// Not a regular file: it has no text.
    NotAFile,
    /// The disk, the network or its permissions refused it.
    Unreadable,
    /// Under another process's write lease, no descriptor or memory free, or a
    /// network handle gone stale: a later pass may read it.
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
            _ => Self::Unreadable,
        }
    }
}

/// Set once a reopen has found no `/proc/self/fd`.
static PROC_FD_MISSING_REPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// What to do about another process's write lease on the file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnLease {
    /// Give [`Unopened::Busy`] at once.
    Fail,
    /// Wait for the holder to give it up, which the kernel enforces within
    /// `/proc/sys/fs/lease-break-time` seconds.
    Wait,
}

/// [`open`] with `flags` added to the first open, such as `O_NOFOLLOW`.
pub(crate) fn open_with(
    path: &Path,
    flags: libc::c_int,
    on_lease: OnLease,
) -> Result<File, Unopened> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    // `O_PATH` runs no FIFO or device open.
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
        // The non-blocking reopen fails at once under a write lease and, while
        // open, bars one, so the blocking reopen beside it cannot wait.
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&reopen_path)
            .and_then(|_lease_guard| File::open(&reopen_path))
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

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
