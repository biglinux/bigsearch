//! Documents that leave the path their versions are kept under: deleted,
//! renamed, or taken away by an editor that puts the new state in their place.
use super::History;
use super::disk::FileIdentity;
use super::eligibility::eligible_name;
use super::store::{
    BEHIND_LINK, Kept, follow_renames, kept_at, kept_under, park, path_after_rename,
};
use anyhow::Result;
use rusqlite::params;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// A document heard leaving its path.
pub(super) struct Departure {
    /// What was heard leaving: the document or a folder above it.
    pub(super) left: PathBuf,
    pub(super) heard: Instant,
}

impl History {
    /// Whether a restore kept its undo in row `id` at `time` or later.
    pub(super) fn restored_since(&self, id: i64, time: Instant) -> bool {
        self.restored
            .get(&id)
            .is_some_and(|restored| *restored >= time)
    }

    /// Whether the document of row `id` was heard leaving a place below `folder`
    /// before the folder itself moved.
    pub(super) fn left_before(&self, id: i64, folder: &Path) -> bool {
        self.gone
            .get(&id)
            .is_some_and(|departure| departure.left != folder && departure.left.starts_with(folder))
    }

    /// How late the document of a row left its path, to compare two rows: one
    /// known behind a link last, then by when it was heard leaving, then by when
    /// it was found gone.
    pub(super) fn departure_order(&self, kept: &Kept) -> (bool, Option<Instant>, Option<i64>) {
        let heard = self.gone.get(&kept.id).map(|departure| departure.heard);
        let behind_link = kept.missing_since == Some(BEHIND_LINK);
        (behind_link, heard, kept.missing_since)
    }

    /// The rows a rename moves, each with the path its file would be at; and
    /// those already at its destination or below it.
    pub(super) fn rows_met_by_rename(
        &self,
        from: &Path,
        to: &Path,
    ) -> Result<(Vec<(Kept, PathBuf)>, Vec<Kept>)> {
        let Some(conn) = &self.conn else {
            return Ok((Vec::new(), Vec::new()));
        };
        let moved = kept_under(conn, from)?
            .into_iter()
            .filter_map(|(path, kept)| Some((kept, path_after_rename(&path, from, to)?)))
            .collect();
        let at_destination = kept_under(conn, to)?.into_iter().map(|(_, kept)| kept);
        Ok((moved, at_destination.collect()))
    }

    /// Note that what was at `path`, a document or a folder of them, left it.
    /// `heard` is when: a row a restore kept its undo in since then belongs
    /// to a document that arrived meanwhile.
    ///
    /// # Errors
    ///
    /// Returns an error when the versions database cannot be read.
    pub fn note_gone(&mut self, path: &Path, heard: Instant) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        for (_, Kept { id, .. }) in kept_under(conn, path)? {
            if !self.restored_since(id, heard) {
                self.gone.entry(id).or_insert_with(|| Departure {
                    left: path.to_path_buf(),
                    heard,
                });
            }
        }
        Ok(())
    }

    /// [`SharedHistory::note_rename`], given the `missing_since` that the disk
    /// says of the [`Self::rows_met_by_rename`]: none for one whose own file
    /// arrived, [`BEHIND_LINK`] for one whose path leads through a link. A row
    /// saved since it was read is for another file than the disk was asked of.
    pub(super) fn note_rename(
        &mut self,
        from: &Path,
        to: &Path,
        observed: Vec<(Kept, Option<i64>)>,
    ) -> Result<()> {
        let (moved, at_destination) = self.rows_met_by_rename(from, to)?;
        let rows: HashMap<i64, Kept> = moved
            .into_iter()
            .map(|(kept, _)| kept)
            .chain(at_destination)
            .map(|kept| (kept.id, kept))
            .collect();
        let settled: HashMap<i64, Option<i64>> = observed
            .into_iter()
            .filter(|(kept, _)| rows.get(&kept.id) == Some(kept))
            .map(|(kept, missing_since)| (kept.id, missing_since))
            .collect();
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let mut moves: Vec<(i64, PathBuf, PathBuf)> = kept_under(conn, from)?
            .into_iter()
            .filter_map(|(path, kept)| {
                let moved = path_after_rename(&path, from, to)?;
                Some((kept.id, path, moved))
            })
            .collect();
        // One deleted before its folder moved is not in the folder that arrived.
        moves.retain(|(id, _, _)| settled.contains_key(id) || !self.left_before(*id, from));
        // Where a document had left both names of a link, the link stands for
        // the last to leave.
        let at_destination: BTreeMap<PathBuf, Kept> = kept_under(conn, to)?.into_iter().collect();
        moves.retain(|(id, _, moved)| {
            !at_destination.get(moved).is_some_and(|there| {
                settled.get(&there.id) == Some(&Some(BEHIND_LINK))
                    && self.departure_order(there) > self.departure_order(&rows[id])
            })
        });
        // Only to a place the versions could be asked for again. A document
        // renamed into a hidden name is on its way out: a file manager deletes
        // for good with one rename to `.something-delete-...` and then an
        // unlink, and following it there would file the history under a name
        // nobody can type, out of reach of the request to forget it.
        for (id, _, moved) in &moves {
            if eligible_name(moved).is_ok() {
                self.gone.remove(id);
            } else {
                let departure = Departure {
                    left: from.to_path_buf(),
                    heard: Instant::now(),
                };
                self.gone.insert(*id, departure);
            }
        }
        moves.retain(|(id, _, _)| !self.gone.contains_key(id));
        // rename(2) moves a folder only onto an empty one, so a row below the
        // destination is a document's that left it, parked and never handed to
        // one arriving there, or that of a document that arrived with the
        // folder and was restored before the rename was heard here. Below a
        // link it is a moved document's, which the link leads to.
        let transaction = conn.unchecked_transaction()?;
        for (path, kept) in at_destination {
            // A document's row, its versions join those of what arrived over it.
            if path == to && moves.iter().any(|(_, _, moved)| moved == to) {
                continue;
            }
            if settled.get(&kept.id) == Some(&Some(BEHIND_LINK)) {
                transaction.execute(
                    "UPDATE files SET missing_since = ?2 WHERE id = ?1",
                    params![kept.id, BEHIND_LINK],
                )?;
                self.gone.remove(&kept.id);
                continue;
            }
            let vacant = kept.missing_since.is_some() || self.gone.contains_key(&kept.id);
            if vacant && path != to {
                park(&transaction, kept.id)?;
            }
        }
        follow_renames(
            &transaction,
            moves
                .iter()
                .map(|(_, kept, moved)| (kept.as_path(), moved.as_path())),
            &settled,
            &self.gone,
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// The row kept under `path`, none in a store turned off.
    pub(super) fn row_at(&self, path: &Path) -> Result<Option<Kept>> {
        match &self.conn {
            Some(conn) => kept_at(conn, path),
            None => Ok(None),
        }
    }

    /// Give the row `kept` to `file`, heard arriving at its path, or park it
    /// when its document was found gone.
    pub(super) fn settle_row(&self, kept: &Kept, (fs, ino, born): FileIdentity) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        if kept.missing_since.is_some() {
            return park(conn, kept.id);
        }
        conn.execute(
            "UPDATE files SET fs = ?2, ino = ?3, born = ?4 WHERE id = ?1",
            params![kept.id, fs, ino, born],
        )?;
        Ok(())
    }
}
