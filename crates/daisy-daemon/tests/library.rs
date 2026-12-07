//! `library`: owned games (demux) → playable base games, merged with installs; the `--json` output; the demux
//! exchange that fetches the list.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use daisy_daemon::accounts::{remember_me_key, AccountStore, MemorySecretStore, SecretStore, StoredAccount};
use daisy_daemon::auth::{AccountSession, AuthError, DirectAuth, DirectLogin, LoginStep, TwoFactorChallenge};
use daisy_daemon::commands::{self, CommandError};
use daisy_daemon::dmx::{self, DmxError, OwnedGame, OwnedGames, OwnedGamesProvider, Progress};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::games::{InstallEntry, InstalledGame};
use daisy_daemon::library::{self, LibraryGame, ProductConfig, ASSET_CDN};
use daisy_daemon::manifest::{self, DownloadInstallState};
use prost::Message;

// ───────────────────────────── fixtures (shapes of the live list) ─────────────────────────────

const UNO_CONFIG: &str = r"version: 2.0
root:
  name: UNO
  hidden: yes
  thumb_image: 7cbe1f127624922cd5d3025974ed00c1.jpg
  icon_image: 582992d92699fe3425e2c8b3d08d1541.ico
  start_game:
    online:
      executables:
      - shortcut_name: UNO
        path:
          relative: Executables\Exe\uno.exe
  installer:
    publisher: Ubisoft
  override_uplayid: 3352
  app_id: 9c1dda73-c659-48be-8aa4-86e7f6392540
localizations: {}
";

fn siege_config(name: &str) -> String {
    format!(
        "version: 2.0\nroot:\n  name: l1\n  thumb_image: l2\n  icon_image: 69afec94.ico\n  start_game:\n    online:\n      executables:\n      \
         - path:\n          relative: RainbowSix.exe\n  installer:\n    publisher: Ubisoft Montreal\n  \
         app_id: e3d5ea9e-50bd-43b7-88bf-39794f4e3d40\nlocalizations:\n  default:\n    l1: {name}\n    l2: a1f13207.png\n"
    )
}

/// A Steam copy: `third_party_platform: Steam`, `start_game.steam.steam_app_id`, `override_uplayid`.
fn steam_copy_config(name: &str, steam: u32, edition: u32) -> String {
    format!(
        "version: 2.0\nroot:\n  name: l1\n  start_game:\n    steam:\n      overlay_required: yes\n      steam_app_id: {steam}\n  \
         third_party_platform:\n    name: Steam\n  override_uplayid: {edition}\nlocalizations:\n  default:\n    l1: {name}\n"
    )
}

fn owned(product: u32, config: &str) -> OwnedGame {
    OwnedGame {
        product_id: Some(product),
        product_type: Some(0),
        owned: Some(1),
        state: Some(3),
        target_partner: Some(0),
        configuration: Some(config.as_bytes().to_vec()),
        ..Default::default()
    }
}

/// The first account: what the live list held, reduced to one of each kind.
fn account_one() -> OwnedGames {
    let mut games = vec![
        owned(3352, UNO_CONFIG),
        owned(635, &siege_config("Tom Clancy's Rainbow Six\u{ae} Siege")),
        // Siege's Steam copy: folded into 635.
        OwnedGame { target_partner: Some(3), ..owned(1843, &steam_copy_config("Tom Clancy's Rainbow Six\u{ae} Siege", 359550, 635)) },
        // Watch_Dogs 2's Steam copy, whose Ubisoft edition (2688) isn't owned: listed on its own.
        OwnedGame { target_partner: Some(3), ..owned(3619, &steam_copy_config("WATCH_DOGS\u{ae} 2", 447040, 2688)) },
        // A test server: playable, but junk.
        OwnedGame { state: Some(1), ..owned(4865, &siege_config("Tom Clancy's Rainbow Six\u{ae} Siege - Test Server")) },
        // A shut-down free-to-play game: a start_game section, no field 20.
        OwnedGame { owned: None, state: None, ..owned(15657, "root:\n  name: XDefiant\n  start_game:\n    online: {}\n") },
        // DLC and packages: no start_game, or flagged.
        OwnedGame { product_type: Some(1), ..owned(5001, "root:\n  name: l1\n  is_ulc: yes\n  is_visible: no\n") },
        OwnedGame { product_type: Some(1), ..owned(5002, "root:\n  name: Season Pass\n  is_ulc: yes\n  start_game:\n    online: {}\n") },
        OwnedGame { product_type: Some(5), owned: None, ..owned(5003, "root:\n  is_visible: no\n") },
        OwnedGame { product_type: Some(8), ..owned(5004, "root:\n  name: Bundle\n  start_game:\n    online: {}\n") },
    ];
    // An entry with no configuration at all.
    games.push(OwnedGame { product_id: Some(5005), ..Default::default() });
    OwnedGames { games }
}

