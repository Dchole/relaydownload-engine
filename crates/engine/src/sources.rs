//! Where to download from: gathering candidate URLs (given, from a Metalink,
//! advertised by the server) and checking that each serves the same file.

use crate::error::{Error, Result};
use crate::metalink::{self, Metalink};
use crate::probe::{parse_content_range, probe, RemoteFile};
use crate::verify::{Checksum, Checksums};
use futures_util::future::join_all;
use reqwest::{header, Client, StatusCode};
use std::time::Duration;

/// Candidates checked at most; more is never useful and costs requests.
const MAX_CANDIDATES: usize = 32;
/// Bytes compared per spot-check.
const SPOT_BYTES: u64 = 16 * 1024;

/// What to download: the file, the URLs that serve it, and its checksums.
#[derive(Debug, Clone)]
pub struct Target {
    /// The reference server's answer: size, Range support, name, validator.
    pub file: RemoteFile,
    /// URLs serving the same file, the reference's first. Pieces are fetched
    /// from all of them at once.
    pub sources: Vec<String>,
    pub checksums: Checksums,
}

impl Target {
    /// Just the one URL that was probed, without checksums.
    pub fn new(file: RemoteFile) -> Self {
        Target {
            sources: vec![file.url.clone()],
            file,
            checksums: Checksums::default(),
        }
    }
}

/// A candidate that was not used, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub url: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct Selection {
    pub reference: RemoteFile,
    /// Final URLs (after redirects) that passed every check, best first.
    pub sources: Vec<String>,
    pub rejected: Vec<Rejected>,
}

/// Probe every candidate and keep those that serve the same file.
///
/// The reference is the first candidate (in order) that supports `Range` and,
/// if `expected_size` is given, has that size. Every other candidate must
/// support `Range`, have the same size, and send the same bytes at the start,
/// middle and end of the file. (Per-piece hashes, when known, catch any
/// difference elsewhere during the download.)
pub async fn select_sources(
    client: &Client,
    candidates: &[String],
    expected_size: Option<u64>,
    timeout: Duration,
) -> Result<Selection> {
    select_probed(client, candidates, None, expected_size, timeout).await
}

