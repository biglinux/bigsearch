//! The rows of the store against the files at their paths: which documents are gone,
//! moved behind a link or replaced by another file, and when the versions of a missing
//! one are forgotten.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::SharedHistory;
use super::store::{BEHIND_LINK, Kept, all_rows, kept_at, park};
use crate::epoch::now_secs;

/// How long versions outlive the document they were kept of.
pub(super) const MISSING_GRACE_DAYS: i64 = 7;
const MISSING_GRACE_SECONDS: i64 = MISSING_GRACE_DAYS * 24 * 60 * 60;

#[derive(Clone, Copy)]
enum AtKey {
    /// Its document, or a file the watcher heard arrive.
    Document,
    /// Another file, which arrived while nothing watched, or where the document
    /// was found gone or behind a link.
    Other,
    Nothing,
    /// Below a folder without permission or on a failing disk: the row stays as
    /// it was.
    Unreadable,
    /// A link on the way: the person moved the document, and the disk it is on
    /// may be unplugged.
    Link,
}

/// Check every row against the file at its key: park one that another file took
/// over unheard, count one whose file is gone missing, and forget those missing
/// past the grace period (DESIGN.md, Versions). The watcher runs it before its
/// first watch, so changes made while the service was stopped are settled before
/// any is heard; the worker runs it once an hour.
///
/// The store is not locked while the filesystem is asked about every document, so a
/// row renamed or saved meanwhile is left for the next sweep.
pub fn check_kept_paths(history: &SharedHistory) -> Result<()> {
    let (rows, started_at) = {
        let store = history.lock();
        let Some(conn) = &store.conn else {
            return Ok(());
        };
        (all_rows(conn)?, store.started_at)
    };
    let mut linked_folders: HashMap<PathBuf, bool> = HashMap::new();
    let checked: Vec<_> = rows
        .into_iter()
        .map(|(path, kept)| {
            let found = path.as_deref().map_or(AtKey::Nothing, |path| {
                at_key(Path::new(path), &kept, started_at, &mut linked_folders)
            });
            (path, kept, found)
        })
        .collect();

    let now = now_secs();
    let mut store = history.lock();
    let Some(conn) = &store.conn else {
        return Ok(());
    };
    let mut expired = Vec::new();
    let mut newly_missing = false;
    for (path, kept, found) in checked {
        newly_missing |= matches!(found, AtKey::Nothing) && kept.missing_since.is_none();
        match found {
            AtKey::Other => park_if_unchanged(conn, &kept, path.as_deref())?,
            AtKey::Link => set_missing(conn, &kept, path.as_deref(), BEHIND_LINK)?,
            AtKey::Unreadable => {}
            AtKey::Document | AtKey::Nothing => {
                let exists = matches!(found, AtKey::Document);
                if note_presence(conn, &kept, path.as_deref(), exists, now)? {
                    expired.push(kept.id);
                }
            }
        }
    }
    let erased = store.erase_rows(conn, &expired);
    store.budget_unchecked |= newly_missing;
    erased
}

fn at_key(
    path: &Path,
    kept: &Kept,
    started_at: i64,
    linked_folders: &mut HashMap<PathBuf, bool>,
) -> AtKey {
    let metadata = std::fs::symlink_metadata(path);
    if metadata.as_ref().is_ok_and(std::fs::Metadata::is_symlink)
        || is_below_link(path, linked_folders)
    {
        return AtKey::Link;
    }
    let Ok(metadata) = metadata else {
        return if is_gone(path) {
            AtKey::Nothing
        } else {
            AtKey::Unreadable
        };
    };
    let unheard = super::born(&metadata).is_some_and(|born| born < started_at);
    if (unheard || kept.missing_since.is_some()) && !kept.records(&metadata) {
        AtKey::Other
    } else {
        AtKey::Document
    }
}

/// Whether nothing is at `path`. A file that cannot be asked about is not gone.
fn is_gone(path: &Path) -> bool {
    std::fs::metadata(path).is_err_and(|error| crate::paths::is_absent(error.kind()))
}

/// Whether a folder on the way to `path` is a link, one leading nowhere
/// included. A key was a real path when kept, so the link came later.
pub(super) fn is_below_link(path: &Path, linked_folders: &mut HashMap<PathBuf, bool>) -> bool {
    let Some(folder) = path.parent() else {
        return false;
    };
    *linked_folders
        .entry(folder.to_path_buf())
        .or_insert_with(|| folder.ancestors().any(Path::is_symlink))
}

fn park_if_unchanged(conn: &rusqlite::Connection, kept: &Kept, path: Option<&str>) -> Result<()> {
    if let Some(path) = path
        && is_unchanged(conn, kept, path)?
    {
        park(conn, kept.id)?;
    }
    Ok(())
}

