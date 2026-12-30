//! The catalogue: `path -> (mtime, size)` rows in `state.sqlite`, in namespaces for the
//! paths found in the sources, the files the content pass has read and the folders
//! watched. It tells the passes which files changed and which are gone.
//!
//! Every row can be read from the sources again. What no walk can bring back belongs to
//! the stores of `history` and `origin`.
use crate::sqlite::{self, subtree_range};
use anyhow::{Context, Result};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod changes;
mod listing;
mod rows;
pub(crate) use changes::{Changes, MAX_LISTED};
pub use listing::CatalogueReader;
pub(crate) use listing::ListOrder;
use rows::{ScanRow, merge_scan_rows, write_pending};

/// The files the content pass has read, with the mtime and size they had.
pub(crate) const CONTENT_NAMESPACE: &str = "content";
/// The paths found in the sources.
pub const NAME_NAMESPACE: &str = "name";
/// The folders the watcher holds a watch on, so a start can watch them without walking
/// the sources (`watch::saved_run_started`). The size column holds each folder's inode.
pub const WATCH_NAMESPACE: &str = "watch";

pub struct State {
    db_path: PathBuf,
    namespace: String,
    conn: Connection,
    pending: HashMap<String, PendingChange>,
    /// Folders removed with everything under them since the last persist, which drops
    /// their rows as one key range without reading them.
    removed_trees: Vec<RemovedTree>,
    clear_before_persist: bool,
    /// The folders whose rows the clear leaves.
    kept_on_clear: Vec<String>,
    dirty: bool,
    changes: Changes,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScanChange {
    /// On disk with this `(mtime, size)`, which differs from the catalogue's
    /// (`recorded`).
    Seen {
        path: PathBuf,
        mtime: i64,
        size: u64,
        is_file: bool,
        recorded: Option<(i64, u64)>,
    },
    /// In the catalogue, not seen by the pass.
    Gone(PathBuf),
}

/// What a pass over the sources compares and keeps of an entry on disk.
#[derive(Clone, Copy)]
pub(crate) struct Found {
    pub mtime: i64,
    pub size: u64,
    /// A regular file, neither a folder nor a link.
    pub is_file: bool,
}

/// A row that differs in another namespace, or is absent there.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StaleEntry {
    pub path: PathBuf,
    pub mtime: i64,
    pub size: u64,
    /// The `(mtime, size)` of the other namespace.
    pub done: Option<(i64, u64)>,
}

struct RemovedTree {
    folder: String,
    /// The folders in it whose rows stay.
    kept: Vec<String>,
}

#[derive(Clone, Copy)]
enum PendingChange {
    Set(i64, u64),
    Remove,
}

impl State {
    pub fn open(db_path: &Path, namespace: &str) -> Result<Self> {
        Ok(State {
            db_path: db_path.to_path_buf(),
            namespace: namespace.to_owned(),
            conn: open_state_db(db_path)?,
            pending: HashMap::new(),
            removed_trees: Vec::new(),
            clear_before_persist: false,
            kept_on_clear: Vec::new(),
            dirty: false,
            changes: Changes::default(),
        })
    }

    /// The mtime and size `path` is catalogued with, pending changes included.
    pub fn recorded(&self, path: &Path) -> Result<Option<(i64, u64)>> {
        let path_key = key(path);
        match self.pending.get(&path_key).copied() {
            Some(PendingChange::Set(mtime, size)) => Ok(Some((mtime, size))),
            Some(PendingChange::Remove) => Ok(None),
            None if self.clear_before_persist || self.in_removed_tree(&path_key) => Ok(None),
            None => self.stored(&path_key),
        }
    }

