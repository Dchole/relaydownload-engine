//! A speed limit shared by every connection of every download that holds it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Bytes per second over all connections that share it. The rate can be
/// changed while downloads run; 0 means no limit. One can sit within
/// another ([`SpeedLimit::within`]): a group of downloads with a limit of
/// its own inside one for all of them.
#[derive(Debug)]
pub struct SpeedLimit {
    rate: AtomicU64,
    /// When the bytes taken so far would have arrived at the limit.
    due: Mutex<Instant>,
    /// The limit this one is part of: bytes count against both.
    outer: Option<Arc<SpeedLimit>>,
}

/// How far ahead of the limit a burst may run: smooths out the waits.
const BURST: Duration = Duration::from_millis(250);

impl SpeedLimit {
    pub fn new(bytes_per_sec: u64) -> SpeedLimit {
        SpeedLimit {
            rate: AtomicU64::new(bytes_per_sec),
            due: Mutex::new(Instant::now()),
            outer: None,
        }
    }

    /// A limit of its own within `outer`: what passes counts against both.
    pub fn within(outer: Arc<SpeedLimit>, bytes_per_sec: u64) -> SpeedLimit {
        SpeedLimit {
            outer: Some(outer),
            ..SpeedLimit::new(bytes_per_sec)
        }
    }

    /// Bytes per second, 0 for no limit: its own rate, or the outer one's
    /// when that is lower.
    pub fn rate(&self) -> u64 {
        let own = self.rate.load(Ordering::Relaxed);
        match self.outer.as_ref().map(|o| o.rate()).filter(|&r| r > 0) {
            Some(outer) if own == 0 || outer < own => outer,
            _ => own,
        }
    }

    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Ordering::Relaxed);
        *self.due.lock().unwrap() = Instant::now();
    }

    /// Account for `n` bytes just received, waiting as long as needed to
    /// stay under the limit.
    pub async fn take(&self, n: usize) {
        let wait = self.reserve(n, Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    fn reserve(&self, n: usize, now: Instant) -> Duration {
        let outer = self
            .outer
            .as_ref()
            .map_or(Duration::ZERO, |o| o.reserve(n, now));
        self.reserve_own(n, now).max(outer)
    }

    fn reserve_own(&self, n: usize, now: Instant) -> Duration {
        let rate = self.rate.load(Ordering::Relaxed);
        if rate == 0 || n == 0 {
            return Duration::ZERO;
        }
        let mut due = self.due.lock().unwrap();
        let floor = now.checked_sub(BURST).unwrap_or(now);
        let start = (*due).max(floor);
        *due = start + Duration::from_secs_f64(n as f64 / rate as f64);
        due.saturating_duration_since(now + BURST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_keep_to_the_rate() {
        let limit = SpeedLimit::new(1000);
        let t = Instant::now();
        // The first quarter second's worth passes at once.
        assert_eq!(limit.reserve(250, t), Duration::ZERO);
        // The next 1000 bytes are due a second later.
        let wait = limit.reserve(1000, t);
        assert!((wait.as_secs_f64() - 1.0).abs() < 0.01, "{wait:?}");
        // No limit, no wait.
        limit.set_rate(0);
        assert_eq!(limit.reserve(1_000_000, Instant::now()), Duration::ZERO);
    }

    #[test]
    fn a_limit_within_another_keeps_to_both() {
        let all = std::sync::Arc::new(SpeedLimit::new(1000));
        let some = SpeedLimit::within(all.clone(), 500);
        let t = Instant::now();
        assert_eq!(some.rate(), 500);
        // The lower of the two sets the pace.
        assert_eq!(some.reserve(125, t), Duration::ZERO);
        let wait = some.reserve(500, t);
        assert!((wait.as_secs_f64() - 1.0).abs() < 0.01, "{wait:?}");
        // What passes through the inner one counts against the outer one.
        let other = all.reserve(1000, t);
        assert!(other > Duration::from_millis(500), "{other:?}");
        // No limit of its own: the outer one's.
        some.set_rate(0);
        assert_eq!(some.rate(), 1000);
        all.set_rate(0);
        assert_eq!(some.rate(), 0);
    }

    #[tokio::test]
    async fn many_takers_share_it() {
        let limit = std::sync::Arc::new(SpeedLimit::new(200_000));
        let start = Instant::now();
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let limit = limit.clone();
            tasks.push(tokio::spawn(async move {
                for _ in 0..10 {
                    limit.take(5_000).await;
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        // 200 kB at 200 kB/s, less the burst allowance.
        let secs = start.elapsed().as_secs_f64();
        assert!((0.6..1.2).contains(&secs), "{secs}");
    }
}
