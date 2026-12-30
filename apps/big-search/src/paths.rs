//! Where the indexes, the databases, the configuration and the socket live.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// `$XDG_DATA_HOME`, or `~/.local/share` when it is unset or relative: the XDG
/// specification has a relative value ignored, or the index would land in the current
/// folder.
pub(crate) fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| home_dir().join(".local/share"))
}

/// A folder found from the home folder, which `main` refuses to start without.
fn checked_at_start(folder: std::io::Result<PathBuf>) -> PathBuf {
    folder.expect("a home folder, checked at the start")
}

pub fn home_dir() -> PathBuf {
    checked_at_start(big_search_config::home_dir())
}

pub fn config_home() -> PathBuf {
    checked_at_start(big_search_config::config_home())
}

/// What the service writes: the indexes, the databases and the kept versions.
pub fn data_dir() -> PathBuf {
    data_home().join("big-search")
}

/// Creates the data folder for this user alone, or closes it to the others. It lists
/// every path in the person's folders and holds the text of their documents, in files
/// created under the process umask: the folder's mode covers all of them.
pub fn ensure_private_data_dir() -> std::io::Result<()> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    let mode = std::fs::metadata(&dir)?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        log::info!(
            "tightened {} from {mode:03o} to 700 (it lists your private files)",
            dir.display()
        );
    }
    Ok(())
}

pub fn index_dir() -> PathBuf {
    data_dir().join("index")
}

pub fn content_index_dir() -> PathBuf {
    data_dir().join("content-index")
}

/// The catalogue: every path found with its recorded `(mtime, size)`, and the paths
/// whose content was read or skipped.
pub fn state_db_path() -> PathBuf {
    data_dir().join("state.sqlite")
}

/// Where files came from, apart from the indexes and the catalogue, so a search does
/// not depend on it.
pub fn origin_db_path() -> PathBuf {
    data_dir().join("origin.sqlite")
}

/// Earlier versions of documents: the person's data, which no reindex brings back.
pub fn history_db_path() -> PathBuf {
    data_dir().join("history.sqlite")
}

/// The files of the kept versions.
pub fn history_dir() -> PathBuf {
    data_dir().join("history")
}

/// The ignore rules in force, generated from the built-in ones and the person's.
pub fn effective_ignore() -> PathBuf {
    data_dir().join("effective.ignore")
}

/// The person's ignore rules, in gitignore syntax.
pub(crate) fn user_ignore() -> PathBuf {
    config_file().with_file_name("ignore")
}

/// The configuration file, which `big-search-config` owns.
pub fn config_file() -> PathBuf {
    checked_at_start(big_search_config::path())
}

/// The socket clients look for. `None` without a session runtime directory: under
/// `/tmp` no client would look, and any local account could create the folder first.
pub fn socket_path() -> Option<PathBuf> {
    big_indexd_client::default_socket()
}

/// The lock on the indexes and databases in [`data_dir`], held by the service for its
/// lifetime and by a `reindex`. It is in the folder it protects because a session
/// without a runtime directory (cron, `su`) reaches the same indexes.
pub fn lock_path() -> PathBuf {
    data_dir().join("indexd.lock")
}

/// Whether a lookup that failed with `kind` found nothing at the path. Any other
/// failure leaves open what is there.
pub(crate) const fn is_absent(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    matches!(kind, NotFound | NotADirectory)
}

/// Where `path` is once `from` is renamed to `to`, if it is `from` or below it.
pub(crate) fn after_rename(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let below = path.strip_prefix(from).ok()?;
    // Joining an empty path would add a slash, which asks for a folder.
    Some(if below.as_os_str().is_empty() {
        to.to_path_buf()
    } else {
        to.join(below)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::{EnvVarGuard, env_lock};

    #[test]
    fn readable_data_dir_becomes_private() {
        let _lock = env_lock();
        let base = crate::test_env::scratch_dir("bs-private");
        let _data = EnvVarGuard::set("XDG_DATA_HOME", base.to_str().unwrap());
        std::fs::create_dir_all(data_dir()).unwrap();
        std::fs::set_permissions(data_dir(), std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_data_dir().unwrap();
        let mode = std::fs::metadata(data_dir()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn relative_data_home_is_ignored() {
        let _lock = env_lock();
        let _home = EnvVarGuard::set("HOME", "/home/someone");
        for value in ["", "relative/share"] {
            let _data = EnvVarGuard::set("XDG_DATA_HOME", value);
            assert_eq!(
                data_dir(),
                PathBuf::from("/home/someone/.local/share/big-search"),
                "{value:?}"
            );
        }
        let _data = EnvVarGuard::set("XDG_DATA_HOME", "/srv/data");
        assert_eq!(data_dir(), PathBuf::from("/srv/data/big-search"));
    }
}