/// A second account: UNO again, and a game only it owns.
fn account_two() -> OwnedGames {
    OwnedGames {
        games: vec![
            owned(3352, UNO_CONFIG),
            owned(720, "root:\n  name: Assassin's Creed\u{ae} Unity\n  start_game:\n    online: {}\n  brand: Assassin's Creed\n"),
        ],
    }
}

fn acct(profile: &str, name: &str) -> StoredAccount {
    StoredAccount { profile_id: profile.into(), user_id: format!("u-{profile}"), username: name.into(), display_name: name.into(), default: false }
}

fn install(root: &Path, product: u32, dir: &str, exe: &str) -> InstalledGame {
    let dir = root.join(dir);
    let exe = dir.join(exe);
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"MZ").unwrap();
    InstalledGame { product_id: product, install_dir: dir, executable: Some(exe) }
}

fn by_id(lib: &[LibraryGame], id: u32) -> &LibraryGame {
    lib.iter().find(|g| g.product_id == id).unwrap_or_else(|| panic!("{id} missing from {lib:#?}"))
}

// ───────────────────────────── build ─────────────────────────────

#[test]
fn keeps_only_playable_owned_base_games() {
    let lib = library::build(&[(acct("p1", "One"), account_one())], &[]);
    let ids: Vec<u32> = lib.iter().map(|g| g.product_id).collect();
    // Sorted by name: Rainbow Six (Tom Clancy's…), UNO, WATCH_DOGS 2.
    assert_eq!(ids, [635, 3352, 3619], "{lib:#?}");

    let uno = by_id(&lib, 3352);
    assert_eq!(uno.name, "UNO");
    assert!(uno.owned && !uno.installed);
    assert_eq!(uno.app_id.as_deref(), Some("9c1dda73-c659-48be-8aa4-86e7f6392540"));
    assert_eq!(uno.steam_app_id, Some(470220), "fallback table");
    assert_eq!(uno.platform, "ubisoft");
    assert_eq!(uno.accounts, ["p1"]);
    assert_eq!(uno.publisher.as_deref(), Some("Ubisoft"));
    assert_eq!(uno.icon_image.as_deref(), Some(&*format!("{ASSET_CDN}582992d92699fe3425e2c8b3d08d1541.ico")));
    assert_eq!(uno.thumb_image.as_deref(), Some(&*format!("{ASSET_CDN}7cbe1f127624922cd5d3025974ed00c1.jpg")));
    assert_eq!((uno.install_dir.as_deref(), uno.exe.as_deref()), (None, None));
    // Not installed, but the start executable is known, so an `install --dir` copy can be launched.
    assert_eq!(uno.start_exe.as_deref(), Some(r"Executables\Exe\uno.exe"));
    let json = serde_json::to_value(uno).unwrap();
    assert_eq!(json["start_exe"], r"Executables\Exe\uno.exe");
}

#[test]
fn folds_steam_copies_into_an_owned_ubisoft_edition() {
    let lib = library::build(&[(acct("p1", "One"), account_one())], &[]);
    let siege = by_id(&lib, 635);
    assert_eq!(siege.name, "Tom Clancy's Rainbow Six\u{ae} Siege", "localized name");
    assert_eq!(siege.steam_app_id, Some(359550), "from the folded Steam copy 1843");
    assert_eq!(siege.platform, "ubisoft");
    assert_eq!(siege.thumb_image.as_deref(), Some(&*format!("{ASSET_CDN}a1f13207.png")), "localized image");
    assert!(lib.iter().all(|g| g.product_id != 1843));

    // Without its edition, a Steam copy stays, marked as such.
    let wd2 = by_id(&lib, 3619);
    assert_eq!((wd2.name.as_str(), wd2.steam_app_id, wd2.platform), ("WATCH_DOGS\u{ae} 2", Some(447040), "steam"));

    // The edition alone (no Steam copy owned) still gets a Steam id from the table.
    let only_edition = OwnedGames { games: vec![owned(635, &siege_config("Siege"))] };
    assert_eq!(library::build(&[(acct("p1", "One"), only_edition)], &[])[0].steam_app_id, Some(359550));
}

