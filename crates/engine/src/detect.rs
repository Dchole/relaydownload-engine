//! Telling torrents from HTTP downloads. Always built, so a build without
//! the `torrent` feature can still say why it can't fetch a magnet link.

use std::path::Path;

/// Does this look like a torrent: a magnet link, a `.torrent` file or URL, or
/// a bare info hash?
pub fn is_torrent(source: &str) -> bool {
    let s = source.trim();
    let path = s.split(['?', '#']).next().unwrap_or("");
    let hex_hash = s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    s.to_ascii_lowercase().starts_with("magnet:")
        || path.to_ascii_lowercase().ends_with(".torrent")
        || (hex_hash && !Path::new(s).exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_torrents() {
        assert!(is_torrent(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
        ));
        assert!(is_torrent("https://example.com/a.iso.torrent?x=1"));
        assert!(is_torrent("C:\\Downloads\\A.TORRENT"));
        assert!(is_torrent("0123456789abcdef0123456789abcdef01234567"));
        assert!(!is_torrent("https://example.com/a.iso"));
        assert!(!is_torrent("a.iso.meta4"));
    }
}
