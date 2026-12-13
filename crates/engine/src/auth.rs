//! Site logins (HTTP Basic auth) and hiding them again.
//!
//! A login travels inside a source's URL (`https://user:pass@host/…`), where
//! the HTTP client turns it into an `Authorization` header and never sends
//! it on to another host after a redirect. [`redact`] takes it out of any
//! URL that is shown to the user.

use reqwest::Url;
use serde::{Deserialize, Serialize};

/// A user name and password for one site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Login {
    /// `example.com` also covers its subdomains (`files.example.com`);
    /// `example.com:8080` only that port.
    pub site: String,
    pub username: String,
    pub password: String,
}

impl Login {
    /// Does this login belong to `url`'s host?
    pub fn matches(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.to_ascii_lowercase();
        let site = self
            .site
            .trim()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_ascii_lowercase();
        let site = site.trim_start_matches("*.").trim_start_matches('.');
        let (site_host, site_port) = match site.rsplit_once(':') {
            Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => (h, p.parse::<u16>().ok()),
            _ => (site, None),
        };
        if site_host.is_empty() {
            return false;
        }
        let host_ok = host == site_host || host.ends_with(&format!(".{site_host}"));
        host_ok && site_port.is_none_or(|p| url.port_or_known_default() == Some(p))
    }
}

/// `url` with the first matching login in it, unless it already has one.
pub fn with_login(url: &str, logins: &[Login]) -> String {
    let Ok(mut u) = Url::parse(url) else {
        return url.to_owned();
    };
    if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() {
        return url.to_owned();
    }
    match logins.iter().find(|l| l.matches(&u)) {
        Some(l) if set_login(&mut u, &l.username, &l.password) => u.into(),
        _ => url.to_owned(),
    }
}

/// `url` with this user name and password (for `--user`/`--password`).
pub fn with_credentials(url: &str, username: &str, password: &str) -> String {
    match Url::parse(url) {
        Ok(mut u) if matches!(u.scheme(), "http" | "https") => {
            if set_login(&mut u, username, password) {
                u.into()
            } else {
                url.to_owned()
            }
        }
        _ => url.to_owned(),
    }
}

fn set_login(u: &mut Url, username: &str, password: &str) -> bool {
    u.set_username(username).is_ok()
        && u.set_password((!password.is_empty()).then_some(password))
            .is_ok()
}

/// `url` without any user name or password, for showing.
pub fn redact(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut u) if !u.username().is_empty() || u.password().is_some() => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.into()
        }
        _ => url.to_owned(),
    }
}

/// After a redirect from `from` to `to`, keep the login if the host and
/// port are the same (the client already dropped it from `to`).
pub(crate) fn carry_login(from: &str, to: &mut Url) {
    let Ok(from) = Url::parse(from) else { return };
    if from.username().is_empty() && from.password().is_none() {
        return;
    }
    if to.username().is_empty()
        && from.scheme() == to.scheme()
        && from.host_str() == to.host_str()
        && from.port_or_known_default() == to.port_or_known_default()
    {
        let _ = to.set_username(from.username());
        let _ = to.set_password(from.password());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(site: &str) -> Login {
        Login {
            site: site.into(),
            username: "me".into(),
            password: "p@ss word".into(),
        }
    }

    #[test]
    fn sites_match_hosts_and_subdomains() {
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(login("example.com").matches(&u("https://example.com/a")));
        assert!(login("example.com").matches(&u("https://files.example.com/a")));
        assert!(!login("example.com").matches(&u("https://notexample.com/a")));
        assert!(login("https://Example.com/").matches(&u("http://example.com/a")));
        assert!(login("example.com:8080").matches(&u("http://example.com:8080/a")));
        assert!(!login("example.com:8080").matches(&u("http://example.com/a")));
        assert!(!login("").matches(&u("http://example.com/a")));
    }

    #[test]
    fn logins_go_into_urls_and_come_out_again() {
        let logins = [login("example.com")];
        let with = with_login("https://example.com/f.zip", &logins);
        assert_eq!(with, "https://me:p%40ss%20word@example.com/f.zip");
        assert_eq!(redact(&with), "https://example.com/f.zip");
        // Other sites, and URLs that already have a login, are left alone.
        assert_eq!(
            with_login("https://other.org/f", &logins),
            "https://other.org/f"
        );
        assert_eq!(
            with_login("https://you@example.com/f", &logins),
            "https://you@example.com/f"
        );
        assert_eq!(redact("magnet:?xt=urn:btih:abc"), "magnet:?xt=urn:btih:abc");
    }

    #[test]
    fn logins_survive_same_host_redirects_only() {
        let mut to = Url::parse("https://example.com/real/f.zip").unwrap();
        carry_login("https://me:pw@example.com/f.zip", &mut to);
        assert_eq!(to.as_str(), "https://me:pw@example.com/real/f.zip");
        let mut cdn = Url::parse("https://cdn.example.net/f.zip").unwrap();
        carry_login("https://me:pw@example.com/f.zip", &mut cdn);
        assert_eq!(cdn.as_str(), "https://cdn.example.net/f.zip");
    }
}
