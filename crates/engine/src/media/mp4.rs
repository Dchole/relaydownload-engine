//! Fragmented MP4 (ISO BMFF), as DASH and HLS deliver it: one track per
//! file, in pieces of several seconds (`moof` + `mdat`). Here they're made
//! into an ordinary MP4: one index (`moov`) at the front, then the samples of
//! picture and sound close together.
//!
//! The pieces aren't kept as they are, though that is allowed: players read
//! such a file from front to back, and with seconds of picture before the
//! sound that belongs to it, VLC drops much of both. Many players and editors
//! don't read fragments at all.
//!
//! Sample data is copied untouched.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

type Kind = [u8; 4];

/// A box inside a buffer: its type and where its payload is.
#[derive(Debug, Clone, Copy)]
struct Bx {
    kind: Kind,
    start: usize,
    body: usize,
    end: usize,
}

/// The boxes directly inside `buf[from..to]`.
fn boxes(buf: &[u8], from: usize, to: usize) -> Vec<Bx> {
    let mut out = Vec::new();
    let mut at = from;
    while at + 8 <= to {
        let size32 = u32::from_be_bytes(buf[at..at + 4].try_into().unwrap()) as usize;
        let kind: Kind = buf[at + 4..at + 8].try_into().unwrap();
        let (size, header) = match size32 {
            0 => (to - at, 8),
            1 if at + 16 <= to => (
                u64::from_be_bytes(buf[at + 8..at + 16].try_into().unwrap()) as usize,
                16,
            ),
            n => (n, 8),
        };
        if size < header || at + size > to {
            break;
        }
        out.push(Bx {
            kind,
            start: at,
            body: at + header,
            end: at + size,
        });
        at += size;
    }
    out
}

fn child(buf: &[u8], parent: Bx, kind: &Kind) -> Option<Bx> {
    boxes(buf, parent.body, parent.end)
        .into_iter()
        .find(|b| &b.kind == kind)
}

fn path(buf: &[u8], root: Bx, kinds: &[&Kind]) -> Option<Bx> {
    kinds.iter().try_fold(root, |b, k| child(buf, b, k))
}

fn be32(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn be64(buf: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(buf.get(at..at + 8)?.try_into().ok()?))
}

fn put32(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

fn make_box(kind: &Kind, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

/// A top-level box in a file.
#[derive(Debug, Clone, Copy)]
struct FileBox {
    kind: Kind,
    start: u64,
    size: u64,
}

fn file_boxes(f: &mut BufReader<File>) -> io::Result<Vec<FileBox>> {
    let len = f.get_ref().metadata()?.len();
    let mut out = Vec::new();
    let mut at = 0u64;
    while at + 8 <= len {
        f.seek(SeekFrom::Start(at))?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8])?;
        let size32 = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        let kind: Kind = h[4..8].try_into().unwrap();
        let size = match size32 {
            0 => len - at,
            1 => {
                f.read_exact(&mut h[8..16])?;
                u64::from_be_bytes(h[8..16].try_into().unwrap())
            }
            n => n,
        };
        if size < 8 || at + size > len {
            // A cut-off last box: ignore it.
            break;
        }
        out.push(FileBox {
            kind,
            start: at,
            size,
        });
        at += size;
    }
    Ok(out)
}

