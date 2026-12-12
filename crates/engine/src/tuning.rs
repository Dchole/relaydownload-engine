//! Automatic connection tuning for one source.
//!
//! - **ramp**: double the connections while each doubling adds at least 15%
//!   speed; when one doesn't, go back to the last level that paid off.
//! - **trim**: try 25% fewer; keep the cut while speed stays within 5%.
//! - **steady**: follow the speed; every 10 s try ~25% more and keep it if
//!   that is at least 10% faster (conditions change: a busy server frees up).
//!
//! Pure bookkeeping: the caller measures bytes and time and applies the result.

/// Seconds to let new or closed connections settle before measuring.
const SETTLE: f64 = 0.3;
/// Seconds measured per ramp-up decision (big, easy-to-see gains).
const RAMP_WINDOW: f64 = 0.5;
/// Seconds measured per trim or steady decision (5-10% differences).
const WINDOW: f64 = 1.0;
const RAMP_GAIN: f64 = 0.15;
const TRIM_KEEP: f64 = 0.95;
const PROBE_GAIN: f64 = 0.10;
/// Seconds between steady-state probes for more speed.
const REPROBE: f64 = 10.0;
/// Stop deciding when the rest would take less than this many seconds:
/// speeds fall as work runs out, which would look like a bad change.
const FREEZE: f64 = 1.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Ramp,
    Trim,
    Steady,
}

/// A decision to change a source's connection count.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Change {
    pub to: usize,
    /// Bytes/s measured at the old count.
    pub rate: f64,
    pub reason: &'static str,
}

#[derive(Debug, Clone)]
pub struct Tuner {
    phase: Phase,
    /// Is the current level an experiment being measured?
    trial: bool,
    best_rate: Option<f64>,
    best_want: usize,
    changed: f64,
    sample_t: Option<f64>,
    sample_bytes: u64,
    next_probe: f64,
}

impl Tuner {
    pub fn new(now: f64) -> Self {
        Tuner {
            phase: Phase::Ramp,
            trial: false,
            best_rate: None,
            best_want: 1,
            changed: now,
            sample_t: None,
            sample_bytes: 0,
            next_probe: 0.0,
        }
    }

