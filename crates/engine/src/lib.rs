//! Download engine: fetches one file over many HTTP connections at once, from
//! one server or several mirrors.
//!
//! - **Probe** the server with a one-byte `Range` request to learn the size,
//!   whether ranges work, and a safe file name ([`probe`]).
//! - **Segment** the file; every connection downloads one segment and writes
//!   straight into its place in a preallocated `.part` file.
//! - **Dynamic segmentation**: a connection that finishes takes half of the
//!   largest unfinished segment, so a slow segment never holds up the end.
//! - **Connection reuse**: connections come from a keep-alive pool, so later
//!   segments skip TCP/TLS setup. They are HTTP/1.1: with HTTP/2 all segments
//!   would share one.
//! - **Resume**: progress is checkpointed to a `.dmstate` file; cancelling and
//!   calling [`download`] again continues where it stopped.
//! - **Verification**: with piece hashes (e.g. from a Metalink), every piece
//!   is hashed as soon as it is on disk and fetched again if it is damaged;
//!   a whole-file hash is checked at the end ([`Checksums`]).
//! - **Mirrors**: [`plan`] gathers sources (given URLs, Metalinks, mirrors and
//!   hashes the server advertises) and [`select_sources`] keeps those serving
//!   the same file. Pieces come from all of them at once; a source that keeps
//!   failing or sending damaged pieces is dropped.
//! - **Connection tuning**: each source's connection count is tuned while
//!   downloading, and kept under any limit it signals with HTTP 429/503.
//! - **BitTorrent** (feature `torrent`): magnet links and `.torrent` files
//!   through librqbit ([`download_torrent`]).
//! - **Browser downloads**: the browser's cookies, referrer and user agent
//!   ([`build_browser_client`]), each cookie sent only where its site allows.
//! - **Streaming video**: HLS and DASH, with a choice of quality, joined
//!   into one file ([`media`]).
//! - **Speed limit** shared by every connection of every download that holds
//!   it, adjustable while they run ([`SpeedLimit`]).
//! - **Proxies** (HTTP, HTTPS, SOCKS5) and **site logins** (HTTP Basic auth,
//!   [`Login`]); see [`ClientOptions`].
//! - **Fallback** to a single stream when the server has no `Range` support.

mod auth;
mod browser;
mod detect;
mod download;
mod early;
mod error;
mod fileio;
pub mod grab;
mod limit;
pub mod media;
pub mod metalink;
pub mod page;
mod peek;
mod probe;
mod robots;
mod schedule;
mod servers;
mod sources;
mod space;
mod state;
#[cfg(feature = "torrent")]
mod torrent;
mod tuning;
mod verify;

pub use auth::{redact, with_credentials, with_login, Login};
pub use browser::{build_browser_client, BrowserContext, Cookie};
pub use detect::is_torrent;
pub use download::{
    download, ConnectionNews, Event, Options, Outcome, Progress, SourceStatus, Summary,
};
pub use early::{Early, EarlyFile, EarlyReader};
pub use error::{io_in_words, Error, Result};
pub use grab::{grab, Grabbed, GrabbedFile};
pub use limit::SpeedLimit;
pub use media::{
    download_media, is_stream_type, is_stream_url, media_info, stream_name, MediaChoice, MediaInfo,
    MediaOptions, MediaOutcome, MediaProgress, MediaStage, MediaSummary, Quality,
};
pub use page::{inspect, is_web_page, unsupported_site, Found, FoundKind, Inspection, Page};
pub use peek::{fetch_small, peek, Peek};
pub use probe::{probe, sanitize_filename, RemoteFile};
/// The HTTP client library the engine uses, for callers that need its types.
pub use reqwest;
pub use servers::{Room, ServerLimits};
pub use sources::{plan, select_sources, Plan, Rejected, Request, Selection, Target};
pub use state::adopt as keep_progress_for_new_link;
#[cfg(feature = "torrent")]
pub use torrent::{
    download_torrent, magnet_glance, torrent_glance, torrent_info, ChooseFolder, PeerConnection,
    PeerInfo, TorrentFile, TorrentGlance, TorrentInfo, TorrentOptions, TorrentOutcome,
    TorrentProgress, TorrentState, TorrentSummary,
};
pub use verify::{hash_range, Algorithm, Checksum, Checksums, Hasher, Pieces};

