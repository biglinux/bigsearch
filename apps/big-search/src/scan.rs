//! Walks the sources and brings the name index and the catalogue in line with
//! what is on disk, for whole sources or for one folder. `scope` decides what is
//! left out. File contents are read later, by `watch::content_backfill`.
use crate::catalogue::{self, ScanChange, State};
use crate::index::Fields;
use anyhow::{Context, Result};
use ignore::WalkBuilder;
use std::io::ErrorKind::{NotFound, PermissionDenied};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use tantivy::{IndexWriter, TantivyDocument, Term};

mod scope;
pub(crate) use scope::is_hidden;
pub(crate) use scope::repo_ignored;
pub(crate) use scope::work_tree_root;
pub use scope::{Scope, seed_user_ignore, write_effective_ignore};

const STATE_FLUSH_ROWS: usize = 2048;
/// Rows compared per page, so a catalogue of millions takes bounded memory.
const SCAN_PAGE: usize = 2048;

/// Walk what `scope` keeps below `root`, with the walker's own filters off, since
/// the watcher asks `scope` the same questions. Links are never followed.
fn walker(root: &Path, scope: &Scope) -> ignore::Walk {
    // Never contended: it meets the `Sync` bound of `filter_entry`.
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

/// Add the name document of `path`; an earlier one stays.
pub(crate) fn add_name_only(
    writer: &IndexWriter,
    f: &Fields,
    path: &Path,
    metadata: Option<&std::fs::Metadata>,
) -> Result<()> {
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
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
        document.add_text(f.name, crate::analysis::name_text(name));
        document.add_text(f.stem, crate::analysis::stem_key(name));
        document.add_text(f.source, crate::sources::name_of(path));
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

/// Days since 1970, in UTC.
pub(crate) fn mtime_day(mtime_secs: i64) -> u64 {
    u64::try_from(mtime_secs.div_euclid(86_400)).unwrap_or(0)
}

/// Whether the name document of a path needs writing: the path is new, or it
/// changed on another day than the one recorded. The document keeps only the day,
/// so a second save that day costs the name index nothing.
pub(crate) fn name_doc_stale(recorded: Option<(i64, u64)>, mtime: i64) -> bool {
    recorded.is_none_or(|(old, _)| mtime_day(old) != mtime_day(mtime))
}

pub(crate) fn delete_path(writer: &IndexWriter, f: &Fields, path: &Path) {
    writer.delete_term(path_term(f.path, path));
}

/// Drop the documents of `path` and of all it holds: each carries a `dir` term
/// for every folder above it.
pub(crate) fn delete_tree(writer: &IndexWriter, f: &Fields, path: &Path) {
    delete_path(writer, f, path);
    writer.delete_term(Term::from_field_text(f.dir, &path.to_string_lossy()));
}

/// Replace the name document of `path`. Its content is left to the backfill, so a
/// burst of events never waits for large files to be read.
pub(crate) fn upsert_path(
    writer: &IndexWriter,
    f: &Fields,
    path: &Path,
    metadata: Option<&std::fs::Metadata>,
) -> Result<()> {
    delete_path(writer, f, path);
    add_name_only(writer, f, path, metadata)
}

/// The term that keys a document, in either index.
#[must_use]
pub(crate) fn path_term(field: tantivy::schema::Field, path: &Path) -> Term {
    Term::from_field_text(field, &path.to_string_lossy())
}

/// Whether the index may hold a document the catalogue has no row for, as a stop
/// between their two commits leaves it. A cleared index is `Absent`: the writer
/// keeps over 1 KB for each delete until it commits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unrecorded {
    MayExist,
    Absent,
}

/// What a pass changed. A file saved again the same day changes only the
/// catalogue, which spares the name index a commit.
#[derive(Clone, Copy, Default)]
pub(crate) struct ReconcileOutcome {
    pub index_changed: bool,
    pub state_changed: bool,
    /// A folder could not be read for a reason other than permission, so what
    /// changed in it was missed.
    pub unread: bool,
}

impl ReconcileOutcome {
    pub fn removed(&mut self) {
        self.index_changed = true;
        self.state_changed = true;
    }

    pub fn any(self) -> bool {
        self.index_changed || self.state_changed
    }

    pub(crate) fn absorb(&mut self, other: ReconcileOutcome) {
        self.index_changed |= other.index_changed;
        self.state_changed |= other.state_changed;
        self.unread |= other.unread;
    }
}

pub struct SyncOutcome {
    /// Every folder walked, to be watched.
    pub visible_dirs: Vec<PathBuf>,
    /// As [`ReconcileOutcome::unread`]; the rows of that folder were kept.
    pub unread: bool,
}

/// Index what is new or changed below the folder `root`, without looking for what
/// is gone.
///
/// `on_dir` gets each folder before its entries are read, so a watch placed there
/// misses nothing created later.
pub(crate) fn reconcile_subtree_inline(
    writer: &IndexWriter,
    f: &Fields,
    state: &mut State,
    scope: &Scope,
    root: &Path,
    on_dir: &mut dyn FnMut(&Path),
) -> Result<ReconcileOutcome> {
    let mut outcome = ReconcileOutcome::default();
    // The walker never asks about its own root: a new `target/` would be indexed
    // whole.
    let skipped = if state.contains(root)? {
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
        // The catalogue keys paths as text, and a lossy key opens nothing.
        if path.to_str().is_none() {
            continue;
        }
        let Ok(md) = entry.metadata() else { continue };
        let (mtime, size) = catalogue::meta_pair(&md);
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            on_dir(path);
        }
        let recorded = state.recorded(path)?;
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

/// Every folder a walk of `root` reaches, `root` included.
pub fn visible_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for entry in walker(root, &Scope::compile()).flatten() {
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            dirs.push(entry.path().to_path_buf());
        }
    }
    dirs
}

