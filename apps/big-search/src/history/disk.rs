//! What the filesystem allows: sharing a document's blocks with `FICLONE`, and
//! how much free space must stay for that to remain harmless; and what tells
//! one file from another.
//!
//! [`identity`] is also how `origin` finds a renamed file's record.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use super::Unavailable;

/// Free disk below which versions stop and space is given back, whatever the
/// store costs: the machine must stay usable.
const LOW_DISK_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Free disk must also be this many times what the versions cost. A share of
/// the disk would stop a 2 TB disk with 200 GB free for a store of a few
/// megabytes; what matters is whether the versions are a real part of what is
/// left.
const FREE_TO_STORE_RATIO: u64 = 10;

/// Free space under which versions stop, for a store whose superseded
/// versions cost `store_bytes`.
pub(super) fn low_disk_threshold(store_bytes: u64) -> u64 {
    LOW_DISK_BYTES.max(store_bytes.saturating_mul(FREE_TO_STORE_RATIO))
}

/// Free space the eviction climbs back to, a quarter above the threshold, so
/// the thermostat does not sit on its own threshold switching on and off.
pub(super) fn recovered_disk_target(store_bytes: u64) -> u64 {
    let threshold = low_disk_threshold(store_bytes);
    threshold.saturating_add(threshold / 4)
}

/// Bytes of versions to drop so that the free space reaches the recovered
/// target of a store that much smaller: a dropped byte is freed, and also lowers
/// what the rest needs. Zero at the target.
pub(super) fn shortfall(available: u64, store_bytes: u64) -> u64 {
    // available + dropped >= 5/4 * FREE_TO_STORE_RATIO * (store_bytes - dropped)
    let by_ratio = store_bytes
        .saturating_mul(5 * FREE_TO_STORE_RATIO)
        .saturating_sub(available.saturating_mul(4))
        .div_ceil(4 + 5 * FREE_TO_STORE_RATIO);
    recovered_disk_target(0)
        .saturating_sub(available)
        .max(by_ratio)
}

/// Why a clone was refused, and what the refusal is about.
pub(crate) enum Refusal {
    /// Nothing on this device can be cloned.
    Device(Unavailable),
    /// This one file cannot.
    File,
    /// Another program holds this file, or no descriptor or memory is free: a
    /// later try may clone it.
    Busy,
    /// No space, or over quota.
    OutOfSpace,
}

/// Space on the filesystem holding `path`, from `statvfs(2)`.
pub(super) struct DiskCapacity {
    /// What an unprivileged process may still write (`f_bavail`).
    pub(super) available_bytes: u64,
    pub(super) total_bytes: u64,
}

pub(super) fn disk_capacity(path: &Path) -> io::Result<DiskCapacity> {
    let stats = statvfs(path)?;
    // POSIX counts blocks in fragments; a filesystem reporting none uses f_bsize.
    let fragment = if stats.f_frsize > 0 {
        stats.f_frsize
    } else {
        stats.f_bsize
    };
    Ok(DiskCapacity {
        available_bytes: stats.f_bavail.saturating_mul(fragment),
        total_bytes: stats.f_blocks.saturating_mul(fragment),
    })
}

/// What tells one file from another: its filesystem ([`filesystem_id`]),
/// its inode number, and the birth time where the filesystem records one,
/// since XFS hands a deleted document's inode number to the next new file.
pub(crate) type FileIdentity = (i64, i64, Option<i64>);

/// The [`FileIdentity`] of the file at `path`.
pub(crate) fn identity(path: &Path, metadata: &std::fs::Metadata) -> io::Result<FileIdentity> {
    Ok((
        filesystem_id(path, metadata)?,
        metadata.ino().cast_signed(),
        born(metadata),
    ))
}

/// A file's birth time in nanoseconds, where its filesystem records one.
pub(super) fn born(metadata: &std::fs::Metadata) -> Option<i64> {
    metadata.created().ok().and_then(crate::epoch::epoch_nanos)
}

/// The filesystem holding `path`: `f_fsid`, which ext4 and btrfs derive from
/// its UUID (btrfs with the subvolume, whose `st_dev` changes at each mount),
/// or `st_dev` where the filesystem reports none (FUSE, NFS).
#[expect(
    clippy::disallowed_methods,
    reason = "the owner of a file's filesystem, st_dev its fallback"
)]
pub(super) fn filesystem_id(path: &Path, metadata: &std::fs::Metadata) -> io::Result<i64> {
    let fsid = match statvfs(path)?.f_fsid {
        0 => metadata.dev(),
        fsid => fsid,
    };
    Ok(fsid.cast_signed())
}

#[expect(clippy::disallowed_methods, reason = "the owner of statvfs")]
fn statvfs(path: &Path) -> io::Result<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: `stats` is a correctly sized output buffer and `c_path` a valid
    // NUL-terminated string for the duration of the call.
    unsafe {
        let mut stats = std::mem::zeroed::<libc::statvfs>();
        if libc::statvfs(c_path.as_ptr(), &raw mut stats) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(stats)
    }
}

