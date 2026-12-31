//! What one batch of the content backfill does and when the next is due: it
//! reads file contents into the content index while the watcher is idle. The
//! watcher loop in `watch.rs` owns the writers and runs the batches; choosing and
//! reading the files is in `content`.
use super::{close_index_writer, open_index_writer};
use crate::catalogue::{CONTENT_NAMESPACE, MAX_LISTED, NAME_NAMESPACE, State};
use crate::content;
use crate::daemon_status::DaemonStatus;
use crate::index::ContentFields;
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tantivy::{Index, IndexWriter};
/// Longest wait after batches keep failing (a full disk, a damaged index) or
/// passes keep finding every file busy (a process out of descriptors).
const MAX_BACKFILL_RETRY: Duration = Duration::from_secs(600);

enum Pass {
    /// Every catalogue entry, joined with the content rows: costs the catalogue's
    /// size however little changed.
    Catalogue,
    /// The paths changes were reported for: costs their number.
    Listed(BTreeSet<String>),
}

pub(super) struct ContentBackfill {
    batch_limit: usize,
    idle_delay: Duration,
    is_pending: bool,
    /// Where the running pass over the catalogue resumes; `None` at its ends.
    cursor: content::CatalogCursor,
    pass: Option<Pass>,
    /// The next pass compares the whole catalogue: after a start, a rescan, a
    /// rebuild, or more changes than [`MAX_LISTED`].
    pub(super) full: bool,
    /// Paths changed or left unread since the last pass started.
    changed: BTreeSet<String>,
    /// Files changed since the last pass started that may hold text, listed or not.
    changed_unread: usize,
    /// Files the running pass has not reached.
    pass_ahead: usize,
    /// Paths that left the name catalogue since the last prune, some of them back since.
    gone: BTreeSet<String>,
    /// Read files still inside the edit cooldown too, for a content search. Reset
    /// when a pass ends.
    bypass_cooldown: bool,
    /// Every file left is inside its cooldown: sleep until the earliest may be read.
    pub(super) snooze_until: Option<Instant>,
    /// When the next batch is due, set by the last batch's pace or by the first
    /// content search. A deadline, since the events and searches that arrive
    /// meanwhile would keep pushing a delay back.
    pub(super) next_batch_at: Option<Instant>,
    /// Files their cooldown put off in this pass, over all its batches.
    pass_deferred: usize,
    pass_busy: usize,
    /// Those files, for the next pass to list; `None` past [`MAX_LISTED`], when it
    /// compares the whole catalogue.
    pass_unread: Option<BTreeSet<String>>,
    /// This pass read or refused at least one file instead of finding it busy.
    pass_settled_any: bool,
    /// Passes in a row that found every file busy; each one doubles the wait
    /// before the next.
    busy_passes: u32,
    /// When the earliest file this pass deferred leaves its cooldown.
    pass_retry_at: Option<Instant>,
    /// Told how many files wait, so a search can say it may be incomplete.
    status: Arc<DaemonStatus>,
    /// Too many deletions to list: the next pass compares every content row with the
    /// catalogue.
    deletion_seen: bool,
    /// Batches that failed in a row; each one doubles the wait before the next.
    pub(super) failures: u32,
}

impl ContentBackfill {
    pub(super) fn new(status: Arc<DaemonStatus>) -> Self {
        Self {
            batch_limit: content::daemon_batch_limit(),
            idle_delay: content::daemon_idle_delay(),
            is_pending: false,
            cursor: None,
            pass: None,
            full: true,
            changed: BTreeSet::new(),
            changed_unread: 0,
            pass_ahead: 0,
            gone: BTreeSet::new(),
            bypass_cooldown: false,
            snooze_until: None,
            // Until this pass begins, nothing says how much the last run left unread.
            next_batch_at: Some(Instant::now()),
            pass_deferred: 0,
            pass_busy: 0,
            pass_unread: Some(BTreeSet::new()),
            pass_settled_any: false,
            busy_passes: 0,
            pass_retry_at: None,
            status,
            // Files may have changed or gone while the service was stopped.
            deletion_seen: true,
            failures: 0,
        }
    }