/// [`select_sources`], with the first candidate's probe already made (`known`)
/// so that it isn't asked again: one round trip less before downloading.
async fn select_probed(
    client: &Client,
    candidates: &[String],
    known: Option<RemoteFile>,
    expected_size: Option<u64>,
    timeout: Duration,
) -> Result<Selection> {
    let probes = join_all(candidates.iter().enumerate().map(|(i, u)| {
        let known = known.clone().filter(|_| i == 0);
        async move {
            if let Some(k) = known {
                return Ok(k);
            }
            match tokio::time::timeout(timeout, probe(client, u)).await {
                Ok(r) => r,
                Err(_) => Err(Error::Timeout),
            }
        }
    }))
    .await;
    let mut rejected = Vec::new();
    let mut infos = Vec::new();
    let mut first_error = None;
    for (url, result) in candidates.iter().zip(probes) {
        match result {
            Ok(info) => infos.push((url.clone(), info)),
            Err(e) => {
                rejected.push(Rejected {
                    url: crate::auth::redact(url),
                    reason: format!("unreachable ({})", short_error(&e)),
                });
                first_error.get_or_insert(e);
            }
        }
    }
    let size_ok = |i: &RemoteFile| expected_size.is_none() || i.size == expected_size;
    let reference = infos
        .iter()
        .position(|(_, i)| i.ranges && size_ok(i))
        .or_else(|| infos.iter().position(|(_, i)| size_ok(i)));
    let Some(r) = reference else {
        if let Some(e) = first_error
            .as_ref()
            .filter(|e| infos.is_empty() && e.is_transient())
        {
            return Err(Error::Unreachable(if candidates.len() == 1 {
                unreachable(e)
            } else {
                format!("no source could be reached; the first: {}", unreachable(e))
            }));
        }
        if let Some(code) = first_error
            .as_ref()
            .filter(|_| infos.is_empty())
            .and_then(status_of)
            .filter(|&c| crate::error::dead_status(c))
        {
            let e = first_error.as_ref().unwrap();
            return Err(Error::LinkDead(
                code,
                if candidates.len() == 1 {
                    unreachable(e)
                } else {
                    format!("no source could be reached; the first: {}", unreachable(e))
                },
            ));
        }
        return Err(Error::NoSources(match (expected_size, infos.is_empty()) {
            (_, true) => match first_error {
                Some(e) if candidates.len() == 1 => unreachable(&e),
                Some(e) => format!("no source could be reached; the first: {}", unreachable(&e)),
                None => "no source could be reached".into(),
            },
            (Some(size), false) => format!("no source serves a file of {size} bytes"),
            (None, false) => "no usable source".into(),
        }));
    };
    let (_, reference) = infos.remove(r);

    if !reference.ranges {
        // Without Range support there is nothing to split between sources.
        rejected.extend(infos.into_iter().map(|(url, _)| Rejected {
            url,
            reason: "not needed: the first source can't send parts of the file".into(),
        }));
        return Ok(Selection {
            sources: vec![reference.url.clone()],
            reference,
            rejected,
        });
    }

    let size = reference.size.unwrap_or(0);
    let mut offsets = vec![
        0,
        (size / 2).saturating_sub(SPOT_BYTES / 2),
        size.saturating_sub(SPOT_BYTES),
    ];
    offsets.dedup();
    offsets.retain(|&o| o < size);
    // Samples to compare the others against: none needed without others,
    // and fetched at once rather than one round trip after another.
    let comparable = infos
        .iter()
        .any(|(_, i)| i.ranges && i.size == reference.size);
    let mut samples = Vec::new();
    if comparable {
        let fetched =
            join_all(offsets.iter().map(|&o| {
                fetch_range(client, &reference.url, o, SPOT_BYTES.min(size - o), timeout)
            }))
            .await;
        for (&o, got) in offsets.iter().zip(fetched) {
            samples.push((o, got?));
        }
    }

    let checks = join_all(infos.iter().map(|(_, info)| {
        let samples = &samples;
        async move {
            if !info.ranges {
                return Some("no Range support".to_owned());
            }
            if info.size != reference.size {
                return Some(format!(
                    "size {} instead of {size}",
                    info.size.map_or("unknown".into(), |s| s.to_string())
                ));
            }
            for (o, want) in samples {
                match fetch_range(client, &info.url, *o, want.len() as u64, timeout).await {
                    Ok(got) if got == *want => {}
                    Ok(_) => return Some(format!("different content at byte {o}")),
                    Err(e) => return Some(format!("spot check failed ({})", short_error(&e))),
                }
            }
            None
        }
    }))
    .await;

    let mut sources = vec![reference.url.clone()];
    for ((url, info), problem) in infos.into_iter().zip(checks) {
        match problem {
            Some(reason) => rejected.push(Rejected { url, reason }),
            // Two candidates can redirect to the same place.
            None if sources.contains(&info.url) => {}
            None => sources.push(info.url),
        }
    }
    Ok(Selection {
        reference,
        sources,
        rejected,
    })
}

/// An error without the URL (already shown) and without nested detail.
/// Why a source can't be used, for someone who isn't an HTTP expert.
fn status_of(e: &Error) -> Option<u16> {
    match e {
        Error::Http(h) => h.status().map(|s| s.as_u16()),
        Error::Status(s) => Some(*s),
        _ => None,
    }
}

fn unreachable(e: &Error) -> String {
    match status_of(e) {
        Some(401) => "the site asks for a user name and password (HTTP 401)".into(),
        Some(s @ 403) => format!(
            "the server refused access (HTTP {s}); the link may need a sign-in, \
             or may have expired"
        ),
        Some(404 | 410) => "the server has no file at this link (HTTP 404)".into(),
        _ => match e {
            Error::Http(_) => format!("the server couldn't be reached ({})", short_error(e)),
            other => other.to_string(),
        },
    }
}

fn short_error(e: &Error) -> String {
    match e {
        Error::Http(h) if h.is_connect() => "can't connect".into(),
        Error::Http(h) if h.is_timeout() => "timed out".into(),
        Error::Http(h) => h.status().map_or_else(
            || "request failed".into(),
            |s| format!("HTTP {}", s.as_u16()),
        ),
        other => other.to_string(),
    }
}

/// GET `len` bytes at `start`, which must come back as a matching 206.
async fn fetch_range(
    client: &Client,
    url: &str,
    start: u64,
    len: u64,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let get = async {
        let resp = client
            .get(url)
            .header(
                header::RANGE,
                format!("bytes={}-{}", start, start + len - 1),
            )
            .send()
            .await?;
        if resp.status() != StatusCode::PARTIAL_CONTENT {
            return Err(Error::RangeIgnored(resp.status().as_u16()));
        }
        let got = resp
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range);
        if got.map(|(s, _, _)| s) != Some(start) {
            return Err(Error::WrongRange);
        }
        Ok(resp.bytes().await?.to_vec())
    };
    tokio::time::timeout(timeout, get)
        .await
        .map_err(|_| Error::Timeout)?
}

