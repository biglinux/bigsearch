//! Walk visible (non-hidden, non-gitignored) entries and (re)index them.
//! Shared by the full reindex and the incremental watcher.
use crate::catalogue::{self, ScanChange, State};
use crate::index::Fields;
use anyhow::{Context, Result};
use ignore::WalkBuilder;
use std::io::ErrorKind::{NotFound, PermissionDenied};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use tantivy::{IndexWriter, TantivyDocument, Term};

mod scope;
pub(crate) use scope::work_tree_root;
pub use scope::{Scope, repo_ignored, seed_user_ignore, write_effective_ignore};

const STATE_FLUSH_ROWS: usize = 2048;
/// Paths read from each side per page when a pass compares the disk with the
/// catalogue: bounded memory on a catalogue of millions.
const SCAN_PAGE: usize = 2048;

/// `ignore` walker over what `scope` keeps, its own filters off so the walk,
/// the watcher and a reindex read the same rules; it never follows a symlink
/// (one at the top of a source is a source of its own).
fn walker(root: &Path, scope: &Scope) -> ignore::Walk {
    // The walk is sequential; the lock only meets `filter_entry`'s `Sync`.
    let filter = std::sync::Mutex::new(scope.walk_filter(root));
    let mut b = WalkBuilder::new(root);
    b.standard_filters(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            filter.lock().unwrap_or_else(PoisonError::into_inner).keeps(
                entry.path(),
                entry.depth(),
                entry.file_type().is_some_and(|t| t.is_dir()),
            )
        });
    b.build()
}

/// Index one entry by name only (no content extraction): the fast scan path.
pub(crate) fn add_name_only(
    writer: &IndexWriter,
    f: &Fields,
    path: &Path,
    metadata: Option<&std::fs::Metadata>,
) -> Result<()> {
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        // One `stat` serves the day of the last change and the type.
        let stat;
        let metadata = match metadata {
            Some(metadata) => Some(metadata),
            None => {
                stat = std::fs::symlink_metadata(path).ok();
                stat.as_ref()
            }
        };
        let mut document = TantivyDocument::default();
        document.add_text(f.path, path.to_string_lossy());
        document.add_text(f.name, crate::index::name_text(name));
        document.add_text(f.stem, crate::index::stem_key(name));
        document.add_text(f.source, crate::settings::source_name(path));
        // The root holds everything: a term for it would only cost postings.
        for dir in path
            .ancestors()
            .skip(1)
            .filter(|dir| dir.parent().is_some())
        {
            document.add_text(f.dir, dir.to_string_lossy());
        }
        if let Some(ext) = path.extension().and_then(|ext| ext.to_str()) {
            document.add_text(f.ext, ext.to_lowercase());
        }
        let modified = metadata.map_or(0, |m| catalogue::meta_pair(m).0);
        document.add_u64(f.mtime_day, mtime_day(modified));
        if let Some(mime) = crate::mime::of(path, metadata) {
            // The exact type first: it is the stored value a hit reads.
            document.add_text(f.mime, &mime);
            if let Some((major, _)) = mime.split_once('/') {
                document.add_text(f.mime, format!("{major}/*"));
            }
        }
        writer.add_document(document)?;
    }
    Ok(())
}

/// The day (since the epoch, UTC) a modification time falls on.
pub fn mtime_day(mtime_secs: i64) -> u64 {
    u64::try_from(mtime_secs.div_euclid(86_400)).unwrap_or(0)
}

/// Whether the name document of a path needs writing: the path is new, or it
/// changed on another day than the one its document records. A name document
/// holds the name, the folders, the type and the day of the last change, so a
/// file saved again the same day keeps it and costs the name index nothing.
pub fn name_doc_stale(recorded: Option<(i64, u64)>, mtime: i64) -> bool {
    recorded.is_none_or(|(old, _)| mtime_day(old) != mtime_day(mtime))
}

/// Drop any document for `path` (the `path` field is a single raw token).
pub fn delete_path(writer: &IndexWriter, f: &Fields, path: &Path) {
    writer.delete_term(path_term(f.path, path));
}

/// Drop the document for `path` and, when it was a folder, every document
/// under it: each carries a `dir` term for every folder above it, so one term
/// delete covers the tree without reading it.
pub fn delete_tree(writer: &IndexWriter, f: &Fields, path: &Path) {
    delete_path(writer, f, path);
    writer.delete_term(Term::from_field_text(f.dir, &path.to_string_lossy()));
}

/// Replace the document for `path` by name only. Content/metadata extraction is
/// deferred to the throttled background backfill; doing it here
/// would make inotify bursts read large files synchronously.
pub(crate) fn upsert_path(
    writer: &IndexWriter,
    f: &Fields,
    path: &Path,
    metadata: Option<&std::fs::Metadata>,
) -> Result<()> {
    delete_path(writer, f, path);
    add_name_only(writer, f, path, metadata)
}

/// The term a document is keyed by in either index: its path as text.
#[must_use]
pub fn path_term(field: tantivy::schema::Field, path: &Path) -> Term {
    Term::from_field_text(field, &path.to_string_lossy())
}

