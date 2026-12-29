//! How this program opens the databases it writes, and what each of them asks
//! of a path key. A store adds its own schema and how long it waits for a lock.

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

/// Open the database at `path` to write it, creating the file and its folder.
/// A statement waits up to `busy_wait` for another connection's lock.
pub(crate) fn open_store(path: &Path, busy_wait: Duration) -> Result<Connection> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).with_context(|| format!("create {}", folder.display()))?;
    }
    let open = || -> rusqlite::Result<Connection> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(busy_wait)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA journal_size_limit = 1048576;
             PRAGMA foreign_keys = ON;",
        )?;
        limit_memory(&conn)?;
        Ok(conn)
    };
    open().with_context(|| format!("open {}", path.display()))
}

/// Open the existing database at `path` to read it, waiting up to `busy_wait`
/// for the rare moments a writer keeps readers out.
pub(crate) fn open_read_only(path: &Path, busy_wait: Duration) -> Result<Connection> {
    let open = || -> rusqlite::Result<Connection> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(busy_wait)?;
        conn.pragma_update(None, "query_only", true)?;
        limit_memory(&conn)?;
        Ok(conn)
    };
    open().with_context(|| format!("open {} read-only", path.display()))
}

/// A page cache of 2 MiB at most, and sorts too large for it on disk.
fn limit_memory(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("PRAGMA cache_size = -2048; PRAGMA temp_store = FILE;")
}

/// The keys strictly under the folder `key`, as a range closed below and open
/// above: text compares bytewise and `0` is the byte after `/`.
pub(crate) fn subtree_range(key: &str) -> (String, String) {
    (format!("{key}/"), format!("{key}0"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_pass_an_open_write() {
        let dir = crate::test_env::scratch_dir("bs-sqlite");
        let path = dir.join("folder/store.sqlite");
        let writer = open_store(&path, Duration::ZERO).unwrap();
        writer
            .execute_batch("CREATE TABLE t (n); INSERT INTO t VALUES (1);")
            .unwrap();
        writer
            .execute_batch("BEGIN EXCLUSIVE; INSERT INTO t VALUES (2);")
            .unwrap();
        let rows: i64 = open_read_only(&path, Duration::ZERO)
            .unwrap()
            .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }
}
