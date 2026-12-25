//! A small HTTP/1.1 server for tests: Range requests, keep-alive, optional
//! speed limit, and fault injection. Counts connections and requests so tests
//! can check that connections are reused.

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Default)]
pub struct ServerOptions {
    /// Ignore `Range` and always send the whole file with 200.
    pub no_ranges: bool,
    /// Bytes per second for each response (None = as fast as possible).
    pub rate: Option<u64>,
    /// Cut the connection after `cut_after` body bytes on this many responses
    /// (not counting the first request, the probe).
    pub fail_responses: usize,
    pub cut_after: usize,
    /// Throttle only response number `.0` (0 = the probe) to `.1` bytes/s,
    /// like one slow path to the server.
    pub slow_request: Option<(usize, u64)>,
    /// Response number `.0` (0 = the probe) sends `.1` bytes and then
    /// nothing more, with its connection left open.
    pub silent_request: Option<(usize, usize)>,
    /// With more than `.0` responses at once, send nothing to anyone for
    /// `.1`, like a firewall that blocks an address.
    pub block_above: Option<(usize, std::time::Duration)>,
    /// Make the first response (the probe) this many bytes shorter, like a
    /// page that is generated afresh, with a different size, for each request.
    pub probe_shorter_by: usize,
    /// Flip the byte at offset `.0` in the first `.1` responses that carry it
    /// (not counting the probe), like a faulty cache or proxy.
    pub corrupt: Option<(usize, usize)>,
    /// Flip every byte at an offset divisible by this, except in one-byte
    /// replies (the probe): a mirror that sends a subtly different file.
    pub corrupt_every: Option<usize>,
    /// Extra `Link` header values (mirrors, a Metalink).
    pub links: Vec<String>,
    /// Send a `Digest: SHA-256=…` header with the file's hash.
    pub digest: bool,
    /// Answer 503 while this many responses are already being sent.
    pub max_conns: Option<usize>,
    /// The status that `max_conns` answers with, if not 503, and after how
    /// many refusals nobody gets an answer any more (0: never).
    pub refuse_with: Option<&'static str>,
    pub block_after_refusals: usize,
    /// Let through only this many requests after the probe; the others get
    /// 429, and `block_after_refusals` holds for them too.
    pub max_requests: Option<usize>,
    /// A `max_requests` refusal takes this long to arrive.
    pub refuse_after: Duration,
    /// Answer 429 to this many requests after the probe, like a server that
    /// limits how fast requests may come.
    pub too_many_first: usize,
    /// Answer 429 to the first this many requests, the probe included.
    pub too_many_probe: usize,
    /// Answer 429 to a request (after the probe) that comes sooner than this
    /// after the last one let through: a limit on how often requests come.
    pub min_request_gap: Option<std::time::Duration>,
    /// Answer 403 unless the request head has all of these lines
    /// (lowercase, like `cookie: sid=abc`).
    pub require: Vec<String>,
    /// Answer every request with a redirect to this URL.
    pub redirect: Option<String>,
    /// While set, connections are dropped without an answer, and transfers
    /// stop mid-body: like the network going away.
    pub offline: Option<Arc<AtomicBool>>,
    /// The name in `Content-Disposition` (default "file.bin"); "" for none.
    pub filename: Option<String>,
    /// A `Content-Type` header.
    pub content_type: Option<String>,
    /// While set, requests are refused with 403 and transfers stop
    /// mid-body: like a link that has expired.
    pub expired: Option<Arc<AtomicBool>>,
    /// The `ETag` (default `"test-<size>"`).
    pub etag: Option<String>,
    /// A web page served at `/page` (its address is [`TestServer::page`]).
    pub page: Option<String>,
}

impl ServerOptions {
    fn is_offline(&self) -> bool {
        self.offline
            .as_ref()
            .is_some_and(|o| o.load(Ordering::SeqCst))
    }

    fn is_expired(&self) -> bool {
        self.expired
            .as_ref()
            .is_some_and(|o| o.load(Ordering::SeqCst))
    }
}

#[derive(Default)]
pub struct Stats {
    pub connections: AtomicUsize,
    pub requests: AtomicUsize,
    pub corrupted: AtomicUsize,
    /// Requests refused with 503 because of `max_conns`.
    pub refused: AtomicUsize,
    /// Requests after the probe, counted for `too_many_first` (429).
    pub too_many: AtomicUsize,
    /// Requests refused with 429 because of `min_request_gap`.
    pub too_soon: AtomicUsize,
    let_through: AtomicUsize,
    last_let_through: std::sync::Mutex<Option<std::time::Instant>>,
    /// Requests that carried a `Cookie` header.
    pub with_cookie: AtomicUsize,
    /// Bytes of the file sent, in all.
    pub sent: AtomicUsize,
    sending: AtomicUsize,
    failed: AtomicUsize,
    /// Times `block_above` struck, and until when it holds.
    pub blocks: AtomicUsize,
    blocked_until: std::sync::Mutex<Option<std::time::Instant>>,
}

