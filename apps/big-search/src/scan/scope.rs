//! What lies outside the index: hidden paths, the built-in and personal ignore
//! rules every source shares, and the ignore files of each folder.

use crate::regular_file::{self, OnLease};
use anyhow::{Context, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::ffi::OsStr;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Built-in excludes (build artifacts, vendored deps, generated/lock files) applied
/// regardless of whether a dir is a git repo. Users extend/override these in
/// `~/.config/big-search/ignore` (gitignore syntax; `!pattern` re-includes).
/// A folder is named once, without a `**/name/**` line: nothing inside a folder
/// left out is ever asked about, and a `!name/` line of the user's then brings
/// back what it holds too.
pub(super) const DEFAULT_IGNORE: &str = "\
# big-search default ignores: edit ~/.config/big-search/ignore to customize.
# Also left out: the src/ and pkg/ folders of a makepkg build, beside a PKGBUILD.
target/
node_modules/
dist/
build/
out/
vendor/
AppData/
ProgramData/
Program Files/
Program Files (x86)/
Windows/
$Recycle.Bin/
System Volume Information/
Recovery/
EFI/
__pycache__/
.venv/
venv/
bower_components/
.next/
.nuxt/
.svelte-kit/
.gradle/
.tox/
coverage/
*.lock
package-lock.json
yarn.lock
pnpm-lock.yaml
*.min.js
*.min.css
*.map
*.rs.html
";

/// Documented per-user ignore file, seeded once at `~/.config/big-search/ignore`
/// so the customization point is discoverable and self-explaining. Commented out
/// by default, so it adds no excludes until the user opts in.
const USER_IGNORE_TEMPLATE: &str = "\
# big-search: your personal ignore list (gitignore syntax).
#
# These patterns are added on top of the built-in ignores (build artifacts like
# target/, node_modules/, *.lock, the src/ and pkg/ folders of a makepkg build
# and all hidden dot-files are already skipped; !src/ keeps such a src/).
# Edit freely: big-search never overwrites this file, and the service applies a
# change within seconds.
#
# Syntax (same as .gitignore):
#   foo/         skip every directory named foo, anywhere
#   /foo/        skip foo only at the top of a source
#   *.bak        skip files by glob
#   !keep.bak    re-include something a previous rule excluded
#
# Excluding a directory also hides the files inside it from name
# search. Exclude only trees whose contents you never look for (caches,
# extracted container images, old build or working folders), not folders whose
# files you still want to find (your VMs, ROMs, ISOs and documents stay findable).
#
# Examples to uncomment or adapt. A rule takes its whole line, so a comment goes
# above it.
#
# Leave out disk images and cloned source repositories:
# *.iso
# github/
#
# Related settings live in config.toml, not here:
#   big-search config set metadata true        # extract media/image metadata
#   big-search config set follow-symlinks true # index top-level symlinked dirs
";

/// Seed `USER_IGNORE_TEMPLATE` at the user ignore path if nothing is there yet.
/// Called from the CLI only: the service never writes under `$XDG_CONFIG_HOME`.
///
/// # Errors
///
/// When the file cannot be written.
pub fn seed_user_ignore() -> std::io::Result<()> {
    big_search_config::seed(&crate::paths::user_ignore(), USER_IGNORE_TEMPLATE)
}

/// Whether a file or folder of this name is hidden, and so never indexed.
pub(crate) fn is_hidden(name: &OsStr) -> bool {
    name.as_bytes().starts_with(b".")
}

/// Write the effective ignore file: built-in defaults followed by the user's
/// overrides (so user lines win), and return what it wrote. Call once before
/// walking.
///
/// # Errors
///
/// Returns an error when the file or its folder cannot be written, and when
/// the user's file exists but cannot be read: the rules written before, if any,
/// stay.
pub fn write_effective_ignore() -> Result<String> {
    let path = crate::paths::effective_ignore();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut content = String::from(DEFAULT_IGNORE);
    let user = crate::paths::user_ignore();
    // ast-grep-ignore: document-open-regular (the person's own rules, not a document)
    match std::fs::read(&user) {
        Ok(rules) => {
            content.push_str("\n# --- user overrides ---\n");
            // A byte that is not UTF-8 spoils its own line, not the others.
            content.push_str(String::from_utf8_lossy(&rules).trim_prefix('\u{feff}'));
        }
        // A link whose target is away, such as a dotfiles disk, still says the
        // user has rules.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !user.is_symlink() => {}
        Err(error) => return Err(error).with_context(|| format!("read {}", user.display())),
    }
    big_search_config::write_atomically(&path, &content, None).context("write effective ignore")?;
    Ok(content)
}

/// The scope rules, compiled once: what every pass asks about a path.
///
/// One decision serves every pass: the walk asks it about each entry, with the
/// ignore files of each folder read once on the way down, and the watcher and
/// a forced reindex ask it about each folder from below the source holding a
/// path down to the path, as the walk would have come to it. A source itself is
/// always in scope, and nothing above it is tested: the walk starts there.
///
/// An entry is out of scope when its name is hidden, when the effective rules
/// leave it out, matched below the source holding it, or when the first ignore
/// file with an opinion on it ignores it: the `.ignore` files of the folders
/// above it, nearest first, then git's (`.gitignore` up to the root of the
/// work tree, its `info/exclude`, the global excludes file). The effective
/// rules come first, so no folder's file brings back what they leave out. The
/// `src` and `pkg` folders of a makepkg build are out too, unless the
/// effective rules re-include them.
#[derive(Clone)]
pub struct Scope {
    /// The effective rules, compiled at `.` and matched below the source.
    rules: Arc<Gitignore>,
}

impl Scope {
    pub fn compile() -> Self {
        Self::from_rules(&crate::paths::effective_ignore())
    }

    pub(super) fn from_rules(rules: &Path) -> Self {
        let mut builder = GitignoreBuilder::new(".");
        if rules.exists()
            && let Some(e) = builder.add(rules)
        {
            log::warn!("ignore rules unusable, scope falls back to hidden-only: {e:#}");
        }
        Self {
            rules: Arc::new(builder.build().unwrap_or_else(|_| Gitignore::empty())),
        }
    }

    /// Whether `path` is out of scope by its name and the folders' names
    /// alone: hidden or left out by the effective rules. Reads nothing from
    /// disk, so it answers for a gone path too.
    pub fn excluded(&self, path: &Path, is_dir: bool) -> bool {
        walk_down(
            path,
            is_dir,
            false,
            |files, source_len, entry, entry_is_dir| {
                self.leaves_out(files, source_len, entry, entry_is_dir)
            },
        )
    }

    /// Whether the walk from the source holding `path` leaves it out: what
    /// [`Self::excluded`] says, or an ignore file in a folder above it. Reads
    /// those files, so the watcher asks it only about paths new to the
    /// catalogue.
    pub fn walk_skips(&self, path: &Path, is_dir: bool) -> bool {
        walk_down(
            path,
            is_dir,
            true,
            |files, source_len, entry, entry_is_dir| {
                self.leaves_out(files, source_len, entry, entry_is_dir)
            },
        )
    }

    /// The decision as one walk from `root` takes it, entry by entry.
    pub(super) fn walk_filter(&self, root: &Path) -> WalkFilter {
        let nested_sources = crate::sources::configured()
            .all()
            .iter()
            .map(|source| source.path.clone())
            .filter(|source| source != root && source.starts_with(root))
            .collect();
        WalkFilter {
            scope: self.clone(),
            nested_sources,
            folders: vec![Folder {
                files: Arc::new(FolderFiles::above(root)),
                source_len: below_offset(rules_root(root)),
            }],
        }
    }

    /// Whether the walk leaves out `path`, its folders let in: `files` speak
    /// for its folder, and the path below its source starts at `source_len`.
    fn leaves_out(
        &self,
        files: &FolderFiles,
        source_len: usize,
        path: &Path,
        is_dir: bool,
    ) -> bool {
        let hidden = path.file_name().is_some_and(is_hidden);
        let ruled = self.rules.matched(below(path, source_len), is_dir);
        hidden
            || ruled.is_ignore()
            || files.ignore(path, is_dir)
            || (!ruled.is_whitelist() && files.makepkg_build_dir(path, is_dir))
    }
}

/// [`Scope`] as one walk applies it. The walk goes depth first, so the folders
/// above an entry are the last ones entered, each read once.
pub(super) struct WalkFilter {
    scope: Scope,
    /// Sources below the walk's root: the rules anchor at each one inside it.
    nested_sources: Vec<PathBuf>,
    /// The folders from the root down to the last entry's, by depth.
    folders: Vec<Folder>,
}

struct Folder {
    files: Arc<FolderFiles>,
    source_len: usize,
}

impl WalkFilter {
    /// Whether the walk keeps `path`, found `depth` folders below its root.
    pub(super) fn keeps(&mut self, path: &Path, depth: usize, is_dir: bool) -> bool {
        if depth == 0 {
            return true;
        }
        // What lies past `depth` belongs to the folders of an earlier entry.
        self.folders.truncate(depth);
        if is_dir && self.nested_sources.iter().any(|source| source == path) {
            return true;
        }
        while let Some(parent) = self.folders.last()
            && self.folders.len() < depth
            && let Some(folder) = path.ancestors().nth(depth - self.folders.len())
        {
            let files = parent
                .files
                .enter(folder)
                .map_or_else(|| Arc::clone(&parent.files), Arc::new);
            let source_len = if self.nested_sources.iter().any(|source| source == folder) {
                below_offset(folder)
            } else {
                parent.source_len
            };
            self.folders.push(Folder { files, source_len });
        }
        let Some(folder) = self.folders.last() else {
            return true;
        };
        !self
            .scope
            .leaves_out(&folder.files, folder.source_len, path, is_dir)
    }
}

/// Whether git ignores `path`, as the walk from the source holding it would
/// have read git's files on the way: the nearest `.gitignore` with an opinion,
/// up to the root of the work tree, then its `info/exclude`, then the global
/// excludes file. Nothing re-includes what lies in an ignored folder, which
/// the walk never enters.
pub fn repo_ignored(path: &Path, is_dir: bool) -> bool {
    walk_down(path, is_dir, true, |files, _, entry, entry_is_dir| {
        files.git_opinion(entry, entry_is_dir) == Some(true)
    })
}

/// Whether `leaves_out` leaves out `path` or a folder between it and the
/// source holding it, each asked with the files of the folder holding it
/// (none unless `read_files`) and where its path below the source starts.
fn walk_down(
    path: &Path,
    is_dir: bool,
    read_files: bool,
    leaves_out: impl Fn(&FolderFiles, usize, &Path, bool) -> bool,
) -> bool {
    let source = rules_root(path);
    let source_len = below_offset(source);
    // The ancestors of a path below the source that are longer than the
    // source lie below it too.
    let mut entries: Vec<&Path> = path
        .ancestors()
        .take_while(|entry| entry.as_os_str().len() > source.as_os_str().len())
        .collect();
    entries.reverse();
    let Some((&last, folders)) = entries.split_last() else {
        return false;
    };
    let mut files = if read_files {
        FolderFiles::above(source)
    } else {
        FolderFiles::default()
    };
    for &folder in folders {
        if leaves_out(&files, source_len, folder, true) {
            return true;
        }
        if read_files && let Some(entered) = files.enter(folder) {
            files = entered;
        }
    }
    leaves_out(&files, source_len, last, is_dir)
}

/// The ignore files that speak for the entries of one folder, the nearest
/// folder's first.
#[derive(Clone, Default)]
struct FolderFiles {
    dot_ignores: Vec<Arc<IgnoreFile>>,
    /// The `.gitignore` files up to the root of the work tree, then its
    /// `info/exclude`; empty outside a work tree, as git reads them.
    gitignores: Vec<Arc<IgnoreFile>>,
    /// Where a path below the work tree's root starts, for the global
    /// excludes; `None` outside a work tree.
    work_tree_len: Option<usize>,
    /// Read from disk; false for [`Scope::excluded`], which decides by names.
    on_disk: bool,
}

impl FolderFiles {
    /// The files that speak for the entries of `dir`: those of every folder
    /// from `/` down to it.
    fn above(dir: &Path) -> Self {
        let folders: Vec<&Path> = dir.ancestors().collect();
        let mut files = Self {
            on_disk: true,
            ..Self::default()
        };
        for folder in folders.into_iter().rev() {
            if let Some(entered) = files.enter(folder) {
                files = entered;
            }
        }
        files
    }

    /// The files that speak for the entries of `dir`, a folder these speak
    /// for; `None` when its own add nothing.
    fn enter(&self, dir: &Path) -> Option<Self> {
        let root = work_tree_root(dir);
        let work_tree_root = root.is_some();
        // A work tree inside another (a submodule, a nested clone) has only its
        // own git rules.
        let gitignores_above = if work_tree_root {
            &[][..]
        } else {
            &self.gitignores
        };
        let mut left = MAX_IGNORE_BYTES;
        for file in self.dot_ignores.iter().chain(gitignores_above) {
            left = left.saturating_sub(file.bytes);
        }
        let mut read = |file: &Path, flags| {
            let rules = read_ignore_file(dir, file, flags, left)?;
            left = left.saturating_sub(rules.bytes);
            Some(rules)
        };
        let dot_ignore = read(&dir.join(".ignore"), 0);
        let gitignore = if work_tree_root || self.work_tree_len.is_some() {
            // Git reads no `.gitignore` through a link.
            read(&dir.join(".gitignore"), libc::O_NOFOLLOW)
        } else {
            None
        };
        if !work_tree_root && dot_ignore.is_none() && gitignore.is_none() {
            return None;
        }
        let mut files = self.clone();
        if let Some(rules) = dot_ignore {
            files.dot_ignores.insert(0, rules);
        }
        if work_tree_root {
            files.gitignores.clear();
            if let Some(WorkTreeRoot::Git { dot_git_is_file }) = root {
                let exclude = git_common_dir(dir, dot_git_is_file).join("info/exclude");
                files.gitignores.extend(read(&exclude, 0));
            }
            files.work_tree_len = Some(below_offset(dir));
        }
        if let Some(rules) = gitignore {
            files.gitignores.insert(0, rules);
        }
        Some(files)
    }

    /// Whether the first file with an opinion on `path`, the `.ignore` files
    /// before git's, ignores it.
    fn ignore(&self, path: &Path, is_dir: bool) -> bool {
        first_opinion(&self.dot_ignores, path, is_dir)
            .or_else(|| self.git_opinion(path, is_dir))
            .unwrap_or(false)
    }

    /// Whether `path` is the `src` or `pkg` folder of a makepkg build: both
    /// beside a `PKGBUILD`, holding the extracted sources and the staged
    /// package, copies of what lies elsewhere (three kernel builds were half of
    /// one home's entries). A project keeping its own code in `src/` beside a
    /// `PKGBUILD` has no `pkg/`, and stays in.
    fn makepkg_build_dir(&self, path: &Path, is_dir: bool) -> bool {
        let sibling = match path.file_name() {
            Some(name) if name == "src" => "pkg",
            Some(name) if name == "pkg" => "src",
            _ => return false,
        };
        self.on_disk
            && is_dir
            && path.with_file_name("PKGBUILD").is_file()
            && path.with_file_name(sibling).is_dir()
    }

    /// Whether git ignores `path`, if any of its files has an opinion.
    fn git_opinion(&self, path: &Path, is_dir: bool) -> Option<bool> {
        let work_tree_len = self.work_tree_len?;
        first_opinion(&self.gitignores, path, is_dir).or_else(|| {
            let global = global_excludes().matched(below(path, work_tree_len), is_dir);
            (!global.is_none()).then(|| global.is_ignore())
        })
    }
}

fn first_opinion(files: &[Arc<IgnoreFile>], path: &Path, is_dir: bool) -> Option<bool> {
    files
        .iter()
        .map(|file| file.rules.matched(path, is_dir))
        .find(|matched| !matched.is_none())
        .map(|matched| matched.is_ignore())
}

/// Most bytes of ignore files that speak for one folder, its own and those of
/// the folders above. Compiled rules take many times the memory of their text,
/// each name is matched against all of them, and any folder scanned may hold
/// such files.
const MAX_IGNORE_BYTES: usize = 256 * 1024;

/// The rules of one ignore file and the bytes they were read from.
struct IgnoreFile {
    rules: Gitignore,
    bytes: usize,
}

/// The rules of an ignore file, opened with `flags` and matched below `dir`;
/// `None` when there is no such file or its first `limit` bytes hold no rule.
fn read_ignore_file(
    dir: &Path,
    file: &Path,
    flags: libc::c_int,
    limit: usize,
) -> Option<Arc<IgnoreFile>> {
    let mut bytes = Vec::new();
    // Taken as absent, a file another process holds would let in what it leaves out.
    let read = regular_file::open_with(file, flags, OnLease::Wait)
        .ok()?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes);
    if let Err(error) = read {
        log::warn!("{}: {error}", file.display());
    }
    if bytes.len() > limit {
        log::warn!(
            "{}: only the rules in its first {limit} bytes apply",
            file.display()
        );
        // The line the limit cuts would be another rule.
        bytes.truncate(memchr::memrchr(b'\n', &bytes).unwrap_or(0));
    }
    // A byte that is not UTF-8 spoils its own line, not the others.
    let rules = String::from_utf8_lossy(&bytes);
    let mut builder = GitignoreBuilder::new(dir);
    for line in rules.trim_prefix('\u{feff}').lines() {
        // A line that does not parse leaves the others in force.
        let _ = builder.add_line(None, line);
    }
    let rules = builder.build().ok().filter(|rules| !rules.is_empty())?;
    Some(Arc::new(IgnoreFile {
        rules,
        bytes: bytes.len(),
    }))
}

