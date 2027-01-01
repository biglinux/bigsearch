//! Earlier versions of the documents in the sources, kept as `FICLONE` copies
//! under the data folder. `shared_history` is what other modules call, `worker`
//! follows the watcher's events, `pending` holds the documents it waits for, `store`
//! is the schema, `disk` the copy, `eligibility` which files earn a version,
//! `departures` renames and deletions, `missing` the documents found gone, `orphans`
//! the copies that lost their record, `retention` what is dropped.
//!
//! A copy shares the live file's blocks until the next save, which most editors
//! make through a new file: each superseded version then costs its full size,
//! which is what the budget counts.
//!
//! A refused clone is never replaced by a byte copy, and nothing outside the data
//! folder is written: putting a version back is the caller's work.

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

mod departures;
mod disk;
mod eligibility;
mod missing;
mod orphans;
mod pending;
mod retention;
mod shared_history;
mod store;
#[cfg(test)]
mod tests;
mod worker;

pub(crate) use disk::{Refusal, identity};
pub(crate) use eligibility::may_be_a_document;
pub use missing::check_kept_paths;
pub use shared_history::{SharedHistory, VersionBatch};
pub use worker::{HistoryEvent, run_worker};

use crate::epoch::{epoch_nanos, now_secs};
use crate::sqlite;
use departures::Departure;
use disk::{FileIdentity, born, disk_capacity};
use eligibility::work_tree;
use store::{
    Kept, file_id_for_path, first_stored, is_live_session, kept_at, object_name, open_store, park,
    parked_from, prepare_store, rows_of_file,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Saved,
    /// The state a restore is about to overwrite.
    BeforeRestore,
}

impl Reason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::BeforeRestore => "before_restore",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "before_restore" => Self::BeforeRestore,
            _ => Self::Saved,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Kept,
    /// It earns no version, or the filesystem refused the copy.
    NotKept,
    /// Another program holds the file, or the version could not be recorded: a later
    /// try may keep it.
    Busy,
}

pub use big_indexd_client::Unavailable;

#[derive(Clone, Debug)]
pub struct Version {
    pub id: i64,
    pub saved_at: i64,
    pub size: u64,
    pub reason: Reason,
    /// The read-only file holding this version.
    pub object: PathBuf,
    /// The document's name when this version was written.
    pub was_named: Option<String>,
}

/// A document's content as a version records it: `(mtime_s, mtime_ns, size)`.
/// Nanoseconds tell two saves within one second apart.
type DocumentState = (i64, i64, i64);

type StatedVersion = (Version, DocumentState);

fn state_of(metadata: &std::fs::Metadata) -> DocumentState {
    (
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.len().cast_signed(),
    )
}

struct VersionToCopy {
    path: PathBuf,
    object: PathBuf,
    name: String,
    metadata: std::fs::Metadata,
    reason: Reason,
    /// Compared with the time of a restore during the copy.
    judged_at: Instant,
    saved_at: i64,
}

struct Recorded {
    outcome: SaveOutcome,
    /// The row whose older versions are due for thinning.
    thin: Option<i64>,
}

/// Delete a copy. The error keeps its row, so a later forget can try again.
fn remove_object(object: &Path) -> Result<()> {
    match std::fs::remove_file(object) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("remove {}", object.display()))
        }
        _ => Ok(()),
    }
}

fn not_kept_error(why: &'static str) -> anyhow::Error {
    anyhow::Error::msg(why).context("the current state was not kept")
}

#[expect(
    clippy::disallowed_methods,
    reason = "kept: a refusal lasts this run, on one mount"
)]
fn device(metadata: &std::fs::Metadata) -> u64 {
    metadata.dev()
}

#[derive(Clone, Copy)]
struct GitPolicy {
    skip_repositories: bool,
    respect_gitignore: bool,
}

impl GitPolicy {
    /// Whether git or Jujutsu, not this store, looks after `path`. Reads the
    /// ignore files above it, which waits while another process holds a lease on one.
    fn keeps_history_of(self, path: &Path) -> bool {
        (self.skip_repositories || self.respect_gitignore)
            && work_tree(path).is_some()
            && (self.skip_repositories || crate::scan::repo_ignored(path, false))
    }
}

