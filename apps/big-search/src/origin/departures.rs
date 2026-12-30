//! Files that left the path their origin is recorded under: a deleted one's
//! record goes, a renamed one's follows it. Settled a few seconds late, since
//! an editor may take a file away and put its new state in its place, and a
//! file manager reports a move between disks after it deleted the original.
use super::{OriginWriter, now_secs, path_key};
use anyhow::Result;
use rusqlite::{Connection, params};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a path has to stay vacant before its record is settled.
const SETTLE: Duration = Duration::from_secs(5);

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
pub(crate) struct Departures(VecDeque<(Instant, Departure)>);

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
        self.0
            .retain(|(_, held)| held.to.is_some() || held.from != *from);
        let awaited = self
            .0
            .iter()
            .filter_map(|(_, held)| held.to.as_ref())
            .any(|to| to.starts_with(from) || from.starts_with(to));
        if awaited || !recorded_under(conn, from)?.is_empty() {
            self.0.push_back((Instant::now() + SETTLE, departure));
        }
        Ok(())
    }

    /// How long until the first departure settles, if any is held.
    pub(crate) fn wait(&self) -> Option<Duration> {
        let (due, _) = self.0.front()?;
        Some(due.saturating_duration_since(Instant::now()))
    }

    /// Settle the departures that are due.
    pub(crate) fn settle(&mut self, writer: &OriginWriter) -> Result<()> {
        let Some(conn) = &writer.conn else {
            return Ok(());
        };
        while let Some((_, departure)) = self.0.pop_front_if(|(due, _)| *due <= Instant::now()) {
            for path in recorded_under(conn, &departure.from)? {
                if is_vacant(Path::new(&path)) {
                    settle_record(conn, &path, &departure)?;
                }
            }
        }
        Ok(())
    }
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
    // `0` follows `/` in byte order: the range is every path starting `key/`.
    conn.prepare_cached(
        "SELECT path FROM file_origin WHERE path = ?1 OR (path > ?2 AND path < ?3)",
    )?
    .query_map(params![key, format!("{key}/"), format!("{key}0")], |row| {
        row.get(0)
    })?
    .collect::<rusqlite::Result<_>>()
    .map_err(Into::into)
}
