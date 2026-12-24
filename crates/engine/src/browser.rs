//! What a browser sends with its requests: cookies, the referring page and
//! its user agent. A download handed over by the browser extension carries
//! them, so a file that needs a login, or a page visit first, still works.

use crate::{Error, Result};
use reqwest::cookie::Jar;
use reqwest::header::{HeaderMap, HeaderValue, REFERER};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserContext {
    /// The page the download was started from (`Referer`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referrer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// Cookies the browser holds for the download's URLs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cookies: Vec<Cookie>,
}

/// A cookie as the browser stores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    /// `example.com`, or `.example.com` for one shared with subdomains.
    pub domain: String,
    /// Sent only to `domain` itself, not its subdomains.
    #[serde(default)]
    pub host_only: bool,
    #[serde(default = "root")]
    pub path: String,
    /// Sent only over HTTPS.
    #[serde(default)]
    pub secure: bool,
}

fn root() -> String {
    "/".into()
}

impl BrowserContext {
    pub fn is_empty(&self) -> bool {
        self.referrer.is_none() && self.user_agent.is_none() && self.cookies.is_empty()
    }
}

/// A client like [`crate::build_client`] that also sends the browser's
/// cookies, referrer and user agent.
///
/// Cookies go into a cookie jar, which sends each only to the hosts and
/// paths its domain and path allow, so mirrors on other hosts and redirects
/// to other sites never get them. Cookies that can't be valid (a `;` or a
/// control character in the name or value, a domain that isn't a host name)
/// are left out.
pub fn build_browser_client(
    connect_timeout: Duration,
    ctx: &BrowserContext,
) -> Result<reqwest::Client> {
    builder(connect_timeout, ctx)
        .build()
        .map_err(Error::no_client)
}

pub(crate) fn builder(connect_timeout: Duration, ctx: &BrowserContext) -> reqwest::ClientBuilder {
    let jar = Jar::default();
    for c in &ctx.cookies {
        if let Some((line, url)) = set_cookie(c) {
            jar.add_cookie_str(&line, &url);
        }
    }
    let mut headers = HeaderMap::new();
    if let Some(r) = ctx.referrer.as_deref().filter(|r| is_web_url(r)) {
        if let Ok(v) = HeaderValue::from_str(r) {
            headers.insert(REFERER, v);
        }
    }
    let agent = ctx
        .user_agent
        .as_deref()
        .and_then(|a| HeaderValue::from_str(a).ok())
        .unwrap_or_else(|| HeaderValue::from_static(crate::USER_AGENT));
    crate::client_builder(connect_timeout)
        .user_agent(agent)
        .default_headers(headers)
        .cookie_provider(Arc::new(jar))
}

fn is_web_url(s: &str) -> bool {
    Url::parse(s).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

/// The cookie as a `Set-Cookie` line, and a URL it could have come from.
fn set_cookie(c: &Cookie) -> Option<(String, Url)> {
    let bad = |s: &str| s.chars().any(|ch| ch == ';' || ch.is_control());
    if c.name.is_empty() || bad(&c.name) || c.name.contains('=') || bad(&c.value) {
        return None;
    }
    let host = c.domain.trim_start_matches('.');
    let path = if c.path.starts_with('/') && !bad(&c.path) {
        c.path.as_str()
    } else {
        "/"
    };
    let scheme = if c.secure { "https" } else { "http" };
    let url = Url::parse(&format!("{scheme}://{host}{path}")).ok()?;
    if url.host_str()? != host.to_ascii_lowercase() {
        return None; // a port, user name or other junk in the domain
    }
    let mut line = format!("{}={}; Path={path}", c.name, c.value);
    if !c.host_only {
        line.push_str(&format!("; Domain={host}"));
    }
    if c.secure {
        line.push_str("; Secure");
    }
    Some((line, url))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(name: &str, value: &str, domain: &str) -> Cookie {
        Cookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            host_only: false,
            path: "/".into(),
            secure: false,
        }
    }

    #[test]
    fn set_cookie_lines() {
        let (line, url) = set_cookie(&cookie("sid", "abc", ".example.com")).unwrap();
        assert_eq!(line, "sid=abc; Path=/; Domain=example.com");
        assert_eq!(url.as_str(), "http://example.com/");

        let c = Cookie {
            host_only: true,
            secure: true,
            path: "/files".into(),
            ..cookie("a", "1", "dl.example.com")
        };
        let (line, url) = set_cookie(&c).unwrap();
        assert_eq!(line, "a=1; Path=/files; Secure");
        assert_eq!(url.as_str(), "https://dl.example.com/files");

        // Nothing can be smuggled in as an extra attribute or header.
        assert!(set_cookie(&cookie("a", "1; Domain=evil.test", "example.com")).is_none());
        assert!(set_cookie(&cookie("a\r\nX-Evil", "1", "example.com")).is_none());
        assert!(set_cookie(&cookie("", "1", "example.com")).is_none());
        assert!(set_cookie(&cookie("a", "1", "example.com:8080")).is_none());
        assert!(set_cookie(&cookie("a", "1", "user@example.com")).is_none());
    }

    #[test]
    fn wire_format() {
        let ctx: BrowserContext = serde_json::from_str(
            r#"{"referrer":"https://example.com/page","cookies":[{"name":"a","value":"1","domain":"example.com"}]}"#,
        )
        .unwrap();
        assert_eq!(ctx.cookies[0].path, "/");
        assert!(!ctx.cookies[0].host_only);
        assert!(ctx.user_agent.is_none());
        assert!(BrowserContext::default().is_empty());
        assert_eq!(
            serde_json::to_string(&BrowserContext::default()).unwrap(),
            "{}"
        );
    }
}
