//! Minimal demux (`dmx.upc.ubisoft.com:443`) client: just enough to get the game ticket for `InitRsp.8` and Denuvo's
//! game token for `uplay_aux_ipc_pipe_`.
//!
//! Captured from the real `upc.exe` (see `docs/protocol.md`). Every message is a u32-BE length-prefixed protobuf
//! over TLS, in both directions:
//!
//! 1. push `2 {4 {1: 13423}}` (client version);
//! 2. request `1 {1: 0, 2 {1 {3: <UbiServices ticket>}, 2: "uplay_pc", 4: 0}}` → response `1 {1: 0, 2 {1: 1}}`;
//! 3. request `1 {1: 1, 3 {2: "ownership_service"}}` → response `1 {1: 1, 3 {1: <connection id>, 2: 1}}`;
//! 4. service data `2 {1 {1: <connection id>, 2: <payload>}}`, where the payload is itself u32-BE framed protobuf.
//!
//! On `ownership_service` we replay the real launcher's state machine, waiting for each answer:
//!
//! 1. `InitializeReq` `1 {1: 1, 2 {2: 1, 3: 7, 5: 0}}` → `1 {1: 1, 2 {1: 1, 2: <owned games>…}}` (≈140 KB);
//! 2. for a Steam launch, the Steam proof `1 {1: 2, 19 {1: <22.7 ticket>, 2: 0, 3 {1: <Steam app id>, 2: <22.9 hex>,
//!    3: <SteamID>}}, 30: <UbiServices ticket>, 31: <session id>}` → `1 {1: 2, 18 {1: 1}}`;
//! 3. the game ticket `1 {1: 3, 14 {1: product, 2: 0, 3: product}, 30: <UbiServices ticket>, 31: <session id>}` →
//!    `1 {1: 3, 13 {1: 1, 2: <game ticket>}}`.
//!
//! Denuvo activation (`uplay_aux_ipc_pipe_`'s `GetCachedOrFreshTokenReq`, captured cold-cache for UNO in
//! `captures/uno-denuvo-cold.jsonl`) also opens `denuvo_service`:
//!
//! 1. on `ownership_service`, `GetOwnershipToken` `1 {1: id, 28 {1: product}, 30: <UbiServices ticket>, 31: <session id>}`
//!    → `1 {1: id, 27 {1: 1, 2: <ownership token, a JWE>, 3: <expiry, unix seconds>}}`;
//! 2. on `denuvo_service`, `1 {1: 1, 2 {1: <ownership token>, 2: <Denuvo request token>}}` →
//!    `1 {1: 1, 3 {1: <game token>}}`.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::auth::{AccountSession, SteamTickets};
use crate::framing::{read_frame, write_frame};
use crate::proto::redact;
use crate::uplay_aux::{ActivationError, BurnTicket, DenuvoProvider, ErrorType, GameToken, OperationResult, TokenRequest};
use crate::MAX_FRAME_LEN;

pub const DMX_HOST: &str = "dmx.upc.ubisoft.com";
pub const DMX_PORT: u16 = 443;
/// The launcher build the real client reports (Ubisoft Connect 175.2, build 13423).
pub const CLIENT_VERSION: u32 = 13423;
pub const CLIENT_ID: &str = "uplay_pc";
pub const OWNERSHIP_SERVICE: &str = "ownership_service";
pub const DENUVO_SERVICE: &str = "denuvo_service";
pub const DOWNLOAD_SERVICE: &str = "download_service";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

// ───────────────────────────── outer demux messages ─────────────────────────────
// Optional scalars so explicit zeros (`1: 0`, `4: 0`) are written exactly as the real client writes them.

#[derive(Clone, PartialEq, Message)]
pub struct Upstream {
    #[prost(message, optional, tag = "1")]
    pub request: Option<Req>,
    #[prost(message, optional, tag = "2")]
    pub push: Option<Push>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Downstream {
    #[prost(message, optional, tag = "1")]
    pub response: Option<Rsp>,
    #[prost(message, optional, tag = "2")]
    pub push: Option<Push>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Req {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub authenticate: Option<AuthenticateReq>,
    #[prost(message, optional, tag = "3")]
    pub open_connection: Option<OpenConnectionReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Rsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub authenticate: Option<AuthenticateRsp>,
    #[prost(message, optional, tag = "3")]
    pub open_connection: Option<OpenConnectionRsp>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct AuthenticateReq {
    #[prost(message, optional, tag = "1")]
    pub token: Option<Token>,
    #[prost(string, optional, tag = "2")]
    pub client_id: Option<String>,
    #[prost(uint32, optional, tag = "4")]
    pub unknown4: Option<u32>,
}

impl fmt::Debug for AuthenticateReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthenticateReq").field("client_id", &self.client_id).finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct Token {
    /// `3`: the UbiServices (launcher) ticket.
    #[prost(string, optional, tag = "3")]
    pub ubi_ticket: Option<String>,
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthenticateRsp {
    #[prost(uint32, optional, tag = "1")]
    pub success: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OpenConnectionReq {
    #[prost(string, optional, tag = "2")]
    pub service_name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OpenConnectionRsp {
    #[prost(uint32, optional, tag = "1")]
    pub connection_id: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub success: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Push {
    #[prost(message, optional, tag = "1")]
    pub data: Option<DataMessage>,
    #[prost(message, optional, tag = "4")]
    pub client_version: Option<ClientVersion>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct DataMessage {
    #[prost(uint32, optional, tag = "1")]
    pub connection_id: Option<u32>,
    /// u32-BE framed service protobuf.
    #[prost(bytes = "vec", optional, tag = "2")]
    pub data: Option<Vec<u8>>,
}

impl fmt::Debug for DataMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataMessage")
            .field("connection_id", &self.connection_id)
            .field("len", &self.data.as_ref().map(Vec::len))
            .finish()
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct ClientVersion {
    #[prost(uint32, optional, tag = "1")]
    pub version: Option<u32>,
}

// ───────────────────────────── ownership_service messages ─────────────────────────────

#[derive(Clone, PartialEq, Message)]
pub struct OwnershipUpstream {
    #[prost(message, optional, tag = "1")]
    pub request: Option<OwnershipReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OwnershipDownstream {
    #[prost(message, optional, tag = "1")]
    pub response: Option<OwnershipRsp>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct OwnershipReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub initialize: Option<InitializeReq>,
    #[prost(message, optional, tag = "14")]
    pub game_ticket: Option<GameTicketReq>,
    #[prost(message, optional, tag = "19")]
    pub steam_ownership: Option<SteamOwnershipReq>,
    /// `28 {1: product}`: `GetOwnershipToken` (Denuvo activation).
    #[prost(message, optional, tag = "28")]
    pub ownership_token: Option<OwnershipTokenReq>,
    /// `30`: the UbiServices (launcher) ticket.
    #[prost(string, optional, tag = "30")]
    pub ubi_ticket: Option<String>,
    /// `31`: the UbiServices session id.
    #[prost(string, optional, tag = "31")]
    pub ubi_session_id: Option<String>,
}

impl fmt::Debug for OwnershipReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnershipReq")
            .field("request_id", &self.request_id)
            .field("initialize", &self.initialize)
            .field("game_ticket", &self.game_ticket)
            .field("steam_ownership", &self.steam_ownership)
            .field("ownership_token", &self.ownership_token)
            .finish_non_exhaustive()
    }
}

/// `19 {1: <22.7 base64 Steam ticket>, 2: 0, 3 {…}}`: the Steam proof a Steam-launched game's owner sends.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct SteamOwnershipReq {
    #[prost(string, optional, tag = "1")]
    pub steam_ticket: Option<String>,
    #[prost(uint32, optional, tag = "2")]
    pub unknown2: Option<u32>,
    #[prost(message, optional, tag = "3")]
    pub steam: Option<SteamSessionProof>,
}

impl fmt::Debug for SteamOwnershipReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SteamOwnershipReq")
            .field("steam_ticket_len", &self.steam_ticket.as_ref().map(String::len))
            .field("steam", &self.steam)
            .finish()
    }
}

/// `19.3 {1: Steam app id, 2: <22.9 hex session ticket>, 3: <SteamID as decimal string>}`.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct SteamSessionProof {
    #[prost(uint32, optional, tag = "1")]
    pub app_id: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub session_ticket_hex: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub steam_id: Option<String>,
}

impl fmt::Debug for SteamSessionProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SteamSessionProof")
            .field("app_id", &self.app_id)
            .field("session_ticket_len", &self.session_ticket_hex.as_ref().map(String::len))
            .finish_non_exhaustive()
    }
}