#[test]
fn merges_accounts_and_installs() {
    let root = tempfile::tempdir().unwrap();
    let installed = vec![
        // UNO, with the exe the configuration names (case differs, as on disk).
        install(root.path(), 3352, "UNO", r"Executables\Exe\uno.exe"),
        // A game no stored account owns.
        install(root.path(), 9999, "Mystery Game", "Mystery.exe"),
    ];
    let lib = library::build(&[(acct("p1", "One"), account_one()), (acct("p2", "Two"), account_two())], &installed);

    let uno = by_id(&lib, 3352);
    assert_eq!(uno.accounts, ["p1", "p2"], "listed once, both owners");
    assert!(uno.installed && uno.owned);
    assert_eq!(uno.install_dir.as_deref(), Some(&*root.path().join("UNO").display().to_string()));
    assert_eq!(uno.exe.as_deref(), Some(&*root.path().join(r"UNO\Executables\Exe\uno.exe").display().to_string()));

    let unity = by_id(&lib, 720);
    assert_eq!((unity.accounts.as_slice(), unity.steam_app_id, unity.brand.as_deref()), (&["p2".to_string()][..], Some(289650), Some("Assassin's Creed")));

    let mystery = by_id(&lib, 9999);
    assert_eq!((mystery.name.as_str(), mystery.owned, mystery.installed), ("Mystery Game", false, true));
    assert!(mystery.accounts.is_empty());
    assert_eq!(mystery.exe.as_deref(), Some(&*root.path().join(r"Mystery Game\Mystery.exe").display().to_string()));
}

#[test]
fn an_installed_steam_copy_marks_its_edition_installed() {
    let root = tempfile::tempdir().unwrap();
    // The configuration names an exe that isn't there: discovery's is used.
    let installed = vec![install(root.path(), 1843, "Siege", "RainbowSix_Vulkan.exe")];
    let lib = library::build(&[(acct("p1", "One"), account_one())], &installed);
    let siege = by_id(&lib, 635);
    assert!(siege.installed);
    assert!(siege.exe.as_deref().unwrap().ends_with("RainbowSix_Vulkan.exe"));
    assert!(lib.iter().all(|g| g.product_id != 1843));
}

#[test]
fn nothing_owned_lists_the_installs() {
    let root = tempfile::tempdir().unwrap();
    let lib = library::build(&[], &[install(root.path(), 3352, "UNO", "UNO.exe")]);
    assert_eq!(lib.len(), 1);
    assert_eq!((lib[0].name.as_str(), lib[0].owned, lib[0].steam_app_id), ("UNO", false, Some(470220)));
    assert!(library::build(&[], &[]).is_empty());
}

// ───────────────────────────── updates ─────────────────────────────

const BUILD_OLD: &str = "1111111111111111111111111111111111111111";
const BUILD_NEW: &str = "ABCDEF0123456789ABCDEF0123456789ABCDEF01";

/// Writes `<dir>/uplay_install.state` the way the launcher (and `install`) leaves it.
fn write_state(dir: &Path, manifest: Option<&str>, downloading: Option<&str>, uplay_id: Option<u32>) {
    let state = DownloadInstallState {
        manifest_sha1: manifest.map(Into::into),
        downloading_sha1: downloading.map(Into::into),
        uplay_id,
        ..Default::default()
    };
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(manifest::INSTALL_STATE), state.encode_to_vec()).unwrap();
}

fn uno_with_latest(latest: &str) -> OwnedGames {
    OwnedGames { games: vec![OwnedGame { latest_manifest: Some(latest.as_bytes().to_vec()), ..owned(3352, UNO_CONFIG) }] }
}

