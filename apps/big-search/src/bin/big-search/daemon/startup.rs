//! What a start does before the watcher runs: find the folders to watch, from
//! the last run's list or by a walk that brings the catalogue up to date.
use anyhow::{Context, Result};
use big_search::{catalogue, config, content, index, recovery, scan, settings, watch};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use tantivy::Index;

/// What the startup sync hands to the incremental watcher.
pub struct StartupSync {
    pub roots: Vec<PathBuf>,
    pub state: catalogue::State,
    pub dirs: watch::StartDirs,
    pub watch_list: catalogue::State,
    pub started: SystemTime,
    pub fingerprint: Option<i64>,
}

/// Find the folders to watch: the list the last run saved when it still
/// applies, else a walk that reconciles the catalogue with the disk and prunes
/// stale content.
pub fn startup_sync(
    available: &[&settings::Source],
    index: &Index,
    content_index: &Index,
) -> Result<StartupSync> {
    let started = SystemTime::now();
    if !settings::content_index_enabled() {
        recovery::clear_content(content_index)?;
    }
    let roots: Vec<PathBuf> = available.iter().map(|s| s.path.clone()).collect();
    log::debug!("scan sources: {roots:?}");
    let fingerprint = run_fingerprint(&roots)?;
    // A removable disk or a network folder changes on other machines, where
    // folder times need not move (FAT and exFAT written by Windows). The scope
    // is compiled after run_fingerprint writes the rules it reads.
    let scope = scan::Scope::compile();
    let detachable = available.iter().any(|s| settings::is_detachable(s, &scope));
    let empty = index::document_count(&index::fixed_reader(index)?) == 0;
    let mut state = startup_name_state(empty, content_index)?;
    let mut watch_list =
        catalogue::State::open(&config::state_db_path(), catalogue::WATCH_NAMESPACE)?;
    // The walk reads the metadata of every entry of the sources. An index
    // whose last run watched every folder, under the same available sources
    // and ignore rules, watches that list again instead; `big-search rescan`
    // walks on request. A clock set back since that run makes folder times
    // useless for the catch-up.
    if !empty
        && !detachable
        && let Some((dirs, last_started)) = trusted_saved_list(&watch_list, fingerprint, started)
    {
        log::info!("watching {} saved folders; no startup walk", dirs.len());
        return Ok(StartupSync {
            roots,
            state,
            dirs: watch::StartDirs::Saved(dirs, last_started),
            watch_list,
            started,
            fingerprint,
        });
    }
    // A start cut short during the walk must walk again, so a record that
    // cannot be dropped must not outlive this start.
    watch::forget_saved_run(&watch_list).context("forget the saved folders")?;
    watch_list.clear();
    let walked = walk_at_start(index, content_index, &roots, &mut state)?;
    Ok(StartupSync {
        roots,
        state,
        dirs: watch::StartDirs::Walked(walked.visible_dirs, walked.unread),
        watch_list,
        started,
        fingerprint,
    })
}

/// The fingerprint a run is recorded under: the sources, the effective ignore
/// rules and the global git ignore file the walker honors too. `None` when the
/// rules could not be written, and then the run records nothing.
fn run_fingerprint(roots: &[PathBuf]) -> Result<Option<i64>> {
    let rules = match scan::write_effective_ignore() {
        Ok(rules) => rules,
        // With no rules written before, a walk would index what they exclude.
        Err(e) if !config::effective_ignore().exists() => return Err(e.context("ignore rules")),
        Err(e) => {
            log::warn!("ignore file: {e:#}");
            return Ok(None);
        }
    };
    let git_excludes = match ignore::gitignore::gitconfig_excludes_path() {
        Some(path) => match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                log::warn!("{}: {e}", path.display());
                return Ok(None);
            }
        },
        None => Vec::new(),
    };
    Ok(Some(watch::fingerprint(roots, &rules, &git_excludes)))
}

/// The startup walk: reconcile the catalogue with the disk and prune stale
/// content.
fn walk_at_start(
    index: &Index,
    content_index: &Index,
    roots: &[PathBuf],
    state: &mut catalogue::State,
) -> Result<scan::SyncOutcome> {
    // The index may be missing most of the catalogue: going on from it silently
    // is worse than a visible failure and a fresh attempt.
    let walked = sync_with_retry(index, roots, state).context("sync failed after retries")?;
    prune_content_at_start(content_index);
    Ok(walked)
}

