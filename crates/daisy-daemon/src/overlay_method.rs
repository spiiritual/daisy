//! How Ubisoft's in-game overlay renderer (`overlay64.dll` / `overlay.dll`) gets into a game:
//! `OverlayInjectionMethod { None = 1, Default = 2, SDK = 3 }`, sent in the game starter's `StartGrantedRsp.8`, the
//! process registration's `InitProcessRsp.4` and `InitRsp.15.2` (`mg.protocol.game_starter` / `mg.protocol.uplaydll`).
//!
//! - `SDK`: the game's own `uplay_r2*.dll` loads the overlay inside `UPC_Init`. Only works for games that call it
//!   before they create their swap chain (Siege does); the DLL hooks swap chain *creation*, so for a Unity game such as
//!   UNO, which creates its device first, it connects and never starts.
//! - `Default`: Ubisoft's signed game starter (`UbisoftGameLauncher(64).exe`, in the runtime) loads it into the game
//!   while creating the process, before the game's first instruction. Daisy itself loads nothing into the game.
//!
//! The rule is Ubisoft Connect's: a product's configuration YAML (demux `OwnedGame.17`) may say
//! `overlay_injection_method: sdk` under `root` (of 413 configurations read on 2026-12-08, six did, all `sdk`: Siege
//! 1843 and 635, 3619, 4865, 10424, 15657); without the key it is `Default` (Ubisoft Connect's overlay log shows UNO
//! injected at process start). `StartGrantedRsp` can't wait for demux, so what configurations said is kept in
//! [`OverlayMethodCache`] (written while a game is running or `library` runs) and read when the game starter asks;
//! a product not in it falls back to [`fallback`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::account_choice::{read_json, write_json};
use crate::accounts::AccountError;
use crate::dmx::OwnedGames;

pub const OVERLAY_METHODS_FILE: &str = "overlay-injection.json";

/// Products whose configuration said `overlay_injection_method: sdk` (2026-12-08): the fallback before their
/// configuration has been seen on this machine.
pub const KNOWN_SDK_PRODUCTS: &[u32] = &[635, 1843, 3619, 4865, 10424, 15657];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverlayInjectionMethod {
    /// No overlay.
    None,
    /// The game starter loads the overlay while creating the game process.
    Default,
    /// The game's SDK loads the overlay in `UPC_Init`.
    Sdk,
}

impl OverlayInjectionMethod {
    /// The wire value (`OverlayInjectionMethod_None = 1`, `_Default = 2`, `_SDK = 3`).
    pub fn wire(self) -> u32 {
        match self {
            Self::None => 1,
            Self::Default => 2,
            Self::Sdk => 3,
        }
    }

    /// A configuration value (`sdk`, `default`, `none`; any case, optionally quoted).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase().as_str() {
            "sdk" => Some(Self::Sdk),
            "default" => Some(Self::Default),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    /// Whether the overlay is on at all (`InitProcessRsp.3`, `InitRsp.15.1`, `StartGrantedRsp.1`).
    pub fn enabled(self) -> bool {
        self != Self::None
    }
}

/// What a configuration says: its `overlay_injection_method:` (at any indentation, comments ignored), else `Default`.
/// A value we don't know means `SDK`: nothing is loaded into the game by the starter on a guess.
pub fn from_configuration(config: &str) -> OverlayInjectionMethod {
    let value = config.lines().find_map(|line| {
        let v = line.trim_start().strip_prefix("overlay_injection_method:")?;
        Some(v.split('#').next().unwrap_or_default().trim().to_owned())
    });
    match value {
        None => OverlayInjectionMethod::Default,
        Some(v) => OverlayInjectionMethod::parse(&v).unwrap_or_else(|| {
            tracing::warn!(value = %v, "unknown overlay_injection_method in a product configuration; using SDK");
            OverlayInjectionMethod::Sdk
        }),
    }
}

/// Before a product's configuration has been seen: `SDK` for a Steam-mode launch or a product known to use it
/// ([`KNOWN_SDK_PRODUCTS`]), else `Default`.
pub fn fallback(product_id: u32, steam_mode: bool) -> OverlayInjectionMethod {
    if steam_mode || KNOWN_SDK_PRODUCTS.contains(&product_id) {
        OverlayInjectionMethod::Sdk
    } else {
        OverlayInjectionMethod::Default
    }
}

/// Where a session's method came from (for the log).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodSource {
    /// The product's configuration, as last seen ([`OverlayMethodCache`]).
    Configuration,
    /// Not seen yet: [`fallback`].
    Fallback,
    /// The game connected without asking the game starter: only its SDK can load the overlay.
    NoGameStarter,
}

/// The method for a launch through the game starter: the configuration's if known, else [`fallback`].
pub fn choose(known: Option<OverlayInjectionMethod>, product_id: u32, steam_mode: bool) -> (OverlayInjectionMethod, MethodSource) {
    match known {
        Some(m) => (m, MethodSource::Configuration),
        None => (fallback(product_id, steam_mode), MethodSource::Fallback),
    }
}