/// Clone `source` into `destination`, sharing its blocks, if the file opened
/// is the one `judged` describes, and still the one at `source` after the copy.
///
/// The destination is created exclusively and read-only: a version somebody can
/// save over is not a version. Nothing here ever copies bytes: a refusal is a
/// refusal.
#[expect(
    clippy::disallowed_methods,
    reason = "kept: compares one file before and after its copy, on one mount"
)]
pub(crate) fn clone_file(
    source: &Path,
    judged: &std::fs::Metadata,
    destination: &Path,
) -> std::result::Result<(), Refusal> {
    let is_judged = |found: std::fs::Metadata| {
        found.dev() == judged.dev()
            && found.ino() == judged.ino()
            && found.len() == judged.len()
            && found.mtime_nsec() == judged.mtime_nsec()
            && found.mtime() == judged.mtime()
    };
    // `O_NOFOLLOW`: a link is not a document, and following one would keep a
    // version of whatever it points at, filters and all.
    let file =
        crate::extract::open_regular_with(source, libc::O_NOFOLLOW, crate::extract::OnLease::Fail)
            .map_err(|unopened| match unopened {
                crate::extract::Unopened::Busy => Refusal::Busy,
                crate::extract::Unopened::NotAFile | crate::extract::Unopened::Unreadable => {
                    Refusal::File
                }
            })?;
    if !file.metadata().is_ok_and(is_judged) {
        return Err(Refusal::File);
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|error| classify(&error))?;
    }
    let clone = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(destination)
        .map_err(|error| classify(&error))?;

    // SAFETY: FICLONE takes the source descriptor as its argument and writes
    // nothing into user memory. Both descriptors are open and owned here.
    let outcome = unsafe { libc::ioctl(clone.as_raw_fd(), libc::FICLONE, file.as_raw_fd()) };
    if outcome != 0 {
        let error = io::Error::last_os_error();
        drop(clone);
        let _ = std::fs::remove_file(destination);
        return Err(classify(&error));
    }
    drop(clone);

    // The file may have been saved again while this ran. `FICLONE` itself is
    // atomic against concurrent writes, but a version captured in the middle of
    // a sequence of saves is a version of a moment nobody meant to keep.
    if !std::fs::symlink_metadata(source).is_ok_and(is_judged) {
        // No row leads to the copy, so no forget would reach it.
        let _ = std::fs::remove_file(destination);
        return Err(Refusal::File);
    }
    Ok(())
}

/// Whether this kernel clones between mount points of one filesystem: from 5.18.
fn clones_across_mounts() -> bool {
    std::fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|release| {
        let mut numbers = release
            .split(|c: char| !c.is_ascii_digit())
            .map_while(|number| number.parse::<u32>().ok());
        (numbers.next(), numbers.next()) >= (Some(5), Some(18))
    })
}