use std::time::Duration;

/// The `User-Agent` the engine sends, unless the browser's is given.
pub const USER_AGENT: &str = concat!("Relay/", env!("CARGO_PKG_VERSION"));

/// An HTTP client set up for downloading: keep-alive pool, a connection for each
/// request at a time, the system's trusted certificates and proxy settings.
pub fn build_client(connect_timeout: Duration) -> Result<reqwest::Client> {
    build_client_with(&ClientOptions {
        connect_timeout,
        ..ClientOptions::default()
    })
}

/// How to build the HTTP client.
#[derive(Debug, Clone, Default)]
pub struct ClientOptions {
    pub connect_timeout: Duration,
    /// `http://host:port`, `https://…`, `socks5://…` (with an optional
    /// `user:pass@`), or "direct" for none. `None`: the system's settings.
    pub proxy: Option<String>,
    /// The browser's cookies, referrer and user agent.
    pub browser: Option<BrowserContext>,
}

/// An HTTP client with these options.
pub fn build_client_with(opts: &ClientOptions) -> Result<reqwest::Client> {
    client_builder_with(opts)?.build().map_err(Error::no_client)
}

fn client_builder_with(opts: &ClientOptions) -> Result<reqwest::ClientBuilder> {
    let mut builder = match &opts.browser {
        Some(ctx) => browser::builder(opts.connect_timeout, ctx),
        None => client_builder(opts.connect_timeout).user_agent(USER_AGENT),
    };
    if let Some(proxy) = opts
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        builder = match proxy {
            "direct" | "none" => builder.no_proxy(),
            url => builder.proxy(parse_proxy(url)?),
        };
    }
    Ok(builder)
}

/// Check a proxy setting: `http://`, `https://`, `socks5://` or `socks5h://`.
pub fn parse_proxy(url: &str) -> Result<reqwest::Proxy> {
    let scheme = url.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
    match scheme.as_deref() {
        Some("http" | "https" | "socks5" | "socks5h") => {}
        _ => {
            return Err(Error::Proxy(format!(
                "{url:?} isn't a proxy address; use http://host:port or socks5://host:port"
            )))
        }
    }
    reqwest::Proxy::all(url).map_err(|e| Error::Proxy(format!("{url:?}: {e}")))
}

fn client_builder(connect_timeout: Duration) -> reqwest::ClientBuilder {
    // reqwest is built without a bundled crypto backend; install the one this
    // build was compiled with. Ignore the error if one is already installed.
    let _ = crypto_provider().install_default();
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        // HTTP/2 would put all parts of a file on one connection, and that one's
        // speed is what many parts are there to get around.
        .http1_only()
        .pool_max_idle_per_host(64)
}

/// aws-lc: post-quantum hybrid key exchange (X25519MLKEM768) preferred.
#[cfg(feature = "aws-lc")]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// ring: the fallback for machines that cannot build aws-lc. rustls marks it
/// deprecated because it has no post-quantum key exchange.
#[cfg(all(feature = "ring", not(feature = "aws-lc")))]
#[allow(deprecated)]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[cfg(not(any(feature = "aws-lc", feature = "ring")))]
compile_error!("enable a TLS backend: the `aws-lc` (default) or `ring` feature");

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    /// Each part of a file gets a connection of its own, also where the server
    /// has HTTP/2.
    #[tokio::test]
    async fn https_connections_are_not_shared() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/", server.local_addr().unwrap());
        let opts = ClientOptions {
            connect_timeout: Duration::from_secs(5),
            proxy: Some("direct".into()),
            ..Default::default()
        };
        let client = build_client_with(&opts).unwrap();
        let request = tokio::spawn(client.get(url).send());
        let (mut conn, _) = server.accept().await.unwrap();
        // The client's first message names the protocols it speaks. It can come in
        // pieces: a TLS record says how long it is.
        let mut head = [0u8; 5];
        conn.read_exact(&mut head).await.unwrap();
        let mut hello = vec![0u8; u16::from_be_bytes([head[3], head[4]]) as usize];
        conn.read_exact(&mut hello).await.unwrap();
        request.abort();
        assert!(!hello.windows(3).any(|w| w == b"\x02h2"));
    }
}
