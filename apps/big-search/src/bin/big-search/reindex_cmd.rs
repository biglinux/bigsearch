//! The `reindex` subcommand: a walk without the service, which must be stopped.
use crate::arguments;
use crate::color::{green, yellow};
use crate::index_lock::{acquire_index_lock, daemon_listens};
use anyhow::{Context, Result};
use big_search::{
    catalogue, content, index, paths, recovery, scan, settings, sources, throttle, watch,
};
use std::path::PathBuf;
use std::time::Instant;
use tantivy::Index;

pub(super) fn cmd_reindex(tokens: &[String]) -> Result<()> {
    let roots = arguments::operands(tokens)?;
    // A running service holds the index writers and the catalogue, and the recovery
    // below deletes index files.
    let index_lock = acquire_index_lock()?;
    anyhow::ensure!(
        !daemon_listens(),
        "the big-search service is running; use `big-search rebuild` instead, \
         or stop the service first"
    );
    let _index_lock = index_lock.context(
        "another reindex is running, or the service is starting; try again when it is done",
    )?;
    settings::log_faults();
    // Before anything is deleted: a mistyped or unreadable root must not empty the index.
    let explicit_roots = readable_folders(&roots)?;
    throttle::lower_priority();
    // The reindex needs neither file, so one that cannot be written costs a warning.
    for (name, seeded) in [
        ("config.toml", settings::seed_config_template()),
        ("ignore", scan::seed_user_ignore()),
    ] {
        if let Err(error) = seeded {
            log::warn!("could not write the documented {name}: {error}");
        }
    }
    // The service's saved list of folders does not follow this walk, so its next start
    // walks. This is the first write: a database that will not open refuses the reindex
    // before any index is touched.
    let (cached_paths, mut state) = recovery::open_sound_name_state(true)?;
    watch::forget_saved_run(&state)?;
    let mut index = index::open_or_create(&paths::index_dir())?;
    let mut content_index = index::open_content_or_create(&paths::content_index_dir())?;
    scan::write_effective_ignore()?;

    let (scan_roots, rebuild_content_from_state) = if explicit_roots.is_empty() {
        reconcile_plan(&mut index, &mut content_index, cached_paths, &mut state)?
    } else {
        explicit_rebuild_plan(explicit_roots, &index, &mut content_index, &mut state)?
    };
    content::mark_older_readings_stale()?;

    let started = Instant::now();
    let mut name_writer = index::bulk_writer(&index)?;
    name_writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let synced = scan::sync(&mut name_writer, &scan_roots, &mut state);
    let merged = index::merge_into_one_segment(name_writer).context("merge the name index");
    synced?;
    merged?;
    let names = index::document_count(&index::fixed_reader(&index)?);
    println!(
        "indexed {names} names in {:.2}s",
        started.elapsed().as_secs_f64()
    );
    let files_read = read_content(&content_index, rebuild_content_from_state)?;
    state.persist()?;
    print_reindex_summary(started, files_read);
    Ok(())
}

/// Resolved, since a relative root would store paths only this folder can read.
fn readable_folders(roots: &[&str]) -> Result<Vec<PathBuf>> {
    let readable = |root: &&str| {
        let folder = std::fs::canonicalize(root)?;
        std::fs::read_dir(&folder)?;
        Ok::<_, std::io::Error>(folder)
    };
    roots
        .iter()
        .map(|root| readable(root).with_context(|| format!("reindex {root}")))
        .collect()
}

/// Returns how many files were read; none where only names are indexed.
fn read_content(content_index: &Index, rebuild_from_state: bool) -> Result<u64> {
    if !settings::content_index_enabled() {
        recovery::clear_content(content_index)?;
        return Ok(0);
    }
    if rebuild_from_state {
        content::clear_content_state(&[])?;
    }
    let files_read = content::index_pending_catalog(content_index)?;
    index::mark_content_state_synced(&paths::content_index_dir())?;
    Ok(files_read)
}

fn print_reindex_summary(started: Instant, files_read: u64) {
    if settings::content_index_enabled() {
        println!(
            "{} content for {files_read} files ({:.2}s total)",
            green("extracted"),
            started.elapsed().as_secs_f64()
        );
    } else {
        println!(
            "{} ({:.2}s total)",
            yellow("content disabled; indexed filenames only"),
            started.elapsed().as_secs_f64()
        );
    }
}

/// The plan for the configured sources: reconcile what changed, and rebuild only what
/// an empty or divergent index forces. Returns the folders to walk and whether the
/// content rows start again from the catalogue.
fn reconcile_plan(
    index: &mut Index,
    content_index: &mut Index,
    cached_paths: u64,
    state: &mut catalogue::State,
) -> Result<(Vec<PathBuf>, bool)> {
    recovery::match_name_index(index, cached_paths, state)?;
    // Only the available sources are walked: one that is unplugged or unreachable keeps
    // its entries.
    let available: Vec<PathBuf> = sources::available()
        .iter()
        .map(|s| s.path.clone())
        .collect();
    log::info!(
        "scan sources: {:?} (of {} configured)",
        available,
        sources::configured().all().len()
    );
    if index::document_count(&index::fixed_reader(index)?) == 0 {
        state.clear();
        *content_index = index::recreate_content_on_disk(&paths::content_index_dir())?;
        content::clear_content_state(&[])?;
    } else {
        recovery::match_content_state(content_index)?;
    }
    Ok((
        available,
        !index::is_content_state_synced(&paths::content_index_dir()),
    ))
}

/// The plan for explicit roots: a full rebuild of exactly those folders.
fn explicit_rebuild_plan(
    explicit: Vec<PathBuf>,
    index: &Index,
    content_index: &mut Index,
    state: &mut catalogue::State,
) -> Result<(Vec<PathBuf>, bool)> {
    log::info!("scan roots (explicit): {explicit:?}");
    state.clear();
    let mut writer = index::bulk_writer(index)?;
    writer.delete_all_documents()?;
    writer.commit()?;
    *content_index = index::recreate_content_on_disk(&paths::content_index_dir())?;
    content::clear_content_state(&[])?;
    Ok((explicit, false))
}
