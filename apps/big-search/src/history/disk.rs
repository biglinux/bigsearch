//! What the versions need from the filesystem: sharing a document's blocks with
//! `FICLONE`, the free space that must stay, and the identity that tells one
//! file from another, which `origin` uses too.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use super::Unavailable;
use crate::regular_file::{self, OnLease, Unopened};

/// Free space below which versions stop, however little the store costs.
const LOW_DISK_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Free space must also be this many times what the versions cost. A share of
/// the disk would stop a store of a few megabytes on a large, mostly full one.
const FREE_TO_STORE_RATIO: u64 = 10;

pub(super) fn low_disk_threshold(store_bytes: u64) -> u64 {
    LOW_DISK_BYTES.max(store_bytes.saturating_mul(FREE_TO_STORE_RATIO))
}

/// Free space the eviction climbs back to: a quarter above the threshold, so
/// versions do not switch on and off around it.
pub(super) fn recovered_disk_target(store_bytes: u64) -> u64 {
    let threshold = low_disk_threshold(store_bytes);
    threshold.saturating_add(threshold / 4)
}

/// Bytes of versions to drop so that free space reaches the recovered target.
/// A dropped byte counts twice: it is freed, and it lowers the target.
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

/// Why a clone was refused, by what the refusal is about.
pub(crate) enum Refusal {
    /// No document can be cloned into this store.
    Store(Unavailable),
    /// The document is on another disk than the store.
    Device,
    File,
    /// Another program holds this file, or no descriptor or memory is free: a
    /// later try may clone it.
    Busy,
    OutOfSpace,
}

pub(super) struct DiskCapacity {
    /// What an unprivileged process may still write (`f_bavail`).
    pub(super) available_bytes: u64,
    pub(super) total_bytes: u64,
}

pub(super) fn disk_capacity(path: &Path) -> io::Result<DiskCapacity> {
    let stats = statvfs(path)?;
    // Some filesystems report no fragment size, and count in `f_bsize`.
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

/// The filesystem ([`filesystem_id`]), the inode number and, where the
/// filesystem records one, the birth time: XFS hands a deleted document's inode
/// number to the next new file.
pub(crate) type FileIdentity = (i64, i64, Option<i64>);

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
/// its UUID, or `st_dev` where none is reported (FUSE, NFS). The `st_dev` of a
/// btrfs subvolume changes at each mount.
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

/// Clone `source` into `destination`, sharing its blocks, if the file opened is the
/// one `judged` describes and is still at `source` after the copy. The destination is
/// created exclusively and read-only, so no program can save over a version, and a
/// refused clone is never replaced by a byte copy.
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
    // `O_NOFOLLOW`: a link put there since would keep a version of a file the
    // eligibility checks never saw.
    let file =
        regular_file::open_with(source, libc::O_NOFOLLOW, OnLease::Fail).map_err(|unopened| {
            match unopened {
                Unopened::Busy => Refusal::Busy,
                Unopened::NotAFile | Unopened::Forbidden | Unopened::Unreadable => Refusal::File,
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

    // `FICLONE` is atomic against writes, but the document may have been saved
    // again, and that save has a version of its own coming.
    if !std::fs::symlink_metadata(source).is_ok_and(is_judged) {
        // No row leads to the copy, so no forget would reach it.
        let _ = std::fs::remove_file(destination);
        return Err(Refusal::File);
    }
    Ok(())
}

/// Whether this kernel clones between two mounts of one filesystem: from 5.18.
fn clones_across_mounts() -> bool {
    std::fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|release| {
        let mut numbers = release
            .split(|c: char| !c.is_ascii_digit())
            .map_while(|number| number.parse::<u32>().ok());
        (numbers.next(), numbers.next()) >= (Some(5), Some(18))
    })
}

fn classify(error: &io::Error) -> Refusal {
    match error.raw_os_error() {
        Some(libc::EOPNOTSUPP) | Some(libc::ENOTTY) => Refusal::Store(Unavailable::NoReflink),
        // Two filesystems or, before Linux 5.18, two mounts of one: the unit's
        // sandbox mounts the data folder apart from the sources.
        Some(libc::EXDEV) if clones_across_mounts() => Refusal::Device,
        Some(libc::EXDEV) => Refusal::Store(Unavailable::OldKernel),
        Some(libc::ENOSPC) | Some(libc::EDQUOT) => Refusal::OutOfSpace,
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM) => Refusal::Busy,
        // `EINVAL` is the answer for a file with copy-on-write turned off.
        _ => Refusal::File,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// The disk must not be blamed for one file, which would turn versions off.
    #[test]
    fn errno_maps_to_its_refusal() {
        let of = |code| classify(&io::Error::from_raw_os_error(code));
        assert!(matches!(
            of(libc::EOPNOTSUPP),
            Refusal::Store(Unavailable::NoReflink)
        ));
        assert!(matches!(of(libc::EXDEV), Refusal::Device));
        assert!(matches!(of(libc::ENOSPC), Refusal::OutOfSpace));
        assert!(matches!(of(libc::EDQUOT), Refusal::OutOfSpace));
        assert!(matches!(of(libc::EMFILE), Refusal::Busy));
        assert!(matches!(of(libc::EINVAL), Refusal::File));
        assert!(matches!(of(libc::EPERM), Refusal::File));
    }

    /// An open waiting for a writer would hold the versions worker and, on a
    /// restore, the history lock.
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

    /// A folder on a disk that clones files, or none.
    fn cloning_dir(name: &str) -> Option<PathBuf> {
        // In the checkout: a temporary directory is often on tmpfs, which cannot
        // share blocks.
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let probe = dir.join("probe.odt");
        std::fs::write(&probe, "probe").unwrap();
        let judged = std::fs::symlink_metadata(&probe).unwrap();
        if let Err(Refusal::Store(_)) = clone_file(&probe, &judged, &dir.join("probe")) {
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

    /// Races a real rename against the clone, so a build that loses it may pass.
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
        assert_eq!(low_disk_threshold(800 * 1024 * 1024), 8000 * 1024 * 1024);
        assert_eq!(low_disk_threshold(0), 2 * GIB);
        assert_eq!(low_disk_threshold(10 * GIB), 100 * GIB);
        assert_eq!(recovered_disk_target(0), 2 * GIB + GIB / 2);
    }
}
