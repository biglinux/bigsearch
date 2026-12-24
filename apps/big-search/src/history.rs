//! Earlier versions of the person's documents, kept by reflink.
//!
//! Saving over a file is, without this, permanent loss: the Rubbish Bin only
//! covers deletion and the file manager's undo only covers the last operation.
//! This keeps a copy of a document before each save, cheaply enough to leave on
//! by default, and stops by itself long before it can fill a disk.
//!
//! ## What a version costs
//!
//! `FICLONE` makes the filesystem write a second file pointing at the same
//! blocks; nothing is copied and nothing is charged.
//!
//! That is the price of the first version only. Every document editor saves
//! by writing a temporary file and renaming it over the original, so the file
//! that comes out shares no block with the version before it, and the earlier
//! version starts costing its full size. The real bill is the sum of every
//! superseded version, which is why the budget below is the part that makes this
//! shippable rather than the clone.
//!
//! ## What it never does
//!
//! * Never falls back to a physical copy when the clone is refused: on a large
//!   file that is exactly the disaster the feature exists to avoid.
//! * Never writes outside `$XDG_DATA_HOME/big-search`. The service runs with
//!   `ProtectHome=read-only`; putting a version *back* is the file manager's
//!   job, not this one's.
//! * Never delays the search. A failure here is a version that does not exist,
//!   and nothing else.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

mod disk;
mod eligibility;
mod retention;
mod store;
#[cfg(test)]
mod tests;
mod worker;

pub(crate) use disk::{Refusal, clone_file, identity};
pub use eligibility::may_be_a_document;
pub use worker::{HistoryEvent, Pending, check_kept_paths, run_worker};

use disk::{born, disk_capacity};
use eligibility::{eligible_metadata, eligible_name, work_tree};
use store::{
    file_id_for_path, first_stored, follow_renames, is_live_session, kept_at, now_secs,
    object_name, open_store, park, parked_from, prepare_store, rows_of_file, rows_under,
};

/// Why a version was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// The state a document was in before this feature ever saw it.
    Baseline,
    /// A save the service watched happen.
    Saved,
    /// The state a document was in just before somebody put an older one back.
    BeforeRestore,
}

impl Reason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Saved => "saved",
            Self::BeforeRestore => "before_restore",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "baseline" => Self::Baseline,
            "before_restore" => Self::BeforeRestore,
            _ => Self::Saved,
        }
    }
}

// The reason lives in `big-indexd-client`, with the screens that have to turn it
// into a sentence: one type, one list of reasons, no catch-all arms.
pub use big_indexd_client::Unavailable;

/// What the store knows about its own ability to work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    /// Nothing has been tried yet: no eligible document has turned up.
    Untested,
    Ready,
    Unavailable(Unavailable),
}

/// One kept version, as a screen needs it.
#[derive(Clone, Debug)]
pub struct Version {
    pub id: i64,
    pub saved_at: i64,
    pub size: u64,
    pub reason: Reason,
    /// The file this version can be read from. Readable by the person, never
    /// writable: opening it must not let a program save over the version.
    pub object: PathBuf,
    /// The name the document had when this version was written, when it is not
    /// the name it has now.
    pub was_named: Option<String>,
}

/// The one versions store, as everything that touches it holds it.
///
/// One store and one lock: whether this disk can share blocks, and whether
/// space has run out, are learned by *trying* to write a version, so a second
/// store would report "not tested yet" forever.
#[derive(Clone)]
pub struct SharedHistory(Arc<Mutex<History>>);

impl SharedHistory {
    pub fn new(history: History) -> Self {
        Self(Arc::new(Mutex::new(history)))
    }

