//! Copies and rows that lost each other, as after a crash, a lost database or one put
//! back from a backup: found at each start, and erased with whatever a person forgets.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};

use super::missing::MISSING_GRACE_DAYS;
use super::{History, Reason, remove_object};
use crate::epoch::now_secs;

impl History {
    /// Settle the objects and the rows that lost each other: [`adopt`] the first and drop
    /// the second.
    pub(crate) fn sweep_orphans(&self) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let Unmatched { mut objects, rows } = self.unmatched(conn)?;
        objects.retain(|(name, metadata)| {
            // A crash came before the clone: an empty document has no version.
            let is_copy = metadata.len() > 0;
            if !is_copy {
                let _ = std::fs::remove_file(self.objects.join(name));
            }
            is_copy
        });
        if !objects.is_empty() {
            adopt(conn, &objects)?;
            log::warn!(
                "kept versions with no record of their document: {} in {}, to be erased in \
                 {MISSING_GRACE_DAYS} days",
                objects.len(),
                self.objects.display()
            );
        }
        for name in &rows {
            conn.execute("DELETE FROM versions WHERE object = ?1", params![name])?;
        }
        Ok(())
    }

    /// Erase the copies whose document nobody can name, those no sweep has adopted yet
    /// too.
    pub(super) fn erase_nameless(&self, conn: &Connection) -> Result<()> {
        let mut erased = self.erase_rows(conn, &nameless_rows(conn)?);
        for (name, _) in self.unmatched(conn)?.objects {
            erased = erased.and(remove_object(&self.objects.join(name)));
        }
        erased
    }

    /// The shards are listed, since a lookup per version costs seconds on a cold disk. One
    /// that cannot be listed is an error, or its versions would read as gone.
    fn unmatched(&self, conn: &Connection) -> Result<Unmatched> {
        let mut unmatched = Unmatched {
            objects: Vec::new(),
            rows: conn
                .prepare("SELECT object FROM versions")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?,
        };
        let shards = match std::fs::read_dir(&self.objects) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(unmatched),
            shards => shards.with_context(|| format!("list {}", self.objects.display()))?,
        };
        for shard in shards {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                continue;
            }
            let objects = std::fs::read_dir(shard.path())
                .with_context(|| format!("list {}", shard.path().display()))?;
            for object in objects {
                let object = object?;
                let name = format!(
                    "{}/{}",
                    shard.file_name().to_string_lossy(),
                    object.file_name().to_string_lossy()
                );
                if unmatched.rows.remove(&name) || self.copying.contains_key(&name) {
                    continue;
                }
                let metadata = object.metadata()?;
                if metadata.is_file() {
                    unmatched.objects.push((name, metadata));
                }
            }
        }
        Ok(unmatched)
    }
}

/// What the folder of copies and the rows do not share. A copy not
/// recorded yet is in neither.
struct Unmatched {
    objects: Vec<(String, std::fs::Metadata)>,
    rows: HashSet<String>,
}

