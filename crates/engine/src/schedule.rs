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
/// A small segment that needs more than this many seconds is worth opening a
/// new connection for all the same.
const LONG_SECS: f64 = 5.0;
/// What a new request costs before its data flows, in seconds.
const REQUEST_SECS: f64 = 0.5;
/// How often a connection's own speed is worked out, in seconds.
const RATE_WINDOW: f64 = 0.5;
/// A connection that has sent nothing for this many seconds, or hasn't
/// answered its request for that long, counts as stuck. Doubled each time its
/// part changes hands, so a server that is just slow to answer gets there.
const STUCK_SECS: f64 = 2.0;
/// An answer that takes this many times as long as the server's usual one
/// isn't just slow.
const LATE: f64 = 2.0;
/// When data is waited for: a connection that gets there within this many
/// seconds is left to it…
const SOON_SECS: f64 = 0.7;
/// …one that is there has this many seconds of work to itself before the
/// next takes over, which gets this much more, and so on…
const STEP_SECS: f64 = 0.6;
/// …up to this many…
const AHEAD_SECS: f64 = 3.0;
/// …but at least and at most this much.
const MIN_AHEAD: u64 = 192 * 1024;
const MAX_AHEAD: u64 = 16 * 1024 * 1024;
/// Finished connections stay near for this long after data was waited for.
const WATCHED_SECS: f64 = 3.0;
/// No help is needed further ahead than this.
const FAR_AHEAD: u64 = 128 * 1024 * 1024;
/// The longest an answer can count as usual, in seconds.
const SLOWEST_ANSWER: f64 = 10.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub pos: u64,
    pub end: u64,
    pub owner: Option<usize>,
    /// The source the owner downloads it from.
    pub source: Option<usize>,
    /// The server agreed to send it to the owner.
    accepted: bool,
    /// Sources that already sent damaged data for this range.
    pub avoid: Vec<usize>,
    pace: Pace,
}

/// How fast a segment's connection is.
#[derive(Debug, Clone, Default, PartialEq)]
struct Pace {
    /// Bytes/s, smoothed (None until measured).
    rate: Option<f64>,
    /// Where it was when that was last worked out, and when.
    mark: Option<(u64, f64)>,
    /// When it last moved, or was given to its connection.
    moved: f64,
    /// It has moved since it was given to its connection.
    answered: bool,
    /// How often the rest was taken from a connection that was stuck or far
    /// slower than the others.
    handed_over: u32,
}

impl Segment {
    pub fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.pos)
    }

    /// Its connection's speed: its own once measured, 0 when it's stuck,
    /// `usual` (the source's average) before that. None when unknown.
    /// `answer` is how many seconds the source usually takes to answer.
    fn rate(&self, usual: f64, answer: f64, now: f64) -> Option<f64> {
        let patience = if self.pace.answered {
            STUCK_SECS
        } else {
            STUCK_SECS.max(answer * LATE)
        } * f64::from(1u32 << self.pace.handed_over.min(6));
        if usual > 0.0 && now - self.pace.moved > patience {
            return Some(0.0);
        }
        self.pace.rate.or((usual > 0.0).then_some(usual))
    }
}

/// How to give a new connection part of a segment that has one already.
enum Share {
    /// The old connection keeps this many bytes; the new one gets the rest.
    Split(u64),
    /// The new connection gets all of it.
    Whole,
}

