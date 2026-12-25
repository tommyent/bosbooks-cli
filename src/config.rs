//! Profiles (one per install or business), the rules each works under, and where tokens live.
//!
//! Everything is in one folder: `$BOSBOOKS_HOME`, else `~/.config/bosbooks`. Tokens go in the
//! system's keychain; `BOSBOOKS_TOKEN` in the environment is used instead when it is set.

use crate::fail::{Exit, Fail, Res};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Config {
    #[serde(default)]
    pub current: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Profile {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub business: Option<String>,
    #[serde(default)]
    pub policy: Policy,
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
pub struct Policy {
    /// Refuse every change.
    #[serde(default)]
    pub read_only: bool,
    /// The most one change may move, by currency. Once one is set, a currency without its own is refused.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub max_amount: BTreeMap<String, Decimal>,
    #[serde(default)]
    pub approval: Approval,
}

#[derive(Serialize, Deserialize, Default, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Approval {
    /// A plan needs its code (or a yes at a terminal); a single change you typed out does not.
    #[default]
    Plan,
    /// Every change needs a person to type a yes at a terminal.
    Human,
}

impl Policy {
    /// Whether anything this refuses would be let through by `self`.
    pub fn looser_than(&self, old: &Policy) -> bool {
        let limits = !old.max_amount.is_empty()
            && (self.max_amount.is_empty() || self.max_amount.iter().any(|(c, d)| old.max_amount.get(c).is_none_or(|o| d > o)));
        (old.read_only && !self.read_only) || limits || (old.approval == Approval::Human && self.approval != Approval::Human)
    }

    /// `None` for an amount that isn't stated but moves money (a full refund, say).
    pub fn check_amount(&self, what: &str, amount: Option<Decimal>, currency: Option<&str>) -> Res<()> {
        if self.max_amount.is_empty() {
            return Ok(());
        }
        let no = |m: String| Err(Fail::new(Exit::Refused, "over_limit", m).hint("See the limits with: bosbooks policy"));
        let Some(amount) = amount else {
            return no(format!("{what} doesn't state its amount, and this profile limits amounts"));
        };
        let limit = match currency {
            Some(c) => self.max_amount.get(&c.to_uppercase()).copied(),
            // The currency isn't known here: hold it to the smallest limit.
            None => self.max_amount.values().min().copied(),
        };
        match limit {
            None => no(format!("{what}: no limit is set for {}, so it is refused", currency.unwrap_or("?"))),
            Some(l) if amount.abs() > l => no(format!("{what} is {amount} {}, over this profile's limit of {l}", currency.unwrap_or(""))),
            Some(_) => Ok(()),
        }
    }
}

pub fn home() -> Res<PathBuf> {
    if let Some(h) = std::env::var_os("BOSBOOKS_HOME").filter(|h| !h.is_empty()) {
        return Ok(PathBuf::from(h));
    }
    std::env::home_dir()
        .map(|h| h.join(".config/bosbooks"))
        .ok_or_else(|| Fail::new(Exit::Other, "no_home", "can't find your home folder; set BOSBOOKS_HOME"))
}

/// Writes a private file whole: a crash leaves the old one or the new one, never half of one.
pub fn write_private(path: &Path, bytes: &[u8]) -> Res<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    make_private_dir(dir)?;
    let tmp = dir.join(format!(".{}.{}", crate::plan::random_id(), std::process::id()));
    let mut f = private_options().create_new(true).write(true).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn private_options() -> std::fs::OpenOptions {
    #[allow(unused_mut)]
    let mut o = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o
}

pub fn make_private_dir(dir: &Path) -> Res<()> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    }
    Ok(())
}