    /// Each failure in a row doubles the wait, which a file change cuts short.
    pub(super) fn retry_after_failure(&mut self) {
        // The cursor passed the failed batch: read the pass again from its start,
        // which skips the files already read.
        self.cursor = None;
        self.pass_deferred = 0;
        self.pass_busy = 0;
        self.pass_retry_at = None;
        self.request();
        self.failures = self.failures.saturating_add(1);
        self.snooze_until = Some(Instant::now() + self.doubled_delay(self.failures));
    }

    fn doubled_delay(&self, times: u32) -> Duration {
        self.idle_delay
            .saturating_mul(1 << times.min(10))
            .min(MAX_BACKFILL_RETRY)
    }

    /// Take in what the name catalogue changed. A path set and removed since stays
    /// in both lists: the pass and the prune each ask the catalogue about it.
    pub(super) fn note_changes(&mut self, changes: crate::catalogue::Changes) {
        self.deletion_seen |= changes.unlisted_removals;
        if changes.overflow {
            self.full = true;
            self.changed.clear();
            self.count_changed(changes.unlisted_texts);
        } else {
            for path in changes.set {
                self.touch(&path);
            }
            for path in changes.gone {
                self.gone.insert(path.to_string_lossy().into_owned());
            }
        }
        self.cap_listed();
        self.request();
    }

    /// List `path` for the next pass, which reads it if its content row is stale.
    pub(super) fn touch(&mut self, path: &Path) {
        let key = path.to_string_lossy().into_owned();
        // Counted before any pass runs, for a search made in between.
        if self.changed.insert(key)
            && content::is_extraction_candidate(path).unwrap_or(false)
            && std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
        {
            self.count_changed(1);
        }
        self.cap_listed();
        self.request();
    }

    fn count_changed(&mut self, files: usize) {
        self.changed_unread += files;
        self.status
            .pending_content
            .fetch_add(files as u64, Ordering::Relaxed);
    }

    fn publish_unread(&self) {
        let unread = self.pass_deferred + self.pass_busy + self.pass_ahead + self.changed_unread;
        self.status
            .pending_content
            .store(unread as u64, Ordering::Relaxed);
    }

    fn leave_unread(&mut self, paths: &[PathBuf]) {
        let Some(unread) = &mut self.pass_unread else {
            return;
        };
        if unread.len() + paths.len() > MAX_LISTED {
            self.pass_unread = None;
            return;
        }
        unread.extend(paths.iter().map(|path| path.to_string_lossy().into_owned()));
    }

    fn cap_listed(&mut self) {
        if self.changed.len() + self.gone.len() > MAX_LISTED {
            self.full = true;
            self.deletion_seen |= !self.gone.is_empty();
            self.changed.clear();
            self.gone.clear();
        }
    }

    /// Compare the whole catalogue at once: until that pass begins, nothing says how
    /// many files wait.
    pub(super) fn request_full(&mut self) {
        self.full = true;
        self.request();
        self.next_batch_at = Some(Instant::now());
    }

    fn take_deletion_seen(&mut self) -> bool {
        std::mem::replace(&mut self.deletion_seen, false)
    }

    pub(super) fn request(&mut self) {
        self.is_pending = true;
        // The new file may be due before the files put off.
        self.snooze_until = None;
    }

    /// A content search happened: run a pass without cooldown once the idle delay
    /// has passed since the first search. Later searches do not push it back.
    pub(super) fn warm(&mut self) {
        if !self.is_pending {
            return; // every file the catalogue holds is read already
        }
        self.bypass_cooldown = true;
        self.request();
        self.next_batch_at
            .get_or_insert_with(|| Instant::now() + self.idle_delay);
    }

    fn clear(&mut self) {
        self.is_pending = false;
    }

    /// A long pass commits less often in larger batches, but a new name waits for the one
    /// under way: they grow only while that takes less than a second.
    fn fit_batch(&mut self, work: Duration) {
        let least = content::daemon_batch_limit();
        let most = least * 4;
        if self.pass_ahead <= most || work > Duration::from_secs(2) {
            self.batch_limit = least;
        } else if work < Duration::from_secs(1) {
            self.batch_limit = (self.batch_limit * 2).min(most);
        }
    }

    fn reset_pass(&mut self) -> Option<Pass> {
        self.cursor = None;
        self.bypass_cooldown = false;
        self.pass_deferred = 0;
        self.pass_busy = 0;
        self.pass_ahead = 0;
        self.pass_unread = Some(BTreeSet::new());
        self.pass_settled_any = false;
        self.pass_retry_at = None;
        self.pass.take()
    }

