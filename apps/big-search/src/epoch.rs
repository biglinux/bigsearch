//! Times as the stores keep them: whole seconds since 1970.

use std::time::{SystemTime, UNIX_EPOCH};

/// The seconds of `time`; 0 for one before 1970.
#[must_use]
pub fn epoch_secs(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs().cast_signed())
}

/// The seconds of this moment.
#[must_use]
pub fn now_secs() -> i64 {
    epoch_secs(SystemTime::now())
}
