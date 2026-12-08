//! Protobuf messages on the game pipes, as decoded from capture `siege-1` (see `docs/protocol.md`). Field names are
//! ours; numbers and wire types are the capture's. Fields the real launcher always writes (even zeros) are `required`
//! so our bytes match; types holding tickets or emails redact their `Debug`.

use std::fmt;

use prost::Message;

pub use crate::overlay_method::OverlayInjectionMethod;

/// Rainbow Six Siege (Steam) product id.
pub const SIEGE_PRODUCT_ID: u32 = 1843;

pub(crate) fn redact(s: &str) -> String {
    if s.is_empty() {
        String::new()
    } else {
        format!("<redacted {} chars>", s.len())
    }
}

// ───────────────────────────── game_start pipe ─────────────────────────────

/// In: `1 { 1 { …info… } }` from `UbisoftGameLauncher.exe`.
#[derive(Clone, PartialEq, Message)]
pub struct GameStartIn {
    #[prost(message, optional, tag = "1")]
    pub request: Option<GameStartRequest>,
}

impl GameStartIn {
    pub fn info(&self) -> Option<&GameStartInfo> {
        self.request.as_ref()?.info.as_ref()
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct GameStartRequest {
    #[prost(message, optional, tag = "1")]
    pub info: Option<GameStartInfo>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GameStartInfo {
    #[prost(uint32, optional, tag = "1")]
    pub launcher_build: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub product_id: Option<u32>,
    #[prost(uint32, optional, tag = "4")]
    pub unknown4: Option<u32>,
    /// Raw bytes, not `string`: a path in a legacy code page must not make the whole request undecodable.
    #[prost(bytes = "vec", optional, tag = "10")]
    pub game_exe: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "11")]
    pub game_args: Option<Vec<u8>>,
    #[prost(uint64, optional, tag = "12")]
    pub unknown12: Option<u64>,
    #[prost(uint32, optional, tag = "17")]
    pub unknown17: Option<u32>,
    #[prost(message, optional, tag = "22")]
    pub steam: Option<SteamBlock>,
}

/// `22`: what the launcher got from Steam for this game session.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct SteamBlock {
    #[prost(string, optional, tag = "1")]
    pub steam_id: Option<String>,
    /// Raw serialized bytes: their base64 is the Steam ticket the launcher signs in with ([`SteamAuthBlob`]).
    #[prost(bytes = "vec", optional, tag = "2")]
    pub auth_blob: Option<Vec<u8>>,
    #[prost(string, optional, tag = "3")]
    pub steam_id_2: Option<String>,
    #[prost(uint32, optional, tag = "4")]
    pub app_id: Option<u32>,
    /// `22.7`: `{1: id, 2: 128-char base64 ticket}`.
    #[prost(message, optional, tag = "7")]
    pub ticket_b64: Option<SteamTicketB64>,
    /// `22.9`: hex-encoded Steam session ticket (≈480 hex chars).
    #[prost(string, optional, tag = "9")]
    pub session_ticket_hex: Option<String>,
    #[prost(uint32, optional, tag = "11")]
    pub unknown11: Option<u32>,
    /// `22.12`: game directory as raw bytes.
    #[prost(bytes = "vec", optional, tag = "12")]
    pub game_dir: Option<Vec<u8>>,
    #[prost(uint32, optional, tag = "13")]
    pub unknown13: Option<u32>,
}

impl fmt::Debug for SteamBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SteamBlock")
            .field("steam_id", &self.steam_id)
            .field("app_id", &self.app_id)
            .field("auth_blob", &self.auth_blob.as_ref().map(|_| "<redacted>"))
            .field("ticket_b64", &self.ticket_b64.as_ref().map(|_| "<redacted>"))
            .field("session_ticket_hex", &self.session_ticket_hex.as_deref().map(redact))
            .finish_non_exhaustive()
    }
}

impl SteamBlock {
    /// `22.2` decoded, for inspection.
    pub fn auth_blob_fields(&self) -> Option<SteamAuthBlob> {
        SteamAuthBlob::decode(self.auth_blob.as_deref()?).ok()
    }
}

/// `22.2`: `{1: 2, 2: int, 3: 0, 4: 84, 5: 128 raw bytes}`.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct SteamAuthBlob {
    #[prost(uint32, optional, tag = "1")]
    pub unknown1: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub unknown2: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    pub unknown3: Option<u32>,
    #[prost(uint32, optional, tag = "4")]
    pub unknown4: Option<u32>,
    #[prost(bytes = "vec", optional, tag = "5")]
    pub data: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct SteamTicketB64 {
    #[prost(uint32, optional, tag = "1")]
    pub id: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub ticket: Option<String>,
}

