//! What one batch of the content backfill does and when the next is due: it
//! reads file contents into the content index while the watcher is idle. The
//! watcher loop in `watch.rs` owns the writers and runs the batches; choosing and
//! reading the files is in `content`.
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
    /// A deletion went unlisted (a whole folder, or too many files): the next pass
    /// compares every content row with the catalogue.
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
        self.deletion_seen |= changes.tree_removed || changes.overflow;
        if changes.overflow {
            self.full = true;
            self.changed.clear();
            self.gone.clear();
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
        self.gone.remove(&key);
        // Counted before any pass runs, for a search made in between.
        if self.changed.insert(key)
            && content::is_extraction_candidate(path)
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
        unread.extend(paths.iter().map(|path| path.to_string_lossy().into_owned()));
        if unread.len() > MAX_LISTED {
            self.pass_unread = None;
        }
    }

    fn cap_listed(&mut self) {
        if self.changed.len() + self.gone.len() > MAX_LISTED {
            self.full = true;
            self.deletion_seen = true;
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
    if let Some((_, pause)) = pace {
        content_backfill.next_batch_at = Some(Instant::now() + pause);
        return Ok(false);
    }
    end_pass(writer, content_backfill)
}

/// The next files to read, with the cursor moved past them. Files the policy
/// skips are recorded as such.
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
    content::record_skipped_candidates(&batch.non_candidates)
        .context("record policy-skipped entries")?;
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
/// join the small ones: each costs a cold query its own disk reads. Whoever closes the
/// writer waits for the merge. tantivy refuses segments already in one, and the next
/// finished pass asks again.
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
            catalogue::State::open(&crate::paths::state_db_path(), NAME_NAMESPACE).unwrap();
        for path in files {
            let (mtime, size) = catalogue::meta(path).unwrap();
            catalog.set(path, mtime, size);
        }
        catalog.persist().unwrap();
    }

    #[test]
    fn busy_file_keeps_the_backfill_pending() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-busy");
        let _env = backfill_env(&base, "250", "0");
        let shared = base.join("shared.md");
        std::fs::write(&shared, b"leased body").unwrap();
        catalogue_files(std::slice::from_ref(&shared));
        let index =
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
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
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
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

    #[test]
    fn unlisted_changes_count_as_unread() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-unlisted");
        let _env = backfill_env(&base, "1", "0");
        let file = base.join("a.md");
        std::fs::write(&file, b"note body").unwrap();
        catalogue_files(std::slice::from_ref(&file));
        let index =
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let status: Arc<DaemonStatus> = Arc::default();
        let unread = || status.pending_content.load(Ordering::Relaxed);
        let mut backfill = ContentBackfill::new(Arc::clone(&status));
        backfill.touch(&file);
        backfill.note_changes(catalogue::Changes {
            overflow: true,
            unlisted_texts: 5000,
            ..Default::default()
        });
        assert_eq!(unread(), 5001);
        run_until_done(&index, &mut None, &f, &mut backfill);
        assert_eq!(unread(), 0);
    }

    #[test]
    fn whole_catalogue_pass_begins_at_once() {
        let mut backfill = ContentBackfill::new(Arc::default());
        assert_eq!(backfill.wait_before_batch(), Duration::ZERO);
        backfill.next_batch_at = None;
        assert_ne!(backfill.wait_before_batch(), Duration::ZERO);
        backfill.request_full();
        assert_eq!(backfill.wait_before_batch(), Duration::ZERO);
    }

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
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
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

    #[test]
    fn early_deferral_keeps_pass_pending() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-deferred");
        let _env = backfill_env(&base, "1", "3600");
        let files = ["a.md", "b.md", "c.md"].map(|name| base.join(name));
        for path in &files {
            std::fs::write(path, b"note body").unwrap();
        }
        // `a.md` was just edited; `b.md` and `c.md` are old and fill one batch each.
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
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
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

    /// A file being edited must not make every change cost the whole catalogue.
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
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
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

    /// Otherwise a file kept inside the cooldown would grow the list forever.
    #[test]
    fn listed_pass_retries_only_unread() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-backfill-listed-unread");
        let _env = backfill_env(&base, "250", "3600");
        let index =
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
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
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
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

    fn run_until_done(
        index: &Index,
        writer: &mut Option<IndexWriter>,
        f: &ContentFields,
        backfill: &mut ContentBackfill,
    ) {
        while !run_content_backfill_batch(index, writer, f, backfill).unwrap() {}
    }

    fn name_state() -> catalogue::State {
        catalogue::State::open(&crate::paths::state_db_path(), NAME_NAMESPACE).unwrap()
    }

    fn content_hits(index: &Index, word: &str) -> usize {
        crate::query::search_content(&index.reader().unwrap(), word, 10)
            .unwrap()
            .len()
    }

    /// A catalogue entry nobody reported proves that no pass compares the whole
    /// catalogue.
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
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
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

    /// A file removed and written again before the pass is listed as gone and as set.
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
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
        let f = crate::index::content_fields(&index).unwrap();
        let mut backfill = ContentBackfill::new(Arc::default());
        let mut writer = None;
        run_until_done(&index, &mut writer, &f, &mut backfill);
        assert_eq!(content_hits(&index, "vanished"), 1);

        // One take after two persists: both removed, then `back` written again.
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
            crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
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

    #[test]
    fn repeated_warm_keeps_the_deadline() {
        let mut backfill = ContentBackfill::new(Arc::default());
        backfill.request();
        backfill.next_batch_at = None;
        backfill.warm();
        let first = backfill.wait_before_batch();
        std::thread::sleep(Duration::from_millis(20));
        backfill.warm();
        assert!(backfill.wait_before_batch() < first);
    }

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

        // Fewer than JOIN_SEGMENTS segments are not worth a rewrite; the one that
        // makes them joins the small ones, while under a tenth has changed.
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
        let small: u32 = before[..before.len() - 1].iter().sum();
        assert_eq!(sizes(&index), vec![small, before[before.len() - 1]]);
    }
}