/// The saved folders and when their run started, when the record matches
/// `fingerprint` and the clock has not gone back past that start.
fn trusted_saved_list(
    watch_list: &catalogue::State,
    fingerprint: Option<i64>,
    started: SystemTime,
) -> Option<(Vec<(PathBuf, u64)>, SystemTime)> {
    let last_started = watch::saved_run_started(watch_list, fingerprint?)?;
    if last_started > started {
        return None;
    }
    Some((saved_watch_dirs(watch_list)?, last_started))
}

/// Every folder of the saved list with its inode, in path order, or None when
/// the list is empty or unreadable.
fn saved_watch_dirs(watch_list: &catalogue::State) -> Option<Vec<(PathBuf, u64)>> {
    const PAGE: usize = 4096;
    let mut dirs = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = match watch_list.entries_after(after.as_deref(), PAGE) {
            Ok(page) => page,
            Err(e) => {
                log::warn!("read the saved folders: {e:#}");
                return None;
            }
        };
        let full = page.len() == PAGE;
        after = page
            .last()
            .map(|(path, _, _)| path.to_string_lossy().into_owned());
        dirs.extend(page.into_iter().map(|(path, _, inode)| (path, inode)));
        if !full {
            break;
        }
    }
    (!dirs.is_empty()).then_some(dirs)
}

/// The name state the startup walk reconciles against.
fn startup_name_state(empty: bool, content_index: &Index) -> Result<catalogue::State> {
    // An empty name index is rebuilt from the walk below. The content
    // index is another matter: its rows are kept unless it is empty too,
    // the same rule as for a full one: a new name schema (which
    // recreates the name index) must not re-extract every document,
    // hours on a slow disk. Rows of files gone by then are pruned after
    // the walk.
    if let Err(e) = recovery::match_content_state(content_index) {
        log::warn!("check content index state: {e:#}");
    }
    if let Err(e) = content::mark_older_readings_stale() {
        log::warn!("mark documents to read again: {e:#}");
    }
    let mut state = catalogue::State::open(&config::state_db_path(), catalogue::NAME_NAMESPACE)?;
    if empty {
        state.clear();
    }
    Ok(state)
}

/// Startup reconcile with bounded retries: a transient failure (slow mount,
/// I/O hiccup) gets two more chances before the daemon gives up and exits.
fn sync_with_retry(
    index: &Index,
    roots: &[PathBuf],
    state: &mut catalogue::State,
) -> Result<scan::SyncOutcome> {
    const ATTEMPTS: u32 = 3;
    const RETRY_DELAY: Duration = Duration::from_secs(10);
    let mut last_error = None;
    for attempt in 1..=ATTEMPTS {
        match index::bulk_writer(index).and_then(|mut writer| scan::sync(&mut writer, roots, state))
        {
            Ok(count) => return Ok(count),
            // The next start replaces the database; trying again would not.
            Err(e) if catalogue::is_damage(&e) => return Err(e),
            Err(e) => {
                log::warn!("sync attempt {attempt}/{ATTEMPTS} failed: {e:#}");
                last_error = Some(e);
                if attempt < ATTEMPTS {
                    std::thread::sleep(RETRY_DELAY);
                }
            }
        }
    }
    Err(last_error.expect("at least one sync attempt ran"))
}

fn prune_content_at_start(content_index: &Index) {
    // The sync just deleted every catalogue row whose file is
    // gone. Their content documents would otherwise keep
    // answering searches, so clear them before serving, and
    // uncapped, because a first start after an upgrade can face
    // millions of them and the per-pass cap would take days.
    match content::prune_orphaned_content(content_index, usize::MAX) {
        Ok((0, _)) => {}
        Ok((removed, _)) => {
            log::info!("content prune: dropped {removed} row(s) for deleted files")
        }
        Err(e) => log::warn!("content prune at start failed: {e:#}"),
    }
    // Documents no state row references at all, left behind by
    // every past `clear_content_state`. Only a walk of the index
    // itself finds them.
    match content::prune_unreferenced_content_docs(content_index) {
        Ok(0) => {}
        Ok(removed) => {
            log::info!("content prune: dropped {removed} unreferenced document(s)")
        }
        Err(e) => log::warn!("unreferenced content prune failed: {e:#}"),
    }
}