    /// The store, also after a thread panicked holding it. A panic leaves what
    /// a crash at that point would: SQLite rolls back the transaction it drops,
    /// rows whose objects were already removed wait for the next start's sweep,
    /// and the flags are set again by the next step.
    pub fn lock(&self) -> MutexGuard<'_, History> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A version [`History::prepare_version`] decided to keep, before its copy.
struct VersionToCopy {
    path: PathBuf,
    object: PathBuf,
    name: String,
    metadata: std::fs::Metadata,
    reason: Reason,
}

/// Delete a copy somebody asked to forget: its row stays while it is on disk.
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

/// Now, in the nanoseconds [`born`] counts in.
fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .unwrap_or(0)
}

/// The device holding a file, which a refusal to clone is filed against for
/// this run.
#[expect(
    clippy::disallowed_methods,
    reason = "kept: a refusal lasts this run, on one mount"
)]
fn device(metadata: &std::fs::Metadata) -> u64 {
    metadata.dev()
}

/// The versions store.
pub struct History {
    conn: Option<Connection>,
    objects: PathBuf,
    support: Support,
    /// Devices already known not to share blocks. One refusal is enough: trying
    /// again per file on a network folder costs an `open` every time.
    hopeless_devices: Vec<u64>,
    budget_bytes: u64,
    keep_versions: u32,
    keep_days: u32,
    /// Set when space ran out. The screen says so instead of showing an empty
    /// list, and the next successful eviction clears it.
    paused_for_space: bool,
    /// A version was written since the budget was last enforced. Enforcing it
    /// sums the whole `versions` table, so it runs once per housekeeping turn
    /// rather than per version.
    budget_unchecked: bool,
    /// Rows were deleted and may still be in the database files, so a forget
    /// that finds no row left has them to erase.
    erase_owed: bool,
    skip_git_repositories: bool,
    respect_gitignore: bool,
    /// When this run of the service opened the store, in the nanoseconds
    /// [`born`] counts in: a file born before it may have reached its path
    /// while nothing watched.
    started_at: i64,
}

impl History {
    /// Open the store, or a disabled one when the person turned it off.
    ///
    /// Never fails outward: a store that cannot be opened is a feature that does
    /// nothing, not a service that stops.
    pub fn open(settings: &big_search_config::FileHistory) -> Self {
        let objects = crate::config::history_dir().join("objects");
        let store = |conn, support, budget_bytes| Self {
            conn,
            objects: objects.clone(),
            support,
            hopeless_devices: Vec::new(),
            budget_bytes,
            keep_versions: settings.keep_versions,
            keep_days: settings.keep_days,
            paused_for_space: false,
            budget_unchecked: false,
            erase_owed: false,
            skip_git_repositories: settings.skip_git_repositories,
            respect_gitignore: settings.respect_gitignore,
            started_at: now_nanos(),
        };
        let disabled = |reason| store(None, Support::Unavailable(reason), 0);
        if !settings.enabled {
            return disabled(Unavailable::Disabled);
        }
        if is_live_session() {
            return disabled(Unavailable::LiveSession);
        }
        if let Err(error) = prepare_store(&objects) {
            log::warn!("file history disabled: {error:#}");
            return disabled(Unavailable::NoReflink);
        }
        let conn = match open_store(&crate::config::history_db_path()) {
            Ok(conn) => conn,
            Err(error) => {
                log::warn!("file history disabled: {error:#}");
                return disabled(Unavailable::NoReflink);
            }
        };
        let disk = disk_capacity(&crate::config::data_dir())
            .map(|capacity| capacity.total_bytes)
            .unwrap_or(0);
        store(
            Some(conn),
            Support::Untested,
            big_search_config::history_budget_bytes(settings.max_total_gib, disk),
        )
    }

    pub const fn support(&self) -> Support {
        self.support
    }

    pub const fn is_paused_for_space(&self) -> bool {
        self.paused_for_space
    }

