//! Minimal demux (`dmx.upc.ubisoft.com:443`) client: the game ticket for `InitRsp.8`, the owned games, Denuvo's game
//! token for `uplay_aux_ipc_pipe_`, and long-lived sessions for `download_service` / `friends_service`.
//!
//! Every message is a u32-BE length-prefixed protobuf over TLS; service data rides in `2 {1 {1: <conn>, 2: <u32-BE
//! framed payload>}}`. The exchanges replay the real `upc.exe` (see `docs/protocol.md`): client version push
//! `2 {4 {1: 13423}}`, authenticate (request 0), open `ownership_service`, then on it `InitializeReq`, the Steam proof
//! and the game ticket (ownership ids 1, 2, 3). Denuvo activation also opens `denuvo_service` and asks
//! `GetOwnershipToken` (`28 → 27`) first.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::auth::{AccountSession, SteamTickets};
use crate::framing::{read_frame, write_frame};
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

/// The length of a secret, for `Debug` output that must not show it.
pub(crate) trait SecretLen {
    fn secret_len(&self) -> Option<usize>;
}

impl SecretLen for String {
    fn secret_len(&self) -> Option<usize> {
        Some(self.len())
    }
}

impl SecretLen for Vec<u8> {
    fn secret_len(&self) -> Option<usize> {
        Some(self.len())
    }
}

impl<T: SecretLen> SecretLen for Option<T> {
    fn secret_len(&self) -> Option<usize> {
        self.as_ref()?.secret_len()
    }
}

/// `Debug` for `$t` showing the fields before `;` and only the length (`<field>_len`) of those after it.
macro_rules! redacted_debug {
    ($t:ident { $($shown:ident),* ; $($secret:ident),* }) => {
        impl std::fmt::Debug for $t {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                let mut d = f.debug_struct(stringify!($t));
                $(d.field(stringify!($shown), &self.$shown);)*
                $(d.field(concat!(stringify!($secret), "_len"), &$crate::dmx::SecretLen::secret_len(&self.$secret));)*
                d.finish_non_exhaustive()
            }
        }
    };
}
pub(crate) use redacted_debug;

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
pub struct AuthenticateReq {
    #[prost(message, optional, tag = "1")]
    pub token: Option<Token>,
    #[prost(string, optional, tag = "2")]
    pub client_id: Option<String>,
    #[prost(uint32, optional, tag = "4")]
    pub unknown4: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct Token {
    /// `3`: the UbiServices (launcher) ticket.
    #[prost(string, optional, tag = "3")]
    pub ubi_ticket: Option<String>,
}
redacted_debug!(Token { ; ubi_ticket });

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
    /// `ConnectionClosedPush` (kept raw): demux dropped this connection, e.g. `Connection_MultipleLogin` when another
    /// connection signed in with the same account.
    #[prost(bytes = "vec", optional, tag = "2")]
    pub connection_closed: Option<Vec<u8>>,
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
redacted_debug!(DataMessage { connection_id; data });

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
    /// `GetOwnershipToken` (Denuvo activation, `download_service`).
    #[prost(message, optional, tag = "28")]
    pub ownership_token: Option<OwnershipTokenReq>,
    /// The UbiServices (launcher) ticket.
    #[prost(string, optional, tag = "30")]
    pub ubi_ticket: Option<String>,
    /// The UbiServices session id.
    #[prost(string, optional, tag = "31")]
    pub ubi_session_id: Option<String>,
}
redacted_debug!(OwnershipReq { request_id, initialize, game_ticket, steam_ownership, ownership_token; ubi_ticket, ubi_session_id });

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
redacted_debug!(SteamOwnershipReq { steam; steam_ticket });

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
redacted_debug!(SteamSessionProof { app_id; session_ticket_hex, steam_id });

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
redacted_debug!(OwnershipTokenRsp { result, expiration; token });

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

/// `2 {1: <ownership token>, 2: <Denuvo request token, `GetCachedOrFreshTokenReq.requestToken` as is>}`.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct DenuvoGameTokenReq {
    #[prost(string, optional, tag = "1")]
    pub ownership_token: Option<String>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub request_token: Option<Vec<u8>>,
}
redacted_debug!(DenuvoGameTokenReq { ; ownership_token, request_token });

/// Only field 3 has been seen; the failure layout is unknown.
#[derive(Clone, PartialEq, Message)]
pub struct DenuvoRsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "3")]
    pub game_token: Option<DenuvoGameTokenRsp>,
}

/// `3 {1: <game token>}`.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct DenuvoGameTokenRsp {
    #[prost(bytes = "vec", optional, tag = "1")]
    pub game_token: Option<Vec<u8>>,
}
redacted_debug!(DenuvoGameTokenRsp { ; game_token });

/// `InitializeRsp {1: result, 2: OwnedGames, …}`. The owned games (≈140 KB) stay raw, so a field we mis-typed in them
/// can't make the whole answer undecodable: [`OwnedGames::decode_lenient`] reads them separately.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct InitializeRsp {
    #[prost(uint32, optional, tag = "1")]
    pub result: Option<u32>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub owned_games: Option<Vec<u8>>,
}
redacted_debug!(InitializeRsp { result; owned_games });

