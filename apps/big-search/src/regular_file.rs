//! Opening a path someone else controls: only a regular file, without waiting on a
//! FIFO, a device or another process's lease. It also tells a file with nothing to read
//! from one that could not be read.
use std::cell::Cell;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd as _, FromRawFd as _, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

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
            Some(EFTYPE) => Self::NotAFile,
            Some(libc::EWOULDBLOCK | libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::ESTALE) => {
                Self::Busy
            }
            _ if error.kind() == io::ErrorKind::PermissionDenied => Self::Forbidden,
            _ => Self::Unreadable,
        }
    }
}

static PROC_FD_MISSING_REPORTED: AtomicBool = AtomicBool::new(false);

/// What to do when another process holds a write lease on the file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnLease {
    /// Return [`Unopened::Busy`] at once.
    Fail,
    /// Wait for the holder to release it, which the kernel enforces within
    /// `/proc/sys/fs/lease-break-time` seconds.
    Wait,
}

/// `flags` as in `open(2)`, such as `O_NOFOLLOW`.
pub(crate) fn open_with(
    path: &Path,
    flags: libc::c_int,
    on_lease: OnLease,
) -> Result<File, Unopened> {
    let open = if *KERNEL_CHECKS_TYPE {
        open_regular
    } else {
        open_checked
    };
    if on_lease == OnLease::Wait {
        return Ok(open(path, flags)?);
    }
    // It fails at once under a write lease and bars a new one while the file is open.
    Ok(open(path, flags | libc::O_NONBLOCK).and_then(wait_for_reads)?)
}

/// The `openat2(2)` flag, in Linux since 7.2, that opens nothing but a regular file: a
/// FIFO or a device is left alone and answers `EFTYPE`.
const OPENAT2_REGULAR: u64 = 1 << 32;
const EFTYPE: i32 = 134;

/// Whether the kernel knows [`OPENAT2_REGULAR`]: an older one answers `EINVAL`.
static KERNEL_CHECKS_TYPE: LazyLock<bool> = LazyLock::new(|| {
    open_regular(Path::new("/"), 0).is_err_and(|error| error.raw_os_error() == Some(EFTYPE))
});

fn open_regular(path: &Path, flags: libc::c_int) -> io::Result<File> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // `struct open_how`: the flags, the mode and how the path is resolved.
    let how = [
        OPENAT2_REGULAR | u64::from((flags | libc::O_CLOEXEC).cast_unsigned()),
        0,
        0,
    ];
    loop {
        // SAFETY: the path is NUL-terminated and `how` is as large as the size passed;
        // both outlive the call.
        let opened = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                libc::AT_FDCWD,
                path.as_ptr(),
                how.as_ptr(),
                size_of_val(&how),
            )
        };
        if let Ok(descriptor @ 0..) = RawFd::try_from(opened) {
            // SAFETY: the kernel returned this descriptor, which nothing else owns.
            return Ok(unsafe { File::from_raw_fd(descriptor) });
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// [`open_regular`] before Linux 7.2: `O_PATH` does not open the FIFO or the device
/// itself, so the type is read first and the same file is opened after.
fn open_checked(path: &Path, flags: libc::c_int) -> io::Result<File> {
    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(flags | libc::O_PATH)
        .open(path)?;
    if !handle.metadata()?.is_file() {
        return Err(io::Error::from_raw_os_error(EFTYPE));
    }
    OpenOptions::new()
        .read(true)
        .custom_flags(flags & libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}", handle.as_raw_fd()))
        .inspect_err(|error| {
            if error.kind() == io::ErrorKind::NotFound
                && !PROC_FD_MISSING_REPORTED.swap(true, Ordering::Relaxed)
            {
                log::warn!("documents are skipped unread: /proc/self/fd is unavailable ({error})");
            }
        })
}

/// Clears `O_NONBLOCK`, which a FUSE server is told of and may answer with `EAGAIN`.
fn wait_for_reads(file: File) -> io::Result<File> {
    // SAFETY: the descriptor is open, and `F_SETFL` takes an integer.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