/// `Debug` that shows nothing of the value.
macro_rules! redacted_debug {
    ($($t:ident),*) => {$(
        impl fmt::Debug for $t {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($t), "(<redacted>)"))
            }
        }
    )*};
}
redacted_debug!(SteamAuthBlob, SteamTicketB64);

/// Out: `mg.protocol.game_starter`'s `Downstream {1: Push, 2: Rsp}`. The "progress" frames are
/// `Push.updateHotKeysPush(5).hotkeys(1).hotkeys(1)`, each a `Hotkey {hotkeyType, keyCode, alt, shift, control}`; the
/// result is `StartGrantedRsp {1: overlayEnabled, 2: windowedMode, 8: overlayInjectionMethod (3 = SDK), 9: hotkeys}`,
/// which makes the game starter create the game process.
#[derive(Clone, PartialEq, Message)]
pub struct GameStartOut {
    #[prost(message, optional, tag = "1")]
    pub push: Option<GameStartPush>,
    #[prost(message, optional, tag = "2")]
    pub result: Option<GameStartResultWrap>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GameStartPush {
    #[prost(message, optional, tag = "5")]
    pub progress: Option<GameStartProgressOut>,
}

/// `1.5`
#[derive(Clone, PartialEq, Message)]
pub struct GameStartProgressOut {
    #[prost(message, optional, tag = "1")]
    pub update: Option<GameStartProgressUpdate>,
}

/// `1.5.1`
#[derive(Clone, PartialEq, Message)]
pub struct GameStartProgressUpdate {
    #[prost(message, optional, tag = "1")]
    pub step: Option<GameStartStep>,
}

/// One start-up step `{1: step, 2: code, 3, 4, 5}`; all five always encoded.
#[derive(Clone, PartialEq, Message)]
pub struct GameStartStep {
    #[prost(uint32, required, tag = "1")]
    pub step: u32,
    #[prost(uint32, required, tag = "2")]
    pub code: u32,
    #[prost(uint32, required, tag = "3")]
    pub unknown3: u32,
    #[prost(uint32, required, tag = "4")]
    pub unknown4: u32,
    #[prost(uint32, required, tag = "5")]
    pub unknown5: u32,
}

impl GameStartStep {
    pub fn new(step: u32, code: u32, unknown4: u32) -> Self {
        Self { step, code, unknown3: 0, unknown4, unknown5: 0 }
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct GameStartResultWrap {
    #[prost(message, optional, tag = "1")]
    pub result: Option<GameStartResultOut>,
}

/// `2.1 {1: 1, 2: 0, 8: method, 9: {1: [steps]}}`: `game_starter.proto`'s `StartGrantedRsp {1: overlayEnabled,
/// 2: windowedMode, 8: overlayInjectionMethod, 9: hotkeys}` (field names from `UbisoftGameLauncher64.exe`'s descriptor).
#[derive(Clone, PartialEq, Message)]
pub struct GameStartResultOut {
    #[prost(uint32, required, tag = "1")]
    pub result: u32,
    #[prost(uint32, required, tag = "2")]
    pub error: u32,
    /// [`OverlayInjectionMethod::wire`]: `2` makes the game starter load the overlay into the new process.
    #[prost(uint32, required, tag = "8")]
    pub overlay_injection_method: u32,
    #[prost(message, optional, tag = "9")]
    pub steps: Option<GameStartStepList>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GameStartStepList {
    #[prost(message, repeated, tag = "1")]
    pub steps: Vec<GameStartStep>,
}

impl GameStartOut {
    pub fn progress(step: GameStartStep) -> Self {
        Self {
            push: Some(GameStartPush {
                progress: Some(GameStartProgressOut { update: Some(GameStartProgressUpdate { step: Some(step) }) }),
            }),
            result: None,
        }
    }

    pub fn result(steps: Vec<GameStartStep>, overlay: OverlayInjectionMethod) -> Self {
        Self {
            push: None,
            result: Some(GameStartResultWrap {
                result: Some(GameStartResultOut {
                    result: u32::from(overlay.enabled()),
                    error: 0,
                    overlay_injection_method: overlay.wire(),
                    steps: Some(GameStartStepList { steps }),
                }),
            }),
        }
    }

    /// The three frames the real launcher sends after a successful start, in order.
    pub fn handshake(overlay: OverlayInjectionMethod) -> Vec<Self> {
        let a = GameStartStep::new(3, 123, 0);
        let b = GameStartStep::new(1, 113, 1);
        vec![Self::progress(a.clone()), Self::progress(b.clone()), Self::result(vec![b, a], overlay)]
    }
}

// ───────────────────────────── uplay_api_process pipe ─────────────────────────────

#[derive(Clone, PartialEq, Message)]
pub struct ApiProcessIn {
    #[prost(message, optional, tag = "2")]
    pub register: Option<ProcessRegIn>,
}

/// `2 {1: product, 2: pid, 3: api version (0x02000900 = 2.9.0), 5: 1}`
#[derive(Clone, PartialEq, Message)]
pub struct ProcessRegIn {
    #[prost(uint32, tag = "1")]
    pub product_id: u32,
    #[prost(uint32, tag = "2")]
    pub pid: u32,
    #[prost(uint32, tag = "3")]
    pub api_version: u32,
    #[prost(uint32, tag = "5")]
    pub unknown5: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct ApiProcessOut {
    #[prost(message, optional, tag = "13")]
    pub registered: Option<ProcessRegOut>,
}

/// `13 {1: 1, 3: 1, 4: method, 6: 0}`: `UplayDll.proto`'s `InitProcessRsp {1: result, 3: overlayEnabled,
/// 4: overlayInjectionMethod, 6: devmode}`.
#[derive(Clone, PartialEq, Message)]
pub struct ProcessRegOut {
    #[prost(uint32, required, tag = "1")]
    pub result: u32,
    #[prost(uint32, required, tag = "3")]
    pub overlay_enabled: u32,
    /// [`OverlayInjectionMethod::wire`].
    #[prost(uint32, required, tag = "4")]
    pub overlay_injection_method: u32,
    #[prost(uint32, required, tag = "6")]
    pub devmode: u32,
}

impl ApiProcessOut {
    pub fn registered(overlay: OverlayInjectionMethod) -> Self {
        Self {
            registered: Some(ProcessRegOut {
                result: 1,
                overlay_enabled: u32::from(overlay.enabled()),
                overlay_injection_method: overlay.wire(),
                devmode: 0,
            }),
        }
    }
}

// ───────────────────────────── uplay_ipc pipe ─────────────────────────────

#[derive(Clone, PartialEq, Message)]
pub struct IpcReq {
    #[prost(message, optional, tag = "1")]
    pub init: Option<InitReq>,
    /// `SetGameSessionReq`: the session friends we invite will join ([`crate::social`]).
    #[prost(message, optional, tag = "5")]
    pub set_game_session: Option<crate::social::SetGameSessionReq>,
    /// `ClearGameSessionReq {}`.
    #[prost(message, optional, tag = "6")]
    pub clear_game_session: Option<Empty>,
    /// `FriendsReq`: friend pickers and game invites ([`crate::social`]).
    #[prost(message, optional, tag = "7")]
    pub friends: Option<crate::social::IpcFriendsReq>,
    #[prost(message, optional, tag = "8")]
    pub overlay: Option<OverlayReq>,
    /// `9 {1 {1: req_id, 2: section}}`: the game asks for the overlay (Siege's "Open Overlay" button).
    #[prost(message, optional, tag = "9")]
    pub overlay_show: Option<OverlayShowWrap>,
    #[prost(message, optional, tag = "10")]
    pub avatar: Option<AvatarReq>,
    #[prost(message, optional, tag = "20")]
    pub store: Option<StoreReq>,
    #[prost(message, optional, tag = "23")]
    pub product: Option<ProductReq>,
    /// `MultiplayerReq`: sessions and invites ([`crate::social`]).
    #[prost(message, optional, tag = "24")]
    pub multiplayer: Option<crate::social::MultiplayerReq>,
}

/// `1 {1: product, 2: pid, 3: api version, 4..=11: subsystem flags}`
#[derive(Clone, PartialEq, Message)]
pub struct InitReq {
    #[prost(uint32, tag = "1")]
    pub product_id: u32,
    #[prost(uint32, tag = "2")]
    pub pid: u32,
    #[prost(uint32, tag = "3")]
    pub api_version: u32,
    /// `subSystemMultiplayer`: the game uses `MultiplayerReq` (it gets the `MultiplayerRsp` invite pushes).
    #[prost(bool, optional, tag = "9")]
    pub subsystem_multiplayer: Option<bool>,
}

/// `{1: req_id}` — the request header carried by most requests.
#[derive(Clone, PartialEq, Message)]
pub struct ReqHeader {
    #[prost(uint32, tag = "1")]
    pub req_id: u32,
}

/// `23 {1 {1: req_id}}`
#[derive(Clone, PartialEq, Message)]
pub struct ProductReq {
    #[prost(message, optional, tag = "1")]
    pub header: Option<ReqHeader>,
}

/// `20 {1 {1: req_id}}`
pub type StoreReq = ProductReq;

/// `8 {3 {1: req_id, 2: kind}}` (captured kind: 6)
#[derive(Clone, PartialEq, Message)]
pub struct OverlayReq {
    #[prost(message, optional, tag = "3")]
    pub body: Option<OverlayReqBody>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OverlayReqBody {
    #[prost(uint32, tag = "1")]
    pub req_id: u32,
    #[prost(uint32, tag = "2")]
    pub kind: u32,
}

/// `9 {1 {1: req_id, 2: section}}` (`captures/overlay.jsonl`: `4a080a060880803c1001`).
#[derive(Clone, PartialEq, Message)]
pub struct OverlayShowWrap {
    #[prost(message, optional, tag = "1")]
    pub req: Option<OverlayShowReq>,
    /// `OverlayReq.7 OverlayShowFriendSelectionReq` ([`crate::social`]).
    #[prost(message, optional, tag = "7")]
    pub friend_selection: Option<crate::social::OverlayShowFriendSelectionReq>,
}

/// `IpcReq.9.1`. Section `1` is the overlay's home page (the only value seen).
#[derive(Clone, PartialEq, Message)]
pub struct OverlayShowReq {
    #[prost(uint32, tag = "1")]
    pub req_id: u32,
    #[prost(uint32, tag = "2")]
    pub section: u32,
}

/// The overlay's state in `OverlayStateChangedPush.1`.
pub const OVERLAY_STATE_SHOWING: u32 = 2;
pub const OVERLAY_STATE_HIDDEN: u32 = 3;

/// `10 {1 {1: req_id, 2: profile id, 3: size enum}}`
#[derive(Clone, PartialEq, Message)]
pub struct AvatarReq {
    #[prost(message, optional, tag = "1")]
    pub body: Option<AvatarReqBody>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AvatarReqBody {
    #[prost(uint32, tag = "1")]
    pub req_id: u32,
    #[prost(string, tag = "2")]
    pub profile_id: String,
    #[prost(uint32, tag = "3")]
    pub size: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct IpcRsp {
    #[prost(message, optional, tag = "1")]
    pub init: Option<InitRsp>,
    /// `FriendsRsp`: picker answers and invite pushes ([`crate::social`]).
    #[prost(message, optional, tag = "4")]
    pub friends: Option<crate::social::IpcFriendsRsp>,
    #[prost(message, optional, tag = "5")]
    pub overlay: Option<OverlayRsp>,
    /// `6`: overlay show replies (`6.1`) and overlay state pushes (`6.7`).
    #[prost(message, optional, tag = "6")]
    pub overlay_v2: Option<OverlayRspMsg>,
    #[prost(message, optional, tag = "7")]
    pub avatar: Option<AvatarRsp>,
    #[prost(message, optional, tag = "14")]
    pub store: Option<StoreRsp>,
    #[prost(message, optional, tag = "15")]
    pub product: Option<ProductRsp>,
    /// `MultiplayerRsp` ([`crate::social`]).
    #[prost(message, optional, tag = "16")]
    pub multiplayer: Option<crate::social::MultiplayerRsp>,
}

/// `1`: the game's session — account, owned products, CD keys and the UbiServices ticket.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct InitRsp {
    #[prost(uint32, required, tag = "1")]
    pub result: u32,
    #[prost(message, optional, tag = "2")]
    pub account: Option<Account>,
    #[prost(uint32, required, tag = "3")]
    pub unknown3: u32,
    #[prost(uint32, required, tag = "4")]
    pub product_id: u32,
    /// Unpacked, one tag per id, as captured.
    #[prost(uint32, repeated, packed = "false", tag = "5")]
    pub owned_products: Vec<u32>,
    #[prost(message, repeated, tag = "6")]
    pub cd_keys: Vec<CdKeyEntry>,
    #[prost(uint32, required, tag = "7")]
    pub unknown7: u32,
    #[prost(string, required, tag = "8")]
    pub ticket: String,
    #[prost(message, repeated, tag = "9")]
    pub unknown9: Vec<InitExtra>,
    /// `11 {1: 0}` (meaning unknown; the real launcher's value).
    #[prost(message, optional, tag = "11")]
    pub unknown11: Option<InitInts>,
    /// `12: 0` (meaning unknown).
    #[prost(uint32, optional, tag = "12")]
    pub unknown12: Option<u32>,
    /// `14 {1: 0}` (meaning unknown).
    #[prost(message, optional, tag = "14")]
    pub unknown14: Option<InitInts>,
    /// `15 {1: enabled, 2: injection method}`: `Overlay {enabled, injectionMethod}` ([`OverlayInjectionMethod`]).
    #[prost(message, optional, tag = "15")]
    pub overlay: Option<InitInts>,
    /// `17 {1: "<launcher dir>/savegames/<Account.1>/<product id>/"}`: where the game keeps its saves.
    #[prost(message, optional, tag = "17")]
    pub savegames: Option<InitSavegames>,
    /// `18 {2: 1}`: `FriendInit {1: friendList, 2: isAvailable}`. The SDK logs an error without it; the list is empty
    /// (the game asks for friends itself once `friends_service` is up, after `InitReq`).
    #[prost(message, optional, tag = "18")]
    pub friend_init: Option<FriendInit>,
    /// `19 {1: 1, 2: 0}` (meaning unknown).
    #[prost(message, optional, tag = "19")]
    pub unknown19: Option<InitInts>,
    /// `20 {2: 1}` (meaning unknown).
    #[prost(message, optional, tag = "20")]
    pub unknown20: Option<InitInts>,
    /// `22 {1: <the game's UbiServices application id>}`.
    #[prost(message, optional, tag = "22")]
    pub app: Option<InitApp>,
    /// `23 {}`: `CrossBootInit {1: launchParams}`, empty (the SDK logs an error without it).
    #[prost(message, optional, tag = "23")]
    pub cross_boot_init: Option<CrossBootInit>,
}

/// `InitRsp.18`.
#[derive(Clone, PartialEq, Message)]
pub struct FriendInit {
    #[prost(string, repeated, tag = "1")]
    pub friend_list: Vec<String>,
    #[prost(bool, optional, tag = "2")]
    pub is_available: Option<bool>,
}

/// `InitRsp.23` (no launch parameters: no cross-boot).
#[derive(Clone, PartialEq, Message)]
pub struct CrossBootInit {}

/// `InitRsp.22`.
#[derive(Clone, PartialEq, Message)]
pub struct InitApp {
    #[prost(string, tag = "1")]
    pub app_id: String,
}

/// `InitRsp.17`.
#[derive(Clone, PartialEq, Message)]
pub struct InitSavegames {
    /// Forward slashes and a trailing slash, as the real launcher writes it.
    #[prost(string, tag = "1")]
    pub path: String,
}

/// The small `{1: int, 2: int}` messages in `InitRsp` 11–20; zeros are written explicitly, as captured.
#[derive(Clone, PartialEq, Message)]
pub struct InitInts {
    #[prost(uint32, optional, tag = "1")]
    pub a: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub b: Option<u32>,
}

impl InitInts {
    pub fn new(a: Option<u32>, b: Option<u32>) -> Self {
        Self { a, b }
    }
}

/// `InitRsp.17`'s path: `<launcher dir>/savegames/<account id>/<product id>/` with forward slashes and a trailing slash,
/// like the real launcher. `None` unless `account_id` is a plain id (letters, digits, `-`), so it can't escape.
pub fn savegame_dir(launcher_dir: &std::path::Path, account_id: &str, product_id: u32) -> Option<String> {
    if account_id.is_empty() || !account_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    let dir = launcher_dir.to_string_lossy().replace('\\', "/");
    let dir = dir.strip_prefix("//?/").unwrap_or(&dir).trim_end_matches('/');
    Some(format!("{dir}/savegames/{account_id}/{product_id}/"))
}

impl InitRsp {
    /// A successful init for `product_id`; the base product gets the empty CD-key entry the real launcher sends.
    pub fn new(account: Account, product_id: u32, owned_products: Vec<u32>, ticket: String) -> Self {
        Self {
            result: 1,
            account: Some(account),
            unknown3: 1,
            product_id,
            owned_products,
            cd_keys: vec![CdKeyEntry { product_id, cd_key: String::new() }],
            unknown7: 0,
            ticket,
            unknown9: Vec::new(),
            unknown11: Some(InitInts::new(Some(0), None)),
            unknown12: Some(0),
            unknown14: Some(InitInts::new(Some(0), None)),
            overlay: Some(Self::overlay_ints(OverlayInjectionMethod::Sdk)),
            savegames: None,
            friend_init: Some(FriendInit { friend_list: Vec::new(), is_available: Some(true) }),
            unknown19: Some(InitInts::new(Some(1), Some(0))),
            unknown20: Some(InitInts::new(None, Some(1))),
            app: None,
            cross_boot_init: Some(CrossBootInit {}),
        }
    }

    fn overlay_ints(m: OverlayInjectionMethod) -> InitInts {
        InitInts::new(Some(u32::from(m.enabled())), Some(m.wire()))
    }

    /// Sets `15 {1: enabled, 2: method}` (the same method the game starter and process registration were told).
    pub fn with_overlay(mut self, m: OverlayInjectionMethod) -> Self {
        self.overlay = Some(Self::overlay_ints(m));
        self
    }

    /// Adds `22 {1: app_id}` (the real launcher sends the game's UbiServices application id there).
    pub fn with_app_id(mut self, app_id: Option<&str>) -> Self {
        self.app = app_id.map(|a| InitApp { app_id: a.to_owned() });
        self
    }

    /// Adds `17 {1: path}`, the savegame directory (see [`savegame_dir`]).
    pub fn with_savegames(mut self, path: Option<String>) -> Self {
        self.savegames = path.map(|path| InitSavegames { path });
        self
    }
}

impl fmt::Debug for InitRsp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InitRsp")
            .field("result", &self.result)
            .field("account", &self.account)
            .field("product_id", &self.product_id)
            .field("owned_products", &self.owned_products)
            .field("cd_keys", &self.cd_keys)
            .field("ticket", &redact(&self.ticket))
            .field("unknown9", &self.unknown9)
            .field("savegames", &self.savegames.is_some())
            .field("app", &self.app)
            .finish_non_exhaustive()
    }
}

/// `1.2 {1: accountId, 2: username, 3: nameOnPlatform, 4: email, 5: password, 6: country}`
/// (confirmed from `proto_uplaydll/UplayDll.proto` embedded in `uplay_r264.dll`).
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct Account {
    #[prost(string, tag = "1")]
    pub profile_id: String,
    #[prost(string, tag = "2")]
    pub username: String,
    #[prost(string, tag = "3")]
    pub display_name: String,
    #[prost(string, tag = "4")]
    pub email: String,
    #[prost(string, tag = "5")]
    pub alt_name: String,
    #[prost(string, tag = "6")]
    pub country: String,
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Account")
            .field("profile_id", &self.profile_id)
            .field("display_name", &self.display_name)
            .field("username", &self.username)
            .field("email", &redact(&self.email))
            .field("country", &self.country)
            .finish_non_exhaustive()
    }
}

/// `1.6 {1: product id, 2: CD key}` — key is encoded even when empty.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct CdKeyEntry {
    #[prost(uint32, required, tag = "1")]
    pub product_id: u32,
    #[prost(string, required, tag = "2")]
    pub cd_key: String,
}

impl fmt::Debug for CdKeyEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CdKeyEntry({}, {})", self.product_id, redact(&self.cd_key))
    }
}

/// `1.9 {1: id, 2: 0}` — meaning unknown.
#[derive(Clone, PartialEq, Message)]
pub struct InitExtra {
    #[prost(uint32, required, tag = "1")]
    pub id: u32,
    #[prost(uint32, required, tag = "2")]
    pub value: u32,
}

/// `15 {1 {1: req_id, 2: result, 3: [products]}}`
#[derive(Clone, PartialEq, Message)]
pub struct ProductRsp {
    #[prost(message, optional, tag = "1")]
    pub list: Option<ProductList>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ProductList {
    #[prost(uint32, required, tag = "1")]
    pub req_id: u32,
    #[prost(uint32, required, tag = "2")]
    pub result: u32,
    #[prost(message, repeated, tag = "3")]
    pub products: Vec<ProductEntry>,
}

/// `{1: product id, 2: type, 3, 4, 5, 6}`; presence varies per product, so all but the id are optional.
#[derive(Clone, PartialEq, Message)]
pub struct ProductEntry {
    #[prost(uint32, required, tag = "1")]
    pub product_id: u32,
    #[prost(uint32, optional, tag = "2")]
    pub kind: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    pub unknown3: Option<u32>,
    #[prost(uint32, optional, tag = "4")]
    pub unknown4: Option<u32>,
    #[prost(uint32, optional, tag = "5")]
    pub unknown5: Option<u32>,
    #[prost(uint32, optional, tag = "6")]
    pub unknown6: Option<u32>,
}

impl ProductEntry {
    /// The base game's entry as captured: `{1: id, 2: 1, 3: 1, 4: 3, 6: 1}`.
    pub fn base_game(product_id: u32) -> Self {
        Self {
            product_id,
            kind: Some(1),
            unknown3: Some(1),
            unknown4: Some(3),
            unknown5: None,
            unknown6: Some(1),
        }
    }
}

/// `5 {3 {1: req_id, 2: result}}`
#[derive(Clone, PartialEq, Message)]
pub struct OverlayRsp {
    #[prost(message, optional, tag = "3")]
    pub body: Option<OverlayRspBody>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OverlayRspBody {
    #[prost(uint32, required, tag = "1")]
    pub req_id: u32,
    #[prost(uint32, required, tag = "2")]
    pub result: u32,
}

/// `IpcRsp.6`: either the reply to `OverlayShowReq` (`6.1`) or an unprompted state push (`6.7`).
#[derive(Clone, PartialEq, Message)]
pub struct OverlayRspMsg {
    #[prost(message, optional, tag = "1")]
    pub show: Option<OverlayShowRsp>,
    /// `6`: `OverlayShowFriendSelectionRsp` ([`crate::social`]).
    #[prost(message, optional, tag = "6")]
    pub friend_selection: Option<crate::social::OverlayShowFriendSelectionRsp>,
    #[prost(message, optional, tag = "7")]
    pub state_changed: Option<OverlayStateChangedPush>,
}

/// `6 {1 {1: req_id, 2: result}}`, result `1` = ok (`32080a060880803c1001`).
pub type OverlayShowRsp = OverlayRspBody;

/// `6 {7 {1: state}}`: [`OVERLAY_STATE_SHOWING`] (`32043a020802`) or [`OVERLAY_STATE_HIDDEN`] (`32043a020803`),
/// sent to every open `uplay_ipc` connection.
#[derive(Clone, PartialEq, Message)]
pub struct OverlayStateChangedPush {
    #[prost(uint32, required, tag = "1")]
    pub state: u32,
}

/// `14 {1 {1: req_id, 2: result, 3: [store products]}}`, or the unprompted `14 {2: {}}` push.
#[derive(Clone, PartialEq, Message)]
pub struct StoreRsp {
    #[prost(message, optional, tag = "1")]
    pub list: Option<StoreList>,
    #[prost(message, optional, tag = "2")]
    pub push: Option<Empty>,
}

#[derive(Clone, PartialEq, Message)]
pub struct StoreList {
    #[prost(uint32, required, tag = "1")]
    pub req_id: u32,
    #[prost(uint32, required, tag = "2")]
    pub result: u32,
    /// Catalogue entries; daisy-daemon always sends none, so their layout is left opaque.
    #[prost(bytes = "vec", repeated, tag = "3")]
    pub products: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Empty {}

/// `7 {1 {1: req_id, 2: raw pixels, 3: result}}`
#[derive(Clone, PartialEq, Message)]
pub struct AvatarRsp {
    #[prost(message, optional, tag = "1")]
    pub body: Option<AvatarRspBody>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct AvatarRspBody {
    #[prost(uint32, required, tag = "1")]
    pub req_id: u32,
    #[prost(bytes = "vec", required, tag = "2")]
    pub pixels: Vec<u8>,
    #[prost(uint32, required, tag = "3")]
    pub result: u32,
}

impl fmt::Debug for AvatarRspBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AvatarRspBody(req {}, {} bytes, result {})", self.req_id, self.pixels.len(), self.result)
    }
}

impl IpcRsp {
    pub fn init(rsp: InitRsp) -> Self {
        Self { init: Some(rsp), ..Default::default() }
    }