/// Whether the index may hold a document for a path the catalogue does not, as
/// a stop between their two commits leaves it. The writer keeps over 1 KB for
/// each delete until its commit, so a walk of a cleared index sends none.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unrecorded {
    MayExist,
    Absent,
}

/// What a cache-aware reconcile actually touched. A metadata-only change (same
/// path, new mtime/size, same day) updates the state cache and schedules
/// content work without rewriting the name index at all: `index_changed`
/// demands a Tantivy commit, `state_changed` a state persist + content
/// backfill.
#[derive(Clone, Copy, Default)]
pub struct ReconcileOutcome {
    pub index_changed: bool,
    pub state_changed: bool,
    /// Changed files whose content or metadata may need extracting, for the log.
    pub content_candidates: usize,
    /// A folder the walk could not read for a reason other than permission:
    /// what changed in it went unseen.
    pub unread: bool,
}

impl ReconcileOutcome {
    /// A catalogued path left the index and the catalogue.
    pub fn removed(&mut self) {
        self.index_changed = true;
        self.state_changed = true;
    }

    pub fn any(self) -> bool {
        self.index_changed || self.state_changed
    }

    pub fn absorb(&mut self, other: ReconcileOutcome) {
        self.index_changed |= other.index_changed;
        self.state_changed |= other.state_changed;
        self.unread |= other.unread;
        self.content_candidates = self
            .content_candidates
            .saturating_add(other.content_candidates);
    }
}

pub struct SyncOutcome {
    pub content_candidates: usize,
    pub visible_dirs: Vec<PathBuf>,
    /// See [`ReconcileOutcome::unread`].
    pub unread: bool,
}

/// Reconcile current subtree entries without blindly appending duplicate docs.
/// Used when a directory appears or changes after the initial scan.
///
/// `on_dir` gets each visible subdirectory as the walk reaches it, before its
/// entries are read, so a watch placed there misses nothing created later.
pub(crate) fn reconcile_subtree_inline(
    writer: &IndexWriter,
    f: &Fields,
    state: &mut State,
    scope: &Scope,
    root: &Path,
    on_dir: &mut dyn FnMut(&Path),
) -> Result<ReconcileOutcome> {
    let mut outcome = ReconcileOutcome::default();
    // The walker exempts its own root from the ignore rules, so an excluded
    // directory would otherwise be indexed whole the moment it is created.
    let skipped = if state.contains(root) {
        scope.excluded(root, true)
    } else {
        scope.walk_skips(root, true)
    };
    if skipped {
        return Ok(outcome);
    }
    for entry in walker(root, scope) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                outcome.unread |= unread_folder(&error)
                    .is_some_and(|(_, kind)| !matches!(kind, NotFound | PermissionDenied));
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        // Catalogue keys are text: two names that differ only in invalid bytes
        // would share one row, and the lossy path opens nothing.
        if path.to_str().is_none() {
            continue;
        }
        let Ok(md) = entry.metadata() else { continue };
        let (mtime, size) = catalogue::meta_pair(&md);
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            on_dir(path);
        }
        let recorded = state.recorded(path);
        if recorded == Some((mtime, size)) {
            continue;
        }
        if name_doc_stale(recorded, mtime) {
            upsert_path(writer, f, path, Some(&md))?;
            outcome.index_changed = true;
        }
        state.set(path, mtime, size);
        outcome.state_changed = true;
    }
    Ok(outcome)
}

/// Every visible directory in `root` including `root` itself (watch targets).
pub fn visible_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for entry in walker(root, &Scope::compile()).flatten() {
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            dirs.push(entry.path().to_path_buf());
        }
    }
    dirs
}

/// Reconcile the index with the filesystem against the `state` cache: index names
/// for new/changed entries, drop vanished ones, and skip unchanged ones entirely.
/// Returns content/metadata candidate count plus visible directories found during
/// the same walk; the content pass reads the catalogue from SQLite in bounded
/// batches instead of receiving a huge Vec.
///
/// # Errors
///
/// Returns an error when the catalogue cannot be read or written, or the index cannot be
/// committed.
pub fn sync(writer: &mut IndexWriter, roots: &[PathBuf], state: &mut State) -> Result<SyncOutcome> {
    let f = crate::index::fields(writer.index())?;
    let unrecorded = if writer.index().searchable_segment_metas()?.is_empty() {
        Unrecorded::Absent
    } else {
        Unrecorded::MayExist
    };
    let mut visible_dirs = Vec::new();
    let outcome = reconcile_roots(writer, &f, state, roots, None, unrecorded, &mut |dir| {
        visible_dirs.push(dir.to_path_buf())
    })?;
    state.persist()?;
    Ok(SyncOutcome {
        content_candidates: outcome.content_candidates,
        visible_dirs,
        unread: outcome.unread,
    })
}

/// Cache-aware full reconcile using a caller-provided writer. Used by the watcher
/// to recover from an inotify queue overflow (`need_rescan`) and by lifecycle
/// rebuild/resume. `on_dir` gets every directory walked: after an overflow or
/// a pause, folders created meanwhile have no watch yet.
pub(crate) fn reconcile_inline(
    writer: &mut IndexWriter,
    f: &Fields,
    state: &mut State,
    roots: &[PathBuf],
    unrecorded: Unrecorded,
    on_dir: &mut dyn FnMut(&Path),
) -> Result<ReconcileOutcome> {
    reconcile_roots(writer, f, state, roots, None, unrecorded, on_dir)
}

