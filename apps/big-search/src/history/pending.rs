//! The documents waiting for their version: each until it has been quiet, under the name
//! a rename heard meanwhile gave it.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use super::disk::FileIdentity;
use super::shared_history::identity_at;
use crate::paths;

/// Quiet time before a version is written, so the repeated writes of an autosave
/// make one.
pub(super) const QUIET_PERIOD: std::time::Duration = std::time::Duration::from_secs(3);
/// Further tries for a document found busy or gone unheard, or whose version could
/// not be recorded, a quiet period apart. Together they last a minute, past the 45
/// seconds a program may keep a lease the kernel asks back
/// (`/proc/sys/fs/lease-break-time`).
const BUSY_RETRIES: u32 = 20;

pub(super) struct Due {
    pub(super) path: PathBuf,
    retries: u32,
    /// The file that was at the path when the wait began, if any.
    file: Option<FileIdentity>,
}

impl Due {
    /// Whether the file saved is not at the path any more, though nothing was
    /// heard: its rename, its deletion or the save that replaced it is heard next.
    pub(super) fn has_left(&self) -> bool {
        self.file.is_some() && file_at(&self.path) != self.file
    }
}

struct Wait {
    until: std::time::Instant,
    retries: u32,
    file: Option<FileIdentity>,
    /// What was heard leaving since: the document or a folder above it.
    left: Option<PathBuf>,
}

impl Wait {
    /// The document waited for at `path`, none once it was heard leaving,
    /// unless its file is back.
    fn into_due(self, path: PathBuf) -> Option<Due> {
        let is_back = || self.file.is_some() && file_at(&path) == self.file;
        (self.left.is_none() || is_back()).then_some(Due {
            path,
            retries: self.retries,
            file: self.file,
        })
    }
}

fn file_at(path: &Path) -> Option<FileIdentity> {
    identity_at(path).ok().flatten()
}

/// The documents waiting for their version, and until when.
pub(super) struct Pending {
    /// In path order, so that a folder's documents are found together.
    deadlines: BTreeMap<PathBuf, Wait>,
    /// A file was turned away since `run_worker` last asked for them again.
    pub(super) refused: bool,
    limit: usize,
}

impl Pending {
    /// Most files waiting at once, or unpacking an archive would grow the map
    /// with it.
    pub(super) const LIMIT: usize = 4096;

    pub(super) fn new() -> Self {
        Self {
            deadlines: BTreeMap::new(),
            refused: false,
            limit: Self::LIMIT,
        }
    }

    /// Pushes the file's deadline forward, so an editor's autosaves make one version.
    pub(super) fn note(&mut self, path: PathBuf, wait: std::time::Duration) {
        self.wait_until(path, std::time::Instant::now() + wait);
    }

    pub(super) fn wait_until(&mut self, path: PathBuf, until: std::time::Instant) {
        if self.deadlines.len() >= self.limit && !self.deadlines.contains_key(&path) {
            self.refused = true;
            return;
        }
        let wait = Wait {
            until,
            retries: BUSY_RETRIES,
            file: file_at(&path),
            left: None,
        };
        self.deadlines.insert(path, wait);
    }

    pub(super) fn retry(&mut self, document: Due) {
        let Some(retries) = document.retries.checked_sub(1) else {
            log::warn!(
                "no version of {} after {BUSY_RETRIES} more tries",
                document.path.display()
            );
            return;
        };
        let wait = Wait {
            until: std::time::Instant::now() + QUIET_PERIOD,
            retries,
            file: document.file,
            left: None,
        };
        self.deadlines.insert(document.path, wait);
    }

    /// Give up what waits at `left` or below it, unless its rename is heard before
    /// the deadline: a file there by then would be another one that arrived since.
    pub(super) fn note_gone(&mut self, left: &Path) {
        for (_, wait) in self
            .deadlines
            .range_mut::<Path, _>((Bound::Included(left), Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(left))
        {
            wait.left.get_or_insert_with(|| left.to_path_buf());
        }
    }

    /// Keeps each deadline, and returns that of the document renamed itself.
    pub(super) fn follow_rename(&mut self, from: &Path, to: &Path) -> Option<std::time::Instant> {
        let below: Vec<PathBuf> = self
            .deadlines
            .range::<Path, _>((Bound::Included(from), Bound::Unbounded))
            .map(|(path, _)| path)
            .take_while(|path| path.starts_with(from))
            .cloned()
            .collect();
        let mut renamed = None;
        for path in below {
            let (Some(mut wait), Some(moved)) = (
                self.deadlines.remove(&path),
                paths::after_rename(&path, from, to),
            ) else {
                continue;
            };
            // A document deleted before its folder moved did not arrive with it.
            if wait.left.take().is_none_or(|left| left == from) && super::may_be_a_document(&moved)
            {
                if path == from {
                    renamed = Some(wait.until);
                }
                // Another file may have had the old name when the save was heard.
                wait.file = file_at(&moved).or(wait.file);
                self.deadlines.insert(moved, wait);
            }
        }
        renamed
    }

    /// Whether a page of the catalogue fits beside the saves heard meanwhile.
    pub(super) fn has_room(&self) -> bool {
        self.deadlines.len() < self.limit / 2
    }

    pub(super) fn next_due(&self) -> Option<std::time::Instant> {
        self.deadlines.values().map(|wait| wait.until).min()
    }

    /// Documents due, oldest first. Each is removed as the iterator yields it, so
    /// a batch that runs out of time leaves the rest queued.
    pub(super) fn due(&mut self) -> impl Iterator<Item = Due> + '_ {
        let now = std::time::Instant::now();
        let mut due: Vec<_> = self
            .deadlines
            .iter()
            .filter(|(_, wait)| wait.until <= now)
            .map(|(path, wait)| (path.clone(), wait.until))
            .collect();
        due.sort_unstable_by(|(left_path, left_deadline), (right_path, right_deadline)| {
            left_deadline
                .cmp(right_deadline)
                .then_with(|| left_path.cmp(right_path))
        });
        due.into_iter()
            .filter_map(|(path, _)| self.deadlines.remove(&path)?.into_due(path))
    }