    pub fn product(req_id: u32, products: Vec<ProductEntry>) -> Self {
        Self { product: Some(ProductRsp { list: Some(ProductList { req_id, result: 1, products }) }), ..Default::default() }
    }

    pub fn overlay(req_id: u32) -> Self {
        Self { overlay: Some(OverlayRsp { body: Some(OverlayRspBody { req_id, result: 1 }) }), ..Default::default() }
    }

    /// `6 {1 {1: req_id, 2: 1}}`: the overlay request was accepted.
    pub fn overlay_show(req_id: u32) -> Self {
        Self {
            overlay_v2: Some(OverlayRspMsg { show: Some(OverlayShowRsp { req_id, result: 1 }), ..Default::default() }),
            ..Default::default()
        }
    }

    /// `6 {7 {1: 2|3}}`: the overlay is now showing (`true`) or hidden (`false`).
    pub fn overlay_state(open: bool) -> Self {
        let state = if open { OVERLAY_STATE_SHOWING } else { OVERLAY_STATE_HIDDEN };
        Self {
            overlay_v2: Some(OverlayRspMsg { state_changed: Some(OverlayStateChangedPush { state }), ..Default::default() }),
            ..Default::default()
        }
    }

    /// An empty store catalogue.
    pub fn store(req_id: u32) -> Self {
        Self {
            store: Some(StoreRsp { list: Some(StoreList { req_id, result: 1, products: Vec::new() }), push: None }),
            ..Default::default()
        }
    }