pub struct History {
    conn: Option<Connection>,
    objects: PathBuf,
    /// Why this store can keep nothing, once known.
    unavailable: Option<Unavailable>,
    /// Devices that share no blocks with the store: trying again costs an `open` per
    /// file, slow on a network folder.
    hopeless_devices: Vec<u64>,
    budget_bytes: u64,
    keep_versions: u32,
    keep_days: u32,
    /// Set when space ran out, cleared by the next successful eviction.
    paused_for_space: bool,
    /// The store was opened, maybe with a lower budget, or a version was written since
    /// the budget was last enforced. Enforcing it sums the whole `versions` table, so
    /// housekeeping does it once per turn.
    budget_unchecked: bool,
    git: GitPolicy,
    /// When this run opened the store, in the nanoseconds [`born`] counts in: a
    /// file born before it may have reached its path while nothing watched.
    started_at: i64,
    /// Rows whose document was heard leaving its path, until a file is heard or
    /// kept there: an editor may delete the original before it saves.
    gone: HashMap<i64, Departure>,
    restored: HashMap<i64, Instant>,
    /// The row each copy not recorded yet was judged for, by the copy's name. A forget
    /// that erases the row removes the entry, since SQLite may reuse its id.
    copying: HashMap<String, i64>,
}

impl History {
    /// Open the store. One that is turned off or cannot be opened is returned
    /// disabled, so the service runs without versions.
    pub fn open(settings: &big_search_config::FileHistory) -> Self {
        let objects = crate::paths::history_dir().join("objects");
        let store = |conn, unavailable, budget_bytes| Self {
            conn,
            objects: objects.clone(),
            unavailable,
            hopeless_devices: Vec::new(),
            budget_bytes,
            keep_versions: settings.keep_versions,
            keep_days: settings.keep_days,
            paused_for_space: false,
            budget_unchecked: true,
            git: GitPolicy {
                skip_repositories: settings.skip_git_repositories,
                respect_gitignore: settings.respect_gitignore,
            },
            started_at: epoch_nanos(SystemTime::now()).unwrap_or(0),
            gone: HashMap::new(),
            restored: HashMap::new(),
            copying: HashMap::new(),
        };
        let disabled = |reason| store(None, Some(reason), 0);
        if !settings.enabled {
            return disabled(Unavailable::Disabled);
        }
        if is_live_session() {
            return disabled(Unavailable::LiveSession);
        }
        let db = crate::paths::history_db_path();
        let opened = prepare_store(&objects).and_then(|()| open_store(&db));
        let conn = match opened {
            Ok(conn) => conn,
            Err(error) => {
                log::warn!("file history disabled: {error:#}");
                return disabled(if error.is::<sqlite::OtherFormat>() {
                    Unavailable::NewerStore
                } else {
                    Unavailable::StoreFailed
                });
            }
        };
        let disk = disk_capacity(&crate::paths::data_dir())
            .map(|capacity| capacity.total_bytes)
            .unwrap_or(0);
        store(
            Some(conn),
            None,
            big_search_config::history_budget_bytes(settings.max_total_gib, disk),
        )
    }

    /// Why no document can have versions here, as far as the store has tried.
    pub const fn unavailable(&self) -> Option<Unavailable> {
        self.unavailable
    }

    /// [`Self::unavailable`], or that `file` is on a disk that shares no blocks with
    /// the store.
    pub(crate) fn unavailable_for(&self, file: Option<&std::fs::Metadata>) -> Option<Unavailable> {
        self.unavailable.or_else(|| {
            file.is_some_and(|file| self.hopeless_devices.contains(&device(file)))
                .then_some(Unavailable::NoReflink)
        })
    }

    pub(crate) const fn is_paused_for_space(&self) -> bool {
        self.paused_for_space
    }