    /// The persisted row alone, pending changes ignored.
    fn stored(&self, path_key: &str) -> Result<Option<(i64, u64)>> {
        self.conn
            .prepare_cached("SELECT mtime, size FROM file_state WHERE namespace = ?1 AND path = ?2")
            .and_then(|mut stmt| {
                stmt.query_row(params![self.namespace, path_key], |row| {
                    Ok((row.get::<_, i64>(0)?, db_size_to_u64(row.get::<_, i64>(1)?)))
                })
                .optional()
            })
            .with_context(|| format!("look up {path_key}"))
    }

    /// Whether `path` is catalogued with any mtime and size. It then has its name
    /// document, which a change of metadata alone must not rewrite.
    pub fn contains(&self, path: &Path) -> Result<bool> {
        Ok(self.recorded(path)?.is_some())
    }

    pub fn set(&mut self, path: &Path, mtime: i64, size: u64) {
        self.pending
            .insert(key(path), PendingChange::Set(mtime, size));
        self.dirty = true;
    }

    pub fn remove(&mut self, path: &Path) {
        self.pending.insert(key(path), PendingChange::Remove);
        self.dirty = true;
    }

    /// The persisted paths directly inside `dir`.
    pub(crate) fn children(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let (low, high) = subtree_range(&key(dir));
        // substr() and length() both count characters, so they agree on any path.
        let mut statement = self.conn.prepare_cached(
            "SELECT path FROM file_state
              WHERE namespace = ?1 AND path >= ?2 AND path < ?3
                AND instr(substr(path, length(?2) + 1), '/') = 0",
        )?;
        let rows = statement.query_map(params![self.namespace, low, high], |row| {
            row.get::<_, String>(0).map(PathBuf::from)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// `dir` and the paths under it, pending changes included.
    pub(crate) fn tree(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let dir_key = key(dir);
        let (low, high) = subtree_range(&dir_key);
        let in_tree =
            |path: &str| path == dir_key || (path >= low.as_str() && path < high.as_str());
        let mut paths: Vec<String> = Vec::new();
        if !self.clear_before_persist {
            let mut statement = self.conn.prepare_cached(
                "SELECT path FROM file_state
                  WHERE namespace = ?1 AND (path = ?2 OR (path >= ?3 AND path < ?4))",
            )?;
            let rows = statement.query_map(params![self.namespace, dir_key, low, high], |row| {
                row.get::<_, String>(0)
            })?;
            for path in rows {
                let path = path?;
                if !self.pending.contains_key(&path) && !self.in_removed_tree(&path) {
                    paths.push(path);
                }
            }
        }
        for (path, change) in &self.pending {
            if matches!(change, PendingChange::Set(..)) && in_tree(path) {
                paths.push(path.clone());
            }
        }
        Ok(paths.into_iter().map(PathBuf::from).collect())
    }

    /// Forgets `path` and every path under it. A folder moved away, to the trash
    /// included, is one event naming the folder and none for what it held.
    pub(crate) fn remove_tree(&mut self, path: &Path) {
        self.remove_tree_except(path, &[]);
    }

    /// [`Self::remove_tree`], less the folders `kept` in it with everything under them.
    pub(crate) fn remove_tree_except(&mut self, path: &Path, kept: &[PathBuf]) {
        let tree = RemovedTree {
            folder: key(path),
            kept: kept.iter().map(|folder| key(folder)).collect(),
        };
        self.pending.retain(|path_key, _| !tree.holds(path_key));
        self.pending
            .insert(tree.folder.clone(), PendingChange::Remove);
        self.removed_trees.push(tree);
        self.dirty = true;
    }

    pub fn clear(&mut self) {
        self.clear_except(&[]);
    }

    /// Forgets every entry except those of the folders `kept` and below: an unplugged
    /// source keeps its rows. Those too read as absent until [`Self::persist`].
    pub(crate) fn clear_except(&mut self, kept: &[PathBuf]) {
        self.kept_on_clear = kept.iter().map(|folder| key(folder)).collect();
        self.pending.clear();
        self.removed_trees.clear();
        self.clear_before_persist = true;
        self.dirty = true;
    }

    pub(crate) const fn has_unsaved(&self) -> bool {
        self.dirty
    }

    /// Row changes not yet persisted; the scan flushes by this count to bound memory.
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Runs a pass over the sources in one transaction: on its own, each lookup and
    /// seen-mark would take and release the database's locks. Batches persisted
    /// meanwhile commit with the pass, and a failed pass rolls all of them back.
    pub(crate) fn scan_pass<T>(&mut self, pass: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.conn
            .execute_batch("BEGIN")
            .context("begin scan transaction")?;
        let result = pass(self);
        if result.is_err() {
            // The caller has not committed the index either: keeping these rows would
            // record work the index never got.
            let _ = self.conn.execute_batch("ROLLBACK");
            return result;
        }
        if let Err(error) = self.conn.execute_batch("COMMIT") {
            // Never leave it open: every later flush would nest in it unseen.
            let _ = self.conn.execute_batch("ROLLBACK");
            return Err(error).context("commit scan transaction");
        }
        result
    }

    /// Starts a pass over the sources. The paths it sees go to a temporary table
    /// instead of a set in memory.
    pub(crate) fn begin_scan(&mut self) -> Result<()> {
        self.conn
            .execute_batch(
                "
                DROP TABLE IF EXISTS temp.current_scan_seen;
                CREATE TEMP TABLE current_scan_seen (
                    path TEXT PRIMARY KEY,
                    mtime INTEGER,
                    size INTEGER,
                    is_file INTEGER NOT NULL DEFAULT 0
                ) WITHOUT ROWID;
                ",
            )
            .context("initialize scan seen table")
    }

    /// Marks `path` as seen by the current pass, with what was found on disk when the
    /// pass compares it (see [`Self::scan_changes_after`]).
    pub(crate) fn mark_seen(&mut self, path: &Path, found: Option<Found>) -> Result<()> {
        let mtime = found.map(|found| found.mtime);
        let size = found.map(|found| u64_to_db_size(found.size));
        let is_file = found.is_some_and(|found| found.is_file);
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO temp.current_scan_seen(path, mtime, size, is_file)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .and_then(|mut stmt| stmt.execute(params![key(path), mtime, size, is_file]))
            .map(|_| ())
            .context("mark path seen")
    }

    /// The differences between the current pass and the catalogue after the path
    /// `after`, and the cursor to continue from (`None` once both are read). The
    /// catalogue must be persisted when the pass starts; rows written meanwhile all
    /// sort at or before `after`.
    pub(crate) fn scan_changes_after(
        &self,
        after: &str,
        limit: usize,
    ) -> Result<(Vec<ScanChange>, Option<String>)> {
        let page = |sql: &str, namespace: Option<&str>| -> Result<Vec<ScanRow>> {
            let mut stmt = self.conn.prepare_cached(sql).context("prepare scan page")?;
            let row = |row: &rusqlite::Row<'_>| {
                Ok(ScanRow {
                    path: row.get(0)?,
                    mtime: row.get(1)?,
                    size: row.get(2)?,
                    is_file: row.get(3)?,
                })
            };
            let rows = match namespace {
                Some(namespace) => stmt.query_map(params![namespace, after, limit as i64], row),
                None => stmt.query_map(params![after, limit as i64], row),
            }
            .context("query scan page")?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        };
        let seen = page(
            "SELECT path, mtime, size, is_file FROM temp.current_scan_seen
              WHERE path > ?1 ORDER BY path LIMIT ?2",
            None,
        )?;
        let known = if self.clear_before_persist {
            Vec::new()
        } else {
            page(
                "SELECT path, mtime, size, 0 FROM file_state
                  WHERE namespace = ?1 AND path > ?2 ORDER BY path LIMIT ?3",
                Some(&self.namespace),
            )?
        };
        // Past the last row of a full page the other side may still hold smaller paths,
        // so the merge stops there.
        let full_end = |rows: &[ScanRow]| {
            (rows.len() == limit)
                .then(|| rows.last().map(|row| row.path.clone()))
                .flatten()
        };
        let end = match (full_end(&seen), full_end(&known)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let changes = merge_scan_rows(seen, known, end.as_ref());
        Ok((changes, end))
    }

    /// Marks every catalogued path under `prefixes` as seen, so an unplugged source
    /// keeps its rows.
    pub(crate) fn mark_seen_prefixes(&mut self, prefixes: &[PathBuf]) -> Result<()> {
        for prefix in prefixes {
            let prefix_text = key(prefix);
            let (low, high) = subtree_range(&prefix_text);
            // A key range: length() and substr() count characters and would miss the
            // descendants of a non-ASCII prefix.
            self.conn
                .execute(
                    "
                    INSERT OR IGNORE INTO temp.current_scan_seen(path, mtime, size)
                    SELECT path, mtime, size FROM file_state
                    WHERE namespace = ?1
                      AND (path = ?2 OR (path >= ?3 AND path < ?4))
                    ",
                    params![self.namespace, prefix_text, low, high],
                )
                .with_context(|| format!("mark retained prefix {}", prefix.display()))?;
        }
        Ok(())
    }

    pub(crate) fn unseen_paths_after(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PathBuf>> {
        if limit == 0 || self.clear_before_persist {
            return Ok(Vec::new());
        }
        // The empty cursor sorts before every absolute path, so a bare `path > ?` also
        // starts a pass. Every keyset query here relies on that: with an `?2 = '' OR`
        // guard SQLite cannot seek the primary key, and each page scans from the
        // namespace's first row.
        self.path_page(
            "
            SELECT path FROM file_state
            WHERE namespace = ?1
              AND path > ?2
              AND NOT EXISTS (
                  SELECT 1 FROM temp.current_scan_seen AS seen
                  WHERE seen.path = file_state.path
              )
            ORDER BY path
            LIMIT ?3
            ",
            params![self.namespace, after.unwrap_or_default(), limit as i64],
            "unseen paths",
        )
    }

    pub(crate) fn paths_missing_from(
        &self,
        other_namespace: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PathBuf>> {
        if limit == 0 || self.clear_before_persist {
            return Ok(Vec::new());
        }
        self.path_page(
            "
            SELECT mine.path
            FROM file_state AS mine
            LEFT JOIN file_state AS catalog
              ON catalog.namespace = ?2 AND catalog.path = mine.path
            WHERE mine.namespace = ?1
              AND mine.path > ?3
              AND catalog.path IS NULL
            ORDER BY mine.path
            LIMIT ?4
            ",
            params![
                self.namespace,
                other_namespace,
                after.unwrap_or_default(),
                limit as i64
            ],
            "orphan namespace paths",
        )
    }

    /// The rows of `path` and of everything below it that `other_namespace` lacks, at
    /// most `limit`. It reads those rows alone, where [`Self::paths_missing_from`] reads
    /// the whole namespace.
    pub(crate) fn tree_missing_from(
        &self,
        other_namespace: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<PathBuf>> {
        let (low, high) = subtree_range(path);
        // Two selects: SQLite seeks neither side of `path = ? OR (path >= ? AND ...)`.
        self.path_page(
            "
            SELECT mine.path
            FROM (SELECT path FROM file_state WHERE namespace = ?1 AND path = ?3
                  UNION ALL
                  SELECT path FROM file_state
                   WHERE namespace = ?1 AND path >= ?4 AND path < ?5) AS mine
            WHERE NOT EXISTS (
                SELECT 1 FROM file_state WHERE namespace = ?2 AND path = mine.path)
            LIMIT ?6
            ",
            params![
                self.namespace,
                other_namespace,
                path,
                low,
                high,
                limit as i64
            ],
            "orphan tree paths",
        )
    }

    /// `sql` selects the path in its first column.
    fn path_page(
        &self,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
        what: &str,
    ) -> Result<Vec<PathBuf>> {
        let mut stmt = self
            .conn
            .prepare_cached(sql)
            .with_context(|| format!("prepare {what}"))?;
        let rows = stmt
            .query_map(params, |row| row.get::<_, String>(0))
            .with_context(|| format!("query {what}"))?;
        Ok(rows
            .map(|row| row.map(PathBuf::from))
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The next `limit` rows of this namespace after `after` whose `(mtime, size)`
    /// differs in `other_namespace` or is absent there. One indexed join finds them,
    /// without a `stat` or a query per file.
    pub(crate) fn entries_stale_against(
        &self,
        other_namespace: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<StaleEntry>> {
        if limit == 0 || self.clear_before_persist {
            return Ok(Vec::new());
        }
        let after = after.unwrap_or_default();
        let mut stmt = self
            .conn
            .prepare_cached(
                "
                SELECT catalog.path, catalog.mtime, catalog.size, done.mtime, done.size
                FROM file_state AS catalog
                LEFT JOIN file_state AS done
                  ON done.namespace = ?2 AND done.path = catalog.path
                WHERE catalog.namespace = ?1
                  AND catalog.path > ?3
                  AND (done.path IS NULL
                       OR done.mtime != catalog.mtime
                       OR done.size != catalog.size)
                ORDER BY catalog.path
                LIMIT ?4
                ",
            )
            .context("prepare stale-namespace query")?;
        let rows = stmt
            .query_map(
                params![self.namespace, other_namespace, after, limit as i64],
                |row| {
                    let done: (Option<i64>, Option<i64>) = (row.get(3)?, row.get(4)?);
                    Ok(StaleEntry {
                        path: PathBuf::from(row.get::<_, String>(0)?),
                        mtime: row.get(1)?,
                        size: db_size_to_u64(row.get(2)?),
                        done: done.0.zip(done.1.map(db_size_to_u64)),
                    })
                },
            )
            .context("query stale namespace entries")?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The next `limit` rows after `after` in path order, pending changes included. A
    /// page shorter than `limit` is the last one.
    pub fn entries_after(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(PathBuf, i64, u64)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let after_text = after.unwrap_or_default();
        // Stored rows a pending change overrides do not count toward the page, and a
        // pending row past the last stored row read waits for its page: either would
        // end the pass early or move the cursor past unread rows.
        let mut entries: Vec<(String, i64, u64)> = Vec::new();
        let mut stored_after = after_text.to_owned();
        let mut stored_done = self.clear_before_persist;
        while !stored_done && entries.len() < limit {
            let page = self.stored_page(&stored_after, limit)?;
            stored_done = page.len() < limit;
            if let Some((last, _, _)) = page.last() {
                stored_after.clone_from(last);
            }
            entries.extend(page.into_iter().filter(|(path, _, _)| {
                !self.pending.contains_key(path) && !self.in_removed_tree(path)
            }));
        }

        for (path, change) in &self.pending {
            if !after_text.is_empty() && path.as_str() <= after_text {
                continue;
            }
            if !stored_done && path.as_str() > stored_after.as_str() {
                continue;
            }
            if let PendingChange::Set(mtime, size) = *change {
                entries.push((path.clone(), mtime, size));
            }
        }
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        entries.truncate(limit);
        Ok(entries
            .into_iter()
            .map(|(path, mtime, size)| (PathBuf::from(path), mtime, size))
            .collect())
    }

    /// The next stored rows in path order, pending changes ignored.
    fn stored_page(&self, after: &str, limit: usize) -> Result<Vec<(String, i64, u64)>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "
                SELECT path, mtime, size FROM file_state
                WHERE namespace = ?1 AND path > ?2
                ORDER BY path
                LIMIT ?3
                ",
            )
            .context("prepare path batch query")?;
        let rows = stmt
            .query_map(params![self.namespace, after, limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    db_size_to_u64(row.get::<_, i64>(2)?),
                ))
            })
            .context("query path batch")?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Changes not yet persisted are counted.
    pub fn count(&self) -> Result<usize> {
        let mut count = if self.clear_before_persist {
            0usize
        } else {
            self.conn
                .query_row(
                    "SELECT COUNT(*) FROM file_state WHERE namespace = ?1",
                    params![self.namespace],
                    |row| row.get::<_, i64>(0),
                )?
                .max(0) as usize
        };
        for (path, change) in &self.pending {
            match change {
                PendingChange::Set(_, _) => {
                    if self.clear_before_persist || self.stored(path)?.is_none() {
                        count = count.saturating_add(1);
                    }
                }
                PendingChange::Remove => {
                    if !self.clear_before_persist && self.stored(path)?.is_some() {
                        count = count.saturating_sub(1);
                    }
                }
            }
        }
        Ok(count)
    }

    pub(crate) fn meta(&self, key: &str) -> rusqlite::Result<Option<i64>> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
    }

    /// `None` removes the key.
    pub(crate) fn set_meta(&self, key: &str, value: Option<i64>) -> Result<()> {
        match value {
            Some(value) => self.conn.execute(
                "INSERT INTO meta(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            ),
            None => self
                .conn
                .execute("DELETE FROM meta WHERE key = ?1", params![key]),
        }
        .with_context(|| format!("write meta {key}"))?;
        Ok(())
    }

    /// Reads every page of the database, the other namespaces' included.
    ///
    /// # Errors
    ///
    /// The database cannot be read, or is damaged (see [`is_damage`]).
    pub fn check(&self) -> Result<()> {
        let verdict: String = self
            .conn
            .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        if verdict != "ok" {
            let corrupt = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT);
            return Err(rusqlite::Error::SqliteFailure(corrupt, Some(verdict)).into());
        }
        Ok(())
    }

    /// Writes the pending changes in one transaction.
    ///
    /// # Errors
    ///
    /// When the transaction fails; the changes stay pending for the next call.
    pub fn persist(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A savepoint nests in the transaction of [`Self::scan_pass`]; on its own it is
        // a transaction.
        let tx = self.conn.savepoint().context("begin state transaction")?;
        if self.clear_before_persist {
            tx.execute(
                &format!("DELETE FROM file_state WHERE namespace = ?1 AND {OUTSIDE_KEPT}"),
                params![self.namespace, json_list(&self.kept_on_clear)?],
            )
            .context("clear state table")?;
        }
        // Ranges first: a path set again after its folder left must survive.
        for RemovedTree { folder, kept } in &self.removed_trees {
            let (low, high) = subtree_range(folder);
            tx.execute(
                &format!(
                    "DELETE FROM file_state
                      WHERE namespace = ?1 AND path >= ?3 AND path < ?4 AND {OUTSIDE_KEPT}"
                ),
                params![self.namespace, json_list(kept)?, low, high],
            )
            .with_context(|| format!("delete state tree {folder}"))?;
        }
        write_pending(&tx, &self.namespace, &self.pending)?;
        tx.commit().context("commit state transaction")?;
        self.note_changes();
        self.pending.clear();
        self.removed_trees.clear();
        self.clear_before_persist = false;
        self.kept_on_clear.clear();
        self.dirty = false;
        Ok(())
    }

    fn in_removed_tree(&self, path_key: &str) -> bool {
        self.removed_trees.iter().any(|tree| tree.holds(path_key))
    }
}

/// The rows outside the folders named in the JSON list `?2`. `json_each` has a `path`
/// column of its own.
const OUTSIDE_KEPT: &str = "NOT EXISTS (
    SELECT 1 FROM json_each(?2) AS kept
     WHERE file_state.path = kept.value
        OR (file_state.path >= kept.value || '/' AND file_state.path < kept.value || '0'))";

fn json_list(folders: &[String]) -> Result<String> {
    serde_json::to_string(folders).context("name the kept folders")
}

impl RemovedTree {
    /// Whether the row of `path_key`, which is not the folder's own, goes with the tree.
    fn holds(&self, path_key: &str) -> bool {
        let below = |folder: &str| {
            path_key
                .strip_prefix(folder)
                .is_some_and(|rest| rest.starts_with('/'))
        };
        below(&self.folder) && !self.kept.iter().any(|kept| path_key == kept || below(kept))
    }
}

/// Whether `error` says the state database is damaged or is no database, unlike one
/// that cannot be reached, as on a full disk.
pub fn is_damage(error: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    error.chain().any(|cause| {
        let code = cause
            .downcast_ref()
            .and_then(rusqlite::Error::sqlite_error_code);
        matches!(code, Some(DatabaseCorrupt | NotADatabase))
    })
}

/// Renames the state database to `*.damaged`, over an earlier one, and returns its new
/// path. No connection to it may be open.
pub(crate) fn set_aside(db_path: &Path) -> Result<PathBuf> {
    let aside = db_path.with_added_extension("damaged");
    let done_or_missing = |result: std::io::Result<()>| match result {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    };
    // The database first: SQLite drops a log left beside a missing database.
    for end in ["", "-wal", "-shm"] {
        let [from, to] = [db_path, &aside].map(|path| {
            let mut name = path.as_os_str().to_owned();
            name.push(end);
            name
        });
        done_or_missing(std::fs::remove_file(&to))
            .and_then(|()| done_or_missing(std::fs::rename(&from, &to)))
            .with_context(|| format!("set {} aside", from.display()))?;
    }
    Ok(aside)
}

fn key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn open_state_db(db_path: &Path) -> Result<Connection> {
    // Opening writes the schema, so it waits for a scan pass that holds the write lock.
    let conn = sqlite::open_store(db_path, Duration::from_secs(5))?;
    // Closing would copy the log into the file and wait for the disk, for seconds when it
    // is busy. A stop leaves the log for the next start to read, as a crash does.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    map_file(&conn)?;
    init_schema(&conn)?;
    Ok(conn)
}

/// Reads the first 64 MiB through the page cache instead of copying each page. For this
/// store alone: a disk error under a mapping kills the process, and only these rows can
/// be read from the sources again.
fn map_file(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("PRAGMA mmap_size = 67108864")
}

fn init_schema(conn: &Connection) -> Result<()> {
    // The mtime index serves [`CatalogueReader`], newest first. It is partial, so
    // writes to the other namespaces do not pay for it, and SQLite uses it only for a
    // query that names the namespace the same way.
    conn.execute_batch(&format!(
        "
        CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS file_state (
            namespace TEXT NOT NULL,
            path TEXT NOT NULL,
            mtime INTEGER NOT NULL,
            size INTEGER NOT NULL,
            PRIMARY KEY(namespace, path)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS file_state_name_by_mtime
            ON file_state(namespace, mtime) WHERE namespace = '{NAME_NAMESPACE}';
        ",
    ))
    .context("initialize state schema")
}

/// Stored bit for bit: the watch list keeps a folder's inode in the size column, and an
/// inode can use all 64 bits.
fn u64_to_db_size(size: u64) -> i64 {
    size.cast_signed()
}

fn db_size_to_u64(size: i64) -> u64 {
    size.cast_unsigned()
}

/// `(mtime, size)` in seconds and bytes; 0 for a time before 1970.
pub(crate) fn meta_pair(m: &std::fs::Metadata) -> (i64, u64) {
    (m.mtime().max(0), m.len())
}

/// The `(mtime, size)` of `path` itself, a link not followed; `None` when it cannot be
/// read.
pub fn meta(path: &Path) -> Option<(i64, u64)> {
    Some(meta_pair(&std::fs::symlink_metadata(path).ok()?))
}

#[cfg(test)]
mod tests;