    /// One step, called a few times a second. `bytes` is the source's total so
    /// far, `cur` its connection count, `cap` the most it may have,
    /// `remaining` the bytes still missing and `speed` the overall speed.
    pub fn step(
        &mut self,
        now: f64,
        bytes: u64,
        cur: usize,
        cap: usize,
        remaining: u64,
        speed: f64,
    ) -> Option<Change> {
        let Some(sample_t) = self.sample_t else {
            if now - self.changed >= SETTLE {
                self.sample_t = Some(now);
                self.sample_bytes = bytes;
            }
            return None;
        };
        let window = if self.phase == Phase::Ramp {
            RAMP_WINDOW
        } else {
            WINDOW
        };
        if now - sample_t < window {
            return None;
        }
        let rate = bytes.saturating_sub(self.sample_bytes) as f64 / (now - sample_t);
        self.sample_t = Some(now);
        self.sample_bytes = bytes;
        if (remaining as f64) < speed * FREEZE {
            return None;
        }

        let best = self.best_rate.unwrap_or(0.0);
        let mut new = cur;
        let mut why = "";
        match self.phase {
            Phase::Ramp => {
                if self.best_rate.is_none() || rate >= best * (1.0 + RAMP_GAIN) {
                    self.best_rate = Some(rate);
                    self.best_want = cur;
                    new = (cur * 2).min(cap);
                    why = "faster, doubling";
                    if new == cur {
                        self.phase = Phase::Trim;
                    }
                } else {
                    new = self.best_want;
                    why = "no gain, back off";
                    self.phase = Phase::Trim;
                }
            }
            Phase::Trim => {
                if self.trial {
                    self.trial = false;
                    if rate >= best * TRIM_KEEP {
                        self.best_want = cur;
                        why = "same speed with fewer";
                    } else {
                        new = self.best_want;
                        why = "slower with fewer, restore";
                        self.phase = Phase::Steady;
                        self.next_probe = now + REPROBE;
                    }
                }
                if self.phase == Phase::Trim && new == cur {
                    let smaller = (cur * 3 / 4).max(1);
                    if smaller < cur {
                        new = smaller;
                        self.trial = true;
                        if why.is_empty() {
                            why = "try fewer";
                        }
                    } else {
                        self.phase = Phase::Steady;
                        self.next_probe = now + REPROBE;
                    }
                }
            }
            Phase::Steady => {
                if self.trial {
                    self.trial = false;
                    self.next_probe = now + REPROBE;
                    if rate >= best * (1.0 + PROBE_GAIN) {
                        self.best_rate = Some(rate);
                        self.best_want = cur;
                        self.phase = Phase::Ramp; // conditions improved: keep climbing
                        new = (cur * 2).min(cap);
                        why = "probe paid off, doubling";
                        if new == cur {
                            self.phase = Phase::Steady;
                        }
                    } else {
                        new = self.best_want.min(cap);
                        why = "probe didn't help, restore";
                    }
                } else if now >= self.next_probe && cur < cap {
                    new = cap.min(cur + (cur / 4).max(1));
                    self.trial = true;
                    why = "probe for more";
                } else {
                    self.best_rate = Some(rate); // follow the speed at this level
                    self.best_want = cur;
                }
            }
        }
        let new = new.clamp(1, cap.max(1));
        if new == cur {
            return None;
        }
        self.changed = now;
        self.sample_t = None;
        Some(Change {
            to: new,
            rate,
            reason: why,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive a tuner against a server whose speed is `speed(connections)`,
    /// with plenty left to download, for `secs` simulated seconds.
    fn simulate(start: usize, cap: usize, secs: f64, speed: impl Fn(usize) -> f64) -> Vec<usize> {
        let mut t = Tuner::new(0.0);
        let (mut now, mut bytes, mut conns) = (0.0, 0.0, start);
        let mut seen = vec![conns];
        while now < secs {
            now += 0.1;
            bytes += speed(conns) * 0.1;
            if let Some(c) = t.step(now, bytes as u64, conns, cap, u64::MAX / 2, speed(conns)) {
                conns = c.to;
                seen.push(conns);
            }
        }
        seen
    }

    #[test]
    fn climbs_to_the_point_where_more_connections_stop_helping() {
        // Each connection gets 1 MB/s, up to 10 MB/s in total.
        let seen = simulate(4, 32, 30.0, |n| (n.min(10) as f64) * 1e6);
        assert_eq!(&seen[..3], &[4, 8, 16], "doubles while it pays: {seen:?}");
        let last = *seen.last().unwrap();
        assert!((10..=16).contains(&last), "settles near 10: {seen:?}");
        assert!(seen.iter().all(|&n| n <= 32));
    }

    #[test]
    fn trims_connections_that_add_nothing() {
        // The server's total is fixed: one connection is as fast as many.
        let seen = simulate(8, 32, 30.0, |_| 5e6);
        assert!(
            *seen.last().unwrap() <= 4,
            "should shed idle connections: {seen:?}"
        );
    }

    #[test]
    fn respects_the_cap() {
        let seen = simulate(4, 6, 20.0, |n| n as f64 * 1e6);
        assert!(seen.iter().all(|&n| n <= 6), "{seen:?}");
        assert_eq!(*seen.last().unwrap(), 6);
    }

    #[test]
    fn holds_still_near_the_end() {
        let mut t = Tuner::new(0.0);
        let mut bytes = 0;
        for i in 1..50 {
            bytes += 100_000;
            // 1 MB/s overall with only 1 MB left: under the freeze time.
            assert_eq!(t.step(i as f64 * 0.1, bytes, 4, 16, 1_000_000, 1e6), None);
        }
    }
}
