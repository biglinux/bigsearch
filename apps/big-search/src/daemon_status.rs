//! What the `status` request reports, kept by the threads of the service.
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Indexing,
    /// Reading the text of files.
    Backfilling,
    /// Indexing failed; searches are answered until
    /// [`failure_wait`](crate::watch::failure_wait) ends.
    Failed,
}

impl Activity {
    const ALL: [Self; 4] = [Self::Idle, Self::Indexing, Self::Backfilling, Self::Failed];
}

/// Shared by the watcher, the socket, and the threads that stop the daemon.
#[derive(Default)]
pub struct DaemonStatus {
    paused: AtomicBool,
    /// An index into [`Activity::ALL`].
    activity: AtomicU8,
    /// Files whose text is still to be read, as far as is known.
    pub(crate) pending_content: AtomicU64,
    /// Folders no watch could be placed on.
    pub(crate) unwatched_dirs: AtomicU64,
}

impl DaemonStatus {
    /// Indexing, since the first walk is still to come.
    pub fn starting() -> Self {
        let status = Self::default();
        status.set_activity(Activity::Indexing);
        status
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    pub fn activity(&self) -> Activity {
        Activity::ALL[usize::from(self.activity.load(Ordering::Relaxed))]
    }

    pub fn set_activity(&self, activity: Activity) {
        self.activity.store(activity as u8, Ordering::Relaxed);
    }

    /// The activity as the protocol names it. A failure shows even while paused.
    pub(crate) fn label(&self) -> &'static str {
        match self.activity() {
            Activity::Failed => "failed",
            _ if self.is_paused() => "paused",
            Activity::Indexing => "indexing",
            Activity::Backfilling => "backfilling",
            Activity::Idle => "idle",
        }
    }
}