    /// Avatar pixels; result `1` as captured. An empty `pixels` means "no avatar".
    pub fn avatar(req_id: u32, pixels: Vec<u8>) -> Self {
        Self { avatar: Some(AvatarRsp { body: Some(AvatarRspBody { req_id, pixels, result: 1 }) }), ..Default::default() }
    }
}

// ───────────────────────────── raw inspection ─────────────────────────────

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let b = *buf.get(*pos)?;
        *pos += 1;
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// One field: (number, wire type, payload slice for length-delimited / varint value).
enum Field<'a> {
    Varint(u32, u64),
    Bytes(u32, &'a [u8]),
    Other(u32),
}

fn next_field<'a>(buf: &'a [u8], pos: &mut usize) -> Option<Field<'a>> {
    let key = read_varint(buf, pos)?;
    let num = u32::try_from(key >> 3).ok().filter(|n| *n > 0)?;
    match key & 7 {
        0 => Some(Field::Varint(num, read_varint(buf, pos)?)),
        1 => {
            *pos = pos.checked_add(8).filter(|p| *p <= buf.len())?;
            Some(Field::Other(num))
        }
        2 => {
            let len = usize::try_from(read_varint(buf, pos)?).ok()?;
            let end = pos.checked_add(len).filter(|e| *e <= buf.len())?;
            let s = &buf[*pos..end];
            *pos = end;
            Some(Field::Bytes(num, s))
        }
        5 => {
            *pos = pos.checked_add(4).filter(|p| *p <= buf.len())?;
            Some(Field::Other(num))
        }
        _ => None,
    }
}

/// For logging requests we don't understand: the top-level field number, and the request id if one sits at
/// `<sub>.<n>.1` (usually `<sub>.1.1`; the overlay request uses `<sub>.3.1`).
pub fn inspect_unknown_req(raw: &[u8]) -> Option<(u32, Option<u32>)> {
    let mut pos = 0;
    match next_field(raw, &mut pos)? {
        Field::Varint(n, _) | Field::Other(n) => Some((n, None)),
        Field::Bytes(n, sub) => {
            let mut p = 0;
            let mut req_id = None;
            while p < sub.len() && req_id.is_none() {
                match next_field(sub, &mut p) {
                    Some(Field::Bytes(_, child)) => {
                        let mut q = 0;
                        if let Some(Field::Varint(1, v)) = next_field(child, &mut q) {
                            req_id = u32::try_from(v).ok();
                        }
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            Some((n, req_id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    // Byte strings captured on `uplay_ipc_pipe_` (`captures/overlay.jsonl`).
    const SHOW_REQ: &str = "4a080a060880803c1001";
    const SHOW_RSP: &str = "32080a060880803c1001";
    const STATE_SHOWING: &str = "32043a020802";
    const STATE_HIDDEN: &str = "32043a020803";

    #[test]
    fn overlay_show_req_matches_capture() {
        let req = IpcReq::decode(unhex(SHOW_REQ).as_slice()).unwrap();
        let show = req.overlay_show.as_ref().and_then(|w| w.req.clone()).expect("IpcReq.9.1");
        assert_eq!((show.req_id, show.section), (983040, 1));
        assert!(req.init.is_none() && req.overlay.is_none(), "only tag 9 is set");
        let built = IpcReq {
            overlay_show: Some(OverlayShowWrap { req: Some(OverlayShowReq { req_id: 983040, section: 1 }), ..Default::default() }),
            ..Default::default()
        };
        assert_eq!(built.encode_to_vec(), unhex(SHOW_REQ));
    }

    #[test]
    fn overlay_show_rsp_matches_capture() {
        assert_eq!(IpcRsp::overlay_show(983040).encode_to_vec(), unhex(SHOW_RSP));
        let rsp = IpcRsp::decode(unhex(SHOW_RSP).as_slice()).unwrap();
        assert_eq!(rsp, IpcRsp::overlay_show(983040));
    }

    #[test]
    fn overlay_state_pushes_match_capture() {
        assert_eq!(IpcRsp::overlay_state(true).encode_to_vec(), unhex(STATE_SHOWING));
        assert_eq!(IpcRsp::overlay_state(false).encode_to_vec(), unhex(STATE_HIDDEN));
        let push = |hex| IpcRsp::decode(unhex(hex).as_slice()).unwrap().overlay_v2.unwrap().state_changed.unwrap().state;
        assert_eq!(push(STATE_SHOWING), OVERLAY_STATE_SHOWING);
        assert_eq!(push(STATE_HIDDEN), OVERLAY_STATE_HIDDEN);
    }

    #[test]
    fn legacy_overlay_tags_8_and_5_unchanged() {
        // `8 {3 {1: 786432, 2: 6}}` → `5 {3 {1: 786432, 2: 1}}`, as before tag 9/6 existed.
        let req = IpcReq { overlay: Some(OverlayReq { body: Some(OverlayReqBody { req_id: 786432, kind: 6 }) }), ..Default::default() };
        assert_eq!(req.encode_to_vec(), unhex("42081a06088080301006"));
        assert_eq!(IpcRsp::overlay(786432).encode_to_vec(), unhex("2a081a06088080301001"));
        assert!(IpcReq::decode(req.encode_to_vec().as_slice()).unwrap().overlay_show.is_none());
    }
}