/// Give each copy whose document nobody can name a row without a path, so it expires
/// like a missing document's versions. A crash before the row, a lost database or an
/// older one put back leaves such copies.
fn adopt(conn: &Connection, copies: &[(String, std::fs::Metadata)]) -> Result<()> {
    // A clock set back, as by a dead battery, would end the grace period at once.
    let newest = copies.iter().map(|(_, metadata)| metadata.mtime()).max();
    let now = now_secs().max(newest.unwrap_or(0));
    let transaction = conn.unchecked_transaction()?;
    {
        let mut add_row =
            transaction.prepare("INSERT INTO files(created_at, missing_since) VALUES (?1, ?1)")?;
        let mut record = transaction.prepare(
            "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
             VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for (object, metadata) in copies {
            let file_id = add_row.insert(params![now])?;
            record.execute(params![
                file_id,
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.len().cast_signed(),
                object,
                Reason::Saved.as_str(),
            ])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

/// The rows [`adopt`] made: a parked one says where its document was.
fn nameless_rows(conn: &Connection) -> Result<Vec<i64>> {
    conn.prepare("SELECT id FROM files WHERE current_path IS NULL AND parked_from IS NULL")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::tests::{kept_objects, store_with_versions};
    use crate::history::{SharedHistory, check_kept_paths};
    use std::path::Path;

    /// A store whose copies `nameless` and `empty` have no row, as after its database was
    /// lost or put back from a backup, and whose copy `cloning` is under way.
    fn store_with_nameless(name: &str) -> (crate::test_env::ScratchDir, History) {
        let (dir, mut store) = store_with_versions(name, &["aa/kept"]);
        let shard = dir.join("objects/aa");
        std::fs::create_dir_all(&shard).unwrap();
        for (name, text) in [
            ("kept", "v1"),
            ("nameless", "v0"),
            ("cloning", "v2"),
            ("empty", ""),
        ] {
            std::fs::write(shard.join(name), text).unwrap();
        }
        store.copying.insert("aa/cloning".to_owned(), 1);
        (dir, store)
    }

    fn files_in(shard: &Path) -> Vec<String> {
        let mut names: Vec<String> = (std::fs::read_dir(shard).unwrap())
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn nameless_copy_waits_to_expire() {
        let (dir, store) = store_with_nameless("bs-history-lost-rows");
        let history = SharedHistory::new(store);
        let sweep = |missing_for: i64| {
            let store = history.lock();
            store.sweep_orphans().unwrap();
            let conn = store.conn.as_ref().unwrap();
            conn.execute(
                "UPDATE files SET missing_since = missing_since - ?1 WHERE current_path IS NULL",
                [missing_for],
            )
            .unwrap();
            drop(store);
            check_kept_paths(&history).unwrap();
            files_in(&dir.join("objects/aa"))
        };
        let day = 24 * 60 * 60;
        assert_eq!(sweep(0), ["cloning", "kept", "nameless"]);
        assert_eq!(sweep(6 * day), ["cloning", "kept", "nameless"]);
        assert_eq!(kept_objects(&history.lock()), ["aa/kept", "aa/nameless"]);
        assert_eq!(sweep(2 * day), ["cloning", "kept"]);
    }

    /// The clock is 10 days behind when the copies are found, and set right after.
    #[test]
    fn early_clock_keeps_nameless_copies() {
        let (dir, store) = store_with_nameless("bs-history-lost-early");
        let written =
            std::time::SystemTime::now() + std::time::Duration::from_secs(10 * 24 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(dir.join("objects/aa/nameless"))
            .unwrap()
            .set_modified(written)
            .unwrap();
        store.sweep_orphans().unwrap();
        let conn = store.conn.as_ref().unwrap();
        let missing_since: i64 = conn
            .query_row("SELECT MAX(missing_since) FROM files", [], |row| row.get(0))
            .unwrap();
        let written = written.duration_since(std::time::UNIX_EPOCH).unwrap();
        assert_eq!(missing_since, written.as_secs().cast_signed());
    }

    /// Nobody can tell that a nameless copy is not of the document to forget, whether a
    /// sweep has found it yet or not.
    #[test]
    fn forget_takes_nameless_copies() {
        let _env = crate::test_env::env_lock();
        for (case, swept, everything, left) in [
            ("one", false, false, &["cloning", "kept"][..]),
            ("one swept", true, false, &["cloning", "kept"]),
            ("all", false, true, &[]),
            ("all swept", true, true, &[]),
        ] {
            let (dir, mut store) = store_with_nameless("bs-history-forget-lost");
            if swept {
                store.sweep_orphans().unwrap();
            }
            if everything {
                store.forget_everything().unwrap();
            } else {
                store.forget(&["/d/other.md"], None, None).unwrap();
            }
            assert_eq!(files_in(&dir.join("objects/aa")), left, "{case}");
        }

        // Versions are off, and their database is lost.
        let base = crate::test_env::scratch_dir("bs-history-forget-off");
        let _xdg = crate::test_env::xdg_dirs_in(&base);
        let shard = crate::paths::history_dir().join("objects/aa");
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::write(shard.join("nameless"), "v0").unwrap();
        let mut store = History::open(&big_search_config::FileHistory {
            enabled: false,
            ..Default::default()
        });
        store.forget(&["/d/other.md"], None, None).unwrap();
        assert!(!shard.exists());
        assert!(!crate::paths::history_db_path().exists());
    }

    /// The newest version of a deleted document may be its only copy left.
    #[test]
    fn only_nameless_copies_are_counted() {
        let (_dir, store) = store_with_nameless("bs-history-lost-cost");
        let counted = || -> (u64, Vec<String>) {
            let oldest = store.oldest_versions_totaling(u64::MAX).unwrap();
            let objects = oldest.into_iter().map(|(_, object)| object).collect();
            (store.total_bytes().unwrap(), objects)
        };
        assert_eq!(counted(), (0, Vec::new()));
        store.sweep_orphans().unwrap();
        assert_eq!(counted(), (2, vec!["aa/nameless".to_owned()]));

        let deleted = "UPDATE files SET missing_since = ?1 WHERE id = 1";
        let conn = store.conn.as_ref().unwrap();
        conn.execute(deleted, [now_secs() - 60]).unwrap();
        assert_eq!(counted(), (2, vec!["aa/nameless".to_owned()]));
    }

    #[test]
    fn forget_goes_past_undeletable_copy() {
        if crate::test_env::runs_as_root() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let (dir, store) = store_with_versions("bs-history-forget-denied", &[]);
        let objects = dir.join("objects");
        for shard in ["aa", "bb", "cc"] {
            std::fs::create_dir_all(objects.join(shard)).unwrap();
            std::fs::write(objects.join(shard).join("nameless"), "v0").unwrap();
        }
        // The first one listed.
        let locked = std::fs::read_dir(&objects).unwrap().next().unwrap();
        let locked = locked.unwrap().path();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

        let erased = store.erase_nameless(store.conn.as_ref().unwrap());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(erased.is_err());
        let left = store.unmatched(store.conn.as_ref().unwrap()).unwrap();
        assert_eq!(left.objects.len(), 1);
        assert_eq!(files_in(&locked), ["nameless"]);
    }

    #[test]
    fn sweep_drops_rows_without_objects() {
        let (dir, store) = store_with_versions("bs-history-sweep", &["aa/kept", "aa/lost"]);
        let shard = dir.join("objects/aa");
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::write(shard.join("kept"), "v1").unwrap();
        std::fs::write(dir.join("objects/notes.txt"), "not a shard").unwrap();

        store.sweep_orphans().unwrap();
        assert_eq!(kept_objects(&store), ["aa/kept"]);
        assert!(shard.join("kept").exists());
        assert!(dir.join("objects/notes.txt").exists());
    }

    /// Taking an unreadable shard for an empty one would drop its rows, then its
    /// objects.
    #[test]
    fn unreadable_shard_keeps_versions() {
        if crate::test_env::runs_as_root() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let (dir, store) = store_with_versions("bs-history-sweep-denied", &["bb/one"]);
        let shard = dir.join("objects/bb");
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::write(shard.join("one"), "v1").unwrap();
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o000)).unwrap();

        let swept = store.sweep_orphans();
        std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(swept.is_err());
        assert_eq!(kept_objects(&store), ["bb/one"]);
        assert!(shard.join("one").exists());

        // Nor is a folder of objects that cannot be listed.
        std::fs::rename(dir.join("objects"), dir.join("elsewhere")).unwrap();
        std::fs::write(dir.join("objects"), "not a folder").unwrap();
        assert!(store.sweep_orphans().is_err());
        assert_eq!(kept_objects(&store), ["bb/one"]);
    }
}
