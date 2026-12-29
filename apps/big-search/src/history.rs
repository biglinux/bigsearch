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

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

mod disk;
mod eligibility;
mod retention;
mod shared_history;
mod store;
#[cfg(test)]
mod tests;
mod worker;

pub(crate) use disk::{Refusal, identity};
pub use eligibility::may_be_a_document;
pub use shared_history::SharedHistory;
pub use worker::{HistoryEvent, Pending, check_kept_paths, run_worker};

use disk::{FileIdentity, born, disk_capacity};
use eligibility::{eligible_name, work_tree};
use store::{
    BEHIND_LINK, Kept, file_id_for_path, first_stored, follow_renames, is_live_session, kept_at,
    kept_under, now_secs, object_name, open_store, park, parked_from, path_after_rename,
    prepare_store, rows_of_file,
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

/// What became of a state offered to the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Kept,
    /// It earns no version, or none can be made of it.
    NotKept,
    /// Another program holds the file: a later try may keep it.
    Busy,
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

/// A document's content as a version records it: `(mtime_s, mtime_ns, size)`.
/// Nanoseconds, not the seconds the search index keeps: two saves inside one
/// second are one save to `catalogue::meta_pair`, and here they are two.
type DocumentState = (i64, i64, i64);

type StatedVersion = (Version, DocumentState);

fn state_of(metadata: &std::fs::Metadata) -> DocumentState {
    (
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.len().cast_signed(),
    )
}

/// A version [`History::prepare_version`] decided to keep, before its copy.
struct VersionToCopy {
    path: PathBuf,
    object: PathBuf,
    name: String,
    metadata: std::fs::Metadata,
    reason: Reason,
    /// When the state was judged, as restores are timed and as versions are
    /// dated.
    judged_at: Instant,
    saved_at: i64,
}

/// A document heard leaving its path.
struct Departure {
    /// What was heard leaving: the document or a folder above it.
    left: PathBuf,
    heard: Instant,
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

/// Which documents of a work tree the settings leave to git or Jujutsu.
#[derive(Clone, Copy)]
struct GitPolicy {
    skip_repositories: bool,
    respect_gitignore: bool,
}

impl GitPolicy {
    /// Whether git or Jujutsu, not this store, looks after `path`. Reads the
    /// ignore files above it, which another process may hold for a while.
    fn keeps_history_of(self, path: &Path) -> bool {
        (self.skip_repositories || self.respect_gitignore)
            && work_tree(path).is_some()
            && (self.skip_repositories || crate::scan::repo_ignored(path, false))
    }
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
    git: GitPolicy,
    /// When this run of the service opened the store, in the nanoseconds
    /// [`born`] counts in: a file born before it may have reached its path
    /// while nothing watched.
    started_at: i64,
    /// Rows whose document was heard leaving its path, until a file is heard
    /// or kept there. A file that arrives with no row of its own is the same
    /// document saved again, as an editor that deletes first saves it.
    gone: HashMap<i64, Departure>,
    /// When a restore last kept its undo in each row.
    restored: HashMap<i64, Instant>,
    /// The row each copy under way was judged for, by the copy's name, until a
    /// forget erases that row, whose id a new one may be given.
    copying: HashMap<String, i64>,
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
            git: GitPolicy {
                skip_repositories: settings.skip_git_repositories,
                respect_gitignore: settings.respect_gitignore,
            },
            started_at: now_nanos(),
            gone: HashMap::new(),
            restored: HashMap::new(),
            copying: HashMap::new(),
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
        self.copying.clear();
        crate::catalogue::erase_deleted_rows(conn)?;
        erased?;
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
        if let Some(file) = file {
            file_ids.extend(rows_of_file(conn, file)?);
        }
        file_ids.sort_unstable();
        file_ids.dedup();
        let erased = self.erase_rows(conn, &file_ids);
        self.copying.retain(|_, id| !file_ids.contains(id));
        // The document's name goes from the disk with it, also when its row
        // went before: by housekeeping, or by a forget that failed here.
        crate::catalogue::erase_deleted_rows(conn)?;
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

    /// Whether a restore kept its undo in row `id` at `time` or later.
    fn restored_since(&self, id: i64, time: Instant) -> bool {
        self.restored
            .get(&id)
            .is_some_and(|restored| *restored >= time)
    }

    /// Whether the document of row `id` was heard leaving a place below `folder`
    /// before the folder itself moved.
    fn left_before(&self, id: i64, folder: &Path) -> bool {
        self.gone
            .get(&id)
            .is_some_and(|departure| departure.left != folder && departure.left.starts_with(folder))
    }

    /// How late the document of a row left its path, to compare two rows: one
    /// known behind a link last, then by when it was heard leaving, then by when
    /// it was found gone.
    fn departure_order(&self, kept: &Kept) -> (bool, Option<Instant>, Option<i64>) {
        let heard = self.gone.get(&kept.id).map(|departure| departure.heard);
        let behind_link = kept.missing_since == Some(BEHIND_LINK);
        (behind_link, heard, kept.missing_since)
    }

    /// The rows a rename moves, each with the path its file would be at; and
    /// those already at its destination or below it.
    fn rows_met_by_rename(
        &self,
        from: &Path,
        to: &Path,
    ) -> Result<(Vec<(Kept, PathBuf)>, Vec<Kept>)> {
        let Some(conn) = &self.conn else {
            return Ok((Vec::new(), Vec::new()));
        };
        let moved = kept_under(conn, from)?
            .into_iter()
            .filter_map(|(path, kept)| Some((kept, path_after_rename(&path, from, to)?)))
            .collect();
        let at_destination = kept_under(conn, to)?.into_iter().map(|(_, kept)| kept);
        Ok((moved, at_destination.collect()))
    }

    /// Note that what was at `path`, a document or a folder of them, left it.
    /// `heard` is when: a row a restore kept its undo in since then belongs
    /// to a document that arrived meanwhile.
    ///
    /// # Errors
    ///
    /// Returns an error when the versions database cannot be read.
    pub fn note_gone(&mut self, path: &Path, heard: Instant) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        for (_, Kept { id, .. }) in kept_under(conn, path)? {
            if !self.restored_since(id, heard) {
                self.gone.entry(id).or_insert_with(|| Departure {
                    left: path.to_path_buf(),
                    heard,
                });
            }
        }
        Ok(())
    }

    /// [`SharedHistory::note_rename`], given the `missing_since` that the disk
    /// says of the [`Self::rows_met_by_rename`]: none for one whose own file
    /// arrived, [`BEHIND_LINK`] for one whose path leads through a link. A row
    /// saved since it was read is for another file than the disk was asked of.
    fn note_rename(
        &mut self,
        from: &Path,
        to: &Path,
        observed: Vec<(Kept, Option<i64>)>,
    ) -> Result<()> {
        let (moved, at_destination) = self.rows_met_by_rename(from, to)?;
        let rows: HashMap<i64, Kept> = moved
            .into_iter()
            .map(|(kept, _)| kept)
            .chain(at_destination)
            .map(|kept| (kept.id, kept))
            .collect();
        let settled: HashMap<i64, Option<i64>> = observed
            .into_iter()
            .filter(|(kept, _)| rows.get(&kept.id) == Some(kept))
            .map(|(kept, missing_since)| (kept.id, missing_since))
            .collect();
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let mut moves: Vec<(i64, PathBuf, PathBuf)> = kept_under(conn, from)?
            .into_iter()
            .filter_map(|(path, kept)| {
                let moved = path_after_rename(&path, from, to)?;
                Some((kept.id, path, moved))
            })
            .collect();
        // One deleted before its folder moved is not in the folder that arrived.
        moves.retain(|(id, _, _)| settled.contains_key(id) || !self.left_before(*id, from));
        // Where a document had left both names of a link, the link stands for
        // the last to leave.
        let at_destination: BTreeMap<PathBuf, Kept> = kept_under(conn, to)?.into_iter().collect();
        moves.retain(|(id, _, moved)| {
            !at_destination.get(moved).is_some_and(|there| {
                settled.get(&there.id) == Some(&Some(BEHIND_LINK))
                    && self.departure_order(there) > self.departure_order(&rows[id])
            })
        });
        // Only to a place the versions could be asked for again. A document
        // renamed into a hidden name is on its way out: a file manager deletes
        // for good with one rename to `.something-delete-...` and then an
        // unlink, and following it there would file the history under a name
        // nobody can type, out of reach of the request to forget it.
        for (id, _, moved) in &moves {
            if eligible_name(moved).is_ok() {
                self.gone.remove(id);
            } else {
                let departure = Departure {
                    left: from.to_path_buf(),
                    heard: Instant::now(),
                };
                self.gone.insert(*id, departure);
            }
        }
        moves.retain(|(id, _, _)| !self.gone.contains_key(id));
        // rename(2) moves a folder only onto an empty one, so a row below the
        // destination is a document's that left it, parked and never handed to
        // one arriving there, or that of a document that arrived with the
        // folder and was restored before the rename was heard here. Below a
        // link it is a moved document's, which the link leads to.
        let transaction = conn.unchecked_transaction()?;
        for (path, kept) in at_destination {
            // A document's row, its versions join those of what arrived over it.
            if path == to && moves.iter().any(|(_, _, moved)| moved == to) {
                continue;
            }
            if settled.get(&kept.id) == Some(&Some(BEHIND_LINK)) {
                transaction.execute(
                    "UPDATE files SET missing_since = ?2 WHERE id = ?1",
                    params![kept.id, BEHIND_LINK],
                )?;
                self.gone.remove(&kept.id);
                continue;
            }
            let vacant = kept.missing_since.is_some() || self.gone.contains_key(&kept.id);
            if vacant && path != to {
                park(&transaction, kept.id)?;
            }
        }
        follow_renames(
            &transaction,
            moves
                .iter()
                .map(|(_, kept, moved)| (kept.as_path(), moved.as_path())),
            &settled,
            &self.gone,
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// The row kept under `path`, none in a store turned off.
    fn row_at(&self, path: &Path) -> Result<Option<Kept>> {
        match &self.conn {
            Some(conn) => kept_at(conn, path),
            None => Ok(None),
        }
    }

    /// Give the row `kept` to `file`, heard arriving at its path, or park it
    /// when its document was found gone.
    fn settle_row(&self, kept: &Kept, (fs, ino, born): FileIdentity) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        if kept.missing_since.is_some() {
            return park(conn, kept.id);
        }
        conn.execute(
            "UPDATE files SET fs = ?2, ino = ?3, born = ?4 WHERE id = ?1",
            params![kept.id, fs, ino, born],
        )?;
        Ok(())
    }

    /// Every version of the document that answers for `spellings`
    /// ([`first_stored`]), newest first, each with the state it holds; and its
    /// spelling.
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

    /// Why no version of this file is kept now, whatever it holds.
    fn refusal(&self, metadata: &std::fs::Metadata, reason: Reason) -> Option<&'static str> {
        if self.conn.is_none() {
            return Some("versions are turned off");
        }
        if self.hopeless_devices.contains(&device(metadata)) {
            return Some("this disk cannot share blocks");
        }
        // The baseline is allowed even when space is short: it shares the live
        // file's blocks and costs no data.
        (reason != Reason::Baseline && self.paused_for_space)
            .then_some("the disk is short of space")
    }

    /// Everything before the copy: whether the state of `path`, a file nothing
    /// refuses ([`Self::refusal`]), earns a version, and the object it will be
    /// copied to. `kept` is the row at `path`. `None` when the state is kept
    /// already.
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

    /// Record a version once its copy was attempted, or remove the copy.
    fn finish_version(
        &mut self,
        version: VersionToCopy,
        copied: std::result::Result<(), Refusal>,
    ) -> Result<SaveOutcome> {
        let judged_for = self.copying.remove(&version.name);
        if let Err(refusal) = copied {
            let (outcome, why) = match refusal {
                Refusal::Busy => (SaveOutcome::Busy, "it is busy, try again later"),
                Refusal::Device(_) | Refusal::File | Refusal::OutOfSpace => {
                    (SaveOutcome::NotKept, "the copy was refused")
                }
            };
            self.note_refusal(&version.metadata, refusal);
            return if version.reason == Reason::BeforeRestore {
                Err(not_kept_error(why))
            } else {
                Ok(outcome)
            };
        }
        // Also after a refusal: another filesystem was asked first.
        self.support = Support::Ready;
        let recorded = match judged_for {
            Some(judged_for) => self.record_copy(&version, judged_for),
            None => Ok(false),
        };
        if !matches!(recorded, Ok(true)) {
            // No row leads to the copy, so no forget would reach it.
            let _ = std::fs::remove_file(&version.object);
        }
        if recorded? {
            Ok(SaveOutcome::Kept)
        } else if version.reason == Reason::BeforeRestore {
            Err(not_kept_error(
                "its versions were forgotten during the copy",
            ))
        } else {
            Ok(SaveOutcome::NotKept)
        }
    }

    /// Record a copy under the row its path has now, if that is the row it was
    /// `judged_for` or records the copied file: a restore may have put a newer
    /// file in the row during the copy, and another document may have taken the
    /// path. Returns whether it was recorded.
    fn record_copy(&mut self, version: &VersionToCopy, judged_for: i64) -> Result<bool> {
        let conn = self.conn.as_ref().expect("checked by the caller");
        let Some(file_id) = kept_at(conn, &version.path)?
            .filter(|kept| kept.id == judged_for || kept.records(&version.metadata))
            .map(|kept| kept.id)
        else {
            return Ok(false);
        };
        let before_restore = version.reason == Reason::BeforeRestore;
        let overtaken = !before_restore && self.restored_since(file_id, version.judged_at);
        if overtaken && self.matches_newest_version(file_id, &version.metadata)? {
            return Ok(false);
        }
        // The undo of that restore holds a later state: the copy is dated before.
        let saved_at = version.saved_at - i64::from(overtaken);
        self.record_version(file_id, version, saved_at)?;
        self.budget_unchecked = true;
        // The person is about to put one of the older versions back: the next
        // save thins them.
        if !before_restore
            && !overtaken
            && let Err(error) = self.prune_file(file_id, now_secs())
        {
            log::warn!(
                "kept a version of {}, but could not thin its older ones: {error:#}",
                version.path.display()
            );
        }
        Ok(true)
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

    /// Find or create the row for this document: `kept`, the row at its path,
    /// unless it records another file that arrived unheard, which parks it
    /// (DESIGN.md, section 11).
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
            // a file being executed), or not now. Everything else on the disk
            // still can.
            Refusal::File | Refusal::Busy => {}
            Refusal::OutOfSpace => self.paused_for_space = true,
        }
    }
}