/// `2 {2: 1, 3: 7, 5: 0}` as the real launcher sends it (meaning of the fields unknown).
#[derive(Clone, PartialEq, Message)]
pub struct InitializeReq {
    #[prost(uint32, optional, tag = "2")]
    pub unknown2: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    pub unknown3: Option<u32>,
    #[prost(uint32, optional, tag = "5")]
    pub unknown5: Option<u32>,
}

/// `14 {1: product, 2: 0, 3: product}`.
#[derive(Clone, PartialEq, Message)]
pub struct GameTicketReq {
    #[prost(uint32, optional, tag = "1")]
    pub product_id: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub unknown2: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    pub product_id_2: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OwnershipRsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    /// `2 {1: result, 2: <owned games>, …}`.
    #[prost(message, optional, tag = "2")]
    pub initialize: Option<InitializeRsp>,
    #[prost(message, optional, tag = "13")]
    pub game_ticket: Option<GameTicketRsp>,
    /// `18 {1: result}`.
    #[prost(message, optional, tag = "18")]
    pub steam_ownership: Option<ResultRsp>,
    #[prost(message, optional, tag = "27")]
    pub ownership_token: Option<OwnershipTokenRsp>,
}

/// `28 {1: product}`.
#[derive(Clone, PartialEq, Message)]
pub struct OwnershipTokenReq {
    #[prost(uint32, optional, tag = "1")]
    pub product_id: Option<u32>,
}

/// `27 {1: result (1 = ok), 2: ownership token (a JWE, ≈960 chars), 3: expiry (unix seconds; 15 min after issue)}`.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct OwnershipTokenRsp {
    #[prost(uint32, optional, tag = "1")]
    pub result: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub token: Option<String>,
    #[prost(uint64, optional, tag = "3")]
    pub expiration: Option<u64>,
}

impl fmt::Debug for OwnershipTokenRsp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnershipTokenRsp")
            .field("result", &self.result)
            .field("token_len", &self.token.as_ref().map(String::len))
            .field("expiration", &self.expiration)
            .finish()
    }
}

// ───────────────────────────── denuvo_service messages ─────────────────────────────

#[derive(Clone, PartialEq, Message)]
pub struct DenuvoUpstream {
    #[prost(message, optional, tag = "1")]
    pub request: Option<DenuvoReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct DenuvoDownstream {
    #[prost(message, optional, tag = "1")]
    pub response: Option<DenuvoRsp>,
}

#[derive(Clone, PartialEq, Message)]
pub struct DenuvoReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub game_token: Option<DenuvoGameTokenReq>,
}

/// `2 {1: <ownership token>, 2: <Denuvo request token>}`.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct DenuvoGameTokenReq {
    #[prost(string, optional, tag = "1")]
    pub ownership_token: Option<String>,
    /// `uplay_aux`'s `GetCachedOrFreshTokenReq.requestToken`, passed through unchanged (1704 printable bytes for UNO).
    #[prost(bytes = "vec", optional, tag = "2")]
    pub request_token: Option<Vec<u8>>,
}

impl fmt::Debug for DenuvoGameTokenReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DenuvoGameTokenReq")
            .field("ownership_token_len", &self.ownership_token.as_ref().map(String::len))
            .field("request_token_len", &self.request_token.as_ref().map(Vec::len))
            .finish()
    }
}

/// Only field 3 has been seen; the failure layout is unknown.
#[derive(Clone, PartialEq, Message)]
pub struct DenuvoRsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "3")]
    pub game_token: Option<DenuvoGameTokenRsp>,
}

/// `3 {1: <game token>}` (2356 printable bytes for UNO).
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct DenuvoGameTokenRsp {
    #[prost(bytes = "vec", optional, tag = "1")]
    pub game_token: Option<Vec<u8>>,
}

impl fmt::Debug for DenuvoGameTokenRsp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DenuvoGameTokenRsp").field("game_token_len", &self.game_token.as_ref().map(Vec::len)).finish()
    }
}

/// `InitializeRsp` `{1: result, 2: OwnedGames, 3 {…}, 5: 0, 6: 0}`. The owned games (≈140 KB) stay raw here, so a
/// field we mis-typed in them can never make the whole answer undecodable (and the exchange wait for it forever):
/// [`OwnedGames::decode_lenient`] reads them separately.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct InitializeRsp {
    #[prost(uint32, optional, tag = "1")]
    pub result: Option<u32>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub owned_games: Option<Vec<u8>>,
}

impl fmt::Debug for InitializeRsp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InitializeRsp")
            .field("result", &self.result)
            .field("owned_games_len", &self.owned_games.as_ref().map(Vec::len))
            .finish()
    }
}

/// `InitializeRsp.2`: `{1: OwnedGame}` repeated (413 entries for the captured account).
#[derive(Clone, PartialEq, Message)]
pub struct OwnedGames {
    #[prost(message, repeated, tag = "1")]
    pub games: Vec<OwnedGame>,
}

