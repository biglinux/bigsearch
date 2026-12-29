//! The paths the name catalogue gained, updated or lost since the watcher last
//! asked, so the content pass reads those files instead of comparing the whole
//! catalogue with the content state.
use super::{NAME_NAMESPACE, PendingChange, State};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Most paths listed at once; past it the caller compares the whole catalogue.
pub(crate) const MAX_LISTED: usize = 4096;

#[derive(Default)]
pub(crate) struct Changes {
    /// Paths recorded or updated.
    pub set: Vec<PathBuf>,
    /// Paths dropped one by one.
    pub gone: Vec<PathBuf>,
    /// More changes than [`MAX_LISTED`], or the catalogue was cleared: any path
    /// may have changed.
    pub overflow: bool,
    /// Files that may hold text among the paths an overflow left out. One saved again
    /// counts again.
    pub unlisted_texts: usize,
    /// A folder left with everything under it, its paths unlisted.
    pub tree_removed: bool,
}

impl Changes {
    fn record(
        &mut self,
        pending: &HashMap<String, PendingChange>,
        removed_trees: &[String],
        cleared: bool,
    ) {
        self.tree_removed |= cleared || !removed_trees.is_empty();
        self.overflow |= cleared || self.set.len() + self.gone.len() + pending.len() > MAX_LISTED;
        if self.overflow {
            let set = pending
                .iter()
                .filter(|(_, change)| matches!(change, PendingChange::Set(..)))
                .map(|(path, _)| Path::new(path));
            self.unlisted_texts += self
                .set
                .iter()
                .map(PathBuf::as_path)
                .chain(set)
                .filter(|path| crate::content::is_extraction_candidate(path))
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
    }
}

impl State {
    /// What persists of the name catalogue changed since the last call.
    pub(crate) fn take_changes(&mut self) -> Changes {
        std::mem::take(&mut self.changes)
    }

    /// Called by `persist` once its transaction committed.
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