/// The global git excludes file, compiled at `.` and matched below the root of
/// each work tree, as git anchors it. Read once: like the effective rules, a
/// change applies from the next start, whose fingerprint covers this file.
fn global_excludes() -> &'static Gitignore {
    static GLOBAL: OnceLock<Gitignore> = OnceLock::new();
    GLOBAL.get_or_init(|| GitignoreBuilder::new(".").build_global().0)
}

/// What makes a folder the root of a work tree.
#[derive(Clone, Copy)]
pub(crate) enum WorkTreeRoot {
    /// A `.git` folder in an ordinary clone, a `.git` file in a linked
    /// worktree or a submodule.
    Git { dot_git_is_file: bool },
    /// A Jujutsu repository not colocated with git: its `.gitignore` files and
    /// the global excludes apply, with no exclude file.
    Jujutsu,
}

/// Whether `dir` is the root of a work tree, and of which kind.
pub(crate) fn work_tree_root(dir: &Path) -> Option<WorkTreeRoot> {
    if let Ok(dot_git) = std::fs::symlink_metadata(dir.join(".git")) {
        return Some(WorkTreeRoot::Git {
            dot_git_is_file: dot_git.is_file(),
        });
    }
    std::fs::symlink_metadata(dir.join(".jj"))
        .is_ok()
        .then_some(WorkTreeRoot::Jujutsu)
}

