//! The Ubisoft library: what the stored accounts own (demux `ownership_service`, [`crate::dmx::OwnedGames`]) reduced
//! to playable base games, merged with what is installed here ([`crate::games`]).
//!
//! An owned-games list holds every entitlement (413 entries for the account it was checked against): games, but also
//! DLC / ULC, packages, test servers and soundtracks. Of those 413, seven had a `start_game` section in their
//! configuration, and they are the only ones the Ubisoft launcher can start. A product is listed when:
//!
//! - its configuration has `root.start_game`, and isn't `is_ulc` / `is_dlc`;
//! - its product type (`OwnedGame.8`) is a game (`0`), when given;
//! - the account owns it (`OwnedGame.20` = 1; a shut-down free-to-play game in the list has a `start_game` section
//!   but no field 20);
//! - its name isn't a test server, beta, soundtrack or similar ([`is_junk_name`]).
//!
//! **Steam copies.** A game bought on Steam has its own Ubisoft product (Siege: 1843, Watch_Dogs 2: 3619), with
//! `third_party_platform: Steam` (`OwnedGame.7` = 3), `start_game.steam.steam_app_id` and `override_uplayid` pointing
//! at the Ubisoft edition (635, 2688). When that edition is owned too, the Steam copy is folded into it (its Steam app
//! id and accounts are kept); otherwise it is listed on its own with `platform: "steam"`.
//!
//! **Configuration YAML.** The product configuration is read by [`ProductConfig`], a lenient reader for the subset
//! the configurations use (block mappings, `- ` lists, scalars, `l<n>` localization keys), not a full YAML parser.
//! Invalid UTF-8 is read as Latin-1, so a configuration never fails to load.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::accounts::StoredAccount;
use crate::dmx::{OwnedGame, OwnedGames};
use crate::games::InstalledGame;

/// Where the configuration's image files (`thumb_image`, `icon_image`, …) are served.
pub const ASSET_CDN: &str = "https://ubistatic3-a.akamaihd.net/orbit/uplay_launcher_3_0/assets/";

/// `OwnedGame.7` for products a third party (Steam) activates.
pub const TARGET_PARTNER_STEAM: u32 = 3;

/// Steam app ids for games whose configuration doesn't name one (only Steam copies do). Ubisoft product id → Steam
/// app id of the same game; used for artwork, links and to hide games the person already has in Steam.
pub const STEAM_APP_IDS: &[(u32, u32)] = &[
    (635, 359550),  // Tom Clancy's Rainbow Six Siege
    (720, 289650),  // Assassin's Creed Unity
    (2688, 447040), // Watch_Dogs 2
    (3352, 470220), // UNO
];

/// The fallback Steam app id for `product_id` ([`STEAM_APP_IDS`]).
pub fn fallback_steam_app_id(product_id: u32) -> Option<u32> {
    STEAM_APP_IDS.iter().find(|(p, _)| *p == product_id).map(|(_, s)| *s)
}

// ───────────────────────────── configuration YAML ─────────────────────────────

/// A product configuration, flattened to `dotted.path → scalar`. List items are the path segment `#`
/// (`root.start_game.online.executables.#.path.relative`); a key that appears twice keeps its first value.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProductConfig {
    values: BTreeMap<String, String>,
    /// Every mapping key seen, with or without a scalar value (`root.start_game`).
    keys: BTreeSet<String>,
}

/// Text of a configuration: UTF-8, or Latin-1 if it isn't valid UTF-8.
pub fn config_text(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_owned(),
        Err(_) => raw.iter().map(|&b| char::from(b)).collect(),
    }
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return v[1..v.len() - 1].replace("''", "'");
    }
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        return v[1..v.len() - 1].replace("\\\"", "\"").replace("\\\\", "\\");
    }
    // A plain scalar ends at ` #` (a comment).
    match v.find(" #") {
        Some(i) => v[..i].trim_end().to_owned(),
        None => v.to_owned(),
    }
}