/// `overlay-injection.json`: each product's method, from its configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayMethods {
    #[serde(default)]
    pub products: BTreeMap<u32, OverlayInjectionMethod>,
}

/// `<data dir>\overlay-injection.json` ([`OverlayMethods`]).
#[derive(Debug, Clone)]
pub struct OverlayMethodCache {
    path: PathBuf,
}

impl OverlayMethodCache {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn in_dir(data_dir: &Path) -> Self {
        Self::new(data_dir.join(OVERLAY_METHODS_FILE))
    }

    /// What is known; unreadable counts as empty (it is rebuilt from the next ownership list).
    pub fn load(&self) -> OverlayMethods {
        read_json(&self.path).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "overlay injection cache unreadable; ignoring it");
            OverlayMethods::default()
        })
    }

    pub fn get(&self, product_id: u32) -> Option<OverlayInjectionMethod> {
        self.load().products.get(&product_id).copied()
    }

    /// Record every listed product that has a configuration. The file is only rewritten when something changed.
    pub fn record(&self, games: &OwnedGames) -> Result<(), AccountError> {
        let mut known = self.load();
        let before = known.clone();
        for g in &games.games {
            if let (Some(id), Some(cfg)) = (g.product_id, g.configuration.as_deref()) {
                known.products.insert(id, from_configuration(&String::from_utf8_lossy(cfg)));
            }
        }
        if known == before {
            return Ok(());
        }
        write_json(&self.path, &known)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dmx::OwnedGame;
    use OverlayInjectionMethod::*;

    const SIEGE: &str = "version: 2.0\nroot:\n  name: l1\n  start_game:\n    steam:\n      overlay_supported: yes\n  overlay_injection_method: sdk\n  app_id: e3d5ea9e-50bd-43b7-88bf-39794f4e3d40\n";
    const UNO: &str = "version: 2.0\nroot:\n  name: UNO\n  start_game:\n    online:\n      overlay_required: yes\n      overlay_supported: yes\n  app_id: 9c1dda73-c659-48be-8aa4-86e7f6392540\n";

    #[test]
    fn wire_values_match_the_schema() {
        assert_eq!((None.wire(), Default.wire(), Sdk.wire()), (1, 2, 3));
        assert!(!None.enabled() && Default.enabled() && Sdk.enabled());
    }

    #[test]
    fn configurations_say_sdk_or_default_like_ubisoft_connect() {
        assert_eq!(from_configuration(SIEGE), Sdk);
        assert_eq!(from_configuration(UNO), Default, "no key: the game starter loads it");
        assert_eq!(from_configuration("root:\n  overlay_injection_method: \"Default\" # x\n"), Default);
        assert_eq!(from_configuration("root:\n  overlay_injection_method: none\n"), None);
        assert_eq!(from_configuration("root:\n  overlay_injection_method: hooks\n"), Sdk, "unknown: never inject on a guess");
    }

    #[test]
    fn without_a_configuration_steam_and_known_sdk_games_use_the_sdk() {
        assert_eq!(choose(Option::None, 3352, false), (Default, MethodSource::Fallback), "UNO through `run`");
        assert_eq!(choose(Option::None, 3352, true), (Sdk, MethodSource::Fallback), "a Steam-mode launch");
        assert_eq!(choose(Option::None, 1843, false), (Sdk, MethodSource::Fallback), "Siege");
        assert_eq!(choose(Some(Default), 3352, true), (Default, MethodSource::Configuration), "the configuration wins");
        assert_eq!(choose(Some(Sdk), 1843, false), (Sdk, MethodSource::Configuration));
    }

    fn game(id: u32, cfg: Option<&str>) -> OwnedGame {
        OwnedGame { product_id: Some(id), configuration: cfg.map(|c| c.as_bytes().to_vec()), ..OwnedGame::default() }
    }

    #[test]
    fn the_cache_keeps_what_configurations_said_and_only_rewrites_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let cache = OverlayMethodCache::in_dir(dir.path());
        assert_eq!(cache.get(3352), Option::None);
        let list = OwnedGames { games: vec![game(1843, Some(SIEGE)), game(3352, Some(UNO)), game(99, Option::None)] };
        cache.record(&list).unwrap();
        assert_eq!((cache.get(1843), cache.get(3352), cache.get(99)), (Some(Sdk), Some(Default), Option::None));
        let written = std::fs::metadata(dir.path().join(OVERLAY_METHODS_FILE)).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        cache.record(&list).unwrap();
        assert_eq!(std::fs::metadata(dir.path().join(OVERLAY_METHODS_FILE)).unwrap().modified().unwrap(), written, "unchanged");
        let json = std::fs::read_to_string(dir.path().join(OVERLAY_METHODS_FILE)).unwrap();
        assert!(json.contains("\"1843\": \"sdk\"") && json.contains("\"3352\": \"default\""), "{json}");
        std::fs::write(dir.path().join(OVERLAY_METHODS_FILE), "not json").unwrap();
        assert_eq!(cache.get(1843), Option::None, "unreadable counts as empty");
    }
}
