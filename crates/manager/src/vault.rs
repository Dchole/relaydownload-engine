//! Passwords kept in a password vault (Windows Credential Manager, the
//! macOS Keychain, the Secret Service on Linux) instead of `settings.json`.
//!
//! The program using the manager provides the vault. Each site login's
//! password, and the password in the proxy's address, goes there; the
//! settings file keeps the rest (the site, the user name, the proxy without
//! its password). A password the vault won't take stays in the file, as it
//! would without a vault, so nothing is lost.

use crate::Settings;
use relay_engine::reqwest::Url;
use relay_engine::Login;
use std::collections::{HashMap, HashSet};

/// A store for secrets, by name.
pub trait Vault: Send + Sync {
    /// The secret saved as `name`; `Ok(None)` if there is none.
    fn get(&self, name: &str) -> Result<Option<String>, String>;
    /// Save `secret` as `name`, replacing what was there.
    fn set(&self, name: &str, secret: &str) -> Result<(), String>;
    /// Forget `name`; fine if there was nothing.
    fn delete(&self, name: &str) -> Result<(), String>;
}

const PROXY: &str = "proxy";

/// The name a login's password is saved under.
fn login_name(login: &Login) -> String {
    format!(
        "login {} {}",
        login.site.trim().to_ascii_lowercase(),
        login.username
    )
}

/// The proxy's address, without the password, and the password, if it has
/// one (left as written, percent-encoded).
fn split_proxy(proxy: &str) -> Option<(String, String)> {
    let mut url = Url::parse(proxy.trim()).ok()?;
    let password = url.password().filter(|p| !p.is_empty())?.to_owned();
    url.set_password(None).ok()?;
    Some((url.to_string(), password))
}

fn join_proxy(proxy: &str, password: &str) -> Option<String> {
    let mut url = Url::parse(proxy.trim()).ok()?;
    if url.username().is_empty() || url.password().is_some_and(|p| !p.is_empty()) {
        return None;
    }
    url.set_password(Some(password)).ok()?;
    Some(url.to_string())
}

/// Every secret in `settings`, by name.
fn secrets(settings: &Settings) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = settings
        .logins
        .iter()
        .filter(|l| !l.password.is_empty())
        .map(|l| (login_name(l), l.password.clone()))
        .collect();
    if let Some((_, password)) = settings.proxy.as_deref().and_then(split_proxy) {
        out.insert(PROXY.to_owned(), password);
    }
    out
}

/// After loading `settings`: put back the passwords the vault holds, and
/// move any still in the file into it. Returns the names the vault holds,
/// and whether the file still has passwords that should now leave it.
pub(crate) fn fill(settings: &mut Settings, vault: &dyn Vault) -> (HashSet<String>, bool) {
    let mut held = HashSet::new();
    let mut moved = false;
    for login in &mut settings.logins {
        let name = login_name(login);
        if login.password.is_empty() {
            if let Ok(Some(password)) = vault.get(&name) {
                login.password = password;
                held.insert(name);
            }
        } else if vault.set(&name, &login.password).is_ok() {
            held.insert(name);
            moved = true;
        }
    }
    if let Some(proxy) = settings.proxy.clone() {
        if let Some((_, password)) = split_proxy(&proxy) {
            if vault.set(PROXY, &password).is_ok() {
                held.insert(PROXY.to_owned());
                moved = true;
            }
        } else if let Ok(Some(password)) = vault.get(PROXY) {
            if let Some(full) = join_proxy(&proxy, &password) {
                settings.proxy = Some(full);
                held.insert(PROXY.to_owned());
            }
        }
    }
    (held, moved)
}

/// The settings are changing from `old` to `new`: save new and changed
/// passwords, forget those no longer used. Returns the names the vault
/// holds now.
pub(crate) fn sync(
    old: &Settings,
    new: &Settings,
    held: &HashSet<String>,
    vault: &dyn Vault,
) -> HashSet<String> {
    let before = secrets(old);
    let after = secrets(new);
    let mut now = HashSet::new();
    for (name, secret) in &after {
        let same = held.contains(name) && before.get(name) == Some(secret);
        if same || vault.set(name, secret).is_ok() {
            now.insert(name.clone());
        }
    }
    for name in held {
        if !after.contains_key(name) {
            let _ = vault.delete(name);
        }
    }
    now
}

/// `settings` as written to the file: without the passwords the vault
/// holds.
pub(crate) fn strip(settings: &Settings, held: &HashSet<String>) -> Settings {
    let mut out = settings.clone();
    for login in &mut out.logins {
        if held.contains(&login_name(login)) {
            login.password.clear();
        }
    }
    if held.contains(PROXY) {
        if let Some((bare, _)) = out.proxy.as_deref().and_then(split_proxy) {
            out.proxy = Some(bare);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_passwords() {
        let (bare, pw) = split_proxy("socks5://ann:p%40ss@127.0.0.1:1080").unwrap();
        assert_eq!(bare, "socks5://ann@127.0.0.1:1080");
        assert_eq!(pw, "p%40ss");
        assert_eq!(
            join_proxy(&bare, &pw).unwrap(),
            "socks5://ann:p%40ss@127.0.0.1:1080"
        );
        assert!(split_proxy("http://127.0.0.1:8080").is_none());
        assert!(split_proxy("direct").is_none());
        // No user name: nothing to put a password with.
        assert!(join_proxy("http://127.0.0.1:8080", "x").is_none());
    }
}