#[test]
fn flags_an_install_that_is_not_the_latest_build() {
    let root = tempfile::tempdir().unwrap();
    let uno = install(root.path(), 3352, "UNO", r"Executables\Exe\uno.exe");
    let lib_with = |installed: &InstalledGame| library::build(&[(acct("p1", "One"), uno_with_latest(BUILD_NEW))], std::slice::from_ref(installed));

    // An older build installed: update available, both ids reported (upper case).
    write_state(&uno.install_dir, Some(BUILD_OLD), None, Some(3352));
    let g = lib_with(&uno).remove(0);
    assert!(g.installed && g.update_available, "{g:#?}");
    assert_eq!(g.latest_manifest.as_deref(), Some(BUILD_NEW));
    assert_eq!(g.installed_manifest.as_deref(), Some(BUILD_OLD));
    let json = serde_json::to_value(&g).unwrap();
    assert_eq!((json["update_available"].as_bool(), json["latest_manifest"].as_str(), json["installed_manifest"].as_str()), (Some(true), Some(BUILD_NEW), Some(BUILD_OLD)));
    assert!(library::format_library(&[g]).contains("update available"));

    // The latest build, recorded in lower case: up to date (the comparison ignores case).
    write_state(&uno.install_dir, Some(&BUILD_NEW.to_lowercase()), None, Some(3352));
    let g = lib_with(&uno).remove(0);
    assert!(!g.update_available, "{g:#?}");
    assert_eq!(g.installed_manifest.as_deref(), Some(BUILD_NEW));
    assert_eq!(serde_json::to_value(&g).unwrap()["update_available"], false);

    // An update that was interrupted (downloading_sha1 still set): needs finishing.
    write_state(&uno.install_dir, Some(BUILD_NEW), Some(BUILD_NEW), Some(3352));
    assert!(lib_with(&uno)[0].update_available);

    // No state file: nothing to compare, no update claimed.
    fs::remove_file(uno.install_dir.join(manifest::INSTALL_STATE)).unwrap();
    let g = lib_with(&uno).remove(0);
    assert!(g.installed && !g.update_available && g.installed_manifest.is_none());

    // No latest manifest in the owned list (or not a SHA1): no update claimed, the field is absent.
    write_state(&uno.install_dir, Some(BUILD_OLD), None, Some(3352));
    for latest in [None, Some(&b"not-a-sha1"[..])] {
        let list = OwnedGames { games: vec![OwnedGame { latest_manifest: latest.map(<[u8]>::to_vec), ..owned(3352, UNO_CONFIG) }] };
        let g = library::build(&[(acct("p1", "One"), list)], std::slice::from_ref(&uno)).remove(0);
        assert!(!g.update_available && g.latest_manifest.is_none(), "{latest:?}");
        assert!(serde_json::to_value(&g).unwrap().get("latest_manifest").is_none());
    }

    // Not installed: never an update.
    let g = library::build(&[(acct("p1", "One"), uno_with_latest(BUILD_NEW))], &[]).remove(0);
    assert!(!g.installed && !g.update_available && g.installed_manifest.is_none());
    assert_eq!(g.latest_manifest.as_deref(), Some(BUILD_NEW));
}

#[test]
fn the_latest_manifest_comes_from_any_owner() {
    let root = tempfile::tempdir().unwrap();
    let uno = install(root.path(), 3352, "UNO", r"Executables\Exe\uno.exe");
    write_state(&uno.install_dir, Some(BUILD_OLD), None, None);
    // The first owner's list has no manifest id; the second's does.
    let lib = library::build(
        &[(acct("p1", "One"), OwnedGames { games: vec![owned(3352, UNO_CONFIG)] }), (acct("p2", "Two"), uno_with_latest(&BUILD_NEW.to_lowercase()))],
        &[uno],
    );
    assert_eq!((lib[0].latest_manifest.as_deref(), lib[0].update_available), (Some(BUILD_NEW), true));
}

