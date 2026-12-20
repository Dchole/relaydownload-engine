//! Which bytes are still needed, and which connection is fetching what.
//!
//! Pure bookkeeping, no I/O: the downloader holds this behind a mutex.

/// A byte range `[pos, end)` still to be downloaded. `end` can shrink while a
/// connection works on it, when another connection takes over its second half.
/// With speeds known, a segment is split when its connection would need more
/// than this many seconds to finish it…
const STEAL_SECS: f64 = 0.5;
/// …into parts no smaller than this.
const MIN_PART: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub pos: u64,
    pub end: u64,
    pub owner: Option<usize>,
    /// The source the owner downloads it from.
    pub source: Option<usize>,
    /// Sources that already sent damaged data for this range.
    pub avoid: Vec<usize>,
}

impl Segment {
    pub fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.pos)
    }
}

#[derive(Debug)]
pub struct Schedule {
    segments: Vec<Segment>,
    /// Never split a segment into halves smaller than this.
    min_split: u64,
}

impl Schedule {
    /// Divide `size` bytes into `parts` roughly equal segments.
    pub fn split(size: u64, parts: usize, min_split: u64) -> Self {
        let parts = parts.max(1) as u64;
        let step = size.div_ceil(parts).max(1);
        let segments = (0..size)
            .step_by(step as usize)
            .map(|start| Segment {
                pos: start,
                end: (start + step).min(size),
                owner: None,
                source: None,
                avoid: Vec::new(),
            })
            .collect();
        Schedule {
            segments,
            min_split,
        }
    }

    /// Rebuild from saved `[pos, end)` ranges (resume).
    pub fn from_ranges(ranges: impl IntoIterator<Item = (u64, u64)>, min_split: u64) -> Self {
        let segments = ranges
            .into_iter()
            .filter(|(p, e)| e > p)
            .map(|(pos, end)| Segment {
                pos,
                end,
                owner: None,
                source: None,
                avoid: Vec::new(),
            })
            .collect();
        Schedule {
            segments,
            min_split,
        }
    }

    /// Give `worker`, which downloads from `source`, something to download:
    /// the largest unclaimed segment (preferring ones `source` has not sent
    /// damaged data for) or, if every segment is taken, the second half of the
    /// largest one.
    #[cfg(test)]
    pub fn claim(&mut self, worker: usize, source: usize) -> Option<usize> {
        self.claim_by(worker, source, |_| 0.0, true)
    }

    /// [`claim`](Self::claim), knowing how fast one connection to each source
    /// is (bytes/s, 0 when unknown). When every segment is taken, the one that
    /// would finish last is split so that both connections finish together:
    /// a faster newcomer takes more than half. Without `split`, only a
    /// free segment is taken.
    pub fn claim_by(
        &mut self,
        worker: usize,
        source: usize,
        rate: impl Fn(usize) -> f64,
        split: bool,
    ) -> Option<usize> {
        let free = |clean: bool| {
            (0..self.segments.len())
                .filter(|&i| {
                    let s = &self.segments[i];
                    s.owner.is_none() && s.remaining() > 0 && !(clean && s.avoid.contains(&source))
                })
                .max_by_key(|&i| self.segments[i].remaining())
        };
        let free = free(true).or_else(|| free(false));
        if let Some(i) = free {
            self.segments[i].owner = Some(worker);
            self.segments[i].source = Some(source);
            return Some(i);
        }
        if !split {
            return None;
        }
        let known = |s: &Segment| s.source.map(&rate).filter(|r| *r > 0.0);
        // The longest to finish: remaining bytes over its connection's
        // speed (all alike when speeds are unknown).
        let left = |s: &Segment| s.remaining() as f64 / known(s).unwrap_or(1.0);
        // Worth splitting: big enough, or (speed known) slow enough to finish
        // that a second connection pays for its new request.
        let floor = |s: &Segment| match known(s) {
            Some(_) => MIN_PART.min(self.min_split),
            None => self.min_split,
        };
        let worth = |s: &Segment| {
            s.remaining() >= 2 * floor(s)
                && known(s).is_none_or(|r| s.remaining() as f64 / r >= STEAL_SECS)
        };
        let victim = (0..self.segments.len())
            .filter(|&i| worth(&self.segments[i]))
            .max_by(|&a, &b| left(&self.segments[a]).total_cmp(&left(&self.segments[b])))?;
        let mine = Some(rate(source)).filter(|r| *r > 0.0);
        let v = &self.segments[victim];
        let rem = v.remaining();
        let min = floor(v);
        // The share the victim keeps, in proportion to the two speeds.
        let keep = match (known(v), mine) {
            (Some(theirs), Some(mine)) => (rem as f64 * theirs / (theirs + mine)) as u64,
            _ => rem / 2,
        }
        .clamp(min, rem - min);
        let v = &mut self.segments[victim];
        let mid = v.pos + keep;
        let tail = Segment {
            pos: mid,
            end: v.end,
            owner: Some(worker),
            source: Some(source),
            avoid: v.avoid.clone(),
        };
        v.end = mid; // the victim's connection stops here
        self.segments.push(tail);
        Some(self.segments.len() - 1)
    }