/// The full pass limited to `folder`, a catalogued folder in scope: what left
/// it, or left the scope, goes with its rows, as a walk of the sources would
/// drop it. The sources nested in it are walked as their own roots, since the
/// rules anchored at them may let in what the folder's walk leaves out.
pub(crate) fn reconcile_folder(
    writer: &mut IndexWriter,
    f: &Fields,
    state: &mut State,
    folder: &Path,
    on_dir: &mut dyn FnMut(&Path),
) -> Result<ReconcileOutcome> {
    let mut roots = vec![folder.to_path_buf()];
    roots.extend(
        crate::settings::available_sources()
            .into_iter()
            .map(|source| source.path.clone())
            .filter(|source| source != folder && source.starts_with(folder)),
    );
    reconcile_roots(
        writer,
        f,
        state,
        &roots,
        Some(folder),
        Unrecorded::MayExist,
        on_dir,
    )
}

/// One pass over `roots`: walk the disk recording each entry's `(mtime, size)`,
/// then compare that with the catalogue in path order (see
/// [`State::scan_changes_after`]) and update name documents and `state`. With
/// `within`, only the catalogue rows below that folder are compared.
/// `on_dir` gets every directory walked.
///
/// The index is committed inside the pass, before the catalogue, also for what
/// the caller had not saved yet: a catalogue that ran ahead of the index would
/// never report the difference again.
fn reconcile_roots(
    writer: &mut IndexWriter,
    f: &Fields,
    state: &mut State,
    roots: &[PathBuf],
    within: Option<&Path>,
    unrecorded: Unrecorded,
    on_dir: &mut dyn FnMut(&Path),
) -> Result<ReconcileOutcome> {
    let mut outcome = ReconcileOutcome::default();
    let scope = Scope::compile();
    state.scan_pass(|state| {
        let caller_unsaved = state.has_unsaved();
        // The comparison reads the catalogue as persisted.
        state.persist()?;
        state.begin_scan()?;
        outcome.unread = mark_walked_entries(state, &scope, roots, on_dir)?;
        // Offline removable/network sources: keep their catalogue rather than treat
        // the unmounted tree as deleted, so their files stay findable (and, later,
        // are reported as living on that device).
        let mut offline = retained_offline_roots();
        offline.retain(|root| within.is_none_or(|folder| root.starts_with(folder)));
        state.mark_seen_prefixes(&offline)?;

        // The rows below a folder sort from `<folder>/` to the first one
        // outside it.
        let mut after = Some(within.map_or_else(String::new, |folder| {
            format!("{}/", folder.to_string_lossy().trim_end_matches('/'))
        }));
        'pages: while let Some(cursor) = after {
            let (changes, next) = state.scan_changes_after(&cursor, SCAN_PAGE)?;
            after = next;
            for change in changes {
                let (ScanChange::Seen { path, .. } | ScanChange::Gone(path)) = &change;
                if within.is_some_and(|folder| !path.starts_with(folder)) {
                    break 'pages;
                }
                apply_scan_change(writer, f, state, change, unrecorded, &mut outcome)?;
                persist_state_if_needed(state)?;
            }
        }
        if caller_unsaved || outcome.index_changed {
            writer.commit().context("commit reconcile")?;
        }
        Ok(())
    })?;
    Ok(outcome)
}

/// Walk `roots` and mark every entry seen with its `(mtime, size)`; whether a
/// folder could not be read for a reason other than permission.
///
/// What a folder the walk cannot read held stays marked seen: an unreadable
/// folder is no evidence that its files are gone.
fn mark_walked_entries(
    state: &mut State,
    scope: &Scope,
    roots: &[PathBuf],
    on_dir: &mut dyn FnMut(&Path),
) -> Result<bool> {
    let mut unread = false;
    for root in roots {
        on_dir(root);
        for entry in walker(root, scope) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    if let Some((folder, kind)) = unread_folder(&error)
                        && kind != NotFound
                    {
                        state.mark_seen_prefixes(&[folder.to_path_buf()])?;
                        unread |= kind != PermissionDenied;
                    }
                    continue;
                }
            };
            if entry.depth() == 0 {
                continue;
            }
            let path = entry.path();
            // Not marked seen, so a row an older version kept under a
            // lossy key goes as Gone.
            if path.to_str().is_none() {
                continue;
            }
            if entry.file_type().is_some_and(|t| t.is_dir()) {
                on_dir(path);
            }
            let md = match entry.metadata() {
                Ok(md) => md,
                Err(error) => {
                    let kind = error.io_error().map(std::io::Error::kind);
                    // Gone between the listing and the lookup: it goes as Gone.
                    if kind == Some(NotFound) {
                        continue;
                    }
                    // A failed lookup is no evidence the file is gone.
                    state.mark_seen(path, None)?;
                    unread |= kind != Some(PermissionDenied);
                    continue;
                }
            };
            state.mark_seen(path, Some(catalogue::meta_pair(&md)))?;
        }
    }
    Ok(unread)
}

