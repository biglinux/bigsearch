//! Documents that leave the path their versions are kept under: deleted,
//! renamed, or replaced by an editor that writes the new state in their place.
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

/// When a document was heard leaving its path.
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

    /// Sorts rows by how late their document left its path: when it was heard
    /// leaving, else when it was found gone. One known behind a link sorts last.
    pub(super) fn departure_order(&self, kept: &Kept) -> (bool, Option<Instant>, Option<i64>) {
        let heard = self.gone.get(&kept.id).map(|departure| departure.heard);
        let behind_link = kept.missing_since == Some(BEHIND_LINK);
        (behind_link, heard, kept.missing_since)
    }

    /// The rows a rename moves, each with its path after the rename, and the rows
    /// already at the destination or below it.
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

    /// Note that what was at `path`, a document or a folder of them, left it at
    /// `heard`. A row in which a restore kept its undo since then belongs to a
    /// document that arrived meanwhile.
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

    /// [`super::SharedHistory::note_rename`], given the `missing_since` each of the
    /// [`Self::rows_met_by_rename`] takes: none when its own file arrived,
    /// [`BEHIND_LINK`] when its path leads through a link. A row changed since it
    /// was `observed` is ignored: the disk was asked about another file.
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
        // A document deleted before its folder moved did not arrive with it.
        moves.retain(|(id, _, _)| settled.contains_key(id) || !self.left_before(*id, from));
        // Where a document had left both names of a renamed link, the new name
        // keeps the last to leave.
        let at_destination: BTreeMap<PathBuf, Kept> = kept_under(conn, to)?.into_iter().collect();
        moves.retain(|(id, _, moved)| {
            !at_destination.get(moved).is_some_and(|there| {
                settled.get(&there.id) == Some(&Some(BEHIND_LINK))
                    && self.departure_order(there) > self.departure_order(&rows[id])
            })
        });
        // A document renamed to a name that earns no versions counts as deleted:
        // a file manager deletes for good by renaming to `.name-delete-...` before
        // the unlink, and a forget could not reach a history kept there.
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
        // rename(2) moves a folder only onto an empty one, so a vacant row below
        // the destination belongs to a document that left it before, and is parked.
        // A row still in use there arrived with the folder and was restored before
        // the rename was heard. Below a link, a row is a moved document's.
        let transaction = conn.unchecked_transaction()?;
        for (path, kept) in at_destination {
            // `follow_renames` joins or parks the row a document arrives over.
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

    pub(super) fn row_at(&self, path: &Path) -> Result<Option<Kept>> {
        match &self.conn {
            Some(conn) => kept_at(conn, path),
            None => Ok(None),
        }
    }

    /// Give the row `kept` to `file`, heard arriving at its path, or park it when
    /// its own document was found gone.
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