    /// Queue `[pos, end)` to be downloaded (again), e.g. a piece that failed
    /// its hash check; `avoid` lists the sources that sent the bad data. The
    /// range must not overlap any unfinished segment.
    pub fn add(&mut self, pos: u64, end: u64, avoid: Vec<usize>) {
        if end > pos {
            self.segments.push(Segment {
                pos,
                end,
                owner: None,
                source: None,
                avoid,
            });
        }
    }

    /// Roughly how many new connections could get work right now: free
    /// segments, plus segments big enough to give half away.
    pub fn claimable(&self) -> usize {
        self.segments
            .iter()
            .filter(|s| {
                s.remaining() > 0 && (s.owner.is_none() || s.remaining() >= 2 * self.min_split)
            })
            .count()
    }

    pub fn release(&mut self, id: usize) {
        self.segments[id].owner = None;
    }

    pub fn get(&self, id: usize) -> &Segment {
        &self.segments[id]
    }

    pub fn get_mut(&mut self, id: usize) -> &mut Segment {
        &mut self.segments[id]
    }

    pub fn remaining_bytes(&self) -> u64 {
        self.segments.iter().map(Segment::remaining).sum()
    }

    /// Unfinished ranges, for the resume file.
    pub fn remaining_ranges(&self) -> Vec<(u64, u64)> {
        self.segments
            .iter()
            .filter(|s| s.remaining() > 0)
            .map(|s| (s.pos, s.end))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every byte of 0..size is in exactly one segment.
    fn assert_exact_cover(s: &Schedule, size: u64) {
        let mut ranges = s.remaining_ranges();
        ranges.sort();
        let mut expect = 0;
        for (p, e) in ranges {
            assert_eq!(p, expect, "gap or overlap at {p}");
            expect = e;
        }
        assert_eq!(expect, size);
    }

    #[test]
    fn split_covers_the_file_exactly() {
        for (size, parts) in [(100, 8), (7, 3), (1, 4), (1 << 20, 8), (10, 10)] {
            let s = Schedule::split(size, parts, 1);
            assert_exact_cover(&s, size);
            assert!(s.segments.len() <= parts);
        }
    }

    #[test]
    fn claims_free_segments_before_stealing() {
        let mut s = Schedule::split(1000, 2, 10);
        let a = s.claim(0, 0).unwrap();
        let b = s.claim(1, 0).unwrap();
        assert_ne!(a, b);
        assert_eq!(s.segments.len(), 2, "no split while free segments exist");
    }

    #[test]
    fn steals_half_of_the_largest_segment() {
        let mut s = Schedule::split(1000, 2, 10);
        s.claim(0, 0);
        s.claim(1, 0);
        s.get_mut(0).pos = 100; // worker 0 has 400 left, worker 1 has 500
        let c = s.claim(2, 0).unwrap();
        assert_eq!(
            s.get(c),
            &Segment {
                pos: 750,
                end: 1000,
                owner: Some(2),
                source: Some(0),
                avoid: vec![],
            }
        );
        assert_eq!(s.get(1).end, 750);
        s.get_mut(0).pos = 0; // put back the bytes we pretended to download
        assert_exact_cover(&s, 1000);
    }

    #[test]
    fn a_faster_connection_takes_a_bigger_share() {
        // Source 0 sends 1 unit/s a connection, source 1 sends 3.
        let rate = |s: usize| if s == 0 { 1.0 } else { 3.0 };
        let mut s = Schedule::split(1000, 1, 10);
        s.claim_by(0, 0, rate, true);
        let c = s.claim_by(1, 1, rate, true).unwrap();
        // The slow one keeps a quarter, so both finish together.
        assert_eq!(s.get(0).end, 250);
        assert_eq!((s.get(c).pos, s.get(c).end), (250, 1000));
        assert_exact_cover(&s, 1000);
    }

    #[test]
    fn takes_only_free_segments_when_told_not_to_split() {
        let mut s = Schedule::split(1000, 2, 10);
        let a = s.claim(0, 0).unwrap();
        let b = s.claim(1, 0).unwrap();
        assert!(s.claim_by(2, 0, |_| 0.0, false).is_none());
        s.release(a);
        assert_eq!(s.claim_by(2, 0, |_| 0.0, false), Some(a));
        assert_ne!(a, b);
    }

    #[test]
    fn splits_the_segment_that_would_finish_last() {
        let rate = |s: usize| if s == 0 { 1.0 } else { 4.0 };
        let mut s = Schedule::split(1000, 2, 10);
        let slow = s.claim_by(0, 0, rate, true).unwrap(); // 500 bytes at 1/s: 500 s
        let fast = s.claim_by(1, 1, rate, true).unwrap(); // 500 bytes at 4/s: 125 s
        s.get_mut(slow).pos += 200; // 300 left at 1/s still outlasts 500 at 4/s
        let end = s.get(slow).end;
        let c = s.claim_by(2, 1, rate, true).unwrap();
        assert_eq!(s.get(c).end, end, "took from the slow one's segment");
        assert_eq!(
            s.get(fast).remaining(),
            500,
            "the fast one kept all of its own"
        );
        s.get_mut(slow).pos -= 200;
        assert_exact_cover(&s, 1000);
    }

    #[test]
    fn stops_splitting_small_segments() {
        // 30 bytes left is less than two halves of min_split 20: not worth a new connection.
        let mut s = Schedule::split(30, 1, 20);
        s.claim(0, 0);
        assert_eq!(s.claim(1, 0), None);
        // 40 bytes is exactly two halves of 20: split.
        let mut s = Schedule::split(40, 1, 20);
        s.claim(0, 0);
        assert_eq!(s.claim(1, 0).map(|i| s.get(i).pos), Some(20));
    }

    #[test]
    fn resume_drops_finished_ranges() {
        let s = Schedule::from_ranges([(0, 10), (20, 20), (30, 40)], 1);
        assert_eq!(s.remaining_ranges(), vec![(0, 10), (30, 40)]);
        assert_eq!(s.remaining_bytes(), 20);
    }

    #[test]
    fn requeued_ranges_are_claimed_again() {
        let mut s = Schedule::split(100, 1, 10);
        let id = s.claim(0, 0).unwrap();
        s.get_mut(id).pos = 100; // all downloaded
        s.release(id);
        assert_eq!(s.claim(0, 0), None);
        s.add(40, 60, vec![]); // a piece failed its hash check
        assert_eq!(s.remaining_ranges(), vec![(40, 60)]);
        let id = s.claim(1, 0).unwrap();
        assert_eq!((s.get(id).pos, s.get(id).end), (40, 60));
    }

    #[test]
    fn sources_avoid_ranges_they_damaged() {
        let mut s = Schedule::from_ranges([(0, 100)], 10);
        s.add(100, 300, vec![1]); // source 1 sent a bad copy of this range
                                  // Source 1 gets the smaller clean segment, source 0 the larger one.
        let a = s.claim(0, 1).unwrap();
        assert_eq!(s.get(a).pos, 0);
        let b = s.claim(1, 0).unwrap();
        assert_eq!(s.get(b).pos, 100);
        // A stolen half keeps the list.
        let c = s.claim(2, 2).unwrap();
        assert_eq!(s.get(c).avoid, vec![1]);
        assert_eq!(
            s.claimable(),
            3,
            "two halves big enough to split, plus the 0..100 tail"
        );
    }
}