/// `key: value` → `(key, value)`; `key:` → `(key, "")`. `None` for anything else (a scalar list item, say).
fn split_key(s: &str) -> Option<(&str, &str)> {
    if let Some(k) = s.strip_suffix(':') {
        return (!k.is_empty() && !k.contains(": ")).then_some((k, ""));
    }
    let i = s.find(": ")?;
    let k = &s[..i];
    (!k.is_empty() && !k.starts_with(['\'', '"', '{', '['])).then(|| (k, s[i + 2..].trim()))
}

impl ProductConfig {
    pub fn parse(text: &str) -> Self {
        let mut cfg = ProductConfig::default();
        // (indent, segment) for the mappings and list items enclosing the current line.
        let mut stack: Vec<(usize, String)> = Vec::new();
        // Inside a block scalar (`key: |`): skip lines indented deeper than its key.
        let mut block: Option<usize> = None;
        for raw in text.lines() {
            let line = raw.trim_end();
            let content = line.trim_start();
            if content.is_empty() || content.starts_with('#') || content == "---" {
                continue;
            }
            let mut indent = line.len() - content.len();
            if let Some(b) = block {
                if indent > b {
                    continue;
                }
                block = None;
            }
            let mut rest = content;
            // `- item`: a list entry; its content sits two columns in.
            while let Some(after) = rest.strip_prefix("- ").or_else(|| (rest == "-").then_some("")) {
                while stack.last().is_some_and(|(i, s)| *i > indent || (*i == indent && s == "#")) {
                    stack.pop();
                }
                stack.push((indent, "#".into()));
                indent += 2;
                rest = after.trim_start();
            }
            if rest.is_empty() {
                continue;
            }
            while stack.last().is_some_and(|(i, _)| *i >= indent) {
                stack.pop();
            }
            let path = |key: &str| {
                let mut p: Vec<&str> = stack.iter().map(|(_, s)| s.as_str()).collect();
                if !key.is_empty() {
                    p.push(key);
                }
                p.join(".")
            };
            match split_key(rest) {
                Some((key, value)) => {
                    let key = key.trim();
                    let full = path(key);
                    cfg.keys.insert(full.clone());
                    if value.is_empty() {
                        stack.push((indent, key.to_owned()));
                    } else if value.starts_with('|') || value.starts_with('>') {
                        block = Some(indent);
                    } else {
                        cfg.values.entry(full).or_insert_with(|| unquote(value));
                    }
                }
                None => {
                    // A scalar list item (`- 2064`): the value of the `#` segment itself.
                    cfg.values.entry(path("")).or_insert_with(|| unquote(rest));
                }
            }
        }
        cfg
    }

    pub fn from_bytes(raw: &[u8]) -> Self {
        Self::parse(&config_text(raw))
    }

    /// The scalar at `path`.
    pub fn get(&self, path: &str) -> Option<&str> {
        self.values.get(path).map(String::as_str)
    }

    /// Whether `path` is a key (with or without a value).
    pub fn has(&self, path: &str) -> bool {
        self.keys.contains(path)
    }

    /// The scalar at `path`, with an `l<n>` localization key replaced by `localizations.default.l<n>`. Empty
    /// values count as missing.
    pub fn localized(&self, path: &str) -> Option<String> {
        let v = self.get(path)?;
        let is_key = v.len() > 1 && v.starts_with('l') && v[1..].bytes().all(|b| b.is_ascii_digit());
        let v = if is_key { self.get(&format!("localizations.default.{v}"))? } else { v };
        (!v.trim().is_empty()).then(|| v.trim().to_owned())
    }

