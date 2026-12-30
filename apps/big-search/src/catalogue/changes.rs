//! The paths the name catalogue gained, updated or lost since the watcher last asked,
//! so the content pass reads those files instead of comparing the whole catalogue with
//! the content rows.
use super::{NAME_NAMESPACE, PendingChange, RemovedTree, State};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Past it the caller compares the whole catalogue.
pub(crate) const MAX_LISTED: usize = 4096;

#[derive(Default)]
pub(crate) struct Changes {
    /// Recorded or updated.
    pub set: Vec<PathBuf>,
    /// Dropped, or replaced by what `set` lists at the same path.
    pub gone: Vec<PathBuf>,
    /// Over [`MAX_LISTED`] changes, or the catalogue was cleared: any path may have
    /// changed.
    pub overflow: bool,
    /// Files that may hold text among the paths an overflow left out. One saved again
    /// counts again.
    pub unlisted_texts: usize,
    /// Paths left that `gone` does not list: those below a folder it lists, or every one
    /// of an overflow.
    pub tree_removed: bool,
}

impl Changes {
    fn record(
        &mut self,
        pending: &HashMap<String, PendingChange>,
        removed_trees: &[RemovedTree],
        cleared: bool,
    ) {
        self.tree_removed |= cleared || !removed_trees.is_empty();
        let listed = self.set.len() + self.gone.len() + pending.len() + removed_trees.len();
        self.overflow |= cleared || listed > MAX_LISTED;
        if self.overflow {
            self.tree_removed |= !self.gone.is_empty()
                || pending
                    .values()
                    .any(|change| matches!(change, PendingChange::Remove));
            let set = pending
                .iter()
                .filter(|(_, change)| matches!(change, PendingChange::Set(..)))
                .map(|(path, _)| Path::new(path));
            self.unlisted_texts += self
                .set
                .iter()
                .map(PathBuf::as_path)
                .chain(set)
                .filter(|path| crate::content::is_named_candidate(path))
                .count();
            self.set.clear();
            self.gone.clear();
            return;
        }
        for (path, change) in pending {
            match change {
                PendingChange::Set(..) => self.set.push(PathBuf::from(path)),
                PendingChange::Remove => self.gone.push(PathBuf::from(path)),
            }
        }
        // A folder that another took the place of is pending as set.
        let replaced = removed_trees
            .iter()
            .filter(|tree| matches!(pending.get(&tree.folder), Some(PendingChange::Set(..))));
        self.gone
            .extend(replaced.map(|tree| PathBuf::from(&tree.folder)));
    }
}

impl State {
    pub(crate) fn take_changes(&mut self) -> Changes {
        std::mem::take(&mut self.changes)
    }

    /// Call it only once the transaction of `persist` has committed.
    pub(super) fn note_changes(&mut self) {
        if self.namespace == NAME_NAMESPACE {
            self.changes.record(
                &self.pending,
                &self.removed_trees,
                self.clear_before_persist,
            );
        }
    }
}
