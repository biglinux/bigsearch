//! Which files earn a version: documents by extension and size, in a source and
//! outside the scanner's exclusions; and which work tree holds one.

use std::path::Path;
use std::sync::OnceLock;

/// Largest document a version is kept for. The clone is free at any size, but
/// each superseded version of a disk image would cost its full size.
const MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;

/// The documents a version is kept for: an allow list, so a huge file with an
/// unknown extension stays out. Source code is left to git, and `json` and
/// `yaml` are mostly state that programs rewrite.
const DOCUMENT_EXTENSIONS: [&str; 13] = [
    "odt", "docx", "ods", "xlsx", "odp", "pptx", "txt", "md", "csv", "rtf", "svg", "kra", "xcf",
];

/// Parts of a name that mark a password or a key. Hidden files are already out
/// through the scanner's rules.
const NEVER_KEPT: [&str; 5] = ["senha", "password", ".kdbx", ".key", ".pem"];

/// The metadata of a document that earns a version, else why it does not. The
/// name is checked first, without reading the disk.
pub(super) fn eligible_metadata(path: &Path) -> Result<std::fs::Metadata, &'static str> {
    eligible_name(path)?;
    let metadata = std::fs::symlink_metadata(path).map_err(|_| "it cannot be read")?;
    if !metadata.is_file() {
        return Err("it is not a regular file");
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err("it is over the size versions are kept up to");
    }
    if metadata.len() == 0 {
        return Err("it is empty");
    }
    // A folder on the way may have been replaced by a link since the watcher
    // named the path: the file there is another document, whose version would
    // join this path's history.
    let folder = path.parent().ok_or("it has no folder")?;
    let real = std::fs::canonicalize(folder).map_err(|_| "its folder cannot be resolved")?;
    if real != folder {
        return Err("a folder on its path is a link");
    }
    Ok(metadata)
}

/// Whether the name alone lets `path` earn versions. It reads no disk, so
/// callers drop most of what the watcher reports before it reaches the
/// versions worker's queue.
#[must_use]
pub(crate) fn may_be_a_document(path: &Path) -> bool {
    name_refusal(path).is_none()
}

fn name_refusal(path: &Path) -> Option<&'static str> {
    // The extension first: it rejects almost every path without allocating.
    let document = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            DOCUMENT_EXTENSIONS
                .iter()
                .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        });
    if !document {
        return Some("it has no document extension");
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Some("its name is not UTF-8");
    };
    let name = name.to_ascii_lowercase();
    NEVER_KEPT
        .iter()
        .any(|marker| name.contains(marker))
        .then_some("its name marks a password or a key")
}

/// The part of eligibility that reads nothing of the document, so it also
/// answers for a path that has disappeared.
pub(super) fn eligible_name(path: &Path) -> Result<(), &'static str> {
    if let Some(refusal) = name_refusal(path) {
        return Err(refusal);
    }
    // Rows are keyed by UTF-8 text: a lossy key never exists on disk, so its
    // versions would expire.
    if path.to_str().is_none() {
        return Err("its folder's name is not UTF-8");
    }
    if scope().excluded(path, false) {
        return Err("an exclusion rule covers it");
    }
    if crate::sources::configured().owner(path).is_none() {
        return Err("it is not in a searched folder");
    }
    Ok(())
}

fn scope() -> &'static crate::scan::Scope {
    static SCOPE: OnceLock<crate::scan::Scope> = OnceLock::new();
    SCOPE.get_or_init(crate::scan::Scope::compile)
}

/// The nearest work-tree root above `path` ([`crate::scan::work_tree_root`]),
/// no higher than the source that holds `path`.
pub(super) fn work_tree(path: &Path) -> Option<&Path> {
    let top = crate::sources::configured()
        .owner(path)
        .map(|source| source.path.as_path());
    for dir in path.ancestors().skip(1) {
        if crate::scan::work_tree_root(dir).is_some() {
            return Some(dir);
        }
        if Some(dir) == top {
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_trees_and_ignores_found() {
        let root = crate::test_env::scratch_dir("bs-history-git");
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        std::fs::create_dir_all(repo.join("docs/drafts")).unwrap();
        std::fs::write(repo.join(".gitignore"), "build/\n*.txt\n!keep.txt\n").unwrap();
        std::fs::write(repo.join("docs/.gitignore"), "!notes.txt\n").unwrap();
        std::fs::write(repo.join(".git/info/exclude"), "private.md\n").unwrap();
        // A linked worktree or a submodule has a `.git` file.
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/.git"), "gitdir: ../.git/modules/sub\n").unwrap();

        std::fs::create_dir_all(root.join("jj/.jj")).unwrap();

        assert_eq!(
            work_tree(&repo.join("docs/drafts/a.md")),
            Some(repo.as_path())
        );
        assert_eq!(
            work_tree(&repo.join("sub/b.md")),
            Some(repo.join("sub").as_path())
        );
        assert_eq!(
            work_tree(&root.join("jj/c.md")),
            Some(root.join("jj").as_path())
        );
        assert_eq!(work_tree(&root.join("loose.md")), None);

        let ignored = |relative: &str| crate::scan::repo_ignored(&repo.join(relative), false);
        assert!(ignored("build/report.md"));
        assert!(ignored("docs/drafts/log.txt"));
        assert!(ignored("private.md"));
        assert!(!ignored("keep.txt"));
        assert!(!ignored("docs/notes.txt"));
        assert!(!ignored("docs/drafts/a.md"));
    }

    #[test]
    fn only_documents_earn_a_version() {
        let of = |name: &str| may_be_a_document(&Path::new("/home/p/Documentos").join(name));
        assert!(of("contrato.odt"));
        assert!(of("Notas.MD"));
        assert!(of("planilha.xlsx"));
        assert!(!of("filme.mkv"));
        assert!(!of("disco.qcow2"));
        assert!(!of("sem-extensao"));
        assert!(!of("senhas.txt"));
        assert!(!of("Password.md"));
        assert!(!of("cofre.kdbx"));
        assert!(!of("id_rsa.pem"));
        assert!(!of("main.rs"));
    }
}
