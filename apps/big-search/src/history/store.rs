//! The versions store on disk: its folder, the SQLite schema, rows looked up by
//! path, and the names of the objects versions are copied to.
//!
//! `files` holds one row per document, keyed by its UTF-8 path, or without a key
//! once parked. `versions` holds one row per version, pointing at an object
//! under `objects/`.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use super::Departure;
use super::disk::FileIdentity;
use crate::epoch::now_secs;
use crate::sqlite::{self, subtree_range};

/// A live session's root is an overlay, which nothing outlives.
pub(super) fn is_live_session() -> bool {
    crate::mounts::mount_for(Path::new("/")).is_some_and(|mount| mount.fstype == "overlay")
}

/// Create the store's folder with a `CACHEDIR.TAG`, which keeps the versions out
/// of the backups of `rsync --exclude-caches`, borg and Deja Dup.
pub(super) fn prepare_store(objects: &Path) -> Result<()> {
    std::fs::create_dir_all(objects).with_context(|| format!("create {}", objects.display()))?;
    let tag = crate::paths::history_dir().join("CACHEDIR.TAG");
    if !tag.exists() {
        std::fs::write(
            &tag,
            "Signature: 8a477f597d28d172789f06886806bc55\n\
             # Earlier versions of this computer's documents, kept by big-search.\n\
             # They are not a backup: leave them out of one.\n",
        )
        .with_context(|| format!("write {}", tag.display()))?;
    }
    Ok(())
}

/// An error when `objects` holds copies and the database that says whose they are is
/// gone. A new database would have the sweep remove every one of them.
pub(super) fn refuse_lost_rows(db: &Path, objects: &Path) -> Result<()> {
    let rows_exist = match std::fs::metadata(db) {
        Ok(metadata) => metadata.len() > 0,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).with_context(|| format!("read {}", db.display())),
    };
    anyhow::ensure!(
        rows_exist
            || !holds_copies(objects).with_context(|| format!("list {}", objects.display()))?,
        "{} is missing or empty, and it says which document each copy in {} is of; \
         move that folder away to start again",
        db.display(),
        objects.display()
    );
    Ok(())
}

/// Whether a shard of `objects` has a file: a shard stays when its last copy goes.
fn holds_copies(objects: &Path) -> std::io::Result<bool> {
    let shards = match std::fs::read_dir(objects) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        shards => shards?,
    };
    for shard in shards {
        let shard = shard?;
        if shard.file_type()?.is_dir() && std::fs::read_dir(shard.path())?.next().is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The columns of `files`. `fs`, `ino` and `born` are the document's identity
/// (`super::identity`); `parked_from` is the key a parked row was taken from.
const FILES_COLUMNS: &str = "(
    id INTEGER PRIMARY KEY,
    current_path TEXT UNIQUE,
    fs INTEGER,
    ino INTEGER,
    created_at INTEGER NOT NULL,
    missing_since INTEGER,
    born INTEGER,
    parked_from TEXT
)";

/// The format this build writes, kept as SQLite's `user_version`: 0 in a store
/// that is new or older than the number. A format older builds cannot write
/// takes the next one.
const FORMAT: u32 = 1;

/// The store at `path`, created or brought to [`FORMAT`]. A newer format is left
/// untouched, with an [`sqlite::OtherFormat`] error.
pub(super) fn open_store(path: &Path) -> Result<Connection> {
    let conn = sqlite::open_as_found(path, Duration::from_secs(1))?;
    let found: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    anyhow::ensure!(
        found <= FORMAT,
        sqlite::OtherFormat {
            path: path.to_path_buf(),
            found,
            read: FORMAT,
        }
    );
    sqlite::prepare_to_write(&conn)?;
    if found == FORMAT {
        return Ok(conn);
    }
    conn.execute_batch(&format!(
        "
        CREATE TABLE IF NOT EXISTS files {FILES_COLUMNS};
        CREATE TABLE IF NOT EXISTS versions (
            id INTEGER PRIMARY KEY,
            file_id INTEGER NOT NULL REFERENCES files(id),
            saved_at INTEGER NOT NULL,
            mtime_s INTEGER NOT NULL,
            mtime_ns INTEGER NOT NULL,
            size INTEGER NOT NULL,
            object TEXT NOT NULL,
            reason TEXT NOT NULL,
            was_named TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_versions_file ON versions(file_id, saved_at DESC);
        CREATE INDEX IF NOT EXISTS idx_versions_age ON versions(saved_at);
        "
    ))?;
    // Stores before the number recorded `st_dev`, which btrfs draws anew at each
    // mount, and required a key. SQLite lifts a not-null constraint only by
    // rebuilding the table with foreign keys off, a pragma it ignores inside a
    // transaction.
    let records_dev: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('files') WHERE name = 'dev')",
        [],
        |row| row.get(0),
    )?;
    if records_dev {
        let filesystems = filesystems_of_keys(&conn)?;
        conn.execute_batch("PRAGMA foreign_keys = OFF")?;
        let rebuilt = rebuild_files(&conn, &filesystems);
        conn.execute_batch("PRAGMA foreign_keys = ON")?;
        rebuilt.context("rebuild the versions store's table of documents")?;
    }
    conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_files_fs_ino ON files(fs, ino)")?;
    conn.pragma_update(None, "user_version", FORMAT)?;
    Ok(conn)
}

