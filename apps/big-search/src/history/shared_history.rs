//! The versions store as every thread holds it: one lock, never held while the
//! filesystem is asked about a document, so a network share that stops answering
//! holds up only who asked about its files. The undo of a restore is the
//! exception.
//!
//! A step that writes what the filesystem said reads the document's row first
//! and starts over when another thread changed that row meanwhile.

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};

use super::disk::{FileIdentity, clone_file, identity};
use super::eligibility::eligible_metadata;
use super::missing::is_below_link;
use super::store::{BEHIND_LINK, Kept};
use super::{History, Reason, SaveOutcome, Version, VersionToCopy, not_kept_error, state_of};

/// The one versions store of the process. Whether this disk can share blocks
/// and whether space ran out are learned by writing a version, so a second
/// store would know neither.
#[derive(Clone)]
pub struct SharedHistory(pub(super) Arc<Mutex<History>>);

/// A document as the filesystem showed it while the store's lock was free.
struct Judged {
    /// The row at its path, read before the filesystem was asked.
    kept: Option<Kept>,
    metadata: std::fs::Metadata,
    file: FileIdentity,
}

/// Why no version of a document can be kept now.
enum Refused {
    /// The file earns none.
    File(&'static str),
    Store(&'static str),
}

impl SharedHistory {
    pub fn new(history: History) -> Self {
        Self(Arc::new(Mutex::new(history)))
    }

    /// The store, also after a thread panicked holding it: SQLite rolls back the
    /// transaction, the next start's sweep removes rows whose objects are gone,
    /// and the next step sets the flags again.
    pub fn lock(&self) -> MutexGuard<'_, History> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The earlier versions of one document, newest first, without the state the
    /// document is in now.
    ///
    /// The document is the first of `spellings` that has versions. One counted
    /// missing answers only when the others have none, one behind a link last.
    pub fn versions(&self, spellings: &[impl AsRef<Path>]) -> Result<Vec<Version>> {
        let Some((path, kept)) = self.lock().kept_versions(spellings)? else {
            return Ok(Vec::new());
        };
        let live = std::fs::metadata(path)
            .ok()
            .map(|metadata| state_of(&metadata));
        Ok(kept
            .into_iter()
            .filter(|(_, state)| Some(*state) != live)
            .map(|(version, _)| version)
            .collect())
    }

    /// Keep the state `path` is in now, if it earns a version.
    ///
    /// [`SaveOutcome::NotKept`] is the ordinary answer for a file that is not a
    /// document, has not changed, or lives on a disk that cannot share blocks.
    /// Before a restore, a state that cannot be kept is an error, since the caller
    /// is about to overwrite it.
    ///
    /// # Errors
    ///
    /// Returns an error when the versions database or store cannot be written, unless
    /// only the record of a save failed ([`SaveOutcome::Busy`]), and before a restore
    /// when the current state exists but cannot be kept.
    pub fn save_version(&self, path: &Path, reason: Reason) -> Result<SaveOutcome> {
        if reason == Reason::BeforeRestore {
            return self.save_undo(path);
        }
        let mut batch = VersionBatch::new(self);
        match batch.copy(path)? {
            Some(outcome) => Ok(outcome),
            None => batch.record().remove(0),
        }
    }

    /// A restore keeps its undo whatever the settings say about git: this store
    /// already holds the version being put back.
    fn save_undo(&self, path: &Path) -> Result<SaveOutcome> {
        loop {
            let judged = match self.judge(path)? {
                Ok(judged) => judged,
                Err(Refused::File(_)) if !holds_something(path) => return Ok(SaveOutcome::NotKept),
                Err(Refused::File(why) | Refused::Store(why)) => return Err(not_kept_error(why)),
            };
            let metadata = judged.metadata.clone();
            let mut store = self.lock();
            if store.row_at(path)? != judged.kept {
                continue;
            }
            let Some(version) = store.prepare_version(
                path,
                judged.kept,
                judged.metadata,
                judged.file,
                Reason::BeforeRestore,
            )?
            else {
                drop(store);
                return if changed_since(path, &metadata) {
                    Err(not_kept_error("it was saved again meanwhile"))
                } else {
                    Ok(SaveOutcome::NotKept)
                };
            };
            // Under the lock: the worker's sweep at a start deletes objects
            // without a row, which this undo is until it is recorded.
            let copied = clone_file(path, &version.metadata, &version.object);
            return store.finish_version(version, copied);
        }
    }

    /// What `path` holds beside the row it has, or why no version of it can be kept.
    fn judge(&self, path: &Path) -> Result<std::result::Result<Judged, Refused>> {
        let kept = self.lock().row_at(path)?;
        let metadata = match eligible_metadata(path) {
            Ok(metadata) => metadata,
            Err(why) => return Ok(Err(Refused::File(why))),
        };
        let refusal = self.lock().refusal(&metadata);
        if let Some(why) = refusal {
            return Ok(Err(Refused::Store(why)));
        }
        let file = identity(path, &metadata).with_context(|| format!("read {}", path.display()))?;
        Ok(Ok(Judged {
            kept,
            metadata,
            file,
        }))
    }

    /// Refuse a restore through `spelled`, which leads to `resolved` now, when the
    /// versions listed are those kept under `spelled` and `resolved` holds a file:
    /// the restore could write a version of one document over another.
    ///
    /// # Errors
    ///
    /// Returns an error naming both paths when refused, and when the versions
    /// database or `resolved` cannot be read.
    pub fn check_restore_through(&self, spelled: &Path, resolved: &Path) -> Result<()> {
        let answers_for_spelled = match &self.lock().conn {
            Some(conn) => super::store::first_stored(conn, &[spelled, resolved])?
                .is_some_and(|(_, path)| path == spelled),
            None => false,
        };
        if !answers_for_spelled {
            return Ok(());
        }
        match std::fs::symlink_metadata(resolved) {
            Ok(_) => anyhow::bail!(
                "{} leads to {} now, and nothing shows it is the file its versions were kept from",
                spelled.display(),
                resolved.display()
            ),
            Err(error) if crate::paths::is_absent(error.kind()) => Ok(()),
            Err(error) => Err(error).with_context(|| format!("read {}", resolved.display())),
        }
    }

    /// Forget the versions of one document, also from a store turned off: every row
    /// kept under or parked from one of `spellings` or `file_at`, and every row
    /// recorded for the file at `file_at`.
    pub fn forget(&self, spellings: &[impl AsRef<Path>], file_at: Option<&Path>) -> Result<()> {
        let file = file_at.map(identity_at).transpose()?.flatten();
        self.lock().forget(spellings, file_at, file)
    }

    /// Keep the history of a renamed document, or of every document in a renamed
    /// folder, under the new name.
    ///
    /// Only the kernel's event holds both names: a save after the rename replaces
    /// the inode, which leaves nothing to match the document by.
    pub fn note_rename(&self, from: &Path, to: &Path) -> Result<()> {
        let (moved, at_destination) = self.lock().rows_met_by_rename(from, to)?;
        let arrival = std::fs::symlink_metadata(to);
        // What arrived at `to` may have been renamed again, which is heard next.
        let left_again = arrival.is_err();
        let link_arrived = arrival.is_ok_and(|metadata| metadata.is_symlink());
        let mut linked_folders = HashMap::new();
        let mut settled = Vec::new();
        // Only what replaced `to` itself hides these rows: a link inside a folder
        // that arrived does not.
        for kept in at_destination {
            if link_arrived || (left_again && kept.missing_since == Some(BEHIND_LINK)) {
                settled.push((kept, Some(BEHIND_LINK)));
            }
        }
        for (kept, path) in moved {
            let metadata = std::fs::symlink_metadata(&path);
            if metadata.as_ref().is_ok_and(std::fs::Metadata::is_symlink)
                || is_below_link(&path, &mut linked_folders)
                || (left_again && kept.missing_since == Some(BEHIND_LINK))
            {
                settled.push((kept, Some(BEHIND_LINK)));
            } else if metadata.is_ok_and(|metadata| kept.records(&metadata)) {
                settled.push((kept, None));
            }
        }
        self.lock().note_rename(from, to, settled)
    }

    /// Settle the row at `path` once the watcher heard a change there, before its
    /// version is due: the file there is the row's document saved again, unless that
    /// document was found gone, which parks the row.
    pub fn note_change(&self, path: &Path) -> Result<()> {
        loop {
            let Some(kept) = self.lock().row_at(path)? else {
                return Ok(());
            };
            let Ok(metadata) = std::fs::symlink_metadata(path) else {
                return Ok(());
            };
            if !metadata.is_file() {
                return Ok(());
            }
            if kept.records(&metadata) {
                self.lock().gone.remove(&kept.id);
                return Ok(());
            }
            let file =
                identity(path, &metadata).with_context(|| format!("read {}", path.display()))?;
            let mut store = self.lock();
            if store.row_at(path)?.as_ref() == Some(&kept) {
                store.gone.remove(&kept.id);
                return store.settle_row(&kept, file);
            }
        }
    }
}

/// Saved documents copied one by one, whose versions are recorded together. The
/// finished copies not recorded are removed when it is dropped, also by a panic.
pub struct VersionBatch<'store> {
    history: &'store SharedHistory,
    copies: Vec<VersionToCopy>,
}

impl<'store> VersionBatch<'store> {
    pub fn new(history: &'store SharedHistory) -> Self {
        Self {
            history,
            copies: Vec::new(),
        }
    }

