/// Everything that can go wrong in a download.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
    /// The file doesn't fit on the disk: it needs `needed` more bytes, and of
    /// the `free` ones, other running downloads still need `promised`.
    #[error("{}", no_space(*.needed, *.free, *.promised))]
    NoSpace {
        needed: u64,
        free: u64,
        promised: u64,
    },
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
    /// No connection to a source could be made at all: its address isn't
    /// found, nothing answers there, or the network is down (or wants a
    /// proxy).
    #[error("{0}")]
    NoConnection(String),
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
    /// Small Linux systems (containers, above all) come without any.
    #[error(
        "this system has no certificates to check servers with; install its ca-certificates package"
    )]
    NoCertificates,
    #[error("{0}")]
    Media(String),
    #[error("internal error: {0}")]
    Internal(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// Why an HTTP client couldn't be made.
    pub(crate) fn no_client(e: reqwest::Error) -> Self {
        let mut source = std::error::Error::source(&e);
        while let Some(s) = source {
            if s.to_string().contains("CA certificates") {
                return Error::NoCertificates;
            }
            source = s.source();
        }
        Error::Http(e)
    }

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
            Error::Busy(_)
            | Error::ClosedEarly
            | Error::Timeout
            | Error::Unreachable(_)
            | Error::NoConnection(_) => true,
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
            Error::Io(e) => io_in_words(e),
            Error::ClosedEarly | Error::Incomplete { .. } => "the connection was lost".into(),
            Error::Timeout => "no data for a while".into(),
            Error::Busy(code) => format!("the server is busy (HTTP {code})"),
            Error::Status(code) => format!("the server answered HTTP {code}"),
            other => other.to_string(),
        }
    }
}

impl Error {
    /// The error in plain words, naming the server: "can't connect to
    /// example.com". `url` is what was asked for, when the error doesn't
    /// say it itself.
    pub fn in_words(&self, url: Option<&str>) -> String {
        let own = match self {
            Error::Http(e) => e.url().cloned(),
            _ => None,
        };
        let host = own
            .or_else(|| reqwest::Url::parse(url?).ok())
            .and_then(|u| {
                let host = u.host_str()?;
                Some(match u.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_owned(),
                })
            });
        // As the one who does something, and as where it's done.
        let the_server = match &host {
            Some(h) => format!("the server at {h}"),
            None => "the server".into(),
        };
        let place = host.unwrap_or_else(|| "the server".into());
        let status = match self {
            Error::Http(e) => e.status().map(|s| s.as_u16()),
            Error::Status(s) | Error::Busy(s) => Some(*s),
            _ => None,
        };
        match (status, self) {
            (Some(401), _) => {
                format!(
                    "{the_server} asks for a user name and password (HTTP 401)")
            }
            (Some(403), _) => format!(
                "{the_server} refused access (HTTP 403); the link may need a sign-in, or may have expired"),
            (Some(s @ (404 | 410)), _) => {
                format!("{the_server} has no file at this link (HTTP {s})")
            }
            (Some(s @ (429 | 503)), _) => {
                format!("{the_server} is too busy right now (HTTP {s})")
            }
            (Some(s @ 500..), _) => format!("{the_server} has a problem (HTTP {s})"),
            (Some(s), _) => format!("{the_server} answered HTTP {s}"),
            (None, Error::Http(e)) if e.is_timeout() => {
                format!("{the_server} didn't answer in time")
            }
            (None, Error::Http(e)) if e.is_connect() => match why_no_connection(e) {
                NoLink::Name => format!("can't find {place}"),
                NoLink::Certificate => format!(
                    "{the_server} has a security certificate that can't be trusted, so the connection \
                     isn't safe"),
                NoLink::Proxy => format!("the proxy couldn't connect to {place}"),
                NoLink::Other => format!("can't connect to {place}"),
            },
            (None, Error::Http(e)) if e.is_builder() => "that isn't a web link".into(),
            (None, Error::Http(e)) if e.is_redirect() => {
                format!("{the_server} sends the link round in circles")
            }
            (None, Error::Http(_)) => format!("{the_server} broke off the connection"),
            (None, Error::Timeout) => format!("{the_server} didn't answer in time"),
            (None, Error::Io(e)) => io_in_words(e),
            (None, other) => other.to_string(),
        }
    }

    /// Was no connection made at all (rather than an answer refused)?
    pub fn no_connection(&self) -> bool {
        match self {
            Error::NoConnection(_) | Error::Timeout => true,
            Error::Http(e) => {
                e.is_timeout()
                    || (e.is_connect() && !matches!(why_no_connection(e), NoLink::Certificate))
            }
            _ => false,
        }
    }
}