/// One owned product. Only the fields daisy-daemon reads; their wire types are those of every entry in the capture
/// (`captures/uno-denuvo.jsonl` L41). Strings are `bytes` so invalid UTF-8 can't fail the decode.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct OwnedGame {
    #[prost(uint32, optional, tag = "1")]
    pub product_id: Option<u32>,
    /// `download_id`: the product id the download service and CDN paths use (equal to `product_id` for UNO).
    #[prost(uint32, optional, tag = "5")]
    pub download_id: Option<u32>,
    /// `latest_manifest`: the id (upper-case hex SHA1, 40 chars) of the current build's manifest.
    #[prost(bytes = "vec", optional, tag = "21")]
    pub latest_manifest: Option<Vec<u8>>,
    /// `active_branch_id`.
    #[prost(uint32, optional, tag = "25")]
    pub active_branch_id: Option<u32>,
    /// `locked_by_subscription` (a bool on the wire).
    #[prost(uint32, optional, tag = "37")]
    pub locked_by_subscription: Option<u32>,
    /// `3` for the products a third party activates: Steam copies (Siege's 1843, Watch_Dogs 2's 3619), whose
    /// configuration names `third_party_platform: Steam`; `0` otherwise. Inferred from the capture and a live list.
    #[prost(uint32, optional, tag = "7")]
    pub target_partner: Option<u32>,
    /// The product type: `0` for every product with a `start_game` section (a game), `1` for DLC / ULC / add-ons,
    /// `5`, `8`, `10`, `11` for packages and other entitlements. Inferred, like the fields below.
    #[prost(uint32, optional, tag = "8")]
    pub product_type: Option<u32>,
    /// `3` for released products, `1` for test servers; absent on most non-game entries.
    #[prost(uint32, optional, tag = "13")]
    pub state: Option<u32>,
    /// `1` when the account owns the product. Absent on entitlements it doesn't (in the live list: a shut-down
    /// free-to-play game that still has a `start_game` section).
    #[prost(uint32, optional, tag = "20")]
    pub owned: Option<u32>,
    /// The product's configuration, a multi-line YAML document (1963 bytes for UNO).
    #[prost(bytes = "vec", optional, tag = "17")]
    pub configuration: Option<Vec<u8>>,
    /// A UUID: the UbiServices space or app id (which one is not confirmed; the capture redacts UUIDs).
    #[prost(bytes = "vec", optional, tag = "30")]
    pub uuid30: Option<Vec<u8>>,
    /// A UUID: the UbiServices app id, if the community ownership schema is right (`ubiservices_app_id = 31`).
    #[prost(bytes = "vec", optional, tag = "31")]
    pub uuid31: Option<Vec<u8>>,
}

impl fmt::Debug for OwnedGame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedGame")
            .field("product_id", &self.product_id)
            .field("product_type", &self.product_type)
            .field("owned", &self.owned)
            .field("configuration_len", &self.configuration.as_ref().map(Vec::len))
            .finish_non_exhaustive()
    }
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() })
}

/// The first `app_id: <uuid>` in a product configuration YAML (quoted or not, at any indentation).
pub fn yaml_app_id(config: &str) -> Option<String> {
    config.lines().find_map(|line| {
        let v = line.trim_start().strip_prefix("app_id:")?;
        let v = v.split('#').next()?.trim().trim_matches(|c| c == '"' || c == '\'');
        is_uuid(v).then(|| v.to_ascii_lowercase())
    })
}

/// Where a game's UbiServices app id came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppIdSource {
    /// `app_id:` in the product's configuration YAML (`OwnedGame.17`).
    Configuration,
    /// `OwnedGame.31`, inferred to be the app id (not confirmed against a capture).
    Field31,
}

impl OwnedGame {
    /// `latest_manifest` as an upper-case 40-hex id, if it is one.
    pub fn latest_manifest_id(&self) -> Option<String> {
        let s = String::from_utf8_lossy(self.latest_manifest.as_deref()?).trim().to_ascii_uppercase();
        (s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())).then_some(s)
    }

    /// The id the download service and the CDN use for this product: `download_id`, else `product_id`.
    pub fn download_product_id(&self) -> Option<u32> {
        self.download_id.filter(|&d| d != 0).or(self.product_id)
    }

    /// The game's UbiServices app id: the configuration's `app_id:`, else field 31.
    pub fn app_id(&self) -> Option<(String, AppIdSource)> {
        let config = self.configuration.as_deref().map(String::from_utf8_lossy);
        if let Some(id) = config.as_deref().and_then(yaml_app_id) {
            return Some((id, AppIdSource::Configuration));
        }
        let f31 = self.uuid31.as_deref().map(String::from_utf8_lossy)?;
        is_uuid(&f31).then(|| (f31.to_ascii_lowercase(), AppIdSource::Field31))
    }
}

impl OwnedGames {
    /// `None` (logged) if the list doesn't decode.
    pub fn decode_lenient(raw: &[u8]) -> Option<Self> {
        match Self::decode(raw) {
            Ok(g) => Some(g),
            Err(e) => {
                tracing::warn!(error = %e, len = raw.len(), "demux: cannot read the owned games list");
                None
            }
        }
    }

    /// The UbiServices app id of `product_id`, if it is owned and has one.
    pub fn app_id(&self, product_id: u32) -> Option<(String, AppIdSource)> {
        let game = self.games.iter().find(|g| g.product_id == Some(product_id))?;
        let found = game.app_id();
        let uuid = |v: &Option<Vec<u8>>| v.as_deref().map(|b| String::from_utf8_lossy(b).into_owned());
        // App and space ids are public identifiers: log both candidates so a live run can confirm field 31.
        tracing::info!(
            product_id,
            app_id = ?found.as_ref().map(|(id, _)| id),
            source = ?found.as_ref().map(|(_, s)| s),
            field30 = ?uuid(&game.uuid30),
            field31 = ?uuid(&game.uuid31),
            "demux: game's UbiServices app id"
        );
        found
    }
}

/// `{1: result (1 = ok)}`; other fields are skipped.
#[derive(Clone, PartialEq, Message)]
pub struct ResultRsp {
    #[prost(uint32, optional, tag = "1")]
    pub result: Option<u32>,
}

/// `13 {1: result (1 = ok), 2: game ticket}`.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct GameTicketRsp {
    #[prost(uint32, optional, tag = "1")]
    pub result: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub ticket: Option<String>,
}

impl fmt::Debug for GameTicketRsp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GameTicketRsp")
            .field("result", &self.result)
            .field("ticket_len", &self.ticket.as_ref().map(String::len))
            .finish()
    }
}

// ───────────────────────────── client ─────────────────────────────

/// The game's own UbiServices ticket (`InitRsp.8`), never printed, and the game's UbiServices app id (`InitRsp.22`)
/// when demux's owned-games list gave one.
#[derive(Clone, PartialEq, Eq)]
pub struct GameTicket {
    ticket: String,
    app_id: Option<String>,
}

impl GameTicket {
    pub fn new(ticket: impl Into<String>) -> Self {
        Self { ticket: ticket.into(), app_id: None }
    }
    pub fn with_app_id(mut self, app_id: Option<String>) -> Self {
        self.app_id = app_id;
        self
    }
    pub fn app_id(&self) -> Option<&str> {
        self.app_id.as_deref()
    }
    pub fn as_str(&self) -> &str {
        &self.ticket
    }
    pub fn len(&self) -> usize {
        self.ticket.len()
    }
    pub fn is_empty(&self) -> bool {
        self.ticket.is_empty()
    }
    pub fn into_string(self) -> String {
        self.ticket
    }
}

impl fmt::Debug for GameTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GameTicket({}, app_id: {:?})", redact(&self.ticket), self.app_id)
    }
}

