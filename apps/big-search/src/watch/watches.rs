//! The folders watched, and the record of the run that watched them, which lets
//! the next start trust the saved list instead of walking the sources.

use crate::catalogue::State;
use crate::daemon_status::DaemonStatus;
use crate::epoch::epoch_secs;
use crate::sources::Source;
use anyhow::Result;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Keys in `meta` of the last run's record: the [`fingerprint`] its watches were
/// placed under, and when it started.
const RUN_FINGERPRINT: &str = "watch_fingerprint";
const RUN_STARTED: &str = "watch_started";

/// Fingerprint of the sources, the effective ignore rules and the global git
/// ignore file: when any differs from the last run's, the next start walks. So
/// does the first start after a toolchain change that alters the hash.
///
/// A disk mounted on a source brings its own folder times, which would pass for
/// unchanged. The root folder of every Btrfs disk has one inode, so the disk counts too.
pub fn fingerprint(sources: &[&Source], ignore_rules: &str, git_excludes: &[u8]) -> i64 {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::MetadataExt;
    let mut hasher = std::hash::DefaultHasher::new();
    sources.len().hash(&mut hasher);
    for source in sources {
        let inode = std::fs::metadata(&source.path).ok().map(|m| m.ino());
        (&source.path, &source.id, inode).hash(&mut hasher);
    }
    ignore_rules.hash(&mut hasher);
    git_excludes.hash(&mut hasher);
    hasher.finish().cast_signed()
}

