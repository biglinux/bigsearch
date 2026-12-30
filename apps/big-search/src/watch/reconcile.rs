//! Compares the paths an event, a start's catch-up or a forced reindex names
//! with the catalogue, by existence and scope; a folder new to it is walked.

use super::{NameIndex, Watches};
use crate::catalogue::{self, State};
use crate::index::Fields;
use crate::scan;
use crate::sources::OfflineSources;
use anyhow::Result;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tantivy::IndexWriter;

/// Reconcile one batch. A changed catalogued folder in `watched`, which has a
/// pass of its own, only gets its row refreshed; any other is walked whole.
pub(super) fn reconcile_batch(
    names: &mut NameIndex,
    f: &Fields,
    watches: &mut Watches,
    state: &mut State,
    scope: &scan::Scope,
    batch: &HashSet<PathBuf>,
    watched: Option<&HashSet<PathBuf>>,
) -> Result<scan::ReconcileOutcome> {
    let pass = ReconcilePass {
        watched,
        ..ReconcilePass::new(names, f, scope)
    };
    pass.over(batch, watches, state)
}

/// Reconcile one path as if it were new: the one a forced reindex names, or a
/// folder walked whole for the paths a batch could not hold.
pub(super) fn reconcile_forced(
    names: &mut NameIndex,
    f: &Fields,
    watches: &mut Watches,
    state: &mut State,
    scope: &scan::Scope,
    path: &Path,
) -> Result<scan::ReconcileOutcome> {
    let pass = ReconcilePass {
        forced: true,
        ..ReconcilePass::new(names, f, scope)
    };
    pass.over([path], watches, state)
}

struct ReconcilePass<'a> {
    names: &'a mut NameIndex,
    f: &'a Fields,
    scope: &'a scan::Scope,
    watched: Option<&'a HashSet<PathBuf>>,
    /// Judge each path as new; its record then only tells whether to evict.
    forced: bool,
    outcome: scan::ReconcileOutcome,
    offline_sources: OfflineSources,
}

impl<'a> ReconcilePass<'a> {
    fn new(names: &'a mut NameIndex, f: &'a Fields, scope: &'a scan::Scope) -> Self {
        Self {
            names,
            f,
            scope,
            watched: None,
            forced: false,
            outcome: scan::ReconcileOutcome::default(),
            offline_sources: OfflineSources::default(),
        }
    }

    fn over(
        mut self,
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
        watches: &mut Watches,
        state: &mut State,
    ) -> Result<scan::ReconcileOutcome> {
        for path in paths {
            self.path(watches, state, path.as_ref())?;
        }
        // A folder the pass could not read leaves this run unable to vouch for it.
        watches.missed |= self.outcome.unread;
        Ok(self.outcome)
    }

    fn path(&mut self, watches: &mut Watches, state: &mut State, path: &Path) -> Result<()> {
        // Catalogue keys are text: a name with invalid bytes shares its key with
        // others, whose rows it would touch.
        if path.to_str().is_none() {
            return Ok(());
        }
        let stat = std::fs::symlink_metadata(path);
        let failure = stat.as_ref().err().map(std::io::Error::kind);
        let gone = failure.is_some_and(crate::paths::is_absent);
        // A lookup that failed otherwise leaves the path unread, and its rows stay.
        self.outcome.unread |=
            failure.is_some_and(|kind| !gone && kind != std::io::ErrorKind::PermissionDenied);
        let metadata = stat.ok();
        let is_dir = metadata.as_ref().is_some_and(|m| m.is_dir());
        let recorded = state.recorded(path)?;
        let judged = recorded.filter(|_| !self.forced);
        let out_of_scope = if judged.is_none() {
            self.scope.walk_skips(path, is_dir)
        } else {
            self.scope.excluded(path, is_dir)
        };
        if out_of_scope && recorded.is_none() {
            // makepkg extracts `src/` before it makes `pkg/`: the second folder makes
            // the pair a build, whose sources were indexed meanwhile.
            let sources = path.with_file_name("src");
            if is_dir
                && path.file_name().is_some_and(|name| name == "pkg")
                && state.contains(&sources)?
                && self.scope.walk_skips(&sources, true)
                && evict(
                    self.names.writer()?,
                    self.f,
                    state,
                    watches,
                    &sources,
                    false,
                    &mut self.offline_sources,
                )?
            {
                self.outcome.removed();
            }
            return Ok(());
        }
        // An excluded path is evicted like a vanished one: rules that changed must
        // take out what was indexed before they covered it.
        if let Some(metadata) = metadata.filter(|_| !out_of_scope) {
            return self.present(watches, state, path, &metadata, judged);
        }
        if recorded.is_some()
            && (gone || out_of_scope)
            && evict(
                self.names.writer()?,
                self.f,
                state,
                watches,
                path,
                gone,
                &mut self.offline_sources,
            )?
        {
            self.outcome.removed();
        }
        // Otherwise never catalogued, or not readable now (EACCES, EIO on a disk
        // going away), which is no evidence to drop its rows on.
        Ok(())
    }

