//! A start's catch-up: the saved or walked folders watched again, and what
//! changed while no watch covered them compared with the catalogue.

use super::{StartDirs, Watches, active_index_writer, evict, reconcile_batch};
use crate::catalogue::State;
use crate::epoch::epoch_secs;
use crate::index::Fields;
use crate::scan;
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use tantivy::IndexWriter;

pub(super) struct CatchUp {
    /// Saved folders whose place another folder (`mv proj.new proj`), a file, a
    /// link or nothing took while the service was stopped.
    replaced: Vec<PathBuf>,
    /// Folders whose entries changed since a watch last covered them.
    changed: Vec<PathBuf>,
    /// Every folder watched at the start; each one that changed has its own pass.
    watched: HashSet<PathBuf>,
}

/// Watch the folders a start begins with, and return what the catch-up compares:
/// folders changed since the walk began, or since the last run started for the
/// saved list.
pub(super) fn watch_initial_dirs(
    watches: &mut Watches,
    roots: &[PathBuf],
    dirs: StartDirs,
    started: SystemTime,
) -> CatchUp {
    let mut catch_up = CatchUp {
        replaced: Vec::new(),
        changed: Vec::new(),
        watched: HashSet::new(),
    };
    let watched = match dirs {
        StartDirs::Walked(dirs, unread) => {
            watches.missed |= unread;
            let since = epoch_secs(started) - 1;
            let dirs = if dirs.is_empty() {
                roots
                    .iter()
                    .flat_map(|root| scan::visible_dirs(root))
                    .collect()
            } else {
                dirs
            };
            let mut watched = 0usize;
            for dir in dirs {
                watched += usize::from(watches.watch(&dir));
                catch_up.note_watched(dir, since);
            }
            watched
        }
        StartDirs::Saved(dirs, last_started) => watch_saved(
            watches,
            roots,
            dirs,
            epoch_secs(last_started) - 1,
            &mut catch_up,
        ),
    };
    log::info!("watching {watched} visible directories");
    let unwatched = watches.status.unwatched_dirs.load(Ordering::Relaxed);
    if unwatched > 0 {
        log::warn!(
            "{unwatched} directories could not be watched; raise fs.inotify.max_user_watches"
        );
    }
    catch_up
}

/// Watch the saved folders that are still the ones saved; returns how many. A folder
/// stays only as a directory under a kept folder or as a root, since inotify follows a
/// link and the walk never does. Those below an unreadable folder stay listed,
/// unchecked, for the start that can read them.
fn watch_saved(
    watches: &mut Watches,
    roots: &[PathBuf],
    dirs: Vec<(PathBuf, u64)>,
    since: i64,
    catch_up: &mut CatchUp,
) -> usize {
    let mut watched = 0usize;
    let mut unread: HashSet<PathBuf> = HashSet::new();
    for (dir, saved_inode) in dirs {
        if dir.parent().is_some_and(|parent| unread.contains(parent)) {
            unread.insert(dir);
            continue;
        }
        let is_root = roots.contains(&dir);
        let in_kept = is_root || dir.parent().is_some_and(|p| catch_up.watched.contains(p));
        if !in_kept {
            watches.dirs.remove(&dir);
            continue;
        }
        let found = match folder_at(&dir, saved_inode) {
            Ok(found) => found,
            // Not readable now (EACCES, EIO on a disk going away): its entries stay,
            // and this run is not recorded, so the next start walks.
            Err(e) => {
                log::warn!("cannot read {}: {e}", dir.display());
                watches.missed = true;
                unread.insert(dir);
                continue;
            }
        };
        match found {
            // Already listed: no lookup to list it again.
            FolderAt::Listed => {
                watched += usize::from(watches.place(&dir));
                catch_up.note_watched(dir, since);
            }
            // A root is never a catalogue entry, so it is never evicted: its own pass
            // drops the old entries. A disk mounted there may have an old time.
            FolderAt::Other if is_root => {
                watched += usize::from(watches.watch(&dir));
                catch_up.note_watched(dir, i64::MIN);
            }
            FolderAt::Other | FolderAt::Nothing => {
                watches.dirs.remove(&dir);
                catch_up.replaced.push(dir);
            }
        }
    }
    watched
}