/// When the last run started, if its record in `watch_list` carries
/// `fingerprint`: every folder it listed was watched from then on.
pub fn saved_run_started(watch_list: &State, fingerprint: i64) -> Option<SystemTime> {
    let read = |key| {
        watch_list.meta(key).unwrap_or_else(|error| {
            log::warn!("cannot read the saved run's record, so this start walks: {error}");
            None
        })
    };
    if read(RUN_FINGERPRINT)? != fingerprint {
        return None;
    }
    let secs = u64::try_from(read(RUN_STARTED)?).ok()?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

/// Whether the state database holds a run's record: it does not after a run that
/// failed or whose walk was cut short.
pub(crate) fn run_is_recorded(state: &State) -> Result<bool> {
    Ok(state.meta(RUN_FINGERPRINT)?.is_some())
}

pub fn forget_saved_run(watch_list: &State) -> Result<()> {
    watch_list.set_meta(RUN_FINGERPRINT, None)
}

pub(super) struct Watches {
    pub(super) watcher: RecommendedWatcher,
    /// Counts the watches that could not be placed, and tells a pause, during
    /// which events are dropped and no run may be recorded.
    pub(super) status: Arc<DaemonStatus>,
    /// Every folder watched, saved for the next start with its inode in the size
    /// column.
    pub(super) dirs: State,
    pub(super) fingerprint: Option<i64>,
    /// Whether the database may hold a run record.
    pub(super) recorded: bool,
    /// When the recorded run started, as written in the record.
    pub(super) run_started: Option<SystemTime>,
    /// A folder this run could not read, list or save: a start that trusted the run
    /// would not see what changes in it.
    pub(super) missed: bool,
    /// Listed folders this user could not read, which hold no watch. One made
    /// readable is watched and walked when the catch-up or an event reaches it.
    pub(super) unreadable: HashSet<PathBuf>,
}

impl Watches {
    pub(super) fn new(
        watcher: RecommendedWatcher,
        status: &Arc<DaemonStatus>,
        dirs: State,
        fingerprint: Option<i64>,
    ) -> Self {
        Self {
            watcher,
            status: Arc::clone(status),
            dirs,
            fingerprint,
            recorded: true,
            run_started: None,
            missed: false,
            unreadable: HashSet::new(),
        }
    }

    /// Watch and list a folder; one this user cannot read is only listed.
    pub(super) fn watch(&mut self, dir: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let placed = self.place(dir);
        // The list keys paths as text: a name that is not UTF-8 would be saved as
        // another path, so a run holding one makes the next start walk.
        if dir.to_str().is_none() {
            self.missed = true;
            return placed;
        }
        if (placed || self.unreadable.contains(dir))
            && let Ok(metadata) = std::fs::symlink_metadata(dir)
            // Saved again after a failed lookup: the same row costs a write.
            && !matches!(self.dirs.recorded(dir), Ok(Some((0, inode))) if inode == metadata.ino())
        {
            self.dirs.set(dir, 0, metadata.ino());
        }
        placed
    }

    /// Whether a listed folder left `dir` to something else: another folder, told by its
    /// inode, or no folder.
    pub(super) fn listed_as_other(&self, dir: &Path, metadata: &std::fs::Metadata) -> Result<bool> {
        use std::os::unix::fs::MetadataExt;
        Ok(self
            .dirs
            .recorded(dir)?
            .is_some_and(|(_, inode)| !metadata.is_dir() || inode != metadata.ino()))
    }

    /// List a folder that moved under no inode: its watch and those below went along, so
    /// the folder now at `dir` is another even when it is the same one, back in place.
    pub(super) fn note_moved(&mut self, dir: &Path) -> Result<()> {
        if self.dirs.contains(dir)? {
            self.dirs.set(dir, 0, 0);
        }
        Ok(())
    }

    /// Place the watch on `dir`. An unreadable folder stays listed for the
    /// catch-up. Any other failure but a vanished folder keeps this run from being
    /// recorded, and only the first is logged.
    pub(super) fn place(&mut self, dir: &Path) -> bool {
        let Err(error) = self.watcher.watch(dir, RecursiveMode::NonRecursive) else {
            self.unreadable.remove(dir);
            return true;
        };
        let unreadable = matches!(&error.kind,
            notify::ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied);
        if unreadable {
            self.unreadable.insert(dir.to_path_buf());
            return false;
        }
        if !matches!(error.kind, notify::ErrorKind::MaxFilesWatch) {
            self.dirs.remove(dir);
        }
        if !matches!(error.kind, notify::ErrorKind::PathNotFound)
            && self.status.unwatched_dirs.fetch_add(1, Ordering::Relaxed) == 0
        {
            log::warn!(
                "cannot watch {}: {error}; changes in it and in other unwatched \
                 folders are seen only by `big-search rescan`",
                dir.display()
            );
        }
        false
    }

    /// Unlist `dir` and the folders under it, still on disk but out of the index,
    /// and drop their watches: the kernel keeps a watch, and its share of
    /// `max_user_watches`, until the folder is deleted.
    pub(super) fn forget_tree(&mut self, dir: &Path) {
        match self.dirs.tree(dir) {
            Ok(listed) => {
                for folder in listed {
                    self.unwatch(&folder);
                }
            }
            Err(error) => log::warn!(
                "cannot list the folders watched under {}: their watches stay until a restart: {error:#}",
                dir.display()
            ),
        }
        self.dirs.remove_tree(dir);
    }

    /// Run `walk`, which watches each folder it reaches, as the whole list under
    /// `tops`. A listed folder it does not reach loses its watch, except one below a
    /// folder this user cannot read, where the walk could not look.
    pub(super) fn relist<'a, T>(
        &mut self,
        tops: impl IntoIterator<Item = &'a Path>,
        walk: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let mut listed = Vec::new();
        for top in tops {
            for folder in self.dirs.tree(top)? {
                let row = self.dirs.recorded(&folder)?;
                listed.push((folder, row));
            }
            self.dirs.remove_tree(top);
        }
        let walked = walk(self)?;
        for (folder, row) in listed {
            if self.dirs.contains(&folder)? {
                continue;
            }
            let below_unreadable = !self.unreadable.is_empty()
                && folder
                    .ancestors()
                    .skip(1)
                    .any(|above| self.unreadable.contains(above));
            match row {
                Some((mtime, size)) if below_unreadable => self.dirs.set(&folder, mtime, size),
                _ => self.unwatch(&folder),
            }
        }
        Ok(walked)
    }

    pub(super) fn unwatch(&mut self, dir: &Path) {
        if let Err(error) = self.watcher.unwatch(dir)
            && !matches!(error.kind, notify::ErrorKind::WatchNotFound)
        {
            log::warn!("cannot stop watching {}: {error}", dir.display());
        }
    }

    /// Save the folder list. Every caller does it before the catalogue: after a kill
    /// between the two, a folder only listed is walked by the next catch-up, while one only
    /// catalogued would stay unwatched. A failed watch or a missed folder drops the run
    /// record first, so the next start walks.
    pub(super) fn persist(&mut self) -> Result<()> {
        if self.status.unwatched_dirs.load(Ordering::Relaxed) > 0 || self.missed {
            self.forget_run()?;
        }
        self.dirs.persist()?;
        // After a clock set back, the record's start moves back with it, or the next
        // catch-up would miss what changes until the clock reaches it again.
        let now = SystemTime::now();
        if self.recorded && self.run_started.is_some_and(|started| now < started) {
            self.dirs.set_meta(RUN_STARTED, Some(epoch_secs(now)))?;
            self.run_started = Some(now);
        }
        Ok(())
    }

    /// Record for the next start that every folder is watched since `started`,
    /// unless a watch failed, a folder was missed or indexing is paused.
    pub(super) fn record_run(&mut self, started: SystemTime) -> Result<()> {
        let Some(fingerprint) = self.fingerprint else {
            return Ok(());
        };
        if self.status.unwatched_dirs.load(Ordering::Relaxed) > 0
            || self.missed
            || self.status.is_paused()
        {
            return Ok(());
        }
        self.dirs.set_meta(RUN_STARTED, Some(epoch_secs(started)))?;
        self.dirs.set_meta(RUN_FINGERPRINT, Some(fingerprint))?;
        self.recorded = true;
        self.run_started = Some(started);
        Ok(())
    }

    /// Before a walk, which places every watch and reads every folder again: the
    /// failures counted so far start over.
    pub(super) fn walk_begins(&mut self) -> Result<()> {
        self.status.unwatched_dirs.store(0, Ordering::Relaxed);
        self.missed = false;
        self.forget_run()
    }

    /// Drop the run record. A walk commits the catalogue before the folder list is
    /// saved, so the start after one cut short between the two must walk.
    pub(super) fn forget_run(&mut self) -> Result<()> {
        if self.recorded {
            forget_saved_run(&self.dirs)?;
            self.recorded = false;
            self.run_started = None;
        }
        Ok(())
    }
}