#[derive(Debug)]
pub enum DmxError {
    /// Connect, TLS or socket failure (no secrets in the message).
    Io(String),
    /// The server closed the connection before answering.
    Closed,
    /// No answer in time; the payload is the last step that completed (see [`step`]).
    TimedOut(&'static str),
    /// Authentication answered without `success: 1`.
    AuthRejected(Option<u32>),
    /// A demux service (`ownership_service`, `denuvo_service`) could not be opened.
    OpenRejected { service: &'static str, success: Option<u32> },
    /// The ticket request was answered without `result: 1` and a ticket.
    TicketRefused { result: Option<u32> },
    /// `GetOwnershipToken` was answered without `result: 1` and a token.
    OwnershipTokenRefused { result: Option<u32> },
    /// `denuvo_service` answered without a game token.
    GameTokenRefused,
    /// A frame that doesn't decode as the expected message.
    Protocol(String),
}

impl fmt::Display for DmxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DmxError::Io(e) => write!(f, "demux connection failed: {e}"),
            DmxError::Closed => write!(f, "demux closed the connection"),
            DmxError::TimedOut(last) => write!(f, "demux timed out; last completed step: {last}"),
            DmxError::AuthRejected(s) => write!(f, "demux rejected authentication (success = {s:?})"),
            DmxError::OpenRejected { service, success } => write!(f, "demux refused to open {service} (success = {success:?})"),
            DmxError::TicketRefused { result } => write!(f, "{OWNERSHIP_SERVICE} refused the game ticket (result = {result:?})"),
            DmxError::OwnershipTokenRefused { result } => {
                write!(f, "{OWNERSHIP_SERVICE} refused the ownership token (result = {result:?})")
            }
            DmxError::GameTokenRefused => write!(f, "{DENUVO_SERVICE} answered without a game token"),
            DmxError::Protocol(e) => write!(f, "demux protocol error: {e}"),
        }
    }
}

impl std::error::Error for DmxError {}

impl From<std::io::Error> for DmxError {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind::*;
        if matches!(e.kind(), UnexpectedEof | BrokenPipe | ConnectionReset | ConnectionAborted) {
            DmxError::Closed
        } else {
            DmxError::Io(e.to_string())
        }
    }
}

/// The steps of a demux exchange, in order. Each is logged at `info` when it completes, and
/// [`DmxError::TimedOut`] carries the last one.
pub mod step {
    pub const NONE: &str = "none (tcp connect pending)";
    pub const TCP: &str = "tcp connected";
    pub const TLS: &str = "tls handshake ok";
    pub const AUTH: &str = "dmx authenticated";
    pub const OPEN: &str = "opened ownership_service";
    pub const INIT: &str = "ownership initialized";
    pub const STEAM: &str = "steam ownership answered";
    pub const TICKET: &str = "got game ticket";
    pub const DENUVO_OPEN: &str = "opened denuvo_service";
    pub const OWNERSHIP_TOKEN: &str = "got ownership token";
    pub const GAME_TOKEN: &str = "got denuvo game token";
    pub const DOWNLOAD_OPEN: &str = "opened download_service";
    pub const DOWNLOAD_INIT: &str = "download_service initialized";
    pub const DOWNLOAD_URLS: &str = "got download urls";
    pub const SERVICE_OPEN: &str = "opened a demux service";
}

/// Records the last completed [`step`], so a timeout can say where the exchange stalled.
#[derive(Clone)]
pub struct Progress {
    last: Arc<Mutex<&'static str>>,
    start: tokio::time::Instant,
}

impl Default for Progress {
    fn default() -> Self {
        Self { last: Arc::new(Mutex::new(step::NONE)), start: tokio::time::Instant::now() }
    }
}

impl Progress {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark `step` done and return the milliseconds since the exchange started (for the log line).
    pub fn done(&self, step: &'static str) -> u64 {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = step;
        self.start.elapsed().as_millis() as u64
    }

    pub fn last(&self) -> &'static str {
        *self.last.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Where `InitRsp.8` comes from: the demux server in production, a fake in tests.
#[async_trait]
pub trait GameTicketProvider: Send + Sync {
    async fn game_ticket(&self, session: &AccountSession, steam: &SteamTickets, product_id: u32) -> Result<GameTicket, DmxError>;
}

/// Where an account's owned products come from: the demux server in production, a fake in tests.
#[async_trait]
pub trait OwnedGamesProvider: Send + Sync {
    async fn owned_games(&self, session: &AccountSession) -> Result<OwnedGames, DmxError>;
}

/// `2 {1 {1: conn, 2: <u32-BE framed m>}}`: `m` as service data on demux connection `conn`.
pub fn service_push<M: Message>(conn: u32, m: &M) -> Upstream {
    let inner = m.encode_to_vec();
    let mut data = Vec::with_capacity(4 + inner.len());
    data.extend_from_slice(&(inner.len() as u32).to_be_bytes());
    data.extend_from_slice(&inner);
    Upstream { request: None, push: Some(Push { data: Some(DataMessage { connection_id: Some(conn), data: Some(data) }), client_version: None }) }
}

/// One demux connection: the stream (owned, or `&mut` borrowed) and the per-service receive buffers.
pub(crate) struct Session<S> {
    stream: S,
    /// Per opened service connection: received bytes that don't yet make a whole service frame.
    pub(crate) inboxes: HashMap<u32, Vec<u8>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    pub(crate) fn new(stream: S) -> Self {
        Self { stream, inboxes: HashMap::new() }
    }

    pub(crate) async fn send<M: Message>(&mut self, m: &M) -> Result<(), DmxError> {
        // `write_frame` flushes, so nothing sits in a TLS buffer while we wait for the answer.
        Ok(write_frame(&mut self.stream, &m.encode_to_vec()).await?)
    }

    async fn next(&mut self) -> Result<Downstream, DmxError> {
        let frame = read_frame(&mut self.stream).await?.ok_or(DmxError::Closed)?;
        Downstream::decode(frame.as_slice()).map_err(|e| DmxError::Protocol(format!("bad demux frame: {e}")))
    }

    /// The response to request `id`, skipping pushes and other responses.
    async fn response(&mut self, id: u32) -> Result<Rsp, DmxError> {
        loop {
            match self.next().await? {
                Downstream { response: Some(r), .. } if r.request_id.unwrap_or(0) == id => return Ok(r),
                other => tracing::debug!(?other, "demux: skipping unrelated message"),
            }
        }
    }

    /// Client version push, then authenticate with the UbiServices ticket (request id 0).
    pub(crate) async fn handshake(&mut self, session: &AccountSession, progress: &Progress) -> Result<(), DmxError> {
        self.send(&Upstream {
            request: None,
            push: Some(Push { data: None, client_version: Some(ClientVersion { version: Some(CLIENT_VERSION) }) }),
        })
        .await?;
        let auth = AuthenticateReq {
            token: Some(Token { ubi_ticket: Some(session.ticket.clone()) }),
            client_id: Some(CLIENT_ID.into()),
            unknown4: Some(0),
        };
        self.send(&Upstream { request: Some(Req { request_id: Some(0), authenticate: Some(auth), open_connection: None }), push: None })
            .await?;
        let success = self.response(0).await?.authenticate.and_then(|a| a.success);
        if success != Some(1) {
            return Err(DmxError::AuthRejected(success));
        }
        let ms = progress.done(step::AUTH);
        tracing::info!(ms, "demux: {}", step::AUTH);
        Ok(())
    }

    /// Open `service` (demux request `req_id`) and return its connection id.
    pub(crate) async fn open(&mut self, req_id: u32, service: &'static str, done: &'static str, progress: &Progress) -> Result<u32, DmxError> {
        let open = OpenConnectionReq { service_name: Some(service.into()) };
        self.send(&Upstream { request: Some(Req { request_id: Some(req_id), authenticate: None, open_connection: Some(open) }), push: None })
            .await?;
        let open = self.response(req_id).await?.open_connection.unwrap_or_default();
        let conn = match (open.success, open.connection_id) {
            (Some(1), Some(c)) => c,
            _ => return Err(DmxError::OpenRejected { service, success: open.success }),
        };
        self.inboxes.insert(conn, Vec::new());
        let ms = progress.done(done);
        tracing::info!(conn_id = conn, ms, "demux: {done}");
        Ok(conn)
    }