    fn present(
        &mut self,
        watches: &mut Watches,
        state: &mut State,
        path: &Path,
        metadata: &std::fs::Metadata,
        mut recorded: Option<(i64, u64)>,
    ) -> Result<()> {
        // A folder renamed over a listed one can match its time and size, since a
        // small ext4 folder is one block: the inode tells them apart, and the old
        // folder's rows leave before the new one is read. A source has no row of its own.
        if watches.listed_as_other(path, metadata)?
            || (recorded.is_none() && self.may_leave_sources(watches, path, metadata)?)
        {
            let evicted = evict(
                self.names.writer()?,
                self.f,
                state,
                watches,
                path,
                false,
                &mut self.offline_sources,
            )?;
            if !evicted {
                // Somebody may put files in the folder left there.
                if metadata.is_dir() {
                    let subtree_outcome = self.walk_folder(watches, state, path)?;
                    self.outcome.absorb(subtree_outcome);
                }
                return Ok(());
            }
            self.outcome.removed();
            recorded = None;
        }
        let (mtime, size) = catalogue::meta_pair(metadata);
        // A folder made readable (chmod, chown) only moved its change time.
        let reopened = metadata.is_dir() && watches.unreadable.contains(path);
        if recorded == Some((mtime, size)) && !reopened {
            return Ok(());
        }
        if scan::name_doc_stale(recorded, mtime) {
            scan::upsert_path(self.names.writer()?, self.f, path, Some(metadata))?;
            self.outcome.index_changed = true;
        }
        state.set(path, mtime, size);
        self.outcome.state_changed = true;
        let own_pass =
            recorded.is_some() && self.watched.is_some_and(|watched| watched.contains(path));
        if metadata.is_dir() && !own_pass {
            let subtree_outcome = self.walk_folder(watches, state, path)?;
            self.outcome.absorb(subtree_outcome);
        }
        Ok(())
    }

    /// Whether the sources of an earlier folder at `path` may still have rows: a rescan
    /// that ran while it was away dropped only the folder's own.
    fn may_leave_sources(
        &self,
        watches: &Watches,
        path: &Path,
        metadata: &std::fs::Metadata,
    ) -> Result<bool> {
        // A forced walk compares the whole tree anyway.
        Ok(!self.forced
            && metadata.is_dir()
            && crate::sources::configured().below(path).next().is_some()
            && !watches.dirs.contains(path)?)
    }

    /// Walk a new or moved-in folder. Each folder is watched before it is read, so an
    /// entry created during the walk is either read or reported. A forced walk unlists
    /// the folders it does not reach. The sources inside are walked too, those in a hidden
    /// folder included.
    fn walk_folder(
        &mut self,
        watches: &mut Watches,
        state: &mut State,
        path: &Path,
    ) -> Result<scan::ReconcileOutcome> {
        if self.forced {
            let writer = self.names.writer()?;
            return watches.relist([path], |watches| {
                scan::reconcile_folder(writer, self.f, state, path, &mut |dir| {
                    watches.watch(dir);
                })
            });
        }
        let mut outcome = self.walk_whole(watches, state, path)?;
        // Outermost first: one replaced takes along what was read of those inside it.
        for source in crate::sources::configured().below(path).rev() {
            let Ok(metadata) = std::fs::symlink_metadata(&source.path) else {
                continue;
            };
            if !source.is_available() {
                continue;
            }
            if watches.listed_as_other(&source.path, &metadata)?
                && evict(
                    self.names.writer()?,
                    self.f,
                    state,
                    watches,
                    &source.path,
                    false,
                    &mut self.offline_sources,
                )?
            {
                outcome.removed();
            }
            if !watches.dirs.contains(&source.path)? {
                outcome.absorb(self.walk_whole(watches, state, &source.path)?);
            }
        }
        Ok(outcome)
    }

    fn walk_whole(
        &mut self,
        watches: &mut Watches,
        state: &mut State,
        folder: &Path,
    ) -> Result<scan::ReconcileOutcome> {
        watches.watch(folder);
        scan::reconcile_subtree_inline(
            self.names.writer()?,
            self.f,
            state,
            self.scope,
            folder,
            &mut |dir| {
                watches.watch(dir);
            },
        )
    }
}

/// Drop a catalogued path that vanished or left the scope, with its tree. What it held
/// of an unplugged removable or network source stays, and `false` tells that all of it
/// does: an unmounted disk leaves its empty mount point at the path.
pub(super) fn evict(
    writer: &IndexWriter,
    f: &Fields,
    state: &mut State,
    watches: &mut Watches,
    path: &Path,
    gone: bool,
    offline_sources: &mut OfflineSources,
) -> Result<bool> {
    if offline_sources.is_retained_offline(path) {
        return Ok(false);
    }
    // A folder moved away, to the trash included, is one event naming the
    // folder and none for what it held: its whole tree goes.
    let offline = offline_sources.below(path);
    if offline.is_empty() {
        scan::delete_tree(writer, f, path);
    } else {
        crate::index::delete_except(writer, f.path, Some(path), &offline)?;
    }
    state.remove_tree_except(path, &offline);
    // notify drops the watches of a deleted or moved folder itself.
    if gone {
        watches.dirs.remove_tree(path);
    } else {
        watches.forget_tree(path);
    }
    Ok(true)
}
