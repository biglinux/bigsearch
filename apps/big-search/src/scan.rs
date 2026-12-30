//! Walks the sources and brings the name index and the catalogue in line with
//! what is on disk, for whole sources or for one folder. `scope` decides what is
//! left out. File contents are read later, by `watch::content_backfill`.
use crate::catalogue::{self, Found, ScanChange, State};
use crate::index::Fields;
use anyhow::{Context, Result};
use ignore::WalkBuilder;
use std::io::ErrorKind::PermissionDenied;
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
    let stat;
    let metadata = match metadata {
        Some(metadata) => Some(metadata),
        None => {
            stat = std::fs::symlink_metadata(path).ok();
            stat.as_ref()
        }
    };
    let modified = metadata.map_or(0, |m| catalogue::meta_pair(m).0);
    let mime = crate::mime::of(path, metadata);
    add_name_document(writer, f, path, modified, mime)
}

fn add_name_document(
    writer: &IndexWriter,
    f: &Fields,
    path: &Path,
    modified: i64,
    mime: Option<String>,
) -> Result<()> {
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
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
        document.add_u64(f.mtime_day, mtime_day(modified));
        if let Some(mime) = mime {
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

/// Whether the name document of a path needs writing. It keeps only the day of the
/// last change, so a second save that day costs the name index nothing.
pub(crate) fn name_doc_stale(recorded: Option<(i64, u64)>, mtime: i64) -> bool {
    recorded.is_none_or(|(old, _)| mtime_day(old) != mtime_day(mtime))
}

pub(crate) fn delete_path(writer: &IndexWriter, f: &Fields, path: &Path) {
    writer.delete_term(path_term(f.path, path));
}

/// Each document carries a `dir` term for every folder above it.
pub(crate) fn delete_tree(writer: &IndexWriter, f: &Fields, path: &Path) {
    delete_path(writer, f, path);
    writer.delete_term(Term::from_field_text(f.dir, &path.to_string_lossy()));
}

/// The content is left to the backfill, so a burst of events never waits for large
/// files to be read.
pub(crate) fn upsert_path(
    writer: &IndexWriter,
    f: &Fields,
    path: &Path,
    metadata: Option<&std::fs::Metadata>,
) -> Result<()> {
    delete_path(writer, f, path);
    add_name_only(writer, f, path, metadata)
}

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

/// A file saved again the same day changes only the catalogue, which spares the name
/// index a commit.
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
    /// A folder could not be read for a reason other than permission; its rows were kept.
    pub unread: bool,
}

/// Index what is new or changed below the folder `root`, without looking for what is
/// gone. `on_dir` gets each folder before its entries are read, so a watch placed
/// there misses nothing created later.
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
                outcome.unread |= unread_folder(&error).is_some_and(|(_, kind)| {
                    !crate::paths::is_absent(kind) && kind != PermissionDenied
                });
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
        crate::sources::configured()
            .below(folder)
            .filter(|source| source.is_available())
            .map(|source| source.path.clone()),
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

/// Walk `roots`, then compare what was seen with the catalogue, only below `within`
/// when given. The index is committed before the catalogue, with what the caller had
/// pending: a catalogue ahead of the index would never report the difference again.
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

/// Mark every entry of `roots` seen with its `(mtime, size)`, and return
/// [`ReconcileOutcome::unread`]. What an unreadable folder held counts as seen: its
/// files may still be there.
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
                        && !crate::paths::is_absent(kind)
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
                    if kind.is_some_and(crate::paths::is_absent) {
                        continue;
                    }
                    // A failed lookup does not show that the file is gone.
                    state.mark_seen(path, None)?;
                    unread |= kind != Some(PermissionDenied);
                    continue;
                }
            };
            let (mtime, size) = catalogue::meta_pair(&md);
            let is_file = md.is_file();
            state.mark_seen(
                path,
                Some(Found {
                    mtime,
                    size,
                    is_file,
                }),
            )?;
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
            is_file,
            recorded,
        } => {
            if name_doc_stale(recorded, mtime) {
                if recorded.is_some() || unrecorded == Unrecorded::MayExist {
                    delete_path(writer, f, &path);
                }
                // Most names settle the type of a file that is not empty, with no `stat`.
                if is_file
                    && size > 0
                    && let Some(mime) = crate::mime::of_name(&path, None)
                {
                    add_name_document(writer, f, &path, mtime, Some(mime))?;
                } else {
                    add_name_only(writer, f, &path, None)?;
                }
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
mod tests;