    /// Copy the state `path` is in now, or say why [`Self::record`] has nothing to
    /// record for it. A batch takes each path once: a second copy of the same state
    /// would become a second version.
    ///
    /// # Errors
    ///
    /// Returns an error when the document cannot be read, or the versions database
    /// cannot be read or written.
    pub fn copy(&mut self, path: &Path) -> Result<Option<SaveOutcome>> {
        let git = self.history.lock().git;
        if git.keeps_history_of(path) {
            return Ok(Some(SaveOutcome::NotKept));
        }
        loop {
            let Ok(judged) = self.history.judge(path)? else {
                return Ok(Some(SaveOutcome::NotKept));
            };
            let mut store = self.history.lock();
            if store.row_at(path)? != judged.kept {
                continue;
            }
            let Some(version) = store.prepare_version(
                path,
                judged.kept,
                judged.metadata,
                judged.file,
                Reason::Saved,
            )?
            else {
                return Ok(Some(SaveOutcome::NotKept));
            };
            // At idle priority the copy can wait a long time, and a file manager's
            // request must not wait with it.
            drop(store);
            let copied = clone_file(path, &version.metadata, &version.object);
            if copied.is_ok() {
                self.copies.push(version);
                return Ok(None);
            }
            return self
                .history
                .lock()
                .finish_version(version, copied)
                .map(Some);
        }
    }

