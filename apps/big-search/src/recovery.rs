//! Bringing the indexes and the state database back in line, after a crash, a
//! power cut or a damaged file left one behind the other. Called with the index
//! lock held.
use crate::catalogue::State;
use crate::{catalogue, config, content, index, scan, watch};
use anyhow::{Context, Result};
use tantivy::Index;

/// The name catalogue and how many paths it holds. A damaged database is set
/// aside for a new one: it holds nothing a walk does not find again. Called with
/// the index lock held, before anything else opens the database.
///
/// Every page is read when `read_all` asks, and after a run that left no
/// record: damage may be what it failed on.
///
/// # Errors
///
/// Returns an error when the database cannot be opened for another reason than damage.
pub fn open_sound_name_state(read_all: bool) -> Result<(u64, State)> {
    let db_path = config::state_db_path();
    let open = || {
        let state = State::open(&db_path, catalogue::NAME_NAMESPACE)?;
        if read_all || !watch::run_is_recorded(&state)? {
            state.check()?;
        }
        Ok((state.count()? as u64, state))
    };
    open().or_else(|error| {
        if !catalogue::is_damage(&error) {
            return Err(error);
        }
        let aside = catalogue::set_aside(&db_path)?;
        // The content documents have no rows left to find them by.
        index::clear_unreferenced_pruned(&config::content_index_dir());
        log::warn!(
            "the state database was damaged ({error:#}); it is now {}, and every source is read again",
            aside.display()
        );
        open()
    })
}

/// Have the name index hold what its catalogue does: a few missing documents are
/// added back, and an index further apart is emptied together with the
/// catalogue, for the walk that follows to fill both.
///
/// # Errors
///
/// Returns an error when the index or the catalogue cannot be read or written.
pub fn match_name_index(index: &mut Index, catalogued: u64, state: &mut State) -> Result<()> {
    let indexed = index::document_count(&index::fixed_reader(index)?);
    let missing = catalogued.saturating_sub(indexed);
    if missing == 0 && !has_surplus(indexed, catalogued) {
        return Ok(());
    }
    if missing > 0 && missing <= (catalogued / 100).max(MIN_REPAIRABLE) {
        log::warn!("the name index lacks {missing} catalogued paths; adding them");
        return add_missing_names(index, state);
    }
    log::warn!(
        "the name index holds {indexed} documents for {catalogued} catalogued paths; rebuilding it"
    );
    *index = index::recreate_on_disk(&config::index_dir())?;
    state.clear();
    state.persist()
}

/// Missing documents always worth adding back rather than walking every source;
/// past it, a hundredth of the catalogue is.
const MIN_REPAIRABLE: u64 = 1_000;

/// Whether the index holds far more documents than the catalogue has paths. Some
/// are left by a run cut short between its two commits.
fn has_surplus(indexed: u64, catalogued: u64) -> bool {
    const ALWAYS_ALLOWED: u64 = 10_000;
    let allowed = if catalogued == 0 {
        0
    } else {
        (catalogued / 5).max(ALWAYS_ALLOWED)
    };
    indexed > catalogued + allowed
}

/// Adds back the name documents of catalogued paths the index lost.
fn add_missing_names(index: &Index, state: &mut State) -> Result<()> {
    let f = index::fields(index)?;
    state.begin_scan()?;
    index::for_each_indexed_path(index, |path| state.mark_seen(path, None))?;

    let mut writer = index::bulk_writer(index)?;
    let mut after: Option<String> = None;
    loop {
        let missing = state.unseen_paths_after(after.as_deref(), 2048)?;
        if missing.is_empty() {
            break;
        }
        after = missing
            .last()
            .map(|path| path.to_string_lossy().into_owned());
        for path in missing {
            scan::add_name_only(&writer, &f, &path, None)?;
        }
    }
    writer.commit().context("commit repaired name index")?;
    Ok(())
}

/// Forget what was read of every file when the content index turns out empty.
///
/// # Errors
///
/// Returns an error when the index or its rows cannot be read or cleared.
pub fn match_content_state(content_index: &Index) -> Result<()> {
    if index::is_content_state_synced(&config::content_index_dir()) {
        return Ok(());
    }
    let read = State::open(&config::state_db_path(), catalogue::CONTENT_NAMESPACE)?.count()?;
    // Only an empty index proves the rows lie: a file without text keeps a row
    // and no document, so fewer documents than rows is normal and must not wipe
    // the extraction done so far.
    if read > 0 && index::document_count(&index::fixed_reader(content_index)?) == 0 {
        log::warn!("the content index is empty for {read} files read; reading them again");
        content::clear_content_state(&[])?;
    }
    Ok(())
}

/// Empty the content index and forget what was read, with content turned off.
///
/// # Errors
///
/// Returns an error when the index or its rows cannot be cleared.
pub fn clear_content(content_index: &Index) -> Result<()> {
    content::clear_content_state(&[])?;
    let mut writer = index::background_writer(content_index).context("content writer")?;
    writer.delete_all_documents()?;
    writer.commit().context("clear content index")?;
    index::mark_content_state_synced(&config::content_index_dir())
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
