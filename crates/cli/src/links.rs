//! The links to download: checked before anything starts, and read from a
//! file with `--input-file`.

use relay_engine::is_torrent;
use relay_engine::reqwest::Url;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The links in the file at `path` (`-`: standard input), one on each line.
/// Empty lines and those starting with # are left out.
pub fn read_list(path: &Path) -> anyhow::Result<Vec<String>> {
    let mut bytes = Vec::new();
    let read = if path == Path::new("-") {
        std::io::stdin().read_to_end(&mut bytes)
    } else {
        std::fs::File::open(path).and_then(|mut f| f.read_to_end(&mut bytes))
    };
    if let Err(e) = read {
        let shown = path.display().to_string();
        if shown.contains("://") {
            anyhow::bail!("-i takes a file with links in it; to download {shown}, leave out -i");
        }
        let why = match e.kind() {
            std::io::ErrorKind::NotFound => "there's no such file".to_owned(),
            _ => e.to_string(),
        };
        anyhow::bail!("can't read the links in {shown}: {why}");
    }
    let links = list(&text(&bytes));
    if links.is_empty() {
        anyhow::bail!("there are no links in {}", path.display());
    }
    Ok(links)
}

/// Text as editors and shells save it: UTF-8, or UTF-16 with its mark, as
/// Windows PowerShell's `>` writes.
fn text(bytes: &[u8]) -> String {
    let utf16 = |unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|b| unit([b[0], b[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xff, 0xfe, ..] => utf16(u16::from_le_bytes),
        [0xfe, 0xff, ..] => utf16(u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn list(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

/// A folder's path as it was typed: `~` is the home folder, also where the
/// shell doesn't say so (Windows).
pub fn folder(given: &str) -> Result<PathBuf, String> {
    let rest = given.strip_prefix('~');
    if let (Some(rest), Some(home)) = (rest, std::env::home_dir()) {
        if rest.is_empty() || rest.starts_with(['/', std::path::MAIN_SEPARATOR]) {
            let rest = rest.trim_start_matches(['/', std::path::MAIN_SEPARATOR]);
            return Ok(home.join(rest));
        }
    }
    if given.is_empty() {
        return Err("give the folder's name".into());
    }
    Ok(PathBuf::from(given))
}

/// `given` as something that can be downloaded: a web link (https:// is
/// added when it's left out), a torrent, or a Metalink file. The error says
/// what's wrong with it.
pub fn check(given: &str) -> Result<String, String> {
    let link = given.trim();
    if link.is_empty() {
        return Err("one of the links is empty".into());
    }
    if is_torrent(link) || is_metalink_file(link) {
        return Ok(link.to_owned());
    }
    if let Some((scheme, _)) = link.split_once("://") {
        if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
            return Err(format!(
                "relay can't download {scheme}:// links, only http, https, magnet links and \
                 torrents: {link}"
            ));
        }
        return match Url::parse(link) {
            Ok(_) => Ok(link.to_owned()),
            Err(e) => Err(format!("{link} isn't a link that works: {e}")),
        };
    }
    // As a browser's address bar takes it: example.com/file.zip.
    let host = link.split(['/', '?', '#']).next().unwrap_or("");
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    let local = name == "localhost" || name.parse::<std::net::IpAddr>().is_ok();
    if (local || name.contains('.')) && !Path::new(link).exists() {
        let scheme = if local { "http" } else { "https" };
        let link = format!("{scheme}://{link}");
        if Url::parse(&link).is_ok() {
            return Ok(link);
        }
    }
    Err(format!(
        "{given:?} isn't a link or a command. Links look like https://example.com/file.zip; \
         the commands are add, list, pause and resume (see relay --help)"
    ))
}

fn is_metalink_file(link: &str) -> bool {
    let lower = link.to_ascii_lowercase();
    !lower.contains("://") && (lower.ends_with(".meta4") || lower.ends_with(".metalink"))
}

/// Do these links lead to more than one server?
pub fn on_several_hosts(links: &[String]) -> bool {
    let mut hosts: Vec<String> = links
        .iter()
        .filter_map(|l| Url::parse(l).ok()?.host_str().map(str::to_owned))
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts.len() > 1
}

/// What to call a link before its file's name is known: the last part of
/// its path, else the server.
pub fn label(link: &str) -> String {
    // A file here (on Windows, C: would read as a link's scheme).
    let Some(url) = Url::parse(link).ok().filter(|_| !Path::new(link).exists()) else {
        let name = Path::new(link).file_name();
        return name.map_or(link.into(), |n| n.to_string_lossy().into_owned());
    };
    if url.scheme() == "magnet" {
        let name = url.query_pairs().find(|(k, _)| k == "dn");
        return name.map_or_else(|| "a torrent".into(), |(_, n)| n.into_owned());
    }
    url.path_segments()
        .and_then(|mut s| s.rfind(|p| !p.is_empty()).map(str::to_owned))
        .or_else(|| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| link.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists() {
        let want = vec!["https://a.example/1.zip", "https://b.example/2.zip"];
        let plain = "# my links\n\nhttps://a.example/1.zip\r\n  https://b.example/2.zip  \n";
        assert_eq!(list(&text(plain.as_bytes())), want);
        let marked = [b"\xef\xbb\xbf", plain.as_bytes()].concat();
        assert_eq!(list(&text(&marked)), want);
        let wide: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(plain.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(list(&text(&wide)), want);
    }

    #[test]
    fn links() {
        let ok = |s: &str| check(s).unwrap();
        assert_eq!(ok("https://example.com/a"), "https://example.com/a");
        assert_eq!(ok("example.com/a.iso"), "https://example.com/a.iso");
        assert_eq!(ok("localhost:8000/a.iso"), "http://localhost:8000/a.iso");
        assert_eq!(ok("127.0.0.1:8000/a.iso"), "http://127.0.0.1:8000/a.iso");
        assert_eq!(ok("some.iso.meta4"), "some.iso.meta4");
        assert!(
            ok("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567")
                .starts_with("magnet:")
        );
        assert!(check("ftp://example.com/a").unwrap_err().contains("ftp://"));
        assert!(check("lsit").unwrap_err().contains("isn't a link"));
        assert!(check("https://").is_err());
        assert!(check(" ").is_err());
    }

    #[test]
    fn folders() {
        assert_eq!(folder("some/where").unwrap(), Path::new("some/where"));
        assert_eq!(folder("~odd").unwrap(), Path::new("~odd"));
        let home = std::env::home_dir().unwrap();
        assert_eq!(folder("~/Downloads").unwrap(), home.join("Downloads"));
        assert!(folder("").is_err());
    }

    #[test]
    fn hosts_of_links() {
        let l = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!on_several_hosts(&l(&[
            "https://a.example/1",
            "https://a.example/2"
        ])));
        assert!(on_several_hosts(&l(&[
            "https://a.example/1",
            "https://b.example/1"
        ])));
    }

    #[test]
    fn labels() {
        assert_eq!(label("https://example.com/x/a.iso?token=1"), "a.iso");
        assert_eq!(label("https://example.com/"), "example.com");
        assert_eq!(label("magnet:?xt=urn:btih:00&dn=My%20File"), "My File");
        assert_eq!(label("some.torrent"), "some.torrent");
        assert_eq!(label("my/files/some.torrent"), "some.torrent");
    }
}
