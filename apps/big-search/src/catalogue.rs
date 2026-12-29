//! Persisted `path → (mtime, size)` cache. Drives incremental dedup (unchanged
//! files are never re-extracted) and deletion detection on a full reconcile.
//! Stored in SQLite so each persist writes only changed rows instead of a full
//! JSON catalog rewrite.
use anyhow::{Context, Result};
use big_indexd_client::Filter;
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

mod changes;
mod rows;
pub use changes::{Changes, MAX_LISTED};
use rows::{merge_scan_rows, write_pending};

/// Namespace of the content-extraction state inside the shared state database.
pub const CONTENT_NAMESPACE: &str = "content";
/// Namespace of the name-catalogue state inside the shared state database.
pub const NAME_NAMESPACE: &str = "name";
/// Namespace of the folders the watcher holds a watch on, so a start can watch
/// them again without walking the sources (see `watch::saved_run_started`).
/// Rows carry no mtime or size.
pub const WATCH_NAMESPACE: &str = "watch";

pub struct State {
    db_path: PathBuf,
    namespace: String,
    conn: Connection,
    pending: HashMap<String, PendingChange>,
    /// Folders removed with everything under them since the last persist. Their
    /// rows are dropped as one key range when it runs, never read into memory.
    removed_trees: Vec<String>,
    clear_before_persist: bool,
    /// The folders whose rows that clear leaves.
    kept_on_clear: Vec<String>,
    dirty: bool,
    changes: Changes,
}

/// A difference a reconciliation pass found (see `State::scan_changes_after`).
#[derive(Debug, PartialEq, Eq)]
pub enum ScanChange {
    /// On disk with this `(mtime, size)`, which the catalogue records otherwise
    /// (`recorded`) or not at all.
    Seen {
        path: PathBuf,
        mtime: i64,
        size: u64,
        recorded: Option<(i64, u64)>,
    },
    /// In the catalogue, not seen by the pass.
    Gone(PathBuf),
}

#[derive(Clone, Copy)]
enum PendingChange {
    Set(i64, u64),
    Remove,
}

impl State {
    /// The `namespace` rows of the state database at `db_path`.
    ///
    /// # Errors
    ///
    /// The database cannot be created, opened or given its schema.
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

    /// [`State::open`], or an empty in-memory state that saves nothing when the
    /// database cannot be opened, so readers and the service keep going.
    pub fn load(db_path: &Path, namespace: &str) -> Self {
        State::open(db_path, namespace).unwrap_or_else(|error| {
            log::warn!(
                "state database {} unavailable, nothing will be saved: {error:#}",
                db_path.display()
            );
            State::in_memory(db_path.to_path_buf(), namespace)
        })
    }

    /// Start empty (used for a forced full rebuild): the first persist replaces
    /// every row of `namespace`.
    ///
    /// # Errors
    ///
    /// As [`State::open`].
    pub fn empty(db_path: &Path, namespace: &str) -> Result<Self> {
        let mut state = State::open(db_path, namespace)?;
        state.clear();
        Ok(state)
    }

    /// Whether `path` is recorded with this exact mtime+size (→ unchanged).
    pub fn unchanged(&self, path: &Path, mtime: i64, size: u64) -> bool {
        self.recorded(path) == Some((mtime, size))
    }

    /// The mtime and size `path` is catalogued with, or `None` when it is not
    /// catalogued. One lookup answers both of the scanner's questions: is it
    /// unchanged, and is it known at all.
    pub fn recorded(&self, path: &Path) -> Option<(i64, u64)> {
        let path_key = key(path);
        match self.pending.get(&path_key).copied() {
            Some(PendingChange::Set(mtime, size)) => Some((mtime, size)),
            Some(PendingChange::Remove) => None,
            None if self.clear_before_persist || self.in_removed_tree(&path_key) => None,
            None => self
                .conn
                .prepare_cached(
                    "SELECT mtime, size FROM file_state WHERE namespace = ?1 AND path = ?2",
                )
                .and_then(|mut stmt| {
                    stmt.query_row(params![self.namespace, path_key], |row| {
                        Ok((row.get::<_, i64>(0)?, db_size_to_u64(row.get::<_, i64>(1)?)))
                    })
                })
                .ok(),
        }
    }

