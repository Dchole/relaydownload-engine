//! A speed limit shared by every connection of every download that holds it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Bytes per second over all connections that share it. The rate can be
/// changed while downloads run; 0 means no limit.
#[derive(Debug)]
pub struct SpeedLimit {
    rate: AtomicU64,
    /// When the bytes taken so far would have arrived at the limit.
    due: Mutex<Instant>,
}

/// How far ahead of the limit a burst may run: smooths out the waits.
const BURST: Duration = Duration::from_millis(250);

impl SpeedLimit {
    pub fn new(bytes_per_sec: u64) -> SpeedLimit {
        SpeedLimit {
            rate: AtomicU64::new(bytes_per_sec),
            due: Mutex::new(Instant::now()),
        }
    }

    /// Bytes per second, 0 for no limit.
    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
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
        let rate = self.rate();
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