    fn has_fresh_work(&self) -> bool {
        self.full || self.deletion_seen || !self.changed.is_empty() || !self.gone.is_empty()
    }

    /// Whether the backfill is done: a change during the pass asks for another.
    fn finish_pass(&mut self) -> bool {
        self.reset_pass();
        if self.has_fresh_work() {
            return false;
        }
        self.clear();
        true
    }

    fn finish_pass_deferred(&mut self, retry_at: Instant) {
        let fresh = self.has_fresh_work();
        // The next pass reads what this one left. With too many to list, it
        // compares the whole catalogue; no deletion went unlisted, so nothing asks
        // for the orphan prune.
        let unread = self.pass_unread.take();
        self.reset_pass();
        match unread {
            Some(paths) if self.changed.len() + paths.len() <= MAX_LISTED => {
                self.changed_unread += paths.len();
                self.changed.extend(paths);
            }
            _ => {
                self.full = true;
                self.changed.clear();
            }
        }
        if fresh {
            return; // the next idle tick runs at normal cadence
        }
        self.snooze_until = Some(retry_at.max(Instant::now() + self.idle_delay));
    }

    pub(super) fn should_run_when_idle(&self, paused: bool) -> bool {
        self.is_pending && !paused
    }

    /// Whether every file left is put off for longer than `wait`.
    pub(super) fn sleeps_past(&self, wait: Duration) -> bool {
        self.snooze_until
            .is_some_and(|deadline| deadline > Instant::now() + wait)
    }