fn read_box(f: &mut BufReader<File>, b: FileBox) -> io::Result<Vec<u8>> {
    if b.size > 256 << 20 {
        return Err(io::Error::other("a metadata box is too big"));
    }
    f.seek(SeekFrom::Start(b.start))?;
    let mut buf = vec![0u8; b.size as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// A picture, or a bit of sound.
#[derive(Debug, Clone, Copy)]
struct Sample {
    /// Where it is in the input.
    at: u64,
    size: u32,
    /// When it's decoded, and how much later it's shown, in track units.
    time: u64,
    shift: i32,
    duration: u32,
    /// It can be played from here.
    key: bool,
}

/// One input track.
struct Track {
    file: File,
    /// `moov`, and the `trak` in it.
    moov: Vec<u8>,
    trak: Bx,
    timescale: u32,
    samples: Vec<Sample>,
    /// The time in the track (from its first sample) that is shown first, and
    /// how long after the start of the film that is, in seconds.
    skip: u64,
    delay: f64,
}

impl Track {
    /// From the first sample to the end of the last.
    fn length(&self) -> u64 {
        self.samples
            .last()
            .map_or(0, |s| s.time + s.duration as u64)
    }

    /// When the last picture has been shown: they aren't all shown in the
    /// order they're decoded in.
    fn end(&self) -> u64 {
        let ends = self.samples.iter().map(|s| {
            let shown = s.time.saturating_add_signed(s.shift as i64);
            shown + s.duration as u64
        });
        ends.max().unwrap_or(0)
    }

    fn seconds(&self, units: u64) -> f64 {
        units as f64 / self.timescale as f64
    }
}

/// What a fragment's samples are, where they don't say.
#[derive(Clone, Copy, Default)]
struct Defaults {
    duration: u32,
    size: u32,
    flags: u32,
}

/// "Can't be played from here", in a sample's flags.
const NOT_KEY: u32 = 0x1_0000;

fn open_track(file_path: &Path) -> Result<Track, String> {
    let file = File::open(file_path).map_err(|e| format!("{}: {e}", file_path.display()))?;
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    let mut f = BufReader::with_capacity(1 << 16, file);
    let top = file_boxes(&mut f).map_err(|e| e.to_string())?;
    let moov = top
        .iter()
        .find(|b| &b.kind == b"moov")
        .ok_or("no moov box")?;
    let moov = read_box(&mut f, *moov).map_err(|e| e.to_string())?;
    let root = *boxes(&moov, 0, moov.len()).first().ok_or("bad moov box")?;
    let traks: Vec<Bx> = boxes(&moov, root.body, root.end)
        .into_iter()
        .filter(|b| &b.kind == b"trak")
        .collect();
    let [trak] = traks[..] else {
        return Err(format!("{} tracks where one was expected", traks.len()));
    };
    let mvhd = child(&moov, root, b"mvhd").ok_or("no mvhd box")?;
    let movie_timescale = timescale_of(&moov, mvhd).ok_or("bad mvhd box")?.max(1);
    let mdhd = path(&moov, trak, &[b"mdia", b"mdhd"]).ok_or("no mdhd box")?;
    let timescale = timescale_of(&moov, mdhd).ok_or("bad mdhd box")?.max(1);
    let trex = path(&moov, root, &[b"mvex", b"trex"]);
    let of_trex = |n: usize| trex.and_then(|t| be32(&moov, t.body + 12 + n * 4));
    let defaults = Defaults {
        duration: of_trex(0).unwrap_or(0),
        size: of_trex(1).unwrap_or(0),
        flags: of_trex(2).unwrap_or(0),
    };

    let mut samples: Vec<Sample> = Vec::new();
    let mut clock = 0u64;
    for b in top.iter().filter(|b| &b.kind == b"moof") {
        let moof = read_box(&mut f, *b).map_err(|e| e.to_string())?;
        let first = samples.len();
        let start = read_fragment(&moof, b.start, defaults, &mut samples)?;
        // Usually right after the last one. Later: that one is shown until
        // then. Earlier can't be: the clock started again, or numbers were
        // rounded.
        let start = start.unwrap_or(clock);
        if first > 0 && start > clock {
            let last = &mut samples[first - 1];
            let longer = last.duration as u64 + (start - clock);
            last.duration = longer.min(u32::MAX as u64) as u32;
            clock = last.time + last.duration as u64;
        } else if first == 0 {
            clock = start;
        }
        for s in &mut samples[first..] {
            s.time = clock;
            clock += s.duration as u64;
        }
    }
    // Cut off: what's there.
    if let Some(i) = samples.iter().position(|s| s.at + s.size as u64 > len) {
        samples.truncate(i);
    }
    let Some(begin) = samples.first().map(|s| s.time) else {
        return Err("not a fragmented MP4".into());
    };
    for s in &mut samples {
        s.time -= begin;
    }

    // Live streams don't begin at 0; an edit list says what to skip, such as
    // the encoder's lead-in.
    let (empty, skip) = edits(&moov, trak);
    let (skip, late) = (skip.saturating_sub(begin), begin.saturating_sub(skip));
    let delay = empty as f64 / movie_timescale as f64 + late as f64 / timescale as f64;
    Ok(Track {
        file: f.into_inner(),
        moov,
        trak,
        timescale,
        samples,
        skip,
        delay,
    })
}

/// From the edit list: how long nothing is shown (in the movie's units), and
/// the first time in the track that is.
fn edits(moov: &[u8], trak: Bx) -> (u64, u64) {
    let mut empty = 0;
    let Some(elst) = path(moov, trak, &[b"edts", b"elst"]) else {
        return (0, 0);
    };
    let long = moov.get(elst.body) == Some(&1);
    let count = be32(moov, elst.body + 4).unwrap_or(0) as usize;
    let entry = if long { 20 } else { 12 };
    for e in 0..count {
        let at = elst.body + 8 + e * entry;
        if at + entry > elst.end {
            break;
        }
        let (duration, time) = if long {
            (be64(moov, at), be64(moov, at + 8).map(|t| t as i64))
        } else {
            (
                be32(moov, at).map(u64::from),
                be32(moov, at + 4).map(|t| t as i32 as i64),
            )
        };
        match time {
            Some(t) if t >= 0 => return (empty, t as u64),
            _ => empty += duration.unwrap_or(0),
        }
    }
    (empty, 0)
}

/// `mvhd`/`mdhd`: the timescale after the creation and modification times.
fn timescale_of(buf: &[u8], b: Bx) -> Option<u32> {
    let version = *buf.get(b.body)?;
    be32(buf, b.body + if version == 1 { 20 } else { 12 })
}

/// Add a fragment's samples (without their times). Returns when it starts,
/// if it says so.
fn read_fragment(
    moof: &[u8],
    moof_at: u64,
    defaults: Defaults,
    samples: &mut Vec<Sample>,
) -> Result<Option<u64>, String> {
    let root = *boxes(moof, 0, moof.len()).first().ok_or("bad moof box")?;
    let trafs: Vec<Bx> = boxes(moof, root.body, root.end)
        .into_iter()
        .filter(|b| &b.kind == b"traf")
        .collect();
    let [traf] = trafs[..] else {
        return Err("a fragment holds more than one track".into());
    };
    let tfhd = child(moof, traf, b"tfhd").ok_or("no tfhd box")?;
    let flags = be32(moof, tfhd.body).ok_or("bad tfhd box")? & 0xff_ffff;
    if flags & 0x1 != 0 {
        return Err("fragments use absolute data offsets".into());
    }
    let mut at = tfhd.body + 8;
    let mut next = |there: bool| -> Result<Option<u32>, String> {
        if !there {
            return Ok(None);
        }
        at += 4;
        Ok(Some(be32(moof, at - 4).ok_or("bad tfhd box")?))
    };
    next(flags & 0x2 != 0)?; // which description; there's one
    let defaults = Defaults {
        duration: next(flags & 0x8 != 0)?.unwrap_or(defaults.duration),
        size: next(flags & 0x10 != 0)?.unwrap_or(defaults.size),
        flags: next(flags & 0x20 != 0)?.unwrap_or(defaults.flags),
    };
    let start = child(moof, traf, b"tfdt").and_then(|t| match moof.get(t.body)? {
        1 => be64(moof, t.body + 4),
        _ => be32(moof, t.body + 4).map(u64::from),
    });

    let mut data = moof_at + moof.len() as u64 + 8;
    for trun in boxes(moof, traf.body, traf.end)
        .into_iter()
        .filter(|b| &b.kind == b"trun")
    {
        let bad = "bad trun box";
        let flags = be32(moof, trun.body).ok_or(bad)?;
        let count = be32(moof, trun.body + 4).ok_or(bad)?;
        let mut at = trun.body + 8;
        let mut next = |bit: u32| -> Result<Option<u32>, String> {
            if flags & bit == 0 {
                return Ok(None);
            }
            at += 4;
            if at > trun.end {
                return Err(bad.into());
            }
            Ok(be32(moof, at - 4))
        };
        if let Some(offset) = next(0x1)? {
            data = moof_at
                .checked_add_signed(offset as i32 as i64)
                .ok_or(bad)?;
        }
        let first_flags = next(0x4)?;
        // Without a word on each, a count is all there is to go by.
        if flags & 0xf00 == 0 && count > 1 << 20 {
            return Err(bad.into());
        }
        for i in 0..count {
            let duration = next(0x100)?.unwrap_or(defaults.duration);
            let size = next(0x200)?.unwrap_or(defaults.size);
            let own = next(0x400)?;
            let shift = next(0x800)?.unwrap_or(0) as i32;
            let flags = match first_flags {
                Some(f) if i == 0 => f,
                _ => own.unwrap_or(defaults.flags),
            };
            samples.push(Sample {
                at: data,
                size,
                time: 0,
                shift,
                duration,
                key: flags & NOT_KEY == 0,
            });
            data += size as u64;
        }
    }
    Ok(start)
}

/// The film's own clock in the output: milliseconds.
const MOVIE_TIMESCALE: u32 = 1000;
/// Picture and sound take turns this often.
const TURN_SECS: f64 = 0.5;

/// Samples of one track that lie together in the output.
struct Chunk {
    track: usize,
    /// The first, and the one after the last.
    from: usize,
    to: usize,
    start: f64,
    bytes: u64,
}

fn chunks(tracks: &[Track]) -> Vec<Chunk> {
    let mut all = Vec::new();
    for (n, t) in tracks.iter().enumerate() {
        let turn = ((TURN_SECS * t.timescale as f64) as u64).max(1);
        let mut from = 0;
        while from < t.samples.len() {
            let end = t.samples[from].time + turn;
            let more = &t.samples[from + 1..];
            let to = from + 1 + more.iter().take_while(|s| s.time < end).count();
            let shown = t.samples[from].time as f64 - t.skip as f64;
            all.push(Chunk {
                track: n,
                from,
                to,
                start: t.delay + shown / t.timescale as f64,
                bytes: t.samples[from..to].iter().map(|s| s.size as u64).sum(),
            });
            from = to;
        }
    }
    // The order within a track stays (the sort is stable, and the times
    // only go up).
    all.sort_by(|a, b| a.start.total_cmp(&b.start));
    all
}

/// Numbers that are the same several times over, with how many times.
fn runs<T: PartialEq + Copy>(list: impl Iterator<Item = T>) -> Vec<(u32, T)> {
    let mut out: Vec<(u32, T)> = Vec::new();
    for x in list {
        match out.last_mut() {
            Some((n, last)) if *last == x => *n += 1,
            _ => out.push((1, x)),
        }
    }
    out
}

/// A box with a version and flags, and 32-bit numbers in it.
fn table(kind: &Kind, version: u32, numbers: impl IntoIterator<Item = u32>) -> Vec<u8> {
    let mut p = (version << 24).to_be_bytes().to_vec();
    p.extend(numbers.into_iter().flat_map(u32::to_be_bytes));
    make_box(kind, &p)
}

/// The index of one track's samples. `at`: where each of its chunks is.
fn sample_table(t: &Track, chunks: &[&Chunk], at: &[u64], long: bool) -> Result<Vec<u8>, String> {
    let stsd = path(&t.moov, t.trak, &[b"mdia", b"minf", b"stbl", b"stsd"]);
    let stsd = stsd.ok_or("no stsd box")?;
    let mut out = t.moov[stsd.start..stsd.end].to_vec();
    let s = &t.samples;
    let count = s.len() as u32;

    let times = runs(s.iter().map(|s| s.duration));
    let numbers = times.iter().flat_map(|(n, d)| [*n, *d]);
    let head = [times.len() as u32];
    out.extend(table(b"stts", 0, head.into_iter().chain(numbers)));
    if s.iter().any(|s| s.shift != 0) {
        let shifts = runs(s.iter().map(|s| s.shift));
        let numbers = shifts.iter().flat_map(|(n, d)| [*n, *d as u32]);
        let version = s.iter().any(|s| s.shift < 0) as u32;
        let head = [shifts.len() as u32];
        out.extend(table(b"ctts", version, head.into_iter().chain(numbers)));
    }
    if s.iter().any(|s| !s.key) {
        let keys = (1..).zip(s).filter(|(_, s)| s.key).map(|(n, _)| n);
        let keys: Vec<u32> = keys.collect();
        let head = [keys.len() as u32];
        out.extend(table(b"stss", 0, head.into_iter().chain(keys)));
    }
    let same = s.iter().all(|x| x.size == s[0].size);
    let sizes = s
        .iter()
        .map(|s| s.size)
        .take(if same { 0 } else { s.len() });
    let head = [if same { s[0].size } else { 0 }, count];
    out.extend(table(b"stsz", 0, head.into_iter().chain(sizes)));

    // Only where the number of samples in a chunk changes.
    let mut per_chunk: Vec<[u32; 3]> = Vec::new();
    for (n, c) in (1..).zip(chunks) {
        let holds = (c.to - c.from) as u32;
        if per_chunk.last().is_none_or(|l| l[1] != holds) {
            per_chunk.push([n, holds, 1]);
        }
    }
    let head = [per_chunk.len() as u32];
    let numbers = per_chunk.into_iter().flatten();
    out.extend(table(b"stsc", 0, head.into_iter().chain(numbers)));
    let head = [at.len() as u32];
    if long {
        let numbers = at.iter().flat_map(|a| [(a >> 32) as u32, *a as u32]);
        out.extend(table(b"co64", 0, head.into_iter().chain(numbers)));
    } else {
        let numbers = at.iter().map(|a| *a as u32);
        out.extend(table(b"stco", 0, head.into_iter().chain(numbers)));
    }
    Ok(make_box(b"stbl", &out))
}

/// The boxes in `parent`, one of them replaced.
fn with(buf: &[u8], parent: Bx, kind: &Kind, new: &[u8]) -> Vec<u8> {
    boxes(buf, parent.body, parent.end)
        .into_iter()
        .flat_map(|b| {
            if &b.kind == kind {
                new
            } else {
                &buf[b.start..b.end]
            }
        })
        .copied()
        .collect()
}

/// A track in the output, with its length there in milliseconds.
fn track_box(t: &Track, id: u32, table: &[u8]) -> Result<(Vec<u8>, u32), String> {
    let buf = &t.moov;
    let ms = |seconds: f64| (seconds * MOVIE_TIMESCALE as f64).round() as u32;
    let shown = ms(t.seconds(t.end().saturating_sub(t.skip)));
    let delay = ms(t.delay);

    let mut edits = Vec::new();
    if delay > 0 {
        edits.push([delay, u32::MAX, 0x1_0000]);
    }
    if delay > 0 || t.skip > 0 {
        let skip = i32::try_from(t.skip).map_err(|_| "a strange edit list")?;
        edits.push([shown, skip as u32, 0x1_0000]);
    }

    let tkhd = child(buf, t.trak, b"tkhd").ok_or("no tkhd box")?;
    let mut tkhd = buf[tkhd.start..tkhd.end].to_vec();
    let long = tkhd.get(8) == Some(&1);
    if tkhd.len() < if long { 104 } else { 92 } {
        return Err("bad tkhd box".into());
    }
    put32(&mut tkhd, if long { 28 } else { 20 }, id);
    if long {
        put32(&mut tkhd, 36, 0);
    }
    put32(&mut tkhd, if long { 40 } else { 28 }, delay + shown);

    let mdia = child(buf, t.trak, b"mdia").ok_or("no mdia box")?;
    let minf = child(buf, mdia, b"minf").ok_or("no minf box")?;
    let mdhd = child(buf, mdia, b"mdhd").ok_or("no mdhd box")?;
    let at = mdhd.body + if buf[mdhd.body] == 1 { 32 } else { 20 };
    // The language, as it was.
    let last = be32(buf, at).ok_or("bad mdhd box")?;
    let length = t.length();
    let (version, length) = match u32::try_from(length) {
        Ok(l) => (0, vec![0, 0, t.timescale, l, last]),
        Err(_) => (
            1,
            vec![
                0,
                0,
                0,
                0,
                t.timescale,
                (length >> 32) as u32,
                length as u32,
                last,
            ],
        ),
    };
    let mdhd_new = self::table(b"mdhd", version, length);
    let minf_new = make_box(b"minf", &with(buf, minf, b"stbl", table));
    let mut inside = Vec::new();
    for b in boxes(buf, mdia.body, mdia.end) {
        inside.extend_from_slice(match &b.kind {
            b"mdhd" => &mdhd_new,
            b"minf" => &minf_new,
            _ => &buf[b.start..b.end],
        });
    }

    let mut out = tkhd;
    if !edits.is_empty() {
        let head = [edits.len() as u32];
        let elst = self::table(
            b"elst",
            0,
            head.into_iter().chain(edits.into_iter().flatten()),
        );
        out.extend(make_box(b"edts", &elst));
    }
    out.extend(make_box(b"mdia", &inside));
    Ok((make_box(b"trak", &out), delay + shown))
}

/// The index of the whole film. `data`: where the first chunk is.
fn movie_box(tracks: &[Track], chunks: &[Chunk], data: u64, long: bool) -> Result<Vec<u8>, String> {
    let mut places = vec![Vec::new(); tracks.len()];
    let mut at = data;
    for c in chunks {
        places[c.track].push(at);
        at += c.bytes;
    }
    let mut traks = Vec::new();
    let mut longest = 0;
    for (n, t) in tracks.iter().enumerate() {
        let own: Vec<&Chunk> = chunks.iter().filter(|c| c.track == n).collect();
        let table = sample_table(t, &own, &places[n], long)?;
        let (trak, length) = track_box(t, n as u32 + 1, &table)?;
        longest = longest.max(length);
        traks.extend(trak);
    }
    // Normal speed and volume, not turned.
    let mut mvhd = vec![0, 0, MOVIE_TIMESCALE, longest, 0x1_0000, 0x100_0000, 0, 0];
    mvhd.extend([0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000]);
    mvhd.extend([0; 6]);
    mvhd.push(tracks.len() as u32 + 1);
    let mvhd = table(b"mvhd", 0, mvhd);
    Ok(make_box(b"moov", &[mvhd, traks].concat()))
}

/// Join `video` and `audio` (fragmented MP4, one track each) into `out`, an
/// ordinary MP4.
pub fn merge(video: &Path, audio: &Path, out: &Path) -> Result<(), String> {
    write(vec![open_track(video)?, open_track(audio)?], out)
}

/// Make a fragmented MP4 with one track an ordinary one.
pub fn plain(track: &Path, out: &Path) -> Result<(), String> {
    write(vec![open_track(track)?], out)
}

fn write(mut tracks: Vec<Track>, out: &Path) -> Result<(), String> {
    // Both later than 0, as in a live stream: that's where the film begins.
    let first = tracks.iter().map(|t| t.delay).fold(f64::MAX, f64::min);
    for t in &mut tracks {
        t.delay -= first;
    }
    let chunks = chunks(&tracks);
    let bytes: u64 = chunks.iter().map(|c| c.bytes).sum();

    let ftyp = make_box(b"ftyp", b"isom\0\0\x02\0isomiso2mp41");
    // The index says where things are, which depends on how long it is
    // itself, and that doesn't depend on what it says.
    let long = bytes > 0xf000_0000;
    let length = movie_box(&tracks, &chunks, 0, long)?.len() as u64;
    let data = ftyp.len() as u64 + length + 16;
    if !long && data + bytes > u32::MAX as u64 {
        return Err("the index is too big".into());
    }
    let moov = movie_box(&tracks, &chunks, data, long)?;

    let tmp = out.with_extension("merging");
    let result = (|| -> io::Result<()> {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        w.write_all(&ftyp)?;
        w.write_all(&moov)?;
        w.write_all(&1u32.to_be_bytes())?;
        w.write_all(b"mdat")?;
        w.write_all(&(bytes + 16).to_be_bytes())?;
        for c in &chunks {
            let t = &mut tracks[c.track];
            // Samples that lie together are read together.
            let mut i = c.from;
            while i < c.to {
                let from = t.samples[i].at;
                let mut end = from;
                while i < c.to && t.samples[i].at == end {
                    end += t.samples[i].size as u64;
                    i += 1;
                }
                t.file.seek(SeekFrom::Start(from))?;
                let copied = io::copy(&mut (&mut t.file).take(end - from), &mut w)?;
                if copied != end - from {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
            }
        }
        w.flush()
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    std::fs::rename(&tmp, out).map_err(|e| e.to_string())
}

/// Is this the start of a fragmented-MP4 stream (or init segment)?
pub fn looks_like_mp4(head: &[u8]) -> bool {
    head.len() >= 8
        && matches!(
            &head[4..8],
            b"ftyp" | b"styp" | b"moof" | b"sidx" | b"moov" | b"free"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(kind: &Kind, version: u8, flags: u32, rest: &[u8]) -> Vec<u8> {
        let mut p = vec![version];
        p.extend_from_slice(&flags.to_be_bytes()[1..]);
        p.extend_from_slice(rest);
        make_box(kind, &p)
    }

    fn u32s(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_be_bytes()).collect()
    }

    /// A tiny fragmented track: `frags` fragments of 2 samples of `dur`
    /// units, the first of which can be played from.
    fn track(timescale: u32, dur: u32, frags: u32, tag: u8, skip: u32) -> Vec<u8> {
        let mvhd = full(
            b"mvhd",
            0,
            0,
            &[u32s(&[0, 0, 600, 0]), vec![0; 80]].concat(),
        );
        let tkhd = full(
            b"tkhd",
            0,
            3,
            &[u32s(&[0, 0, 7, 0, 0]), vec![0; 60]].concat(),
        );
        let mdhd = full(b"mdhd", 0, 0, &u32s(&[0, 0, timescale, 0, 0x15c7_0000]));
        let stsd = full(b"stsd", 0, 0, &[tag; 4]);
        let minf = make_box(b"minf", &make_box(b"stbl", &stsd));
        let mdia = make_box(b"mdia", &[mdhd, minf].concat());
        let elst = full(b"elst", 0, 0, &u32s(&[1, 0, skip, 0x10000]));
        let trak = make_box(b"trak", &[tkhd, make_box(b"edts", &elst), mdia].concat());
        let trex = full(b"trex", 0, 0, &u32s(&[7, 1, dur, 0, NOT_KEY]));
        let moov = make_box(b"moov", &[mvhd, trak, make_box(b"mvex", &trex)].concat());
        let mut out = [make_box(b"ftyp", b"iso6\0\0\0\0iso6"), moov].concat();
        for f in 0..frags {
            let mfhd = full(b"mfhd", 0, 0, &u32s(&[f + 1]));
            let tfhd = full(b"tfhd", 0, 0x020000, &u32s(&[7]));
            let tfdt = full(b"tfdt", 1, 0, &(f as u64 * 2 * dur as u64).to_be_bytes());
            // Where the data is, the first one's flags, two sizes.
            let trun = full(b"trun", 0, 0x205, &u32s(&[2, 0, 0, 3, 4]));
            let traf = make_box(b"traf", &[tfhd, tfdt, trun].concat());
            let mut moof = make_box(b"moof", &[mfhd, traf].concat());
            let (off, at) = (moof.len() as u32 + 8, moof.len() - 16);
            put32(&mut moof, at, off);
            out.extend(moof);
            let n = b'0' + f as u8 * 2;
            out.extend(make_box(b"mdat", &[tag, n, n, tag, n + 1, n + 1, n + 1]));
        }
        out
    }

    fn numbers(buf: &[u8], b: Bx) -> Vec<u32> {
        let from = (b.body + 4..b.end).step_by(4);
        from.map(|at| be32(buf, at).unwrap()).collect()
    }

    #[test]
    fn two_tracks_become_an_ordinary_file() {
        let dir = std::env::temp_dir().join(format!("relay-mp4-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (v, a, o) = (dir.join("v.mp4"), dir.join("a.mp4"), dir.join("out.mp4"));
        // Picture: 2 pieces of 2 s; sound: 1 of 3 s, the first 0.1 s not
        // meant to be heard.
        std::fs::write(&v, track(90000, 90000, 2, b'V', 0)).unwrap();
        std::fs::write(&a, track(48000, 72000, 1, b'A', 4800)).unwrap();
        merge(&v, &a, &o).unwrap();
        let out = std::fs::read(&o).unwrap();
        let top = boxes(&out, 0, out.len());
        let kinds: Vec<&[u8]> = top.iter().map(|b| &b.kind[..]).collect();
        assert_eq!(kinds, [b"ftyp", b"moov", b"mdat"]);
        // In the order they're needed.
        let data = &out[top[2].body..top[2].end];
        assert_eq!(data, b"A00V00V111A111V22V333");

        let moov = top[1];
        let mvhd = child(&out, moov, b"mvhd").unwrap();
        assert_eq!(numbers(&out, mvhd)[2..4], [1000, 4000]);
        let traks: Vec<Bx> = boxes(&out, moov.body, moov.end)
            .into_iter()
            .filter(|b| &b.kind == b"trak")
            .collect();
        assert_eq!(traks.len(), 2);
        let get = |t: usize, kinds: &[&Kind]| path(&out, traks[t], kinds).map(|b| numbers(&out, b));
        let index = |t: usize, kind: &Kind| get(t, &[b"mdia", b"minf", b"stbl", kind]);
        assert_eq!(get(0, &[b"tkhd"]).unwrap()[2..5], [1, 0, 4000]);
        assert_eq!(get(1, &[b"tkhd"]).unwrap()[2..5], [2, 0, 2900]);
        assert_eq!(get(0, &[b"edts", b"elst"]), None);
        assert_eq!(
            get(1, &[b"edts", b"elst"]).unwrap(),
            [1, 2900, 4800, 0x10000]
        );
        assert_eq!(
            get(0, &[b"mdia", b"mdhd"]).unwrap(),
            [0, 0, 90000, 360000, 0x15c7_0000]
        );
        assert_eq!(index(0, b"stts").unwrap(), [1, 4, 90000]);
        assert_eq!(index(0, b"stss").unwrap(), [2, 1, 3]);
        assert_eq!(index(0, b"stsz").unwrap(), [0, 4, 3, 4, 3, 4]);
        assert_eq!(index(0, b"stsc").unwrap(), [1, 1, 1, 1]);
        assert_eq!(index(0, b"ctts"), None);
        // Each is where the index says.
        for (t, tag) in [(0, b'V'), (1, b'A')] {
            let places = index(t, b"stco").unwrap();
            for (n, at) in places[1..].iter().enumerate() {
                assert_eq!(out[*at as usize..][..2], [tag, b'0' + n as u8]);
            }
        }

        // Sound alone.
        plain(&a, &o).unwrap();
        let out = std::fs::read(&o).unwrap();
        assert!(out.ends_with(b"mdat\0\0\0\0\0\0\0\x17A00A111"));
        // What is one already isn't touched.
        assert!(plain(&o, &dir.join("again.mp4")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stream_that_starts_late_and_has_a_gap() {
        let dir = std::env::temp_dir().join(format!("relay-mp4-late-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shifted = |bytes: Vec<u8>, by: [u64; 2]| {
            let mut bytes = bytes;
            let at = bytes.windows(4).enumerate();
            let at: Vec<usize> = at.filter(|(_, w)| w == b"tfdt").map(|(i, _)| i).collect();
            for (at, by) in at.into_iter().zip(by) {
                let t = be64(&bytes, at + 8).unwrap() + by;
                bytes[at + 8..at + 16].copy_from_slice(&t.to_be_bytes());
            }
            bytes
        };
        let (v, a) = (dir.join("v.mp4"), dir.join("a.mp4"));
        // Both an hour in, the sound half a second later; the picture has a
        // second missing in the middle.
        let hour = 3600 * 1000;
        std::fs::write(
            &v,
            shifted(track(1000, 1000, 2, b'V', 0), [hour, hour + 1000]),
        )
        .unwrap();
        std::fs::write(&a, shifted(track(1000, 1000, 2, b'A', 0), [hour + 500; 2])).unwrap();
        let (v, a) = (open_track(&v).unwrap(), open_track(&a).unwrap());
        assert_eq!((v.delay, a.delay), (3600.0, 3600.5));
        let times = |t: &Track| t.samples.iter().map(|s| s.time).collect::<Vec<_>>();
        assert_eq!(times(&v), [0, 1000, 3000, 4000]);
        assert_eq!(times(&a), [0, 1000, 2000, 3000]);
        let o = dir.join("out.mp4");
        write(vec![v, a], &o).unwrap();
        let out = std::fs::read(&o).unwrap();
        let elst = out.windows(4).position(|w| w == b"elst").unwrap();
        // The sound waits half a second; the picture needs no list.
        let entry: Vec<u32> = (0..7)
            .map(|i| be32(&out, elst + 8 + i * 4).unwrap())
            .collect();
        assert_eq!(entry, [2, 500, u32::MAX, 0x10000, 4000, 0, 0x10000]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