/// The path a walk could not read and why; `None` for an error that is not a
/// failed read, such as an ignore file that does not parse.
fn unread_folder(error: &ignore::Error) -> Option<(&Path, std::io::ErrorKind)> {
    match error {
        ignore::Error::WithPath { path, err } => Some((path, err.io_error()?.kind())),
        ignore::Error::WithDepth { err, .. } => unread_folder(err),
        _ => None,
    }
}

/// Bring the name index and `state` in line with one difference the scan found.
fn apply_scan_change(
    writer: &IndexWriter,
    f: &Fields,
    state: &mut State,
    change: ScanChange,
    unrecorded: Unrecorded,
    outcome: &mut ReconcileOutcome,
) -> Result<()> {
    match change {
        ScanChange::Seen {
            path,
            mtime,
            size,
            recorded,
        } => {
            if name_doc_stale(recorded, mtime) {
                // A new path, or one changed on another day: (re)index
                // its name. Otherwise only content work is scheduled.
                // The walk kept no metadata; only changed paths get here.
                let md = std::fs::symlink_metadata(&path).ok();
                if recorded.is_some() || unrecorded == Unrecorded::MayExist {
                    delete_path(writer, f, &path);
                }
                add_name_only(writer, f, &path, md.as_ref())?;
                outcome.index_changed = true;
            }
            state.set(&path, mtime, size);
            outcome.state_changed = true;
            let (do_content, do_metadata) = crate::settings::policy_for(&path);
            if (do_content && crate::extract::is_content_path(&path))
                || (do_metadata && crate::meta::is_meta_candidate(&path))
            {
                outcome.content_candidates = outcome.content_candidates.saturating_add(1);
            }
        }
        ScanChange::Gone(path) => {
            delete_path(writer, f, &path);
            state.remove(&path);
            outcome.removed();
        }
    }
    Ok(())
}

pub(crate) fn retained_offline_roots() -> Vec<PathBuf> {
    crate::settings::sources()
        .all()
        .iter()
        .filter(|s| s.retained_when_unavailable() && !crate::settings::is_available(s))
        .map(|s| s.path.clone())
        .collect()
}