/// What an error from the kernel is really saying.
fn classify(error: &io::Error) -> Refusal {
    match error.raw_os_error() {
        // The filesystem cannot share blocks at all.
        Some(libc::EOPNOTSUPP) | Some(libc::ENOTTY) => Refusal::Device(Unavailable::NoReflink),
        // Two filesystems, or, before Linux 5.18, two mount points of one, which
        // is what this service always has.
        Some(libc::EXDEV) => Refusal::Device(if clones_across_mounts() {
            Unavailable::NoReflink
        } else {
            Unavailable::OldKernel
        }),
        Some(libc::ENOSPC) | Some(libc::EDQUOT) => Refusal::OutOfSpace,
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM) => Refusal::Busy,
        // `EINVAL` is what a file with copy-on-write turned off answers. The
        // disk is fine; this file is not.
        _ => Refusal::File,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A refusal is filed against the right thing: the disk, the file, or the
    /// space left. Blaming the disk for one file switches the feature off.
    #[test]
    fn errno_maps_to_its_refusal() {
        let of = |code| classify(&io::Error::from_raw_os_error(code));
        assert!(matches!(
            of(libc::EOPNOTSUPP),
            Refusal::Device(Unavailable::NoReflink)
        ));
        assert!(matches!(
            of(libc::EXDEV),
            Refusal::Device(Unavailable::NoReflink)
        ));
        assert!(matches!(of(libc::ENOSPC), Refusal::OutOfSpace));
        assert!(matches!(of(libc::EDQUOT), Refusal::OutOfSpace));
        assert!(matches!(of(libc::EMFILE), Refusal::Busy));
        assert!(matches!(of(libc::EINVAL), Refusal::File));
        assert!(matches!(of(libc::EPERM), Refusal::File));
    }

    /// A FIFO renamed in after the worker's check is refused at once: an open
    /// waiting for a writer would hold the versions worker, and on restore the
    /// history lock.
    #[test]
    fn clone_refuses_fifo_without_waiting() {
        let dir = crate::test_env::scratch_dir("history-clone-fifo");
        let fifo = dir.join("a.odt");
        crate::test_env::make_fifo(&fifo);
        let destination = dir.join("versions").join("a");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let target = destination.clone();
        let judged = std::fs::symlink_metadata(&fifo).unwrap();
        std::thread::spawn(move || {
            let refused = matches!(clone_file(&fifo, &judged, &target), Err(Refusal::File));
            let _ = done_tx.send(refused);
        });
        let refused = done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("clone_file waits on the FIFO");
        assert!(refused);
        assert!(!destination.exists());
    }

    /// A folder on a disk that clones files, none where the build's disk cannot.
    fn cloning_dir(name: &str) -> Option<PathBuf> {
        // In the checkout: a temporary directory is often on tmpfs, which
        // cannot share blocks.
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let probe = dir.join("probe.odt");
        std::fs::write(&probe, "probe").unwrap();
        let judged = std::fs::symlink_metadata(&probe).unwrap();
        if let Err(Refusal::Device(_)) = clone_file(&probe, &judged, &dir.join("probe")) {
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                std::env::var_os("HISTORY_TESTS_REQUIRED").is_none(),
                "HISTORY_TESTS_REQUIRED is set and this disk cannot clone files"
            );
            eprintln!("skipped: this filesystem cannot clone files");
            return None;
        }
        Some(dir)
    }

    /// Guards: persisted data: a file that took the path after its document was
    /// judged is not cloned as that document's version.
    #[test]
    fn clone_refuses_replaced_source() {
        let Some(dir) = cloning_dir("history-clone-replaced") else {
            return;
        };
        let source = dir.join("a.odt");
        std::fs::write(&source, "judged").unwrap();
        let judged = std::fs::symlink_metadata(&source).unwrap();
        std::fs::write(dir.join("b.odt"), "another").unwrap();
        std::fs::rename(dir.join("b.odt"), &source).unwrap();
        let destination = dir.join("version");
        let refused = matches!(
            clone_file(&source, &judged, &destination),
            Err(Refusal::File)
        );
        let left = destination.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(refused && !left);
    }

    /// A file at the path only while it is opened is not cloned as the version
    /// of the document there before and after. The race is run for real, so a
    /// build that loses it may pass.
    #[test]
    fn clone_refuses_passing_file() {
        let Some(dir) = cloning_dir("history-clone-passing") else {
            return;
        };
        for name in ["judged", "other"] {
            std::fs::create_dir(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("a.odt"), name).unwrap();
        }
        let judged = std::fs::symlink_metadata(dir.join("judged/a.odt")).unwrap();
        // One rename of a link changes what is at the source.
        let point_at = |name: &str| {
            std::os::unix::fs::symlink(name, dir.join("next")).unwrap();
            std::fs::rename(dir.join("next"), dir.join("current")).unwrap();
        };
        point_at("judged");
        let source = dir.join("current/a.odt");
        let done = std::sync::atomic::AtomicBool::new(false);
        let mut kept_sizes = std::collections::BTreeSet::new();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    point_at("other");
                    point_at("judged");
                }
            });
            for version in 0..2000 {
                let destination = dir.join(format!("version-{version}"));
                if clone_file(&source, &judged, &destination).is_ok() {
                    kept_sizes.insert(std::fs::metadata(&destination).unwrap().len());
                }
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(kept_sizes, [judged.len()].into());
    }

    /// What is given back reaches the target of the store it leaves, and not
    /// much more: the whole store goes only when the disk itself needs it.
    #[test]
    fn shortfall_spares_the_rest() {
        const GIB: u64 = 1024 * 1024 * 1024;
        const MARGIN: u64 = 16;
        let reaches = |free: u64, store: u64, dropped: u64| {
            free + dropped >= recovered_disk_target(store - dropped)
        };
        for (free, store) in [(29 * GIB, 3 * GIB), (60 * GIB, 6 * GIB), (2 * GIB, GIB)] {
            let dropped = shortfall(free, store);
            assert!(dropped < store, "{free} free, {store} kept");
            assert!(reaches(free, store, dropped), "{free} free, {store} kept");
            assert!(
                !reaches(free, store, dropped - MARGIN),
                "{free} free, {store} kept"
            );
        }
        assert_eq!(shortfall(GIB, 0), GIB + GIB / 2);
        assert_eq!(shortfall(100 * GIB, 8 * GIB), 0);
    }

    #[test]
    fn free_space_follows_the_store() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // A small store only needs the floor, however big the disk.
        assert_eq!(low_disk_threshold(800 * 1024 * 1024), 8000 * 1024 * 1024);
        assert_eq!(low_disk_threshold(0), 2 * GIB);
        assert_eq!(low_disk_threshold(10 * GIB), 100 * GIB);
        assert_eq!(recovered_disk_target(0), 2 * GIB + GIB / 2);
    }
}
