//! `uplay_aux_ipc_pipe_`: Ubisoft's `uplay_aux_r1(64).dll` in the game (Denuvo-protected titles, e.g. UNO `3352`)
//! ↔ the launcher. The game connects as soon as it starts and blocks on `InitReq` until it gets an answer; Denuvo then
//! asks, through `ActivateReq`, for a game token (`GetCachedOrFreshTokenReq`) or a burn ticket (`GetBurnTicketReq`).
//!
//! Schema: `mg.protocol.uplayauxdll`, from the descriptor embedded in `uplay_aux_r164.dll`
//! (`proto_uplayauxdll/UplayAuxDll.proto`, launcher build of 2026-11-18); every message, field number, wire type and
//! `required`/`optional` below is that descriptor's. `required` scalars are plain fields (always encoded, zeros
//! included), as protoc's proto2 output writes them. Framing is the usual `u32` big-endian length prefix.
//!
//! The real launcher answers the token and burn-ticket requests from Ubisoft's demux `denuvo_service`, whose schema is
//! not in any binary we have (see `docs/protocol.md`, "Denuvo (`uplay_aux_ipc_pipe_`)"). Those answers come from a
//! [`DenuvoProvider`]; the default, [`NoDenuvo`], reports a connection error.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::auth::AccountSession;
use crate::framing::{read_frame, write_frame};
use crate::handler::AppState;

// ───────────────────────────── mg.protocol.uplayauxdll ─────────────────────────────

/// DLL → launcher. One of `init_req` / `activate_req` is set.
#[derive(Clone, PartialEq, Message)]
pub struct Req {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub init_req: Option<InitReq>,
    #[prost(message, optional, tag = "3")]
    pub activate_req: Option<ActivateReq>,
}

/// Launcher → DLL; echoes the request's `request_id`.
#[derive(Clone, PartialEq, Message)]
pub struct Rsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub init_rsp: Option<InitRsp>,
    #[prost(message, optional, tag = "3")]
    pub activate_rsp: Option<ActivateRsp>,
}

