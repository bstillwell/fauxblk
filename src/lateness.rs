//! How far requests finish past the time the drive model gave them.
//!
//! Faults, hangs and the model's own timing are all part of that modeled
//! time; what's left over is time the host spent: a slow backing file, a
//! queue thread stuck behind another request's system call, a late wakeup.
//! These are runtime statistics, reset when the daemon starts and never
//! saved.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::Serialize;

/// Bucket 0 counts lateness under 1us, bucket k counts [2^(k-1), 2^k) us,
/// and the last one everything from [`TOP_BUCKET_US`] up.
const BUCKETS: usize = 33;

/// Where the open-ended top bucket starts: 2^31 us, about 36 minutes.
pub const TOP_BUCKET_US: u64 = 1 << (BUCKETS - 2);

/// Lock-free counters, so recording a completion never waits on a status
/// query.
#[derive(Debug)]
pub struct Lateness {
    requests: AtomicU64,
    max_us: AtomicU64,
    buckets: [AtomicU64; BUCKETS],
}

impl Default for Lateness {
    fn default() -> Self {
        Lateness {
            requests: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

/// A snapshot for `fauxblk status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LatenessStats {
    pub requests: u64,
    pub max_us: u64,
    /// The non-empty buckets, in order.
    pub histogram_us: Vec<Bucket>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bucket {
    /// Exclusive upper bound in microseconds; `None` for the top bucket.
    pub lt: Option<u64>,
    pub count: u64,
}

impl Lateness {
    /// Note a request the drive modeled to finish at `due` that finished
    /// at `at`. Finishing early counts as on time.
    pub fn record(&self, due: Instant, at: Instant) {
        let us = at.saturating_duration_since(due).as_micros() as u64;
        let bucket = (u64::BITS - us.leading_zeros()) as usize;
        self.buckets[bucket.min(BUCKETS - 1)].fetch_add(1, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
        self.requests.fetch_add(1, Ordering::Relaxed);
    }

    /// The counters as they stand. They're read one at a time while
    /// requests keep landing, so a snapshot can be a request or two out of
    /// step with itself.
    pub fn stats(&self) -> LatenessStats {
        let histogram_us = self
            .buckets
            .iter()
            .enumerate()
            .map(|(k, n)| Bucket {
                lt: (k < BUCKETS - 1).then_some(1 << k),
                count: n.load(Ordering::Relaxed),
            })
            .filter(|b| b.count > 0)
            .collect();
        LatenessStats {
            requests: self.requests.load(Ordering::Relaxed),
            max_us: self.max_us.load(Ordering::Relaxed),
            histogram_us,
        }
    }
}