    /// Erase every version, those of a store turned off too.
    ///
    /// Objects go before rows: on a full disk a `DELETE` needs the space they
    /// free, and the sweep of the next start removes the rows a crash leaves behind.
    pub(crate) fn forget_everything(&mut self) -> Result<()> {
        let Some(conn) = &self.conn else {
            match std::fs::remove_dir_all(&self.objects) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(error)
                        .with_context(|| format!("remove {}", self.objects.display()));
                }
                _ => {}
            }
            let db = crate::paths::history_db_path();
            for suffix in ["", "-wal", "-shm"] {
                let mut file = db.clone().into_os_string();
                file.push(suffix);
                match std::fs::remove_file(&file) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                        return Err(error).with_context(|| format!("remove {}", db.display()));
                    }
                    _ => {}
                }
            }
            log::info!("every kept version was forgotten");
            return Ok(());
        };
        let every_row: Vec<i64> = conn
            .prepare("SELECT id FROM files")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let erased = self.erase_rows(conn, &every_row);
        self.copying.clear();
        let nameless_erased = self.erase_nameless(conn);
        sqlite::erase_deleted_rows(conn)?;
        erased.and(nameless_erased)?;
        self.paused_for_space = false;
        log::info!("every kept version was forgotten");
        Ok(())
    }

    /// [`SharedHistory::forget`], given the identity of the file at `file_at`.
    fn forget(
        &mut self,
        spellings: &[impl AsRef<Path>],
        file_at: Option<&Path>,
        file: Option<FileIdentity>,
    ) -> Result<()> {
        let opened;
        let conn = match &self.conn {
            Some(conn) => conn,
            None => {
                let db = crate::paths::history_db_path();
                if !db.exists() {
                    // Any copy may be of this document.
                    return self.forget_everything();
                }
                opened = open_store(&db)?;
                &opened
            }
        };
        let paths: Vec<&Path> = spellings.iter().map(AsRef::as_ref).chain(file_at).collect();
        let mut file_ids = parked_from(conn, &paths)?;
        for path in &paths {
            file_ids.extend(file_id_for_path(conn, path)?);
        }
        if let Some(file) = file {
            file_ids.extend(rows_of_file(conn, file)?);
        }
        file_ids.sort_unstable();
        file_ids.dedup();
        let erased = self.erase_rows(conn, &file_ids);
        self.copying.retain(|_, id| !file_ids.contains(id));
        // One of them may be of this document.
        let nameless_erased = self.erase_nameless(conn);
        // Also when the rows went before, by housekeeping or by a forget that
        // failed here: the document's name must leave the disk too.
        sqlite::erase_deleted_rows(conn)?;
        erased.and(nameless_erased)
    }

    /// Delete these rows with their versions, objects first as in
    /// [`Self::forget_everything`]. A copy that cannot be deleted keeps its row and
    /// is the error returned, once the others are erased.
    fn erase_rows(&self, conn: &Connection, file_ids: &[i64]) -> Result<()> {
        let mut outcome = Ok(());
        let transaction = conn.unchecked_transaction()?;
        for &file_id in file_ids {
            let versions: Vec<(i64, String)> = transaction
                .prepare("SELECT id, object FROM versions WHERE file_id = ?1")?
                .query_map(params![file_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (id, name) in versions {
                match remove_object(&self.objects.join(name)) {
                    Ok(()) => {
                        transaction.execute("DELETE FROM versions WHERE id = ?1", params![id])?;
                    }
                    Err(error) => outcome = outcome.and(Err(error)),
                }
            }
            transaction.execute(
                "DELETE FROM files WHERE id = ?1
                    AND NOT EXISTS (SELECT 1 FROM versions WHERE file_id = ?1)",
                params![file_id],
            )?;
        }
        transaction.commit()?;
        outcome
    }

    /// Every version of the document that answers for `spellings`
    /// ([`first_stored`]), newest first with the state it holds, and its spelling.
    fn kept_versions<'a>(
        &self,
        spellings: &'a [impl AsRef<Path>],
    ) -> Result<Option<(&'a Path, Vec<StatedVersion>)>> {
        let Some(conn) = &self.conn else {
            return Ok(None);
        };
        let Some((file_id, path)) = first_stored(conn, spellings)? else {
            return Ok(None);
        };
        let mut statement = conn.prepare(
            "SELECT id, saved_at, size, reason, object, was_named, mtime_s, mtime_ns
               FROM versions WHERE file_id = ?1 ORDER BY saved_at DESC, id DESC",
        )?;
        let rows = statement.query_map(params![file_id], |row| {
            Ok((
                Version {
                    id: row.get(0)?,
                    saved_at: row.get(1)?,
                    size: row.get::<_, i64>(2)?.max(0) as u64,
                    reason: Reason::parse(&row.get::<_, String>(3)?),
                    object: self.objects.join(row.get::<_, String>(4)?),
                    was_named: row.get(5)?,
                },
                (row.get(6)?, row.get(7)?, row.get(2)?),
            ))
        })?;
        let versions = rows.collect::<rusqlite::Result<_>>()?;
        Ok(Some((path, versions)))
    }

    /// Why no version of this file can be kept now, whatever it holds.
    fn refusal(&self, metadata: &std::fs::Metadata) -> Option<&'static str> {
        if self.conn.is_none() {
            return Some("versions are turned off");
        }
        if self.unavailable_for(Some(metadata)).is_some() {
            return Some("this disk cannot share blocks");
        }
        self.paused_for_space
            .then_some("the disk is short of space")
    }

    /// The version to copy, or `None` when the state of `path` is kept already. `kept`
    /// is the row at `path`.
    fn prepare_version(
        &mut self,
        path: &Path,
        kept: Option<Kept>,
        metadata: std::fs::Metadata,
        file: FileIdentity,
        reason: Reason,
    ) -> Result<Option<VersionToCopy>> {
        let file_id = self.upsert_file(path, kept, &metadata, file)?;
        self.gone.remove(&file_id);
        if reason == Reason::BeforeRestore {
            self.restored.insert(file_id, Instant::now());
        }
        if self.matches_newest_version(file_id, &metadata)? {
            // Thinning spares the undo of a restore.
            if reason == Reason::BeforeRestore {
                self.mark_newest_as_the_undo(file_id)?;
            }
            return Ok(None);
        }
        let name = object_name()?;
        self.copying.insert(name.clone(), file_id);
        Ok(Some(VersionToCopy {
            object: self.objects.join(&name),
            name,
            path: path.to_path_buf(),
            metadata,
            reason,
            judged_at: Instant::now(),
            saved_at: now_secs(),
        }))
    }

    /// Record a version whose copy was attempted, or remove the copy.
    fn finish_version(
        &mut self,
        version: VersionToCopy,
        copied: std::result::Result<(), Refusal>,
    ) -> Result<SaveOutcome> {
        let before_restore = version.reason == Reason::BeforeRestore;
        if let Err(refusal) = copied {
            self.discard_copy(&version);
            let (outcome, why) = match refusal {
                Refusal::Busy => (SaveOutcome::Busy, "it is busy, try again later"),
                Refusal::Store(_) | Refusal::Device | Refusal::File | Refusal::OutOfSpace => {
                    (SaveOutcome::NotKept, "the copy was refused")
                }
            };
            self.note_refusal(&version.metadata, refusal);
            return if before_restore {
                Err(not_kept_error(why))
            } else {
                Ok(outcome)
            };
        }
        let mut copies = vec![version];
        let recorded = self.record_copies(&mut copies);
        for unrecorded in &copies {
            self.discard_copy(unrecorded);
        }
        let outcome = recorded?.remove(0)?;
        if before_restore && outcome != SaveOutcome::Kept {
            return Err(not_kept_error(
                "its versions were forgotten during the copy",
            ));
        }
        Ok(outcome)
    }

    /// No row leads to the copy, so no forget would reach it.
    fn discard_copy(&mut self, version: &VersionToCopy) {
        self.copying.remove(&version.name);
        let _ = std::fs::remove_file(&version.object);
    }

    /// Record `copies` in one transaction, because a version alone writes about three
    /// pages to the log and the next one changes them again. A copy that gets no row
    /// is removed.
    ///
    /// # Errors
    ///
    /// Returns an error when the transaction fails, and then `copies` still holds
    /// them all, unrecorded.
    fn record_copies(
        &mut self,
        copies: &mut Vec<VersionToCopy>,
    ) -> Result<Vec<Result<SaveOutcome>>> {
        let recorded = self.commit_copies(copies)?;
        let copies = std::mem::take(copies);
        for (version, recorded) in copies.iter().zip(&recorded) {
            if matches!(recorded, Ok(recorded) if recorded.outcome == SaveOutcome::Kept) {
                self.copying.remove(&version.name);
                self.budget_unchecked = true;
            } else {
                self.discard_copy(version);
            }
        }
        // Once the rows are committed, because this deletes files, and before the lock
        // is free, because a restore may be about to read one of them.
        for (version, recorded) in copies.iter().zip(&recorded) {
            if let Ok(Recorded {
                thin: Some(file_id),
                ..
            }) = recorded
                && let Err(error) = self.prune_file(*file_id, now_secs())
            {
                log::warn!(
                    "kept a version of {}, but could not thin its older ones: {error:#}",
                    version.path.display()
                );
                // Each try deletes a file first and may wait for a locked database:
                // the next save thins the others.
                break;
            }
        }
        Ok(recorded
            .into_iter()
            .map(|recorded| recorded.map(|recorded| recorded.outcome))
            .collect())
    }

    fn commit_copies(&self, copies: &[VersionToCopy]) -> Result<Vec<Result<Recorded>>> {
        let conn = self.conn.as_ref().expect("checked by the caller");
        // The write lock first: SQLite refuses to write after a read that another
        // process has written over since.
        let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let mut recorded = Vec::with_capacity(copies.len());
        for version in copies {
            match self.record_copy(version) {
                // SQLite rolled everything back by itself, as on a full disk. Any
                // other error undoes its own statement alone.
                Err(error) if transaction.is_autocommit() => return Err(error),
                row => recorded.push(row),
            }
        }
        transaction.commit()?;
        Ok(recorded)
    }

    /// Record a copy under the row its path has now, if that is the row it was judged
    /// for or records the copied file: during the copy a restore may have put a
    /// newer file in the row, or another document may have taken the path.
    fn record_copy(&self, version: &VersionToCopy) -> Result<Recorded> {
        let conn = self.conn.as_ref().expect("checked by the caller");
        let nowhere = Recorded {
            outcome: SaveOutcome::NotKept,
            thin: None,
        };
        let Some(&judged_for) = self.copying.get(&version.name) else {
            return Ok(nowhere);
        };
        let Some(file_id) = kept_at(conn, &version.path)?
            .filter(|kept| kept.id == judged_for || kept.records(&version.metadata))
            .map(|kept| kept.id)
        else {
            return Ok(nowhere);
        };
        let before_restore = version.reason == Reason::BeforeRestore;
        let overtaken = !before_restore && self.restored_since(file_id, version.judged_at);
        if overtaken && self.matches_newest_version(file_id, &version.metadata)? {
            return Ok(nowhere);
        }
        // The undo of that restore holds a later state: the copy is dated before.
        let saved_at = version.saved_at - i64::from(overtaken);
        self.record_version(file_id, version, saved_at)?;
        // A restore is about to read one of the older versions: the next save thins
        // them.
        let thin = !before_restore && !overtaken;
        Ok(Recorded {
            outcome: SaveOutcome::Kept,
            thin: thin.then_some(file_id),
        })
    }

    fn mark_newest_as_the_undo(&self, file_id: i64) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        conn.execute(
            "UPDATE versions SET reason = ?2
              WHERE id = (SELECT id FROM versions WHERE file_id = ?1
                           ORDER BY saved_at DESC, id DESC LIMIT 1)",
            params![file_id, Reason::BeforeRestore.as_str()],
        )?;
        Ok(())
    }

    fn matches_newest_version(&self, file_id: i64, metadata: &std::fs::Metadata) -> Result<bool> {
        let Some(conn) = &self.conn else {
            return Ok(true);
        };
        let newest: Option<DocumentState> = conn
            .query_row(
                "SELECT mtime_s, mtime_ns, size FROM versions
                  WHERE file_id = ?1 ORDER BY saved_at DESC, id DESC LIMIT 1",
                params![file_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        Ok(newest == Some(state_of(metadata)))
    }

    /// The catalogue entries whose newest version has another `(mtime, size)`, or
    /// that have none. Times are in seconds, as the catalogue keeps them: a second
    /// save of the same size within one second waits for the next event.
    pub fn unkept(&self, entries: Vec<(PathBuf, i64, u64)>) -> Vec<PathBuf> {
        let Some(conn) = &self.conn else {
            return Vec::new();
        };
        // One read transaction for the page instead of one per document.
        let read = conn.unchecked_transaction();
        let newest = conn.prepare_cached(
            "SELECT v.mtime_s, v.size FROM files f JOIN versions v ON v.file_id = f.id
              WHERE f.current_path = ?1 ORDER BY v.saved_at DESC, v.id DESC LIMIT 1",
        );
        let (Ok(_read), Ok(mut newest)) = (read, newest) else {
            return entries.into_iter().map(|(path, _, _)| path).collect();
        };
        entries
            .into_iter()
            .filter(|(path, mtime, size)| {
                let kept = newest
                    .query_row(params![path.to_string_lossy()], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                    })
                    .optional()
                    .ok()
                    .flatten();
                kept != Some((*mtime, i64::try_from(*size).unwrap_or(i64::MAX)))
            })
            .map(|(path, _, _)| path)
            .collect()
    }

    /// Find or create the row for this document. `kept`, the row at its path, is
    /// parked when it records another file that arrived unheard.
    fn upsert_file(
        &self,
        path: &Path,
        kept: Option<Kept>,
        metadata: &std::fs::Metadata,
        (fs, ino, born): FileIdentity,
    ) -> Result<i64> {
        let conn = self.conn.as_ref().expect("checked by the caller");
        let key = path.to_string_lossy().into_owned();
        let transaction = conn.unchecked_transaction()?;
        let id = match kept {
            Some(kept)
                if kept.records(metadata)
                    || (kept.missing_since.is_none()
                        && born.is_none_or(|born| born >= self.started_at)) =>
            {
                // An UPDATE that rewrites the same values still writes the page to the
                // WAL, and every save passes through here.
                conn.execute(
                    "UPDATE files SET fs = ?2, ino = ?3, born = ?4, missing_since = NULL
                      WHERE id = ?1 AND (fs IS NOT ?2 OR ino IS NOT ?3 OR born IS NOT ?4
                                         OR missing_since IS NOT NULL)",
                    params![kept.id, fs, ino, born],
                )?;
                kept.id
            }
            arrived_over => {
                if let Some(kept) = arrived_over {
                    park(conn, kept.id)?;
                }
                conn.execute(
                    "INSERT INTO files(current_path, fs, ino, born, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![key, fs, ino, born, now_secs()],
                )?;
                conn.last_insert_rowid()
            }
        };
        transaction.commit()?;
        Ok(id)
    }

    fn record_version(&self, file_id: i64, version: &VersionToCopy, saved_at: i64) -> Result<()> {
        let conn = self.conn.as_ref().expect("checked by the caller");
        let name = version
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        conn.execute(
            "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason, was_named)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                file_id,
                saved_at,
                version.metadata.mtime(),
                version.metadata.mtime_nsec(),
                version.metadata.len() as i64,
                version.name,
                version.reason.as_str(),
                name,
            ],
        )?;
        Ok(())
    }

    fn note_refusal(&mut self, metadata: &std::fs::Metadata, refusal: Refusal) {
        match refusal {
            Refusal::Store(reason) => {
                // Two copies may be refused at once, outside the lock.
                if self.unavailable.replace(reason).is_none() {
                    log::info!("earlier versions are not kept here: {}", reason.as_str());
                }
            }
            Refusal::Device => self.hopeless_devices.push(device(metadata)),
            // This file cannot be cloned (`nodatacow`, an immutable flag, a file
            // being executed), or not now; others on the device can.
            Refusal::File | Refusal::Busy => {}
            Refusal::OutOfSpace => self.paused_for_space = true,
        }
    }
}