#[derive(Clone, PartialEq, Message)]
pub struct DevArgs {
    #[prost(bool, optional, tag = "1")]
    pub uat_only: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub struct InitReq {
    #[prost(uint32, required, tag = "1")]
    pub uplay_id: u32,
    #[prost(message, optional, tag = "2")]
    pub dev_args: Option<DevArgs>,
}

#[derive(Clone, PartialEq, Message)]
pub struct InitRsp {
    #[prost(enumeration = "InitResult", required, tag = "1")]
    pub result: i32,
    /// The launcher's process id. The DLL can check it against `GetNamedPipeServerProcessId` (it imports that).
    #[prost(uint32, optional, tag = "2")]
    pub uplay_pid: Option<u32>,
    #[prost(uint32, repeated, packed = "false", tag = "3")]
    pub addons_to_validate: Vec<u32>,
}

/// One of the three requests is set.
#[derive(Clone, PartialEq, Message)]
pub struct ActivateReq {
    #[prost(message, optional, tag = "1")]
    pub invalidate_cached_token_req: Option<InvalidateCachedTokenReq>,
    #[prost(message, optional, tag = "2")]
    pub get_cached_or_fresh_token_req: Option<GetCachedOrFreshTokenReq>,
    #[prost(message, optional, tag = "3")]
    pub get_burn_ticket_req: Option<GetBurnTicketReq>,
}

/// No field 1 in the schema: `InvalidateCachedTokenReq` has no response message.
#[derive(Clone, PartialEq, Message)]
pub struct ActivateRsp {
    #[prost(message, optional, tag = "2")]
    pub get_cached_or_fresh_token_rsp: Option<GetCachedOrFreshTokenRsp>,
    #[prost(message, optional, tag = "3")]
    pub get_burn_ticket_rsp: Option<GetBurnTicketRsp>,
}

#[derive(Clone, PartialEq, Message)]
pub struct InvalidateCachedTokenReq {}

/// Field numbers start at 2 in the schema.
#[derive(Clone, PartialEq, Message)]
pub struct GetCachedOrFreshTokenReq {
    /// Denuvo's activation request blob.
    #[prost(bytes = "vec", required, tag = "2")]
    pub request_token: Vec<u8>,
    #[prost(bool, required, tag = "3")]
    pub secure_dlc_enabled: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetBurnTicketReq {
    #[prost(bytes = "vec", required, tag = "2")]
    pub request_token: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetCachedOrFreshTokenRsp {
    #[prost(enumeration = "OperationResult", required, tag = "2")]
    pub result: i32,
    /// An [`ErrorType`] value (presumably; the schema types it as plain `uint32`).
    #[prost(uint32, optional, tag = "3")]
    pub error_code: Option<u32>,
    #[prost(bytes = "vec", optional, tag = "4")]
    pub game_token: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "5")]
    pub ownership_list: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetBurnTicketRsp {
    #[prost(enumeration = "OperationResult", required, tag = "2")]
    pub result: i32,
    #[prost(uint32, optional, tag = "3")]
    pub error_code: Option<u32>,
    #[prost(bytes = "vec", optional, tag = "4")]
    pub burn_ticket: Option<Vec<u8>>,
    #[prost(uint64, optional, tag = "5")]
    pub grace_period_sec: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum OperationResult {
    Ok = 1,
    InvalidArgument = 2,
    ConnectionError = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum InitResult {
    Success = 1,
    Failure = 2,
    ReconnectRequired = 3,
}

/// Declared in the schema but used by no message; `error_code` most likely carries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum ErrorType {
    ActivationLimitExceeded = 1,
    ActivationFailed = 2,
    NoOnlineConnection = 3,
    NoOwnership = 4,
    Timeout = 5,
    InternalServerError = 6,
    ErrorDetailCodeOnly = 7,
}

impl Rsp {
    pub fn init(request_id: Option<u32>, init: InitRsp) -> Self {
        Self { request_id, init_rsp: Some(init), activate_rsp: None }
    }

    pub fn activate(request_id: Option<u32>, activate: ActivateRsp) -> Self {
        Self { request_id, init_rsp: None, activate_rsp: Some(activate) }
    }
}

impl InitRsp {
    pub fn success(uplay_pid: u32) -> Self {
        Self { result: InitResult::Success as i32, uplay_pid: Some(uplay_pid), addons_to_validate: Vec::new() }
    }
}

// ───────────────────────────── Denuvo provider ─────────────────────────────

/// What Denuvo asked for, with the context a demux `denuvo_service` call would need.
#[derive(Clone, Debug)]
pub struct TokenRequest {
    /// The `InitReq.uplayId` of the connection (else the daemon's product id).
    pub uplay_id: u32,
    pub request_token: Vec<u8>,
    pub secure_dlc_enabled: bool,
    pub session: Option<AccountSession>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct GameToken {
    pub game_token: Vec<u8>,
    pub ownership_list: Option<Vec<u8>>,
}

impl std::fmt::Debug for GameToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GameToken")
            .field("game_token_len", &self.game_token.len())
            .field("ownership_list_len", &self.ownership_list.as_ref().map(Vec::len))
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct BurnTicket {
    pub burn_ticket: Vec<u8>,
    pub grace_period_sec: Option<u64>,
}

impl std::fmt::Debug for BurnTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BurnTicket")
            .field("burn_ticket_len", &self.burn_ticket.len())
            .field("grace_period_sec", &self.grace_period_sec)
            .finish()
    }
}

/// A failed activation, as the DLL is told about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivationError {
    pub result: OperationResult,
    pub error_code: Option<ErrorType>,
}

impl ActivationError {
    /// No way to reach Ubisoft's activation service.
    pub const OFFLINE: Self = Self { result: OperationResult::ConnectionError, error_code: Some(ErrorType::NoOnlineConnection) };

    pub fn new(result: OperationResult, error_code: Option<ErrorType>) -> Self {
        Self { result, error_code }
    }
}

/// Answers Denuvo's activation requests (the real launcher asks demux `denuvo_service`).
#[async_trait]
pub trait DenuvoProvider: Send + Sync {
    /// `false`: every request fails without trying; the handler then doesn't wait for a sign-in first.
    fn available(&self) -> bool {
        true
    }

    async fn game_token(&self, req: &TokenRequest) -> Result<GameToken, ActivationError>;

    async fn burn_ticket(&self, req: &TokenRequest) -> Result<BurnTicket, ActivationError>;
}

/// No activation service: every request reports [`ActivationError::OFFLINE`].
pub struct NoDenuvo;

#[async_trait]
impl DenuvoProvider for NoDenuvo {
    fn available(&self) -> bool {
        false
    }

