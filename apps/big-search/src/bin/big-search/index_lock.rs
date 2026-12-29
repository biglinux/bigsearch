//! Who may write the indexes: one reindex, or one service.
use anyhow::{Context, Result};
use big_search::paths;

/// Takes the lock at [`paths::lock_path`] without waiting: `None` when another process
/// holds it. The kernel releases it with the file, also after a crash, so keep the file
/// open while the indexes are used.
pub fn acquire_index_lock() -> Result<Option<std::fs::File>> {
    let path = paths::lock_path();
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false) // never written
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("lock {}", path.display()))
        }
    }
}

/// Whether a service of this session accepts connections, from the kernel's list of
/// sockets: the unit lets the service connect to none. Asked beside the lock, since a
/// service running from before an upgrade may hold another one.
pub fn daemon_listens() -> bool {
    /// `__SO_ACCEPTCON`, the flags of a socket that listens.
    const LISTENS: &str = "00010000";
    let Some(socket) = paths::socket_path() else {
        return false;
    };
    std::fs::read_to_string("/proc/net/unix").is_ok_and(|sockets| {
        // Num: RefCount Protocol Flags Type St Inode Path
        sockets.lines().any(|line| {
            line.split_whitespace().nth(3) == Some(LISTENS)
                && socket
                    .to_str()
                    .is_some_and(|path| line.ends_with(&format!(" {path}")))
        })
    })
}