impl Stats {
    /// Start counting anew for `max_requests` and its refusals.
    pub fn allow_again(&self) {
        self.requests.store(0, Ordering::SeqCst);
        self.let_through.store(0, Ordering::SeqCst);
        self.refused.store(0, Ordering::SeqCst);
    }

    fn is_blocked(&self) -> bool {
        let until = *self.blocked_until.lock().unwrap();
        until.is_some_and(|t| std::time::Instant::now() < t)
    }
}

/// Send nothing while `held`. False once the client has hung up.
async fn hold(sock: &TcpStream, held: impl Fn() -> bool) -> bool {
    while held() {
        let wait = Duration::from_millis(20);
        if let Ok(Ok(0) | Err(_)) = tokio::time::timeout(wait, sock.peek(&mut [0])).await {
            return false;
        }
        tokio::time::sleep(wait).await;
    }
    true
}

pub struct TestServer {
    pub url: String,
    /// The address of [`ServerOptions::page`].
    pub page: String,
    pub stats: Arc<Stats>,
}

/// Deterministic pseudo-random bytes (xorshift), so failures are reproducible.
pub fn test_data(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

pub async fn serve(data: Arc<Vec<u8>>, opts: ServerOptions) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/file.bin", listener.local_addr().unwrap());
    let page = format!("http://{}/page", listener.local_addr().unwrap());
    let stats = Arc::new(Stats::default());
    let st = stats.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            st.connections.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(handle(sock, data.clone(), opts.clone(), st.clone()));
        }
    });
    TestServer { url, page, stats }
}

