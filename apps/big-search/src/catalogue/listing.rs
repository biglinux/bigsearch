//! The name catalogue as the `list` and `largest` query modes read it.

use super::{NAME_NAMESPACE, map_file};
use crate::sqlite::{self, subtree_range};
use anyhow::{Context, Result};
use big_indexd_client::Filter;
use rusqlite::types::Value;
use rusqlite::{Connection, params_from_iter};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    let conn = sqlite::open_read_only(db_path, Duration::from_millis(250))?;
    map_file(&conn)?;
    Ok(conn)
}

#[cfg(test)]
mod tests;
