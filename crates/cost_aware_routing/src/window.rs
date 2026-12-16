//! Time buckets for the success-rate window.
//!
//! Counts are kept in buckets of `bucket_secs` seconds, aligned to absolute Unix time
//! (`start = now - now % bucket_secs`), so every router instance writes to and reads the same
//! buckets without coordinating.
//!
//! The window is the current bucket plus the `bucket_count() - 1` buckets before it, so it covers
//! between `window_secs - bucket_secs` and `window_secs` of history. The bucket that started
//! exactly `window_secs` ago is not part of it.
//!
//! The caller passes the current time. This module never reads the clock.

use crate::{error::ValidationError, stats::SuccessStats};

/// Maximum buckets per window. Bounds the number of keys in one stats read.
pub const MAX_BUCKETS: u64 = 60;

/// Validated window settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    window_secs: u64,
    bucket_secs: u64,
    ttl_secs: u64,
}

impl Window {
    /// Requires `bucket_secs >= 1`, `window_secs` a multiple of `bucket_secs`, and between 1 and
    /// [`MAX_BUCKETS`] buckets.
    pub fn new(window_secs: u64, bucket_secs: u64) -> Result<Self, ValidationError> {
        let invalid = ValidationError::InvalidWindow {
            window_secs,
            bucket_secs,
        };
        let bucket_count = window_secs
            .checked_div(bucket_secs)
            .ok_or(invalid.clone())?;
        let is_multiple = window_secs.checked_rem(bucket_secs) == Some(0);
        if !is_multiple || bucket_count == 0 || bucket_count > MAX_BUCKETS {
            return Err(invalid);
        }
        let ttl_secs = window_secs.checked_add(bucket_secs).ok_or(invalid)?;
        Ok(Self {
            window_secs,
            bucket_secs,
            ttl_secs,
        })
    }

    /// Number of buckets read for one window (`window_secs / bucket_secs`).
    pub fn bucket_count(&self) -> u64 {
        self.window_secs / self.bucket_secs
    }

    /// Expiry for a bucket's counters (`window_secs + bucket_secs`): long enough for every window
    /// that can include the bucket.
    pub fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }

    /// Start of the bucket that `now_unix_secs` falls in: the bucket to write to.
    pub fn bucket_start(&self, now_unix_secs: u64) -> u64 {
        now_unix_secs - now_unix_secs % self.bucket_secs
    }

    /// Starts of the buckets in the window ending at `now_unix_secs`, newest first.
    ///
    /// Always `bucket_count()` entries, except within the first window after Unix time 0, where
    /// buckets before time 0 do not exist and are left out.
    pub fn bucket_starts(&self, now_unix_secs: u64) -> Vec<u64> {
        let current = self.bucket_start(now_unix_secs);
        (0..self.bucket_count())
            .map_while(|age| {
                age.checked_mul(self.bucket_secs)
                    .and_then(|offset| current.checked_sub(offset))
            })
            .collect()
    }
}

/// Adds up `(success, total)` counts from the buckets of one connector.
///
/// Fails if a sum overflows `u64`, or if the summed success count exceeds the summed total.
pub fn sum_buckets(
    counts: impl IntoIterator<Item = (u64, u64)>,
) -> Result<SuccessStats, ValidationError> {
    let (success, total) = counts
        .into_iter()
        .try_fold(
            (0_u64, 0_u64),
            |(success_sum, total_sum), (success, total)| {
                Some((
                    success_sum.checked_add(success)?,
                    total_sum.checked_add(total)?,
                ))
            },
        )
        .ok_or(ValidationError::CountOverflow)?;
    SuccessStats::new(success, total)
}
