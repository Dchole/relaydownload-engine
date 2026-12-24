//! Automatic connection tuning for one source.
//!
//! - **ramp**: double the connections while each doubling adds at least 15%
//!   speed; when one doesn't, go back to the last level that paid off.
//! - **trim**: try 25% fewer, down to 4; keep the cut while speed stays within 5%. Skipped
//!   when the last doubling nearly doubled the speed: every connection is
//!   pulling its weight, and a trial with fewer would only lose time.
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
/// A doubling at least this much faster scaled almost in proportion.
const LINEAR_GAIN: f64 = 1.6;
const TRIM_KEEP: f64 = 0.95;
const PROBE_GAIN: f64 = 0.10;
/// Trimming stops here: fewer save next to nothing, and a download on a single
/// connection is at the mercy of that one.
const TRIM_FLOOR: usize = 4;
/// Seconds between steady-state probes for more speed.
const REPROBE: f64 = 10.0;
/// Stop deciding when the rest would take less than this many seconds:
/// speeds fall as work runs out, which would look like a bad change.
const FREEZE: f64 = 1.5;
/// Don't start a trial (fewer connections, or a probe for more) when the rest
/// would take less than this many seconds: it couldn't be measured and undone
/// in time.
const TRIAL_LEFT: f64 = 6.0;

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
    /// The server said how many connections it takes (it refused more), and
    /// the source is held to that.
    at_server_limit: bool,
    /// Seconds to let new or closed connections settle.
    settle: f64,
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
            at_server_limit: false,
            settle: SETTLE,
        }
    }

    /// The server takes `answer` seconds to answer a request: new connections
    /// can't be judged before that.
    pub fn set_answer(&mut self, answer: f64) {
        self.settle = SETTLE.max(answer * 1.5);
    }

    /// The server doesn't answer more than `want` connections: stay there, and
    /// try for more after the usual pause.
    pub fn hold(&mut self, now: f64, want: usize) {
        self.phase = Phase::Steady;
        self.trial = false;
        self.best_rate = None;
        self.best_want = want;
        self.changed = now;
        self.sample_t = None;
        self.next_probe = now + REPROBE;
    }

    /// Tell the tuner that the cap it gets is the number of connections the
    /// server accepts. Fewer isn't tried then: a server that limits
    /// connections usually limits each one's speed too.
    pub fn set_server_limit(&mut self, reached: bool) {
        self.at_server_limit = reached;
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
            // Before the first byte nobody knows how long answers take.
            if bytes > 0 && now - self.changed >= self.settle {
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
        let nearly_done = (remaining as f64) < speed * FREEZE;
        if rate == 0.0 && !nearly_done {
            // Nothing at all came: that says nothing about the number of
            // connections (and next to a best of 0 any number looks fine).
            return None;
        }
        let best = self.best_rate.unwrap_or(0.0);
        let mut new = cur;
        let mut why = "";
        let short = (remaining as f64) < speed * TRIAL_LEFT;
        if nearly_done {
            if !self.trial {
                return None;
            }
            // A trial still running this close to the end: back to what was
            // known to work, or the download finishes at the trial's level.
            self.trial = false;
            new = self.best_want;
            why = "nearly done, restore";
        } else {
            match self.phase {
                Phase::Ramp => {
                    if self.best_rate.is_none() || rate >= best * (1.0 + RAMP_GAIN) {
                        let linear = self.best_rate.is_some() && rate >= best * LINEAR_GAIN;
                        self.best_rate = Some(rate);
                        self.best_want = cur;
                        new = (cur * 2).min(cap);
                        why = "faster, doubling";
                        if new == cur {
                            if linear {
                                self.phase = Phase::Steady;
                                self.next_probe = now + REPROBE;
                            } else {
                                self.phase = Phase::Trim;
                            }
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
                        let smaller = (cur * 3 / 4).max(TRIM_FLOOR);
                        let use_all = self.at_server_limit && cur == cap;
                        if smaller < cur && !short && !use_all {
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
                    } else if now >= self.next_probe && cur < cap && !short {
                        new = cap.min(cur + (cur / 4).max(1));
                        self.trial = true;
                        why = "probe for more";
                    } else {
                        self.best_rate = Some(rate); // follow the speed at this level
                        self.best_want = cur;
                    }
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
        let seen = simulate(16, 32, 30.0, |_| 5e6);
        assert!(seen.contains(&TRIM_FLOOR), "{seen:?}");
        assert!(seen.iter().all(|&n| n >= TRIM_FLOOR), "{seen:?}");
    }

    #[test]
    fn keeps_every_connection_when_each_one_adds_speed() {
        // 1 MB/s a connection with room for more than the cap: the doubling
        // to the cap paid off in full, so no trial with fewer follows.
        let seen = simulate(8, 16, 20.0, |n| n as f64 * 1e6);
        assert_eq!(seen, vec![8, 16], "{seen:?}");
    }

    #[test]
    fn a_trial_left_running_near_the_end_is_undone() {
        // 16 connections at 1 MB/s each; 40 MB to go, so a trial with fewer
        // may start, but the end comes before it is measured.
        let mut t = Tuner::new(0.0);
        let (mut now, mut bytes, mut conns, mut left) = (0.0, 0u64, 16usize, 40_000_000u64);
        let mut seen = vec![conns];
        while left > 0 {
            now += 0.1;
            let got = (conns as u64 * 100_000).min(left);
            bytes += got;
            left -= got;
            let speed = conns as f64 * 1e6;
            if let Some(c) = t.step(now, bytes, conns, 16, left, speed) {
                conns = c.to;
                seen.push(conns);
            }
        }
        assert_eq!(
            *seen.last().unwrap(),
            16,
            "finishes with all of them: {seen:?}"
        );
    }

    #[test]
    fn no_trial_when_too_little_is_left() {
        let mut t = Tuner::new(0.0);
        let mut bytes = 0;
        for i in 1..60 {
            bytes += 1_600_000;
            // 16 MB/s with 50 MB left: about 3 s, too short for a trial.
            let step = t.step(i as f64 * 0.1, bytes, 16, 16, 50_000_000, 16e6);
            assert!(step.is_none(), "{step:?}");
        }
    }

    #[test]
    fn uses_all_a_server_allows() {
        // The server took 6 and refused more: no trial with fewer.
        let mut t = Tuner::new(0.0);
        t.set_server_limit(true);
        let mut bytes = 0;
        for i in 1..200 {
            bytes += 600_000;
            let step = t.step(i as f64 * 0.1, bytes, 6, 6, u64::MAX / 2, 6e6);
            assert!(step.is_none(), "{step:?}");
        }
    }

    #[test]
    fn a_moment_without_data_decides_nothing() {
        // The answers are in, but the first data takes 3 seconds to come.
        let mut t = Tuner::new(0.0);
        let mut bytes = 0;
        for i in 1..30 {
            let step = t.step(i as f64 * 0.1, bytes, 16, 16, u64::MAX / 2, 0.0);
            assert!(step.is_none(), "{step:?}");
        }
        // It comes at 1 MB/s a connection, and every one of them is needed.
        let mut conns = 16;
        for i in 30..150 {
            bytes += conns as u64 * 100_000;
            let speed = conns as f64 * 1e6;
            if let Some(c) = t.step(i as f64 * 0.1, bytes, conns, 16, u64::MAX / 2, speed) {
                assert!(c.rate > 0.0, "{c:?}");
                conns = c.to;
            }
        }
        assert_eq!(conns, 16);
    }

    #[test]
    fn waits_for_a_server_that_is_slow_to_answer() {
        let mut t = Tuner::new(0.0);
        t.set_answer(3.0);
        for i in 1..45 {
            let step = t.step(i as f64 * 0.1, i * 100_000, 16, 16, u64::MAX / 2, 1e6);
            assert!(step.is_none(), "{step:?}");
        }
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