    fn take_service_frame(&mut self, conn: u32) -> Result<Option<Vec<u8>>, DmxError> {
        let Some(inbox) = self.inboxes.get_mut(&conn) else { return Ok(None) };
        if inbox.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_be_bytes(inbox[..4].try_into().unwrap()) as usize;
        if n > MAX_FRAME_LEN {
            return Err(DmxError::Protocol(format!("service frame length {n} exceeds limit")));
        }
        if inbox.len() < 4 + n {
            return Ok(None);
        }
        let frame = inbox[4..4 + n].to_vec();
        inbox.drain(..4 + n);
        Ok(Some(frame))
    }

    /// The first service frame on `conn` that `pick` accepts, skipping everything else. Data for the other opened
    /// connections is kept for later.
    pub(crate) async fn service_recv<T>(&mut self, conn: u32, mut pick: impl FnMut(&[u8]) -> Option<T>) -> Result<T, DmxError> {
        loop {
            while let Some(frame) = self.take_service_frame(conn)? {
                match pick(&frame) {
                    Some(t) => return Ok(t),
                    None => tracing::debug!(conn_id = conn, len = frame.len(), "demux: skipping unrelated service message"),
                }
            }
            match self.next().await? {
                Downstream { push: Some(Push { data: Some(d), .. }), .. } => {
                    match d.connection_id.and_then(|c| self.inboxes.get_mut(&c)) {
                        Some(inbox) => inbox.extend_from_slice(d.data.as_deref().unwrap_or_default()),
                        None => tracing::debug!(conn_id = ?d.connection_id, "demux: data for a connection we didn't open"),
                    }
                }
                other => tracing::debug!(?other, "demux: skipping unrelated message"),
            }
        }
    }

    /// Send `req` (tagged `req_id`) on the `ownership_service` connection `conn` and wait for its answer.
    async fn service_call(&mut self, conn: u32, req_id: u32, req: OwnershipReq) -> Result<OwnershipRsp, DmxError> {
        let up = OwnershipUpstream { request: Some(OwnershipReq { request_id: Some(req_id), ..req }) };
        self.send(&service_push(conn, &up)).await?;
        self.service_recv(conn, |f| match OwnershipDownstream::decode(f) {
            Ok(OwnershipDownstream { response: Some(r) }) if r.request_id.unwrap_or(0) == req_id => Some(r),
            _ => None,
        })
        .await
    }

    /// Send `req` (tagged `req_id`) on the `denuvo_service` connection `conn` and wait for its answer.
    async fn denuvo_call(&mut self, conn: u32, req_id: u32, req: DenuvoReq) -> Result<DenuvoRsp, DmxError> {
        let up = DenuvoUpstream { request: Some(DenuvoReq { request_id: Some(req_id), ..req }) };
        self.send(&service_push(conn, &up)).await?;
        self.service_recv(conn, |f| match DenuvoDownstream::decode(f) {
            Ok(DenuvoDownstream { response: Some(r) }) if r.request_id.unwrap_or(0) == req_id => Some(r),
            _ => None,
        })
        .await
    }

    /// `InitializeReq` on `ownership_service`, as the real launcher sends it first: `2 {2: 1, 3: 7, 5: 0}`.
    async fn initialize(&mut self, conn: u32, req_id: u32, progress: &Progress) -> Result<InitializeRsp, DmxError> {
        let init = OwnershipReq {
            initialize: Some(InitializeReq { unknown2: Some(1), unknown3: Some(7), unknown5: Some(0) }),
            ..Default::default()
        };
        let rsp = self.service_call(conn, req_id, init).await?.initialize.unwrap_or_default();
        let ms = progress.done(step::INIT);
        tracing::info!(result = ?rsp.result, ms, "demux: {}", step::INIT);
        Ok(rsp)
    }
}

/// `req` with the UbiServices ticket (`30`) and session id (`31`) every authenticated ownership request carries.
fn with_ubi(session: &AccountSession, req: OwnershipReq) -> OwnershipReq {
    OwnershipReq { ubi_ticket: Some(session.ticket.clone()), ubi_session_id: Some(session.session_id.clone()), ..req }
}

/// `19 {…}` from the `game_start` Steam block, if it carried everything the launcher sends.
fn steam_ownership(steam: &SteamTickets) -> Option<SteamOwnershipReq> {
    let ticket = steam.ticket_b64.as_deref().filter(|t| !t.is_empty())?;
    let hex = steam.session_ticket_hex.as_deref().filter(|t| !t.is_empty())?;
    if steam.steam_id.is_empty() || steam.app_id == 0 {
        return None;
    }
    Some(SteamOwnershipReq {
        steam_ticket: Some(ticket.to_owned()),
        unknown2: Some(0),
        steam: Some(SteamSessionProof {
            app_id: Some(steam.app_id),
            session_ticket_hex: Some(hex.to_owned()),
            steam_id: Some(steam.steam_id.clone()),
        }),
    })
}

/// Run the demux exchange on an already-connected (TLS) stream and return the game ticket for `product_id`.
pub async fn fetch_game_ticket<S>(
    stream: &mut S,
    session: &AccountSession,
    steam: &SteamTickets,
    product_id: u32,
    progress: &Progress,
) -> Result<GameTicket, DmxError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut s = Session::new(stream);
    s.handshake(session, progress).await?;
    let conn = s.open(1, OWNERSHIP_SERVICE, step::OPEN, progress).await?;
    // The ids below are the real launcher's: 1 = Initialize, 2 = Steam proof, 3 = game ticket.
    let init = s.initialize(conn, 1, progress).await?;
    let app_id = init
        .owned_games
        .as_deref()
        .and_then(OwnedGames::decode_lenient)
        .and_then(|g| g.app_id(product_id))
        .map(|(id, _)| id);
    match steam_ownership(steam) {
        Some(proof) => {
            let req = with_ubi(session, OwnershipReq { steam_ownership: Some(proof), ..Default::default() });
            let r = s.service_call(conn, 2, req).await?.steam_ownership.and_then(|o| o.result);
            if r != Some(1) {
                tracing::warn!(result = ?r, "demux: Steam ownership not confirmed; asking for the ticket anyway");
            }
            let ms = progress.done(step::STEAM);
            tracing::info!(result = ?r, ms, "demux: {}", step::STEAM);
        }
        None => tracing::warn!("demux: no Steam proof from game_start (22.7/22.9); skipping that step"),
    }

    let req = with_ubi(session, OwnershipReq {
        game_ticket: Some(GameTicketReq { product_id: Some(product_id), unknown2: Some(0), product_id_2: Some(product_id) }),
        ..Default::default()
    });
    let rsp = s.service_call(conn, 3, req).await?.game_ticket.unwrap_or_default();
    match (rsp.result, rsp.ticket) {
        (Some(1), Some(t)) if !t.is_empty() => {
            let ms = progress.done(step::TICKET);
            tracing::info!(product_id, game_ticket_len = t.len(), ms, "demux: {}", step::TICKET);
            Ok(GameTicket::new(t).with_app_id(app_id))
        }
        (result, _) => Err(DmxError::TicketRefused { result }),
    }
}