#[derive(Debug)]
pub struct Schedule {
    segments: Vec<Segment>,
    /// Never split a segment into halves smaller than this.
    min_split: u64,
    /// How long each source takes to answer a request, in seconds, smoothed
    /// (0: not known yet).
    answers: Vec<f64>,
    /// Where the free segment starts that goes to the next connection.
    first: Option<u64>,
    /// Data was waited for from here on, and when.
    watched: Option<(u64, f64)>,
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
                accepted: false,
                avoid: Vec::new(),
                pace: Pace::default(),
            })
            .collect();
        Schedule {
            segments,
            min_split,
            answers: Vec::new(),
            first: None,
            watched: None,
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
                accepted: false,
                avoid: Vec::new(),
                pace: Pace::default(),
            })
            .collect();
        Schedule {
            segments,
            min_split,
            answers: Vec::new(),
            first: None,
            watched: None,
        }
    }

    /// Give `worker`, which downloads from `source`, something to download:
    /// an unclaimed segment (preferring ones `source` has not sent damaged
    /// data for) or, if every segment is taken, the second half of the
    /// largest one.
    #[cfg(test)]
    pub fn claim(&mut self, worker: usize, source: usize) -> Option<usize> {
        self.claim_by(worker, source, |_| 0.0, Some(0.0), 0.0)
    }

    /// [`claim`](Self::claim), knowing how fast one connection to each source
    /// usually is (bytes/s, 0 when unknown) and the time `now` in seconds.
    /// When every segment is taken, the one that would finish last is split
    /// so that both connections finish together: a faster newcomer takes more
    /// than half, and all of it from a connection that is stuck or crawls.
    /// Only one that needs more than `split` seconds, or the rest of one whose
    /// connection is stuck or crawls; with None, none of the others.
    pub fn claim_by(
        &mut self,
        worker: usize,
        source: usize,
        rate: impl Fn(usize) -> f64,
        split: Option<f64>,
        now: f64,
    ) -> Option<usize> {
        if self
            .first
            .is_none_or(|p| self.next_free(p, source).is_none())
        {
            // Stay where someone watches, instead of going back far away.
            let watched = self.watched.filter(|w| now - w.1 < WATCHED_SECS);
            self.first = watched.and_then(|w| self.make_room(w.0));
        }
        let first = self.first.and_then(|pos| self.next_free(pos, source));
        if first.is_some() {
            self.first = None;
        }
        let free = first
            .or_else(|| self.free(Some(source)))
            .or_else(|| self.free(None));
        if let Some(i) = free {
            let s = &mut self.segments[i];
            s.owner = Some(worker);
            s.source = Some(source);
            s.accepted = false;
            s.pace = Pace {
                moved: now,
                handed_over: s.pace.handed_over,
                ..Pace::default()
            };
            return Some(i);
        }
        let mine = Some(rate(source)).filter(|r| *r > 0.0);
        let answer = self.answer(source);
        let (victim, share, _) = (0..self.segments.len())
            .filter_map(|i| {
                let (share, left) = self.share(&self.segments[i], &rate, mine, answer, now)?;
                let taken = matches!(share, Share::Whole) || split.is_some_and(|secs| left > secs);
                taken.then_some((i, share, left))
            })
            .max_by(|a, b| a.2.total_cmp(&b.2))?;
        let v = &mut self.segments[victim];
        let (mid, handed_over) = match share {
            Share::Split(keep) => (v.pos + keep, 0),
            Share::Whole => (v.pos, v.pace.handed_over + 1),
        };
        let tail = Segment {
            pos: mid,
            end: v.end,
            owner: Some(worker),
            source: Some(source),
            accepted: false,
            avoid: v.avoid.clone(),
            pace: Pace {
                moved: now,
                handed_over,
                ..Pace::default()
            },
        };
        v.end = mid; // the victim's connection stops here
        self.segments.push(tail);
        Some(self.segments.len() - 1)
    }

    /// The free segment to start with, leaving out those that `not_from` sent
    /// damaged data for. A connection can run on into free segments right
    /// after its own ([`run_on`](Self::run_on)), so the next one starts far
    /// from the others: in the middle of the longest stretch that one has
    /// before it, or at the beginning of a stretch that none leads to.
    fn free(&self, not_from: Option<usize>) -> Option<usize> {
        let mut free: Vec<usize> = (0..self.segments.len())
            .filter(|&i| {
                let s = &self.segments[i];
                let bad = not_from.is_some_and(|source| s.avoid.contains(&source));
                s.owner.is_none() && s.remaining() > 0 && !bad
            })
            .collect();
        free.sort_by_key(|&i| self.segments[i].pos);
        let seg = |i: usize| &self.segments[i];
        let mut best: Option<(u64, usize)> = None;
        for stretch in free.chunk_by(|&a, &b| seg(a).end == seg(b).pos) {
            let (start, end) = (seg(stretch[0]).pos, seg(stretch[stretch.len() - 1]).end);
            let mut taken = self.segments.iter().filter(|s| s.owner.is_some());
            let (first, gain) = match taken.find(|s| s.end == start && s.remaining() > 0) {
                Some(before) => {
                    let middle = before.pos + (end - before.pos) / 2;
                    let far = stretch.iter().min_by_key(|&&i| seg(i).pos.abs_diff(middle));
                    (*far.unwrap_or(&stretch[0]), end - middle)
                }
                None => (stretch[0], end - start),
            };
            if best.is_none_or(|(most, _)| gain > most) {
                best = Some((gain, first));
            }
        }
        best.map(|(_, i)| i)
    }

    /// Where the free stretch right after segment `id` ends, for a connection
    /// to `source`: the end of `id` itself when nothing after it is free.
    pub fn stretch_end(&self, id: usize, source: usize) -> u64 {
        let mut end = self.segments[id].end;
        while let Some(i) = self.next_free(end, source) {
            end = self.segments[i].end;
        }
        end
    }

    /// Where the missing data after segment `id` ends, whoever is getting it.
    pub fn missing_end(&self, id: usize) -> u64 {
        let mut end = self.segments[id].end;
        let next = |pos| {
            let mut rest = self.segments.iter();
            rest.find(|s| s.pos == pos && s.remaining() > 0)
        };
        while let Some(s) = next(end) {
            end = s.end;
        }
        end
    }

    /// How many bytes from `pos` on aren't missing, up to `size`.
    pub fn ready(&self, pos: u64, size: u64) -> u64 {
        let missing = self.segments.iter().filter(|s| s.remaining() > 0);
        let next = missing.filter(|s| s.end > pos).map(|s| s.pos).min();
        next.unwrap_or(size).max(pos) - pos
    }

    /// Someone waits for the data at `pos` and what follows (a video is
    /// played while it downloads): have it fetched next, by the connection
    /// that works furthest from there. One that already fetches it gets help
    /// just ahead instead. Asked again while that isn't enough, this brings
    /// one connection after another to where the data is needed.
    pub fn fetch_first(&mut self, pos: u64, now: f64) {
        self.watched = Some((pos, now));
        let at = |s: &Segment| s.pos <= pos && pos < s.end && s.remaining() > 0;
        if self.segments.iter().any(|s| {
            let asked = !s.accepted && now - s.pace.moved < STUCK_SECS;
            s.owner.is_some() && s.pos == pos && at(s) && asked
        }) {
            return; // on its way
        }
        let Some(start) = self.make_room(pos) else {
            return;
        };
        self.first = Some(start);
        // The one to do it: whoever works furthest from there. What is
        // before it was skipped, so that is needed last of all.
        let far = |s: &Segment| match s.pos.checked_sub(pos) {
            Some(d) => d,
            None => u64::MAX - s.pos,
        };
        let busy = self.segments.iter_mut();
        let busy = busy.filter(|s| s.owner.is_some() && s.remaining() > 0 && !at(s));
        let Some(s) = busy.max_by_key(|s| far(s)) else {
            return;
        };
        if far(s) <= start - pos {
            return; // all of them are where the data is needed
        }
        let (pos, end, avoid) = (s.pos, s.end, s.avoid.clone());
        s.end = pos; // its connection stops here, and asks for new work
        self.add(pos, end, avoid);
    }

    /// The next piece to fetch for someone who waits at `pos`: where a free
    /// segment starts, made by cutting one where needed. Goes along what's
    /// missing from there on, to where nobody is working yet.
    fn make_room(&mut self, pos: u64) -> Option<u64> {
        let mut from = pos;
        let mut secs: f64 = 0.0;
        while from <= pos + FAR_AHEAD {
            let missing = self.segments.iter().enumerate();
            let missing = missing.filter(|(_, s)| s.remaining() > 0 && s.end > from);
            let (i, s) = missing.min_by_key(|(_, s)| s.pos)?;
            from = from.max(s.pos);
            if s.owner.is_none() {
                if s.pos < from {
                    self.cut(i, from);
                }
                return Some(from);
            }
            let rate = s.pace.rate.unwrap_or(0.0);
            if from - s.pos > (rate * SOON_SECS) as u64 {
                self.cut(i, from);
                return Some(from);
            }
            // This one's own piece ends where the next connection starts. The
            // first are short, so there is soon something to go on with.
            secs = (secs + STEP_SECS).min(AHEAD_SECS);
            let piece = |secs: f64| ((rate * secs) as u64).clamp(MIN_AHEAD, MAX_AHEAD);
            if s.end > from + piece(AHEAD_SECS) + MIN_AHEAD {
                let own = from + piece(secs);
                self.cut(i, own);
                return Some(own);
            }
            from = s.end;
        }
        None
    }

    /// Make the part of segment `i` from `pos` on one of its own, free.
    fn cut(&mut self, i: usize, pos: u64) {
        let s = &mut self.segments[i];
        let (end, avoid) = (s.end, s.avoid.clone());
        s.end = pos;
        self.add(pos, end, avoid);
    }

    /// The server agreed to send segment `id` to the connection that has it.
    pub fn accept(&mut self, id: usize) {
        self.segments[id].accepted = true;
    }

    fn next_free(&self, pos: u64, source: usize) -> Option<usize> {
        self.next(pos, source, |s| s.owner.is_none())
    }

    fn next(&self, pos: u64, source: usize, fits: impl Fn(&Segment) -> bool) -> Option<usize> {
        self.segments.iter().position(|s| {
            s.pos == pos && s.remaining() > 0 && !s.avoid.contains(&source) && fits(s)
        })
    }

    /// Let the connection to `source` that finished segment `id` go on with
    /// the one right after it, if that ends by `reach`: data it asked for
    /// already, so it saves a request. That one is free, or was given to
    /// another connection whose request has no answer yet and may be refused.
    /// Returns whether it can.
    pub fn run_on(&mut self, id: usize, source: usize, reach: u64) -> bool {
        // Unless data is waited for elsewhere: this connection is to get it.
        let first = self.first.filter(|&pos| pos != self.segments[id].end);
        if first.is_some_and(|pos| self.next_free(pos, source).is_some()) {
            return false;
        }
        // What was taken from a connection that is too slow stays taken.
        let unanswered = |s: &Segment| !s.accepted && s.pace.handed_over == 0;
        let next = self.next(self.segments[id].end, source, |s| {
            s.owner.is_none() || unanswered(s)
        });
        let Some(next) = next.filter(|&i| i != id && self.segments[i].end <= reach) else {
            return false;
        };
        let next = &mut self.segments[next];
        let (end, avoid) = (next.end, std::mem::take(&mut next.avoid));
        next.pos = end;
        let s = &mut self.segments[id];
        s.end = end;
        for source in avoid {
            if !s.avoid.contains(&source) {
                s.avoid.push(source);
            }
        }
        true
    }

    /// How many seconds `source` usually takes to answer (0: not known yet).
    pub fn answer(&self, source: usize) -> f64 {
        self.answers.get(source).copied().unwrap_or(0.0)
    }

    /// Whether a new connection of speed `mine`, whose data starts to come
    /// after `answer` seconds, should get some of `s`, which has a connection
    /// already, and how many seconds that one still needs.
    fn share(
        &self,
        s: &Segment,
        rate: &impl Fn(usize) -> f64,
        mine: Option<f64>,
        answer: f64,
        now: f64,
    ) -> Option<(Share, f64)> {
        let rem = s.remaining();
        if rem == 0 {
            return None;
        }
        let known = s
            .source
            .and_then(|src| s.rate(rate(src), self.answer(src), now));
        let Some(theirs) = known else {
            // Speeds unknown: halves, if they're big enough.
            return (rem >= 2 * self.min_split).then_some((Share::Split(rem / 2), rem as f64));
        };
        let left = rem as f64 / theirs.max(1.0);
        if left < STEAL_SECS.max(answer) {
            return None; // done before a new connection gets going
        }
        let part = MIN_PART.min(self.min_split);
        let Some(mine) = mine else {
            return (rem >= 2 * part).then_some((Share::Split(rem / 2), left));
        };
        // The share the victim keeps so that both finish together: in
        // proportion to the two speeds, and what it gets done meanwhile.
        let keep = ((rem as f64 + mine * answer) * theirs / (theirs + mine)) as u64;
        let keep = keep.min(rem);
        if keep >= part && rem - keep >= part {
            return Some((Share::Split(keep), left));
        }
        // Too little to share. Take it all if that is much sooner, more
        // clearly so each time it changes hands.
        let alone = REQUEST_SECS.max(answer) + rem as f64 / mine;
        let times = f64::from(2u32 << s.pace.handed_over.min(6));
        if left > times * alone {
            return Some((Share::Whole, left));
        }
        (rem >= 2 * part).then(|| (Share::Split(keep.clamp(part, rem - part)), left))
    }

    /// Work out each connection's speed; called a few times a second.
    pub fn measure(&mut self, now: f64) {
        for s in &mut self.segments {
            if s.owner.is_none() || s.remaining() == 0 {
                continue;
            }
            let Some((pos, at)) = s.pace.mark else {
                s.pace.mark = Some((s.pos, now));
                continue;
            };
            if s.pos > pos {
                if let Some(src) = s.source.filter(|_| !s.pace.answered) {
                    let took = (now - s.pace.moved).clamp(0.0, SLOWEST_ANSWER);
                    if self.answers.len() <= src {
                        self.answers.resize(src + 1, 0.0);
                    }
                    let usual = &mut self.answers[src];
                    *usual = if *usual > 0.0 {
                        // One that hung for long says little about the rest.
                        0.7 * *usual + 0.3 * took.min(2.0 * *usual + 0.5)
                    } else {
                        took
                    };
                }
                s.pace.answered = true;
                s.pace.moved = now;
            }
            if now - at < RATE_WINDOW {
                continue;
            }
            // Before its first data it waits for the answer: no speed yet.
            if s.pos > pos || s.pace.rate.is_some() {
                let r = (s.pos - pos) as f64 / (now - at);
                s.pace.rate = Some(s.pace.rate.map_or(r, |old| 0.5 * old + 0.5 * r));
            }
            s.pace.mark = Some((s.pos, now));
        }
    }

    /// Count every connection as just as fast as the others.
    pub fn forget_pace(&mut self, now: f64) {
        for s in &mut self.segments {
            s.pace.moved = now;
            s.pace.mark = None;
            s.pace.rate = None;
        }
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
                accepted: false,
                avoid,
                pace: Pace::default(),
            });
        }
    }

    /// Roughly how many new connections to `source` could get work right now:
    /// free segments, plus segments that have some to give away.
    pub fn claimable(&self, source: usize, rate: impl Fn(usize) -> f64, now: f64) -> usize {
        let mine = Some(rate(source)).filter(|r| *r > 0.0);
        let answer = self.answer(source);
        self.segments
            .iter()
            .filter(|s| {
                s.remaining() > 0
                    && (s.owner.is_none()
                        || match self.share(s, &rate, mine, answer, now) {
                            Some((Share::Whole, _)) => true,
                            Some((Share::Split(_), left)) => {
                                s.remaining() >= 2 * self.min_split || left > LONG_SECS
                            }
                            None => false,
                        })
            })
            .count()
    }

    pub fn release(&mut self, id: usize) {
        self.segments[id].owner = None;
        self.segments[id].accepted = false;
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
                accepted: false,
                avoid: vec![],
                pace: Pace::default(),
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
        s.claim_by(0, 0, rate, Some(0.0), 0.0);
        let c = s.claim_by(1, 1, rate, Some(0.0), 0.0).unwrap();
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
        assert!(s.claim_by(2, 0, |_| 0.0, None, 0.0).is_none());
        s.release(a);
        assert_eq!(s.claim_by(2, 0, |_| 0.0, None, 0.0), Some(a));
        assert_ne!(a, b);
    }

    #[test]
    fn splits_the_segment_that_would_finish_last() {
        let rate = |s: usize| if s == 0 { 1.0 } else { 4.0 };
        let mut s = Schedule::split(1000, 2, 10);
        let slow = s.claim_by(0, 0, rate, Some(0.0), 0.0).unwrap(); // 500 bytes at 1/s: 500 s
        let fast = s.claim_by(1, 1, rate, Some(0.0), 0.0).unwrap(); // 500 bytes at 4/s: 125 s
        s.get_mut(slow).pos += 200; // 300 left at 1/s still outlasts 500 at 4/s
        let end = s.get(slow).end;
        let c = s.claim_by(2, 1, rate, Some(0.0), 0.0).unwrap();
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

    /// Runs the clock from `from` to `to` seconds, segment `i` receiving
    /// `rates[i]` bytes/s.
    fn run(s: &mut Schedule, from: f64, to: f64, rates: &[(usize, u64)]) {
        let steps = ((to - from) / 0.25).round() as u64;
        for k in 1..=steps {
            for &(i, r) in rates {
                s.segments[i].pos = (s.segments[i].pos + r / 4).min(s.segments[i].end);
            }
            s.measure(from + k as f64 * 0.25);
        }
    }

    #[test]
    fn a_stuck_connection_loses_all_its_work() {
        const MB: u64 = 1_000_000;
        let usual = |_: usize| 1e6;
        let mut s = Schedule::split(4 * MB, 2, 512 * 1024);
        let a = s.claim_by(0, 0, usual, Some(0.0), 0.0).unwrap();
        let b = s.claim_by(1, 0, usual, Some(0.0), 0.0).unwrap();
        // `a` sends 1.9 MB and stops; `b` finishes.
        run(&mut s, 0.0, 2.0, &[(a, 950_000), (b, MB)]);
        s.release(b);
        assert_eq!(s.claim_by(2, 0, usual, Some(0.0), 2.0), None, "nearly done");
        run(&mut s, 2.0, 5.0, &[]);
        assert_eq!(s.claimable(0, usual, 5.0), 1);
        let c = s.claim_by(2, 0, usual, Some(0.0), 5.0).unwrap();
        assert_eq!(s.get(a).remaining(), 0);
        assert_eq!(s.get(c).remaining(), 100_000);
        // The newcomer isn't stuck itself just because it waits for an answer,
        // and gets longer than the first one did.
        run(&mut s, 5.0, 8.0, &[]);
        assert_eq!(s.claim_by(3, 0, usual, Some(0.0), 8.0), None);
        run(&mut s, 8.0, 10.0, &[]);
        assert!(s.claim_by(3, 0, usual, Some(0.0), 10.0).is_some());
    }

    #[test]
    fn a_server_that_is_slow_to_answer_is_not_taken_for_a_stuck_one() {
        const MB: u64 = 1_000_000;
        let usual = |_| 1e6;
        // Connections 0 and 1 are answered after 3 seconds.
        let mut s = Schedule::split(40 * MB, 4, 100_000);
        let a = s.claim_by(0, 0, usual, Some(0.0), 0.0).unwrap();
        let b = s.claim_by(1, 0, usual, Some(0.0), 0.0).unwrap();
        s.measure(0.1);
        s.get_mut(a).pos += 100_000;
        s.get_mut(b).pos += 100_000;
        s.measure(3.0);
        // 2 and 3 have been waiting for 2.9: no reason to take their parts.
        s.claim_by(2, 0, usual, Some(0.0), 3.0).unwrap();
        s.claim_by(3, 0, usual, Some(0.0), 3.0).unwrap();
        s.get_mut(a).pos = s.get(a).end;
        s.get_mut(b).pos = s.get(b).end;
        let c = s.claim_by(4, 0, usual, Some(0.0), 5.9).unwrap();
        // The other one works alone for 3 seconds: 6.5 of 10 MB stay with it.
        assert_eq!(s.get(c).remaining(), 3_500_000);
        // Nor is there a point in splitting what is done in under 3 seconds.
        let mut s = Schedule::split(2 * MB, 1, 100_000);
        s.answers = vec![3.0];
        s.claim_by(0, 0, usual, Some(0.0), 0.0).unwrap();
        assert_eq!(s.claim_by(1, 0, usual, Some(0.0), 0.0), None);
        assert_eq!(s.claimable(0, usual, 0.0), 0);
    }

    #[test]
    fn a_small_segment_that_takes_long_gets_a_new_connection() {
        // 600 KB left at 8 KB/s, and no connection was ever faster.
        let mut s = Schedule::split(600_000, 1, 512 * 1024);
        s.claim_by(0, 0, |_| 8e3, Some(0.0), 0.0).unwrap();
        assert_eq!(s.claimable(0, |_| 8e3, 0.0), 1);
        assert_eq!(s.claimable(0, |_| 1e6, 0.0), 0, "soon done");
    }

    #[test]
    fn a_crawling_connection_loses_its_work_even_when_nothing_is_split() {
        const MB: u64 = 1_000_000;
        let usual = |_: usize| 1e6;
        let mut s = Schedule::split(8 * MB, 2, 512 * 1024);
        let a = s.claim_by(0, 0, usual, Some(0.0), 0.0).unwrap();
        let b = s.claim_by(1, 0, usual, Some(0.0), 0.0).unwrap();
        run(&mut s, 0.0, 2.0, &[(a, 8_000), (b, MB)]);
        s.claim_by(2, 0, usual, None, 2.0).unwrap();
        assert_eq!(s.get(a).remaining(), 0);
        assert_eq!(s.claim_by(3, 0, usual, None, 2.0), None, "b is fine");
    }

    #[test]
    fn a_crawling_connection_loses_its_work_but_a_normal_one_does_not() {
        const MB: u64 = 1_000_000;
        let usual = |_: usize| 1e6;
        let mut s = Schedule::split(6 * MB, 2, 512 * 1024);
        let a = s.claim_by(0, 0, usual, Some(0.0), 0.0).unwrap();
        let b = s.claim_by(1, 0, usual, Some(0.0), 0.0).unwrap();
        run(&mut s, 0.0, 2.0, &[(a, 8_000), (b, MB)]);
        // Too slow to be worth keeping even a small part of it.
        let end = s.get(a).end;
        let c = s.claim_by(2, 0, usual, Some(0.0), 2.0).unwrap();
        assert_eq!(s.get(a).remaining(), 0);
        assert_eq!(s.get(c).end, end);
        assert_eq!(s.get(b).remaining(), MB, "a normal one keeps its work");
        // One at half speed shares: it keeps a third.
        let mut s = Schedule::split(3 * MB, 1, 512 * 1024);
        let a = s.claim_by(0, 0, usual, Some(0.0), 0.0).unwrap();
        run(&mut s, 0.0, 2.0, &[(a, MB / 2)]);
        s.answers.clear(); // as if the new one started at once
        s.claim_by(1, 0, usual, Some(0.0), 2.0).unwrap();
        let kept = s.get(a).remaining();
        assert!((600_000..740_000).contains(&kept), "kept {kept}");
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
            s.claimable(0, |_| 0.0, 0.0),
            3,
            "two halves big enough to split, plus the 0..100 tail"
        );
    }

    #[test]
    fn a_connection_runs_on_into_free_segments() {
        let mut s = Schedule::split(1600, 16, 1);
        let a = s.claim(0, 0).unwrap();
        assert_eq!(s.get(a).pos, 0);
        // The next one starts in the middle of what lies before the first.
        let b = s.claim(1, 0).unwrap();
        assert_eq!(s.get(b).pos, 800);
        assert_eq!(s.stretch_end(a, 0), 800);
        assert_eq!(s.stretch_end(b, 0), 1600);
        assert_eq!(s.missing_end(a), 1600);
        s.get_mut(a).pos = 100;
        assert!(!s.run_on(a, 0, 150), "past what it asked for");
        assert!(s.run_on(a, 0, 1600));
        assert_eq!((s.get(a).pos, s.get(a).end), (100, 200));
        for _ in 0..6 {
            s.get_mut(a).pos = s.get(a).end;
            assert!(s.run_on(a, 0, 1600));
        }
        s.get_mut(a).pos = 800;
        s.accept(b);
        assert!(!s.run_on(a, 0, 1600), "the other connection has the next");
        s.get_mut(a).pos = 750;
        s.get_mut(b).pos = 850;
        let mut ranges = s.remaining_ranges();
        ranges.sort();
        assert_eq!(ranges[..3], [(750, 800), (850, 900), (900, 1000)]);
    }

    #[test]
    fn a_connection_keeps_what_it_asked_for_until_another_gets_it() {
        let mut s = Schedule::split(1000, 1, 1);
        let a = s.claim(0, 0).unwrap();
        s.accept(a);
        let b = s.claim(1, 0).unwrap();
        assert_eq!((s.get(a).end, s.get(b).pos), (500, 500));
        // The answer isn't there yet when the first one gets to the split.
        s.get_mut(a).pos = 500;
        assert!(s.run_on(a, 0, 1000));
        assert_eq!((s.get(a).end, s.get(b).remaining()), (1000, 0));
        // Once it's accepted, it stays with the new one.
        let c = s.claim(2, 0).unwrap();
        s.accept(c);
        s.get_mut(a).pos = s.get(a).end;
        assert!(!s.run_on(a, 0, 1000));
    }

    #[test]
    fn a_connection_does_not_run_on_into_what_its_source_damaged() {
        let mut s = Schedule::split(100, 1, 1);
        let a = s.claim(0, 0).unwrap();
        s.get_mut(a).pos = 100;
        s.add(100, 200, vec![0]);
        assert_eq!(s.stretch_end(a, 0), 100);
        assert!(!s.run_on(a, 0, 200));
        assert!(s.run_on(a, 1, 200));
        assert_eq!(s.get(a).avoid, [0]);
    }

    #[test]
    fn says_how_much_is_ready() {
        let mut s = Schedule::from_ranges([(100, 200), (300, 400)], 1);
        assert_eq!(s.ready(0, 1000), 100);
        assert_eq!(s.ready(100, 1000), 0);
        assert_eq!(s.ready(150, 1000), 0);
        assert_eq!(s.ready(250, 1000), 50);
        assert_eq!(s.ready(400, 1000), 600);
        s.claim(0, 0);
        s.get_mut(0).pos = 150;
        assert_eq!(s.ready(120, 1000), 30);
    }

    const MB: u64 = 1024 * 1024;

    /// Every byte of 0..size that isn't done is in exactly one segment.
    fn assert_no_overlap(s: &Schedule) {
        let mut ranges = s.remaining_ranges();
        ranges.sort();
        for w in ranges.windows(2) {
            assert!(w[0].1 <= w[1].0, "overlap: {w:?}");
        }
    }

    #[test]
    fn data_waited_for_is_fetched_next_by_the_furthest_connection() {
        let mut s = Schedule::split(400 * MB, 4, MB);
        for w in 0..4 {
            s.claim(w, 0);
        }
        // The end of the file, where a video may keep its index.
        let tail = 400 * MB - 1000;
        s.fetch_first(tail, 10.0);
        // The first one is furthest from there: it asks for work again.
        let idle = s.segments[0].owner.unwrap();
        assert_eq!(s.segments[0].remaining(), 0);
        assert!(!s.run_on(0, 0, 400 * MB), "back to what it left");
        s.release(0);
        let got = s.claim_by(idle, 0, |_| 0.0, None, 10.0).unwrap();
        assert_eq!((s.get(got).pos, s.get(got).end), (tail, 400 * MB));
        assert_exact_cover(&s, 400 * MB);
    }

    #[test]
    fn more_connections_help_while_the_data_is_waited_for() {
        let mut s = Schedule::split(400 * MB, 4, MB);
        for w in 0..4 {
            s.claim(w, 0);
        }
        for t in 1..4 {
            // The first has answered; so have those that came to help.
            for g in s.segments.iter_mut().filter(|g| g.owner.is_some()) {
                g.accepted = true;
            }
            s.fetch_first(0, f64::from(t));
            let i = s
                .segments
                .iter()
                .position(|g| g.owner.is_some() && g.remaining() == 0)
                .expect("one stops");
            let w = s.segments[i].owner.unwrap();
            s.release(i);
            s.claim_by(w, 0, |_| 0.0, None, f64::from(t)).unwrap();
            assert_exact_cover(&s, 400 * MB);
        }
        let near = |g: &&Segment| g.owner.is_some() && g.pos <= 2 * MB;
        assert_eq!(s.segments.iter().filter(near).count(), 4);
        // All are there now: nobody is sent away.
        for g in s.segments.iter_mut() {
            g.accepted = true;
        }
        s.fetch_first(0, 9.0);
        let stopped = |g: &&Segment| g.owner.is_some() && g.remaining() == 0;
        assert_eq!(s.segments.iter().filter(stopped).count(), 0);
        assert_no_overlap(&s);
    }

    #[test]
    fn the_only_connection_goes_where_the_data_is_waited_for() {
        let mut s = Schedule::split(100 * MB, 1, MB);
        s.claim(0, 0);
        s.get_mut(0).pos = MB;
        s.fetch_first(50 * MB, 5.0);
        assert_eq!(s.get(0).remaining(), 0);
        s.release(0);
        let got = s.claim_by(0, 0, |_| 0.0, None, 5.0).unwrap();
        assert_eq!(s.get(got).pos, 50 * MB);
        // What it left is still to be fetched.
        assert_eq!(s.remaining_bytes(), 99 * MB);
        assert_no_overlap(&s);
    }

    #[test]
    fn a_connection_about_to_get_there_is_left_alone() {
        let mut s = Schedule::split(100 * MB, 1, MB);
        s.claim(0, 0);
        s.segments[0].accepted = true;
        s.segments[0].pace.rate = Some(10.0 * MB as f64);
        s.fetch_first(2 * MB, 5.0);
        // Not taken off its work, though someone may get what's further on.
        assert_eq!(s.get(0).pos, 0);
        assert!(s.get(0).end > 2 * MB);
        assert_exact_cover(&s, 100 * MB);
    }
}