    /// Everything still waiting, latest deadline first: the saves just heard come
    /// before what the pass over the catalogue queued. No event follows, so
    /// another file at a path counts as its document saved again.
    pub(super) fn into_latest_first(self) -> impl Iterator<Item = Due> {
        let mut waiting: Vec<_> = self.deadlines.into_iter().collect();
        waiting.sort_unstable_by_key(|(_, wait)| std::cmp::Reverse(wait.until));
        waiting
            .into_iter()
            .filter_map(|(path, wait)| wait.into_due(path))
            .map(|document| Due {
                file: None,
                ..document
            })
    }
}

impl Default for Pending {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::history) fn due_paths(pending: &mut Pending) -> Vec<PathBuf> {
        pending.due().map(|document| document.path).collect()
    }

    pub(in crate::history) fn end_wait(pending: &mut Pending, path: &Path) {
        let wait = pending.deadlines.get_mut(path).unwrap();
        wait.until = std::time::Instant::now();
    }

    #[test]
    fn busy_document_given_up() {
        let mut pending = Pending::new();
        pending.note("a".into(), std::time::Duration::ZERO);
        for _ in 0..BUSY_RETRIES {
            let document = pending.due().next().unwrap();
            pending.retry(document);
            assert_eq!(pending.due().count(), 0, "tried again at once");
            end_wait(&mut pending, Path::new("a"));
        }
        let document = pending.due().next().unwrap();
        pending.retry(document);
        assert!(pending.deadlines.is_empty());
    }

    #[test]
    fn partial_batch_keeps_unvisited_paths() {
        let mut pending = Pending::new();
        for name in ["a", "b", "c"] {
            pending.note(name.into(), std::time::Duration::ZERO);
        }
        let first = pending.due().next().unwrap().path;
        let rest = due_paths(&mut pending);
        assert_eq!(rest.len(), 2);
        assert!(!rest.contains(&first));
        assert!(pending.deadlines.is_empty());
    }

    #[test]
    fn zero_budget_keeps_ready_paths() {
        let mut pending = Pending::new();
        pending.note("a".into(), std::time::Duration::ZERO);
        pending.note("b".into(), std::time::Duration::ZERO);
        drop(pending.due());
        assert_eq!(pending.due().count(), 2);
    }

    #[test]
    fn due_paths_run_oldest_first() {
        let mut pending = Pending::new();
        let now = std::time::Instant::now();
        let oldest = now.checked_sub(std::time::Duration::from_secs(2)).unwrap();
        let future = now + std::time::Duration::from_secs(60);
        for (path, until) in [("newest", now), ("oldest", oldest), ("future", future)] {
            pending.wait_until(path.into(), until);
        }
        assert_eq!(pending.next_due(), Some(oldest));
        assert_eq!(pending.due().next().unwrap().path, PathBuf::from("oldest"));
        assert_eq!(due_paths(&mut pending), [PathBuf::from("newest")]);
        assert!(pending.deadlines.contains_key(Path::new("future")));
    }

    #[test]
    fn later_save_keeps_its_debounce() {
        let mut pending = Pending::new();
        pending.note("a".into(), std::time::Duration::ZERO);
        pending.note("b".into(), std::time::Duration::ZERO);
        assert_eq!(pending.due().next().unwrap().path, PathBuf::from("a"));
        pending.note("b".into(), std::time::Duration::from_secs(60));
        assert_eq!(pending.due().count(), 0);
        assert_eq!(pending.deadlines.len(), 1);
    }

    #[test]
    fn unvisited_paths_keep_queue_capacity() {
        let mut pending = Pending::new();
        pending.limit = 2;
        pending.note("a".into(), std::time::Duration::ZERO);
        pending.note("b".into(), std::time::Duration::ZERO);
        drop(pending.due());
        pending.note("c".into(), std::time::Duration::ZERO);
        assert_eq!(
            due_paths(&mut pending),
            [PathBuf::from("a"), PathBuf::from("b")]
        );
        assert!(pending.deadlines.is_empty());
    }
}