/// Run the demux exchange up to `InitializeRsp` on an already-connected (TLS) stream and return the account's owned
/// products: authenticate (request 0), open `ownership_service` (1), `InitializeReq` (ownership 1), exactly as the
/// game-ticket exchange starts. Unlike there, a list that doesn't decode is an error: it is the whole answer.
pub async fn fetch_owned_games<S>(stream: &mut S, session: &AccountSession, progress: &Progress) -> Result<OwnedGames, DmxError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut s = Session::new(stream);
    s.handshake(session, progress).await?;
    let conn = s.open(1, OWNERSHIP_SERVICE, step::OPEN, progress).await?;
    let init = s.initialize(conn, 1, progress).await?;
    if init.result != Some(1) {
        return Err(DmxError::Protocol(format!("InitializeRsp result = {:?}", init.result)));
    }
    let raw = init.owned_games.unwrap_or_default();
    let games = OwnedGames::decode(raw.as_slice())
        .map_err(|e| DmxError::Protocol(format!("owned games list ({} bytes) does not decode: {e}", raw.len())))?;
    tracing::info!(owned = games.games.len(), bytes = raw.len(), "demux: owned games");
    Ok(games)
}

/// Run the Denuvo activation on an already-connected (TLS) stream: an ownership token for `product_id`, then the game
/// token for Denuvo's `request_token` from `denuvo_service`.
///
/// Demux request ids: 0 = authenticate, 1 = open `ownership_service`, 2 = open `denuvo_service`. Ownership ids:
/// 1 = Initialize (the real launcher's connection is always initialized before `GetOwnershipToken`), 2 = the token.
pub async fn fetch_denuvo_token<S>(
    stream: &mut S,
    session: &AccountSession,
    product_id: u32,
    request_token: &[u8],
    progress: &Progress,
) -> Result<Vec<u8>, DmxError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut s = Session::new(stream);
    s.handshake(session, progress).await?;
    let ownership = s.open(1, OWNERSHIP_SERVICE, step::OPEN, progress).await?;
    let denuvo = s.open(2, DENUVO_SERVICE, step::DENUVO_OPEN, progress).await?;
    s.initialize(ownership, 1, progress).await?;

    let req = with_ubi(session, OwnershipReq { ownership_token: Some(OwnershipTokenReq { product_id: Some(product_id) }), ..Default::default() });
    let rsp = s.service_call(ownership, 2, req).await?.ownership_token.unwrap_or_default();
    let ownership_token = match (rsp.result, rsp.token) {
        (Some(1), Some(t)) if !t.is_empty() => t,
        (result, _) => return Err(DmxError::OwnershipTokenRefused { result }),
    };
    let ms = progress.done(step::OWNERSHIP_TOKEN);
    tracing::info!(product_id, token_len = ownership_token.len(), expiration = ?rsp.expiration, ms, "demux: {}", step::OWNERSHIP_TOKEN);

    let req = DenuvoReq {
        request_id: None,
        game_token: Some(DenuvoGameTokenReq { ownership_token: Some(ownership_token), request_token: Some(request_token.to_vec()) }),
    };
    let rsp = s.denuvo_call(denuvo, 1, req).await?;
    match rsp.game_token.and_then(|g| g.game_token) {
        Some(t) if !t.is_empty() => {
            let ms = progress.done(step::GAME_TOKEN);
            tracing::info!(product_id, game_token_len = t.len(), ms, "demux: {}", step::GAME_TOKEN);
            Ok(t)
        }
        _ => Err(DmxError::GameTokenRefused),
    }
}

/// Any demux transport: TLS in production, plain TCP against a local mock in tests.
pub(crate) trait DmxStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> DmxStream for T {}

/// The production provider: a fresh TLS connection to demux per sign-in, closed as soon as the ticket arrives.
#[derive(Clone)]
pub struct DmxClient {
    host: String,
    port: u16,
    tls: Option<tokio_rustls::TlsConnector>,
    timeout: Duration,
}

impl DmxClient {
    /// `dmx.upc.ubisoft.com:443` over TLS (webpki roots).
    pub fn production() -> Self {
        Self::tls(DMX_HOST, DMX_PORT)
    }

    /// TLS to `host:port`, verified against the webpki roots with `host` as the server name.
    pub fn tls(host: impl Into<String>, port: u16) -> Self {
        use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
        let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        // ring, like reqwest here: aws-lc-rs (rustls' post-quantum default) would add a C/cmake build dependency.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        // The server speaks TLS 1.2 only; rustls offers 1.3 and 1.2 and settles on 1.2 (checked live).
        let config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self { host: host.into(), port, tls: Some(tokio_rustls::TlsConnector::from(Arc::new(config))), timeout: DEFAULT_TIMEOUT }
    }

    /// Plain TCP, for tests against a local mock only.
    #[doc(hidden)]
    pub fn plaintext_for_tests(host: impl Into<String>, port: u16) -> Self {
        Self { host: host.into(), port, tls: None, timeout: DEFAULT_TIMEOUT }
    }

    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    /// How long one exchange (or, for the friends service, connecting and initializing) may take.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// TCP (and TLS, unless this is a test client) to demux.
    pub(crate) async fn connect(&self, progress: &Progress) -> Result<Box<dyn DmxStream>, DmxError> {
        let tcp = TcpStream::connect((self.host.as_str(), self.port)).await?;
        tcp.set_nodelay(true).ok();
        let peer = tcp.peer_addr().map(|a| a.to_string()).unwrap_or_default();
        let ms = progress.done(step::TCP);
        tracing::info!(host = %self.host, port = self.port, %peer, ms, "demux: {}", step::TCP);
        let Some(tls) = &self.tls else { return Ok(Box::new(tcp)) };
        let name = tokio_rustls::rustls::pki_types::ServerName::try_from(self.host.clone())
            .map_err(|e| DmxError::Io(format!("bad server name: {e}")))?;
        let stream = tls.connect(name, tcp).await.map_err(|e| DmxError::Io(format!("TLS handshake: {e}")))?;
        let version = stream.get_ref().1.protocol_version();
        let ms = progress.done(step::TLS);
        tracing::info!(?version, ms, "demux: {}", step::TLS);
        Ok(Box::new(stream))
    }

    async fn run(&self, session: &AccountSession, steam: &SteamTickets, product_id: u32, progress: &Progress) -> Result<GameTicket, DmxError> {
        let mut stream = self.connect(progress).await?;
        let r = fetch_game_ticket(&mut stream, session, steam, product_id, progress).await;
        stream.shutdown().await.ok();
        r
    }

    /// A long-lived, authenticated demux connection (for the download service), within the timeout.
    pub async fn session(&self, account: &AccountSession) -> Result<DmxSession, DmxError> {
        let progress = Progress::new();
        let run = async {
            let stream = self.connect(&progress).await?;
            let mut s = Session::new(stream);
            s.handshake(account, &progress).await?;
            Ok::<_, DmxError>(s)
        };
        let s = match tokio::time::timeout(self.timeout, run).await {
            Ok(r) => r?,
            Err(_) => return Err(DmxError::TimedOut(progress.last())),
        };
        Ok(DmxSession { s, account: account.clone(), next_req: 1, ownership: None, timeout: self.timeout, progress })
    }

    /// Denuvo's game token for `request_token` ([`fetch_denuvo_token`] on a fresh connection), within the timeout.
    pub async fn denuvo_token(&self, session: &AccountSession, product_id: u32, request_token: &[u8]) -> Result<Vec<u8>, DmxError> {
        let progress = Progress::new();
        let run = async {
            let mut stream = self.connect(&progress).await?;
            let r = fetch_denuvo_token(&mut stream, session, product_id, request_token, &progress).await;
            stream.shutdown().await.ok();
            r
        };
        match tokio::time::timeout(self.timeout, run).await {
            Ok(r) => r,
            Err(_) => Err(DmxError::TimedOut(progress.last())),
        }
    }
}