impl Config {
    pub fn load() -> Res<Config> {
        let path = home()?.join("config.json");
        match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| Fail::new(Exit::Other, "bad_config", format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub fn save(&self) -> Res<()> {
        let json = serde_json::to_vec_pretty(self).expect("config is plain data");
        write_private(&home()?.join("config.json"), &json)
    }
    /// The profile to use: `--profile`, `BOSBOOKS_PROFILE`, else the last one signed in to.
    pub fn pick(&self, asked: Option<&str>) -> Res<(String, Profile)> {
        let env = std::env::var("BOSBOOKS_PROFILE").ok().filter(|s| !s.is_empty());
        let name = asked.map(str::to_string).or(env).or(self.current.clone());
        let url = std::env::var("BOSBOOKS_URL").ok().filter(|s| !s.is_empty());
        match (name.as_ref().and_then(|n| self.profiles.get(n)), url) {
            // The environment names an install: a saved profile's token and rules don't belong to
            // it unless it is the same address.
            (Some(p), Some(u)) if crate::api::clean_base(&u)? != p.url => Ok(("env".into(), Profile { url: u, ..Default::default() })),
            (Some(p), _) => Ok((name.unwrap(), p.clone())),
            (None, Some(u)) => Ok(("env".into(), Profile { url: u, ..Default::default() })),
            (None, None) => Err(match name {
                Some(n) => Fail::new(Exit::Usage, "no_profile", format!("there is no profile named {n}")),
                None => Fail::new(Exit::Auth, "not_signed_in", "not signed in"),
            }
            .hint("Sign in with: bosbooks login https://books.example.com")),
        }
    }
}

fn entry(profile: &str, url: &str) -> Res<keyring::Entry> {
    // The address is part of the name, so a token can't be sent to another install by editing the
    // profile's url.
    keyring::Entry::new("bosbooks-cli", &format!("{profile} {url}")).map_err(keychain)
}
fn keychain(e: keyring::Error) -> Fail {
    Fail::new(Exit::Auth, "keychain", format!("the system keychain refused: {e}")).hint("Set BOSBOOKS_TOKEN in the environment instead.")
}

pub fn token(profile: &str, url: &str) -> Res<Option<String>> {
    if let Some(t) = std::env::var("BOSBOOKS_TOKEN").ok().filter(|t| !t.is_empty()) {
        return Ok(Some(t));
    }
    if profile == "env" {
        return Ok(None);
    }
    match entry(profile, url)?.get_password() {
        Ok(t) => Ok(Some(t)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(keychain(e)),
    }
}
pub fn save_token(profile: &str, url: &str, token: &str) -> Res<()> {
    entry(profile, url)?.set_password(token).map_err(keychain)
}
pub fn delete_token(profile: &str, url: &str) -> Res<()> {
    match entry(profile, url)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(keychain(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loosening() {
        let p = |ro: bool, max: &[(&str, i64)], approval| Policy {
            read_only: ro,
            max_amount: max.iter().map(|(c, d)| (c.to_string(), Decimal::from(*d))).collect(),
            approval,
        };
        let old = p(true, &[("USD", 500)], Approval::Human);
        assert!(!old.looser_than(&old));
        assert!(!p(true, &[("USD", 400)], Approval::Human).looser_than(&old));
        assert!(!old.looser_than(&Policy::default()), "adding rules");
        for looser in [
            p(false, &[("USD", 500)], Approval::Human),
            p(true, &[("USD", 501)], Approval::Human),
            p(true, &[], Approval::Human),
            p(true, &[("USD", 500), ("EUR", 1)], Approval::Human),
            p(true, &[("USD", 500)], Approval::Plan),
        ] {
            assert!(looser.looser_than(&old), "{looser:?}");
        }
    }

    #[test]
    fn limits() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        let p = Policy { max_amount: [("USD".to_string(), d("500"))].into(), ..Default::default() };
        assert!(p.check_amount("x", Some(d("500")), Some("usd")).is_ok());
        assert!(p.check_amount("x", Some(d("500.01")), Some("USD")).is_err());
        assert!(p.check_amount("x", Some(d("-500.01")), Some("USD")).is_err(), "a negative amount is as large");
        assert!(p.check_amount("x", Some(d("1")), Some("JPY")).is_err(), "no limit for this currency");
        assert!(p.check_amount("x", None, Some("USD")).is_err(), "an unstated amount");
        assert!(p.check_amount("x", Some(d("501")), None).is_err());
        assert!(Policy::default().check_amount("x", None, None).is_ok(), "no limits set");
    }
}