/// What the user asked for.
#[derive(Debug, Clone)]
pub struct Request {
    /// URLs of the file; several are mirrors of the same file. The first may
    /// be a Metalink (recognised by its `.meta4` or `.metalink` extension).
    pub urls: Vec<String>,
    /// A Metalink file path or URL.
    pub metalink: Option<String>,
    /// The expected hash of the whole file; overrides any other source.
    pub checksum: Option<Checksum>,
    /// Use mirrors and Metalinks the server advertises.
    pub discover: bool,
    /// Limit for each probe and spot check.
    pub timeout: Duration,
}

/// The result of [`plan`]: what to download, and what was learned on the way.
#[derive(Debug, Clone)]
pub struct Plan {
    pub target: Target,
    /// A safe file name: from the Metalink, else from the server.
    pub name: String,
    /// Candidates that were checked (for reporting).
    pub candidates: Vec<String>,
    pub rejected: Vec<Rejected>,
    /// Human-readable remarks: where mirrors and checksums came from.
    pub notes: Vec<String>,
}

/// Gather candidates (given URLs, a Metalink, mirrors the server advertises),
/// check them with [`select_sources`] and collect the checksums.
pub async fn plan(client: &Client, req: &Request) -> Result<Plan> {
    let mut urls = req.urls.clone();
    let mut notes = Vec::new();
    let mut metalink_src = req.metalink.clone();
    if metalink_src.is_none()
        && urls
            .first()
            .is_some_and(|u| metalink::looks_like_metalink(u))
    {
        metalink_src = Some(urls.remove(0));
    }
    let mut ml = match &metalink_src {
        Some(src) => {
            let ml = metalink::load(client, src).await?;
            notes.push(describe_metalink("Metalink", &ml));
            urls.extend(ml.urls.iter().cloned());
            Some(ml)
        }
        None => None,
    };
    if urls.is_empty() {
        return Err(Error::NoSources("no URL to download from".into()));
    }

    let mut first_probe = None;
    if req.discover {
        if let Ok(Ok(first)) = tokio::time::timeout(req.timeout, probe(client, &urls[0])).await {
            first_probe = Some(first.clone());
            if !first.mirrors.is_empty() {
                notes.push(format!(
                    "The server lists {} mirror(s)",
                    first.mirrors.len()
                ));
                urls.extend(first.mirrors.iter().cloned());
            }
            if let (None, Some(link)) = (&ml, &first.metalink) {
                match metalink::load(client, link).await {
                    Ok(found) => {
                        notes.push(describe_metalink("The server links a Metalink", &found));
                        urls.extend(found.urls.iter().cloned());
                        ml = Some(found);
                    }
                    Err(e) => notes.push(format!("Could not use the server's Metalink: {e}")),
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    urls.retain(|u| seen.insert(u.clone()));
    if urls.len() > MAX_CANDIDATES {
        notes.push(format!(
            "Checking the first {MAX_CANDIDATES} of {} sources",
            urls.len()
        ));
        urls.truncate(MAX_CANDIDATES);
    }

    let expected_size = ml.as_ref().and_then(|m| m.size);
    // The first URL stays first through the de-duplication above.
    let sel = select_probed(client, &urls, first_probe, expected_size, req.timeout).await?;

    let mut checksums = Checksums::default();
    if let Some(ml) = &ml {
        checksums = ml.checksums.clone();
    }
    if let Some(c) = &req.checksum {
        checksums.whole = Some(c.clone());
    } else if checksums.whole.is_none() {
        if let Some(d) = &sel.reference.digest {
            notes.push(format!("The server gives the file's {} hash", d.algorithm));
            checksums.whole = Some(d.clone());
        }
    }
    if let (Some(p), Some(size)) = (&checksums.pieces, sel.reference.size) {
        if !p.fits(size) {
            notes.push("Ignoring piece hashes that don't fit the file's size".into());
            checksums.pieces = None;
        }
    }
    let name = ml
        .as_ref()
        .and_then(|m| m.name.clone())
        .unwrap_or_else(|| sel.reference.filename.clone());
    Ok(Plan {
        target: Target {
            file: sel.reference,
            sources: sel.sources,
            checksums,
        },
        name,
        candidates: urls,
        rejected: sel.rejected,
        notes,
    })
}

fn describe_metalink(what: &str, ml: &Metalink) -> String {
    let mut parts = vec![format!("{} URL(s)", ml.urls.len())];
    if let Some(w) = &ml.checksums.whole {
        parts.push(format!("{} hash", w.algorithm));
    }
    if let Some(p) = &ml.checksums.pieces {
        parts.push(format!("{} {} piece hashes", p.count(), p.algorithm));
    }
    format!("{what}: {}", parts.join(", "))
}
