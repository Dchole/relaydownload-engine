//! DASH manifests (MPD, ISO/IEC 23009-1): periods of adaptation sets (video,
//! audio…) of representations (qualities), each addressed by a segment
//! template, a segment list, or one whole file.

use super::Seg;
use reqwest::Url;
use roxmltree::{Document, Node};

#[derive(Debug, Default)]
pub struct Mpd {
    /// `type="dynamic"`: a live stream.
    pub live: bool,
    pub duration: Option<f64>,
    pub periods: Vec<Period>,
}

#[derive(Debug, Default)]
pub struct Period {
    pub sets: Vec<Set>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetKind {
    Video,
    Audio,
    Other,
}

#[derive(Debug)]
pub struct Set {
    pub kind: SetKind,
    pub protected: bool,
    pub lang: Option<String>,
    pub label: Option<String>,
    pub reps: Vec<Rep>,
}

#[derive(Debug)]
pub struct Rep {
    pub id: String,
    pub bandwidth: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub codecs: Option<String>,
    pub mime: Option<String>,
    pub frame_rate: Option<f64>,
    pub segs: Segs,
}

#[derive(Debug, Clone)]
pub enum Segs {
    List {
        init: Option<Seg>,
        segs: Vec<Seg>,
    },
    /// The whole representation in one file.
    Whole(String),
}

pub fn parse(text: &str, url: &Url) -> Result<Mpd, String> {
    let doc = Document::parse(text).map_err(|e| format!("not a DASH manifest: {e}"))?;
    let root = doc.root_element();
    if root.tag_name().name() != "MPD" {
        return Err("not a DASH manifest (no <MPD>)".into());
    }
    let live = root.attribute("type") == Some("dynamic");
    let total = root
        .attribute("mediaPresentationDuration")
        .and_then(iso_duration);
    let base = base_url(root, url);
    let mut mpd = Mpd {
        live,
        duration: total,
        periods: Vec::new(),
    };
    let periods: Vec<Node> = children(root, "Period").collect();
    for (pi, period) in periods.iter().enumerate() {
        let start = period
            .attribute("start")
            .and_then(iso_duration)
            .unwrap_or(0.0);
        let next_start = periods
            .get(pi + 1)
            .and_then(|p| p.attribute("start"))
            .and_then(iso_duration);
        let length = period
            .attribute("duration")
            .and_then(iso_duration)
            .or_else(|| next_start.map(|n| n - start))
            .or_else(|| total.map(|t| t - start))
            .filter(|d| *d > 0.0);
        let pbase = base_url(*period, &base);
        let mut out = Period::default();
        for set in children(*period, "AdaptationSet") {
            let sbase = base_url(set, &pbase);
            let first_rep = children(set, "Representation").next();
            let mime = set
                .attribute("mimeType")
                .or_else(|| first_rep.and_then(|r| r.attribute("mimeType")))
                .unwrap_or("");
            let content = set.attribute("contentType").unwrap_or("");
            let codecs = set
                .attribute("codecs")
                .or_else(|| first_rep.and_then(|r| r.attribute("codecs")))
                .unwrap_or("");
            let kind = if content == "video" || mime.starts_with("video/") {
                SetKind::Video
            } else if content == "audio" || mime.starts_with("audio/") {
                SetKind::Audio
            } else if mime == "application/mp4" && codecs.starts_with("avc") {
                SetKind::Video
            } else {
                SetKind::Other
            };
            let set_protected = children(set, "ContentProtection").next().is_some();
            let templates = [
                children(*period, "SegmentTemplate").next(),
                children(set, "SegmentTemplate").next(),
            ];
            let lists = [children(set, "SegmentList").next()];
            let mut reps = Vec::new();
            for rep in children(set, "Representation") {
                let id = rep.attribute("id").unwrap_or("").to_owned();
                let bandwidth = rep
                    .attribute("bandwidth")
                    .and_then(|b| b.parse().ok())
                    .unwrap_or(0);
                let rbase = base_url(rep, &sbase);
                let tpls: Vec<Node> = templates
                    .iter()
                    .flatten()
                    .copied()
                    .chain(children(rep, "SegmentTemplate"))
                    .collect();
                let list = children(rep, "SegmentList").next().or(lists[0]);
                let segs = if !tpls.is_empty() {
                    template_segments(&tpls, &id, bandwidth, &rbase, length)?
                } else if let Some(list) = list {
                    list_segments(list, &rbase)
                } else {
                    Segs::Whole(rbase.to_string())
                };
                let attr = |n: &str| rep.attribute(n).or_else(|| set.attribute(n));
                reps.push(Rep {
                    id,
                    bandwidth,
                    width: attr("width").and_then(|w| w.parse().ok()),
                    height: attr("height").and_then(|h| h.parse().ok()),
                    codecs: attr("codecs").map(str::to_owned),
                    mime: attr("mimeType").map(str::to_owned),
                    frame_rate: attr("frameRate").and_then(frame_rate),
                    segs,
                });
            }
            let rep_protected = children(set, "Representation")
                .any(|r| children(r, "ContentProtection").next().is_some());
            let label = children(set, "Label")
                .next()
                .and_then(|l| l.text())
                .map(str::to_owned);
            out.sets.push(Set {
                kind,
                protected: set_protected || rep_protected,
                lang: set.attribute("lang").map(str::to_owned),
                label,
                reps,
            });
        }
        mpd.periods.push(out);
    }
    if mpd.periods.iter().all(|p| p.sets.is_empty()) {
        return Err("the manifest lists no streams".into());
    }
    Ok(mpd)
}

fn children<'a, 'i>(n: Node<'a, 'i>, name: &'static str) -> impl Iterator<Item = Node<'a, 'i>> {
    n.children()
        .filter(move |c| c.is_element() && c.tag_name().name() == name)
}

fn base_url(n: Node, parent: &Url) -> Url {
    children(n, "BaseURL")
        .next()
        .and_then(|b| b.text())
        .and_then(|t| join(parent, t))
        .unwrap_or_else(|| parent.clone())
}

fn join(base: &Url, rel: &str) -> Option<Url> {
    let mut u = base.join(rel.trim()).ok()?;
    if u.host_str() == base.host_str() && u.username().is_empty() {
        let _ = u.set_username(base.username());
        let _ = u.set_password(base.password());
    }
    Some(u)
}

/// Segments from `SegmentTemplate`s, outermost first (inner ones override).
fn template_segments(
    tpls: &[Node],
    rep_id: &str,
    bandwidth: u64,
    base: &Url,
    period_length: Option<f64>,
) -> Result<Segs, String> {
    let attr = |name: &str| tpls.iter().rev().find_map(|t| t.attribute(name));
    let num = |name: &str, default: u64| attr(name).and_then(|v| v.parse().ok()).unwrap_or(default);
    let timescale = num("timescale", 1).max(1);
    let start_number = num("startNumber", 1);
    let media = attr("media").ok_or("a segment template has no media address")?;
    let fill = |tpl: &str, number: u64, time: u64| {
        join(base, &expand(tpl, rep_id, number, time, bandwidth)).map(String::from)
    };
    let init = attr("initialization")
        .and_then(|i| fill(i, start_number, 0))
        .map(|url| Seg {
            url,
            range: None,
            key: None,
            seq: 0,
            duration: 0.0,
        });
    let mut segs = Vec::new();
    let timeline = tpls
        .iter()
        .rev()
        .find_map(|t| children(*t, "SegmentTimeline").next());
    if let Some(tl) = timeline {
        let end = period_length.map(|l| (l * timescale as f64) as u64);
        let entries: Vec<Node> = children(tl, "S").collect();
        let mut time = 0u64;
        let mut number = start_number;
        for (i, s) in entries.iter().enumerate() {
            if let Some(t) = s.attribute("t").and_then(|t| t.parse().ok()) {
                time = t;
            }
            let d: u64 = s.attribute("d").and_then(|d| d.parse().ok()).unwrap_or(0);
            if d == 0 {
                continue;
            }
            let r: i64 = s.attribute("r").and_then(|r| r.parse().ok()).unwrap_or(0);
            let next_t = entries
                .get(i + 1)
                .and_then(|n| n.attribute("t"))
                .and_then(|t| t.parse::<u64>().ok());
            let repeats = if r >= 0 {
                r as u64
            } else {
                // Until the next S, or the end of the period.
                let until = next_t
                    .or(end)
                    .ok_or("a segment timeline repeats without end")?;
                (until.saturating_sub(time)).div_ceil(d).saturating_sub(1)
            };
            for _ in 0..=repeats {
                segs.push(Seg {
                    url: fill(media, number, time).ok_or("bad segment address")?,
                    range: None,
                    key: None,
                    seq: number,
                    duration: d as f64 / timescale as f64,
                });
                time += d;
                number += 1;
            }
        }
    } else {
        let d = num("duration", 0);
        if d == 0 {
            return Err("a segment template has neither a duration nor a timeline".into());
        }
        let length = period_length.ok_or("the manifest doesn't say how long the stream is")?;
        let count = ((length * timescale as f64) / d as f64).ceil() as u64;
        for i in 0..count {
            let number = start_number + i;
            segs.push(Seg {
                url: fill(media, number, i * d).ok_or("bad segment address")?,
                range: None,
                key: None,
                seq: number,
                duration: d as f64 / timescale as f64,
            });
        }
    }
    Ok(Segs::List { init, segs })
}

fn list_segments(list: Node, base: &Url) -> Segs {
    let timescale: f64 = list
        .attribute("timescale")
        .and_then(|t| t.parse().ok())
        .unwrap_or(1.0);
    let duration: f64 = list
        .attribute("duration")
        .and_then(|d| d.parse::<f64>().ok())
        .map(|d| d / timescale.max(1.0))
        .unwrap_or(0.0);
    let init = children(list, "Initialization").next().map(|i| Seg {
        url: i
            .attribute("sourceURL")
            .and_then(|s| join(base, s))
            .unwrap_or_else(|| base.clone())
            .into(),
        range: i.attribute("range").and_then(range),
        key: None,
        seq: 0,
        duration: 0.0,
    });
    let segs = children(list, "SegmentURL")
        .enumerate()
        .map(|(i, s)| Seg {
            url: s
                .attribute("media")
                .and_then(|m| join(base, m))
                .unwrap_or_else(|| base.clone())
                .into(),
            range: s.attribute("mediaRange").and_then(range),
            key: None,
            seq: i as u64,
            duration,
        })
        .collect();
    Segs::List { init, segs }
}

/// "100-199" → (100, 100).
fn range(r: &str) -> Option<(u64, u64)> {
    let (a, b) = r.split_once('-')?;
    let (a, b): (u64, u64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (b >= a).then_some((a, b - a + 1))
}

/// Fill in `$RepresentationID$`, `$Number%05d$`, `$Time$`, `$Bandwidth$`, `$$`.
pub fn expand(tpl: &str, rep_id: &str, number: u64, time: u64, bandwidth: u64) -> String {
    let mut out = String::new();
    let mut rest = tpl;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find('$') else {
            out.push_str(&rest[i..]);
            return out;
        };
        let ident = &after[..j];
        let (name, format) = match ident.split_once('%') {
            Some((n, f)) => (n, Some(f)),
            None => (ident, None),
        };
        let width = format
            .and_then(|f| {
                f.trim_end_matches(['d', 'i', 'u'])
                    .trim_start_matches('0')
                    .parse()
                    .ok()
            })
            .unwrap_or(0usize);
        match name {
            "" => out.push('$'),
            "RepresentationID" => out.push_str(rep_id),
            "Number" => out.push_str(&format!("{number:0width$}")),
            "Time" => out.push_str(&format!("{time:0width$}")),
            "Bandwidth" => out.push_str(&format!("{bandwidth:0width$}")),
            _ => {
                out.push('$');
                out.push_str(ident);
                out.push('$');
            }
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    out
}

/// "PT1H2M3.5S", "P1DT2H" → seconds.
pub fn iso_duration(s: &str) -> Option<f64> {
    let s = s.trim().strip_prefix('P')?;
    let (date, time) = s.split_once('T').unwrap_or((s, ""));
    let mut total = 0.0;
    let mut add = |part: &str, units: &[(char, f64)]| -> Option<()> {
        let mut num = String::new();
        for c in part.chars() {
            if c.is_ascii_digit() || c == '.' {
                num.push(c);
            } else {
                let mult = units.iter().find(|(u, _)| *u == c)?.1;
                total += num.parse::<f64>().ok()? * mult;
                num.clear();
            }
        }
        num.is_empty().then_some(())
    };
    add(
        date,
        &[
            ('Y', 365.0 * 86400.0),
            ('M', 30.0 * 86400.0),
            ('W', 7.0 * 86400.0),
            ('D', 86400.0),
        ],
    )?;
    add(time, &[('H', 3600.0), ('M', 60.0), ('S', 1.0)])?;
    Some(total)
}

fn frame_rate(s: &str) -> Option<f64> {
    match s.split_once('/') {
        Some((a, b)) => Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?.max(1.0)),
        None => s.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MPD: &str = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10.5S">
  <BaseURL>https://cdn.example.com/show/</BaseURL>
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/$Number%05d$.m4s" startNumber="1" duration="4000"/>
      <Representation id="720" bandwidth="3000000" width="1280" height="720" codecs="avc1.64001f" frameRate="30000/1001"/>
      <Representation id="360" bandwidth="800000" width="640" height="360" codecs="avc1.4d401e"/>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="en">
      <SegmentTemplate timescale="48000" initialization="a/init.mp4" media="a/$Time$.m4s">
        <SegmentTimeline><S t="0" d="96000" r="2"/><S d="48000"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="aac" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
    <AdaptationSet mimeType="video/mp4">
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/>
      <Representation id="drm" bandwidth="1"><BaseURL>drm.mp4</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4">
      <Representation id="whole" bandwidth="64000"><BaseURL>audio/low.m4a</BaseURL><SegmentBase indexRange="800-1000"/></Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    #[test]
    fn manifests() {
        let url = Url::parse("https://example.com/m/manifest.mpd").unwrap();
        let mpd = parse(MPD, &url).unwrap();
        assert!(!mpd.live);
        assert_eq!(mpd.duration, Some(10.5));
        let sets = &mpd.periods[0].sets;
        assert_eq!(sets.len(), 4);
        assert_eq!(sets[0].kind, SetKind::Video);
        let v = &sets[0].reps[0];
        assert_eq!((v.height, v.bandwidth), (Some(720), 3_000_000));
        assert!((v.frame_rate.unwrap() - 29.97).abs() < 0.01);
        let Segs::List { init, segs } = &v.segs else {
            panic!()
        };
        assert_eq!(
            init.as_ref().unwrap().url,
            "https://cdn.example.com/show/720/init.mp4"
        );
        // 10.5 s in 4 s segments: 3 of them.
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[2].url, "https://cdn.example.com/show/720/00003.m4s");
        let Segs::List { segs, .. } = &sets[1].reps[0].segs else {
            panic!()
        };
        let times: Vec<_> = segs
            .iter()
            .map(|s| s.url.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(times, ["0.m4s", "96000.m4s", "192000.m4s", "288000.m4s"]);
        assert_eq!(sets[1].kind, SetKind::Audio);
        assert_eq!(sets[1].lang.as_deref(), Some("en"));
        assert!(sets[2].protected && !sets[0].protected);
        let Segs::Whole(u) = &sets[3].reps[0].segs else {
            panic!()
        };
        assert_eq!(u, "https://cdn.example.com/show/audio/low.m4a");
    }

    #[test]
    fn templates_and_durations() {
        assert_eq!(
            expand("$RepresentationID$-$Number%03d$-$$-$Time$", "v1", 7, 90, 5),
            "v1-007-$-90"
        );
        assert_eq!(expand("a$Bandwidth$b", "x", 0, 0, 128), "a128b");
        assert_eq!(iso_duration("PT1H2M3.5S"), Some(3723.5));
        assert_eq!(iso_duration("P1DT1S"), Some(86401.0));
        assert_eq!(iso_duration("PT0S"), Some(0.0));
        assert_eq!(iso_duration("1H"), None);
    }

    #[test]
    fn open_ended_repeats() {
        let mpd = r#"<MPD type="static" mediaPresentationDuration="PT10S"><Period>
<AdaptationSet mimeType="video/mp4"><SegmentTemplate timescale="1" media="$Number$.m4s">
<SegmentTimeline><S t="0" d="3" r="-1"/></SegmentTimeline></SegmentTemplate>
<Representation id="v" bandwidth="1"/></AdaptationSet></Period></MPD>"#;
        let m = parse(mpd, &Url::parse("http://h/x.mpd").unwrap()).unwrap();
        let Segs::List { segs, .. } = &m.periods[0].sets[0].reps[0].segs else {
            panic!()
        };
        assert_eq!(segs.len(), 4); // 0, 3, 6, 9
    }
}