async fn handle(mut sock: TcpStream, data: Arc<Vec<u8>>, opts: ServerOptions, stats: Arc<Stats>) {
    let mut buf = Vec::new();
    loop {
        // Read one request head.
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let mut tmp = [0u8; 4096];
            match sock.read(&mut tmp).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        };
        if opts.is_offline() {
            return;
        }
        let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
        buf.drain(..head_end);
        let request_no = stats.requests.fetch_add(1, Ordering::SeqCst);
        if head.lines().any(|l| l.starts_with("cookie:")) {
            stats.with_cookie.fetch_add(1, Ordering::SeqCst);
        }
        let reply = if let Some(html) = opts
            .page
            .as_ref()
            .filter(|_| head.starts_with("get /page "))
        {
            Some(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{html}",
                html.len()
            ))
        } else if opts.is_expired() {
            Some("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_owned())
        } else if let Some(to) = &opts.redirect {
            Some(format!(
                "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n"
            ))
        } else if !opts
            .require
            .iter()
            .all(|r| head.lines().any(|l| l.trim() == r))
        {
            Some("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_owned())
        } else {
            None
        };
        if let Some(reply) = reply {
            if sock.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
            continue;
        }

        let size = if request_no == 0 {
            data.len() - opts.probe_shorter_by
        } else {
            data.len()
        };
        let range = head
            .lines()
            .find_map(|l| l.strip_prefix("range: bytes="))
            .and_then(|r| r.trim().split_once('-'))
            .and_then(|(a, b)| {
                let a: usize = a.parse().ok()?;
                let b: usize = if b.is_empty() {
                    size - 1
                } else {
                    b.parse().ok()?
                };
                Some((a, b.min(size - 1)))
            });
        if request_no < opts.too_many_probe {
            let busy = "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n";
            if sock.write_all(busy.as_bytes()).await.is_err() {
                return;
            }
            continue;
        }
        if request_no > 0 && stats.too_many.fetch_add(1, Ordering::SeqCst) < opts.too_many_first {
            let busy = "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n";
            if sock.write_all(busy.as_bytes()).await.is_err() {
                return;
            }
            continue;
        }
        if let Some(gap) = opts.min_request_gap.filter(|_| request_no > 0) {
            let now = std::time::Instant::now();
            let too_soon = {
                let mut last = stats.last_let_through.lock().unwrap();
                let soon = last.is_some_and(|t| now < t + gap);
                if !soon {
                    *last = Some(now);
                }
                soon
            };
            if too_soon {
                stats.too_soon.fetch_add(1, Ordering::SeqCst);
                let busy = "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n";
                if sock.write_all(busy.as_bytes()).await.is_err() {
                    return;
                }
                continue;
            }
        }
        if let Some((max, time)) = opts.block_above {
            if stats.sending.load(Ordering::SeqCst) >= max && !stats.is_blocked() {
                *stats.blocked_until.lock().unwrap() = Some(std::time::Instant::now() + time);
                stats.blocks.fetch_add(1, Ordering::SeqCst);
            }
        }
        if !hold(&sock, || stats.is_blocked()).await {
            return;
        }
        // Taken at once: requests that come together mustn't all find it free.
        let most = opts.max_conns.unwrap_or(usize::MAX);
        let sending = Sending::start(&stats.sending, most);
        let spent = opts.max_requests.is_some_and(|max| {
            request_no > 0 && stats.let_through.fetch_add(1, Ordering::SeqCst) >= max
        });
        if sending.is_none() || spent {
            drop(sending);
            tokio::time::sleep(opts.refuse_after).await;
            let refused = stats.refused.fetch_add(1, Ordering::SeqCst) + 1;
            if refused == opts.block_after_refusals {
                *stats.blocked_until.lock().unwrap() =
                    Some(std::time::Instant::now() + Duration::from_secs(3600));
            }
            let status = match opts.refuse_with {
                _ if spent => "429 Too Many Requests",
                Some(status) => status,
                None => "503 Service Unavailable",
            };
            let busy = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
            if sock.write_all(busy.as_bytes()).await.is_err() {
                return;
            }
            continue;
        }
        let (start, end, status) = match range {
            Some((a, b)) if !opts.no_ranges && a <= b => (a, b, "206 Partial Content"),
            _ => (0, size - 1, "200 OK"),
        };
        let mut resp = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: {}\r\n",
            end - start + 1,
            opts.etag
                .clone()
                .unwrap_or_else(|| format!("\"test-{size}\""))
        );
        match opts.filename.as_deref() {
            Some("") => {}
            name => resp.push_str(&format!(
                "Content-Disposition: attachment; filename=\"{}\"\r\n",
                name.unwrap_or("file.bin")
            )),
        }
        if let Some(t) = &opts.content_type {
            resp.push_str(&format!("Content-Type: {t}\r\n"));
        }
        if !opts.no_ranges {
            resp.push_str("Accept-Ranges: bytes\r\n");
        }
        for link in &opts.links {
            resp.push_str(&format!("Link: {link}\r\n"));
        }
        if opts.digest {
            use base64::Engine;
            let mut h = relay_engine::Algorithm::Sha256.hasher();
            h.update(&data);
            let b64 = base64::engine::general_purpose::STANDARD.encode(h.finalize());
            resp.push_str(&format!("Digest: SHA-256={b64}\r\n"));
        }
        if status.starts_with("206") {
            resp.push_str(&format!("Content-Range: bytes {start}-{end}/{size}\r\n"));
        }
        resp.push_str("\r\n");
        if sock.write_all(resp.as_bytes()).await.is_err() {
            return;
        }
        if head.starts_with("head ") {
            // A HEAD reply has no body.
            continue;
        }

        let cut = request_no > 0
            && stats.failed.load(Ordering::SeqCst) < opts.fail_responses
            && stats.failed.fetch_add(1, Ordering::SeqCst) < opts.fail_responses;
        let mut body = std::borrow::Cow::Borrowed(&data[start..=end]);
        if let Some(every) = opts.corrupt_every.filter(|_| end > start) {
            let first = start.div_ceil(every) * every;
            for at in (first..=end).step_by(every) {
                body.to_mut()[at - start] ^= 0xff;
            }
        }
        if let Some((at, times)) = opts.corrupt {
            if request_no > 0
                && (start..=end).contains(&at)
                && stats.corrupted.fetch_add(1, Ordering::SeqCst) < times
            {
                body.to_mut()[at - start] ^= 0xff;
            }
        }
        let limit = if cut {
            opts.cut_after.min(body.len())
        } else {
            body.len()
        };
        let mut next = tokio::time::Instant::now();
        for (i, chunk) in body[..limit].chunks(16 * 1024).enumerate() {
            let silent = opts
                .silent_request
                .is_some_and(|(n, after)| n == request_no && i * 16 * 1024 >= after);
            if !hold(&sock, || silent || stats.is_blocked()).await {
                return;
            }
            if opts.is_offline() || opts.is_expired() || sock.write_all(chunk).await.is_err() {
                return;
            }
            stats.sent.fetch_add(chunk.len(), Ordering::SeqCst);
            let rate = match opts.slow_request {
                Some((n, slow)) if n == request_no => Some(slow),
                _ => opts.rate,
            };
            if let Some(rate) = rate {
                // By the clock: each sleep may take longer than asked, up to
                // twice as long on Windows. After a pause it doesn't catch up.
                let now = tokio::time::Instant::now();
                next = next.max(now - Duration::from_millis(50))
                    + Duration::from_secs_f64(chunk.len() as f64 / rate as f64);
                tokio::time::sleep_until(next).await;
            }
        }
        if cut {
            return; // drop the connection mid-body
        }
    }
}

/// Counts a response as being sent until dropped.
struct Sending<'a>(&'a AtomicUsize);

impl<'a> Sending<'a> {
    /// None when there are `most` already.
    fn start(sending: &'a AtomicUsize, most: usize) -> Option<Self> {
        let one_more = |n| (n < most).then_some(n + 1);
        let taken = sending.fetch_update(Ordering::SeqCst, Ordering::SeqCst, one_more);
        taken.is_ok().then(|| Sending(sending))
    }
}

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
