//! Which stored account signs a game in when several are stored: per-game preferences (`account-prefs.json`, set
//! with `accounts prefer`, optionally per Steam account) and what each account is known to own
//! (`account-ownership.json`, written when `library` or a game-ticket exchange has read an account's owned products).
//!
//! Both files are small, non-secret (product ids, profile ids, Steam ids) and live in Daisy's data directory. The
//! listener reads them only when a game connects, never while dormant.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::accounts::{AccountError, StoredAccount};

pub const PREFS_FILE: &str = "account-prefs.json";
pub const OWNERSHIP_FILE: &str = "account-ownership.json";

/// A SteamID64 as the command line takes it: 1 to 20 ASCII digits, not zero, fitting in 64 bits. Returned without
/// leading zeros, so one Steam account always has one spelling.
pub fn parse_steam_id(s: &str) -> Result<String, String> {
    let t = s.trim();
    if t.is_empty() || t.len() > 20 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{s:?} is not a SteamID64 (digits only)"));
    }
    match t.parse::<u64>() {
        Ok(0) | Err(_) => Err(format!("{s:?} is not a SteamID64")),
        Ok(n) => Ok(n.to_string()),
    }
}

pub(crate) fn read_json<T: DeserializeOwned + Default>(path: &Path) -> Result<T, AccountError> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| AccountError::Corrupt(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

/// Write atomically (a temp file of this process's own, then a rename), so a crash or a concurrent writer never
/// leaves half a file.
pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), AccountError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(value).map_err(|e| AccountError::Corrupt(e.to_string()))?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

fn version_1() -> u32 {
    1
}

// ───────────────────────────── preferences ─────────────────────────────

/// "Sign `product_id` in with `profile_id`", for one Steam account (`steam_id`) or for all (`None`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preference {
    pub product_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_id: Option<String>,
    pub profile_id: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PrefsFile {
    #[serde(default = "version_1")]
    version: u32,
    #[serde(default)]
    preferences: Vec<Preference>,
}

/// `account-prefs.json`.
pub struct AccountPrefs {
    path: PathBuf,
}

impl AccountPrefs {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `<data dir>\account-prefs.json`.
    pub fn in_dir(data_dir: &Path) -> Self {
        Self::new(data_dir.join(PREFS_FILE))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> Result<PrefsFile, AccountError> {
        read_json(&self.path)
    }

    fn save(&self, mut f: PrefsFile) -> Result<(), AccountError> {
        f.version = version_1();
        f.preferences.sort_by(|a, b| (a.product_id, &a.steam_id).cmp(&(b.product_id, &b.steam_id)));
        write_json(&self.path, &f)
    }

    /// Every preference, by product then Steam id (the all-Steam-accounts one first).
    pub fn list(&self) -> Result<Vec<Preference>, AccountError> {
        Ok(self.load()?.preferences)
    }

    /// Prefer `profile_id` for `product_id` (for `steam_id` only, if given), replacing what was set for that pair.
    pub fn set(&self, product_id: u32, steam_id: Option<&str>, profile_id: &str) -> Result<(), AccountError> {
        let mut f = self.load()?;
        f.preferences.retain(|p| !(p.product_id == product_id && p.steam_id.as_deref() == steam_id));
        f.preferences.push(Preference { product_id, steam_id: steam_id.map(String::from), profile_id: profile_id.into() });
        self.save(f)
    }

    /// Forget the preference for exactly `(product_id, steam_id)`; whether there was one.
    pub fn clear(&self, product_id: u32, steam_id: Option<&str>) -> Result<bool, AccountError> {
        let mut f = self.load()?;
        let before = f.preferences.len();
        f.preferences.retain(|p| !(p.product_id == product_id && p.steam_id.as_deref() == steam_id));
        if f.preferences.len() == before {
            return Ok(false);
        }
        self.save(f)?;
        Ok(true)
    }

    /// The preferred profiles for `product_id`, most specific first: `steam_id`'s own, then the one for every Steam
    /// account. At most two, never the same twice.
    pub fn preferred(&self, product_id: u32, steam_id: Option<&str>) -> Result<Vec<String>, AccountError> {
        Ok(preferred_in(&self.list()?, product_id, steam_id))
    }

    /// Drop every preference naming `profile_id` (its account was removed); how many.
    pub fn prune_profile(&self, profile_id: &str) -> Result<usize, AccountError> {
        let mut f = self.load()?;
        let before = f.preferences.len();
        f.preferences.retain(|p| p.profile_id != profile_id);
        let removed = before - f.preferences.len();
        if removed > 0 {
            self.save(f)?;
        }
        Ok(removed)
    }
}

/// [`AccountPrefs::preferred`] over an already-loaded list.
pub fn preferred_in(prefs: &[Preference], product_id: u32, steam_id: Option<&str>) -> Vec<String> {
    let for_steam = steam_id.and_then(|s| prefs.iter().find(|p| p.product_id == product_id && p.steam_id.as_deref() == Some(s)));
    let global = prefs.iter().find(|p| p.product_id == product_id && p.steam_id.is_none());
    let mut out: Vec<String> = Vec::new();
    for p in for_steam.into_iter().chain(global) {
        if !out.contains(&p.profile_id) {
            out.push(p.profile_id.clone());
        }
    }
    out
}

// ───────────────────────────── ownership cache ─────────────────────────────

/// One account's owned products, as demux last listed them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedProducts {
    /// Unix seconds.
    pub updated_unix: u64,
    pub products: BTreeSet<u32>,
}

