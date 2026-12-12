//! Download speed, averaged over the last few seconds.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct Meter {
    samples: VecDeque<(Instant, u64)>,
}

impl Meter {
    /// Record the bytes so far; returns bytes per second.
    pub fn update(&mut self, bytes: u64) -> f64 {
        self.update_at(Instant::now(), bytes)
    }

    fn update_at(&mut self, now: Instant, bytes: u64) -> f64 {
        self.samples.push_back((now, bytes));
        while self.samples.len() > 2 && now - self.samples[0].0 > WINDOW {
            self.samples.pop_front();
        }
        let (t0, b0) = self.samples[0];
        let secs = (now - t0).as_secs_f64();
        if secs < 0.1 {
            return 0.0;
        }
        bytes.saturating_sub(b0) as f64 / secs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn averages_over_the_window() {
        let mut m = Meter::default();
        let t = Instant::now();
        assert_eq!(m.update_at(t, 0), 0.0);
        for i in 1..=20u64 {
            let s = m.update_at(t + Duration::from_millis(250 * i), i * 250_000);
            assert!((s - 1_000_000.0).abs() < 1.0, "{s}");
        }
        // Stalled: the speed falls as the window moves past the data.
        let s = m.update_at(t + Duration::from_millis(5000 + 2000), 5_000_000);
        assert!(s < 400_000.0, "{s}");
    }
}