/// Where a work tree's repository keeps the files its worktrees share:
/// `.git` itself, or, when `.git` is a file (a linked worktree or a submodule),
/// the common folder of the git folder it names.
fn git_common_dir(work_tree: &Path, dot_git_is_file: bool) -> PathBuf {
    let dot_git = work_tree.join(".git");
    if !dot_git_is_file {
        return dot_git;
    }
    let Some(git_dir) = read_git_pointer(&dot_git).and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("gitdir:"))
            .map(|named| work_tree.join(named.trim()))
    }) else {
        return dot_git;
    };
    // A submodule's git folder holds its own files and no `commondir`.
    match read_git_pointer(&git_dir.join("commondir")) {
        Some(common) => git_dir.join(common.trim()),
        None => git_dir,
    }
}

/// Longest `.git` or `commondir` file read: one path and its `gitdir:` label.
const MAX_GIT_POINTER_BYTES: u64 = 8 * 1024;

/// The text of a file by which git names a folder. Any folder scanned may hold
/// one, and it may name any path.
fn read_git_pointer(file: &Path) -> Option<String> {
    let mut text = String::new();
    regular_file::open_with(file, 0, OnLease::Wait)
        .ok()?
        .take(MAX_GIT_POINTER_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// Where the ignore rules are anchored for `path`: the source holding it, so a
/// source inside a folder the rules name (`/home/build`, `~/out/docs`) is still
/// indexed. `/` for a path no source holds.
fn rules_root(path: &Path) -> &'static Path {
    crate::sources::configured()
        .owner(path)
        .map_or(Path::new("/"), |source| &source.path)
}

/// Where the path of an entry below `folder` starts, its separator skipped.
fn below_offset(folder: &Path) -> usize {
    let bytes = folder.as_os_str().as_bytes();
    bytes.len() + usize::from(!bytes.ends_with(b"/"))
}

/// `path` from `offset` on: below the folder [`below_offset`] measured, which
/// holds it. Slices bytes, since the walk asks this about every entry.
fn below(path: &Path, offset: usize) -> &Path {
    let bytes = path.as_os_str().as_bytes();
    Path::new(OsStr::from_bytes(bytes.get(offset..).unwrap_or(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The walk's rules anchor at each source it enters, whatever folder it
    /// read before: a sibling read deeper first leaves no level behind.
    #[test]
    fn walk_anchors_at_nested_source() {
        let base = crate::test_env::scratch_dir("lsearch-walk-anchor");
        let rules = base.join("effective.ignore");
        std::fs::write(&rules, "/Archive/\n").unwrap();
        let home = Path::new("/nonexistent/home");
        let mut filter = WalkFilter {
            scope: Scope::from_rules(&rules),
            nested_sources: vec![home.join("sync")],
            folders: vec![Folder {
                files: Arc::default(),
                source_len: below_offset(home),
            }],
        };
        // Depth-first order, as the walk reports it.
        let walk = [
            ("Archive", 1, true, false),
            ("docs", 1, true, true),
            ("docs/Archive", 2, true, true),
            ("docs/Archive/deeper.txt", 3, false, true),
            ("sync", 1, true, true),
            ("sync/Archive", 2, true, false),
            ("sync/keep.txt", 2, false, true),
            ("sync/sub", 2, true, true),
            ("sync/sub/Archive", 3, true, true),
            (".hidden", 1, false, false),
        ];
        for (entry, depth, is_dir, kept) in walk {
            assert_eq!(
                filter.keeps(&home.join(entry), depth, is_dir),
                kept,
                "{entry}"
            );
        }
    }
}