    /// Record the copies, with one outcome for each in the order they were made. When
    /// the versions database cannot be written, each is [`SaveOutcome::Busy`], or
    /// [`SaveOutcome::NotKept`] if its document was forgotten meanwhile. An error is
    /// the refusal of that version alone.
    pub fn record(mut self) -> Vec<Result<SaveOutcome>> {
        if self.copies.is_empty() {
            return Vec::new();
        }
        let mut store = self.history.lock();
        store
            .record_copies(&mut self.copies)
            .unwrap_or_else(|error| {
                log::warn!("could not record {} versions: {error:#}", self.copies.len());
                self.copies
                    .drain(..)
                    .map(|version| {
                        let forgotten = !store.copying.contains_key(&version.name);
                        store.discard_copy(&version);
                        Ok(if forgotten {
                            SaveOutcome::NotKept
                        } else {
                            SaveOutcome::Busy
                        })
                    })
                    .collect()
            })
    }
}

impl Drop for VersionBatch<'_> {
    fn drop(&mut self) {
        if self.copies.is_empty() {
            return;
        }
        let mut store = self.history.lock();
        for version in &self.copies {
            store.discard_copy(version);
        }
    }
}

pub(super) fn identity_at(path: &Path) -> Result<Option<FileIdentity>> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(None);
    };
    match identity(path, &metadata) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Whether a restore over `path` would lose something.
fn holds_something(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file() || metadata.len() > 0)
}

fn changed_since(path: &Path, judged: &std::fs::Metadata) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|now| now.ino() != judged.ino() || state_of(&now) != state_of(judged))
}
