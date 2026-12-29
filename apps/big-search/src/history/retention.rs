//! How the store stays small: a document's versions thinned by age and count,
//! the budget across every document, and the objects a crash left behind. When
//! a missing document's versions expire is decided in `super::missing`.

use anyhow::{Context, Result};
use rusqlite::params;

use super::{History, Reason};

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
    /// half of the count, or a day of work would push out the days before it. The newest
    /// version is the live file's: it counts, but leaves its hour to the one before it.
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
            let newest = index == 0;
            // The oldest row is the only copy of what the person started from, so
            // only age retires it. A document created while the service runs has
            // a `Saved` row there, not a `Baseline`.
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
                    && (first_ever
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

    /// Remove versions, objects first. [`Self::sweep_orphans`] removes what a crash in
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

    /// Remove objects without a row, which a crash between the clone and its row leaves,
    /// and rows whose object is gone. The shards are listed, since a lookup per version
    /// costs seconds on a cold disk; one that cannot be listed stops the sweep, or its
    /// versions would read as gone.
    pub(crate) fn sweep_orphans(&mut self) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let mut known: std::collections::HashSet<String> =
            self.all_object_names()?.into_iter().collect();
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
                if !known.remove(&name) {
                    let _ = std::fs::remove_file(object.path());
                }
            }
        }
        // What is left has no object on disk.
        for name in &known {
            conn.execute("DELETE FROM versions WHERE object = ?1", params![name])?;
        }
        Ok(())
    }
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
}