    pub(super) fn wait_before_batch(&self) -> Duration {
        match self.snooze_until {
            Some(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .max(self.idle_delay),
            None => self.next_batch_at.map_or(self.idle_delay, |at| {
                at.saturating_duration_since(Instant::now())
            }),
        }
    }
}

/// Run one batch; `true` when it ended a pass with nothing left to read.
pub(super) fn run_content_backfill_batch(
    content_index: &Index,
    writer: &mut Option<IndexWriter>,
    f: &ContentFields,
    content_backfill: &mut ContentBackfill,
) -> Result<bool> {
    let started = Instant::now();
    crate::throttle::begin_batch_window();
    prune_orphans_after_deletion(content_index, writer, f, content_backfill)?;

    let batch = next_batch(content_backfill)?;
    content::record_skipped_candidates(
        content_index,
        || open_index_writer(content_index, writer),
        &batch.non_candidates,
    )
    .context("record policy-skipped entries")?;
    let reached = batch.files.len() + batch.deferred.len();

    let processed = if batch.files.is_empty() {
        None
    } else {
        let attempted = batch.files.len();
        let read =
            content::index_content(open_index_writer(content_index, writer)?, f, batch.files)?;
        crate::throttle::release_idle_memory();
        content_backfill.pass_busy += read.busy.len();
        content_backfill.pass_settled_any |= read.busy.len() < attempted;
        content_backfill.leave_unread(&read.busy);
        Some((attempted, read.indexed))
    };
    content_backfill.pass_ahead = if batch.has_more {
        content_backfill.pass_ahead.saturating_sub(reached)
    } else {
        0
    };
    content_backfill.publish_unread();
    let work = started.elapsed();
    // Mid-pass the writer stays open: closing it would wait for every merge the
    // pass has started.
    let pace = batch.has_more.then(|| crate::throttle::backfill_pace(work));
    if let Some((attempted, indexed)) = processed {
        let next = pace.map_or_else(String::new, |(load, pause)| {
            format!(", {load:?}: next batch in {} ms", pause.as_millis())
        });
        log::info!(
            "content backfill: processed {attempted} files, indexed {indexed} bodies in {} ms{next} (limit {} files / {} MiB)",
            work.as_millis(),
            content_backfill.batch_limit,
            content::daemon_batch_byte_limit() / (1 << 20)
        );
    }
    content_backfill.fit_batch(work);
    if let Some((_, pause)) = pace {
        content_backfill.next_batch_at = Some(Instant::now() + pause);
        return Ok(false);
    }
    end_pass(writer, content_backfill)
}

/// The next files to read, with the cursor moved past them.
fn next_batch(content_backfill: &mut ContentBackfill) -> Result<content::PendingContentBatch> {
    let cooldown = if content_backfill.bypass_cooldown {
        Duration::ZERO
    } else {
        crate::settings::content_cooldown()
    };
    let begins = content_backfill.pass.is_none();
    let pass = content_backfill.pass.get_or_insert_with(|| {
        let changed = std::mem::take(&mut content_backfill.changed);
        content_backfill.pass_ahead = std::mem::take(&mut content_backfill.changed_unread);
        if std::mem::take(&mut content_backfill.full) {
            Pass::Catalogue
        } else {
            Pass::Listed(changed)
        }
    });
    let cursor = content_backfill.cursor.take();
    let limit = content_backfill.batch_limit;
    let (batch, next_cursor) = match pass {
        Pass::Catalogue => content::pending_catalog_batch_after(cursor, limit, cooldown)?,
        Pass::Listed(paths) => content::pending_listed_batch(paths, cursor, limit, cooldown)?,
    };
    // A pass over the whole catalogue seldom has more to read than one batch:
    // only the rest of a longer one is worth counting.
    if begins && matches!(pass, Pass::Catalogue) {
        let rest = if batch.has_more {
            content::count_unread_after(next_cursor.clone())?
        } else {
            0
        };
        content_backfill.pass_ahead = batch.files.len() + batch.deferred.len() + rest;
        content_backfill.publish_unread();
    }
    content_backfill.cursor = next_cursor;
    content_backfill.pass_deferred += batch.deferred.len();
    content_backfill.leave_unread(&batch.deferred);
    content_backfill.pass_retry_at = content_backfill
        .pass_retry_at
        .into_iter()
        .chain(batch.retry_in.map(|wait| Instant::now() + wait))
        .min();
    Ok(batch)
}

/// At the start of a pass, drop the content documents whose files left the
/// catalogue: the listed ones, or, when a deletion went unlisted, all that a
/// comparison of the content rows with the catalogue finds.
fn prune_orphans_after_deletion(
    content_index: &Index,
    writer: &mut Option<IndexWriter>,
    f: &ContentFields,
    content_backfill: &mut ContentBackfill,
) -> Result<()> {
    if content_backfill.cursor.is_some() {
        return Ok(());
    }
    if !content_backfill.gone.is_empty() {
        if prune_listed(content_index, writer, f, content_backfill)? {
            content_backfill.gone.clear();
        } else {
            // The comparison below drops only documents with a row, so the list stays
            // for the next pass to find the others.
            content_backfill.deletion_seen = true;
        }
    }
    // This costs a scan of every content row.
    if content_backfill.take_deletion_seen() {
        close_index_writer(writer).context("close content writer before prune")?;
        match content::prune_orphaned_content(content_index, content::ORPHAN_PRUNE_STEADY_LIMIT) {
            Ok((0, _)) => {}
            Ok((removed, more)) => {
                log::info!(
                    "content prune: dropped {removed} document(s) for deleted files{}",
                    if more { ", more remain" } else { "" }
                );
                // The prune runs at a pass's start only: without another pass, a large
                // deleted tree would leave orphans until a restart.
                if more {
                    content_backfill.deletion_seen = true;
                    content_backfill.request();
                }
            }
            Err(e) => {
                content_backfill.deletion_seen = true;
                return Err(e.context("prune the content of deleted files"));
            }
        }
    }
    Ok(())
}

/// Drop the documents and rows of the listed deletions, folders with what they held, and
/// return `false`, with nothing dropped, when that is more than [`MAX_LISTED`] rows.
fn prune_listed(
    content_index: &Index,
    writer: &mut Option<IndexWriter>,
    f: &ContentFields,
    content_backfill: &ContentBackfill,
) -> Result<bool> {
    let db_path = crate::paths::state_db_path();
    let names = State::open(&db_path, NAME_NAMESPACE)?;
    let mut rows = State::open(&db_path, CONTENT_NAMESPACE)?;
    let searcher = crate::index::fixed_reader(content_index)?.searcher();
    let mut orphans = BTreeSet::new();
    let mut documents = BTreeSet::new();
    for path in &content_backfill.gone {
        let found = rows.tree_missing_from(NAME_NAMESPACE, path, MAX_LISTED + 1)?;
        orphans.extend(found.iter().map(|path| path.to_string_lossy().into_owned()));
        if orphans.len() > MAX_LISTED {
            return Ok(false);
        }
        // Rows alone do not tell: a stop between a document's commit and its row leaves the
        // document without one, and the row of a file with no text has no document.
        for path in crate::index::indexed_tree(&searcher, f.path, path)? {
            if !names.contains(Path::new(&path))? {
                documents.insert(path);
            }
        }
    }
    for path in orphans.difference(&documents) {
        rows.remove(Path::new(path));
    }
    rows.persist()?;
    if !documents.is_empty() {
        let writer = open_index_writer(content_index, writer)?;
        for path in &documents {
            writer.delete_term(crate::scan::path_term(f.path, Path::new(path)));
            rows.remove(Path::new(path));
        }
        // Documents first, as in [`content::prune_orphaned_content`].
        writer.commit().context("commit gone content prune")?;
        rows.persist()?;
        // allow-noisy-log: one line per prune that removed documents
        log::info!(
            "content prune: dropped {} document(s) for deleted files",
            documents.len()
        );
    }
    Ok(true)
}

/// End a pass at the end of its list; `true` when the backfill is done.
fn end_pass(
    writer: &mut Option<IndexWriter>,
    content_backfill: &mut ContentBackfill,
) -> Result<bool> {
    close_index_writer(writer).context("close content writer")?;
    crate::throttle::release_idle_memory();
    let deferred = content_backfill.pass_deferred;
    let busy = content_backfill.pass_busy;
    if busy > 0 && !content_backfill.pass_settled_any {
        content_backfill.busy_passes = content_backfill.busy_passes.saturating_add(1);
    } else {
        content_backfill.busy_passes = 0;
    }
    if deferred > 0 || busy > 0 {
        // A busy file is tried again after the idle delay, doubled for each pass in
        // a row that settled nothing; a deferred one once it leaves its cooldown.
        let now = Instant::now();
        let busy_retry_at =
            (busy > 0).then(|| now + content_backfill.doubled_delay(content_backfill.busy_passes));
        let retry_at = busy_retry_at
            .into_iter()
            .chain(content_backfill.pass_retry_at)
            .min()
            .unwrap_or(now);
        log::info!(
            "content backfill: {deferred} file(s) deferred by edit cooldown, {busy} busy in another process; retry in ~{}s",
            retry_at.saturating_duration_since(now).as_secs()
        );
        content_backfill.finish_pass_deferred(retry_at);
        return Ok(false);
    }
    if content_backfill.finish_pass() {
        log::info!("content backfill: complete");
        crate::index::mark_content_state_synced(&crate::paths::content_index_dir())
            .context("mark content index synced")?;
        return Ok(true);
    }
    Ok(false)
}

/// Segments at which the small ones are joined: a join rewrites them, and until
/// then a search reads a few more segments.
const JOIN_SEGMENTS: usize = 5;

/// Merge all segments once enough has changed ([`crate::index::worth_compacting`]), else
/// join the small ones, because each costs a cold query its own disk reads. Returns whether
/// a merge started: whoever closes the writer waits for it, so the writer stays open.
/// tantivy refuses segments already in a merge, and the next finished pass asks again.
pub(super) fn compact_when_worth_it(
    index: &Index,
    writer: &mut Option<IndexWriter>,
    label: &str,
) -> Result<bool> {
    let metas = index.searchable_segment_metas()?;
    let segments: Vec<(u32, u32)> = metas
        .iter()
        .map(|meta| (meta.max_doc(), meta.num_deleted_docs()))
        .collect();
    let ids: Vec<_> = if crate::index::worth_compacting(&segments) {
        log::info!("compacting the {label} index: {} segments", metas.len());
        metas.iter().map(|meta| meta.id()).collect()
    } else if metas.len() >= JOIN_SEGMENTS {
        let largest = metas
            .iter()
            .max_by_key(|meta| meta.max_doc())
            .map(|meta| meta.id());
        log::info!(
            "joining the {} small segments of the {label} index",
            metas.len() - 1
        );
        metas
            .iter()
            .map(|meta| meta.id())
            .filter(|id| Some(*id) != largest)
            .collect()
    } else {
        return Ok(false);
    };
    drop(open_index_writer(index, writer)?.merge(&ids));
    Ok(true)
}

#[cfg(test)]
mod tests;
