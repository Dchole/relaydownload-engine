//! Fragmented MP4 (ISO BMFF): just enough to join a video track and an
//! audio track, as DASH and HLS deliver them, into one playable file.
//!
//! Each input is an init part (`ftyp`, `moov` with one track) and fragments
//! (`moof` + `mdat`). The output has one `moov` with both tracks (the audio
//! one renumbered to 2) and the fragments of both, in time order. Sample
//! data is copied untouched; fragment offsets stay valid because each
//! `moof` keeps its `mdat` right after it.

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

/// One input track.
struct Track {
    file: BufReader<File>,
    ftyp: Option<Vec<u8>>,
    /// `trak`, ready to be patched.
    trak: Vec<u8>,
    trex: Option<Vec<u8>>,
    mvhd: Vec<u8>,
    movie_timescale: u32,
    timescale: u32,
    fragments: Vec<Fragment>,
}

/// A `moof` and the boxes that belong with it (its `mdat`).
struct Fragment {
    moof: Vec<u8>,
    /// File range after the `moof`, copied as it is.
    rest: (u64, u64),
    start: u64,
    duration: u64,
}

fn open_track(file_path: &Path) -> Result<Track, String> {
    let file = File::open(file_path).map_err(|e| format!("{}: {e}", file_path.display()))?;
    let mut f = BufReader::with_capacity(1 << 16, file);
    let top = file_boxes(&mut f).map_err(|e| e.to_string())?;
    let mut ftyp = None;
    let mut moov = None;
    for b in &top {
        match &b.kind {
            b"ftyp" if ftyp.is_none() => {
                ftyp = Some(read_box(&mut f, *b).map_err(|e| e.to_string())?)
            }
            b"moov" if moov.is_none() => {
                moov = Some(read_box(&mut f, *b).map_err(|e| e.to_string())?)
            }
            _ => {}
        }
    }
    let moov = moov.ok_or("no moov box")?;
    let root = boxes(&moov, 0, moov.len())[0];
    let traks: Vec<Bx> = boxes(&moov, root.body, root.end)
        .into_iter()
        .filter(|b| &b.kind == b"trak")
        .collect();
    let [trak] = traks[..] else {
        return Err(format!("{} tracks where one was expected", traks.len()));
    };
    let mvhd = child(&moov, root, b"mvhd").ok_or("no mvhd box")?;
    let movie_timescale = timescale_of(&moov, mvhd).ok_or("bad mvhd box")?;
    let mdhd = path(&moov, trak, &[b"mdia", b"mdhd"]).ok_or("no mdhd box")?;
    let timescale = timescale_of(&moov, mdhd).ok_or("bad mdhd box")?.max(1);
    child(&moov, trak, b"tkhd").ok_or("no tkhd box")?;
    let trex = path(&moov, root, &[b"mvex", b"trex"]).map(|b| moov[b.start..b.end].to_vec());
    let default_duration = trex.as_ref().and_then(|t| be32(t, 8 + 4 + 8)).unwrap_or(0);

    let mut fragments = Vec::new();
    let mut clock = 0u64;
    for (i, b) in top.iter().enumerate() {
        if &b.kind != b"moof" {
            continue;
        }
        let moof = read_box(&mut f, *b).map_err(|e| e.to_string())?;
        // Its data: what follows, up to the next fragment's boxes.
        let mut end = b.start + b.size;
        for next in &top[i + 1..] {
            if matches!(
                &next.kind,
                b"moof" | b"styp" | b"sidx" | b"mfra" | b"emsg" | b"prft"
            ) {
                break;
            }
            end = next.start + next.size;
        }
        let (start, duration) = fragment_times(&moof, default_duration)?;
        let start = start.unwrap_or(clock);
        clock = start + duration;
        fragments.push(Fragment {
            moof,
            rest: (b.start + b.size, end),
            start,
            duration,
        });
    }
    if fragments.is_empty() {
        return Err("not a fragmented MP4".into());
    }
    Ok(Track {
        file: f,
        ftyp,
        trak: moov[trak.start..trak.end].to_vec(),
        trex,
        mvhd: moov[mvhd.start..mvhd.end].to_vec(),
        movie_timescale,
        timescale,
        fragments,
    })
}