    async fn game_token(&self, _: &TokenRequest) -> Result<GameToken, ActivationError> {
        Err(ActivationError::OFFLINE)
    }

    async fn burn_ticket(&self, _: &TokenRequest) -> Result<BurnTicket, ActivationError> {
        Err(ActivationError::OFFLINE)
    }
}

/// Activation state shared by every `uplay_aux` connection: the provider and the cached game tokens.
pub struct AuxState {
    provider: Arc<dyn DenuvoProvider>,
    /// Last game token per uplay id, with the request it answered (`GetCachedOrFreshTokenReq` reuses it).
    tokens: Mutex<HashMap<u32, CachedToken>>,
}

struct CachedToken {
    request_token: Vec<u8>,
    secure_dlc_enabled: bool,
    token: GameToken,
}

impl Default for AuxState {
    fn default() -> Self {
        Self::new(Arc::new(NoDenuvo))
    }
}

impl AuxState {
    pub fn new(provider: Arc<dyn DenuvoProvider>) -> Self {
        Self { provider, tokens: Mutex::new(HashMap::new()) }
    }

    fn cached(&self, uplay_id: u32, req: &GetCachedOrFreshTokenReq) -> Option<GameToken> {
        let tokens = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
        tokens
            .get(&uplay_id)
            .filter(|c| c.request_token == req.request_token && c.secure_dlc_enabled == req.secure_dlc_enabled)
            .map(|c| c.token.clone())
    }

    fn store(&self, uplay_id: u32, req: &GetCachedOrFreshTokenReq, token: GameToken) {
        let c = CachedToken { request_token: req.request_token.clone(), secure_dlc_enabled: req.secure_dlc_enabled, token };
        self.tokens.lock().unwrap_or_else(PoisonError::into_inner).insert(uplay_id, c);
    }

