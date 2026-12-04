//! What upc-lite says on each pipe. Transport-agnostic: every handler takes any async byte stream.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, WriteHalf};
use tokio::sync::watch;

use crate::auth::{AccountSession, AuthProvider, SteamTickets};
use crate::framing::{read_frame, write_frame};
use crate::proto::*;

/// How long an `InitReq` waits for the `game_start` login before answering without a session.
pub const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Raw avatar pixels as `AvatarRsp.2` carries them.
#[derive(Clone)]
pub struct AvatarData {
    pub pixels: Vec<u8>,
}

#[async_trait]
pub trait AvatarProvider: Send + Sync {
    async fn get_avatar(&self, profile_id: &str, size: u32) -> Option<AvatarData>;
}

/// No avatars (until the CDN provider lands).
pub struct StubAvatarProvider;

#[async_trait]
impl AvatarProvider for StubAvatarProvider {
    async fn get_avatar(&self, _profile_id: &str, _size: u32) -> Option<AvatarData> {
        None
    }
}

/// Shared by every pipe connection.
pub struct AppState {
    auth: Arc<dyn AuthProvider>,
    avatars: Arc<dyn AvatarProvider>,
    product_id: u32,
    init_timeout: Duration,
    /// `None` until a `game_start` login finishes; then the latest session (or `None` again never).
    session: watch::Sender<Option<AccountSession>>,
    /// Set when a login attempt has finished, successfully or not, so waiters stop waiting early.
    login_done: watch::Sender<bool>,
    ipc_active: AtomicUsize,
    ipc_served: AtomicBool,
    ipc_last_close: Mutex<Option<Instant>>,
}

impl AppState {
    pub fn new(auth: Arc<dyn AuthProvider>, avatars: Arc<dyn AvatarProvider>, product_id: u32) -> Self {
        Self {
            auth,
            avatars,
            product_id,
            init_timeout: DEFAULT_INIT_TIMEOUT,
            session: watch::channel(None).0,
            login_done: watch::channel(false).0,
            ipc_active: AtomicUsize::new(0),
            ipc_served: AtomicBool::new(false),
            ipc_last_close: Mutex::new(None),
        }
    }

    pub fn with_init_timeout(mut self, t: Duration) -> Self {
        self.init_timeout = t;
        self
    }

    pub fn session(&self) -> Option<AccountSession> {
        self.session.borrow().clone()
    }

    /// Number of `uplay_ipc` connections currently open.
    pub fn ipc_active(&self) -> usize {
        self.ipc_active.load(Ordering::SeqCst)
    }

    /// Whether any `uplay_ipc` connection has ever been accepted.
    pub fn ipc_served(&self) -> bool {
        self.ipc_served.load(Ordering::SeqCst)
    }

    /// When the game was last seen leaving: `Some` only if it has connected before and no `uplay_ipc`
    /// connection is open now.
    pub fn ipc_idle_since(&self) -> Option<Instant> {
        if !self.ipc_served() || self.ipc_active() > 0 {
            return None;
        }
        *self.ipc_last_close.lock().unwrap()
    }

    async fn login(&self, tickets: SteamTickets) {
        match self.auth.login_steam(&tickets).await {
            Ok(s) => {
                tracing::info!(profile_id = %s.profile_id, name = %s.display_name, "signed in to UbiServices");
                self.session.send_replace(Some(s));
            }
            Err(e) => tracing::error!(error = %e, "UbiServices sign-in failed; the game will start without a session"),
        }
        self.login_done.send_replace(true);
    }

    async fn wait_for_session(&self) -> Option<AccountSession> {
        let mut session = self.session.subscribe();
        let mut done = self.login_done.subscribe();
        let wait = async {
            loop {
                if let Some(s) = session.borrow_and_update().clone() {
                    return Some(s);
                }
                if *done.borrow_and_update() {
                    return None;
                }
                tokio::select! {
                    r = session.changed() => if r.is_err() { return None },
                    r = done.changed() => if r.is_err() { return None },
                }
            }
        };
        tokio::time::timeout(self.init_timeout, wait).await.unwrap_or(None)
    }
}

fn hex_preview(raw: &[u8]) -> String {
    let mut s: String = raw.iter().take(64).map(|b| format!("{b:02x}")).collect();
    if raw.len() > 64 {
        s.push('…');
    }
    s
}

fn log_unknown(pipe: &str, raw: &[u8]) {
    let (field, req_id) = inspect_unknown_req(raw).map_or((None, None), |(f, r)| (Some(f), r));
    tracing::warn!(pipe, ?field, ?req_id, len = raw.len(), hex = %hex_preview(raw), "unhandled request");
}

type SharedWriter<S> = Arc<tokio::sync::Mutex<WriteHalf<S>>>;

async fn reply<S: AsyncWrite, M: Message>(w: &SharedWriter<S>, m: &M) -> std::io::Result<()> {
    write_frame(&mut *w.lock().await, &m.encode_to_vec()).await
}

