//! A site's `robots.txt`: which of its pages it asks programs that crawl
//! it to leave alone, and how long to wait between requests. A site grab
//! follows it, as the standard (RFC 9309) describes.

use std::time::Duration;

/// The rules for one crawler, read from a `robots.txt`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Robots {
    /// (allowed, path pattern). The longest pattern that matches decides;
    /// on a tie, allowing wins.
    rules: Vec<(bool, String)>,
    /// The pause the site asks for between requests (`Crawl-delay`).
    pub delay: Option<Duration>,
}

/// The name a site's rules may address this program by.
const AGENT: &str = "relay";

impl Robots {
    /// No rules: everything is allowed (no `robots.txt`, or none readable).
    pub fn allow_all() -> Robots {
        Robots::default()
    }

    /// Read `text`, keeping the group for this program (`User-agent:
    /// Relay`), or else the one for every program (`*`).
    pub fn parse(text: &str) -> Robots {
        struct Group {
            agents: Vec<String>,
            rules: Vec<(bool, String)>,
            delay: Option<Duration>,
        }
        let mut groups: Vec<Group> = Vec::new();
        // A run of User-agent lines starts a group; rules after it belong
        // to it until the next User-agent line that follows a rule.
        let mut in_agents = false;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "user-agent" => {
                    if !in_agents {
                        groups.push(Group {
                            agents: Vec::new(),
                            rules: Vec::new(),
                            delay: None,
                        });
                        in_agents = true;
                    }
                    if let Some(g) = groups.last_mut() {
                        g.agents.push(value.to_ascii_lowercase());
                    }
                }
                "allow" | "disallow" => {
                    in_agents = false;
                    if let Some(g) = groups.last_mut() {
                        // An empty Disallow allows everything.
                        if !value.is_empty() {
                            g.rules.push((key == "allow", value.to_owned()));
                        }
                    }
                }
                "crawl-delay" => {
                    in_agents = false;
                    if let Some(g) = groups.last_mut() {
                        g.delay = value
                            .parse::<f64>()
                            .ok()
                            .filter(|s| s.is_finite() && *s >= 0.0)
                            .map(|s| Duration::from_secs_f64(s.min(60.0)));
                    }
                }
                _ => {}
            }
        }
        let mine = |g: &&Group| {
            g.agents
                .iter()
                .any(|a| a != "*" && AGENT.contains(a.as_str()))
        };
        let any = |g: &&Group| g.agents.iter().any(|a| a == "*");
        let chosen: Vec<&Group> = if groups.iter().any(|g| mine(&g)) {
            groups.iter().filter(mine).collect()
        } else {
            groups.iter().filter(any).collect()
        };
        Robots {
            rules: chosen.iter().flat_map(|g| g.rules.clone()).collect(),
            delay: chosen.iter().find_map(|g| g.delay),
        }
    }

    /// Whether the page at `path` (with its `?query`) may be read.
    pub fn allows(&self, path: &str) -> bool {
        let mut best: Option<(usize, bool)> = None;
        for (allow, pattern) in &self.rules {
            if matches(pattern, path) {
                let len = pattern.len();
                best = match best {
                    Some((l, a)) if l > len || (l == len && a) => Some((l, a)),
                    _ => Some((len, *allow)),
                };
            }
        }
        best.is_none_or(|(_, allow)| allow)
    }
}

/// A robots.txt path pattern: a prefix, where `*` stands for anything and a
/// final `$` for the end.
fn matches(pattern: &str, path: &str) -> bool {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(p) => (p, true),
        None => (pattern, false),
    };
    let decoded = |s: &str| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8_lossy()
            .into_owned()
    };
    let (pattern, path) = (decoded(pattern), decoded(path));
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut at = 0;
    for (n, part) in parts.iter().enumerate() {
        if n == 0 {
            if !path.starts_with(part) {
                return false;
            }
            at = part.len();
        } else if n == parts.len() - 1 && anchored {
            // The last part must end the path.
            return path.len() >= at + part.len() && path.ends_with(part);
        } else {
            match path[at..].find(part) {
                Some(p) => at += p + part.len(),
                None => return false,
            }
        }
    }
    !anchored || at == path.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_and_rules() {
        let r = Robots::parse(
            "# comment\nUser-agent: Googlebot\nDisallow: /\n\nUser-agent: *\nDisallow: /private/\n\
             Allow: /private/open.html\nDisallow: /*.cgi$\nDisallow: /search?\nCrawl-delay: 2\n",
        );
        assert!(r.allows("/"));
        assert!(r.allows("/course/a.html"));
        assert!(!r.allows("/private/x.html"));
        assert!(r.allows("/private/open.html"));
        assert!(!r.allows("/bin/run.cgi"));
        assert!(r.allows("/bin/run.cgi?x=1"));
        assert!(!r.allows("/search?q=x"));
        assert!(r.allows("/search"));
        assert_eq!(r.delay, Some(Duration::from_secs(2)));
    }

    #[test]
    fn a_group_for_this_program_wins() {
        let r = Robots::parse("User-agent: *\nDisallow: /\n\nUser-agent: Relay\nDisallow: /tmp/\n");
        assert!(r.allows("/docs/"));
        assert!(!r.allows("/tmp/a"));
        let all = Robots::parse("User-agent: *\nDisallow: /\n");
        assert!(!all.allows("/anything"));
        // Agents sharing a group.
        let shared = Robots::parse("User-agent: a\nUser-agent: *\nDisallow: /x\n");
        assert!(!shared.allows("/x/y"));
    }

    #[test]
    fn nothing_said() {
        assert!(Robots::parse("").allows("/a"));
        assert!(Robots::parse("User-agent: *\nDisallow:\n").allows("/a"));
        assert!(Robots::allow_all().allows("/a"));
        assert_eq!(Robots::parse("User-agent: *\nCrawl-delay: x\n").delay, None);
    }

    #[test]
    fn patterns() {
        assert!(matches("/a", "/abc"));
        assert!(matches("/a*c", "/abbbc/d"));
        assert!(matches("/*.pdf$", "/x/y.pdf"));
        assert!(!matches("/*.pdf$", "/x/y.pdf?1"));
        assert!(matches("/fish$", "/fish"));
        assert!(!matches("/fish$", "/fishes"));
        assert!(matches("/%7Euser", "/~user/a"));
    }
}