enum NoLink {
    Name,
    Certificate,
    Proxy,
    Other,
}

/// Why a connection failed, which the HTTP client only says in the text of
/// the errors underneath.
fn why_no_connection(e: &reqwest::Error) -> NoLink {
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        let text = cause.to_string();
        if text.contains("dns error") || text.contains("failed to lookup address") {
            return NoLink::Name;
        }
        if text.contains("certificate") {
            return NoLink::Certificate;
        }
        if text.contains("tunnel") || text.contains("proxy") || text.contains("SOCKS") {
            return NoLink::Proxy;
        }
        source = cause.source();
    }
    NoLink::Other
}

fn no_space(needed: u64, free: u64, promised: u64) -> String {
    use crate::media::bytes;
    let (needed, has) = (bytes(needed), bytes(free));
    let mut text = format!("not enough space on the disk: it needs {needed}, and {has} is free");
    if promised > 0 {
        let promised = bytes(promised);
        text += &format!(", of which other downloads still need {promised}");
    }
    text
}

/// A file error in plain words, to follow "can't save the file:".
pub fn io_in_words(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        _ if network_io(e) => "the connection was lost".into(),
        StorageFull | QuotaExceeded => "the disk is full".into(),
        PermissionDenied => "permission was denied".into(),
        ReadOnlyFilesystem => "the disk can only be read, not written to".into(),
        FileTooLarge => {
            "the file is too big for this disk (one formatted as FAT32 takes at most 4 GB a file)"
                .into()
        }
        NotFound => "the file or its folder isn't there".into(),
        // The system's own words, without its number.
        _ => {
            let text = e.to_string();
            let text = text.split(" (os error").next().unwrap_or(&text);
            text.trim_end_matches('.').to_owned()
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn failure(url: &str) -> Error {
        // Not through a proxy, which would answer for the server.
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        client.get(url).send().await.unwrap_err().into()
    }

    #[tokio::test]
    async fn network_errors_name_the_server() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let e = failure(&format!("http://user:secret@127.0.0.1:{port}/a.bin")).await;
        assert_eq!(
            e.in_words(None),
            format!("can't connect to 127.0.0.1:{port}")
        );
        assert!(e.no_connection());

        let e = failure("http://no-such-host.invalid/a.bin").await;
        assert_eq!(e.in_words(None), "can't find no-such-host.invalid");
        assert!(e.no_connection());
    }

    #[test]
    fn file_errors_in_plain_words() {
        let io = |k: std::io::ErrorKind| Error::Io(k.into()).in_words(None);
        assert_eq!(io(std::io::ErrorKind::StorageFull), "the disk is full");
        assert_eq!(
            io(std::io::ErrorKind::ConnectionReset),
            "the connection was lost"
        );
        // Not "(os error 20)".
        #[cfg(unix)]
        assert_eq!(
            io_in_words(&std::io::Error::from_raw_os_error(20)),
            "Not a directory"
        );
    }

    #[test]
    fn answers_name_the_server_when_its_known() {
        let url = Some("https://example.com/a.bin?token=secret");
        assert_eq!(
            Error::Status(404).in_words(url),
            "the server at example.com has no file at this link (HTTP 404)"
        );
        assert_eq!(
            Error::Timeout.in_words(None),
            "the server didn't answer in time"
        );
        assert!(!Error::Status(404).no_connection());
    }
}
