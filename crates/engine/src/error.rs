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
    /// No source answered, because of the network or a failing server.
    #[error("{0}")]
    Unreachable(String),
    /// The link no longer leads to the file: the server refuses it or has
    /// nothing there (HTTP 401, 403, 404 or 410), as when a link that
    /// works for a while has expired.
    #[error("{1}")]
    LinkDead(u16, String),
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

impl Error {
    /// A network problem that may go away by itself: a dropped or timed-out
    /// connection, a busy or failing server (5xx, 408, 429). Trying again
    /// later can work. Not: a missing file, refused access, a full disk, a
    /// damaged file.
    pub fn is_transient(&self) -> bool {
        let status = |code: u16| code >= 500 || code == 408 || code == 429;
        match self {
            Error::Http(e) => {
                !e.is_builder() && !e.is_redirect() && e.status().is_none_or(|s| status(s.as_u16()))
            }
            Error::Io(e) => network_io(e),
            Error::Status(code) | Error::RangeIgnored(code) => status(*code),
            Error::Busy(_) | Error::ClosedEarly | Error::Timeout | Error::Unreachable(_) => true,
            // The connection ended before the whole file arrived.
            Error::Incomplete { .. } => true,
            _ => false,
        }
    }
}

impl Error {
    /// The link stopped leading to the file ([`Error::LinkDead`], or a
    /// refusal partway through): a fresh link to the same file, from the
    /// page it came from, may let the download go on.
    pub fn is_link_dead(&self) -> bool {
        match self {
            Error::LinkDead(..) => true,
            Error::Status(code) | Error::RangeIgnored(code) => dead_status(*code),
            Error::Http(e) => e.status().is_some_and(|s| dead_status(s.as_u16())),
            _ => false,
        }
    }
}

/// HTTP statuses of a link that no longer leads to the file.
pub(crate) fn dead_status(code: u16) -> bool {
    matches!(code, 401 | 403 | 404 | 410)
}

impl Error {
    /// A few words on a network error, for a status line: "can't connect
    /// to the server", "the connection was lost"…
    pub fn brief(&self) -> String {
        match self {
            Error::Http(e) if e.is_connect() => "can't connect to the server".into(),
            Error::Http(e) if e.is_timeout() => "the server stopped answering".into(),
            Error::Http(e) => match e.status() {
                Some(s) => format!("the server answered HTTP {}", s.as_u16()),
                None => "the connection was lost".into(),
            },
            Error::Io(e) if network_io(e) => "the connection was lost".into(),
            Error::ClosedEarly | Error::Incomplete { .. } => "the connection was lost".into(),
            Error::Timeout => "no data for a while".into(),
            Error::Busy(code) => format!("the server is busy (HTTP {code})"),
            Error::Status(code) => format!("the server answered HTTP {code}"),
            other => other.to_string(),
        }
    }
}

/// An I/O error from a connection rather than from the disk.
fn network_io(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(
        e.kind(),
        ConnectionReset
            | ConnectionAborted
            | ConnectionRefused
            | NotConnected
            | BrokenPipe
            | TimedOut
            | UnexpectedEof
            | NetworkDown
            | NetworkUnreachable
            | HostUnreachable
    )
}
