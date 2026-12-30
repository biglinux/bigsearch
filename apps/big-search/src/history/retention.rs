//! How the store stays small: a document's versions thinned by age and count,
//! the budget across every document, and the copies whose record was lost. When
//! a missing document's versions expire is decided in `super::missing`.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};

use super::missing::MISSING_GRACE_DAYS;
use super::{History, Reason};
use crate::epoch::now_secs;

/// Most of the budget one document may hold: a large file saved ten times in a
/// day would otherwise evict every small document's versions.
const MAX_BUDGET_SHARE_PERCENT: u64 = 10;

const HOUR: i64 = 60 * 60;
const DAY: i64 = 24 * HOUR;

/// The versions that cost space: all but the newest of each document, which
/// shares the live file's blocks.
const NOT_THE_NEWEST: &str = "v.id <> (SELECT id FROM versions
                                        WHERE file_id = v.file_id
                                        ORDER BY saved_at DESC, id DESC LIMIT 1)";

impl History {
    /// Thin one document's versions by time, then by count: one per clock hour for the
    /// last day, one per day for the last week, then one per week. The hours take at most
    /// half of the count, or a day of work would push out the days before it.
    pub(super) fn prune_file(&self, file_id: i64, now: i64) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let mut kept = 0;
        let mut dropped: Vec<(i64, String)> = Vec::new();
        let mut seen_buckets: Vec<i64> = Vec::new();
        let mut kept_hours = 0;
        let oldest_allowed = now - i64::from(self.keep_days) * DAY;