fn is_unchanged(conn: &rusqlite::Connection, kept: &Kept, path: &str) -> Result<bool> {
    Ok(kept_at(conn, Path::new(path))?.is_some_and(|now_kept| now_kept == *kept))
}

fn set_missing(
    conn: &rusqlite::Connection,
    kept: &Kept,
    path: Option<&str>,
    since: i64,
) -> Result<()> {
    if let Some(path) = path
        && !is_unchanged(conn, kept, path)?
    {
        return Ok(());
    }
    if kept.missing_since != Some(since) {
        conn.execute(
            "UPDATE files SET missing_since = ?3
              WHERE id = ?1 AND current_path IS ?2 AND missing_since IS ?4",
            params![kept.id, path, since, kept.missing_since],
        )?;
    }
    Ok(())
}

/// Record whether the row's document exists: one back in place stops counting as
/// missing, one just gone starts its grace period. True when the grace period
/// has run out and the row is unchanged.
fn note_presence(
    conn: &rusqlite::Connection,
    kept: &Kept,
    path: Option<&str>,
    exists: bool,
    now: i64,
) -> Result<bool> {
    let id = kept.id;
    match (exists, kept.missing_since) {
        (true, Some(_)) => {
            conn.execute(
                "UPDATE files SET missing_since = NULL WHERE id = ?1 AND current_path IS ?2",
                params![id, path],
            )?;
        }
        (false, None | Some(BEHIND_LINK)) => set_missing(conn, kept, path, now)?,
        (false, Some(since)) if now - since > MISSING_GRACE_SECONDS => {
            let unchanged: Option<i64> = conn
                .query_row(
                    "SELECT id FROM files
                      WHERE id = ?1 AND current_path IS ?2 AND missing_since = ?3",
                    params![id, path, since],
                    |row| row.get(0),
                )
                .optional()?;
            return Ok(unchanged.is_some());
        }
        _ => {}
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;
    use crate::history::store::open_store;
    use crate::history::tests::store_with;

    #[test]
    fn missing_documents_expire_after_the_grace() {
        let dir = crate::test_env::scratch_dir("bs-history-missing");
        let present = dir.join("present.md");
        std::fs::write(&present, b"x").unwrap();
        let ino = std::fs::metadata(&present).unwrap().ino().cast_signed();
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        let long_ago = now_secs() - MISSING_GRACE_SECONDS - 1;
        for (id, path, missing_since) in [
            (
                1,
                Some(present.to_string_lossy().into_owned()),
                Some(long_ago),
            ),
            (2, Some("/gone/old.md".to_string()), Some(long_ago)),
            (3, Some("/gone/new.md".to_string()), None),
            (4, None, Some(long_ago)),
            (5, None, Some(now_secs())),
        ] {
            conn.execute(
                "INSERT INTO files(id, current_path, ino, created_at, missing_since)
                 VALUES (?1, ?2, ?3, 0, ?4)",
                params![id, path, ino, missing_since],
            )
            .unwrap();
        }
        let history = SharedHistory::new(store_with(conn, &dir));
        check_kept_paths(&history).unwrap();

        let store = history.lock();
        let rows: Vec<(i64, Option<i64>)> = store
            .conn
            .as_ref()
            .unwrap()
            .prepare("SELECT id, missing_since FROM files ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0], (1, None));
        assert!(rows[1].0 == 3 && rows[1].1.is_some(), "{rows:?}");
        assert_eq!(rows[2].0, 5, "{rows:?}");
    }

    /// Rows recording `real/own.odt`: at its key, at `real/other.odt`, at
    /// `alias/own.odt` through a link to `real`, and at a key with no file.
    fn rows_of_own(name: &str) -> (crate::test_env::ScratchDir, SharedHistory) {
        let dir = crate::test_env::scratch_dir(name);
        std::fs::create_dir(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("alias")).unwrap();
        let (own, other) = (dir.join("real/own.odt"), dir.join("real/other.odt"));
        std::fs::write(&own, b"own").unwrap();
        std::fs::write(&other, b"other").unwrap();
        let metadata = std::fs::metadata(&own).unwrap();
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        for (id, key) in [
            (1, own),
            (2, other),
            (3, dir.join("alias/own.odt")),
            (4, dir.join("real/gone.odt")),
        ] {
            conn.execute(
                "INSERT INTO files(id, current_path, ino, born, created_at)
                 VALUES (?1, ?2, ?3, ?4, 0)",
                params![
                    id,
                    key.to_str().unwrap(),
                    metadata.ino().cast_signed(),
                    crate::history::born(&metadata)
                ],
            )
            .unwrap();
        }
        let history = SharedHistory::new(store_with(conn, &dir));
        (dir, history)
    }

    fn row_states(history: &SharedHistory) -> Vec<(i64, bool, bool)> {
        history
            .lock()
            .conn
            .as_ref()
            .unwrap()
            .prepare(
                "SELECT id, parked_from IS NOT NULL, missing_since IS NOT NULL
                   FROM files ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn kept_paths_checked_after_start() {
        let (_dir, history) = rows_of_own("bs-history-kept-after-start");
        history.lock().started_at = i64::MAX;
        check_kept_paths(&history).unwrap();
        assert_eq!(
            row_states(&history),
            [
                (1, false, false),
                (2, true, true),
                (3, false, true),
                (4, false, true)
            ]
        );
    }

    /// The disk of a folder moved behind a link may be unplugged, so its versions
    /// expire only a grace period after the link is removed or the row is parked.
    #[test]
    fn versions_behind_link_kept() {
        let (dir, history) = rows_of_own("bs-history-behind-link");
        history.lock().started_at = i64::MAX;
        let execute = |sql: &str| {
            let store = history.lock();
            store.conn.as_ref().unwrap().execute(sql, []).unwrap();
        };
        let missing_since = || -> i64 {
            check_kept_paths(&history).unwrap();
            let store = history.lock();
            let sql = "SELECT missing_since FROM files WHERE id = 3";
            let conn = store.conn.as_ref().unwrap();
            conn.query_row(sql, [], |row| row.get(0)).unwrap()
        };
        let started = now_secs();
        execute("UPDATE files SET missing_since = 1 WHERE id = 3");
        assert_eq!(missing_since(), BEHIND_LINK);
        std::fs::rename(dir.join("real"), dir.join("unplugged")).unwrap();
        assert_eq!(missing_since(), BEHIND_LINK);
        std::fs::remove_file(dir.join("alias")).unwrap();
        assert!((started..=now_secs()).contains(&missing_since()));

        execute(&format!(
            "UPDATE files SET missing_since = {BEHIND_LINK} WHERE id = 3"
        ));
        park(history.lock().conn.as_ref().unwrap(), 3).unwrap();
        assert!((started..=now_secs()).contains(&missing_since()));
    }

    /// A document taken for a deleted one would lose its versions.
    #[test]
    fn unreadable_document_kept() {
        let dir = crate::test_env::scratch_dir("bs-history-unreadable");
        let file = dir.join("a.odt");
        std::fs::write(&file, "a").unwrap();
        assert!(!is_gone(&file));
        assert!(is_gone(&dir.join("b.odt")));
        assert!(is_gone(&file.join("below")));
        let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(&dir, mode(0o000)).unwrap();
        let gone = is_gone(&file);
        std::fs::set_permissions(&dir, mode(0o700)).unwrap();
        assert!(!gone);
    }

    #[test]
    fn unreadable_folder_keeps_mark() {
        if crate::test_env::runs_as_root() {
            return;
        }
        let (dir, history) = rows_of_own("bs-history-unreadable-mark");
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        let mark = "UPDATE files SET missing_since = ?1";
        conn.execute(mark, params![now_secs()]).unwrap();
        let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(dir.join("real"), mode(0o000)).unwrap();
        let checked = check_kept_paths(&history);
        std::fs::set_permissions(dir.join("real"), mode(0o700)).unwrap();
        checked.unwrap();
        assert_eq!(row_states(&history)[0], (1, false, true));
    }

    /// A file born during the run is left to the change the watcher hears.
    #[test]
    fn kept_paths_born_during_run() {
        let (_dir, history) = rows_of_own("bs-history-kept-during-run");
        check_kept_paths(&history).unwrap();
        assert_eq!(
            row_states(&history),
            [
                (1, false, false),
                (2, false, false),
                (3, false, true),
                (4, false, true)
            ]
        );
    }

    /// The file that arrived gets none of the gone document's versions, and a
    /// document back in place takes up its own.
    #[test]
    fn sweep_before_arrival_is_heard() {
        let (dir, history) = rows_of_own("bs-history-sweep-before-heard");
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        let mark = "UPDATE files SET missing_since = ?1";
        conn.execute(mark, params![now_secs()]).unwrap();
        check_kept_paths(&history).unwrap();
        for name in ["own.odt", "other.odt"] {
            history.note_change(&dir.join("real").join(name)).unwrap();
        }
        assert_eq!(
            row_states(&history),
            [
                (1, false, false),
                (2, true, true),
                (3, false, true),
                (4, false, true)
            ]
        );
    }
}
