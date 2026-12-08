//! Overlay settings kept across restarts in `%LOCALAPPDATA%\daisy\overlay-settings.json` (`DAISY_DATA_DIR` overrides
//! the directory, as for `daisy-daemon`): toasts, toast corner, FPS / HUD toggles, the hotkey, open panels and where
//! panels and the HUD were dragged. Nothing about the account or friends.
//!
//! Saves are atomic (temp file + rename). Loading never fails: a missing, unreadable, corrupt or newer-version file
//! means "use the defaults", and a single bad value (unregistrable hotkey, non-finite position, unknown panel) is
//! dropped on its own.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::hotkey::{HotkeySpec, Mods};
use crate::state::{Corner, Panel, Settings, UiState, Vec2};

pub const FILE_NAME: &str = "overlay-settings.json";
/// Bumped only for incompatible changes; a file with a higher version is ignored (defaults are used).
pub const VERSION: u32 = 1;

/// A panel's (or the HUD's) dragged top-left corner.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pos {
    pub x: f32,
    pub y: f32,
}

impl Pos {
    fn valid(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.x.abs() < 100_000.0 && self.y.abs() < 100_000.0
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PanelPos {
    pub panel: String,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredHotkey {
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub win: bool,
    pub key: String,
}

impl From<&HotkeySpec> for StoredHotkey {
    fn from(h: &HotkeySpec) -> Self {
        let Mods { ctrl, alt, shift, win } = h.mods;
        StoredHotkey { ctrl, alt, shift, win, key: h.key.clone() }
    }
}

impl StoredHotkey {
    /// The hotkey, if it is one we would accept in Settings.
    pub fn spec(&self) -> Option<HotkeySpec> {
        let mods = Mods { ctrl: self.ctrl, alt: self.alt, shift: self.shift, win: self.win };
        HotkeySpec::from_key(mods, &self.key).ok()
    }
}

/// The file's contents. Every field is optional on disk; panels are stored by name so one this version doesn't know
/// is skipped rather than failing the whole file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Persisted {
    pub version: u32,
    pub notifications: bool,
    pub corner: Corner,
    pub fps: bool,
    pub hud: bool,
    pub hotkey: Option<StoredHotkey>,
    pub open_panels: Vec<String>,
    pub panel_positions: Vec<PanelPos>,
    pub hud_position: Option<Pos>,
}

impl Default for Persisted {
    fn default() -> Self {
        Self::with_settings(&Settings::default())
    }
}

pub fn panel_name(p: Panel) -> &'static str {
    match p {
        Panel::Picker => "picker",
        Panel::Friends => "friends",
        Panel::Chat => "chat",
        Panel::Challenges => "challenges",
        Panel::Rewards => "rewards",
        Panel::Achievements => "achievements",
        Panel::Settings => "settings",
    }
}

/// The tab named `s` (never the picker).
pub fn panel_from_name(s: &str) -> Option<Panel> {
    Panel::TABS.into_iter().find(|p| panel_name(*p) == s)
}

impl Persisted {
    /// `s`, with no panel layout.
    fn with_settings(s: &Settings) -> Self {
        Persisted {
            version: VERSION,
            notifications: s.toasts,
            corner: s.corner,
            fps: s.fps,
            hud: s.hud,
            hotkey: Some(StoredHotkey::from(&s.hotkey)),
            open_panels: Vec::new(),
            panel_positions: Vec::new(),
            hud_position: None,
        }
    }

    /// What `ui` would save. The friend picker is transient: never saved as open, and while it is up the panels it
    /// replaced are saved instead.
    pub fn capture(ui: &UiState) -> Self {
        let open = match (&ui.layout.before_picker, ui.layout.is_open(Panel::Picker)) {
            (Some(before), true) => before.clone(),
            _ => ui.layout.open.clone(),
        };
        let mut positions: Vec<PanelPos> = ui
            .layout
            .pos
            .iter()
            .filter(|(p, _)| **p != Panel::Picker)
            .map(|(p, v)| PanelPos { panel: panel_name(*p).into(), x: v.x, y: v.y })
            .collect();
        positions.sort_by(|a, b| a.panel.cmp(&b.panel));
        Persisted {
            // The chosen one, not a Shift+F2 fallback in use only because the choice was taken at startup.
            hotkey: Some(StoredHotkey::from(ui.chosen_hotkey())),
            open_panels: open.into_iter().filter(|p| *p != Panel::Picker).map(|p| panel_name(p).into()).collect(),
            panel_positions: positions,
            hud_position: ui.hud_pos.map(|v| Pos { x: v.x, y: v.y }),
            ..Self::with_settings(&ui.settings)
        }
    }