/// `mvhd`/`mdhd`: the timescale after the creation and modification times.
fn timescale_of(buf: &[u8], b: Bx) -> Option<u32> {
    let version = *buf.get(b.body)?;
    be32(buf, b.body + if version == 1 { 20 } else { 12 })
}

fn track_id_at(buf: &[u8], tkhd: Bx) -> usize {
    tkhd.body + if buf[tkhd.body] == 1 { 20 } else { 12 }
}

/// A fragment's decode time (from `tfdt`) and length, in track units.
fn fragment_times(moof: &[u8], default_duration: u32) -> Result<(Option<u64>, u64), String> {
    let root = boxes(moof, 0, moof.len())[0];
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
    if flags & 0x2 != 0 {
        at += 4;
    }
    let tf_default = if flags & 0x8 != 0 {
        be32(moof, at)
    } else {
        None
    };
    let default = tf_default.unwrap_or(default_duration) as u64;
    let start = child(moof, traf, b"tfdt").and_then(|t| match moof[t.body] {
        1 => be64(moof, t.body + 4),
        _ => be32(moof, t.body + 4).map(u64::from),
    });
    let mut duration = 0u64;
    for trun in boxes(moof, traf.body, traf.end)
        .into_iter()
        .filter(|b| &b.kind == b"trun")
    {
        let flags = be32(moof, trun.body).ok_or("bad trun box")? & 0xff_ffff;
        let count = be32(moof, trun.body + 4).ok_or("bad trun box")? as usize;
        let mut at = trun.body + 8;
        if flags & 0x1 != 0 {
            at += 4;
        }
        if flags & 0x4 != 0 {
            at += 4;
        }
        let per_sample = [0x100, 0x200, 0x400, 0x800]
            .iter()
            .filter(|f| flags & **f != 0)
            .count()
            * 4;
        if flags & 0x100 != 0 {
            for i in 0..count {
                duration += be32(moof, at + i * per_sample).ok_or("bad trun box")? as u64;
            }
        } else {
            duration += default * count as u64;
        }
    }
    Ok((start, duration))
}