    /// `yes` / `true` at `path`.
    pub fn flag(&self, path: &str) -> bool {
        self.get(path).is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "yes" | "true" | "1"))
    }

    /// The first `steam_app_id` anywhere in the configuration (Steam copies name it under `start_game.steam`).
    pub fn steam_app_id(&self) -> Option<u32> {
        self.values
            .iter()
            .find(|(k, _)| k.as_str() == "steam_app_id" || k.ends_with(".steam_app_id"))
            .and_then(|(_, v)| v.parse().ok())
            .filter(|id| *id > 0)
    }

    /// `root.override_uplayid`, the Ubisoft edition a Steam copy stands for.
    pub fn override_uplay_id(&self) -> Option<u32> {
        self.get("root.override_uplayid").and_then(|v| v.parse().ok())
    }

    /// The first executable's path relative to the install directory, from `start_game.online` or `.offline`.
    pub fn relative_executable(&self) -> Option<&str> {
        ["online", "offline"]
            .iter()
            .find_map(|m| self.get(&format!("root.start_game.{m}.executables.#.path.relative")))
            .filter(|p| !p.is_empty())
    }

    /// `root.third_party_platform.name` is Steam.
    pub fn is_steam_platform(&self) -> bool {
        self.get("root.third_party_platform.name").is_some_and(|n| n.eq_ignore_ascii_case("steam"))
    }
}

// ───────────────────────────── filtering ─────────────────────────────

/// Names that aren't the game itself, even with a `start_game` section: test servers, betas, soundtracks. Matched
/// case-insensitively on words, so "Beta" matches but "Alphabet" doesn't.
pub fn is_junk_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    let words: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let has = |w: &str| words.contains(&w);
    let phrase = |p: &str| lower.contains(p);
    phrase("test server") || phrase("public test") || phrase("technical test") || has("pts") || has("beta") || has("alpha")
        || has("soundtrack") || has("ost") || has("artbook") || has("benchmark") || has("playtest") || has("prerelease")
}

/// Why an owned product isn't a library game (`None`: it is one).
pub fn skip_reason(game: &OwnedGame, cfg: &ProductConfig) -> Option<&'static str> {
    if !cfg.has("root.start_game") {
        return Some("no start_game");
    }
    if cfg.flag("root.is_ulc") || cfg.flag("root.is_dlc") {
        return Some("dlc");
    }
    if game.product_type.is_some_and(|t| t != 0) {
        return Some("not a game");
    }
    if game.owned != Some(1) {
        return Some("not owned");
    }
    if cfg.localized("root.name").as_deref().is_some_and(is_junk_name) {
        return Some("test server / beta / extra");
    }
    None
}

// ───────────────────────────── the library ─────────────────────────────

/// One game in `library --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LibraryGame {
    pub product_id: u32,
    pub name: String,
    /// `true` when a stored account owns it; `false` for an install no stored account owns (or when the owned list
    /// couldn't be fetched).
    pub owned: bool,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
    /// The configuration's executable relative to the install folder (`Executables\Exe\uno.exe`): where the game
    /// starts once installed somewhere the registry doesn't know about (`install --dir`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_exe: Option<String>,
    /// The UbiServices app id (configuration `app_id`, else `OwnedGame.31`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    /// The same game on Steam: from the configuration (Steam copies), a folded Steam copy, or [`STEAM_APP_IDS`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steam_app_id: Option<u32>,
    /// `"ubisoft"`, or `"steam"` for a Steam copy whose Ubisoft edition isn't owned (it starts through Steam).
    pub platform: &'static str,
    /// Profile ids of the stored accounts that own it.
    pub accounts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brand: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumb_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_image: Option<String>,
    /// The current build's manifest id (`OwnedGame.latest_manifest`, upper-case hex SHA1), when demux sends one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_manifest: Option<String>,
    /// The manifest the install holds completely (`uplay_install.state`'s `manifest_sha1`, upper-case).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_manifest: Option<String>,
    /// Installed, and the install isn't the latest build: its manifest differs from `latest_manifest`
    /// (case-insensitively), or an update download was left unfinished (`downloading_sha1`). `daisy-daemon update`
    /// brings it up to date.
    pub update_available: bool,
}