    /// The saved hotkey, if any and valid.
    pub fn hotkey_spec(&self) -> Option<HotkeySpec> {
        self.hotkey.as_ref().and_then(StoredHotkey::spec)
    }

    /// Restore into `ui` (positions are clamped to the viewport when drawn). Bad values are skipped one by one.
    pub fn apply(&self, ui: &mut UiState, vp: (f32, f32)) {
        ui.settings.toasts = self.notifications;
        ui.settings.corner = self.corner;
        ui.settings.fps = self.fps;
        ui.settings.hud = self.hud;
        if let Some(h) = self.hotkey_spec() {
            ui.settings.hotkey = h;
        }
        for pp in &self.panel_positions {
            if let (Some(p), true) = (panel_from_name(&pp.panel), Pos { x: pp.x, y: pp.y }.valid()) {
                ui.layout.pos.insert(p, Vec2::new(pp.x, pp.y));
            }
        }
        let mut open: Vec<Panel> = Vec::new();
        for p in self.open_panels.iter().filter_map(|n| panel_from_name(n)) {
            if !open.contains(&p) && ui.has_panel(p) {
                open.push(p);
            }
        }
        ui.layout.set_open(&open, vp);
        ui.hud_pos = self.hud_position.filter(|p| p.valid()).map(|p| Vec2::new(p.x, p.y));
    }
}

/// Where the settings live, and loading / saving them.
#[derive(Clone, Debug)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `DAISY_DATA_DIR\overlay-settings.json`, else `%LOCALAPPDATA%\daisy\overlay-settings.json`.
    pub fn default_path() -> Option<PathBuf> {
        let dir = std::env::var_os("DAISY_DATA_DIR")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("daisy")))?;
        Some(dir.join(FILE_NAME))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The saved settings; `None` (use the defaults) when there is no usable file.
    pub fn load(&self) -> Option<Persisted> {
        let text = match fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Err(e) => {
                tracing::warn!(error = %e, "cannot read the overlay settings; using defaults");
                return None;
            }
        };
        match serde_json::from_str::<Persisted>(&text) {
            Ok(p) if p.version > VERSION => {
                tracing::warn!(version = p.version, "overlay settings are from a newer daisy-app; using defaults");
                None
            }
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!(error = %e, "overlay settings file is corrupt; using defaults");
                None
            }
        }
    }

    /// Write `p` atomically (temporary file + rename), creating the directory if needed.
    pub fn save(&self, p: &Persisted) -> io::Result<()> {
        let dir = self.path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let name = self.path.file_name().and_then(|n| n.to_str()).unwrap_or(FILE_NAME);
        let json = serde_json::to_vec_pretty(p).map_err(io::Error::other)?;
        crate::write_atomic(&dir.join(format!(".{name}.{}.tmp", std::process::id())), &self.path, &json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::OverlayData;

    const VP: (f32, f32) = (1920.0, 1080.0);

    fn store() -> (tempfile::TempDir, SettingsStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = SettingsStore::new(dir.path().join("nested").join(FILE_NAME));
        (dir, s)
    }

    /// Put `text` in the settings file, as if an older (or broken) build had written it.
    fn write(store: &SettingsStore, text: &str) {
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), text).unwrap();
    }

    fn fresh() -> UiState {
        UiState::new(OverlayData::default()).with_default_panels(VP)
    }

    fn ctrl_alt_k() -> HotkeySpec {
        HotkeySpec::from_key(Mods { ctrl: true, alt: true, ..Mods::default() }, "k").unwrap()
    }

    #[test]
    fn round_trips_through_the_file() {
        let (_dir, store) = store();
        assert_eq!(store.load(), None, "nothing saved yet");
        let mut ui = fresh();
        let corner = Corner::BottomLeft;
        ui.settings = Settings { toasts: false, corner, fps: false, hud: false, hotkey: ctrl_alt_k() };
        ui.toggle_panel(Panel::Settings, VP);
        ui.toggle_panel(Panel::Challenges, VP);
        ui.layout.pos.insert(Panel::Friends, Vec2::new(40.0, 300.0));
        ui.hud_pos = Some(Vec2::new(12.0, 600.0));
        let saved = Persisted::capture(&ui);
        store.save(&saved).unwrap();
        assert_eq!(store.load().as_ref(), Some(&saved));
        // No temporary file left behind.
        let names: Vec<_> = fs::read_dir(store.path().parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, [std::ffi::OsString::from(FILE_NAME)]);

        let mut restored = fresh();
        store.load().unwrap().apply(&mut restored, VP);
        assert_eq!(restored.settings, ui.settings);
        assert_eq!(restored.layout.open, [Panel::Friends, Panel::Settings]);
        assert_eq!(restored.layout.position(Panel::Friends, VP), Vec2::new(40.0, 300.0));
        assert_eq!(restored.hud_pos, Some(Vec2::new(12.0, 600.0)));
        assert_eq!(Persisted::capture(&restored), saved);
    }

    #[test]
    fn a_startup_fallback_does_not_overwrite_the_saved_hotkey() {
        let (_dir, store) = store();
        let mut ui = fresh();
        ui.settings.hotkey = ctrl_alt_k();
        store.save(&Persisted::capture(&ui)).unwrap();

        // Next start: Ctrl+Alt+K is taken by another app, so Shift+F2 is registered instead.
        let mut next = fresh();
        store.load().unwrap().apply(&mut next, VP);
        next.set_active_hotkey(HotkeySpec::shift_f2());
        assert_eq!(next.settings.hotkey, HotkeySpec::shift_f2(), "Settings shows the one that works");
        next.settings.corner = Corner::TopLeft; // any other change triggers a save
        store.save(&Persisted::capture(&next)).unwrap();
        assert_eq!(store.load().unwrap().hotkey_spec(), Some(ctrl_alt_k()), "the choice survives");

        // Registered fine: nothing to remember on the side.
        let mut ok = fresh();
        store.load().unwrap().apply(&mut ok, VP);
        ok.set_active_hotkey(ctrl_alt_k());
        assert_eq!(ok.preferred_hotkey, None);

        // Picking a new hotkey in Settings replaces the choice.
        let f9 = HotkeySpec::from_key(Mods::default(), "F9").unwrap();
        next.hotkey_changed(f9.clone());
        assert_eq!(Persisted::capture(&next).hotkey_spec(), Some(f9));
    }

    #[test]
    fn saving_again_replaces_the_file() {
        let (_dir, store) = store();
        let mut p = Persisted::default();
        store.save(&p).unwrap();
        p.corner = Corner::TopLeft;
        store.save(&p).unwrap();
        assert_eq!(store.load().unwrap().corner, Corner::TopLeft);
    }

    #[test]
    fn corrupt_or_newer_files_mean_defaults() {
        let (_dir, store) = store();
        let newer = format!(r#"{{"version": {}}}"#, VERSION + 1);
        for bad in ["", "{", "not json", "[1,2]", r#"{"corner": "Middle"}"#, r#"{"notifications": "yes"}"#, &newer] {
            write(&store, bad);
            assert_eq!(store.load(), None, "{bad:?}");
        }
    }

    #[test]
    fn missing_fields_take_defaults_and_bad_values_are_skipped() {
        let (_dir, store) = store();
        write(
            &store,
            r#"{
                "corner": "BottomRight",
                "hotkey": {"key": "K"},
                "open_panels": ["settings", "chat", "challenges", "rewards", "achievements", "picker", "radar", "settings"],
                "panel_positions": [{"panel": "chat", "x": 50, "y": 200}, {"panel": "radar", "x": 1, "y": 1}],
                "hud_position": {"x": 1e30, "y": 4}
            }"#,
        );
        let mut ui = fresh();
        store.load().expect("usable").apply(&mut ui, VP);
        assert_eq!(ui.settings.corner, Corner::BottomRight);
        assert!(ui.settings.toasts && ui.settings.hud, "defaults for what is missing");
        assert_eq!(ui.settings.hotkey, HotkeySpec::shift_f2(), "a bare K would hijack typing: refused");
        assert_eq!(ui.layout.open, [Panel::Settings], "the picker, unknown panels and (live, no backend) Chat / Challenges / Rewards / Achievements are not restored");
        assert_eq!(ui.layout.pos.get(&Panel::Chat), Some(&Vec2::new(50.0, 200.0)));
        assert_eq!(ui.hud_pos, None);
    }

    #[test]
    fn the_picker_is_never_saved_as_open() {
        let mut ui = fresh();
        ui.open_picker(VP);
        ui.layout.pos.insert(Panel::Picker, Vec2::new(1.0, 2.0));
        let p = Persisted::capture(&ui);
        assert_eq!(p.open_panels, ["friends"]);
        assert!(p.panel_positions.iter().all(|pp| pp.panel != "picker"));
    }

    #[test]
    fn panel_names_round_trip() {
        for p in Panel::TABS {
            assert_eq!(panel_from_name(panel_name(p)), Some(p));
        }
        assert_eq!(panel_from_name("picker"), None);
    }
}