/// Walk `roots`, bring the name index and `state` in line with the disk, and save
/// both.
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
        visible_dirs,
        unread: outcome.unread,
    })
}

/// Walk `roots` with the index and catalogue the watcher holds open. `on_dir` gets
/// every folder walked: one created while events were lost has no watch yet.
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

/// The same pass for `folder` alone, a catalogued folder in scope. The sources
/// inside it are walked as roots of their own: the rules anchored at them may let
/// in what the walk of the folder leaves out.
pub(crate) fn reconcile_folder(
    writer: &mut IndexWriter,
    f: &Fields,
    state: &mut State,
    folder: &Path,
    on_dir: &mut dyn FnMut(&Path),
) -> Result<ReconcileOutcome> {
    let mut roots = vec![folder.to_path_buf()];
    roots.extend(
        crate::sources::available()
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

/// Walk `roots`, then compare what was seen with the catalogue, page by page in
/// path order, and only below `within` when given.
///
/// The index is committed inside the pass, before the catalogue, with what the
/// caller had pending: a catalogue ahead of the index would never report the
/// difference again.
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
        // The comparison reads the saved rows.
        state.persist()?;
        state.begin_scan()?;
        outcome.unread = mark_walked_entries(state, &scope, roots, on_dir)?;
        // An unplugged disk or share keeps its rows, so its files are still found.
        let mut offline = retained_offline_roots();
        offline.retain(|root| within.is_none_or(|folder| root.starts_with(folder)));
        state.mark_seen_prefixes(&offline)?;

        // The rows below a folder sort from `<folder>/` to the first one outside it.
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

/// Mark every entry of `roots` seen with its `(mtime, size)`, and return whether a
/// folder could not be read for a reason other than permission. What an unreadable
/// folder held counts as seen: its files may still be there.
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
            // Left unmarked, so a row saved under a lossy key is dropped.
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
                    // Deleted since it was listed: left unmarked, its row is dropped.
                    if kind == Some(NotFound) {
                        continue;
                    }
                    // A failed lookup does not show that the file is gone.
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

/// The path a walk could not read and why; `None` for an error that is no failed
/// read.
fn unread_folder(error: &ignore::Error) -> Option<(&Path, std::io::ErrorKind)> {
    match error {
        ignore::Error::WithPath { path, err } => Some((path, err.io_error()?.kind())),
        ignore::Error::WithDepth { err, .. } => unread_folder(err),
        _ => None,
    }
}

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
                // The walk kept no metadata, and only changed paths get here.
                let md = std::fs::symlink_metadata(&path).ok();
                if recorded.is_some() || unrecorded == Unrecorded::MayExist {
                    delete_path(writer, f, &path);
                }
                add_name_only(writer, f, &path, md.as_ref())?;
                outcome.index_changed = true;
            }
            state.set(&path, mtime, size);
            outcome.state_changed = true;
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
    crate::sources::configured()
        .all()
        .iter()
        .filter(|s| s.retained_when_unavailable() && !s.is_available())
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
        let mut state =
            State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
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

        delete_path(&writer, &f, &tree.join("sub/nested.md"));
        writer.commit().unwrap();
        assert_eq!(name_hits(&index, "nested"), 0);
    }

    /// The saved row would otherwise hide that its name document is missing.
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
            State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
        upsert_path(&writer, &f, &elsewhere, None).unwrap();
        state.set(&elsewhere, 1, 1);

        let outcome = reconcile_folder(&mut writer, &f, &mut state, &tree, &mut |_| {}).unwrap();
        assert!(!outcome.any());
        drop(writer); // what a stop before the caller's own commit leaves
        assert_eq!(name_hits(&index, "elsewhere"), 1);
    }

    /// The second, empty database stands for a stop between the index's commit and the
    /// catalogue's.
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
                State::open(&base.join(database), crate::catalogue::NAME_NAMESPACE).unwrap();
            sync(&mut writer, std::slice::from_ref(&tree), &mut state).unwrap();
            let names = crate::index::document_count(&index.reader().unwrap());
            assert_eq!(names, 1, "{database}");
        }
    }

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
            State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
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

    #[test]
    fn clone_inside_follows_own_rules() {
        let base = scratch_dir("lsearch-scan-nested-clone");
        std::fs::create_dir_all(base.join(".git")).unwrap();
        std::fs::create_dir_all(base.join("clone/.git")).unwrap();
        std::fs::create_dir(base.join("folder")).unwrap();
        std::fs::write(base.join(".gitignore"), "*.key\n").unwrap();
        assert!(repo_ignored(&base.join("folder/a.key"), false));
        assert!(!repo_ignored(&base.join("clone/a.key"), false));
    }

    /// An unpacked archive can hold a FIFO, and a plain open of one waits for a writer.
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

    /// Git matches bytes, so a line in another encoding leaves the others in force.
    #[test]
    fn ignore_file_bytes_and_size_bounded() {
        let base = scratch_dir("lsearch-scan-ignore-bytes");
        std::fs::create_dir(base.join(".git")).unwrap();
        std::fs::write(base.join(".gitignore"), b"# n\xe3o\n*.key\r\n").unwrap();
        assert!(repo_ignored(&base.join("a.key"), false));

        // The line the limit cuts would read `*.t`.
        let mut long = b"*.key\n".to_vec();
        long.extend(b"#\n".repeat(128 * 1024 - 4));
        long.extend(b"*.txt\n");
        std::fs::write(base.join(".gitignore"), long).unwrap();
        assert!(repo_ignored(&base.join("a.key"), false));
        assert!(!repo_ignored(&base.join("a.t"), false));
        assert!(!repo_ignored(&base.join("a.txt"), false));
        // The folders above and the other files of a folder share the limit.
        std::fs::create_dir(base.join("sub")).unwrap();
        std::fs::write(base.join("sub/.gitignore"), "*.txt\n").unwrap();
        assert!(!repo_ignored(&base.join("sub/a.txt"), false));
        std::fs::create_dir(base.join(".git/info")).unwrap();
        std::fs::write(base.join(".git/info/exclude"), "*.log\n").unwrap();
        assert!(!repo_ignored(&base.join("a.log"), false));
        // A clone inside has a limit of its own.
        std::fs::create_dir_all(base.join("clone/.git")).unwrap();
        std::fs::write(base.join("clone/.gitignore"), "*.txt\n").unwrap();
        assert!(repo_ignored(&base.join("clone/a.txt"), false));
        std::fs::write(base.join(".gitignore"), "*.key\n").unwrap();
        assert!(repo_ignored(&base.join("sub/a.txt"), false));
    }

    /// Taken as absent, the file would let in what it leaves out.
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

    /// The `ignore` crate's walker gives a Jujutsu repository the same rules.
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
        // Git reads no `.gitignore` outside a work tree.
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
            State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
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
            State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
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

        // Another size and time on the same day.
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

    /// The walker applies no rule to its own root.
    #[test]
    fn subtree_walk_refuses_an_excluded_root() {
        let base = scratch_dir("lsearch-scope");
        let tree = base.join("proj");
        std::fs::create_dir_all(tree.join("target/debug")).unwrap();
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::write(tree.join("target/debug/build.o"), b"artifact").unwrap();
        std::fs::write(tree.join("src/main.rs"), b"code").unwrap();

        // An explicit file: changing `XDG_*` would need the lock other tests take.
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
            State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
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

        let path = crate::paths::user_ignore();
        assert!(!path.exists());
        seed_user_ignore().unwrap();
        assert!(path.exists(), "template seeded on first run");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("gitignore syntax"),
            "template is documented"
        );

        std::fs::write(&path, "github/\n").unwrap();
        seed_user_ignore().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "github/\n");
    }

    #[test]
    fn seeded_ignore_examples_work() {
        let _lock = env_lock();
        let base = scratch_dir("lsearch-ignore-examples");
        let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.to_str().unwrap());
        seed_user_ignore().unwrap();
        let path = crate::paths::user_ignore();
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

        // A `!` line brings a folder back with what it holds, a byte that is not UTF-8
        // spoils only its own line, and a byte order mark is no part of the first one.
        std::fs::create_dir_all(home.join("Private/diary")).unwrap();
        let user = crate::paths::user_ignore();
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
        // Its own code in `src/`, and no `pkg/` since it was never built here.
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
        std::fs::write(crate::paths::user_ignore(), "!src/\n").unwrap();
        let dirs = walked();
        assert!(dirs.contains(&home.join("kernel/src/linux")), "{dirs:?}");
        assert!(!dirs.contains(&home.join("kernel/pkg")), "{dirs:?}");
    }
}