/// `game_start_ipc_pipe_`: answer the launcher's start request at once and sign in in the background,
/// like the real launcher (its first reply goes out ~50 ms after the request, before login finishes).
pub async fn handle_game_start<S>(stream: S, state: Arc<AppState>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut r, mut w) = tokio::io::split(stream);
    while let Some(frame) = read_frame(&mut r).await? {
        let info = GameStartIn::decode(frame.as_slice()).ok().and_then(|m| m.info().cloned());
        let Some(info) = info else {
            log_unknown("game_start", &frame);
            continue;
        };
        tracing::info!(
            launcher_build = ?info.launcher_build,
            product_id = ?info.product_id,
            args = ?info.game_args,
            has_steam = info.steam.is_some(),
            "game_start request"
        );
        let tickets = info.steam.as_ref().map(SteamTickets::from).unwrap_or_default();
        let st = state.clone();
        tokio::spawn(async move { st.login(tickets).await });
        for out in GameStartOut::handshake() {
            write_frame(&mut w, &out.encode_to_vec()).await?;
        }
    }
    w.shutdown().await.ok();
    Ok(())
}

/// `uplay_api_process_ipc_pipe_`: register each game process.
pub async fn handle_api_process<S>(stream: S, _state: Arc<AppState>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut r, mut w) = tokio::io::split(stream);
    while let Some(frame) = read_frame(&mut r).await? {
        match ApiProcessIn::decode(frame.as_slice()).ok().and_then(|m| m.register) {
            Some(reg) => {
                tracing::info!(product = reg.product_id, pid = reg.pid, api_version = reg.api_version, "game process registered");
                write_frame(&mut w, &ApiProcessOut::registered().encode_to_vec()).await?;
            }
            None => log_unknown("uplay_api_process", &frame),
        }
    }
    Ok(())
}

struct IpcGuard(Arc<AppState>);

impl IpcGuard {
    fn new(state: Arc<AppState>) -> Self {
        state.ipc_served.store(true, Ordering::SeqCst);
        state.ipc_active.fetch_add(1, Ordering::SeqCst);
        Self(state)
    }
}

impl Drop for IpcGuard {
    fn drop(&mut self) {
        *self.0.ipc_last_close.lock().unwrap() = Some(Instant::now());
        self.0.ipc_active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `uplay_ipc_pipe_`: the game API. Requests are answered in order, except avatars, which are fetched
/// concurrently so a slow download never holds up other replies.
pub async fn handle_ipc<S>(stream: S, state: Arc<AppState>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let _open = IpcGuard::new(state.clone());
    let (mut r, w) = tokio::io::split(stream);
    let w: SharedWriter<S> = Arc::new(tokio::sync::Mutex::new(w));
    while let Some(frame) = read_frame(&mut r).await? {
        let req = match IpcReq::decode(frame.as_slice()) {
            Ok(req) => req,
            Err(_) => {
                log_unknown("uplay_ipc", &frame);
                continue;
            }
        };
        if let Some(init) = req.init {
            tracing::info!(product = init.product_id, pid = init.pid, api_version = init.api_version, "InitReq");
            let session = state.wait_for_session().await;
            if session.is_none() {
                tracing::error!("InitReq: no UbiServices session; replying with an empty account and ticket");
            }
            let s = session.unwrap_or_default();
            let account = Account {
                profile_id: s.profile_id.clone(),
                display_name: s.display_name.clone(),
                username: s.username.clone(),
                email: s.email.clone(),
                alt_name: s.display_name.clone(),
                country: s.country.clone(),
            };
            let rsp = InitRsp::new(account, state.product_id, vec![state.product_id], s.ticket);
            reply(&w, &IpcRsp::init(rsp)).await?;
        } else if let Some(p) = req.product {
            let req_id = p.header.map_or(0, |h| h.req_id);
            tracing::debug!(req_id, "ProductReq");
            reply(&w, &IpcRsp::product(req_id, vec![ProductEntry::base_game(state.product_id)])).await?;
        } else if let Some(o) = req.overlay {
            let body = o.body.unwrap_or_default();
            tracing::debug!(req_id = body.req_id, kind = body.kind, "OverlayReq");
            reply(&w, &IpcRsp::overlay(body.req_id)).await?;
        } else if let Some(s) = req.store {
            let req_id = s.header.map_or(0, |h| h.req_id);
            tracing::debug!(req_id, "StoreReq (empty catalogue)");
            reply(&w, &IpcRsp::store(req_id)).await?;
        } else if let Some(a) = req.avatar {
            let body = a.body.unwrap_or_default();
            let (st, w) = (state.clone(), w.clone());
            tokio::spawn(async move {
                let pixels = st.avatars.get_avatar(&body.profile_id, body.size).await.map(|a| a.pixels).unwrap_or_default();
                tracing::debug!(req_id = body.req_id, profile = %body.profile_id, size = body.size, bytes = pixels.len(), "AvatarReq");
                if let Err(e) = reply(&w, &IpcRsp::avatar(body.req_id, pixels)).await {
                    tracing::debug!(error = %e, "avatar reply not delivered");
                }
            });
        } else {
            log_unknown("uplay_ipc", &frame);
        }
    }
    Ok(())
}

/// Pipes we don't implement: read and log whatever arrives, never reply.
pub async fn handle_stub<S>(pipe: String, stream: S) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut r, _w) = tokio::io::split(stream);
    tracing::warn!(pipe = %pipe, "client connected to a stub pipe");
    while let Some(frame) = read_frame(&mut r).await? {
        log_unknown(&pipe, &frame);
    }
    Ok(())
}