/// An ownership token (`GetOwnershipToken`, `ownership_service` 28 → 27): what `download_service` and
/// `denuvo_service` take as proof of ownership. Valid for about 15 minutes.
#[derive(Clone, PartialEq, Eq)]
pub struct OwnershipToken {
    pub token: String,
    /// Unix seconds.
    pub expiration: Option<u64>,
}

impl fmt::Debug for OwnershipToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnershipToken").field("token_len", &self.token.len()).field("expiration", &self.expiration).finish()
    }
}

/// An authenticated demux connection kept open across several exchanges ([`DmxClient::session`]): services are
/// opened on demand and stay open. Request ids count up from 1 per connection, as the real launcher's do; every
/// call is bounded by the client's timeout.
pub struct DmxSession {
    s: Session<Box<dyn DmxStream>>,
    account: AccountSession,
    next_req: u32,
    /// `ownership_service`: connection id, the next ownership request id, and the owned games from its `Initialize`.
    ownership: Option<(u32, u32, OwnedGames)>,
    timeout: Duration,
    progress: Progress,
}

impl DmxSession {
    /// Open `service` and return its connection id.
    pub async fn open(&mut self, service: &'static str) -> Result<u32, DmxError> {
        let id = self.next_req;
        self.next_req += 1;
        let done = match service {
            OWNERSHIP_SERVICE => step::OPEN,
            DENUVO_SERVICE => step::DENUVO_OPEN,
            DOWNLOAD_SERVICE => step::DOWNLOAD_OPEN,
            _ => step::SERVICE_OPEN,
        };
        let timeout = self.timeout;
        let progress = self.progress.clone();
        match tokio::time::timeout(timeout, self.s.open(id, service, done, &progress)).await {
            Ok(r) => r,
            Err(_) => Err(DmxError::TimedOut(progress.last())),
        }
    }

    /// Open and initialize `ownership_service` once; later calls reuse it.
    async fn ownership(&mut self) -> Result<u32, DmxError> {
        if let Some((conn, ..)) = self.ownership {
            return Ok(conn);
        }
        let conn = self.open(OWNERSHIP_SERVICE).await?;
        let progress = self.progress.clone();
        let timeout = self.timeout;
        let init = match tokio::time::timeout(timeout, self.s.initialize(conn, 1, &progress)).await {
            Ok(r) => r?,
            Err(_) => return Err(DmxError::TimedOut(progress.last())),
        };
        if init.result != Some(1) {
            return Err(DmxError::Protocol(format!("InitializeRsp result = {:?}", init.result)));
        }
        let raw = init.owned_games.unwrap_or_default();
        let games = OwnedGames::decode(raw.as_slice())
            .map_err(|e| DmxError::Protocol(format!("owned games list ({} bytes) does not decode: {e}", raw.len())))?;
        self.ownership = Some((conn, 2, games));
        Ok(conn)
    }

    /// The account's owned products (`ownership_service` `InitializeRsp`), fetched once per session.
    pub async fn owned_games(&mut self) -> Result<&OwnedGames, DmxError> {
        self.ownership().await?;
        Ok(&self.ownership.as_ref().expect("ownership is initialized").2)
    }

    /// `GetOwnershipToken` for `product_id` (`28 {1: product}` with the UbiServices ticket and session id).
    pub async fn ownership_token(&mut self, product_id: u32) -> Result<OwnershipToken, DmxError> {
        let conn = self.ownership().await?;
        let id = {
            let o = self.ownership.as_mut().expect("ownership is initialized");
            o.1 += 1;
            o.1 - 1
        };
        let req = with_ubi(&self.account, OwnershipReq { ownership_token: Some(OwnershipTokenReq { product_id: Some(product_id) }), ..Default::default() });
        let call = self.s.service_call(conn, id, req);
        let rsp = match tokio::time::timeout(self.timeout, call).await {
            Ok(r) => r?,
            Err(_) => return Err(DmxError::TimedOut(self.progress.last())),
        }
        .ownership_token
        .unwrap_or_default();
        match (rsp.result, rsp.token) {
            (Some(1), Some(token)) if !token.is_empty() => {
                let ms = self.progress.done(step::OWNERSHIP_TOKEN);
                tracing::info!(product_id, token_len = token.len(), expiration = ?rsp.expiration, ms, "demux: {}", step::OWNERSHIP_TOKEN);
                Ok(OwnershipToken { token, expiration: rsp.expiration })
            }
            (result, _) => Err(DmxError::OwnershipTokenRefused { result }),
        }
    }

    /// Send `m` (u32-BE framed) as service data on connection `conn`.
    pub async fn send_service<M: Message>(&mut self, conn: u32, m: &M) -> Result<(), DmxError> {
        let push = service_push(conn, m);
        let timeout = self.timeout;
        match tokio::time::timeout(timeout, self.s.send(&push)).await {
            Ok(r) => r,
            Err(_) => Err(DmxError::TimedOut(self.progress.last())),
        }
    }

    /// The first service frame on `conn` that `pick` accepts (others are skipped), within the timeout.
    pub async fn recv_service<T>(&mut self, conn: u32, pick: impl FnMut(&[u8]) -> Option<T>) -> Result<T, DmxError> {
        let progress = self.progress.clone();
        match tokio::time::timeout(self.timeout, self.s.service_recv(conn, pick)).await {
            Ok(r) => r,
            Err(_) => Err(DmxError::TimedOut(progress.last())),
        }
    }

    /// Mark a step done for timeout reporting and return the milliseconds since the session started.
    pub fn step_done(&self, step: &'static str) -> u64 {
        self.progress.done(step)
    }

    /// Close the connection.
    pub async fn close(mut self) {
        self.s.stream.shutdown().await.ok();
    }
}

#[async_trait]
impl OwnedGamesProvider for DmxClient {
    /// [`fetch_owned_games`] on a fresh connection, within the timeout.
    async fn owned_games(&self, session: &AccountSession) -> Result<OwnedGames, DmxError> {
        let progress = Progress::new();
        let run = async {
            let mut stream = self.connect(&progress).await?;
            let r = fetch_owned_games(&mut stream, session, &progress).await;
            stream.shutdown().await.ok();
            r
        };
        match tokio::time::timeout(self.timeout, run).await {
            Ok(r) => r,
            Err(_) => Err(DmxError::TimedOut(progress.last())),
        }
    }
}

#[async_trait]
impl GameTicketProvider for DmxClient {
    async fn game_ticket(&self, session: &AccountSession, steam: &SteamTickets, product_id: u32) -> Result<GameTicket, DmxError> {
        let progress = Progress::new();
        match tokio::time::timeout(self.timeout, self.run(session, steam, product_id, &progress)).await {
            Ok(r) => r,
            Err(_) => Err(DmxError::TimedOut(progress.last())),
        }
    }
}

/// Denuvo activation for `uplay_aux_ipc_pipe_` through demux (`ownership_service` + `denuvo_service`).
pub struct DmxDenuvoProvider {
    client: DmxClient,
}

impl DmxDenuvoProvider {
    pub fn new(client: DmxClient) -> Self {
        Self { client }
    }
}