/// The filesystem of each keyed row's folder, by row id. A row whose folder
/// cannot be read is left out, to be found by its key alone.
fn filesystems_of_keys(conn: &Connection) -> Result<Vec<(i64, i64)>> {
    let keys: Vec<(i64, String)> = conn
        .prepare("SELECT id, current_path FROM files WHERE current_path IS NOT NULL")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut by_folder: HashMap<PathBuf, Option<i64>> = HashMap::new();
    let mut filesystems = Vec::new();
    for (id, key) in keys {
        let Some(folder) = Path::new(&key).parent() else {
            continue;
        };
        let fs = *by_folder.entry(folder.to_path_buf()).or_insert_with(|| {
            std::fs::metadata(folder)
                .and_then(|metadata| super::disk::filesystem_id(folder, &metadata))
                .ok()
        });
        if let Some(fs) = fs {
            filesystems.push((id, fs));
        }
    }
    Ok(filesystems)
}

fn rebuild_files(conn: &Connection, filesystems: &[(i64, i64)]) -> Result<()> {
    let transaction = conn.unchecked_transaction()?;
    transaction.execute_batch(&format!(
        "
        CREATE TABLE files_rebuilt {FILES_COLUMNS};
        INSERT INTO files_rebuilt(id, current_path, ino, created_at, missing_since, born)
            SELECT id, current_path, ino, created_at, missing_since, born FROM files;
        "
    ))?;
    {
        let mut identify = transaction.prepare("UPDATE files_rebuilt SET fs = ?2 WHERE id = ?1")?;
        for (id, fs) in filesystems {
            identify.execute(params![id, fs])?;
        }
    }
    transaction.execute_batch("DROP TABLE files; ALTER TABLE files_rebuilt RENAME TO files;")?;
    transaction.commit()?;
    Ok(())
}

/// Take the key of `file_id` away, recorded as the place it was parked from,
/// and count its document missing from now if it was not already. A forget
/// through that place erases the row, else the missing sweep expires it.
pub(super) fn park(conn: &Connection, file_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE files SET parked_from = current_path, current_path = NULL,
                          missing_since = COALESCE(missing_since, ?2)
          WHERE id = ?1",
        params![file_id, now_secs()],
    )?;
    Ok(())
}

pub(super) fn parked_from(conn: &Connection, keys: &[&Path]) -> Result<Vec<i64>> {
    let mut statement = conn.prepare("SELECT id FROM files WHERE parked_from = ?1")?;
    let mut parked = Vec::new();
    for key in keys.iter().filter_map(|key| key.to_str()) {
        for id in statement.query_map(params![key], |row| row.get(0))? {
            parked.push(id?);
        }
    }
    Ok(parked)
}

/// Move each row at `from` to its `to`. A row already at `to` joins it, since its
/// versions hold what the rename overwrote, or is parked when its document was found
/// gone or heard leaving (`gone`). A row found gone at `from` is parked too, unless
/// `settled` gives the `missing_since` it takes.
pub(super) fn follow_renames<'a>(
    conn: &rusqlite::Transaction<'_>,
    moves: impl IntoIterator<Item = (&'a Path, &'a Path)>,
    settled: &HashMap<i64, Option<i64>>,
    gone: &HashMap<i64, Departure>,
) -> Result<()> {
    for (from, to) in moves {
        let Some(moved) = kept_at(conn, from)? else {
            continue;
        };
        let at_destination = settled.get(&moved.id);
        if moved.missing_since.is_some() && at_destination.is_none() {
            park(conn, moved.id)?;
            continue;
        }
        let from_id = moved.id;
        let key = to.to_str().context("versions are kept under UTF-8 paths")?;
        match kept_at(conn, to)? {
            Some(overwritten)
                if overwritten.missing_since.is_some() || gone.contains_key(&overwritten.id) =>
            {
                park(conn, overwritten.id)?;
            }
            Some(overwritten) => join_rows(conn, from_id, &[overwritten.id])?,
            None => {}
        }
        conn.execute(
            "UPDATE files SET current_path = ?2, missing_since = ?3 WHERE id = ?1",
            params![from_id, key, at_destination.copied().flatten()],
        )?;
    }
    Ok(())
}

pub(super) fn join_rows(conn: &Connection, into: i64, rows: &[i64]) -> Result<()> {
    for &row in rows.iter().filter(|&&row| row != into) {
        conn.execute(
            "UPDATE versions SET file_id = ?1 WHERE file_id = ?2",
            params![into, row],
        )?;
        conn.execute("DELETE FROM files WHERE id = ?1", params![row])?;
    }
    Ok(())
}