impl CatchUp {
    /// `dir` is watched, and changed when its entries may have moved since `since`.
    /// The time is read after the watch is placed, so a later change is an event.
    fn note_watched(&mut self, dir: PathBuf, since: i64) {
        if std::fs::symlink_metadata(&dir).is_ok_and(|m| changed_since(&m, since)) {
            self.changed.push(dir.clone());
        }
        self.watched.insert(dir);
    }
}

/// What is at the path of a saved folder.
enum FolderAt {
    Listed,
    Other,
    /// Nothing, a file or a link.
    Nothing,
}

/// An error when `dir` cannot be read now.
fn folder_at(dir: &Path, saved_inode: u64) -> std::io::Result<FolderAt> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) if !metadata.is_dir() => Ok(FolderAt::Nothing),
        Ok(metadata) if metadata.ino() == saved_inode => Ok(FolderAt::Listed),
        Ok(_) => Ok(FolderAt::Other),
        Err(e) if crate::paths::is_absent(e.kind()) => Ok(FolderAt::Nothing),
        Err(e) => Err(e),
    }
}

/// Whether a folder's entries may have changed since `since`, in seconds since
/// 1970. The change time counts too: `cp -a`, `rsync -a` and `tar` set the
/// modification time back, and nothing sets back the change time.
fn changed_since(metadata: &std::fs::Metadata, since: i64) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.mtime().max(metadata.ctime()) >= since
}

/// The entries of `dir` on disk; `None` when it is gone or this user cannot read
/// it. Any other failure marks the run as having missed a folder.
fn listed_entries(dir: &Path, watches: &mut Watches) -> Option<HashSet<PathBuf>> {
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(e)
            if crate::paths::is_absent(e.kind())
                || e.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            return None;
        }
        Err(e) => {
            log::warn!("cannot list {}: {e}", dir.display());
            watches.missed = true;
            return None;
        }
    };
    let mut entries = HashSet::new();
    for entry in listing {
        match entry {
            Ok(entry) => {
                entries.insert(entry.path());
            }
            Err(e) => {
                log::warn!("cannot list {}: {e}", dir.display());
                watches.missed = true;
            }
        }
    }
    Some(entries)
}

/// Compare each changed folder with the catalogue, its direct entries only: a new
/// folder among them is walked whole, a vanished one leaves with its tree. A file
/// rewritten in place changes no folder and waits for `big-search rescan`.
pub(super) fn catch_up_at_start(
    writer: &mut Option<IndexWriter>,
    f: &Fields,
    watches: &mut Watches,
    state: &mut State,
    path_scope: &scan::Scope,
    catch_up: CatchUp,
) -> Result<()> {
    let index_writer = active_index_writer(writer);
    let mut outcome = read_replaced_anew(
        index_writer,
        f,
        watches,
        state,
        path_scope,
        catch_up.replaced,
    )?;
    for dir in catch_up.changed {
        let Some(mut entries) = listed_entries(&dir, watches) else {
            continue;
        };
        entries.extend(state.children(&dir)?);
        outcome.absorb(reconcile_batch(
            index_writer,
            f,
            watches,
            state,
            path_scope,
            &entries,
            Some(&catch_up.watched),
        )?);
    }
    if outcome.index_changed {
        index_writer.commit().context("commit startup catch-up")?;
    }
    watches.persist()?;
    if outcome.any() {
        state.persist()?;
    }
    Ok(())
}

fn read_replaced_anew(
    index_writer: &mut IndexWriter,
    f: &Fields,
    watches: &mut Watches,
    state: &mut State,
    path_scope: &scan::Scope,
    replaced: Vec<PathBuf>,
) -> Result<scan::ReconcileOutcome> {
    let mut outcome = scan::ReconcileOutcome::default();
    let mut offline_sources = crate::sources::OfflineSources::default();
    for dir in replaced {
        if evict(
            index_writer,
            f,
            state,
            watches,
            &dir,
            false,
            &mut offline_sources,
        )? {
            outcome.removed();
        }
        outcome.absorb(reconcile_batch(
            index_writer,
            f,
            watches,
            state,
            path_scope,
            &HashSet::from([dir]),
            None,
        )?);
    }
    Ok(outcome)
}
