//! The content backfill: extracting file bodies into the content index a batch
//! at a time while the watcher in `watch.rs` is otherwise idle, then tidying
//! both indexes once a pass ends. The watcher owns the writers and decides when
//! a batch runs; this module decides what one batch does and when the next is
//! due.
use super::{close_index_writer, open_content_writer};
use crate::catalogue::MAX_LISTED;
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
/// Longest wait after content backfill batches keep failing (a full disk, a
/// damaged index) or passes keep finding every file busy (a process out of
/// descriptors): the daemon must not wake every few seconds to fail again.
const MAX_BACKFILL_RETRY: Duration = Duration::from_secs(600);

/// Where a pass takes its files from.
enum Pass {
    /// Every catalogue entry, compared with the content state in one join:
    /// costs the catalogue's size however little changed.
    Catalogue,
    /// The paths changes were reported for: costs their number.
    Listed(BTreeSet<String>),
}

pub(super) struct ContentBackfill {
    batch_limit: usize,
    idle_delay: Duration,
    is_pending: bool,
    /// Keyset position inside the current pass over the catalogue (`None` at
    /// pass boundaries). Batches resume here instead of rescanning from the start.
    cursor: content::CatalogCursor,
    /// The running pass; `None` between passes.
    pass: Option<Pass>,
    /// The next pass compares the whole catalogue: after a start, a rescan, a
    /// rebuild, or more changes than [`MAX_LISTED`].
    pub(super) full: bool,
    /// Paths changed or left unread since the last pass started.
    changed: BTreeSet<String>,
    /// Files among `changed` that may hold text.
    changed_unread: usize,
    /// Files the running listed pass has not reached.
    pass_ahead: usize,
    /// Paths dropped from the catalogue since the last pass started.
    gone: BTreeSet<String>,
    /// Extract even files still inside the edit cooldown (a content search
    /// wants them now). Reset when a pass completes with nothing deferred.
    bypass_cooldown: bool,
    /// All remaining pending files are inside their cooldown: sleep until the
    /// earliest one becomes eligible instead of polling every idle tick.
    pub(super) snooze_until: Option<Instant>,
    /// When the next batch is due: in a running pass, set from how long the
    /// last batch took and how busy the machine is; before one, by the first
    /// content search (see [`Self::warm`]). A deadline, not a delay: file
    /// events and searches that arrive meanwhile must not keep pushing it back.
    pub(super) next_batch_at: Option<Instant>,
    /// Files this pass has left unread so far, counted over every batch: a
    /// file an early batch left keeps the pass pending as much as one the last
    /// batch left.
    pass_deferred: usize,
    pass_busy: usize,
    /// The files counted in `pass_deferred` and `pass_busy`, which the next
    /// pass lists rather than comparing the whole catalogue again; `None` past
    /// [`MAX_LISTED`] of them, when it compares the whole catalogue.
    pass_unread: Option<BTreeSet<String>>,
    /// This pass read or refused at least one file rather than leaving it busy.
    pass_settled_any: bool,
    /// Passes in a row that left files busy and settled none; each one doubles
    /// the wait before the next.
    busy_passes: u32,
    /// When the earliest file this pass deferred leaves its cooldown.
    pass_retry_at: Option<Instant>,
    /// Told how many files wait, for a search to say its matches may not be all.
    status: Arc<DaemonStatus>,
    /// Documents may be left behind by deletions that were not listed (a whole
    /// folder, or too many): the next pass compares every content row with the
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
            next_batch_at: None,
            pass_deferred: 0,
            pass_busy: 0,
            pass_unread: Some(BTreeSet::new()),
            pass_settled_any: false,
            busy_passes: 0,
            pass_retry_at: None,
            status,
            // The first pass after a start compares everything: files may have
            // changed or gone while the daemon was down.
            deletion_seen: true,
            failures: 0,
        }
    }

    /// A batch failed: try again later, waiting longer after each failure in a
    /// row. A file change in between asks again at the normal cadence.
    pub(super) fn retry_after_failure(&mut self) {
        // The cursor already passed the failed batch: read the pass again from
        // its start, which skips the files already read, and count its
        // deferred and busy files once.
        self.cursor = None;
        self.pass_deferred = 0;
        self.pass_busy = 0;
        self.pass_retry_at = None;
        self.request();
        self.failures = self.failures.saturating_add(1);
        self.snooze_until = Some(Instant::now() + self.doubled_delay(self.failures));
    }

    /// The idle delay doubled `times` times, at most [`MAX_BACKFILL_RETRY`].
    fn doubled_delay(&self, times: u32) -> Duration {
        self.idle_delay
            .saturating_mul(1 << times.min(10))
            .min(MAX_BACKFILL_RETRY)
    }

    /// Take in what the name catalogue changed. A path set and removed across
    /// persists stays in both lists: the pass and the prune each ask the
    /// catalogue whether it still holds it.
    pub(super) fn note_changes(&mut self, changes: crate::catalogue::Changes) {
        self.deletion_seen |= changes.tree_removed || changes.overflow;
        if changes.overflow {
            self.full = true;
            self.clear_changed();
            self.gone.clear();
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

    /// List `path` for the next pass, which reads it when its content row
    /// differs from the catalogue.
    pub(super) fn touch(&mut self, path: &Path) {
        let key = path.to_string_lossy().into_owned();
        self.gone.remove(&key);
        // Counted before any pass runs: a search in between must say so.
        if self.changed.insert(key)
            && content::is_extraction_candidate(path)
            && std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
        {
            self.changed_unread += 1;
            self.status.pending_content.fetch_add(1, Ordering::Relaxed);
        }
        self.cap_listed();
        self.request();
    }

    /// Publish how many files are known to hold text not read yet.
    fn publish_unread(&self) {
        let unread = self.pass_deferred + self.pass_busy + self.pass_ahead + self.changed_unread;
        self.status
            .pending_content
            .store(unread as u64, Ordering::Relaxed);
    }

    fn clear_changed(&mut self) {
        self.changed.clear();
        self.changed_unread = 0;
    }

    /// Note files the running pass leaves unread, for the next pass to list.
    fn leave_unread(&mut self, paths: &[PathBuf]) {
        let Some(unread) = &mut self.pass_unread else {
            return;
        };
        unread.extend(paths.iter().map(|path| path.to_string_lossy().into_owned()));
        if unread.len() > MAX_LISTED {
            self.pass_unread = None;
        }
    }

    fn cap_listed(&mut self) {
        if self.changed.len() + self.gone.len() > MAX_LISTED {
            self.full = true;
            self.deletion_seen = true;
            self.clear_changed();
            self.gone.clear();
        }
    }

    /// The next pass compares the whole catalogue.
    pub(super) fn request_full(&mut self) {
        self.full = true;
        self.request();
    }

    /// Whether to prune now, clearing the flag.
    fn take_deletion_seen(&mut self) -> bool {
        std::mem::replace(&mut self.deletion_seen, false)
    }

    pub(super) fn request(&mut self) {
        self.is_pending = true;
        // New work may be older than the deferred set: wake at the normal cadence.
        self.snooze_until = None;
    }

    /// A content search happened: run a cooldown-free pass once the idle delay
    /// has passed since the first search. A deadline: searches typed faster
    /// than the delay must not keep pushing the pass back.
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

    /// Close the running pass, returning its source.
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

    /// Work reported since the running pass took its list.
    fn has_fresh_work(&self) -> bool {
        self.full || self.deletion_seen || !self.changed.is_empty() || !self.gone.is_empty()
    }

    /// End-of-pass bookkeeping: `true` when the backfill is fully done, `false`
    /// when a change arrived mid-pass and one more pass must run.
    fn finish_pass(&mut self) -> bool {
        self.reset_pass();
        if self.has_fresh_work() {
            return false;
        }
        self.clear();
        true
    }

    /// End of a pass that left files unread: stay pending and sleep until
    /// `retry_at`.
    fn finish_pass_deferred(&mut self, retry_at: Instant) {
        let fresh = self.has_fresh_work();
        // What the pass left unread is read again by the next one. Too many
        // to list, the next pass compares the whole catalogue; no deletion
        // went unlisted, so nothing asks for the orphan prune.
        let unread = self.pass_unread.take();
        self.reset_pass();
        match unread {
            Some(paths) if self.changed.len() + paths.len() <= MAX_LISTED => {
                self.changed_unread += paths.len();
                self.changed.extend(paths);
            }
            _ => {
                self.full = true;
                self.clear_changed();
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

    /// How long the watcher may sleep before the next backfill attempt.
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

/// One batch of the content backfill; `true` when it finished a pass with
/// nothing left to read.
pub(super) fn run_content_backfill_batch(
    content_index: &Index,
    writer: &mut Option<IndexWriter>,
    f: &ContentFields,
    content_backfill: &mut ContentBackfill,
) -> Result<bool> {
    let started = Instant::now();
    crate::throttle::begin_cpu_window();
    prune_orphans_after_deletion(content_index, writer, f, content_backfill)?;

    let batch = next_batch(content_backfill)?;
    let reached = batch.files.len() + batch.deferred.len();

    let processed = if batch.files.is_empty() {
        None
    } else {
        let attempted = batch.files.len();
        let read =
            content::index_content(open_content_writer(content_index, writer)?, f, batch.files)?;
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
    // Mid-pass the writer stays open, so a batch costs its own commit and not a
    // wait for every merge the pass has started so far; the rest before the
    // next one follows how long this one took and how busy the machine is.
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
    if let Some((_, pause)) = pace {
        content_backfill.next_batch_at = Some(Instant::now() + pause);
        return Ok(false);
    }
    end_pass(writer, content_backfill)
}

/// The next files to read, the cursor moved past them; the files the policy
/// skips are recorded as such.
fn next_batch(content_backfill: &mut ContentBackfill) -> Result<content::PendingContentBatch> {
    let cooldown = if content_backfill.bypass_cooldown {
        Duration::ZERO
    } else {
        crate::settings::content_cooldown()
    };
    let begins = content_backfill.pass.is_none();
    let pass = content_backfill.pass.get_or_insert_with(|| {
        if std::mem::take(&mut content_backfill.full) {
            Pass::Catalogue
        } else {
            content_backfill.pass_ahead = std::mem::take(&mut content_backfill.changed_unread);
            Pass::Listed(std::mem::take(&mut content_backfill.changed))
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
    if begins && batch.has_more && matches!(pass, Pass::Catalogue) {
        content_backfill.pass_ahead = batch.files.len()
            + batch.deferred.len()
            + content::count_unread_after(next_cursor.clone())?;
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
    content::record_skipped_candidates(&batch.non_candidates)
        .context("record policy-skipped entries")?;
    Ok(batch)
}

/// At the start of a pass, drop content documents whose files left the
/// catalogue: the listed ones, or every one found by comparing the content
/// rows with the catalogue when a deletion went unlisted.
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
        let removed = content::prune_gone_paths(
            open_content_writer(content_index, writer)?,
            f,
            &content_backfill.gone,
        )?;
        content_backfill.gone.clear();
        if removed > 0 {
            // allow-noisy-log: one line per prune that removed documents
            log::info!("content prune: dropped {removed} document(s) for deleted files");
        }
    }
    // Proving "no orphans" costs a full scan of the content namespace, so it
    // runs only when a deletion went unlisted.
    if content_backfill.take_deletion_seen() {
        close_index_writer(writer).context("close content writer before prune")?;
        match content::prune_orphaned_content(content_index, content::ORPHAN_PRUNE_STEADY_LIMIT) {
            Ok((0, _)) => {}
            Ok((removed, more)) => {
                log::info!(
                    "content prune: dropped {removed} document(s) for deleted files{}",
                    if more { ", more remain" } else { "" }
                );
                // The prune runs at a pass's start only: ask for another pass,
                // or a large deleted tree would leave orphans until a restart.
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

/// A batch that reached the end of the catalogue: close the writer, then
/// either sleep until a file the pass left unread may be read or finish the
/// pass. `true` when the backfill is fully done.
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
        // A busy file is tried again after the idle delay, doubled for each pass
        // in a row that settled nothing; a deferred one once the earliest leaves
        // its cooldown. A file change or a content search asks again sooner.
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
        crate::index::mark_content_state_synced(&crate::config::content_index_dir())
            .context("mark content index synced")?;
        return Ok(true);
    }
    Ok(false)
}

/// Segments at which the small ones are joined. A join rewrites them, and until
/// then a search reads a few more segments.
const JOIN_SEGMENTS: usize = 5;

/// Merge every segment of `index` into one when enough has changed (see
/// [`crate::index::worth_compacting`]); short of that, merge the small segments
/// that piled up beside the largest into one. Each segment costs a cold query
/// its own disk reads, and joining the small ones costs a fraction of a full
/// merge.
///
/// The writer's merge thread does the work, at the indexer's idle priority, and
/// publishes the result itself; nothing waits for it here, and whoever closes
/// the writer next waits for it to end. A merge already running on one of the
/// segments makes tantivy refuse this one, which the next finished pass asks
/// again.
pub(super) fn compact_when_worth_it(index: &Index, writer: &mut IndexWriter, label: &str) {
    let Ok(metas) = index.searchable_segment_metas() else {
        return;
    };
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
        return;
    };
    drop(writer.merge(&ids));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::{self, NAME_NAMESPACE};
    use crate::index::fields;
    use crate::test_env::{EnvVarGuard, env_lock};
    use std::path::{Path, PathBuf};

    /// Isolated settings and data for one backfill test.
    fn backfill_env(base: &Path, batch: &str, cooldown_secs: &str) -> [EnvVarGuard; 5] {
        [
            EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap()),
            EnvVarGuard::set("XDG_CONFIG_HOME", base.join("config").to_str().unwrap()),
            EnvVarGuard::set("BIG_SEARCH_DAEMON_CONTENT_BATCH", batch),
            EnvVarGuard::set("BIG_SEARCH_CONTENT_COOLDOWN_SECS", cooldown_secs),
            EnvVarGuard::unset("BIG_SEARCH_NAMES_ONLY"),
        ]
    }

    fn catalogue_files(files: &[PathBuf]) {
        let mut catalog =
            catalogue::State::open(&crate::config::state_db_path(), NAME_NAMESPACE).unwrap();
        for path in files {
            let (mtime, size) = catalogue::meta(path).unwrap();
            catalog.set(path, mtime, size);
        }
        catalog.persist().unwrap();
    }

    /// A file another process holds busy keeps the backfill pending, so a
    /// later pass reads it although the file never changes again; passes that
    /// read nothing wait longer each time.
    #[test]
    fn busy_file_keeps_the_backfill_pending() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-busy");
        let _env = backfill_env(&base, "250", "0");
        let shared = base.join("shared.md");
        std::fs::write(&shared, b"leased body").unwrap();
        catalogue_files(std::slice::from_ref(&shared));
        let index =
            crate::index::open_content_or_create(&crate::config::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let status: Arc<DaemonStatus> = Arc::default();
        let unread = || status.pending_content.load(Ordering::Relaxed);
        let mut backfill = ContentBackfill::new(Arc::clone(&status));
        backfill.request();
        let mut writer = None;

        let mut holder = crate::test_env::hold_write_lease(&shared);
        let under_lease = run_content_backfill_batch(&index, &mut writer, &f, &mut backfill);
        let first_wait = backfill.wait_before_batch();
        let still_leased = run_content_backfill_batch(&index, &mut writer, &f, &mut backfill);
        let second_wait = backfill.wait_before_batch();
        holder.kill().unwrap();
        holder.wait().unwrap();
        assert!(
            !under_lease.unwrap(),
            "a pass that left a file unread is not complete"
        );
        assert!(!still_leased.unwrap());
        assert!(
            second_wait > first_wait,
            "{second_wait:?} after {first_wait:?}"
        );
        assert_eq!(unread(), 1);
        assert!(backfill.should_run_when_idle(false));

        assert!(run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
        assert_eq!(unread(), 0);
        let hits = crate::query::search_content(&index.reader().unwrap(), "leased", 10).unwrap();
        assert_eq!(hits.len(), 1);
    }

    /// A changed document counts as unread before any pass has seen it, and once
    /// however often it changes; a file with no text to read never does.
    #[test]
    fn changed_file_counts_as_unread() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-unread");
        let _env = backfill_env(&base, "1", "0");
        let files = ["a.md", "b.md"].map(|name| base.join(name));
        for path in &files {
            std::fs::write(path, b"note body").unwrap();
        }
        let folder = base.join("folder");
        std::fs::create_dir(&folder).unwrap();
        catalogue_files(&files);
        let index =
            crate::index::open_content_or_create(&crate::config::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let status: Arc<DaemonStatus> = Arc::default();
        let unread = || status.pending_content.load(Ordering::Relaxed);
        let mut backfill = ContentBackfill::new(Arc::clone(&status));
        backfill.full = false;
        for path in [&files[0], &files[1], &files[0], &folder] {
            backfill.touch(path);
        }
        assert_eq!(unread(), 2);
        let mut writer = None;
        for left in [1, 0] {
            run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap();
            assert_eq!(unread(), left);
        }
    }

    /// A pass over the whole catalogue counts the files it has not reached, so a
    /// search during the first index tells that matches may be missing.
    #[test]
    fn catalogue_pass_counts_files_ahead() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-ahead");
        let _env = backfill_env(&base, "1", "0");
        let files = ["a.md", "b.md", "c.md", "d.o"].map(|name| base.join(name));
        for path in &files {
            std::fs::write(path, b"note body").unwrap();
        }
        catalogue_files(&files);
        let index =
            crate::index::open_content_or_create(&crate::config::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let status: Arc<DaemonStatus> = Arc::default();
        let mut backfill = ContentBackfill::new(Arc::clone(&status));
        backfill.request();
        let mut writer = None;
        let left = [(); 3].map(|()| {
            run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap();
            status.pending_content.load(Ordering::Relaxed)
        });
        assert_eq!(left, [2, 1, 0]);
    }

    /// A file the cooldown deferred in an early batch of a pass still keeps the
    /// pass pending when the last batch defers nothing.
    #[test]
    fn early_deferral_keeps_pass_pending() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-deferred");
        let _env = backfill_env(&base, "1", "3600");
        let files = ["a.md", "b.md", "c.md"].map(|name| base.join(name));
        for path in &files {
            std::fs::write(path, b"note body").unwrap();
        }
        // a.md was just edited; b.md and c.md are old and fill one batch each.
        let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        for path in &files[1..] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
        catalogue_files(&files);
        let index =
            crate::index::open_content_or_create(&crate::config::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let status: Arc<DaemonStatus> = Arc::default();
        let unread = || status.pending_content.load(Ordering::Relaxed);
        let mut backfill = ContentBackfill::new(Arc::clone(&status));
        backfill.request();
        let mut writer = None;

        assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
        assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
        assert_eq!(unread(), 1);
        assert!(backfill.should_run_when_idle(false));
    }

    /// A pass over the whole catalogue that the cooldown leaves unfinished is
    /// retried with the files it left, not with the whole catalogue again: a
    /// file being edited must not make every change cost the catalogue.
    #[test]
    fn deferred_catalogue_pass_retries_its_files() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-retry-listed");
        let _env = backfill_env(&base, "250", "3600");
        let edited = base.join("edited.md");
        let settled = base.join("settled.md");
        std::fs::write(&edited, b"draft body").unwrap();
        std::fs::write(&settled, b"final body").unwrap();
        let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        std::fs::File::options()
            .write(true)
            .open(&settled)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        catalogue_files(&[edited.clone(), settled]);
        let index =
            crate::index::open_content_or_create(&crate::config::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let mut backfill = ContentBackfill::new(Arc::default());
        backfill.request();
        let mut writer = None;

        assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
        assert!(backfill.pass.is_none(), "the pass did not end");
        assert!(!backfill.full, "the retry compares the whole catalogue");
        assert_eq!(
            backfill.changed,
            BTreeSet::from([edited.to_string_lossy().into_owned()])
        );
        assert_eq!(content_hits(&index, "final"), 1);

        // The retry lists: a catalogue entry nobody reported stays unread.
        let unreported = base.join("unreported.md");
        std::fs::write(&unreported, b"silent body").unwrap();
        catalogue_files(std::slice::from_ref(&unreported));
        backfill.warm();
        run_until_done(&index, &mut writer, &f, &mut backfill);
        assert_eq!(content_hits(&index, "draft"), 1);
        assert_eq!(content_hits(&index, "silent"), 0);
    }

    /// A listed pass puts back only what it left unread, not the files it
    /// read, or a file kept inside the cooldown would grow the list forever.
    #[test]
    fn listed_pass_retries_only_unread() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-listed-unread");
        let _env = backfill_env(&base, "250", "3600");
        let index =
            crate::index::open_content_or_create(&crate::config::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let mut backfill = ContentBackfill::new(Arc::default());
        let mut writer = None;
        run_until_done(&index, &mut writer, &f, &mut backfill);

        let edited = base.join("edited.md");
        let settled = base.join("settled.md");
        std::fs::write(&edited, b"draft body").unwrap();
        std::fs::write(&settled, b"final body").unwrap();
        let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        std::fs::File::options()
            .write(true)
            .open(&settled)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        catalogue_files(&[edited.clone(), settled.clone()]);
        backfill.touch(&edited);
        backfill.touch(&settled);
        assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());

        assert!(backfill.pass.is_none(), "the pass did not end");
        assert_eq!(content_hits(&index, "final"), 1);
        assert_eq!(
            backfill.changed,
            BTreeSet::from([edited.to_string_lossy().into_owned()])
        );
    }

    /// More files left unread than a list holds: the retry compares the whole
    /// catalogue, without the orphan prune that only a lost deletion needs.
    #[test]
    fn too_many_unread_retries_whole_catalogue() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-unread-overflow");
        let _env = backfill_env(&base, "250", "3600");
        let files: Vec<PathBuf> = (0..=MAX_LISTED)
            .map(|n| base.join(format!("{n}.md")))
            .collect();
        for path in &files {
            std::fs::write(path, b"x").unwrap();
        }
        catalogue_files(&files);
        let index =
            crate::index::open_content_or_create(&crate::config::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let mut backfill = ContentBackfill::new(Arc::default());
        let mut writer = None;
        assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
        while backfill.pass.is_some() {
            assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
        }

        assert!(backfill.full, "the retry lists more than MAX_LISTED files");
        assert!(backfill.changed.is_empty());
        assert!(!backfill.deletion_seen, "no deletion went unlisted");
    }

    /// Runs batches until a pass completes.
    fn run_until_done(
        index: &Index,
        writer: &mut Option<IndexWriter>,
        f: &ContentFields,
        backfill: &mut ContentBackfill,
    ) {
        while !run_content_backfill_batch(index, writer, f, backfill).unwrap() {}
    }

    fn name_state() -> catalogue::State {
        catalogue::State::open(&crate::config::state_db_path(), NAME_NAMESPACE).unwrap()
    }

    fn content_hits(index: &Index, word: &str) -> usize {
        crate::query::search_content(&index.reader().unwrap(), word, 10)
            .unwrap()
            .len()
    }

    /// After the first pass only the files a change was reported for are
    /// read: a catalogue entry nobody reported proves no pass compares the
    /// whole catalogue.
    #[test]
    fn reported_changes_only_are_read() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-listed");
        let _env = backfill_env(&base, "250", "0");
        let first = base.join("first.md");
        let second = base.join("second.md");
        std::fs::write(&first, b"alpha body").unwrap();
        std::fs::write(&second, b"beta body").unwrap();
        let index =
            crate::index::open_content_or_create(&crate::config::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let mut backfill = ContentBackfill::new(Arc::default());
        let mut writer = None;
        run_until_done(&index, &mut writer, &f, &mut backfill);

        catalogue_files(&[first.clone(), second]);
        let mut state = name_state();
        state.set(&first, 1, 1);
        state.persist().unwrap();
        backfill.note_changes(state.take_changes());
        run_until_done(&index, &mut writer, &f, &mut backfill);

        assert_eq!(content_hits(&index, "alpha"), 1);
        assert_eq!(content_hits(&index, "beta"), 0);
        assert!(!backfill.full);
    }

    /// A file the catalogue dropped loses its document without comparing every
    /// content row with the catalogue; one removed and written again before the
    /// pass is read again.
    #[test]
    fn listed_deletion_drops_the_document() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-gone");
        let _env = backfill_env(&base, "250", "0");
        let gone = base.join("gone.md");
        let back = base.join("back.md");
        std::fs::write(&gone, b"vanished body").unwrap();
        std::fs::write(&back, b"returned body").unwrap();
        catalogue_files(&[gone.clone(), back.clone()]);
        let index =
            crate::index::open_content_or_create(&crate::config::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let mut backfill = ContentBackfill::new(Arc::default());
        let mut writer = None;
        run_until_done(&index, &mut writer, &f, &mut backfill);
        assert_eq!(content_hits(&index, "vanished"), 1);

        // One take after two persists: both files removed, then `back`
        // written again, so it is listed as gone and as set.
        let mut state = name_state();
        state.remove(&gone);
        state.remove(&back);
        state.persist().unwrap();
        std::fs::write(&back, b"returned again body").unwrap();
        let (mtime, size) = catalogue::meta(&back).unwrap();
        state.set(&back, mtime, size);
        state.persist().unwrap();
        backfill.note_changes(state.take_changes());
        assert!(!backfill.deletion_seen && !backfill.full);
        run_until_done(&index, &mut writer, &f, &mut backfill);

        assert_eq!(content_hits(&index, "vanished"), 0);
        assert_eq!(content_hits(&index, "again"), 1);
    }

    /// A batch that fails is read again by the retry, although the pass's
    /// cursor had already moved past it.
    #[test]
    fn failed_batch_is_read_again() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-retry");
        let _env = backfill_env(&base, "1", "0");
        let first = base.join("a.md");
        let second = base.join("b.md");
        std::fs::write(&first, b"earlier body").unwrap();
        std::fs::write(&second, b"later body").unwrap();
        catalogue_files(&[first, second]);
        let index =
            crate::index::open_content_or_create(&crate::config::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let mut backfill = ContentBackfill::new(Arc::default());
        let mut writer = None;
        // The batch is taken, then its read fails before a file is indexed.
        assert_eq!(next_batch(&mut backfill).unwrap().files.len(), 1);
        backfill.retry_after_failure();
        run_until_done(&index, &mut writer, &f, &mut backfill);

        assert_eq!(content_hits(&index, "earlier"), 1);
        assert_eq!(content_hits(&index, "later"), 1);
    }

    /// Searches typed faster than the idle delay must not keep restarting it,
    /// or the bodies they ask for are never extracted.
    #[test]
    fn repeated_warm_keeps_the_deadline() {
        let mut backfill = ContentBackfill::new(Arc::default());
        backfill.request();
        backfill.warm();
        let first = backfill.wait_before_batch();
        std::thread::sleep(Duration::from_millis(20));
        backfill.warm();
        assert!(backfill.wait_before_batch() < first);
    }

    /// The merge is left running on the writer's merge thread; it must still
    /// land, and an index with nothing to tidy must be left alone.
    #[test]
    fn compaction_merges_into_one_segment() {
        let dir = crate::test_env::scratch_dir("bs-compact");
        let index = crate::index::open_or_create(&dir).unwrap();
        let f = fields(&index).unwrap();
        let mut writer = crate::index::background_writer(&index).unwrap();
        for n in 0..4 {
            let path = std::path::PathBuf::from(format!("/docs/{n}.md"));
            crate::scan::add_name_only(&writer, &f, &path, None).unwrap();
            writer.commit().unwrap();
        }
        assert_eq!(index.searchable_segment_ids().unwrap().len(), 4);

        compact_when_worth_it(&index, &mut writer, "test");
        writer.wait_merging_threads().unwrap();
        assert_eq!(index.searchable_segment_ids().unwrap().len(), 1);

        let mut writer = crate::index::background_writer(&index).unwrap();
        let before = index.searchable_segment_ids().unwrap();
        compact_when_worth_it(&index, &mut writer, "test");
        writer.wait_merging_threads().unwrap();
        assert_eq!(index.searchable_segment_ids().unwrap(), before);

        // A large segment beside small ones. Fewer than JOIN_SEGMENTS of them
        // are not worth a rewrite; the one that makes JOIN_SEGMENTS joins the
        // small ones beside the largest, while under a tenth has changed.
        let mut writer = crate::index::background_writer(&index).unwrap();
        for n in 1000..1200 {
            let path = std::path::PathBuf::from(format!("/docs/{n}.md"));
            crate::scan::add_name_only(&writer, &f, &path, None).unwrap();
        }
        writer.commit().unwrap();
        let mut next = 2000;
        while index.searchable_segment_ids().unwrap().len() < JOIN_SEGMENTS - 1 {
            let path = std::path::PathBuf::from(format!("/docs/{next}.md"));
            crate::scan::add_name_only(&writer, &f, &path, None).unwrap();
            writer.commit().unwrap();
            next += 1;
        }
        let waiting = index.searchable_segment_ids().unwrap().len();
        compact_when_worth_it(&index, &mut writer, "test");
        writer.wait_merging_threads().unwrap();
        assert_eq!(index.searchable_segment_ids().unwrap().len(), waiting);
        let mut writer = crate::index::background_writer(&index).unwrap();
        let path = std::path::PathBuf::from(format!("/docs/{next}.md"));
        crate::scan::add_name_only(&writer, &f, &path, None).unwrap();
        writer.commit().unwrap();
        assert_eq!(index.searchable_segment_ids().unwrap().len(), JOIN_SEGMENTS);
        let sizes = |index: &Index| -> Vec<u32> {
            let mut sizes: Vec<u32> = index
                .searchable_segment_metas()
                .unwrap()
                .iter()
                .map(|meta| meta.max_doc())
                .collect();
            sizes.sort_unstable();
            sizes
        };
        let before = sizes(&index);
        compact_when_worth_it(&index, &mut writer, "test");
        writer.wait_merging_threads().unwrap();
        // The largest is left as it was; the small ones become one.
        let small: u32 = before[..before.len() - 1].iter().sum();
        assert_eq!(sizes(&index), vec![small, before[before.len() - 1]]);
    }
}
