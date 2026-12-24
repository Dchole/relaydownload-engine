//! How fast a peer sends chunks.

use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(1);

/// Chunks per second, measured about once a second and smoothed.
#[derive(Debug, Clone)]
pub(crate) struct ChunkRate {
    rate: Option<f64>,
    since: Instant,
    chunks: u32,
}

impl ChunkRate {
    pub fn new(now: Instant) -> Self {
        Self {
            rate: None,
            since: now,
            chunks: 0,
        }
    }

    #[cfg(test)]
    pub fn with_rate(now: Instant, rate: f64) -> Self {
        Self {
            rate: Some(rate),
            ..Self::new(now)
        }
    }

    /// The peer had nothing to do till now: don't count that as slowness.
    pub fn resume(&mut self, now: Instant) {
        self.since = now;
        self.chunks = 0;
    }

    pub fn on_chunk(&mut self, now: Instant) {
        self.chunks += 1;
        let elapsed = now.duration_since(self.since);
        if elapsed >= INTERVAL {
            let new = f64::from(self.chunks) / elapsed.as_secs_f64();
            self.rate = Some(self.rate.map_or(new, |old| (old + new) / 2.));
            self.resume(now);
        }
    }

    /// None in the first second.
    pub fn get(&self) -> Option<f64> {
        self.rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rate() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut r = ChunkRate::new(start);
        for i in 1..=9 {
            r.on_chunk(at(i * 100));
        }
        assert_eq!(r.get(), None);
        r.on_chunk(at(1000));
        assert_eq!(r.get(), Some(10.));
        // A minute without work changes nothing.
        r.resume(at(61_000));
        for i in 1..=20 {
            r.on_chunk(at(61_000 + i * 50));
        }
        assert_eq!(r.get(), Some(15.));
        // A chunk after 10 slow seconds does.
        r.on_chunk(at(72_000));
        assert!((r.get().unwrap() - 7.55).abs() < 0.01);
    }
}
