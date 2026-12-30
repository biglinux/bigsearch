//! The rows of the catalogue table: a page of a scan's rows merged with the stored
//! ones, and the pending changes written.

use super::{PendingChange, ScanChange, db_size_to_u64, u64_to_db_size};
use anyhow::{Context, Result};
use rusqlite::params;
use std::collections::HashMap;
use std::path::PathBuf;

/// A row of a scan's page, seen on disk or stored.
pub(super) struct ScanRow {
    pub(super) path: String,
    pub(super) mtime: Option<i64>,
    pub(super) size: Option<i64>,
    /// Known only of a row seen on disk.
    pub(super) is_file: bool,
}

/// Merges a page of seen rows with a page of catalogue rows, both in path order. Rows
/// past `end` wait for the next page.
pub(super) fn merge_scan_rows(
    seen: Vec<ScanRow>,
    known: Vec<ScanRow>,
    end: Option<&String>,
) -> Vec<ScanChange> {
    let within = |path: &String| end.is_none_or(|end| path <= end);
    let mut changes = Vec::new();
    let mut seen = seen.into_iter().filter(|row| within(&row.path)).peekable();
    let mut known = known.into_iter().filter(|row| within(&row.path)).peekable();
    loop {
        let order = match (seen.peek(), known.peek()) {
            (None, None) => break,
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(s), Some(k)) => s.path.cmp(&k.path),
        };
        match order {
            std::cmp::Ordering::Greater => {
                let gone = known.next().expect("peeked");
                changes.push(ScanChange::Gone(PathBuf::from(gone.path)));
            }
            order => {
                let found = seen.next().expect("peeked");
                let recorded = if order.is_eq() {
                    let row = known.next().expect("peeked");
                    Some((
                        row.mtime.unwrap_or(0),
                        db_size_to_u64(row.size.unwrap_or(0)),
                    ))
                } else {
                    None
                };
                // Marked as seen without metadata: nothing to compare.
                let (Some(mtime), Some(size)) = (found.mtime, found.size) else {
                    continue;
                };
                let size = db_size_to_u64(size);
                if recorded != Some((mtime, size)) {
                    changes.push(ScanChange::Seen {
                        path: PathBuf::from(found.path),
                        mtime,
                        size,
                        is_file: found.is_file,
                        recorded,
                    });
                }
            }
        }
    }
    changes
}

pub(super) fn write_pending(
    tx: &rusqlite::Savepoint<'_>,
    namespace: &str,
    pending: &HashMap<String, PendingChange>,
) -> Result<()> {
    let mut upsert = tx
        .prepare_cached(
            "INSERT INTO file_state(namespace, path, mtime, size)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(namespace, path) DO UPDATE
                 SET mtime = excluded.mtime, size = excluded.size",
        )
        .context("prepare state upsert")?;
    let mut delete = tx
        .prepare_cached("DELETE FROM file_state WHERE namespace = ?1 AND path = ?2")
        .context("prepare state delete")?;
    for (path, change) in pending {
        match *change {
            PendingChange::Set(mtime, size) => {
                upsert
                    .execute(params![namespace, path, mtime, u64_to_db_size(size)])
                    .with_context(|| format!("upsert state {}", path))?;
            }
            PendingChange::Remove => {
                delete
                    .execute(params![namespace, path])
                    .with_context(|| format!("delete state {}", path))?;
            }
        }
    }
    Ok(())
}