/// What an install directory's `uplay_install.state` says about updates: (complete manifest, update needed).
/// `(None, false)` without a readable state file: nothing to compare, so no update is claimed.
pub fn install_update_state(install_dir: &Path, latest: Option<&str>) -> (Option<String>, bool) {
    let Ok(s) = crate::manifest::read_install_state(&install_dir.join(crate::manifest::INSTALL_STATE)) else {
        return (None, false);
    };
    let installed = s.manifest_sha1.as_deref().map(str::trim).filter(|m| !m.is_empty()).map(str::to_ascii_uppercase);
    let interrupted = s.downloading_sha1.as_deref().is_some_and(|d| !d.trim().is_empty());
    let update = match latest {
        None => false,
        Some(l) => interrupted || installed.as_deref().is_some_and(|m| !m.eq_ignore_ascii_case(l)),
    };
    (installed, update)
}

/// An image file name from the configuration as a CDN URL; a value that is already a URL is kept.
fn image_url(cfg: &ProductConfig, path: &str) -> Option<String> {
    let v = cfg.localized(path)?;
    if v.starts_with("http://") || v.starts_with("https://") {
        return Some(v);
    }
    let file_like = v.contains('.') && !v.contains(['/', '\\', ' ']);
    file_like.then(|| format!("{ASSET_CDN}{v}"))
}

/// An owned game before Steam copies are folded and installs merged.
#[derive(Debug, Clone)]
struct Candidate {
    game: LibraryGame,
    /// For a Steam copy: the Ubisoft edition it stands for.
    steam_copy_of: Option<u32>,
}

fn candidate(owned: &OwnedGame, cfg: &ProductConfig, product_id: u32) -> Candidate {
    let steam_copy = owned.target_partner == Some(TARGET_PARTNER_STEAM) || cfg.is_steam_platform();
    let steam_copy_of = cfg.override_uplay_id().filter(|id| steam_copy && *id != product_id && *id != 0);
    let publisher = cfg.localized("root.publisher").or_else(|| cfg.localized("root.installer.publisher"));
    Candidate {
        game: LibraryGame {
            product_id,
            name: cfg.localized("root.name").unwrap_or_else(|| format!("Ubisoft product {product_id}")),
            owned: true,
            installed: false,
            install_dir: None,
            exe: None,
            start_exe: cfg.relative_executable().map(|r| r.replace('/', "\\")),
            app_id: owned.app_id().map(|(id, _)| id),
            steam_app_id: cfg.steam_app_id().or_else(|| fallback_steam_app_id(product_id)),
            platform: if steam_copy { "steam" } else { "ubisoft" },
            accounts: Vec::new(),
            publisher,
            brand: cfg.localized("root.brand"),
            icon_image: image_url(cfg, "root.icon_image"),
            thumb_image: image_url(cfg, "root.thumb_image"),
            logo_image: image_url(cfg, "root.logo_image"),
            background_image: image_url(cfg, "root.background_image"),
            latest_manifest: owned.latest_manifest_id(),
            installed_manifest: None,
            update_available: false,
        },
        steam_copy_of,
    }
}

/// What one account's owned-games list contributes, before merging.
pub fn account_games(owned: &OwnedGames) -> Vec<(OwnedGame, ProductConfig)> {
    owned
        .games
        .iter()
        .filter_map(|g| {
            let id = g.product_id?;
            let cfg = ProductConfig::from_bytes(g.configuration.as_deref().unwrap_or_default());
            match skip_reason(g, &cfg) {
                None => Some((g.clone(), cfg)),
                Some(why) => {
                    tracing::trace!(product_id = id, why, "library: skipped");
                    None
                }
            }
        })
        .collect()
}

/// The executable for an installed game: the configuration's, if that file exists, else what discovery found.
fn installed_exe(install_dir: &Path, relative: Option<&str>, discovered: Option<&PathBuf>) -> Option<PathBuf> {
    relative
        .map(|r| install_dir.join(r))
        .filter(|p| p.is_file())
        .or_else(|| discovered.cloned())
}