#[test]
fn skip_reasons() {
    let cases: &[(OwnedGame, Option<&str>)] = &[
        (owned(1, UNO_CONFIG), None),
        (OwnedGame { product_type: None, target_partner: None, state: None, ..owned(1, UNO_CONFIG) }, None),
        (owned(1, "root:\n  name: X\n"), Some("no start_game")),
        (owned(1, "root:\n  name: X\n  is_dlc: true\n  start_game: {}\n"), Some("dlc")),
        (OwnedGame { product_type: Some(2), ..owned(1, UNO_CONFIG) }, Some("not a game")),
        (OwnedGame { owned: Some(0), ..owned(1, UNO_CONFIG) }, Some("not owned")),
        (owned(1, "root:\n  name: Game Beta\n  start_game: {}\n"), Some("test server / beta / extra")),
    ];
    for (g, want) in cases {
        let cfg = ProductConfig::from_bytes(g.configuration.as_deref().unwrap());
        assert_eq!(library::skip_reason(g, &cfg), *want, "{:?}", g.configuration.as_deref().map(String::from_utf8_lossy));
    }
}

// ───────────────────────────── JSON / text output ─────────────────────────────

#[test]
fn json_output_is_ascii_and_has_the_documented_fields() {
    let lib = library::build(&[(acct("p1", "One"), account_one())], &[]);
    let report = commands::LibraryReport {
        games: lib,
        errors: vec![commands::LibraryFailure { profile_id: "p9".into(), display_name: "N\u{e9}".into(), error: "expired".into() }],
    };
    let text = commands::ascii_json(&report);
    assert!(text.is_ascii(), "{text}");
    assert!(text.contains(r"Rainbow Six\u00ae Siege"), "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["errors"][0]["display_name"], "N\u{e9}");
    let siege = v["games"].as_array().unwrap().iter().find(|g| g["product_id"] == 635).unwrap();
    for key in ["product_id", "name", "owned", "installed", "app_id", "steam_app_id", "platform", "accounts", "publisher", "icon_image", "thumb_image"] {
        assert!(siege.get(key).is_some(), "{key} missing: {siege}");
    }
    assert!(siege.get("install_dir").is_none() && siege.get("exe").is_none(), "absent when not installed");
    // Astral-plane characters escape as surrogate pairs.
    assert_eq!(commands::ascii_json("\u{1f3ae}"), r#""\ud83c\udfae""#);
}

#[test]
fn games_and_accounts_json() {
    let games = vec![
        InstalledGame { product_id: 3352, install_dir: r"C:\g\UNO".into(), executable: Some(r"C:\g\UNO\UNO.exe".into()) },
        InstalledGame { product_id: 1, install_dir: r"C:\g\X".into(), executable: None },
    ];
    let v: serde_json::Value = serde_json::from_str(&commands::ascii_json(&commands::games_json(&games))).unwrap();
    assert_eq!(v[0]["product_id"], 3352);
    assert_eq!(v[0]["name"], "UNO");
    assert_eq!(v[0]["exe"], r"C:\g\UNO\UNO.exe");
    assert!(v[1]["exe"].is_null());

    let accounts = vec![StoredAccount { default: true, ..acct("p1", "Jos\u{e9}") }];
    let v: serde_json::Value = serde_json::from_str(&commands::ascii_json(&commands::accounts_json(&accounts))).unwrap();
    assert_eq!((v[0]["profile_id"].as_str(), v[0]["display_name"].as_str(), v[0]["default"].as_bool()), (Some("p1"), Some("Jos\u{e9}"), Some(true)));
}

#[test]
fn text_output() {
    let lib = library::build(&[(acct("p1", "One"), account_one())], &[]);
    let text = library::format_library(&lib);
    assert!(text.contains("3352") && text.contains("UNO") && text.contains("steam:470220"), "{text}");
    assert!(text.contains("(Steam copy)"), "{text}");
    assert!(library::format_library(&[]).contains("No Ubisoft games"));
}

// ───────────────────────────── the command, with fakes ─────────────────────────────

/// UbiServices that signs each remember-me ticket in as its own profile; `RM_BAD` is refused.
#[derive(Default)]
struct FakeAuth {
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl DirectAuth for FakeAuth {
    async fn login_password(&self, _: &str, _: &str) -> Result<LoginStep, AuthError> {
        unreachable!()
    }
    async fn submit_two_factor(&self, _: &TwoFactorChallenge, _: &str) -> Result<DirectLogin, AuthError> {
        unreachable!()
    }
    async fn refresh_remember_me(&self, ticket: &str) -> Result<DirectLogin, AuthError> {
        self.calls.lock().unwrap().push(ticket.to_owned());
        if ticket == "RM_BAD" {
            return Err(AuthError::HttpStatus(401, "expired".into()));
        }
        let profile = ticket.trim_start_matches("RM_").to_lowercase();
        let session = AccountSession {
            profile_id: profile.clone(),
            display_name: profile.clone(),
            ticket: format!("TICKET_{profile}"),
            session_id: "sess".into(),
            ..Default::default()
        };
        // p1's ticket rotates.
        let rotated = (profile == "p1").then(|| "RM_P1_ROTATED".to_string());
        Ok(DirectLogin { session, remember_me_ticket: rotated })
    }
    async fn exchange_ubi_ticket(&self, _: &str, _: bool) -> Result<DirectLogin, AuthError> {
        unreachable!()
    }
}

/// Owned games per UbiServices ticket; an unknown ticket is a demux failure.
struct FakeOwned(HashMap<String, OwnedGames>);

#[async_trait]
impl OwnedGamesProvider for FakeOwned {
    async fn owned_games(&self, session: &AccountSession) -> Result<OwnedGames, DmxError> {
        self.0.get(&session.ticket).cloned().ok_or(DmxError::AuthRejected(Some(0)))
    }
}

fn store_with(accounts: &[(&str, &str)]) -> (tempfile::TempDir, Arc<MemorySecretStore>, AccountStore<Arc<MemorySecretStore>>) {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = AccountStore::new(dir.path().join("accounts.json"), secrets.clone());
    for (profile, rm) in accounts {
        let session = AccountSession { profile_id: (*profile).into(), display_name: profile.to_uppercase(), username: (*profile).into(), ..Default::default() };
        store.save_login(&DirectLogin { session, remember_me_ticket: Some((*rm).into()) }).unwrap();
    }
    (dir, secrets, store)
}

fn installs(root: &Path) -> Vec<InstallEntry> {
    let dir = root.join("UNO");
    fs::create_dir_all(dir.join(r"Executables\Exe")).unwrap();
    fs::write(dir.join(r"Executables\Exe\UNO.exe"), b"MZ").unwrap();
    vec![InstallEntry { key: "3352".into(), install_dir: Some(format!("{}/", dir.display())) }]
}

#[tokio::test]
async fn library_command_reads_every_account_and_reports_failures() {
    let root = tempfile::tempdir().unwrap();
    let reg = installs(root.path());
    let (_d, secrets, store) = store_with(&[("p1", "RM_P1"), ("p2", "RM_P2"), ("p3", "RM_BAD"), ("p4", "RM_P4")]);
    let auth = FakeAuth::default();
    // p4 signs in but demux fails for it.
    let owned = FakeOwned(HashMap::from([("TICKET_p1".to_string(), account_one()), ("TICKET_p2".to_string(), account_two())]));

    let r = commands::library(&store, &auth, Some(&owned), &reg, None, &[]).await.unwrap();
    let ids: Vec<u32> = r.games.iter().map(|g| g.product_id).collect();
    assert_eq!(ids, [720, 635, 3352, 3619]);
    let uno = by_id(&r.games, 3352);
    assert!(uno.installed && uno.owned);
    assert_eq!(uno.accounts, ["p1", "p2"]);
    let failed: Vec<(&str, bool)> = r.errors.iter().map(|e| (e.profile_id.as_str(), e.error.contains("login"))).collect();
    assert_eq!(failed, [("p3", true), ("p4", false)], "{:?}", r.errors);
    assert_eq!(*auth.calls.lock().unwrap(), ["RM_P1", "RM_P2", "RM_BAD", "RM_P4"]);
    assert_eq!(secrets.get(&remember_me_key("p1")).unwrap().as_deref(), Some("RM_P1_ROTATED"), "rotated ticket kept");
    // No tickets in the report.
    assert!(!commands::ascii_json(&r).contains("TICKET_") && !commands::ascii_json(&r).contains("RM_"));
}

#[tokio::test]
async fn library_command_for_one_account_or_without_demux() {
    let root = tempfile::tempdir().unwrap();
    let reg = installs(root.path());
    let (_d, _s, store) = store_with(&[("p1", "RM_P1"), ("p2", "RM_P2")]);
    let owned = FakeOwned(HashMap::from([("TICKET_p1".to_string(), account_one()), ("TICKET_p2".to_string(), account_two())]));

    let auth = FakeAuth::default();
    let r = commands::library(&store, &auth, Some(&owned), &reg, Some("p2"), &[]).await.unwrap();
    assert_eq!(r.games.iter().map(|g| g.product_id).collect::<Vec<_>>(), [720, 3352]);
    assert_eq!(*auth.calls.lock().unwrap(), ["RM_P2"]);

    let err = commands::library(&store, &auth, Some(&owned), &reg, Some("nobody"), &[]).await.unwrap_err();
    assert!(matches!(err, CommandError::Account(_)), "{err:?}");

    // Demux off: installs only, every account reported, nobody signed in.
    let auth = FakeAuth::default();
    let r = commands::library(&store, &auth, None, &reg, None, &[]).await.unwrap();
    assert_eq!(r.games.len(), 1);
    assert!(!r.games[0].owned && r.games[0].installed);
    assert_eq!(r.errors.len(), 2);
    assert!(auth.calls.lock().unwrap().is_empty());

    // No accounts at all: installs only, no errors.
    let (_d, _s, empty) = store_with(&[]);
    let r = commands::library(&empty, &auth, Some(&owned), &reg, None, &[]).await.unwrap();
    assert_eq!((r.games.len(), r.errors.len()), (1, 0));
}

#[tokio::test]
async fn library_command_adds_the_install_folders_it_is_given() {
    let root = tempfile::tempdir().unwrap();
    let reg = installs(root.path()); // UNO, from the registry
    let (_d, _s, store) = store_with(&[("p2", "RM_P2")]);
    let mut two = account_two();
    two.games[1].latest_manifest = Some(BUILD_NEW.as_bytes().to_vec());
    let owned = FakeOwned(HashMap::from([("TICKET_p2".to_string(), two)]));

    // AC Unity installed with `install --dir` (no registry entry), an older build.
    let unity_dir = root.path().join("AC Unity");
    write_state(&unity_dir, Some(BUILD_OLD), None, Some(720));
    // A folder whose state belongs to another product, and one with no state: ignored.
    let other_dir = root.path().join("Other");
    write_state(&other_dir, Some(BUILD_OLD), None, Some(635));
    let extra = [(720, unity_dir.clone()), (3619, other_dir), (5000, root.path().join("Missing")), (3352, root.path().join("Elsewhere"))];

    let r = commands::library(&store, &FakeAuth::default(), Some(&owned), &reg, None, &extra).await.unwrap();
    let unity = by_id(&r.games, 720);
    assert!(unity.installed && unity.update_available, "{unity:#?}");
    assert_eq!(unity.install_dir.as_deref(), Some(&*unity_dir.display().to_string()));
    assert_eq!(unity.installed_manifest.as_deref(), Some(BUILD_OLD));
    assert!(r.games.iter().all(|g| g.product_id != 3619 && g.product_id != 5000), "{:#?}", r.games);
    // The registry's install wins over a --install for the same product.
    let uno = by_id(&r.games, 3352);
    let uno_dir = uno.install_dir.as_deref().unwrap();
    assert!(uno_dir.contains("UNO") && !uno_dir.contains("Elsewhere"), "{uno:#?}");
}

// ───────────────────────────── the demux exchange ─────────────────────────────

const CONN: u32 = 7;

/// Plays dmx.upc.ubisoft.com up to `InitializeRsp`, answering with `owned` (or a list that doesn't decode).
async fn demux_peer<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(mut s: S, owned: Option<Vec<u8>>, init_result: u32) -> Vec<String> {
    use dmx::*;
    let mut seen = Vec::new();
    while let Ok(Some(frame)) = read_frame(&mut s).await {
        let up = Upstream::decode(frame.as_slice()).unwrap();
        if let Some(req) = up.request {
            let id = req.request_id;
            let rsp = if req.authenticate.is_some() {
                seen.push("auth".into());
                Rsp { request_id: id, authenticate: Some(AuthenticateRsp { success: Some(1) }), open_connection: None }
            } else {
                seen.push(format!("open {}", req.open_connection.unwrap().service_name.unwrap()));
                Rsp { request_id: id, authenticate: None, open_connection: Some(OpenConnectionRsp { connection_id: Some(CONN), success: Some(1) }) }
            };
            write_frame(&mut s, &Downstream { response: Some(rsp), push: None }.encode_to_vec()).await.unwrap();
        } else if let Some(Push { data: Some(d), .. }) = up.push {
            let data = d.data.unwrap();
            let req = OwnershipUpstream::decode(&data[4..]).unwrap().request.unwrap();
            assert!(req.initialize.is_some(), "only InitializeReq is sent");
            seen.push(format!("init {:?}", req.request_id));
            // InitializeRsp {1: result, 2: owned games} by hand, so the raw list can be anything.
            let mut init = vec![0x08];
            prost::encoding::encode_varint(u64::from(init_result), &mut init);
            if let Some(list) = &owned {
                init.push(0x12);
                prost::encoding::encode_varint(list.len() as u64, &mut init);
                init.extend_from_slice(list);
            }
            let mut rsp = vec![0x08];
            prost::encoding::encode_varint(u64::from(req.request_id.unwrap()), &mut rsp);
            rsp.push(0x12);
            prost::encoding::encode_varint(init.len() as u64, &mut rsp);
            rsp.extend_from_slice(&init);
            let mut down = vec![0x0a];
            prost::encoding::encode_varint(rsp.len() as u64, &mut down);
            down.extend_from_slice(&rsp);
            let mut framed = (down.len() as u32).to_be_bytes().to_vec();
            framed.extend_from_slice(&down);
            // Split across two pushes, like large lists are.
            for chunk in framed.chunks(framed.len() / 2 + 1) {
                let push = Push { data: Some(DataMessage { connection_id: Some(CONN), data: Some(chunk.to_vec()) }), client_version: None };
                write_frame(&mut s, &Downstream { response: None, push: Some(push) }.encode_to_vec()).await.unwrap();
            }
        }
    }
    seen
}

async fn fetch(owned: Option<Vec<u8>>, init_result: u32) -> (Result<OwnedGames, DmxError>, Vec<String>) {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let peer = tokio::spawn(demux_peer(server, owned, init_result));
    let session = AccountSession { ticket: "T".into(), session_id: "S".into(), ..Default::default() };
    let r = tokio::time::timeout(Duration::from_secs(10), dmx::fetch_owned_games(&mut client, &session, &Progress::new())).await.expect("no hang");
    drop(client);
    (r, peer.await.unwrap())
}

#[tokio::test]
async fn fetches_the_owned_games_list() {
    let list = account_one();
    let (r, seen) = fetch(Some(list.encode_to_vec()), 1).await;
    let got = r.unwrap();
    assert_eq!(got, list);
    assert_eq!(seen, ["auth", "open ownership_service", "init Some(1)"]);
    // The inferred fields round-trip with their captured wire types (varints).
    let siege_copy = got.games.iter().find(|g| g.product_id == Some(1843)).unwrap();
    assert_eq!((siege_copy.target_partner, siege_copy.product_type, siege_copy.owned), (Some(3), Some(0), Some(1)));
}

#[tokio::test]
async fn owned_games_failures() {
    // An InitializeRsp that isn't ok.
    let (r, _) = fetch(Some(OwnedGames::default().encode_to_vec()), 2).await;
    assert!(matches!(r, Err(DmxError::Protocol(ref m)) if m.contains("result")), "{r:?}");
    // A list that doesn't decode is an error here (it is the whole answer).
    let (r, _) = fetch(Some(vec![0x5a; 64]), 1).await;
    assert!(matches!(r, Err(DmxError::Protocol(ref m)) if m.contains("does not decode")), "{r:?}");
    // No list: nothing owned.
    let (r, _) = fetch(None, 1).await;
    assert!(r.unwrap().games.is_empty());
}

#[tokio::test]
async fn owned_games_over_tcp_times_out_with_the_last_step() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        demux_peer(sock, Some(account_two().encode_to_vec()), 1).await;
        let (_sock, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let session = AccountSession { ticket: "T".into(), ..Default::default() };
    let client = dmx::DmxClient::plaintext_for_tests("127.0.0.1", port);
    assert_eq!(client.owned_games(&session).await.unwrap().games.len(), 2);
    let slow = dmx::DmxClient::plaintext_for_tests("127.0.0.1", port).with_timeout(Duration::from_millis(300));
    let err = slow.owned_games(&session).await.unwrap_err();
    assert!(matches!(err, DmxError::TimedOut(dmx::step::TCP)), "{err:?}");
}