    fn invalidate(&self, uplay_id: u32) -> bool {
        self.tokens.lock().unwrap_or_else(PoisonError::into_inner).remove(&uplay_id).is_some()
    }
}

// ───────────────────────────── the pipe ─────────────────────────────

/// One `uplay_aux` connection.
#[derive(Debug, Default)]
pub struct AuxConn {
    /// `InitReq.uplayId`, once it has arrived.
    pub uplay_id: Option<u32>,
}

/// The reply to `req`, or `None` if it holds nothing we understand (logged by the caller).
pub async fn answer(state: &AppState, conn: &mut AuxConn, req: Req) -> Option<Rsp> {
    let id = req.request_id;
    if let Some(init) = req.init_req {
        let uat_only = init.dev_args.and_then(|d| d.uat_only);
        tracing::info!(request_id = ?id, uplay_id = init.uplay_id, ?uat_only, "uplay_aux InitReq");
        if init.uplay_id != state.product_id() {
            tracing::warn!(uplay_id = init.uplay_id, product = state.product_id(), "uplay_aux InitReq for another product; accepting it");
        }
        conn.uplay_id = Some(init.uplay_id);
        return Some(Rsp::init(id, InitRsp::success(std::process::id())));
    }
    let a = req.activate_req?;
    let uplay_id = conn.uplay_id.unwrap_or_else(|| {
        tracing::warn!("uplay_aux ActivateReq before InitReq; using the daemon's product id");
        state.product_id()
    });
    let aux = state.aux();
    if a.invalidate_cached_token_req.is_some() {
        let dropped = aux.invalidate(uplay_id);
        tracing::info!(request_id = ?id, uplay_id, dropped, "uplay_aux InvalidateCachedTokenReq");
        // The schema has no response message for it: acknowledge with an empty ActivateRsp.
        return Some(Rsp::activate(id, ActivateRsp::default()));
    }
    if let Some(t) = a.get_cached_or_fresh_token_req {
        tracing::info!(request_id = ?id, uplay_id, request_token_len = t.request_token.len(), secure_dlc = t.secure_dlc_enabled, "uplay_aux GetCachedOrFreshTokenReq");
        let result = match aux.cached(uplay_id, &t) {
            Some(token) => {
                tracing::info!(uplay_id, "uplay_aux: reusing the cached game token");
                Ok(token)
            }
            None => {
                let req = token_request(state, uplay_id, t.request_token.clone(), t.secure_dlc_enabled).await;
                let r = aux.provider.game_token(&req).await;
                if let Ok(token) = &r {
                    aux.store(uplay_id, &t, token.clone());
                }
                r
            }
        };
        let rsp = match result {
            Ok(token) => {
                tracing::info!(?token, "uplay_aux: game token granted");
                GetCachedOrFreshTokenRsp {
                    result: OperationResult::Ok as i32,
                    error_code: None,
                    game_token: Some(token.game_token),
                    ownership_list: token.ownership_list,
                }
            }
            Err(e) => {
                tracing::warn!(?e, "uplay_aux: no game token");
                GetCachedOrFreshTokenRsp {
                    result: e.result as i32,
                    error_code: e.error_code.map(|c| c as u32),
                    game_token: None,
                    ownership_list: None,
                }
            }
        };
        return Some(Rsp::activate(id, ActivateRsp { get_cached_or_fresh_token_rsp: Some(rsp), get_burn_ticket_rsp: None }));
    }
    if let Some(b) = a.get_burn_ticket_req {
        tracing::info!(request_id = ?id, uplay_id, request_token_len = b.request_token.len(), "uplay_aux GetBurnTicketReq");
        let req = token_request(state, uplay_id, b.request_token, false).await;
        let rsp = match aux.provider.burn_ticket(&req).await {
            Ok(t) => {
                tracing::info!(ticket = ?t, "uplay_aux: burn ticket granted");
                GetBurnTicketRsp {
                    result: OperationResult::Ok as i32,
                    error_code: None,
                    burn_ticket: Some(t.burn_ticket),
                    grace_period_sec: t.grace_period_sec,
                }
            }
            Err(e) => {
                tracing::warn!(?e, "uplay_aux: no burn ticket");
                GetBurnTicketRsp { result: e.result as i32, error_code: e.error_code.map(|c| c as u32), burn_ticket: None, grace_period_sec: None }
            }
        };
        return Some(Rsp::activate(id, ActivateRsp { get_cached_or_fresh_token_rsp: None, get_burn_ticket_rsp: Some(rsp) }));
    }
    None
}

async fn token_request(state: &AppState, uplay_id: u32, request_token: Vec<u8>, secure_dlc_enabled: bool) -> TokenRequest {
    // A provider that can't succeed gets no session: don't hold the game up waiting for a sign-in.
    let session = if state.aux().provider.available() { state.wait_for_session().await } else { None };
    TokenRequest { uplay_id, request_token, secure_dlc_enabled, session }
}

/// `uplay_aux_ipc_pipe_`: answer each request in order. Counts as a game connection while open.
pub async fn handle_uplay_aux<S>(stream: S, state: Arc<AppState>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let _open = state.game_connection();
    let (mut r, mut w) = tokio::io::split(stream);
    let mut conn = AuxConn::default();
    while let Some(frame) = read_frame(&mut r).await? {
        let rsp = match Req::decode(frame.as_slice()) {
            Ok(req) => answer(&state, &mut conn, req).await,
            Err(_) => None,
        };
        match rsp {
            Some(rsp) => write_frame(&mut w, &rsp.encode_to_vec()).await?,
            None => crate::handler::log_unknown("uplay_aux", &frame),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn decodes_unos_init_request() {
        // What UNO.exe sent on terminal_1_uplay_aux_ipc_pipe_ (the 7-byte payload).
        let req = Req::decode(unhex("0801120308981a").as_slice()).unwrap();
        assert_eq!(req.request_id, Some(1));
        assert!(req.activate_req.is_none());
        assert_eq!(req.init_req.map(|i| i.uplay_id), Some(3352));
    }

    #[test]
    fn init_rsp_encodes_required_fields() {
        let rsp = Rsp::init(Some(1), InitRsp::success(0x1234));
        // 1: 1, 2 { 1: 1 (Success), 2: 0x1234 }
        assert_eq!(rsp.encode_to_vec(), unhex("08011205080110b424"));
    }

    #[test]
    fn failed_token_rsp_keeps_required_result() {
        let e = ActivationError::OFFLINE;
        let rsp = GetCachedOrFreshTokenRsp { result: e.result as i32, error_code: e.error_code.map(|c| c as u32), game_token: None, ownership_list: None };
        // 2: 3 (connectionError), 3: 3 (NoOnlineConnection)
        assert_eq!(rsp.encode_to_vec(), unhex("10031803"));
    }
}