/// The library: every playable game the `owned` accounts own, merged with `installed`, sorted by name.
///
/// - The same product owned by several accounts is listed once, with every owner in `accounts`.
/// - A Steam copy whose Ubisoft edition is also listed is folded into it (Steam app id, owners).
/// - An installed game nobody owns (or when no list could be fetched) is listed with `owned: false`.
pub fn build(owned: &[(StoredAccount, OwnedGames)], installed: &[InstalledGame]) -> Vec<LibraryGame> {
    let mut by_id: BTreeMap<u32, Candidate> = BTreeMap::new();
    for (account, games) in owned {
        for (g, cfg) in account_games(games) {
            let Some(id) = g.product_id else { continue };
            let c = by_id.entry(id).or_insert_with(|| candidate(&g, &cfg, id));
            if c.game.latest_manifest.is_none() {
                c.game.latest_manifest = g.latest_manifest_id(); // another owner's list may have it
            }
            if !c.game.accounts.contains(&account.profile_id) {
                c.game.accounts.push(account.profile_id.clone());
            }
        }
    }

    // Fold Steam copies into their owned Ubisoft edition.
    let copies: Vec<(u32, u32)> =
        by_id.iter().filter_map(|(id, c)| c.steam_copy_of.filter(|e| by_id.contains_key(e)).map(|e| (*id, e))).collect();
    let mut folded: BTreeMap<u32, u32> = BTreeMap::new();
    for (copy_id, edition_id) in copies {
        let Some(copy) = by_id.remove(&copy_id) else { continue };
        if let Some(edition) = by_id.get_mut(&edition_id) {
            edition.game.steam_app_id = edition.game.steam_app_id.or(copy.game.steam_app_id);
            for a in copy.game.accounts {
                if !edition.game.accounts.contains(&a) {
                    edition.game.accounts.push(a);
                }
            }
            folded.insert(copy_id, edition_id);
        }
    }

    for inst in installed {
        let id = folded.get(&inst.product_id).copied().unwrap_or(inst.product_id);
        let c = by_id.entry(id).or_insert_with(|| Candidate {
            game: LibraryGame {
                product_id: id,
                name: inst.name(),
                owned: false,
                installed: false,
                install_dir: None,
                exe: None,
                start_exe: None,
                app_id: None,
                steam_app_id: fallback_steam_app_id(id),
                platform: "ubisoft",
                accounts: Vec::new(),
                publisher: None,
                brand: None,
                icon_image: None,
                thumb_image: None,
                logo_image: None,
                background_image: None,
                latest_manifest: None,
                installed_manifest: None,
                update_available: false,
            },
            steam_copy_of: None,
        });
        if c.game.installed {
            continue;
        }
        c.game.installed = true;
        c.game.install_dir = Some(inst.install_dir.display().to_string());
        c.game.exe = installed_exe(&inst.install_dir, c.game.start_exe.as_deref(), inst.executable.as_ref())
            .map(|p| p.display().to_string());
        let (installed_manifest, update) = install_update_state(&inst.install_dir, c.game.latest_manifest.as_deref());
        c.game.installed_manifest = installed_manifest;
        c.game.update_available = update;
    }

    let mut out: Vec<LibraryGame> = by_id.into_values().map(|c| c.game).collect();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.product_id.cmp(&b.product_id)));
    out
}

