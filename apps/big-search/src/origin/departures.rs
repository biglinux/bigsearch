//! Files that left the path their origin is recorded under: a deleted one's
//! record goes, a renamed one's follows it. Settled a few seconds late, since
//! an editor may take a file away and put its new state in its place, and a
//! file manager reports a move between disks after it deleted the original.
use super::{OriginWriter, path_key};
use crate::epoch::now_secs;
use crate::sqlite::subtree_range;
use anyhow::Result;
use rusqlite::{Connection, params};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a path has to stay vacant before its record is settled.
const SETTLE: Duration = Duration::from_secs(5);
/// How many times the store is asked to settle a departure, each wait twice
/// the one before: for five minutes.
const TRIES: u32 = 6;

/// A file or a folder that left `from`, for `to` when both names were heard.
pub(crate) struct Departure {
    pub(crate) from: PathBuf,
    pub(crate) to: Option<PathBuf>,
    /// When it was heard, in the seconds a record's `updated_at` counts in.
    heard_at: i64,
}

impl Departure {
    /// A departure heard now.
    pub(crate) fn new(from: PathBuf, to: Option<PathBuf>) -> Self {
        Self {
            from,
            to,
            heard_at: now_secs(),
        }
    }
}

/// The departures that concern a recorded origin, in the order heard.
#[derive(Default)]
pub(crate) struct Departures {
    held: VecDeque<(Instant, Departure)>,
    /// How many times in a row the store refused to settle the first.
    refusals: u32,
}

impl Departures {
    /// Hold `departure` until it settles, if a record is under the path left,
    /// or will be once an earlier rename settles. It takes the place of a
    /// deletion held for the same path: the first half of this rename, or an
    /// earlier one, after which the path was filled again.
    pub(crate) fn note(&mut self, writer: &OriginWriter, departure: Departure) -> Result<()> {
        let Some(conn) = &writer.conn else {
            return Ok(());
        };
        let from = &departure.from;
        self.held
            .retain(|(_, held)| held.to.is_some() || held.from != *from);
        let awaited = self
            .held
            .iter()
            .filter_map(|(_, held)| held.to.as_ref())
            .any(|to| to.starts_with(from) || from.starts_with(to));
        if awaited || !recorded_under(conn, from)?.is_empty() {
            self.held.push_back((Instant::now() + SETTLE, departure));
        }
        Ok(())
    }

    /// How long until the first departure settles, if any is held.
    pub(crate) fn wait(&self) -> Option<Duration> {
        let (due, _) = self.held.front()?;
        Some(due.saturating_duration_since(Instant::now()))
    }

    /// Settle the departures that are due. One the store refuses is kept for a
    /// later try, and those behind it wait for it: a chain of renames settles
    /// in the order heard.
    pub(crate) fn settle(&mut self, writer: &OriginWriter) -> Result<()> {
        let Some(conn) = &writer.conn else {
            return Ok(());
        };
        while let Some((due, departure)) = self.held.front_mut() {
            let now = Instant::now();
            if *due > now {
                break;
            }
            let Err(error) = settle_departure(conn, departure) else {
                self.held.pop_front();
                self.refusals = 0;
                continue;
            };
            self.refusals += 1;
            if self.refusals < TRIES {
                *due = Instant::now() + SETTLE * 2u32.pow(self.refusals);
            } else {
                self.refusals = 0;
                self.held.retain(|(due, _)| *due > now);
            }
            return Err(error);
        }
        Ok(())
    }
}

/// Settle every record under the path left, where the path is still vacant.
fn settle_departure(conn: &Connection, departure: &Departure) -> Result<()> {
    for path in recorded_under(conn, &departure.from)? {
        if is_vacant(Path::new(&path)) {
            settle_record(conn, &path, departure)?;
        }
    }
    Ok(())
}

/// Whether nothing is at `path`. One that cannot be asked about is not vacant.
fn is_vacant(path: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    std::fs::symlink_metadata(path)
        .is_err_and(|error| matches!(error.kind(), NotFound | NotADirectory))
}

/// Settle the record at `path`, unless it is newer than the departure: that one
/// is of a file that arrived since, whose own departure settles it.
fn settle_record(conn: &Connection, path: &str, departure: &Departure) -> Result<()> {
    let moved = departure.to.as_ref().and_then(|to| {
        let below = Path::new(path).strip_prefix(&departure.from).ok()?;
        // Joining an empty path would name a folder: `to/`.
        Some(if below.as_os_str().is_empty() {
            to.clone()
        } else {
            to.join(below)
        })
    });
    if let Some(moved) = moved {
        // The renamed file itself may have been recorded anew at the
        // destination: only a newer record of another file stays there.
        conn.execute(
            "UPDATE OR REPLACE file_origin SET path = ?2 WHERE path = ?1 AND updated_at <= ?3
                AND NOT EXISTS (SELECT 1 FROM file_origin AS there
                    WHERE there.path = ?2 AND there.updated_at > ?3
                        AND (there.fs, there.ino, there.born)
                            <> (file_origin.fs, file_origin.ino, file_origin.born))",
            params![path, path_key(&moved), departure.heard_at],
        )?;
    }
    conn.execute(
        "DELETE FROM file_origin WHERE path = ?1 AND updated_at <= ?2",
        params![path, departure.heard_at],
    )?;
    Ok(())
}

/// The paths recorded at `path` or below it.
fn recorded_under(conn: &Connection, path: &Path) -> Result<Vec<String>> {
    let Some(key) = path.to_str() else {
        return Ok(Vec::new());
    };
    let (low, high) = subtree_range(key);
    conn.prepare_cached(
        "SELECT path FROM file_origin WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
    )?
    .query_map(params![key, low, high], |row| row.get(0))?
    .collect::<rusqlite::Result<_>>()
    .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A departure the store refuses to settle, another connection writing for
    /// longer than a writer waits, is settled later, or given up with every
    /// other one due after a bounded number of tries.
    #[test]
    fn refused_departures_tried_again() {
        let dir = crate::test_env::scratch_dir("bs-origin-refused");
        let db = dir.join("origin.sqlite");
        let conn = super::super::open_writer(&db).unwrap();
        conn.busy_timeout(Duration::ZERO).unwrap();
        let writer = OriginWriter { conn: Some(conn) };
        let other = super::super::open_writer(&db).unwrap();
        let recorded = || -> i64 {
            other
                .query_row("SELECT count(*) FROM file_origin", [], |row| row.get(0))
                .unwrap()
        };
        for (refusals, left) in [(1, 0), (TRIES, 2)] {
            let mut departures = Departures::default();
            for name in ["a.pdf", "b.pdf"] {
                let gone = dir.join(name);
                other
                    .execute(
                        "INSERT INTO file_origin(path, kind, confidence, label, first_seen_at, updated_at)
                         VALUES (?1, 'downloaded', 1, 'x', 0, 0)",
                        [gone.to_str()],
                    )
                    .unwrap();
                departures
                    .note(&writer, Departure::new(gone, None))
                    .unwrap();
            }
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            for _ in 0..refusals {
                for (due, _) in &mut departures.held {
                    *due = Instant::now();
                }
                departures.settle(&writer).unwrap_err();
                assert!(departures.wait().is_none_or(|wait| wait > SETTLE));
                departures.settle(&writer).unwrap();
            }
            other.execute_batch("ROLLBACK").unwrap();
            for (due, _) in &mut departures.held {
                *due = Instant::now();
            }
            departures.settle(&writer).unwrap();
            assert_eq!(recorded(), left, "refused {refusals} times");
            assert!(departures.wait().is_none());
        }
    }
}