fn persist_state_if_needed(state: &mut State) -> Result<()> {
    if state.pending_len() >= STATE_FLUSH_ROWS {
        state.persist()?;
    }
    Ok(())
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests {
    use super::*;
    use crate::index::{fields, open_or_create};
    use crate::test_env::{EnvVarGuard, env_lock, scratch_dir};

    fn name_hits(index: &tantivy::Index, query: &str) -> usize {
        let filter = big_indexd_client::Filter::default();
        crate::query::search(&index.reader().unwrap(), query, &filter, 10)
            .unwrap()
            .len()
    }

    #[test]
    fn subtree_indexes_visible_skips_hidden() {
        let base = scratch_dir("lsearch-scan");
        let tree = base.join("tree");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::write(tree.join("visible_file.txt"), b"bodyonlyneedle").unwrap();
        std::fs::write(tree.join(".hidden_file"), b"x").unwrap();
        std::fs::write(tree.join("sub/nested.md"), b"x").unwrap();

        let index = open_or_create(&base.join("idx")).unwrap();
        let content_index =
            crate::index::open_content_or_create(&base.join("content-idx")).unwrap();
        let f = fields(&index).unwrap();
        let mut writer = index.writer(15_000_000).unwrap();
        // The production walk, not a parallel one: `reconcile_subtree_inline` is
        // what the watcher calls when a directory appears.
        let mut state =
            State::empty(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
        let mut dirs = Vec::new();
        let _ = reconcile_subtree_inline(
            &writer,
            &f,
            &mut state,
            &Scope::compile(),
            &tree,
            &mut |dir| dirs.push(dir.to_path_buf()),
        )
        .unwrap();
        writer.commit().unwrap();

        assert!(dirs.iter().any(|d| d.ends_with("sub")));
        assert_eq!(name_hits(&index, "nested"), 1);
        assert_eq!(name_hits(&index, "visible"), 1);
        assert!(
            crate::query::search_content(&content_index.reader().unwrap(), "bodyonlyneedle", 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(name_hits(&index, "hidden"), 0);

        // delete_path drops the document.
        delete_path(&writer, &f, &tree.join("sub/nested.md"));
        writer.commit().unwrap();
        assert_eq!(name_hits(&index, "nested"), 0);
    }

    /// Guards: persisted data: a pass that finds nothing of its own still
    /// commits the name document behind a catalogue row it saves.
    #[test]
    fn pass_commits_callers_names() {
        let base = scratch_dir("lsearch-scan-caller");
        let tree = base.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        let elsewhere = base.join("elsewhere.md");
        std::fs::write(&elsewhere, b"x").unwrap();
        let index = open_or_create(&base.join("idx")).unwrap();
        let f = fields(&index).unwrap();
        let mut writer = index.writer(15_000_000).unwrap();
        let mut state =
            State::empty(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
        upsert_path(&writer, &f, &elsewhere, None).unwrap();
        state.set(&elsewhere, 1, 1);

        let outcome = reconcile_folder(&mut writer, &f, &mut state, &tree, &mut |_| {}).unwrap();
        assert!(!outcome.any());
        drop(writer); // what a stop before the caller's own commit leaves
        assert_eq!(name_hits(&index, "elsewhere"), 1);
    }

    /// Guards: recovery: a stop between the index commit and the catalogue's
    /// leaves documents without rows, which the next walk writes again.
    #[test]
    fn walk_replaces_unrecorded_documents() {
        let base = scratch_dir("lsearch-scan-unrecorded");
        let tree = base.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("report.md"), b"x").unwrap();
        let index = open_or_create(&base.join("idx")).unwrap();
        for database in ["first.sqlite", "second.sqlite"] {
            let mut writer = index.writer(15_000_000).unwrap();
            let mut state =
                State::empty(&base.join(database), crate::catalogue::NAME_NAMESPACE).unwrap();
            sync(&mut writer, std::slice::from_ref(&tree), &mut state).unwrap();
            let names = crate::index::document_count(&index.reader().unwrap());
            assert_eq!(names, 1, "{database}");
        }
    }

    /// Guards: persisted data: a rebuild clears what its writer had pending.
    #[test]
    fn clear_covers_uncommitted_documents() {
        let base = scratch_dir("lsearch-scan-clear");
        let index = open_or_create(&base.join("idx")).unwrap();
        let f = fields(&index).unwrap();
        let mut writer = index.writer(15_000_000).unwrap();
        upsert_path(&writer, &f, Path::new("/committed.md"), None).unwrap();
        writer.commit().unwrap();
        upsert_path(&writer, &f, Path::new("/pending.md"), None).unwrap();
        crate::index::delete_all_except(&writer, f.path, &[]).unwrap();
        upsert_path(&writer, &f, Path::new("/after.md"), None).unwrap();
        writer.commit().unwrap();
        assert_eq!(name_hits(&index, "committed"), 0);
        assert_eq!(name_hits(&index, "pending"), 0);
        assert_eq!(name_hits(&index, "after"), 1);
    }

    #[test]
    fn reconcile_subtree_skips_unchanged_children() {
        let base = scratch_dir("lsearch-scan-reconcile");
        let tree = base.join("tree");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::write(tree.join("sub/nested.md"), b"x").unwrap();

        let index = open_or_create(&base.join("idx")).unwrap();
        let f = fields(&index).unwrap();
        let mut state =
            State::empty(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
        let mut writer = index.writer(15_000_000).unwrap();

        let outcome = reconcile_subtree_inline(
            &writer,
            &f,
            &mut state,
            &Scope::compile(),
            &tree,
            &mut |_| {},
        )
        .unwrap();
        assert!(outcome.index_changed && outcome.state_changed);
        writer.commit().unwrap();
        drop(writer);
        state.persist().unwrap();
        assert_eq!(crate::index::document_count(&index.reader().unwrap()), 2);

        let mut writer = index.writer(15_000_000).unwrap();
        let outcome = reconcile_subtree_inline(
            &writer,
            &f,
            &mut state,
            &Scope::compile(),
            &tree,
            &mut |_| {},
        )
        .unwrap();
        assert!(!outcome.any());
        writer.commit().unwrap();
        drop(writer);
        assert_eq!(crate::index::document_count(&index.reader().unwrap()), 2);
    }

    #[test]
    fn ignored_parent_and_worktree_exclude() {
        let base = scratch_dir("lsearch-scan-git-layouts");
        // A rule below an ignored folder brings nothing back (gitignore(5)).
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join(".git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        std::fs::create_dir_all(repo.join("cache")).unwrap();
        std::fs::write(repo.join(".gitignore"), "cache/\n").unwrap();
        std::fs::write(repo.join("cache/.gitignore"), "!report.txt\n").unwrap();
        // A linked worktree reads the exclude file of the repository it shares.
        std::fs::write(repo.join(".git/info/exclude"), "*.secret\n").unwrap();
        std::fs::write(repo.join(".git/worktrees/wt/commondir"), "../..\n").unwrap();
        let worktree = base.join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let git_dir = repo.join(".git/worktrees/wt");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();

        let report = repo_ignored(&repo.join("cache/report.txt"), false);
        let secret = repo_ignored(&worktree.join("notes.secret"), false);
        let plain = repo_ignored(&worktree.join("notes.txt"), false);
        let _ = std::fs::remove_dir_all(&base);
        assert!(report, "a file in an ignored folder came back");
        assert!(secret, "the worktree skipped the shared exclude file");
        assert!(!plain);
    }

    /// An unpacked archive can hold both files; a plain open of the FIFO waits
    /// for a writer.
    #[test]
    fn fifo_commondir_passed_over() {
        let base = scratch_dir("lsearch-scan-fifo-commondir");
        std::fs::create_dir_all(base.join("g")).unwrap();
        std::fs::write(base.join(".git"), "gitdir: g\n").unwrap();
        crate::test_env::make_fifo(&base.join("g/commondir"));
        let (answer, answered) = std::sync::mpsc::channel();
        let file = base.join("notes.txt");
        std::thread::spawn(move || answer.send(repo_ignored(&file, false)));
        assert_eq!(
            answered.recv_timeout(std::time::Duration::from_secs(20)),
            Ok(false)
        );
    }

    /// Git matches bytes, so a line in another encoding leaves the others in
    /// force.
    #[test]
    fn ignore_file_bytes_and_size_bounded() {
        let base = scratch_dir("lsearch-scan-ignore-bytes");
        std::fs::create_dir(base.join(".git")).unwrap();
        std::fs::write(base.join(".gitignore"), b"# n\xe3o\n*.key\r\n").unwrap();
        assert!(repo_ignored(&base.join("a.key"), false));

        // The rules before the limit apply; the line it cuts does not.
        let mut long = b"*.key\n".to_vec();
        long.extend(b"#\n".repeat(128 * 1024 - 4));
        long.extend(b"*.txt\n");
        std::fs::write(base.join(".gitignore"), long).unwrap();
        assert!(repo_ignored(&base.join("a.key"), false));
        assert!(!repo_ignored(&base.join("a.t"), false));
        assert!(!repo_ignored(&base.join("a.txt"), false));
        // The limit is for the whole path: a folder below adds nothing to it.
        std::fs::create_dir(base.join("sub")).unwrap();
        std::fs::write(base.join("sub/.gitignore"), "*.txt\n").unwrap();
        assert!(!repo_ignored(&base.join("sub/a.txt"), false));
        // Nor does another file of the same folder.
        std::fs::create_dir(base.join(".git/info")).unwrap();
        std::fs::write(base.join(".git/info/exclude"), "*.log\n").unwrap();
        assert!(!repo_ignored(&base.join("a.log"), false));
        // A clone inside owes nothing to the rules it does not follow.
        std::fs::create_dir_all(base.join("clone/.git")).unwrap();
        std::fs::write(base.join("clone/.gitignore"), "*.txt\n").unwrap();
        assert!(repo_ignored(&base.join("clone/a.txt"), false));
        std::fs::write(base.join(".gitignore"), "*.key\n").unwrap();
        assert!(repo_ignored(&base.join("sub/a.txt"), false));
    }

    /// Guards: privacy: what an ignore file leaves out stays out while another
    /// process holds a write lease on it.
    #[test]
    fn leased_gitignore_waited_for() {
        let base = scratch_dir("lsearch-scan-leased-gitignore");
        std::fs::create_dir(base.join(".git")).unwrap();
        let rules = base.join(".gitignore");
        std::fs::write(&rules, "*.key\n").unwrap();
        let mut holder = crate::test_env::hold_write_lease(&rules);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            holder.kill().unwrap();
            holder.wait().unwrap();
        });
        assert!(repo_ignored(&base.join("a.key"), false));
        release.join().unwrap();
    }

    /// gitignore(5): git does not follow a link when it reads a `.gitignore`.
    #[test]
    fn linked_gitignore_left_unread() {
        let base = scratch_dir("lsearch-scan-linked-gitignore");
        std::fs::create_dir_all(base.join(".git")).unwrap();
        std::fs::write(base.join("rules"), "\u{feff}*.txt\n*.md\n").unwrap();
        std::os::unix::fs::symlink("rules", base.join(".gitignore")).unwrap();
        assert!(!repo_ignored(&base.join("notes.txt"), false));
        std::fs::remove_file(base.join(".gitignore")).unwrap();
        std::fs::rename(base.join("rules"), base.join(".gitignore")).unwrap();
        // A byte order mark is no part of the first rule.
        assert!(repo_ignored(&base.join("notes.txt"), false));
        assert!(repo_ignored(&base.join("notes.md"), false));
    }

    /// A Jujutsu repository with no `.git` is a work tree, as the `ignore`
    /// crate's walker treats it.
    #[test]
    fn jj_repository_reads_its_gitignore() {
        let base = scratch_dir("lsearch-scan-jj");
        let repo = base.join("jjrepo");
        std::fs::create_dir_all(repo.join(".jj")).unwrap();
        std::fs::create_dir_all(repo.join("generated")).unwrap();
        std::fs::write(repo.join(".gitignore"), "generated/\n").unwrap();
        std::fs::write(repo.join("generated/out.txt"), b"x").unwrap();
        std::fs::write(repo.join("kept.txt"), b"x").unwrap();

        let generated = repo_ignored(&repo.join("generated"), true);
        let inside = repo_ignored(&repo.join("generated/out.txt"), false);
        let kept = repo_ignored(&repo.join("kept.txt"), false);
        let _ = std::fs::remove_dir_all(&base);
        assert!(
            generated && inside,
            "the jj repository's .gitignore was skipped"
        );
        assert!(!kept);
    }

    #[test]
    fn repo_ignored_directory_is_skipped() {
        let base = scratch_dir("lsearch-scan-repo-ignore");
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("fuzz/corpus/archive_index")).unwrap();
        std::fs::create_dir_all(repo.join("fuzz/seeds")).unwrap();
        std::fs::write(repo.join("fuzz/.gitignore"), "corpus/\n!keep\n").unwrap();
        std::fs::write(repo.join("fuzz/corpus/archive_index/0a1b2c"), b"x").unwrap();
        std::fs::write(repo.join("fuzz/seeds/seed"), b"x").unwrap();
        // The same rules outside a repository do not apply.
        std::fs::create_dir_all(base.join("plain/corpus")).unwrap();
        std::fs::write(base.join("plain/.gitignore"), "corpus/\n").unwrap();

        assert!(repo_ignored(&repo.join("fuzz/corpus"), true));
        assert!(repo_ignored(
            &repo.join("fuzz/corpus/archive_index/0a1b2c"),
            false
        ));
        assert!(!repo_ignored(&repo.join("fuzz/seeds/seed"), false));
        assert!(!repo_ignored(&repo.join("fuzz/keep"), false));
        assert!(!repo_ignored(&base.join("plain/corpus"), true));

        let index = open_or_create(&base.join("idx")).unwrap();
        let f = fields(&index).unwrap();
        let mut state =
            State::empty(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
        let mut writer = index.writer(15_000_000).unwrap();
        let mut dirs = Vec::new();
        let outcome = reconcile_subtree_inline(
            &writer,
            &f,
            &mut state,
            &Scope::compile(),
            &repo.join("fuzz/corpus"),
            &mut |dir| dirs.push(dir.to_path_buf()),
        )
        .unwrap();
        assert!(dirs.is_empty() && !outcome.any());
        writer.commit().unwrap();
        assert_eq!(crate::index::document_count(&index.reader().unwrap()), 0);
    }

    #[test]
    fn metadata_change_skips_name_rewrite() {
        let base = scratch_dir("lsearch-scan-metaonly");
        let tree = base.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        let file = tree.join("nota.md");
        std::fs::write(&file, b"conteudo original").unwrap();

        let index = open_or_create(&base.join("idx")).unwrap();
        let f = fields(&index).unwrap();
        let mut state =
            State::empty(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
        let writer = index.writer(15_000_000).unwrap();
        let first = reconcile_subtree_inline(
            &writer,
            &f,
            &mut state,
            &Scope::compile(),
            &tree,
            &mut |_| {},
        )
        .unwrap();
        assert!(first.index_changed);

        // Grow the file: same path/name, new mtime+size. The name doc is
        // unchanged, so only content/state work may be scheduled.
        std::fs::write(&file, b"conteudo original mais uma linha nova").unwrap();
        let second = reconcile_subtree_inline(
            &writer,
            &f,
            &mut state,
            &Scope::compile(),
            &tree,
            &mut |_| {},
        )
        .unwrap();
        assert!(
            !second.index_changed,
            "metadata-only change must not rewrite the name index"
        );
        assert!(second.state_changed, "content work must still be scheduled");
    }

    /// The `ignore` walker exempts its own root, so a `target/` created after
    /// startup would be walked whole and watched. The subtree walk must refuse
    /// the root itself.
    #[test]
    fn subtree_walk_refuses_an_excluded_root() {
        let base = scratch_dir("lsearch-scope");
        let tree = base.join("proj");
        std::fs::create_dir_all(tree.join("target/debug")).unwrap();
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::write(tree.join("target/debug/build.o"), b"artifact").unwrap();
        std::fs::write(tree.join("src/main.rs"), b"code").unwrap();

        // The built-in rules, read from an explicit file: this test must not
        // touch XDG_*, which other tests share through a lock it cannot see.
        let rules = base.join("effective.ignore");
        std::fs::write(&rules, scope::DEFAULT_IGNORE).unwrap();
        let scope = Scope::from_rules(&rules);

        assert!(scope.excluded(&tree.join("target"), true), "the dir itself");
        assert!(
            scope.excluded(&tree.join("target/debug/build.o"), false),
            "a file inside it, named alone by an inotify event"
        );
        assert!(!scope.excluded(&tree.join("src/main.rs"), false));

        let index = open_or_create(&base.join("idx")).unwrap();
        let f = fields(&index).unwrap();
        let mut state =
            State::empty(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
        let writer = index.writer(15_000_000).unwrap();

        let mut dirs = Vec::new();
        let outcome = reconcile_subtree_inline(
            &writer,
            &f,
            &mut state,
            &scope,
            &tree.join("target"),
            &mut |dir| dirs.push(dir.to_path_buf()),
        )
        .unwrap();
        assert!(dirs.is_empty(), "no watch targets inside an excluded tree");
        assert!(!outcome.any(), "nothing indexed from an excluded tree");

        // The sibling that is in scope must still be walked normally.
        let in_scope = reconcile_subtree_inline(
            &writer,
            &f,
            &mut state,
            &scope,
            &tree.join("src"),
            &mut |_| {},
        )
        .unwrap();
        assert!(in_scope.index_changed);
    }

    #[test]
    fn user_ignore_seed_keeps_edits() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("lsearch-ignore");
        let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.to_str().unwrap());

        let path = crate::config::user_ignore();
        assert!(!path.exists());
        seed_user_ignore();
        assert!(path.exists(), "template seeded on first run");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("gitignore syntax"),
            "template is documented"
        );

        // A second run must not clobber the user's edits.
        std::fs::write(&path, "github/\n").unwrap();
        seed_user_ignore();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "github/\n");
    }

    #[test]
    fn seeded_ignore_examples_work() {
        let _lock = env_lock();
        let base = scratch_dir("lsearch-ignore-examples");
        let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.to_str().unwrap());
        seed_user_ignore();
        let path = crate::config::user_ignore();
        let seeded = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            seeded
                .replace("# *.iso\n", "*.iso\n")
                .replace("# github/\n", "github/\n"),
        )
        .unwrap();
        let scope = Scope::from_rules(&path);
        assert!(scope.excluded(Path::new("/home/ana/debian.iso"), false));
        assert!(scope.excluded(Path::new("/home/ana/github"), true));
        assert!(!scope.excluded(Path::new("/home/ana/notes.txt"), false));
    }

    #[test]
    fn default_ignore_prunes_build_dirs() {
        let _lock = env_lock();
        let base = scratch_dir("lsearch-default-ignore");
        let home = base.join("home");
        let config = base.join("config");
        let xdg_storage_home = base.join("data");
        std::fs::create_dir_all(home.join("project/node_modules/pkg")).unwrap();
        std::fs::create_dir_all(home.join("project/app/build/generated")).unwrap();
        std::fs::create_dir_all(home.join("project/docs")).unwrap();
        std::fs::write(home.join("project/node_modules/pkg/index.js"), "ignored").unwrap();
        std::fs::write(home.join("project/app/build/generated/out.txt"), "ignored").unwrap();
        std::fs::write(home.join("project/docs/readme.md"), "visible").unwrap();

        let _env = [
            EnvVarGuard::set("XDG_CONFIG_HOME", config.to_str().unwrap()),
            EnvVarGuard::set("XDG_DATA_HOME", xdg_storage_home.to_str().unwrap()),
        ];
        write_effective_ignore().unwrap();
        let paths: Vec<String> = visible_dirs(&home)
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();

        assert!(paths.iter().any(|path| path.ends_with("/project/docs")));
        assert!(
            !paths.iter().any(|path| path.contains("node_modules")),
            "node_modules should be pruned: {paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.contains("/build/")),
            "build directories should be pruned: {paths:?}"
        );

        // One `!` line of the user's brings a folder back with what it holds, a
        // byte that is not UTF-8 spoils only its own line, and a byte order mark
        // is no part of the first one.
        std::fs::create_dir_all(home.join("Private/diary")).unwrap();
        let user = crate::config::user_ignore();
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::write(
            &user,
            b"\xEF\xBB\xBFPrivate/\n# n\xe3o indexar\n!node_modules/\n",
        )
        .unwrap();
        write_effective_ignore().unwrap();
        let paths = visible_dirs(&home);
        assert!(paths.contains(&home.join("project/node_modules/pkg")));
        assert!(!paths.contains(&home.join("Private")), "{paths:?}");
        assert!(
            !paths.contains(&home.join("project/app/build")),
            "{paths:?}"
        );

        // Rules that cannot be read are an error, never an empty list.
        std::fs::remove_file(&user).unwrap();
        std::fs::create_dir(&user).unwrap();
        assert!(write_effective_ignore().is_err());
        std::fs::remove_dir(&user).unwrap();
        std::os::unix::fs::symlink("/nonexistent/ignore", &user).unwrap();
        assert!(write_effective_ignore().is_err());
    }

    /// Guards: performance: makepkg's sources and staged package stay out of
    /// the index, a `src/` with no `PKGBUILD` or no `pkg/` beside it stays in,
    /// and `!src/` in the personal rules brings one back.
    #[test]
    fn makepkg_build_dirs_left_out() {
        let _lock = env_lock();
        let base = scratch_dir("lsearch-makepkg");
        let home = base.join("home");
        let config = base.join("config");
        for dir in [
            "kernel/src/linux",
            "kernel/pkg/linux",
            "code/src",
            "code/pkg",
            "tool/src",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        std::fs::write(home.join("kernel/PKGBUILD"), "pkgname=linux\n").unwrap();
        // A project with its own code in src/ and a PKGBUILD, never built here.
        std::fs::write(home.join("tool/PKGBUILD"), "pkgname=tool\n").unwrap();
        let _env = [
            EnvVarGuard::set("XDG_CONFIG_HOME", config.to_str().unwrap()),
            EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap()),
        ];
        let walked = || -> Vec<PathBuf> {
            write_effective_ignore().unwrap();
            visible_dirs(&home).into_iter().collect()
        };

        let dirs = walked();
        for gone in ["kernel/src", "kernel/src/linux", "kernel/pkg"] {
            assert!(!dirs.contains(&home.join(gone)), "{gone} walked: {dirs:?}");
        }
        for kept in ["kernel", "code/src", "code/pkg", "tool/src"] {
            assert!(dirs.contains(&home.join(kept)), "{kept} left out: {dirs:?}");
        }
        assert!(Scope::compile().walk_skips(&home.join("kernel/pkg"), true));

        std::fs::create_dir_all(config.join("big-search")).unwrap();
        std::fs::write(crate::config::user_ignore(), "!src/\n").unwrap();
        let dirs = walked();
        assert!(dirs.contains(&home.join("kernel/src/linux")), "{dirs:?}");
        assert!(!dirs.contains(&home.join("kernel/pkg")), "{dirs:?}");
    }
}