/// `library` as text: one line per game.
pub fn format_library(games: &[LibraryGame]) -> String {
    if games.is_empty() {
        return "No Ubisoft games found (none owned by the stored accounts, none installed).\n".into();
    }
    games
        .iter()
        .map(|g| {
            let state = match (g.installed, g.owned) {
                (true, _) => "installed",
                (false, true) => "owned",
                (false, false) => "",
            };
            let steam = g.steam_app_id.map(|s| format!("  steam:{s}")).unwrap_or_default();
            let platform = if g.platform == "steam" { "  (Steam copy)" } else { "" };
            let update = if g.update_available { "  update available" } else { "" };
            format!("{:>6}  {:<40} {:<9}{steam}{platform}{update}\n", g.product_id, g.name, state)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNO: &str = r"version: 2.0
root:
  name: UNO
  hidden: yes
  thumb_image: 7cbe1f127624922cd5d3025974ed00c1.jpg
  icon_image: 582992d92699fe3425e2c8b3d08d1541.ico
  start_game:
    online:
      overlay_required: yes
      executables:
      - shortcut_name: UNO
        path:
          relative: Executables\Exe\uno.exe
        working_directory:
          register: HKEY_LOCAL_MACHINE\SOFTWARE\Ubisoft\Launcher\Installs\3352\InstallDir
    offline:
      executables:
      - shortcut_name: UNO offline
        path:
          relative: Executables\Exe\uno_offline.exe
  installer:
    game_identifier: UNO
    publisher: Ubisoft
  override_uplayid: 3352
  app_id: 9c1dda73-c659-48be-8aa4-86e7f6392540
localizations: {}
";

    #[test]
    fn reads_nested_keys_lists_and_localizations() {
        let c = ProductConfig::parse(UNO);
        assert_eq!(c.get("root.name"), Some("UNO"));
        assert!(c.has("root.start_game") && c.has("root.start_game.online.executables"));
        assert_eq!(c.relative_executable(), Some(r"Executables\Exe\uno.exe"));
        assert_eq!(c.get("root.start_game.offline.executables.#.shortcut_name"), Some("UNO offline"));
        assert_eq!(c.get("root.installer.publisher"), Some("Ubisoft"));
        assert_eq!(c.override_uplay_id(), Some(3352));
        assert_eq!(c.get("localizations"), Some("{}"));
        assert!(c.flag("root.hidden"));

        let siege = ProductConfig::parse(
            "root:\n  name: l1\n  thumb_image: l2\n  overlay_notifications:\n  - id: 0\n    text: l3\n  - id: 1\n    text: l4\n  \
             start_game:\n    steam:\n      steam_app_id: 359550\n  third_party_platform:\n    name: Steam\n  override_uplayid: 635\n\
             localizations:\n  default:\n    l1: Tom Clancy's Rainbow Six\u{ae} Siege\n    l2: a1f13207.png\n    \
             l3: 'Warning: unsupported driver, it''s old'\n  zh-CN:\n    l1: other\n",
        );
        assert_eq!(siege.localized("root.name").as_deref(), Some("Tom Clancy's Rainbow Six\u{ae} Siege"));
        assert_eq!(siege.localized("root.overlay_notifications.#.text").as_deref(), Some("Warning: unsupported driver, it's old"));
        assert_eq!(siege.get("root.overlay_notifications.#.id"), Some("0"), "first list item wins");
        assert_eq!(siege.steam_app_id(), Some(359550));
        assert!(siege.is_steam_platform());
        assert_eq!(image_url(&siege, "root.thumb_image").as_deref(), Some(&*format!("{ASSET_CDN}a1f13207.png")));
    }

    #[test]
    fn tolerates_quirks() {
        // Block scalars are skipped, comments dropped, scalar lists kept, Latin-1 accepted.
        let c = ProductConfig::parse("root:\n  description: |\n    name: not this\n    more\n  name: \"Quoted # name\"  \n  # comment\n  tags:\n  - 2064\n  - 2161\n  brand: Plain # trailing\n");
        assert_eq!(c.get("root.name"), Some("Quoted # name"));
        assert_eq!(c.get("root.description.name"), None);
        assert_eq!(c.get("root.tags.#"), Some("2064"));
        assert_eq!(c.get("root.brand"), Some("Plain"));
        let latin1 = ProductConfig::from_bytes(b"root:\n  name: Rainbow Six\xae\n");
        assert_eq!(latin1.get("root.name"), Some("Rainbow Six\u{ae}"));
        assert_eq!(ProductConfig::parse(""), ProductConfig::default());
        assert_eq!(ProductConfig::parse("root:\n  name: l9\n").localized("root.name"), None, "missing localization");
    }

    #[test]
    fn junk_names() {
        for junk in ["Tom Clancy's Rainbow Six\u{ae} Siege - Test Server", "Game (Beta)", "Game Original Soundtrack", "Game PTS", "Closed Technical Test"] {
            assert!(is_junk_name(junk), "{junk}");
        }
        for ok in ["UNO", "Alphabet Soup", "Assassin's Creed Unity", "Watch_Dogs 2", "Ghost Recon Breakpoint"] {
            assert!(!is_junk_name(ok), "{ok}");
        }
    }
}