    /// Throw away everything ever kept.
    ///
    /// Objects first, rows second: a `DELETE` needs metadata space too, and if
    /// this is running because the disk is full, the objects are what frees it.
    /// A crash in between leaves rows without objects, which the orphan sweep
    /// removes on the next start.
    ///
    /// A store turned off still holds what it kept before, so it is erased from
    /// disk: the database files and the whole objects directory.
    pub(crate) fn forget_everything(&mut self) -> Result<()> {
        let Some(conn) = &self.conn else {
            match std::fs::remove_dir_all(&self.objects) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(error)
                        .with_context(|| format!("remove {}", self.objects.display()));
                }
                _ => {}
            }
            let db = crate::config::history_db_path();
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
        crate::catalogue::erase_deleted_rows(conn)?;
        erased?;
        self.paused_for_space = false;
        log::info!("every kept version was forgotten");
        Ok(())
    }

    /// Forget the versions of one document, also from a store turned off:
    /// every row kept under one of `spellings` or parked from one of them or
    /// from `file_at`, and every row recorded for the file at `file_at`. A
    /// forget errs toward erasing: what is listed through any of them goes.
    ///
    /// # Errors
    ///
    /// Returns an error when the versions database or the stored copies cannot be changed.
    pub fn forget(&mut self, spellings: &[impl AsRef<Path>], file_at: Option<&Path>) -> Result<()> {
        let opened;
        let conn = match &self.conn {
            Some(conn) => conn,
            None => {
                let db = crate::config::history_db_path();
                if !db.exists() {
                    return Ok(());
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
        if let Some(file_at) = file_at
            && let Ok(metadata) = std::fs::symlink_metadata(file_at)
        {
            match identity(file_at, &metadata) {
                Ok(file) => file_ids.extend(rows_of_file(conn, file)?),
                // Deleted since the lookup above: the rows found by key still go.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("read {}", file_at.display()));
                }
            }
        }
        file_ids.sort_unstable();
        file_ids.dedup();
        if file_ids.is_empty() && !self.erase_owed {
            return Ok(());
        }
        self.erase_owed = true;
        let erased = self.erase_rows(conn, &file_ids);
        // The document's name goes from the disk with it.
        crate::catalogue::erase_deleted_rows(conn)?;
        self.erase_owed = false;
        erased
    }

    /// Delete these rows with their versions: the objects first, as
    /// [`Self::forget_everything`] explains. A copy that cannot be deleted
    /// keeps its rows, keeps none of the others back, and is the error returned.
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

    /// Follow a renamed document, or every document in a renamed folder: keep
    /// their history under the destination name.
    ///
    /// The watcher hears the rename as a pair (the kernel gives both names in
    /// one event), and that pair is the only reliable way to follow a document
    /// that is renamed and then saved: the save replaces the inode, so by the
    /// time anything looks, neither the source name nor its identity is there
    /// to match on.
    ///
    /// # Errors
    ///
    /// Returns an error when the versions database cannot be written.
    pub fn note_rename(&self, from: &Path, to: &Path) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let mut moves: Vec<(PathBuf, PathBuf)> = rows_under(conn, from)?
            .into_iter()
            .filter_map(|(_, kept)| {
                let moved = to.join(kept.strip_prefix(from).ok()?);
                Some((kept, moved))
            })
            .collect();
        moves.push((from.to_path_buf(), to.to_path_buf()));
        // Only to a place the versions could be asked for again. A document
        // renamed into a hidden name is on its way out: a file manager deletes
        // for good with one rename to `.something-delete-...` and then an
        // unlink, and following it there would file the history
        // under a name nobody can type, out of reach of the request to forget it.
        moves.retain(|(_, moved)| eligible_name(moved).is_ok());
        // rename(2) moves a folder only onto an empty one, and nothing lies
        // below a file, so every row below the destination is a document's
        // that left it, deleted or moved while the service was stopped:
        // parked, never handed to one arriving there.
        let transaction = conn.unchecked_transaction()?;
        for (file_id, _) in rows_under(&transaction, to)? {
            park(&transaction, file_id)?;
        }
        follow_renames(
            &transaction,
            moves
                .iter()
                .map(|(kept, moved)| (kept.as_path(), moved.as_path())),
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Settle the row at `path` once the watcher heard a change there, before
    /// its version is due: the file there now is the row's document saved
    /// again, unless that document was found gone, so another file arrived
    /// and the row is parked.
    ///
    /// # Errors
    ///
    /// Returns an error when the versions database cannot be written.
    pub fn note_change(&self, path: &Path) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let Some(kept) = kept_at(conn, path)? else {
            return Ok(());
        };
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return Ok(());
        };
        if !metadata.is_file() || kept.records(&metadata) {
            return Ok(());
        }
        if kept.missing_since.is_some() {
            return park(conn, kept.id);
        }
        let (fs, ino, born) =
            identity(path, &metadata).with_context(|| format!("read {}", path.display()))?;
        conn.execute(
            "UPDATE files SET fs = ?2, ino = ?3, born = ?4 WHERE id = ?1",
            params![kept.id, fs, ino, born],
        )?;
        Ok(())
    }

    /// Refuse a restore through `spelled`, a path that leads to `resolved`
    /// now, when versions are kept under `spelled` and a file is at
    /// `resolved`: they were kept for what was at `spelled`, and the restore
    /// that follows could write a version of one document over another.
    ///
    /// # Errors
    ///
    /// Returns an error naming both paths when refused, and when the versions
    /// database or `resolved` cannot be read.
    pub fn check_restore_through(&self, spelled: &Path, resolved: &Path) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        if file_id_for_path(conn, spelled)?.is_none() {
            return Ok(());
        }
        match std::fs::symlink_metadata(resolved) {
            Ok(_) => anyhow::bail!(
                "{} leads to {} now, and nothing shows it is the file its versions were kept from",
                spelled.display(),
                resolved.display()
            ),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error).with_context(|| format!("read {}", resolved.display())),
        }
    }

    /// The earlier versions of one document, newest first.
    ///
    /// The state the document is in right now is left out: the newest version
    /// is normally a clone of it, and "go back" to it would do nothing. The
    /// document is the first of `spellings` that has a stored row.
    ///
    /// # Errors
    ///
    /// Returns an error when the versions database cannot be read.
    pub fn versions(&self, spellings: &[impl AsRef<Path>]) -> Result<Vec<Version>> {
        let Some(conn) = &self.conn else {
            return Ok(Vec::new());
        };
        let Some((file_id, path)) = first_stored(conn, spellings)? else {
            return Ok(Vec::new());
        };
        let live = std::fs::metadata(path).ok();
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
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })?;
        let mut versions = Vec::new();
        for row in rows {
            let (version, mtime_s, mtime_ns) = row?;
            let is_live = live.as_ref().is_some_and(|metadata| {
                mtime_s == metadata.mtime()
                    && mtime_ns == metadata.mtime_nsec()
                    && version.size == metadata.len()
            });
            if !is_live {
                versions.push(version);
            }
        }
        Ok(versions)
    }

    /// Keep the state `path` is in now, if it earns a version.
    ///
    /// `Ok(false)` is the ordinary answer for a file that is not a document, has
    /// not changed, or lives on a disk that cannot share blocks.
    ///
    /// Before a restore, a state that exists but could not be kept is an error:
    /// the caller is about to overwrite it, and `Ok` would let it.
    ///
    /// # Errors
    ///
    /// Returns an error when the versions database or store cannot be written, and before a
    /// restore when the current state exists but cannot be kept.
    pub fn save_version(&mut self, path: &Path, reason: Reason) -> Result<bool> {
        let Some(version) = self.prepare_version(path, reason)? else {
            return Ok(false);
        };
        let copied = clone_file(path, &version.metadata, &version.object);
        self.finish_version(version, copied)
    }

    /// Everything before the copy: whether `path` earns a version now, and the
    /// object it will be copied to. `None` when there is nothing to copy.
    ///
    /// Split from the copy so the idle-priority worker can copy without
    /// holding the store's lock, which a file manager's request may be
    /// waiting on.
    fn prepare_version(&mut self, path: &Path, reason: Reason) -> Result<Option<VersionToCopy>> {
        let not_kept = |why: &'static str| {
            if reason == Reason::BeforeRestore {
                Err(not_kept_error(why))
            } else {
                Ok(None)
            }
        };
        let metadata = match eligible_metadata(path) {
            Ok(metadata) => metadata,
            Err(why) => {
                // A restore over no file, or an empty one, loses nothing.
                let lost = reason == Reason::BeforeRestore
                    && std::fs::symlink_metadata(path)
                        .is_ok_and(|metadata| !metadata.is_file() || metadata.len() > 0);
                return if lost {
                    Err(not_kept_error(why))
                } else {
                    Ok(None)
                };
            }
        };
        if self.conn.is_none() {
            return not_kept("versions are turned off");
        }
        // A restore still keeps its undo: the person is putting back a version
        // this store already holds, whatever the setting says now.
        if reason != Reason::BeforeRestore && self.left_to_git(path) {
            return Ok(None);
        }
        if self.hopeless_devices.contains(&device(&metadata)) {
            return not_kept("this disk cannot share blocks");
        }
        // The baseline is allowed even when space is short: it shares the live
        // file's blocks and costs no data.
        if reason != Reason::Baseline && self.paused_for_space {
            return not_kept("the disk is short of space");
        }
        let file_id = self.upsert_file(path, &metadata)?;
        if self.matches_newest_version(file_id, &metadata)? {
            // The state is already kept, so there is nothing to clone. But when
            // the file manager is about to write an older version over this one,
            // *this* row is the undo, and thinning would drop it as an ordinary
            // save minutes later. Marking it is what keeps the promise the
            // confirmation dialog makes.
            if reason == Reason::BeforeRestore {
                self.mark_newest_as_the_undo(file_id)?;
            }
            return Ok(None);
        }
        let name = object_name();
        Ok(Some(VersionToCopy {
            object: self.objects.join(&name),
            name,
            path: path.to_path_buf(),
            metadata,
            reason,
        }))
    }

    /// Record a version once its copy was attempted, under the row its path
    /// has now, if that row records the copied file: a request may have moved
    /// or forgotten the row during the copy, and another document may have
    /// taken the path.
    fn finish_version(
        &mut self,
        version: VersionToCopy,
        copied: std::result::Result<(), Refusal>,
    ) -> Result<bool> {
        if let Err(refusal) = copied {
            self.note_refusal(&version.metadata, refusal);
            return if version.reason == Reason::BeforeRestore {
                Err(not_kept_error("the copy was refused"))
            } else {
                Ok(false)
            };
        }
        // Also after a refusal: another filesystem was asked first.
        self.support = Support::Ready;
        let conn = self.conn.as_ref().expect("checked by the caller");
        let kept = kept_at(conn, &version.path)?.filter(|kept| kept.records(&version.metadata));
        let Some(file_id) = kept.map(|kept| kept.id) else {
            let _ = std::fs::remove_file(&version.object);
            return if version.reason == Reason::BeforeRestore {
                Err(not_kept_error(
                    "its versions were forgotten during the copy",
                ))
            } else {
                Ok(false)
            };
        };
        self.record_version(
            file_id,
            &version.path,
            &version.metadata,
            &version.name,
            version.reason,
        )?;
        self.budget_unchecked = true;
        // The person is about to put one of the older versions back: the next
        // save thins them.
        if version.reason != Reason::BeforeRestore
            && let Err(error) = self.prune_file(file_id, store::now_secs())
        {
            log::warn!(
                "kept a version of {}, but could not thin its older ones: {error:#}",
                version.path.display()
            );
        }
        Ok(true)
    }

    /// Whether git or Jujutsu, not this store, looks after `path`, as far as
    /// the settings say to leave it there.
    fn left_to_git(&self, path: &Path) -> bool {
        if !self.skip_git_repositories && !self.respect_gitignore {
            return false;
        }
        work_tree(path).is_some()
            && (self.skip_git_repositories || crate::scan::repo_ignored(path, false))
    }

    /// Call the newest kept version what it is about to become: the way back.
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

    /// Whether this document is already kept as it stands.
    fn matches_newest_version(&self, file_id: i64, metadata: &std::fs::Metadata) -> Result<bool> {
        let Some(conn) = &self.conn else {
            return Ok(true);
        };
        let newest: Option<(i64, i64, i64)> = conn
            .query_row(
                "SELECT mtime_s, mtime_ns, size FROM versions
                  WHERE file_id = ?1 ORDER BY saved_at DESC, id DESC LIMIT 1",
                params![file_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        // Nanoseconds, not the seconds the search index keeps: two saves inside
        // one second are one save to `catalogue::meta_pair`, and here they are two.
        Ok(newest.is_some_and(|(mtime_s, mtime_ns, size)| {
            mtime_s == metadata.mtime()
                && mtime_ns == metadata.mtime_nsec()
                && size == metadata.len() as i64
        }))
    }

    /// The catalogue entries no version holds yet: a document whose newest
    /// version has the catalogue's `(mtime, size)` is left out. Seconds, as the
    /// catalogue keeps them: a change at the same size within the second of the
    /// last version waits for the document's next event.
    pub fn unkept(&self, entries: Vec<(PathBuf, i64, u64)>) -> Vec<PathBuf> {
        let Some(conn) = &self.conn else {
            return Vec::new();
        };
        // One read transaction for the page rather than one per document.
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

    /// Find or create the row for this document: the row at its path, unless it
    /// records another file that arrived unheard, which parks it (DESIGN.md, section 11).
    fn upsert_file(&self, path: &Path, metadata: &std::fs::Metadata) -> Result<i64> {
        let conn = self.conn.as_ref().expect("checked by the caller");
        let key = path.to_string_lossy().into_owned();
        let (fs, ino, born) =
            identity(path, metadata).with_context(|| format!("read {}", path.display()))?;
        let transaction = conn.unchecked_transaction()?;
        let id = match kept_at(conn, path)? {
            Some(kept)
                if kept.records(metadata)
                    || (kept.missing_since.is_none()
                        && born.is_none_or(|born| born >= self.started_at)) =>
            {
                // Only on a change: an UPDATE that rewrites the same values
                // still writes the page to the WAL, and every save passes
                // through here.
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

    fn record_version(
        &self,
        file_id: i64,
        path: &Path,
        metadata: &std::fs::Metadata,
        object: &str,
        reason: Reason,
    ) -> Result<()> {
        let conn = self.conn.as_ref().expect("checked by the caller");
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        conn.execute(
            "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason, was_named)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                file_id,
                now_secs(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.len() as i64,
                object,
                reason.as_str(),
                name,
            ],
        )?;
        Ok(())
    }

    /// A refusal by the filesystem, filed against whatever it is really about.
    fn note_refusal(&mut self, metadata: &std::fs::Metadata, refusal: Refusal) {
        match refusal {
            // The whole device cannot do this. One answer for every file on it.
            Refusal::Device(reason) => {
                self.hopeless_devices.push(device(metadata));
                if self.support == Support::Untested {
                    self.support = Support::Unavailable(reason);
                    log::info!("file history is not available here: {}", reason.as_str());
                }
            }
            // This one file cannot be cloned (`nodatacow`, an immutable flag,
            // a file being executed). Everything else on the disk still can.
            Refusal::File => {}
            Refusal::OutOfSpace => self.paused_for_space = true,
        }
    }
}