    /// Whether `path` is catalogued at all (any mtime/size). A catalogued path
    /// already has its name document indexed, so a metadata-only change must
    /// not rewrite the name index.
    pub fn contains(&self, path: &Path) -> bool {
        let path_key = key(path);
        match self.pending.get(&path_key) {
            Some(PendingChange::Set(_, _)) => true,
            Some(PendingChange::Remove) => false,
            None if self.clear_before_persist || self.in_removed_tree(&path_key) => false,
            None => self.contains_persisted_key(&path_key),
        }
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
        // substr() and length() both count characters, so they agree with
        // each other whatever the path holds.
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

    /// Forget `path` and every path under it. A folder moved away, to the trash
    /// included, is one event naming the folder and none for what it held.
    pub fn remove_tree(&mut self, path: &Path) {
        let path_key = key(path);
        let (low, high) = subtree_range(&path_key);
        self.pending
            .retain(|key, _| !(key.as_str() >= low.as_str() && key.as_str() < high.as_str()));
        self.pending.insert(path_key.clone(), PendingChange::Remove);
        self.removed_trees.push(path_key);
        self.dirty = true;
    }

    /// Forget every entry. A `Rebuild` clears the index, so the cache must agree
    /// or unchanged-checks would skip re-indexing the wiped documents.
    pub fn clear(&mut self) {
        self.clear_except(&[]);
    }

    /// [`Self::clear`], leaving the rows of the folders `kept` and below: an
    /// unplugged source keeps its entries. They read as absent, like the rest,
    /// until [`Self::persist`].
    pub(crate) fn clear_except(&mut self, kept: &[PathBuf]) {
        self.kept_on_clear = kept.iter().map(|folder| key(folder)).collect();
        self.pending.clear();
        self.removed_trees.clear();
        self.clear_before_persist = true;
        self.dirty = true;
    }

    /// Whether [`Self::persist`] has something to write.
    pub(crate) const fn has_unsaved(&self) -> bool {
        self.dirty
    }

    /// Number of not-yet-flushed row changes. The scanner uses this to keep the
    /// pending map bounded on machines with little memory.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Run a reconciliation pass in one transaction. Each lookup and seen-mark
    /// would otherwise take and release the database's locks on its own, two
    /// `fcntl` and an `fstat` apiece. Batches persisted meanwhile commit with
    /// the pass, and a failed pass rolls all of them back.
    pub(crate) fn scan_pass<T>(&mut self, pass: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.conn
            .execute_batch("BEGIN")
            .context("begin scan transaction")?;
        let result = pass(self);
        if result.is_err() {
            // The caller has not committed the index either: keeping the
            // catalogue's half would record work the index never got.
            let _ = self.conn.execute_batch("ROLLBACK");
            return result;
        }
        if let Err(error) = self.conn.execute_batch("COMMIT") {
            // Never leave it open: every later flush would nest in it unseen.
            let _ = self.conn.execute_batch("ROLLBACK");
            // The pass's own failure, if any, says more than the commit's.
            result?;
            return Err(error).context("commit scan transaction");
        }
        result
    }

    /// Start a low-RAM reconciliation pass. Seen paths are recorded in a SQLite
    /// temporary B-tree instead of a process-wide `HashSet<String>`.
    pub(crate) fn begin_scan(&mut self) -> Result<()> {
        self.conn
            .execute_batch(
                "
                DROP TABLE IF EXISTS temp.current_scan_seen;
                CREATE TEMP TABLE current_scan_seen (
                    path TEXT PRIMARY KEY,
                    mtime INTEGER,
                    size INTEGER
                ) WITHOUT ROWID;
                ",
            )
            .context("initialize scan seen table")
    }

    /// Mark `path` as observed in the current reconciliation pass, with the
    /// `(mtime, size)` found on disk when the pass compares them (see
    /// [`Self::scan_changes_after`]).
    pub(crate) fn mark_seen(&mut self, path: &Path, found: Option<(i64, u64)>) -> Result<()> {
        let (mtime, size) = found.map_or((None, None), |(mtime, size)| {
            (Some(mtime), Some(u64_to_db_size(size)))
        });
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO temp.current_scan_seen(path, mtime, size)
                 VALUES (?1, ?2, ?3)",
            )
            .and_then(|mut stmt| stmt.execute(params![key(path), mtime, size]))
            .map(|_| ())
            .context("mark path seen")
    }