/// `InitializeRsp.2`: `{1: OwnedGame}` repeated.
#[derive(Clone, PartialEq, Message)]
pub struct OwnedGames {
    #[prost(message, repeated, tag = "1")]
    pub games: Vec<OwnedGame>,
}

/// One owned product: only the fields daisy-daemon reads, with the capture's wire types (`captures/uno-denuvo.jsonl`
/// L41). Strings are `bytes` so invalid UTF-8 can't fail the decode. Fields 7, 8, 13 and 20 are inferred.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct OwnedGame {
    #[prost(uint32, optional, tag = "1")]
    pub product_id: Option<u32>,
    /// The product id the download service and CDN paths use.
    #[prost(uint32, optional, tag = "5")]
    pub download_id: Option<u32>,
    /// The current build's manifest id (upper-case hex SHA1).
    #[prost(bytes = "vec", optional, tag = "21")]
    pub latest_manifest: Option<Vec<u8>>,
    /// A bool on the wire.
    #[prost(uint32, optional, tag = "37")]
    pub locked_by_subscription: Option<u32>,
    /// `3` for products a third party activates (Steam copies, e.g. Siege's 1843), `0` otherwise.
    #[prost(uint32, optional, tag = "7")]
    pub target_partner: Option<u32>,
    /// `0` for games (products with a `start_game` section), `1` for DLC / add-ons, `5`, `8`, `10`, `11` for packages
    /// and other entitlements.
    #[prost(uint32, optional, tag = "8")]
    pub product_type: Option<u32>,
    /// `3` for released products, `1` for test servers; absent on most non-game entries.
    #[prost(uint32, optional, tag = "13")]
    pub state: Option<u32>,
    /// `1` when the account owns the product.
    #[prost(uint32, optional, tag = "20")]
    pub owned: Option<u32>,
    /// The product's configuration YAML.
    #[prost(bytes = "vec", optional, tag = "17")]
    pub configuration: Option<Vec<u8>>,
    /// A UUID: the UbiServices space or app id (not confirmed which).
    #[prost(bytes = "vec", optional, tag = "30")]
    pub uuid30: Option<Vec<u8>>,
    /// A UUID: the UbiServices app id, if the community ownership schema is right.
    #[prost(bytes = "vec", optional, tag = "31")]
    pub uuid31: Option<Vec<u8>>,
}
redacted_debug!(OwnedGame { product_id, product_type, owned; configuration });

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
    /// `OwnedGame.31` (not confirmed against a capture).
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

    /// The game's Ubisoft Connect space id (field 30; Siege PC's is `0d2ae42d-…`, checked live against GraphQL).
    pub fn space_id(&self) -> Option<String> {
        let f30 = self.uuid30.as_deref().map(String::from_utf8_lossy)?;
        is_uuid(&f30).then(|| f30.to_ascii_lowercase())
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
    /// Whether the list marks `product_id` as owned (`owned: 1`).
    pub fn owns(&self, product_id: u32) -> bool {
        self.games.iter().any(|g| g.product_id == Some(product_id) && g.owned == Some(1))
    }

    /// Every product the list marks as owned, sorted, without duplicates.
    pub fn owned_product_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self.games.iter().filter(|g| g.owned == Some(1)).filter_map(|g| g.product_id).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// The Ubisoft Connect space id of `product_id` ([`OwnedGame::space_id`]), if it is listed with one.
    pub fn space_id(&self, product_id: u32) -> Option<String> {
        self.games.iter().find(|g| g.product_id == Some(product_id)).and_then(OwnedGame::space_id)
    }

    /// `None` (logged) if the list doesn't decode.
    pub fn decode_lenient(raw: &[u8]) -> Option<Self> {
        Self::decode(raw)
            .inspect_err(|e| tracing::warn!(error = %e, len = raw.len(), "demux: cannot read the owned games list"))
            .ok()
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
redacted_debug!(GameTicketRsp { result; ticket });

// ───────────────────────────── client ─────────────────────────────

/// The game's own UbiServices ticket (`InitRsp.8`), never printed, and the game's UbiServices app id (`InitRsp.22`)
/// when demux's owned-games list gave one.
#[derive(Clone, PartialEq, Eq)]
pub struct GameTicket {
    ticket: String,
    app_id: Option<String>,
    space_id: Option<String>,
}
redacted_debug!(GameTicket { app_id, space_id; ticket });

impl GameTicket {
    pub fn new(ticket: impl Into<String>) -> Self {
        Self { ticket: ticket.into(), app_id: None, space_id: None }
    }
    pub fn with_app_id(mut self, app_id: Option<String>) -> Self {
        self.app_id = app_id;
        self
    }
    /// The game's Ubisoft Connect space id (demux's `OwnedGame.30`).
    pub fn with_space_id(mut self, space_id: Option<String>) -> Self {
        self.space_id = space_id;
        self
    }
    pub fn app_id(&self) -> Option<&str> {
        self.app_id.as_deref()
    }
    pub fn space_id(&self) -> Option<&str> {
        self.space_id.as_deref()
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
    /// A demux service could not be opened.
    OpenRejected { service: &'static str, success: Option<u32> },
    /// The ticket request was answered without `result: 1` and a ticket.
    TicketRefused { result: Option<u32> },
    /// The ticket was refused and the account's owned-products list (`InitializeRsp`) doesn't own the product.
    NotOwned { product_id: u32, result: Option<u32> },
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
            DmxError::NotOwned { product_id, result } => {
                write!(f, "the account does not own product {product_id} ({OWNERSHIP_SERVICE} refused the game ticket, result = {result:?})")
            }
            DmxError::OwnershipTokenRefused { result } => {
                write!(f, "{OWNERSHIP_SERVICE} refused the ownership token (result = {result:?})")
            }
            DmxError::GameTokenRefused => write!(f, "{DENUVO_SERVICE} answered without a game token"),
            DmxError::Protocol(e) => write!(f, "demux protocol error: {e}"),
        }
    }
}

impl std::error::Error for DmxError {}

impl DmxError {
    /// Demux's own answer that this account gets no game ticket for the product (not owned, or refused): another
    /// account may well get one. Connection trouble and timeouts are not this.
    pub fn is_not_owned(&self) -> bool {
        matches!(self, DmxError::NotOwned { .. } | DmxError::TicketRefused { .. })
    }

    /// A refused ticket becomes [`DmxError::NotOwned`] when `owned` (the account's decoded list) doesn't own `product_id`.
    fn refused_for(self, owned: Option<&OwnedGames>, product_id: u32) -> Self {
        match self {
            DmxError::TicketRefused { result } if owned.is_some_and(|o| !o.owns(product_id)) => DmxError::NotOwned { product_id, result },
            e => e,
        }
    }
}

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

/// `f`, or [`DmxError::TimedOut`] at the last step `progress` reached if it takes longer than `limit`.
pub(crate) async fn within<T>(
    limit: Duration,
    progress: &Progress,
    f: impl Future<Output = Result<T, DmxError>>,
) -> Result<T, DmxError> {
    tokio::time::timeout(limit, f).await.unwrap_or_else(|_| Err(DmxError::TimedOut(progress.last())))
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
    Upstream { request: None, push: Some(Push { data: Some(DataMessage { connection_id: Some(conn), data: Some(data) }), client_version: None, connection_closed: None }) }
}

/// The next complete u32-BE service frame at the front of `inbox`, if there is one.
pub(crate) fn take_service_frame(inbox: &mut Vec<u8>) -> Result<Option<Vec<u8>>, DmxError> {
    let Some(head) = inbox.first_chunk::<4>() else { return Ok(None) };
    let n = u32::from_be_bytes(*head) as usize;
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

    /// The next demux message. A `ConnectionClosedPush` ends the connection at once (nothing more will be answered).
    async fn next(&mut self) -> Result<Downstream, DmxError> {
        let frame = read_frame(&mut self.stream).await?.ok_or(DmxError::Closed)?;
        let down = Downstream::decode(frame.as_slice()).map_err(|e| DmxError::Protocol(format!("bad demux frame: {e}")))?;
        if let Some(Push { connection_closed: Some(c), .. }) = &down.push {
            tracing::warn!(detail_len = c.len(), "demux: the server closed this connection (ConnectionClosedPush)");
            return Err(DmxError::Closed);
        }
        Ok(down)
    }

    /// Whether anything is waiting to be read: on an idle connection, that is demux closing it (a
    /// `ConnectionClosedPush`, EOF or a reset). Never waits; whatever it reads is dropped with the connection.
    fn has_pending_input(&mut self) -> bool {
        use tokio::io::ReadBuf;
        let mut buf = [0u8; 256];
        let mut rb = ReadBuf::new(&mut buf);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        std::pin::Pin::new(&mut self.stream).poll_read(&mut cx, &mut rb).is_ready()
    }

    /// Send demux request `id` and return its response, skipping pushes and other responses.
    async fn request(&mut self, id: u32, req: Req) -> Result<Rsp, DmxError> {
        self.send(&Upstream { request: Some(Req { request_id: Some(id), ..req }), push: None }).await?;
        loop {
            match self.next().await? {
                Downstream { response: Some(r), .. } if r.request_id.unwrap_or(0) == id => return Ok(r),
                other => tracing::debug!(?other, "demux: skipping unrelated message"),
            }
        }
    }

    /// Client version push, then authenticate with the UbiServices ticket (request id 0).
    pub(crate) async fn handshake(&mut self, session: &AccountSession, progress: &Progress) -> Result<(), DmxError> {
        let version = Push { data: None, client_version: Some(ClientVersion { version: Some(CLIENT_VERSION) }), connection_closed: None };
        self.send(&Upstream { request: None, push: Some(version) }).await?;
        let auth = AuthenticateReq {
            token: Some(Token { ubi_ticket: Some(session.ticket.clone()) }),
            client_id: Some(CLIENT_ID.into()),
            unknown4: Some(0),
        };
        let success = self.request(0, Req { authenticate: Some(auth), ..Default::default() }).await?.authenticate.and_then(|a| a.success);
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
        let open = self.request(req_id, Req { open_connection: Some(open), ..Default::default() }).await?.open_connection.unwrap_or_default();
        let conn = match (open.success, open.connection_id) {
            (Some(1), Some(c)) => c,
            _ => return Err(DmxError::OpenRejected { service, success: open.success }),
        };
        self.inboxes.insert(conn, Vec::new());
        let ms = progress.done(done);
        tracing::info!(conn_id = conn, ms, "demux: {done}");
        Ok(conn)
    }

    /// The first service frame on `conn` that `pick` accepts, skipping everything else. Data for the other opened
    /// connections is kept for later.
    pub(crate) async fn service_recv<T>(&mut self, conn: u32, mut pick: impl FnMut(&[u8]) -> Option<T>) -> Result<T, DmxError> {
        loop {
            if let Some(inbox) = self.inboxes.get_mut(&conn) {
                while let Some(frame) = take_service_frame(inbox)? {
                    match pick(&frame) {
                        Some(t) => return Ok(t),
                        None => tracing::debug!(conn_id = conn, len = frame.len(), "demux: skipping unrelated service message"),
                    }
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

    /// Send `up` on service connection `conn` and wait for the `D` frame `rsp` picks an answer from.
    async fn call<D: Message + Default, R>(&mut self, conn: u32, up: &impl Message, rsp: impl Fn(D) -> Option<R>) -> Result<R, DmxError> {
        self.send(&service_push(conn, up)).await?;
        self.service_recv(conn, |f| D::decode(f).ok().and_then(&rsp)).await
    }

    /// Send `req` (tagged `req_id`) on the `ownership_service` connection `conn` and wait for its answer.
    async fn service_call(&mut self, conn: u32, req_id: u32, req: OwnershipReq) -> Result<OwnershipRsp, DmxError> {
        let up = OwnershipUpstream { request: Some(OwnershipReq { request_id: Some(req_id), ..req }) };
        self.call(conn, &up, |d: OwnershipDownstream| d.response.filter(|r| r.request_id.unwrap_or(0) == req_id)).await
    }

    /// `InitializeReq` on `ownership_service`, as the real launcher sends it first: `2 {2: 1, 3: 7, 5: 0}`.
    async fn initialize(&mut self, conn: u32, req_id: u32, progress: &Progress) -> Result<InitializeRsp, DmxError> {
        let init = InitializeReq { unknown2: Some(1), unknown3: Some(7), unknown5: Some(0) };
        let rsp = self.service_call(conn, req_id, OwnershipReq { initialize: Some(init), ..Default::default() }).await?;
        let rsp = rsp.initialize.unwrap_or_default();
        let ms = progress.done(step::INIT);
        tracing::info!(result = ?rsp.result, ms, "demux: {}", step::INIT);
        Ok(rsp)
    }

    /// `GetOwnershipToken` for `product_id` (ownership request `req_id` on `conn`).
    async fn ownership_token(
        &mut self,
        conn: u32,
        req_id: u32,
        account: &AccountSession,
        product_id: u32,
        progress: &Progress,
    ) -> Result<OwnershipToken, DmxError> {
        let req = OwnershipReq { ownership_token: Some(OwnershipTokenReq { product_id: Some(product_id) }), ..Default::default() };
        let rsp = self.service_call(conn, req_id, with_ubi(account, req)).await?.ownership_token.unwrap_or_default();
        match (rsp.result, rsp.token) {
            (Some(1), Some(token)) if !token.is_empty() => {
                let ms = progress.done(step::OWNERSHIP_TOKEN);
                tracing::info!(product_id, token_len = token.len(), expiration = ?rsp.expiration, ms, "demux: {}", step::OWNERSHIP_TOKEN);
                Ok(OwnershipToken { token, expiration: rsp.expiration })
            }
            (result, _) => Err(DmxError::OwnershipTokenRefused { result }),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    /// The Steam ownership proof (ownership request `req_id`), when `game_start` carried one.
    async fn steam_proof(&mut self, conn: u32, req_id: u32, session: &AccountSession, steam: &SteamTickets, progress: &Progress) -> Result<(), DmxError> {
        let Some(proof) = steam_ownership(steam) else {
            tracing::debug!("demux: no Steam proof (direct launch, or game_start lacked 22.7/22.9); skipping that step");
            return Ok(());
        };
        let req = with_ubi(session, OwnershipReq { steam_ownership: Some(proof), ..Default::default() });
        let r = self.service_call(conn, req_id, req).await?.steam_ownership.and_then(|o| o.result);
        if r != Some(1) {
            tracing::warn!(result = ?r, "demux: Steam ownership not confirmed; asking for the ticket anyway");
        }
        let ms = progress.done(step::STEAM);
        tracing::info!(result = ?r, ms, "demux: {}", step::STEAM);
        Ok(())
    }

    /// The game ticket for `product_id` (ownership request `req_id`), tagged with `app_id`.
    async fn game_ticket(
        &mut self,
        conn: u32,
        req_id: u32,
        session: &AccountSession,
        product_id: u32,
        app_id: Option<String>,
        progress: &Progress,
    ) -> Result<GameTicket, DmxError> {
        let ticket = GameTicketReq { product_id: Some(product_id), unknown2: Some(0), product_id_2: Some(product_id) };
        let req = with_ubi(session, OwnershipReq { game_ticket: Some(ticket), ..Default::default() });
        let rsp = self.service_call(conn, req_id, req).await?.game_ticket.unwrap_or_default();
        match (rsp.result, rsp.ticket) {
            (Some(1), Some(t)) if !t.is_empty() => {
                let ms = progress.done(step::TICKET);
                tracing::info!(product_id, game_ticket_len = t.len(), ms, "demux: {}", step::TICKET);
                Ok(GameTicket::new(t).with_app_id(app_id))
            }
            (result, _) => Err(DmxError::TicketRefused { result }),
        }
    }

    /// Denuvo's game token for `request_token` on the `denuvo_service` connection `conn` (denuvo request `req_id`).
    async fn denuvo_game_token(
        &mut self,
        conn: u32,
        req_id: u32,
        ownership_token: String,
        request_token: &[u8],
        product_id: u32,
        progress: &Progress,
    ) -> Result<Vec<u8>, DmxError> {
        let req = DenuvoGameTokenReq { ownership_token: Some(ownership_token), request_token: Some(request_token.to_vec()) };
        let up = DenuvoUpstream { request: Some(DenuvoReq { request_id: Some(req_id), game_token: Some(req) }) };
        let rsp = self.call(conn, &up, |d: DenuvoDownstream| d.response.filter(|r| r.request_id.unwrap_or(0) == req_id)).await?;
        match rsp.game_token.and_then(|g| g.game_token) {
            Some(t) if !t.is_empty() => {
                let ms = progress.done(step::GAME_TOKEN);
                tracing::info!(product_id, game_token_len = t.len(), ms, "demux: {}", step::GAME_TOKEN);
                Ok(t)
            }
            _ => Err(DmxError::GameTokenRefused),
        }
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

/// The owned games of an `InitializeRsp` that must have them: `result: 1` and a list that decodes.
fn owned_games_of(init: InitializeRsp) -> Result<OwnedGames, DmxError> {
    if init.result != Some(1) {
        return Err(DmxError::Protocol(format!("InitializeRsp result = {:?}", init.result)));
    }
    let raw = init.owned_games.unwrap_or_default();
    OwnedGames::decode(raw.as_slice())
        .map_err(|e| DmxError::Protocol(format!("owned games list ({} bytes) does not decode: {e}", raw.len())))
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
    let owned = init.owned_games.as_deref().and_then(OwnedGames::decode_lenient);
    let app_id = owned.as_ref().and_then(|g| g.app_id(product_id)).map(|(id, _)| id);
    let space_id = owned.as_ref().and_then(|g| g.space_id(product_id));
    s.steam_proof(conn, 2, session, steam, progress).await?;
    s.game_ticket(conn, 3, session, product_id, app_id, progress)
        .await
        .map(|t| t.with_space_id(space_id))
        .map_err(|e| e.refused_for(owned.as_ref(), product_id))
}

/// Run the demux exchange up to `InitializeRsp` on an already-connected (TLS) stream and return the account's owned
/// products, starting exactly as the game-ticket exchange does. Unlike there, a list that doesn't decode is an error.
pub async fn fetch_owned_games<S>(stream: &mut S, session: &AccountSession, progress: &Progress) -> Result<OwnedGames, DmxError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut s = Session::new(stream);
    s.handshake(session, progress).await?;
    let conn = s.open(1, OWNERSHIP_SERVICE, step::OPEN, progress).await?;
    let init = s.initialize(conn, 1, progress).await?;
    let bytes = init.owned_games.as_ref().map_or(0, Vec::len);
    let games = owned_games_of(init)?;
    tracing::info!(owned = games.games.len(), bytes, "demux: owned games");
    Ok(games)
}

/// Run the Denuvo activation on an already-connected (TLS) stream: an ownership token for `product_id`, then the game
/// token for Denuvo's `request_token` from `denuvo_service`.
///
/// Demux request ids: 0 = authenticate, 1 = open `ownership_service`, 2 = open `denuvo_service`. Ownership ids:
/// 1 = Initialize (the real launcher always initializes before `GetOwnershipToken`), 2 = the token.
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
    let token = s.ownership_token(ownership, 2, session, product_id, progress).await?.token;
    s.denuvo_game_token(denuvo, 1, token, request_token, product_id, progress).await
}

/// Any demux transport: TLS in production, plain TCP against a local mock in tests.
pub(crate) trait DmxStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> DmxStream for T {}

/// The production provider: a fresh TLS connection to demux per exchange, closed as soon as the answer arrives.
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

    /// A long-lived, authenticated demux connection (for the download service), within the timeout.
    pub async fn session(&self, account: &AccountSession) -> Result<DmxSession, DmxError> {
        let progress = Progress::new();
        let s = within(self.timeout, &progress, async {
            let mut s = Session::new(self.connect(&progress).await?);
            s.handshake(account, &progress).await?;
            Ok(s)
        })
        .await?;
        Ok(DmxSession { s, account: account.clone(), next_req: 1, ownership: None, denuvo: None, timeout: self.timeout, progress })
    }

    /// Denuvo's game token for `request_token` ([`fetch_denuvo_token`] on a fresh connection), within the timeout.
    pub async fn denuvo_token(&self, session: &AccountSession, product_id: u32, request_token: &[u8]) -> Result<Vec<u8>, DmxError> {
        let progress = Progress::new();
        within(self.timeout, &progress, async {
            let mut stream = self.connect(&progress).await?;
            let r = fetch_denuvo_token(&mut stream, session, product_id, request_token, &progress).await;
            stream.shutdown().await.ok();
            r
        })
        .await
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
redacted_debug!(OwnershipToken { expiration; token });

/// An authenticated demux connection kept open across several exchanges ([`DmxClient::session`]): services are
/// opened on demand and stay open. Request ids count up from 1 per connection, as the real launcher's do; every
/// call is bounded by the client's timeout.
pub struct DmxSession {
    s: Session<Box<dyn DmxStream>>,
    account: AccountSession,
    next_req: u32,
    /// `ownership_service`, once opened and initialized.
    ownership: Option<OwnershipConn>,
    /// `denuvo_service`: connection id and the next denuvo request id, once opened.
    denuvo: Option<(u32, u32)>,
    timeout: Duration,
    progress: Progress,
}

struct OwnershipConn {
    conn: u32,
    next_req: u32,
    /// `InitializeRsp.result` and its owned games (decoded leniently: the game ticket only needs an app id from it).
    init_result: Option<u32>,
    owned: Option<OwnedGames>,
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
        within(self.timeout, &self.progress, self.s.open(id, service, done, &self.progress)).await
    }

    /// Open and initialize `ownership_service` once; later calls reuse it.
    async fn ownership(&mut self) -> Result<&mut OwnershipConn, DmxError> {
        if self.ownership.is_none() {
            let conn = self.open(OWNERSHIP_SERVICE).await?;
            let init = within(self.timeout, &self.progress, self.s.initialize(conn, 1, &self.progress)).await?;
            let owned = init.owned_games.as_deref().and_then(OwnedGames::decode_lenient);
            self.ownership = Some(OwnershipConn { conn, next_req: 2, init_result: init.result, owned });
        }
        Ok(self.ownership.as_mut().expect("ownership is initialized"))
    }

    /// The next ownership request: its connection and request id.
    async fn ownership_req(&mut self) -> Result<(u32, u32), DmxError> {
        let o = self.ownership().await?;
        o.next_req += 1;
        Ok((o.conn, o.next_req - 1))
    }

    /// The account's owned products (`ownership_service` `InitializeRsp`), fetched once per session.
    pub async fn owned_games(&mut self) -> Result<&OwnedGames, DmxError> {
        let o = self.ownership().await?;
        if o.init_result != Some(1) {
            return Err(DmxError::Protocol(format!("InitializeRsp result = {:?}", o.init_result)));
        }
        o.owned.as_ref().ok_or_else(|| DmxError::Protocol("owned games list does not decode".into()))
    }

    /// `GetOwnershipToken` for `product_id` (`28 {1: product}` with the UbiServices ticket and session id).
    pub async fn ownership_token(&mut self, product_id: u32) -> Result<OwnershipToken, DmxError> {
        let (conn, id) = self.ownership_req().await?;
        within(self.timeout, &self.progress, self.s.ownership_token(conn, id, &self.account, product_id, &self.progress)).await
    }

    /// The game ticket for `product_id` (`InitRsp.8`): the Steam proof first when `steam` has one, as the launcher does.
    pub async fn game_ticket(&mut self, steam: &SteamTickets, product_id: u32) -> Result<GameTicket, DmxError> {
        let owned = self.ownership().await?.owned.as_ref();
        let app_id = owned.and_then(|g| g.app_id(product_id)).map(|(id, _)| id);
        let space_id = owned.and_then(|g| g.space_id(product_id));
        if steam_ownership(steam).is_some() {
            let (conn, id) = self.ownership_req().await?;
            within(self.timeout, &self.progress, self.s.steam_proof(conn, id, &self.account, steam, &self.progress)).await?;
        }
        let (conn, id) = self.ownership_req().await?;
        let r = within(self.timeout, &self.progress, self.s.game_ticket(conn, id, &self.account, product_id, app_id, &self.progress)).await;
        r.map(|t| t.with_space_id(space_id)).map_err(|e| e.refused_for(self.ownership.as_ref().and_then(|o| o.owned.as_ref()), product_id))
    }

    /// The products the account owns, from `ownership_service`'s `InitializeRsp` if it has been initialized and its
    /// list decoded (no network).
    pub fn owned_product_ids(&self) -> Option<Vec<u32>> {
        self.listed_games().map(OwnedGames::owned_product_ids)
    }

    /// The ownership list `ownership_service` already sent (if it initialized successfully); no request.
    pub fn listed_games(&self) -> Option<&OwnedGames> {
        let o = self.ownership.as_ref().filter(|o| o.init_result == Some(1))?;
        o.owned.as_ref()
    }

    /// Denuvo's game token for `request_token`: an ownership token, then `denuvo_service` (opened once).
    pub async fn denuvo_token(&mut self, product_id: u32, request_token: &[u8]) -> Result<Vec<u8>, DmxError> {
        let token = self.ownership_token(product_id).await?.token;
        let (conn, id) = match self.denuvo {
            Some(d) => d,
            None => (self.open(DENUVO_SERVICE).await?, 1),
        };
        self.denuvo = Some((conn, id + 1));
        within(self.timeout, &self.progress, self.s.denuvo_game_token(conn, id, token, request_token, product_id, &self.progress)).await
    }

    /// Whether this connection was authenticated with `session`'s ticket.
    pub fn signed_in_as(&self, session: &AccountSession) -> bool {
        self.account.ticket == session.ticket && self.account.session_id == session.session_id
    }

    /// Send `m` (u32-BE framed) as service data on connection `conn`.
    pub async fn send_service<M: Message>(&mut self, conn: u32, m: &M) -> Result<(), DmxError> {
        within(self.timeout, &self.progress, self.s.send(&service_push(conn, m))).await
    }

    /// The first service frame on `conn` that `pick` accepts (others are skipped), within the timeout.
    pub async fn recv_service<T>(&mut self, conn: u32, pick: impl FnMut(&[u8]) -> Option<T>) -> Result<T, DmxError> {
        within(self.timeout, &self.progress, self.s.service_recv(conn, pick)).await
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
        within(self.timeout, &progress, async {
            let mut stream = self.connect(&progress).await?;
            let r = fetch_owned_games(&mut stream, session, &progress).await;
            stream.shutdown().await.ok();
            r
        })
        .await
    }
}

#[async_trait]
impl GameTicketProvider for DmxClient {
    /// [`fetch_game_ticket`] on a fresh connection, within the timeout.
    async fn game_ticket(&self, session: &AccountSession, steam: &SteamTickets, product_id: u32) -> Result<GameTicket, DmxError> {
        let progress = Progress::new();
        within(self.timeout, &progress, async {
            let mut stream = self.connect(&progress).await?;
            let r = fetch_game_ticket(&mut stream, session, steam, product_id, &progress).await;
            stream.shutdown().await.ok();
            r
        })
        .await
    }
}

/// How long a parked demux connection is offered for reuse.
pub const WARM_MAX_IDLE: Duration = Duration::from_secs(10 * 60);
/// Each step on a parked connection gets this long before the fresh-connection fallback.
pub const WARM_STEP_TIMEOUT: Duration = Duration::from_secs(4);

/// Demux for one launch: the connection that fetched the game ticket stays open (authenticated, `ownership_service`
/// initialized), so a Denuvo activation right after needs two or three round trips instead of a new TCP + TLS +
/// authenticate + open + initialize exchange. Anything wrong with the parked connection falls back to a fresh one.
pub struct WarmDemux {
    client: DmxClient,
    parked: tokio::sync::Mutex<Option<(DmxSession, std::time::Instant)>>,
    observer: Option<OwnershipObserver>,
    games_observer: Option<OwnedGamesObserver>,
}

/// Told an account's owned products (profile id, sorted product ids) whenever a game-ticket exchange has read them.
pub type OwnershipObserver = Arc<dyn Fn(&str, &[u32]) + Send + Sync>;

/// Told the whole ownership list (configurations included) whenever a game-ticket exchange has read it.
pub type OwnedGamesObserver = Arc<dyn Fn(&OwnedGames) + Send + Sync>;

impl WarmDemux {
    pub fn new(client: DmxClient) -> Self {
        Self { client, parked: tokio::sync::Mutex::new(None), observer: None, games_observer: None }
    }

    /// Report each signed-in account's owned products to `f` (once per game-ticket exchange, ticket or not).
    pub fn with_ownership_observer(mut self, f: OwnershipObserver) -> Self {
        self.observer = Some(f);
        self
    }

    /// Hand each ownership list read during a game-ticket exchange to `f` (e.g. the overlay injection cache).
    pub fn with_owned_games_observer(mut self, f: OwnedGamesObserver) -> Self {
        self.games_observer = Some(f);
        self
    }

    pub fn client(&self) -> &DmxClient {
        &self.client
    }

    async fn park(&self, s: DmxSession) {
        // The lock is released before closing anything, so a silent peer never holds up `park` / `take`.
        let old = self.parked.lock().await.replace((s, std::time::Instant::now()));
        if let Some((old, _)) = old {
            close_quietly(old).await;
        }
    }

    /// The parked connection, if it is recent and signed in with `session`.
    async fn take(&self, session: &AccountSession) -> Option<DmxSession> {
        let parked = self.parked.lock().await.take();
        let (mut s, since) = parked?;
        if since.elapsed() > WARM_MAX_IDLE || !s.signed_in_as(session) {
            close_quietly(s).await;
            return None;
        }
        // Demux keeps one live connection per account: another sign-in closes this one with a push nobody reads
        // while it is parked. Seen now, the fresh connection starts at once instead of after a step timeout.
        if s.s.has_pending_input() {
            tracing::info!("demux: the parked connection was closed by the server; using a fresh one");
            close_quietly(s).await;
            return None;
        }
        s.timeout = WARM_STEP_TIMEOUT.min(self.client.timeout);
        Some(s)
    }

    /// Denuvo's game token: on the parked connection when there is one, else on a fresh one.
    pub async fn denuvo_token(&self, session: &AccountSession, product_id: u32, request_token: &[u8]) -> Result<Vec<u8>, DmxError> {
        let started = std::time::Instant::now();
        if let Some(mut s) = self.take(session).await {
            match s.denuvo_token(product_id, request_token).await {
                Ok(t) => {
                    tracing::info!(ms = started.elapsed().as_millis() as u64, "demux: Denuvo token on the warm connection");
                    self.park(s).await;
                    return Ok(t);
                }
                // Demux's own answer: a fresh connection would get the same.
                Err(e @ (DmxError::OwnershipTokenRefused { .. } | DmxError::GameTokenRefused)) => {
                    self.park(s).await;
                    return Err(e);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "demux: the warm connection failed; using a fresh one");
                    close_quietly(s).await;
                }
            }
        }
        let r = self.client.denuvo_token(session, product_id, request_token).await;
        tracing::info!(ms = started.elapsed().as_millis() as u64, ok = r.is_ok(), "demux: Denuvo token on a fresh connection");
        r
    }
}

#[async_trait]
impl GameTicketProvider for WarmDemux {
    /// The game ticket on a new connection that is then parked for Denuvo.
    async fn game_ticket(&self, session: &AccountSession, steam: &SteamTickets, product_id: u32) -> Result<GameTicket, DmxError> {
        // The whole exchange within the client's timeout, as on a one-off connection.
        let deadline = tokio::time::Instant::now() + self.client.timeout;
        let mut s = self.client.session(session).await?;
        let r = tokio::time::timeout_at(deadline, s.game_ticket(steam, product_id))
            .await
            .unwrap_or_else(|_| Err(DmxError::TimedOut(s.progress.last())));
        if let (Some(observe), Some(owned)) = (&self.observer, s.owned_product_ids()) {
            observe(&session.profile_id, &owned);
        }
        if let (Some(observe), Some(games)) = (&self.games_observer, s.listed_games()) {
            observe(games);
        }
        match r {
            Ok(_) => self.park(s).await,
            Err(_) => close_quietly(s).await,
        }
        r
    }
}

/// Close `s`, giving up after [`CLOSE_TIMEOUT`] (a TLS close can wait on a silent peer).
async fn close_quietly(s: DmxSession) {
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, s.close()).await;
}

/// How long closing a parked connection may take.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Denuvo activation for `uplay_aux_ipc_pipe_` through demux (`ownership_service` + `denuvo_service`).
pub struct DmxDenuvoProvider {
    demux: Arc<WarmDemux>,
}

impl DmxDenuvoProvider {
    pub fn new(client: DmxClient) -> Self {
        Self::warm(Arc::new(WarmDemux::new(client)))
    }

    /// Sharing `demux` with the game-ticket fetch, so activation can reuse its connection.
    pub fn warm(demux: Arc<WarmDemux>) -> Self {
        Self { demux }
    }
}

/// How a demux failure is reported to `uplay_aux_r164.dll`. The real launcher's mapping is unknown (no failure has been
/// captured); `result` stays `connectionError` and `errorCode` says what went wrong.
pub fn activation_error(e: &DmxError) -> ActivationError {
    let code = match e {
        DmxError::Io(_) | DmxError::Closed => ErrorType::NoOnlineConnection,
        DmxError::TimedOut(_) => ErrorType::Timeout,
        DmxError::OwnershipTokenRefused { .. } => ErrorType::NoOwnership,
        DmxError::NotOwned { .. } => ErrorType::NoOwnership,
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
        match self.demux.denuvo_token(session, req.uplay_id, &req.request_token).await {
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

    #[test]
    fn service_frames_split_and_wait_for_the_rest() {
        let mut inbox = vec![0, 0, 0, 2, 0xaa, 0xbb, 0, 0, 0, 3, 0xcc];
        assert_eq!(take_service_frame(&mut inbox).unwrap(), Some(vec![0xaa, 0xbb]));
        assert_eq!(take_service_frame(&mut inbox).unwrap(), None);
        assert_eq!(inbox, [0, 0, 0, 3, 0xcc]);
        inbox.extend([0xdd, 0xee]);
        assert_eq!(take_service_frame(&mut inbox).unwrap(), Some(vec![0xcc, 0xdd, 0xee]));
        assert!(inbox.is_empty());
        assert!(take_service_frame(&mut vec![0xff, 0xff, 0xff, 0xff]).is_err(), "over MAX_FRAME_LEN");
    }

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
    fn a_refused_ticket_for_a_product_the_list_doesnt_own_is_not_owned() {
        let game = |id: u32, owned: Option<u32>| OwnedGame { product_id: Some(id), owned, ..Default::default() };
        let list = OwnedGames { games: vec![game(3352, Some(1)), game(635, Some(1)), game(1843, Some(0)), game(720, None), game(3352, Some(1))] };
        assert!(list.owns(3352) && !list.owns(1843) && !list.owns(720) && !list.owns(9999));
        assert_eq!(list.owned_product_ids(), [635, 3352], "sorted, once each, owned only");

        let refused = || DmxError::TicketRefused { result: Some(2) };
        assert!(matches!(refused().refused_for(Some(&list), 1843), DmxError::NotOwned { product_id: 1843, result: Some(2) }));
        // Owned per the list (or no list to tell): stays a plain refusal.
        assert!(matches!(refused().refused_for(Some(&list), 3352), DmxError::TicketRefused { .. }));
        assert!(matches!(refused().refused_for(None, 1843), DmxError::TicketRefused { .. }));
        // Other failures are never "not owned".
        assert!(matches!(DmxError::Closed.refused_for(Some(&list), 1843), DmxError::Closed));
        for e in [DmxError::NotOwned { product_id: 1, result: None }, refused()] {
            assert!(e.is_not_owned(), "{e}");
        }
        for e in [DmxError::Closed, DmxError::TimedOut(step::TCP), DmxError::AuthRejected(Some(0)), DmxError::GameTokenRefused] {
            assert!(!e.is_not_owned(), "{e}");
        }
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