/// How a demux failure is reported to `uplay_aux_r164.dll`. The real launcher's mapping is unknown (no failure has been
/// captured); `result` stays `connectionError` and `errorCode` says what went wrong.
pub fn activation_error(e: &DmxError) -> ActivationError {
    let code = match e {
        DmxError::Io(_) | DmxError::Closed => ErrorType::NoOnlineConnection,
        DmxError::TimedOut(_) => ErrorType::Timeout,
        DmxError::OwnershipTokenRefused { .. } => ErrorType::NoOwnership,
        DmxError::GameTokenRefused | DmxError::TicketRefused { .. } => ErrorType::ActivationFailed,
        DmxError::AuthRejected(_) | DmxError::OpenRejected { .. } | DmxError::Protocol(_) => ErrorType::InternalServerError,
    };
    ActivationError::new(OperationResult::ConnectionError, Some(code))
}

#[async_trait]
impl DenuvoProvider for DmxDenuvoProvider {
    async fn game_token(&self, req: &TokenRequest) -> Result<GameToken, ActivationError> {
        let Some(session) = &req.session else {
            tracing::warn!("denuvo: no UbiServices session; cannot activate");
            return Err(ActivationError::OFFLINE);
        };
        match self.client.denuvo_token(session, req.uplay_id, &req.request_token).await {
            // No ownership list in the captured exchange (UNO has no secure DLC).
            Ok(game_token) => Ok(GameToken { game_token, ownership_list: None }),
            Err(e) => {
                tracing::warn!(error = %e, "denuvo: activation failed");
                Err(activation_error(&e))
            }
        }
    }

    async fn burn_ticket(&self, _: &TokenRequest) -> Result<BurnTicket, ActivationError> {
        tracing::warn!("denuvo: GetBurnTicketReq is not implemented (never captured)");
        Err(ActivationError::new(OperationResult::ConnectionError, Some(ErrorType::ActivationFailed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_failures_map_to_offline_and_timeout() {
        let offline = ActivationError::new(OperationResult::ConnectionError, Some(ErrorType::NoOnlineConnection));
        assert_eq!(activation_error(&DmxError::Io("refused".into())), offline);
        assert_eq!(activation_error(&DmxError::Closed), offline);
        assert_eq!(activation_error(&DmxError::TimedOut(step::OPEN)).error_code, Some(ErrorType::Timeout));
        let rejected = DmxError::OpenRejected { service: DENUVO_SERVICE, success: Some(0) };
        assert_eq!(rejected.to_string(), "demux refused to open denuvo_service (success = Some(0))");
    }

    #[test]
    fn ownership_token_request_is_field_28() {
        let req = OwnershipReq { request_id: Some(3), ownership_token: Some(OwnershipTokenReq { product_id: Some(3352) }), ..Default::default() };
        assert_eq!(req.encode_to_vec(), [0x08, 0x03, 0xe2, 0x01, 0x03, 0x08, 0x98, 0x1a]);
    }
}

#[cfg(test)]
mod app_id_tests {
    use super::*;

    const APP: &str = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
    const SPACE: &str = "11111111-2222-4333-8444-555555555555";
    const OTHER: &str = "99999999-8888-4777-8666-555555555555";

    fn config(app_line: &str) -> String {
        format!("version: 2.0\nroot:\n  name: l1\n  display_name: l1\n  space_id: {SPACE}\n{app_line}\n  start_game:\n    online:\n      executables:\n        - path:\n            relative: UNO.exe\nlocalizations:\n  default:\n    l1: \"UNO\u{ae}\"\n")
    }

    #[test]
    fn yaml_app_id_reads_the_configuration() {
        assert_eq!(yaml_app_id(&config(&format!("  app_id: {APP}"))).as_deref(), Some(APP));
        assert_eq!(yaml_app_id(&config(&format!("  app_id: \"{}\"  # the game", APP.to_uppercase()))).as_deref(), Some(APP));
        assert_eq!(yaml_app_id(&config(&format!("  app_id: '{APP}'"))).as_deref(), Some(APP));
        assert_eq!(yaml_app_id(&config("  app_id: ")), None);
        assert_eq!(yaml_app_id(&config("  app_id: not-a-uuid")), None);
        assert_eq!(yaml_app_id(&config("")), None, "space_id is not an app id");
    }

    /// An entry shaped like the captured UNO one: other fields of every wire type around the ones we read.
    fn owned_game(product: u32, config: Option<&str>, f30: &str, f31: &str) -> Vec<u8> {
        use prost::encoding::{encode_key, encode_varint, WireType};
        let mut g = Vec::new();
        let ld = |tag: u32, body: &[u8], out: &mut Vec<u8>| {
            encode_key(tag, WireType::LengthDelimited, out);
            encode_varint(body.len() as u64, out);
            out.extend_from_slice(body);
        };
        let var = |tag: u32, v: u64, out: &mut Vec<u8>| {
            encode_key(tag, WireType::Varint, out);
            encode_varint(v, out);
        };
        var(1, product.into(), &mut g);
        ld(2, b"", &mut g);
        var(5, product.into(), &mut g);
        for dlc in [3765u64, 3766, 68826] {
            var(16, dlc, &mut g);
        }
        if let Some(c) = config {
            ld(17, c.as_bytes(), &mut g);
        }
        ld(21, b"0123456789abcdef0123456789abcdef01234567", &mut g);
        ld(26, &[0x08, 0xd1, 0xa8, 0x01, 0x12, 0x02, b'x', b'y'], &mut g);
        ld(30, f30.as_bytes(), &mut g);
        ld(31, f31.as_bytes(), &mut g);
        ld(41, &[0x0a, 0x00], &mut g);
        let mut out = Vec::new();
        ld(1, &g, &mut out);
        out
    }

    #[test]
    fn owned_games_give_the_requested_products_app_id() {
        let mut raw = owned_game(1843, Some(&config(&format!("  app_id: {OTHER}"))), SPACE, OTHER);
        raw.extend(owned_game(3352, Some(&config(&format!("  app_id: {APP}"))), SPACE, APP));
        let games = OwnedGames::decode_lenient(&raw).unwrap();
        assert_eq!(games.games.len(), 2);
        assert_eq!(games.app_id(3352), Some((APP.to_owned(), AppIdSource::Configuration)));
        assert_eq!(games.app_id(1843), Some((OTHER.to_owned(), AppIdSource::Configuration)));
        assert_eq!(games.app_id(9999), None, "not owned");
    }

    #[test]
    fn without_a_configuration_app_id_field_31_is_used() {
        let raw = owned_game(3352, Some(&config("")), SPACE, APP);
        let games = OwnedGames::decode_lenient(&raw).unwrap();
        assert_eq!(games.app_id(3352), Some((APP.to_owned(), AppIdSource::Field31)));
        let raw = owned_game(3352, None, SPACE, "");
        assert_eq!(OwnedGames::decode_lenient(&raw).unwrap().app_id(3352), None);
    }

    #[test]
    fn an_unreadable_owned_games_list_is_none_not_an_error() {
        assert_eq!(OwnedGames::decode_lenient(&[0x5a; 64]), None);
        // The InitializeRsp itself still decodes, so the ticket exchange carries on.
        let rsp = InitializeRsp::decode(&[0x08, 0x01, 0x12, 0x03, 0xff, 0xff, 0xff][..]).unwrap();
        assert_eq!((rsp.result, rsp.owned_games.as_deref()), (Some(1), Some(&[0xff, 0xff, 0xff][..])));
    }
}