    /// What this pass saw that the catalogue does not hold, in path order and
    /// strictly after `after`, with the cursor to continue from (`None` once
    /// both sides are read).
    ///
    /// Both lists are read a page at a time in path order and merged here,
    /// where a lookup per path would cost three B-tree descents with the
    /// seen-mark and the deletion check. The catalogue must be persisted when
    /// the pass starts; rows written meanwhile all sort at or before `after`.
    pub(crate) fn scan_changes_after(
        &self,
        after: &str,
        limit: usize,
    ) -> Result<(Vec<ScanChange>, Option<String>)> {
        let page = |sql: &str,
                    namespace: Option<&str>|
         -> Result<Vec<(String, Option<i64>, Option<i64>)>> {
            let mut stmt = self.conn.prepare_cached(sql).context("prepare scan page")?;
            let row = |row: &rusqlite::Row<'_>| Ok((row.get(0)?, row.get(1)?, row.get(2)?));
            let rows = match namespace {
                Some(namespace) => stmt.query_map(params![namespace, after, limit as i64], row),
                None => stmt.query_map(params![after, limit as i64], row),
            }
            .context("query scan page")?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        };
        let seen = page(
            "SELECT path, mtime, size FROM temp.current_scan_seen
              WHERE path > ?1 ORDER BY path LIMIT ?2",
            None,
        )?;
        let known = if self.clear_before_persist {
            Vec::new()
        } else {
            page(
                "SELECT path, mtime, size FROM file_state
                  WHERE namespace = ?1 AND path > ?2 ORDER BY path LIMIT ?3",
                Some(&self.namespace),
            )?
        };
        // Past the last row of a full page the other side may still hold
        // smaller paths: stop there and continue from it next time.
        let full_end = |rows: &[(String, Option<i64>, Option<i64>)]| {
            (rows.len() == limit)
                .then(|| rows.last().map(|row| row.0.clone()))
                .flatten()
        };
        let end = match (full_end(&seen), full_end(&known)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let changes = merge_scan_rows(seen, known, end.as_ref());
        Ok((changes, end))
    }

    /// Mark every cached path under the retained prefixes as seen. Used for
    /// offline removable/network sources whose catalogues must not be deleted just
    /// because the mount is absent during this scan.
    pub(crate) fn mark_seen_prefixes(&mut self, prefixes: &[PathBuf]) -> Result<()> {
        for prefix in prefixes {
            let prefix_text = key(prefix);
            let (low, high) = subtree_range(&prefix_text);
            // A key range: length() and substr() count characters and would
            // miss the descendants of a non-ASCII prefix.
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

    /// Batch of cached paths not seen in the current scan, lexicographically after
    /// `after`. Batching avoids allocating the whole deletion set.
    pub(crate) fn unseen_paths_after(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PathBuf>> {
        if limit == 0 || self.clear_before_persist {
            return Ok(Vec::new());
        }
        // The empty cursor sorts before every (absolute) path, so a bare
        // `path > ?` also starts a pass. Every keyset query here relies on that:
        // an `?2 = '' OR` guard stops SQLite seeking the primary key, and each
        // page becomes a scan from the namespace's first row.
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

    /// Paths of this namespace (ordered, strictly after `after`) absent from
    /// `other_namespace`: the mirror of [`Self::entries_stale_against`].
    ///
    /// Deleting a file drops only its catalogue row; this finds the content
    /// rows and documents that would keep answering for paths that are gone.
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

    /// One page of the paths `sql` selects, in its first column.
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

    /// Rows of this namespace (path-ordered, strictly after `after`) whose
    /// `(mtime, size)` is absent or different in `other_namespace` of the same
    /// database. Streams the pending-work set in one indexed SQL join instead of
    /// re-walking the catalogue with a `stat` + a SELECT per file.
    pub(crate) fn entries_stale_against(
        &self,
        other_namespace: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(PathBuf, i64, u64)>> {
        if limit == 0 || self.clear_before_persist {
            return Ok(Vec::new());
        }
        let after = after.unwrap_or_default();
        let mut stmt = self
            .conn
            .prepare_cached(
                "
                SELECT catalog.path, catalog.mtime, catalog.size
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
                    Ok((
                        PathBuf::from(row.get::<_, String>(0)?),
                        row.get::<_, i64>(1)?,
                        db_size_to_u64(row.get::<_, i64>(2)?),
                    ))
                },
            )
            .context("query stale namespace entries")?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// Recorded `(path, mtime, size)` after `after`, sorted, pending changes
    /// included. Used by bounded catalogue passes instead of materializing the
    /// full catalogue: a page shorter than `limit` is the last one.
    ///
    /// # Errors
    ///
    /// Returns an error when the catalogue database cannot be queried.
    pub fn entries_after(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(PathBuf, i64, u64)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let after_text = after.unwrap_or_default();
        // Stored rows a pending change overrides do not count toward the page,
        // and a pending row past the last stored row read waits for its page:
        // either would end the pass early or move the cursor past unread rows.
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

    /// Up to `limit` stored rows after `after`, in path order, pending changes ignored.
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

    /// How many paths are catalogued, changes not yet persisted included.
    ///
    /// # Errors
    ///
    /// The database cannot be read.
    pub fn len(&self) -> Result<usize> {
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
                    if self.clear_before_persist || !self.contains_persisted_key(path) {
                        count = count.saturating_add(1);
                    }
                }
                PendingChange::Remove => {
                    if !self.clear_before_persist && self.contains_persisted_key(path) {
                        count = count.saturating_sub(1);
                    }
                }
            }
        }
        Ok(count)
    }

    /// Whether nothing is catalogued, or the database cannot be read.
    pub fn is_empty(&self) -> bool {
        self.len().unwrap_or(0) == 0
    }

    /// The value stored under `key` in the database's `meta` table.
    pub(crate) fn meta(&self, key: &str) -> rusqlite::Result<Option<i64>> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
    }

    /// Store `value` under `key` in the `meta` table, or remove the key.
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

    fn contains_persisted_key(&self, path: &str) -> bool {
        self.conn
            .prepare_cached("SELECT 1 FROM file_state WHERE namespace = ?1 AND path = ?2")
            .and_then(|mut stmt| stmt.query_row(params![self.namespace, path], |_| Ok(())))
            .is_ok()
    }

    /// Read every page of the database, the other namespaces' included.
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

    /// Persist changed rows in one SQLite transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when the transaction fails; the changes stay pending for the next call.
    pub fn persist(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A savepoint, so a flush inside a scan pass nests in its transaction
        // (see [`Self::scan_pass`]); on its own it is a transaction like any.
        let tx = self.conn.savepoint().context("begin state transaction")?;
        if self.clear_before_persist {
            // `json_each` has a `path` column of its own.
            tx.execute(
                "DELETE FROM file_state WHERE namespace = ?1 AND NOT EXISTS (
                     SELECT 1 FROM json_each(?2) AS kept
                      WHERE file_state.path = kept.value
                         OR (file_state.path >= kept.value || '/' AND file_state.path < kept.value || '0'))",
                params![
                    self.namespace,
                    serde_json::to_string(&self.kept_on_clear).context("name the kept folders")?
                ],
            )
            .context("clear state table")?;
        }
        // Ranges first: a path set again after its folder left must survive.
        for dir in &self.removed_trees {
            let (low, high) = subtree_range(dir);
            tx.execute(
                "DELETE FROM file_state WHERE namespace = ?1 AND path >= ?2 AND path < ?3",
                params![self.namespace, low, high],
            )
            .with_context(|| format!("delete state tree {dir}"))?;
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

    /// Journal mode of the backing connection (tests assert the low-memory tuning).
    #[cfg(test)]
    fn journal_mode(&self) -> String {
        self.conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap_or_default()
    }

    fn in_memory(db_path: PathBuf, namespace: &str) -> Self {
        let conn = Connection::open_in_memory().expect("in-memory sqlite state opens");
        init_schema(&conn).expect("in-memory sqlite state schema initializes");
        State {
            db_path,
            namespace: namespace.to_owned(),
            conn,
            pending: HashMap::new(),
            removed_trees: Vec::new(),
            clear_before_persist: false,
            kept_on_clear: Vec::new(),
            dirty: false,
            changes: Changes::default(),
        }
    }

    /// Whether `path_key` lies under a folder removed since the last persist,
    /// so its persisted row does not count.
    fn in_removed_tree(&self, path_key: &str) -> bool {
        self.removed_trees.iter().any(|dir| {
            path_key
                .strip_prefix(dir.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        })
    }
}

/// Whether `error` says the state database is damaged or is no database, unlike
/// one that cannot be reached, as on a full disk.
pub fn is_damage(error: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    error.chain().any(|cause| {
        let code = cause
            .downcast_ref()
            .and_then(rusqlite::Error::sqlite_error_code);
        matches!(code, Some(DatabaseCorrupt | NotADatabase))
    })
}

/// Rename the state database at `db_path` to `*.damaged`, over an earlier one,
/// and return its new path. No connection to it may be open.
///
/// # Errors
///
/// A file cannot be renamed.
pub fn set_aside(db_path: &Path) -> Result<PathBuf> {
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

/// The order of a catalogue listing.
#[derive(Clone, Copy)]
pub enum ListOrder {
    /// Newest recorded modification first.
    Newest,
    /// Largest recorded size first.
    Largest,
}

/// Read side of the name catalogue, for the `list` and `largest` query modes:
/// the paths the daemon catalogues with the mtime and size it last recorded,
/// so a listing is ordered and counted without a `stat` per file.
///
/// One per IPC connection, like [`crate::origin::OriginReader`]: it holds a
/// `RefCell<Connection>`, so it is not shareable, and it opens nothing until
/// the first listing. The connection is read-only.
pub struct CatalogueReader {
    db_path: PathBuf,
    conn: RefCell<Option<Connection>>,
}

impl CatalogueReader {
    /// A reader of the state database at `db_path`.
    pub fn new(db_path: &Path) -> Self {
        Self {
            db_path: db_path.to_path_buf(),
            conn: RefCell::new(None),
        }
    }

    /// The catalogued paths matching `filter` in `order` (ties by path),
    /// `limit` of them from `offset`, and how many match in all.
    ///
    /// `under` excludes the folder itself and respects the directory boundary
    /// (`/home/a` does not hold `/home/ab`); an empty or root `under` holds
    /// everything. `ext` matches the end of the path, ASCII case-insensitively.
    /// `mtime` and `size` compare the recorded values. `mime` is not recorded
    /// here and is ignored. A missing database is an empty catalogue.
    ///
    /// # Errors
    ///
    /// The database exists but cannot be opened or read.
    pub fn list(
        &self,
        filter: &Filter,
        order: ListOrder,
        offset: usize,
        limit: usize,
    ) -> Result<(usize, Vec<String>)> {
        if !self.db_path.exists() {
            return Ok((0, Vec::new()));
        }
        let Some((count_where, count_args)) = catalogue_where(filter, false) else {
            return Ok((0, Vec::new()));
        };
        let mut slot = self.conn.borrow_mut();
        let conn = match &mut *slot {
            Some(conn) => conn,
            empty => empty.insert(open_catalogue_reader(&self.db_path)?),
        };
        // ast-grep-ignore: rust-sql-format (the clause is built from fixed fragments; every value is bound)
        let total: i64 = conn
            .prepare_cached(&format!(
                "SELECT COUNT(*) FROM file_state WHERE {count_where}"
            ))
            .and_then(|mut stmt| stmt.query_row(params_from_iter(count_args), |row| row.get(0)))
            .context("count catalogue matches")?;
        let total = usize::try_from(total).unwrap_or(0);
        if limit == 0 || offset >= total {
            return Ok((total, Vec::new()));
        }
        // Newest first reads the mtime index from the newest end and stops once
        // the page is full. `+path` keeps SQLite from preferring a primary-key
        // range for `under` instead, which would sort every file in the folder:
        // for a home folder that is the whole catalogue. Largest first has no
        // index to read, so the primary-key range narrows the rows and SQLite
        // sorts them keeping only the top `offset + limit`.
        let (hide_path_range, column) = match order {
            ListOrder::Newest => (true, "mtime"),
            ListOrder::Largest => (false, "size"),
        };
        let Some((page_where, mut page_args)) = catalogue_where(filter, hide_path_range) else {
            return Ok((total, Vec::new()));
        };
        page_args.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
        page_args.push(Value::Integer(i64::try_from(offset).unwrap_or(i64::MAX)));
        // ast-grep-ignore: rust-sql-format (the clause and the column come from fixed fragments; every value is bound)
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT path FROM file_state WHERE {page_where}
                 ORDER BY {column} DESC, path LIMIT ? OFFSET ?"
            ))
            .context("prepare catalogue page")?;
        let paths = stmt
            .query_map(params_from_iter(page_args), |row| row.get::<_, String>(0))
            .context("read catalogue page")?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((total, paths))
    }
}

/// The `WHERE` clause and its arguments selecting `filter` from the name
/// namespace, or `None` when no path can match (every `ext` is one no file
/// name ends in). `hide_path_range` writes the `under` range so that SQLite
/// cannot answer it from the primary key.
fn catalogue_where(filter: &Filter, hide_path_range: bool) -> Option<(String, Vec<Value>)> {
    // A literal namespace, not a parameter: the partial mtime index is only
    // usable when SQLite can see the query asks for the namespace it covers.
    let mut clause = format!("namespace = '{NAME_NAMESPACE}'");
    let mut args = Vec::new();
    if let Some(dir) = filter
        .under
        .as_deref()
        .map(|dir| dir.trim_end_matches('/'))
        .filter(|dir| !dir.is_empty())
    {
        let column = if hide_path_range { "+path" } else { "path" };
        clause.push_str(&format!(" AND {column} >= ? AND {column} < ?"));
        let (low, high) = subtree_range(dir);
        args.push(Value::Text(low));
        args.push(Value::Text(high));
    }
    if !filter.ext.is_empty() {
        // Grouped by length, so each row costs one `substr` per length instead
        // of one per extension.
        let mut by_length: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for ext in &filter.ext {
            let ext = ext.trim_start_matches('.').to_ascii_lowercase();
            // An extension is never empty and never holds a dot or a slash, so
            // the name index matches nothing for these either.
            if ext.is_empty() || ext.contains(['.', '/']) {
                continue;
            }
            let suffix = format!(".{ext}");
            by_length
                .entry(suffix.chars().count())
                .or_default()
                .push(suffix);
        }
        if by_length.is_empty() {
            return None;
        }
        let mut any = Vec::new();
        for (length, suffixes) in by_length {
            any.push(format!(
                "lower(substr(path, -{length})) IN ({})",
                vec!["?"; suffixes.len()].join(", ")
            ));
            args.extend(suffixes.into_iter().map(Value::Text));
        }
        clause.push_str(&format!(" AND ({})", any.join(" OR ")));
    }
    if let Some([low, high]) = filter.mtime {
        clause.push_str(" AND mtime BETWEEN ? AND ?");
        args.extend([Value::Integer(low), Value::Integer(high)]);
    }
    if let Some([low, high]) = filter.size {
        clause.push_str(" AND size BETWEEN ? AND ?");
        args.extend([
            Value::Integer(i64::try_from(low).unwrap_or(i64::MAX)),
            Value::Integer(i64::try_from(high).unwrap_or(i64::MAX)),
        ]);
    }
    Some((clause, args))
}

fn open_catalogue_reader(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open {} read-only", db_path.display()))?;
    // Readers never wait on a WAL writer; this only covers its rare exclusive
    // moments (recovery, a WAL restart).
    conn.busy_timeout(std::time::Duration::from_millis(250))?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    limit_memory(&conn);
    Ok(conn)
}

fn key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The keys strictly under `dir`: text compares bytewise and '0' is the byte
/// after '/'.
fn subtree_range(dir: &str) -> (String, String) {
    (format!("{dir}/"), format!("{dir}0"))
}

fn open_state_db(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(db_path).with_context(|| format!("open {}", db_path.display()))?;
    // Opening writes (init_schema), so an open while a scan pass holds the
    // write lock waits up to 5 s, then fails into the in-memory fallback.
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    tune_connection_for_low_memory(&conn);
    init_schema(&conn)?;
    Ok(conn)
}

fn tune_connection_for_low_memory(conn: &Connection) {
    let _ = conn.execute_batch(
        "
        PRAGMA foreign_keys = ON;
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA journal_size_limit = 1048576;
        ",
    );
    limit_memory(conn);
}

fn limit_memory(conn: &Connection) {
    // Keep SQLite's page cache small and let large scans spill temp
    // B-trees to disk instead of anonymous process memory. mmap is capped: it uses
    // virtual address space and the kernel page cache, not a preallocated heap.
    let _ = conn.execute_batch(
        "
        PRAGMA temp_store = FILE;
        PRAGMA cache_size = -2048;
        PRAGMA mmap_size = 67108864;
        ",
    );
}

fn init_schema(conn: &Connection) -> Result<()> {
    // The mtime index serves the `list` query (`CatalogueReader`), which reads
    // the name catalogue newest first. Partial, so the content namespace's
    // writes do not pay for it; it must name the namespace the way the query
    // does, or SQLite cannot use it.
    conn.execute_batch(&format!(
        "
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value INTEGER NOT NULL
        );
        INSERT OR IGNORE INTO meta(key, value) VALUES ('schema_version', 1);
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

/// Stored bit for bit: the watch list keeps a folder's inode in the size
/// column, and an inode can use all 64 bits.
fn u64_to_db_size(size: u64) -> i64 {
    size.cast_signed()
}

fn db_size_to_u64(size: i64) -> u64 {
    size.cast_unsigned()
}

/// `(mtime_secs, size)` from already-fetched metadata (no extra stat).
pub fn meta_pair(m: &std::fs::Metadata) -> (i64, u64) {
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (mtime, m.len())
}

/// `(mtime_secs, size)` for `path`, or `None` if it cannot be stat'd.
pub fn meta(path: &Path) -> Option<(i64, u64)> {
    Some(meta_pair(&std::fs::symlink_metadata(path).ok()?))
}

/// Remove deleted rows from the files of the database, not only from its
/// tables: `VACUUM` writes the new pages to the write-ahead log, which keeps the
/// old ones until it is emptied.
///
/// # Errors
///
/// Returns an error when the database cannot be rewritten, or another connection
/// still reads the rows.
pub(crate) fn erase_deleted_rows(conn: &Connection) -> Result<()> {
    conn.execute_batch("VACUUM")?;
    let busy: bool = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    anyhow::ensure!(
        !busy,
        "deleted rows stay on disk while another connection reads them; try again"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
