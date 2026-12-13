/// Everything that can go wrong in a download.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
    #[error("server answered HTTP {0}")]
    Status(u16),
    #[error("server is busy or limits connections (HTTP {0})")]
    Busy(u16),
    #[error("server ignored the Range request (HTTP {0})")]
    RangeIgnored(u16),
    #[error("server returned the wrong byte range")]
    WrongRange,
    #[error("connection closed before the segment was complete")]
    ClosedEarly,
    #[error("no data received within the timeout")]
    Timeout,
    #[error("download incomplete: {done} of {total} bytes")]
    Incomplete { done: u64, total: u64 },
    #[error("{0} does not match its expected checksum")]
    ChecksumMismatch(String),
    #[error("piece {index} still failed its hash check after {attempts} downloads; no source sends it intact")]
    PieceKeepsFailing { index: usize, attempts: u32 },
    #[error("the piece hashes do not fit a file of {0} bytes")]
    PiecesDontFit(u64),
    #[error("{0}")]
    NoSources(String),
    #[error("torrent: {0}")]
    Torrent(String),
    #[error("bad metalink {0}")]
    Metalink(String),
    #[error("proxy: {0}")]
    Proxy(String),
    #[error("{0}")]
    Media(String),
    #[error("internal error: {0}")]
    Internal(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
