//! Who may write the indexes: one reindex, or one daemon.
use anyhow::{Context, Result};
use big_search::config;

/// Take the lock at [`config::lock_path`] without waiting: `None` when another
/// process holds it. Keep the file open for as long as the indexes are used; the
/// kernel releases the lock with it, also after a crash.
pub fn acquire_index_lock() -> Result<Option<std::fs::File>> {
    let path = config::lock_path();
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

/// Whether a daemon of this session accepts connections, as the kernel lists
/// its socket: the unit lets the daemon connect to none. Asked beside the lock,
/// which a daemon of an earlier version, still running after an upgrade, holds
/// elsewhere.
pub fn daemon_listens() -> bool {
    /// `__SO_ACCEPTCON`, the flags of a socket that listens.
    const LISTENS: &str = "00010000";
    let Some(socket) = config::socket_path() else {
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