/// What each stored account is known to own, by profile id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnershipIndex {
    #[serde(default = "version_1")]
    pub version: u32,
    #[serde(default)]
    pub accounts: BTreeMap<String, OwnedProducts>,
}

impl OwnershipIndex {
    /// `Some(true)` / `Some(false)` when `profile_id`'s products are known, `None` when they aren't.
    pub fn owns(&self, profile_id: &str, product_id: u32) -> Option<bool> {
        self.accounts.get(profile_id).map(|o| o.products.contains(&product_id))
    }
}

/// `account-ownership.json`.
pub struct OwnershipCache {
    path: PathBuf,
}

impl OwnershipCache {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `<data dir>\account-ownership.json`.
    pub fn in_dir(data_dir: &Path) -> Self {
        Self::new(data_dir.join(OWNERSHIP_FILE))
    }

    /// What is known; an unreadable cache counts as empty (it is only a hint, rebuilt by the next `library` or launch).
    pub fn load(&self) -> OwnershipIndex {
        read_json(&self.path).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "account ownership cache unreadable; ignoring it");
            OwnershipIndex::default()
        })
    }

    /// Record that `profile_id` owns exactly `products` now. Unchanged products don't rewrite the file.
    pub fn record(&self, profile_id: &str, products: &[u32]) -> Result<(), AccountError> {
        let mut index = self.load();
        let products: BTreeSet<u32> = products.iter().copied().collect();
        if index.accounts.get(profile_id).is_some_and(|o| o.products == products) {
            return Ok(());
        }
        let updated_unix = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        index.accounts.insert(profile_id.to_owned(), OwnedProducts { updated_unix, products });
        index.version = version_1();
        write_json(&self.path, &index)
    }

    /// Forget `profile_id` (its account was removed); whether it was known.
    pub fn prune_profile(&self, profile_id: &str) -> Result<bool, AccountError> {
        let mut index = self.load();
        if index.accounts.remove(profile_id).is_none() {
            return Ok(false);
        }
        write_json(&self.path, &index)?;
        Ok(true)
    }
}

// ───────────────────────────── choosing ─────────────────────────────

/// Why an account is where it is in the sign-in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// Named by the request (`listen --prewarm <id> --account …`).
    Requested,
    /// `accounts prefer` for this game (and Steam account).
    Preferred,
    /// The default account, known to own the game or not known either way.
    Default,
    /// Another account known to own the game.
    Owner,
    /// Not known to own it; tried in case what is known is out of date.
    Fallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub account: StoredAccount,
    pub reason: Reason,
}

