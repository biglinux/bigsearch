//! The `reindex` subcommand: a walk without the service, which must be stopped.
use crate::arguments;
use crate::color::{green, yellow};
use crate::index_lock::{acquire_index_lock, daemon_listens};
use anyhow::{Context, Result};
use big_search::{catalogue, config, content, index, recovery, scan, settings, throttle, watch};
use std::path::PathBuf;
use std::time::Instant;
use tantivy::Index;

pub(super) fn cmd_reindex(tokens: &[String]) -> Result<()> {
    let roots = arguments::operands(tokens)?;
    // A running daemon holds the index writers and the state database, and the
    // recovery below deletes index files from under them.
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
    // Resolved before anything is deleted: a mistyped or unreadable root must
    // not empty the index, and a relative one would store paths only this folder can read.
    let explicit_roots = roots
        .into_iter()
        .map(|root| {
            let folder = std::fs::canonicalize(root).with_context(|| format!("reindex {root}"))?;
            std::fs::read_dir(&folder).with_context(|| format!("reindex {root}"))?;
            Ok(folder)
        })
        .collect::<Result<Vec<PathBuf>>>()?;
    throttle::lower_priority();
    // The reindex needs neither file: a configuration folder it may not write
    // costs a warning.
    for (name, seeded) in [
        ("config.toml", settings::seed_config_template()),
        ("ignore", scan::seed_user_ignore()),
    ] {
        if let Err(error) = seeded {
            log::warn!("could not write the documented {name}: {error}");
        }
    }
    // The daemon's folder list does not follow this walk; its next start walks.
    // The first state write, so a database that will not open refuses the
    // reindex before any index is touched.
    let (cached_paths, mut state) = recovery::open_sound_name_state(true)?;
    watch::forget_saved_run(&state)?;
    let mut index = index::open_or_create(&config::index_dir())?;
    let mut content_index = index::open_content_or_create(&config::content_index_dir())?;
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
    let files_read = if settings::content_index_enabled() {
        if rebuild_content_from_state {
            content::clear_content_state(&[])?;
        }
        let indexed = content::index_pending_catalog(&content_index)?;
        index::mark_content_state_synced(&config::content_index_dir())?;
        indexed
    } else {
        recovery::clear_content(&content_index)?;
        0
    };
    state.persist()?;
    print_reindex_summary(started, files_read);
    Ok(())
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

/// A reindex of the configured sources: reconcile what changed, rebuilding
/// only what an empty or divergent index forces.
fn reconcile_plan(
    index: &mut Index,
    content_index: &mut Index,
    cached_paths: u64,
    state: &mut catalogue::State,
) -> Result<(Vec<PathBuf>, bool)> {
    recovery::match_name_index(index, cached_paths, state)?;
    // Config-driven: reconcile the available sources, keeping offline
    // removable/network sources catalogued (a reindex while a device is
    // unplugged must not drop it). A fresh/recreated index starts empty.
    let sources = settings::sources();
    let available: Vec<PathBuf> = settings::available_sources()
        .iter()
        .map(|s| s.path.clone())
        .collect();
    log::info!(
        "scan sources: {:?} (of {} configured)",
        available,
        sources.all().len()
    );
    if index::document_count(&index::fixed_reader(index)?) == 0 {
        state.clear();
        *content_index = index::recreate_content_on_disk(&config::content_index_dir())?;
        content::clear_content_state(&[])?;
    } else {
        recovery::match_content_state(content_index)?;
    }
    Ok((
        available,
        !index::is_content_state_synced(&config::content_index_dir()),
    ))
}

/// A reindex of explicit roots: a clean full rebuild of exactly those paths.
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
    *content_index = index::recreate_content_on_disk(&config::content_index_dir())?;
    content::clear_content_state(&[])?;
    Ok((explicit, false))
}