        let mut statement = conn.prepare(
            "SELECT id, saved_at, object, reason FROM versions
              WHERE file_id = ?1 ORDER BY saved_at DESC, id DESC",
        )?;
        let rows: Vec<(i64, i64, String, String)> = statement
            .query_map(params![file_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let oldest_index = rows.len().saturating_sub(1);
        // Age counts from the save that replaced a version: the text of a letter
        // untouched for a year is its only way back once somebody saves over it.
        let mut replaced_at = now;

        for (index, (id, saved_at, object, reason)) in rows.into_iter().enumerate() {
            // The live file's: it counts, but leaves its hour to the one before it.
            let newest = index == 0;
            let undoes_the_last_save = index == 1;
            // The oldest row is the only copy of what the person started from, so
            // only age retires it.
            let first_ever = index == oldest_index;
            // The restore dialog promises that this state can be put back.
            let is_the_undo = Reason::parse(&reason) == Reason::BeforeRestore;
            let bucket = time_bucket(now, saved_at);
            let too_old = replaced_at < oldest_allowed;
            replaced_at = saved_at;
            // A clock set back since leaves versions dated in the future.
            let of_last_day = (0..DAY).contains(&(now - saved_at));
            // Yesterday's last version already stands for its day: counted as one
            // of the hours, today's would push it out before it is a day old.
            let ends_its_day = of_last_day
                && saved_at / DAY != now / DAY
                && !seen_buckets.contains(&day_bucket(saved_at));
            let is_an_hour = of_last_day && !ends_its_day;
            let too_many = kept >= self.keep_versions
                || (is_an_hour && kept_hours >= self.keep_versions.div_ceil(2));
            if newest
                || (!too_old
                    && (undoes_the_last_save
                        || first_ever
                        || is_the_undo
                        || (!too_many && !seen_buckets.contains(&bucket))))
            {
                if !newest {
                    seen_buckets.push(bucket);
                    if ends_its_day {
                        seen_buckets.push(day_bucket(saved_at));
                    }
                }
                kept_hours += u32::from(is_an_hour);
                kept += 1;
            } else {
                dropped.push((id, object));
            }
        }
        self.drop_versions(&dropped)
    }

    /// Versions to drop because their document holds more than its share of the
    /// budget: all but its three newest. Runs before [`Self::over_budget`].
    pub(super) fn budget_hogs(&self) -> Result<Vec<(i64, String)>> {
        let Some(conn) = &self.conn else {
            return Ok(Vec::new());
        };
        if self.budget_bytes == 0 {
            return Ok(Vec::new());
        }
        let share = self.budget_bytes / 100 * MAX_BUDGET_SHARE_PERCENT;
        let hogs: Vec<i64> = conn
            .prepare(&format!(
                "SELECT v.file_id FROM versions v
                  WHERE {NOT_THE_NEWEST}
                  GROUP BY v.file_id HAVING SUM(v.size) > ?1"
            ))?
            .query_map(params![share as i64], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut dropped = Vec::new();
        for file_id in hogs {
            for row in conn
                .prepare(
                    "SELECT id, object FROM versions WHERE file_id = ?1
                      ORDER BY saved_at DESC, id DESC LIMIT -1 OFFSET 3",
                )?
                .query_map(params![file_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            {
                dropped.push(row?);
            }
        }
        Ok(dropped)
    }

    pub(super) fn over_budget(&self) -> Result<Vec<(i64, String)>> {
        if self.conn.is_none() || self.budget_bytes == 0 {
            return Ok(Vec::new());
        }
        let total = self.total_bytes()?;
        if total <= self.budget_bytes {
            return Ok(Vec::new());
        }
        self.oldest_versions_totaling(total - self.budget_bytes)
    }

    pub(super) fn all_object_names(&self) -> Result<Vec<String>> {
        let Some(conn) = &self.conn else {
            return Ok(Vec::new());
        };
        Ok(conn
            .prepare("SELECT object FROM versions")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// What the store costs in bytes: the size of every version but the newest of
    /// each document, which costs nothing until the document is saved again.
    pub(super) fn total_bytes(&self) -> Result<u64> {
        let Some(conn) = &self.conn else {
            return Ok(0);
        };
        let total: i64 = conn.query_row(
            &format!("SELECT COALESCE(SUM(size), 0) FROM versions v WHERE {NOT_THE_NEWEST}"),
            [],
            |row| row.get(0),
        )?;
        Ok(total.max(0) as u64)
    }

    /// The versions replaced longest ago, enough of them to cover `bytes`.
    pub(super) fn oldest_versions_totaling(&self, bytes: u64) -> Result<Vec<(i64, String)>> {
        let Some(conn) = &self.conn else {
            return Ok(Vec::new());
        };
        let mut statement = conn.prepare(&format!(
            "SELECT v.id, v.object, v.size FROM versions v
              WHERE {NOT_THE_NEWEST}
              ORDER BY (SELECT MIN(newer.saved_at) FROM versions newer
                         WHERE newer.file_id = v.file_id
                           AND (newer.saved_at, newer.id) > (v.saved_at, v.id)), v.saved_at"
        ))?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut chosen = Vec::new();
        let mut covered = 0u64;
        for row in rows {
            let (id, object, size) = row?;
            chosen.push((id, object));
            covered = covered.saturating_add(size.max(0) as u64);
            if covered >= bytes {
                break;
            }
        }
        Ok(chosen)
    }

    /// Remove versions, objects first. [`Self::sweep_orphans`] settles what a crash in
    /// between or an object that could not be deleted leaves.
    pub(super) fn drop_versions(&self, versions: &[(i64, String)]) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        for (id, object) in versions {
            let _ = std::fs::remove_file(self.objects.join(object));
            conn.execute("DELETE FROM versions WHERE id = ?1", params![id])?;
        }
        Ok(())
    }

    /// Settle the objects and the rows that lost each other: [`adopt`] the first and drop
    /// the second. The shards are listed, since a lookup per version costs seconds on a
    /// cold disk; one that cannot be listed stops the sweep, or its versions would read
    /// as gone.
    pub(crate) fn sweep_orphans(&mut self) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let mut without_object: HashSet<String> = self.all_object_names()?.into_iter().collect();
        let mut without_row = Vec::new();
        let shards = match std::fs::read_dir(&self.objects) {
            Ok(shards) => Some(shards),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("list {}", self.objects.display()));
            }
        };
        for shard in shards.into_iter().flatten() {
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
                if without_object.remove(&name) || self.copying.contains_key(&name) {
                    continue;
                }
                let metadata = object.metadata()?;
                if metadata.len() == 0 {
                    // A crash came before the clone: an empty document has no version.
                    let _ = std::fs::remove_file(object.path());
                } else if metadata.is_file() {
                    without_row.push((name, metadata));
                }
            }
        }
        if !without_row.is_empty() {
            adopt(conn, &without_row)?;
            log::warn!(
                "kept versions with no record of their document: {} in {}, to be erased in \
                 {MISSING_GRACE_DAYS} days",
                without_row.len(),
                self.objects.display()
            );
        }
        for name in &without_object {
            conn.execute("DELETE FROM versions WHERE object = ?1", params![name])?;
        }
        Ok(())
    }
}

/// Give each copy whose document nobody can name a parked row of its own, so it expires
/// like a missing document's versions. A crash before the row, a lost database or an
/// older one put back leaves such copies.
fn adopt(conn: &Connection, copies: &[(String, std::fs::Metadata)]) -> Result<()> {
    let now = now_secs();
    let transaction = conn.unchecked_transaction()?;
    {
        let mut park =
            transaction.prepare("INSERT INTO files(created_at, missing_since) VALUES (?1, ?1)")?;
        let mut record = transaction.prepare(
            "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
             VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for (object, metadata) in copies {
            let file_id = park.insert(params![now])?;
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

/// The slot of time a version falls in, one version kept per slot: clock hours
/// for the last day, days for the last week, then weeks. Slots are fixed, since
/// one that moved with `now` would be shared with each new save.
fn time_bucket(now: i64, saved_at: i64) -> i64 {
    let age = now - saved_at;
    if age < DAY {
        saved_at / HOUR
    } else if age < 7 * DAY {
        day_bucket(saved_at)
    } else {
        2_000_000 + saved_at / (7 * DAY)
    }
}

fn day_bucket(saved_at: i64) -> i64 {
    1_000_000 + saved_at / DAY
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::tests::{kept_objects, row_ids, store_with_versions};

    #[test]
    fn save_burst_keeps_yesterday() {
        let now = 1_800_000_000 + HOUR / 2;
        let burst: Vec<i64> = (0..10).map(|minute| now - minute * 30).collect();
        let buckets: Vec<i64> = burst.iter().map(|at| time_bucket(now, *at)).collect();
        assert!(
            buckets.windows(2).all(|pair| pair[0] == pair[1]),
            "the whole burst has to share one slot: {buckets:?}"
        );
        let yesterday = time_bucket(now, now - 30 * 3600);
        assert_ne!(buckets[0], yesterday);
    }

    #[test]
    fn versions_thin_out_with_age() {
        let now = 1_800_000_000;
        assert_ne!(
            time_bucket(now, now - 3 * HOUR),
            time_bucket(now, now - 2 * HOUR)
        );
        assert_eq!(
            time_bucket(now, now - 3 * DAY),
            time_bucket(now, now - 3 * DAY - HOUR)
        );
        assert_eq!(
            time_bucket(now, now - 21 * DAY),
            time_bucket(now, now - 21 * DAY - DAY)
        );
    }

    /// Age counts from the save that replaced a version, not from its own.
    #[test]
    fn stale_document_keeps_its_way_back() {
        let (_dir, mut store) = store_with_versions("bs-history-stale", &["aa/a", "bb/b", "cc/c"]);
        store.keep_versions = 10;
        let now = now_secs();
        let conn = store.conn.as_ref().unwrap();
        for (object, saved_at) in [
            ("aa/a", now - 90 * DAY),
            ("bb/b", now - 40 * DAY),
            ("cc/c", now),
        ] {
            conn.execute(
                "UPDATE versions SET saved_at = ?2 WHERE object = ?1",
                params![object, saved_at],
            )
            .unwrap();
        }
        // The newest costs nothing; of the other two, "bb/b" has the later successor.
        let first_out = store.oldest_versions_totaling(1).unwrap();
        assert_eq!(first_out[0].1, "aa/a");
        let file_id = row_ids(store.conn.as_ref().unwrap())[0];
        store.prune_file(file_id, now).unwrap();
        assert_eq!(kept_objects(&store), ["bb/b", "cc/c"]);
    }

    /// A save every twenty minutes for eight hours.
    #[test]
    fn working_day_kept_by_the_hour() {
        let days: Vec<String> = (0..8).map(|day| format!("day/{day}")).collect();
        let days: Vec<&str> = days.iter().map(String::as_str).collect();
        let (_dir, mut store) = store_with_versions("bs-history-workday", &days);
        store.keep_versions = 10;
        store.keep_days = 30;
        // On a clock hour, so that the saves of an hour share it.
        let morning = 500_000 * HOUR;
        let conn = store.conn.as_ref().unwrap();
        for (age, object) in (2..).zip(&days) {
            conn.execute(
                "UPDATE versions SET saved_at = ?2 WHERE object = ?1",
                params![object, morning - age * 24 * HOUR],
            )
            .unwrap();
        }
        for save in 0..25 {
            let now = morning + save * HOUR / 3;
            conn.execute(
                "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
                 VALUES (1, ?1, 0, 0, 1, ?2, 'saved')",
                params![now, format!("save/{save:02}")],
            )
            .unwrap();
            store.prune_file(1, now).unwrap();
        }
        let kept = kept_objects(&store);
        // The days before up to the count, and the first state ever kept.
        assert_eq!(
            kept[..6],
            ["day/0", "day/1", "day/2", "day/3", "day/4", "day/7"]
        );
        // The last save of each of the last hours, and the newest.
        assert_eq!(
            kept[6..],
            ["save/14", "save/17", "save/20", "save/23", "save/24"]
        );
    }

    /// Four saves within one clock hour.
    #[test]
    fn copy_before_last_save_kept() {
        let saves = ["10:00", "10:10", "10:20", "10:30"];
        let (_dir, mut store) = store_with_versions("bs-history-same-hour", &saves);
        let ten = 500_000 * 60 * 60;
        let conn = store.conn.as_ref().unwrap();
        for (minutes, object) in (0..).step_by(10).zip(saves) {
            conn.execute(
                "UPDATE versions SET saved_at = ?2 WHERE object = ?1",
                params![object, ten + minutes * 60],
            )
            .unwrap();
        }
        // However few are asked for.
        for count in [10, 2, 1] {
            store.keep_versions = count;
            store.prune_file(1, ten + 30 * 60).unwrap();
            assert_eq!(kept_objects(&store), ["10:00", "10:20", "10:30"], "{count}");
        }
    }

    /// Five days in a row, saved from 09:00 to 17:00.
    #[test]
    fn working_days_each_keep_one() {
        let label = |at: i64| {
            let (day, minute) = (at / HOUR / 24 - 20_000, at / 60 % (24 * 60));
            format!("{day} {:02}:{:02}", minute / 60, minute % 60)
        };
        for (minutes, last_day) in [
            (20, ["13:40", "14:40", "15:40", "16:40", "17:00"]),
            (60, ["13:00", "14:00", "15:00", "16:00", "17:00"]),
            (120, ["09:00", "11:00", "13:00", "15:00", "17:00"]),
        ] {
            let (_dir, mut store) = store_with_versions("bs-history-workdays", &["aa/a"]);
            store.keep_versions = 10;
            store.keep_days = 30;
            let conn = store.conn.as_ref().unwrap();
            conn.execute("DELETE FROM versions", []).unwrap();
            for day in 1..=5 {
                let morning = (20_000 + day) * 24 * HOUR + 9 * HOUR;
                for now in (morning..=morning + 8 * HOUR).step_by(minutes * 60) {
                    conn.execute(
                        "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
                         VALUES (1, ?1, 0, 0, 1, ?2, 'saved')",
                        params![now, label(now)],
                    )
                    .unwrap();
                    store.prune_file(1, now).unwrap();
                }
            }
            let mut expected = vec!["1 09:00".to_owned()];
            expected.extend((1..=4).map(|day| format!("{day} 17:00")));
            expected.extend(last_day.map(|time| format!("5 {time}")));
            assert_eq!(kept_objects(&store), expected, "every {minutes} minutes");
        }
    }

    /// A computer may start with its clock years behind.
    #[test]
    fn early_clock_drops_nothing() {
        let days: Vec<String> = (0..8).map(|day| format!("day/{day}")).collect();
        let days: Vec<&str> = days.iter().map(String::as_str).collect();
        let (_dir, mut store) = store_with_versions("bs-history-early-clock", &days);
        store.keep_versions = 10;
        store.keep_days = 30;
        let conn = store.conn.as_ref().unwrap();
        let real_time = now_secs();
        for (age, object) in (1..).zip(&days) {
            conn.execute(
                "UPDATE versions SET saved_at = ?2 WHERE object = ?1",
                params![object, real_time - age * DAY],
            )
            .unwrap();
        }
        store.prune_file(1, real_time - 3650 * DAY).unwrap();
        assert_eq!(kept_objects(&store), days);
    }
}