/// The order to try stored `accounts` in for `product_id`: `requested` (a profile id); then `preferred` (most
/// specific first); then the default account if it owns the game or isn't known not to; then the other accounts known
/// to own it; then the rest: those whose products aren't known, then those known not to own it. Every account once,
/// in its stored order within a group; profile ids that aren't stored are skipped.
pub fn candidates(
    accounts: &[StoredAccount],
    product_id: u32,
    requested: Option<&str>,
    preferred: &[String],
    ownership: &OwnershipIndex,
) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::with_capacity(accounts.len());
    let add = |a: &StoredAccount, reason: Reason, out: &mut Vec<Candidate>| {
        if !out.iter().any(|c| c.account.profile_id == a.profile_id) {
            out.push(Candidate { account: a.clone(), reason });
        }
    };
    let by_id = |id: &str| accounts.iter().find(|a| a.profile_id == id);
    if let Some(a) = requested.and_then(by_id) {
        add(a, Reason::Requested, &mut out);
    }
    for a in preferred.iter().filter_map(|id| by_id(id)) {
        add(a, Reason::Preferred, &mut out);
    }
    let owns = |a: &StoredAccount| ownership.owns(&a.profile_id, product_id);
    if let Some(a) = accounts.iter().find(|a| a.default).filter(|a| owns(a) != Some(false)) {
        add(a, Reason::Default, &mut out);
    }
    for a in accounts.iter().filter(|a| owns(a) == Some(true)) {
        add(a, Reason::Owner, &mut out);
    }
    for a in accounts.iter().filter(|a| owns(a).is_none()) {
        add(a, Reason::Fallback, &mut out);
    }
    for a in accounts {
        add(a, Reason::Fallback, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(id: &str, default: bool) -> StoredAccount {
        StoredAccount {
            profile_id: id.into(),
            user_id: format!("u-{id}"),
            username: id.into(),
            display_name: id.to_uppercase(),
            default,
        }
    }

    fn owning(entries: &[(&str, &[u32])]) -> OwnershipIndex {
        let mut i = OwnershipIndex::default();
        for (id, products) in entries {
            i.accounts.insert((*id).into(), OwnedProducts { updated_unix: 1, products: products.iter().copied().collect() });
        }
        i
    }

    fn order(c: &[Candidate]) -> Vec<(&str, Reason)> {
        c.iter().map(|c| (c.account.profile_id.as_str(), c.reason)).collect()
    }

    #[test]
    fn steam_ids_are_digits_only() {
        assert_eq!(parse_steam_id("76561198000000001"), Ok("76561198000000001".into()));
        assert_eq!(parse_steam_id(" 0076561198000000001 "), Ok("76561198000000001".into()), "one spelling per account");
        for bad in ["", " ", "7656119800000000a", "-76561198000000001", "+1", "0", "000", "1.5", "99999999999999999999", "123456789012345678901"] {
            assert!(parse_steam_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn preferences_set_get_clear_per_steam_account() {
        let t = tempfile::tempdir().unwrap();
        let prefs = AccountPrefs::in_dir(t.path());
        assert_eq!(prefs.list().unwrap(), vec![], "no file yet");
        assert_eq!(prefs.preferred(1843, Some("1")).unwrap(), Vec::<String>::new());

        prefs.set(1843, None, "main").unwrap();
        prefs.set(1843, Some("765"), "alt").unwrap();
        prefs.set(3352, None, "alt").unwrap();
        // The Steam account's own preference first, then the one for every Steam account.
        assert_eq!(prefs.preferred(1843, Some("765")).unwrap(), ["alt", "main"]);
        assert_eq!(prefs.preferred(1843, Some("999")).unwrap(), ["main"], "another Steam account: the global one");
        assert_eq!(prefs.preferred(1843, None).unwrap(), ["main"]);
        assert_eq!(prefs.preferred(720, Some("765")).unwrap(), Vec::<String>::new());

        // Setting the same pair again replaces it.
        prefs.set(1843, Some("765"), "main").unwrap();
        assert_eq!(prefs.preferred(1843, Some("765")).unwrap(), ["main"], "never the same twice");
        assert_eq!(prefs.list().unwrap().len(), 3);

        // Clearing is per pair: the Steam-specific one doesn't take the global one with it.
        assert!(prefs.clear(1843, Some("765")).unwrap());
        assert!(!prefs.clear(1843, Some("765")).unwrap(), "already gone");
        assert_eq!(prefs.preferred(1843, Some("765")).unwrap(), ["main"]);
        assert!(prefs.clear(1843, None).unwrap());
        assert_eq!(prefs.preferred(1843, Some("765")).unwrap(), Vec::<String>::new());
        assert_eq!(
            prefs.list().unwrap(),
            vec![Preference { product_id: 3352, steam_id: None, profile_id: "alt".into() }]
        );
        // Written atomically, with no temp file left behind.
        let names: Vec<String> = std::fs::read_dir(t.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, [PREFS_FILE]);
    }

    #[test]
    fn removing_an_account_prunes_its_preferences_and_ownership() {
        let t = tempfile::tempdir().unwrap();
        let prefs = AccountPrefs::in_dir(t.path());
        let owned = OwnershipCache::in_dir(t.path());
        prefs.set(1843, None, "alt").unwrap();
        prefs.set(1843, Some("765"), "alt").unwrap();
        prefs.set(3352, None, "main").unwrap();
        owned.record("alt", &[1843, 3352]).unwrap();
        owned.record("main", &[3352]).unwrap();

        assert_eq!(prefs.prune_profile("alt").unwrap(), 2);
        assert_eq!(prefs.prune_profile("alt").unwrap(), 0);
        assert_eq!(prefs.list().unwrap(), vec![Preference { product_id: 3352, steam_id: None, profile_id: "main".into() }]);
        assert!(owned.prune_profile("alt").unwrap());
        assert!(!owned.prune_profile("alt").unwrap());
        assert_eq!(owned.load().owns("alt", 1843), None);
        assert_eq!(owned.load().owns("main", 3352), Some(true));
    }

    #[test]
    fn ownership_cache_records_and_tolerates_a_bad_file() {
        let t = tempfile::tempdir().unwrap();
        let owned = OwnershipCache::in_dir(t.path());
        assert_eq!(owned.load(), OwnershipIndex::default(), "no file: nothing known");
        owned.record("main", &[3352, 1843, 3352]).unwrap();
        let i = owned.load();
        assert_eq!((i.owns("main", 1843), i.owns("main", 720), i.owns("alt", 1843)), (Some(true), Some(false), None));
        // The same products again: the file isn't rewritten (its timestamp stays).
        let stamp = i.accounts["main"].updated_unix;
        owned.record("main", &[1843, 3352]).unwrap();
        assert_eq!(owned.load().accounts["main"].updated_unix, stamp);
        // A corrupt cache is only a missing hint.
        std::fs::write(t.path().join(OWNERSHIP_FILE), b"{not json").unwrap();
        assert_eq!(owned.load(), OwnershipIndex::default());
        owned.record("alt", &[1843]).unwrap();
        assert_eq!(owned.load().owns("alt", 1843), Some(true));
    }

    #[test]
    fn candidates_prefer_then_default_owner_then_other_owners_then_the_rest() {
        let accounts = [acct("main", true), acct("alt", false), acct("third", false), acct("fourth", false)];
        // main (the default) doesn't own Siege; alt does; third is unknown; fourth doesn't.
        let known = owning(&[("main", &[3352]), ("alt", &[1843, 3352]), ("fourth", &[])]);

        // No preference: the default is skipped (known not to own it), alt owns it, then unknown, then known-not.
        assert_eq!(
            order(&candidates(&accounts, 1843, None, &[], &known)),
            [("alt", Reason::Owner), ("third", Reason::Fallback), ("main", Reason::Fallback), ("fourth", Reason::Fallback)]
        );
        // The default owns UNO: first, then the other owner.
        assert_eq!(
            order(&candidates(&accounts, 3352, None, &[], &known))[..2],
            [("main", Reason::Default), ("alt", Reason::Owner)]
        );
        // A preference beats ownership; the Steam-specific one before the global one.
        let prefs = ["fourth".to_string(), "third".to_string()];
        assert_eq!(
            order(&candidates(&accounts, 1843, None, &prefs, &known)),
            [("fourth", Reason::Preferred), ("third", Reason::Preferred), ("alt", Reason::Owner), ("main", Reason::Fallback)]
        );
        // The requested account beats everything; it isn't listed twice.
        assert_eq!(
            order(&candidates(&accounts, 1843, Some("third"), &["third".into(), "alt".into()], &known))[..2],
            [("third", Reason::Requested), ("alt", Reason::Preferred)]
        );
        // A preferred or requested profile that is no longer stored is skipped.
        assert_eq!(order(&candidates(&accounts, 1843, Some("gone"), &["gone".into()], &known))[0], ("alt", Reason::Owner));
        // Nothing known at all (no cache yet): the default first, then the rest in stored order.
        assert_eq!(
            order(&candidates(&accounts, 1843, None, &[], &OwnershipIndex::default())),
            [("main", Reason::Default), ("alt", Reason::Fallback), ("third", Reason::Fallback), ("fourth", Reason::Fallback)]
        );
        // No default flagged: owners, then the rest.
        let no_default = [acct("a", false), acct("b", false)];
        assert_eq!(
            order(&candidates(&no_default, 1843, None, &[], &owning(&[("b", &[1843])]))),
            [("b", Reason::Owner), ("a", Reason::Fallback)]
        );
        assert_eq!(candidates(&[], 1843, Some("x"), &["x".into()], &known), vec![]);
    }
}