pub(super) fn kept_under(conn: &Connection, path: &Path) -> Result<Vec<(PathBuf, Kept)>> {
    let Some(key) = path.to_str() else {
        return Ok(Vec::new());
    };
    let (low, high) = subtree_range(key);
    conn.prepare(
        "SELECT id, current_path, ino, born, missing_since FROM files
          WHERE current_path = ?1 OR (current_path >= ?2 AND current_path < ?3)",
    )?
    .query_map(params![key, low, high], |row| {
        Ok((
            PathBuf::from(row.get::<_, String>("current_path")?),
            Kept::read(row)?,
        ))
    })?
    .collect::<rusqlite::Result<_>>()
    .map_err(Into::into)
}

/// The rows recorded for this file, parked ones included. A row or a file
/// without a birth time matches on `(fs, ino)` alone.
pub(super) fn rows_of_file(conn: &Connection, (fs, ino, born): FileIdentity) -> Result<Vec<i64>> {
    conn.prepare(
        "SELECT id FROM files
          WHERE fs = ?1 AND ino = ?2 AND (born IS NULL OR ?3 IS NULL OR born = ?3)",
    )?
    .query_map(params![fs, ino, born], |row| row.get(0))?
    .collect::<rusqlite::Result<_>>()
    .map_err(Into::into)
}

/// The parts of a row that decide whose file is at its key.
#[derive(PartialEq, Eq)]
pub(super) struct Kept {
    pub(super) id: i64,
    ino: Option<i64>,
    born: Option<i64>,
    /// When the missing sweep found no file at the key, or [`BEHIND_LINK`].
    /// Cleared by a save.
    pub(super) missing_since: Option<i64>,
}

impl Kept {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            ino: row.get("ino")?,
            born: row.get("born")?,
            missing_since: row.get("missing_since")?,
        })
    }

    /// Whether the row records this file. The filesystem is left out: `f_fsid` is a
    /// device number on XFS and may change across boots. A row or a file without a
    /// birth time matches on the inode number alone.
    pub(super) fn records(&self, metadata: &std::fs::Metadata) -> bool {
        let born = super::born(metadata);
        self.ino == Some(metadata.ino().cast_signed())
            && (self.born.is_none() || born.is_none() || self.born == born)
    }
}

/// The row kept under `path`; see [`file_id_for_path`] for a path not in UTF-8.
pub(super) fn kept_at(conn: &Connection, path: &Path) -> Result<Option<Kept>> {
    let Some(key) = path.to_str() else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT id, ino, born, missing_since FROM files WHERE current_path = ?1",
            params![key],
            Kept::read,
        )
        .optional()?)
}

pub(super) fn all_rows(conn: &Connection) -> Result<Vec<(Option<String>, Kept)>> {
    conn.prepare("SELECT id, current_path, ino, born, missing_since FROM files")?
        .query_map([], |row| Ok((row.get("current_path")?, Kept::read(row)?)))?
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
}

/// The row for `path`. A path that is not UTF-8 has none: a lossy key would name
/// a different file.
pub(super) fn file_id_for_path(conn: &Connection, path: &Path) -> Result<Option<i64>> {
    let Some(key) = path.to_str() else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT id FROM files WHERE current_path = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?)
}

/// The `missing_since` of a row whose key leads through a link. Its grace period
/// starts when a sweep finds the link removed, or when the row is parked.
pub(super) const BEHIND_LINK: i64 = i64::MAX;

/// The row that answers for a document named by `spellings`, with its spelling:
/// of those with versions, the first whose document is there, else the first
/// counted missing, one behind a link last.
pub(super) fn first_stored<'a>(
    conn: &Connection,
    spellings: &'a [impl AsRef<Path>],
) -> Result<Option<(i64, &'a Path)>> {
    let mut missing = None;
    let mut behind_link = None;
    for path in spellings {
        let path = path.as_ref();
        let Some(key) = path.to_str() else {
            continue;
        };
        let stored: Option<(i64, Option<i64>)> = conn
            .query_row(
                "SELECT id, missing_since FROM files
                  WHERE current_path = ?1
                    AND EXISTS (SELECT 1 FROM versions WHERE file_id = files.id)",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match stored {
            Some((id, None)) => return Ok(Some((id, path))),
            Some((id, Some(BEHIND_LINK))) => behind_link = behind_link.or(Some((id, path))),
            Some((id, Some(_))) => missing = missing.or(Some((id, path))),
            None => {}
        }
    }
    Ok(missing.or(behind_link))
}

/// A random name for one object, two hex characters of folder and the rest. It
/// holds nothing of the document, whose renames the object does not follow.
pub(super) fn object_name() -> Result<String> {
    let mut bytes = [0u8; 16];
    // SAFETY: `getrandom` writes at most `len` bytes into the buffer given.
    let filled =
        unsafe { libc::getrandom(bytes.as_mut_ptr().cast::<libc::c_void>(), bytes.len(), 0) };
    if filled != bytes.len() as isize {
        return Err(std::io::Error::last_os_error()).context("name a version");
    }
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{}/{}", &hex[..2], &hex[2..]))
}

#[cfg(test)]
mod tests;
