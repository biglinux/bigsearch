//! XDG paths for data, config and the runtime socket.
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// `$XDG_DATA_HOME`, or `~/.local/share` when it is unset or not absolute: the
/// XDG spec says a relative value must be ignored, or the index would land in
/// whatever directory the command ran from.
pub fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| home_dir().join(".local/share"))
}

/// A folder found from the home folder, which `main` refuses to start without.
fn checked_at_start(folder: std::io::Result<PathBuf>) -> PathBuf {
    folder.expect("a home folder, checked at the start")
}

/// The person's home folder.
pub fn home_dir() -> PathBuf {
    checked_at_start(big_search_config::home_dir())
}

/// The folder of the person's configuration files.
pub fn config_home() -> PathBuf {
    checked_at_start(big_search_config::config_home())
}

/// Data directory (`$XDG_DATA_HOME/big-search`): holds the index, cache, etc.
pub fn data_dir() -> PathBuf {
    data_home().join("big-search")
}

/// Create the data directory owner-only, tightening it if group/world-readable.
///
/// Everything under it describes the user's private files: `state.sqlite` is a
/// complete list of every path in their home, and the content index holds the
/// extracted *text* of their documents. SQLite and the walker create their files
/// through the process umask, typically `0022`, which leaves `state.sqlite`
/// readable by every local account, and the index directories are created the
/// same way.
///
/// Restricting the directory covers every file inside it, present and future,
/// without having to remember a mode at each creation site.
///
/// # Errors
///
/// Returns the I/O error of creating the data directory, reading its mode or
/// restricting it.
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

/// On-disk Tantivy index directory.
pub fn index_dir() -> PathBuf {
    data_dir().join("index")
}

/// On-disk Tantivy content index directory.
pub fn content_index_dir() -> PathBuf {
    data_dir().join("content-index")
}

/// The state database: the `(mtime, size)` each catalogued path was last seen
/// with (namespace `name`) and the paths whose content was already extracted
/// or skipped (namespace `content`).
pub fn state_db_path() -> PathBuf {
    data_dir().join("state.sqlite")
}

/// Origin/provenance store, kept apart from Tantivy and the state database so
/// normal search does not depend on it.
pub fn origin_db_path() -> PathBuf {
    data_dir().join("origin.sqlite")
}

/// Earlier versions of documents: durable user data, not a rebuildable cache.
pub fn history_db_path() -> PathBuf {
    data_dir().join("history.sqlite")
}

/// Where the cloned versions themselves live.
pub fn history_dir() -> PathBuf {
    data_dir().join("history")
}

/// The effective ignore file (built-in defaults + user overrides), generated.
pub fn effective_ignore() -> PathBuf {
    data_dir().join("effective.ignore")
}

/// User-editable ignore file (`$XDG_CONFIG_HOME/big-search/ignore`, gitignore syntax).
pub fn user_ignore() -> PathBuf {
    config_file().with_file_name("ignore")
}

/// Structured config (`$XDG_CONFIG_HOME/big-search/config.toml`): sources + policy.
/// Resolved by `big_search_config`, which owns the file.
pub fn config_file() -> PathBuf {
    checked_at_start(big_search_config::path())
}

/// Query socket: the path clients look for, so the daemon listens where they
/// connect. `None` without a session runtime directory; a socket under `/tmp`
/// would listen where no client looks, in a directory any local account can
/// create first.
pub fn socket_path() -> Option<PathBuf> {
    big_indexd_client::default_socket()
}

/// The lock on the indexes and state in [`data_dir`], held by the daemon for its
/// lifetime and by a `reindex`. In the folder it protects, since a session
/// without a runtime directory (cron, `su`) reaches the same indexes.
pub fn lock_path() -> PathBuf {
    data_dir().join("indexd.lock")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::{EnvVarGuard, env_lock};

    /// The data dir lists every private file; one left readable is tightened.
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