/// Join `video` and `audio` (fragmented MP4, one track each) into `out`.
pub fn merge(video: &Path, audio: &Path, out: &Path) -> Result<(), String> {
    let mut v = open_track(video)?;
    let mut a = open_track(audio)?;

    // Track ids 1 and 2.
    patch_trak(&mut v.trak, 1, None)?;
    patch_trak(&mut a.trak, 2, Some((a.movie_timescale, v.movie_timescale)))?;
    let trex = |t: &Option<Vec<u8>>, id: u32| -> Vec<u8> {
        let mut b = t.clone().unwrap_or_else(|| {
            // Defaults: sample description 1, everything else in the fragments.
            make_box(
                b"trex",
                &[
                    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ],
            )
        });
        put32(&mut b, 12, id);
        b
    };

    // The whole length, in the movie's units.
    let seconds = |t: &Track| {
        t.fragments
            .last()
            .map_or(0.0, |f| (f.start + f.duration) as f64 / t.timescale as f64)
    };
    let total = (seconds(&v).max(seconds(&a)) * v.movie_timescale as f64).round() as u64;
    let mut mvhd = v.mvhd.clone();
    let mvhd_len = mvhd.len();
    put32(&mut mvhd, mvhd_len - 4, 3); // next_track_ID
    let mut mehd = vec![1, 0, 0, 0];
    mehd.extend_from_slice(&total.to_be_bytes());
    let mvex = make_box(
        b"mvex",
        &[make_box(b"mehd", &mehd), trex(&v.trex, 1), trex(&a.trex, 2)].concat(),
    );
    let moov = make_box(
        b"moov",
        &[mvhd, v.trak.clone(), a.trak.clone(), mvex].concat(),
    );

    let tmp = out.with_extension("merging");
    let result = (|| -> io::Result<()> {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        let ftyp = v
            .ftyp
            .clone()
            .unwrap_or_else(|| make_box(b"ftyp", b"isom\0\0\x02\0isomiso6mp41"));
        w.write_all(&ftyp)?;
        w.write_all(&moov)?;
        // Fragments of both, in time order.
        let (mut i, mut j) = (0, 0);
        let mut seq = 1u32;
        while i < v.fragments.len() || j < a.fragments.len() {
            let take_video = match (v.fragments.get(i), a.fragments.get(j)) {
                (Some(fv), Some(fa)) => {
                    fv.start as f64 / v.timescale as f64 <= fa.start as f64 / a.timescale as f64
                }
                (Some(_), None) => true,
                _ => false,
            };
            let (t, k, id) = if take_video {
                i += 1;
                (&mut v, i - 1, 1)
            } else {
                j += 1;
                (&mut a, j - 1, 2)
            };
            let frag = &t.fragments[k];
            let mut moof = frag.moof.clone();
            patch_moof(&mut moof, seq, id);
            seq += 1;
            w.write_all(&moof)?;
            let (from, to) = frag.rest;
            t.file.seek(SeekFrom::Start(from))?;
            io::copy(&mut (&mut t.file).take(to - from), &mut w)?;
        }
        w.flush()?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    std::fs::rename(&tmp, out).map_err(|e| e.to_string())
}

/// Set the track id; rescale the edit list from one movie timescale to another.
fn patch_trak(trak: &mut [u8], id: u32, rescale: Option<(u32, u32)>) -> Result<(), String> {
    let root = boxes(trak, 0, trak.len())[0];
    let tkhd = child(trak, root, b"tkhd").ok_or("no tkhd box")?;
    let at = track_id_at(trak, tkhd);
    put32(trak, at, id);
    if let (Some((from, to)), Some(elst)) = (rescale, path(trak, root, &[b"edts", b"elst"])) {
        if from != to && from > 0 {
            let v1 = trak[elst.body] == 1;
            let count = be32(trak, elst.body + 4).unwrap_or(0) as usize;
            let entry = if v1 { 20 } else { 12 };
            for e in 0..count {
                let at = elst.body + 8 + e * entry;
                if at + entry > elst.end {
                    break;
                }
                let scale = |d: u64| (d as u128 * to as u128 / from as u128) as u64;
                if v1 {
                    let d = scale(be64(trak, at).unwrap_or(0));
                    trak[at..at + 8].copy_from_slice(&d.to_be_bytes());
                } else {
                    let d = scale(be32(trak, at).unwrap_or(0) as u64);
                    put32(trak, at, d.min(u32::MAX as u64) as u32);
                }
            }
        }
    }
    Ok(())
}

fn patch_moof(moof: &mut [u8], seq: u32, id: u32) {
    let root = boxes(moof, 0, moof.len())[0];
    if let Some(mfhd) = child(moof, root, b"mfhd") {
        put32(moof, mfhd.body + 4, seq);
    }
    if let Some(tfhd) = path(moof, root, &[b"traf", b"tfhd"]) {
        put32(moof, tfhd.body + 4, id);
    }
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
pub(crate) mod tests {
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

    /// A tiny fragmented track: `frags` fragments of 2 samples of `dur` units.
    pub(crate) fn track(id: u32, timescale: u32, dur: u32, frags: u32, tag: u8) -> Vec<u8> {
        let mvhd = full(
            b"mvhd",
            0,
            0,
            &[u32s(&[0, 0, 1000, 0]), vec![0; 76], u32s(&[id + 1])].concat(),
        );
        let tkhd = full(
            b"tkhd",
            0,
            3,
            &[u32s(&[0, 0, id, 0, 0]), vec![0; 60]].concat(),
        );
        let mdhd = full(
            b"mdhd",
            0,
            0,
            &[u32s(&[0, 0, timescale, 0]), vec![0; 4]].concat(),
        );
        let elst = full(b"elst", 0, 0, &u32s(&[1, 500, 0, 0x10000]));
        let trak = make_box(
            b"trak",
            &[tkhd, make_box(b"edts", &elst), make_box(b"mdia", &mdhd)].concat(),
        );
        let trex = full(b"trex", 0, 0, &u32s(&[id, 1, dur, 0, 0]));
        let moov = make_box(b"moov", &[mvhd, trak, make_box(b"mvex", &trex)].concat());
        let mut out = [make_box(b"ftyp", b"iso6\0\0\0\0iso6"), moov].concat();
        for f in 0..frags {
            let mfhd = full(b"mfhd", 0, 0, &u32s(&[f + 1]));
            let tfhd = full(b"tfhd", 0, 0x020000, &u32s(&[id]));
            let tfdt = full(b"tfdt", 1, 0, &(f as u64 * 2 * dur as u64).to_be_bytes());
            // data offset + 2 sample sizes.
            let trun = full(b"trun", 0, 0x201, &u32s(&[2, 0, 3, 3]));
            let traf = make_box(b"traf", &[tfhd, tfdt, trun].concat());
            let mut moof = make_box(b"moof", &[mfhd, traf].concat());
            let off = moof.len() as u32 + 8;
            let at = moof.len() - 12;
            put32(&mut moof, at, off);
            out.extend(moof);
            out.extend(make_box(b"mdat", &[tag; 6]));
        }
        out
    }

    #[test]
    fn merges_two_tracks() {
        let dir = std::env::temp_dir().join(format!("relay-mp4-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (v, a, o) = (dir.join("v.mp4"), dir.join("a.mp4"), dir.join("out.mp4"));
        // Video: 3 fragments of 2 s (timescale 90000); audio: 4 of 1.5 s.
        std::fs::write(&v, track(1, 90000, 90000, 3, b'V')).unwrap();
        std::fs::write(&a, track(1, 48000, 36000, 4, b'A')).unwrap();
        merge(&v, &a, &o).unwrap();
        let out = std::fs::read(&o).unwrap();
        let top = boxes(&out, 0, out.len());
        let kinds: Vec<&[u8]> = top.iter().map(|b| &b.kind[..]).collect();
        assert_eq!(kinds[..2], [b"ftyp", b"moov"]);
        assert_eq!(kinds.iter().filter(|k| **k == b"moof").count(), 7);
        let moov = top[1];
        let traks: Vec<Bx> = boxes(&out, moov.body, moov.end)
            .into_iter()
            .filter(|b| &b.kind == b"trak")
            .collect();
        assert_eq!(traks.len(), 2);
        let ids: Vec<u32> = traks
            .iter()
            .map(|t| be32(&out, track_id_at(&out, child(&out, *t, b"tkhd").unwrap())).unwrap())
            .collect();
        assert_eq!(ids, [1, 2]);
        // Total length 6 s in the movie timescale of 1000.
        let mehd = path(&out, moov, &[b"mvex", b"mehd"]).unwrap();
        assert_eq!(be64(&out, mehd.body + 4), Some(6000));
        // Fragments in time order, numbered, each with its own data after it.
        let order: Vec<(u32, u32, u8)> = top
            .windows(2)
            .filter(|w| &w[0].kind == b"moof")
            .map(|w| {
                let m = w[0];
                let mfhd = child(&out, m, b"mfhd").unwrap();
                let tfhd = path(&out, m, &[b"traf", b"tfhd"]).unwrap();
                (
                    be32(&out, mfhd.body + 4).unwrap(),
                    be32(&out, tfhd.body + 4).unwrap(),
                    out[w[1].body],
                )
            })
            .collect();
        assert_eq!(
            order,
            [
                (1, 1, b'V'),
                (2, 2, b'A'),
                (3, 2, b'A'),
                (4, 1, b'V'),
                (5, 2, b'A'),
                (6, 1, b'V'),
                (7, 2, b'A')
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
