//! What upc-lite says on each pipe. Transport-agnostic: every handler takes any async byte stream.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, WriteHalf};
use tokio::sync::watch;

use crate::auth::{game_app_id, AccountSession, AuthProvider, SteamTickets};
use crate::dmx::GameTicketProvider;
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

/// No avatars (tests, or when the CDN is disabled).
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
    /// Fetches the game's own ticket (demux) after sign-in; `None`: the game gets the launcher ticket.
    game_tickets: Option<Arc<dyn GameTicketProvider>>,
    product_id: u32,
    init_timeout: Duration,
    /// The launcher's install directory (upc-lite's own, since it sits at `upc.exe`'s path): saves go under
    /// `<dir>/savegames/` (`InitRsp.17`). `None`: no savegame directory is sent.
    launcher_dir: Option<PathBuf>,
    /// `None` until a `game_start` login finishes; then the latest session (or `None` again never).
    session: watch::Sender<Option<AccountSession>>,
    /// Set when a login attempt has finished, successfully or not, so waiters stop waiting early.
    login_done: watch::Sender<bool>,
    ipc_active: AtomicUsize,
    ipc_served: AtomicBool,
    /// Open game connections on `uplay_api_process` or `uplay_ipc` (Siege's middle start-up stage
    /// only ever opens `uplay_api_process`).
    game_active: AtomicUsize,
    game_served: AtomicBool,
    game_last_close: Mutex<Option<Instant>>,
}

impl AppState {
    pub fn new(auth: Arc<dyn AuthProvider>, avatars: Arc<dyn AvatarProvider>, product_id: u32) -> Self {
        Self {
            auth,
            avatars,
            game_tickets: None,
            product_id,
            init_timeout: DEFAULT_INIT_TIMEOUT,
            launcher_dir: None,
            session: watch::channel(None).0,
            login_done: watch::channel(false).0,
            ipc_active: AtomicUsize::new(0),
            ipc_served: AtomicBool::new(false),
            game_active: AtomicUsize::new(0),
            game_served: AtomicBool::new(false),
            game_last_close: Mutex::new(None),
        }
    }

    pub fn with_game_tickets(mut self, p: Arc<dyn GameTicketProvider>) -> Self {
        self.game_tickets = Some(p);
        self
    }

    pub fn with_init_timeout(mut self, t: Duration) -> Self {
        self.init_timeout = t;
        self
    }

    /// Where `savegames/` lives (normally the directory of `upc.exe`, i.e. ours).
    pub fn with_launcher_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.launcher_dir = Some(dir.into());
        self
    }

    /// `InitRsp.17` for `account_id`, after making sure the directory exists (best effort: the game may still
    /// manage, and a failure is logged).
    async fn prepare_savegames(&self, account_id: &str) -> Option<String> {
        let dir = self.launcher_dir.as_deref()?;
        let Some(path) = savegame_dir(dir, account_id, self.product_id) else {
            tracing::warn!("InitRsp: no usable account id; sending no savegame directory");
            return None;
        };
        // A few directory creations at most, once per InitReq: not worth a blocking-pool hop.
        match std::fs::create_dir_all(&path) {
            Ok(()) => tracing::info!(%path, "InitRsp savegame directory"),
            Err(e) => tracing::warn!(%path, error = %e, "cannot create the savegame directory; sending it anyway"),
        }
        Some(path)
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

    /// Whether any game process has ever connected (`uplay_api_process` or `uplay_ipc`).
    pub fn game_served(&self) -> bool {
        self.game_served.load(Ordering::SeqCst)
    }

    /// When the game was last seen leaving: `Some` only if it has connected before and no
    /// `uplay_api_process` or `uplay_ipc` connection is open now.
    pub fn game_idle_since(&self) -> Option<Instant> {
        if !self.game_served() || self.game_active.load(Ordering::SeqCst) > 0 {
            return None;
        }
        *self.game_last_close.lock().unwrap()
    }

    async fn login(&self, tickets: SteamTickets) {
        match self.auth.login_steam(&tickets).await {
            Ok(mut s) => {
                tracing::info!(profile_id = %s.profile_id, name = %s.display_name, "signed in to UbiServices");
                // Published only after the game ticket attempt, so InitReq waits for the ticket the game needs.
                if let Some(p) = &self.game_tickets {
                    match p.game_ticket(&s, &tickets, self.product_id).await {
                        Ok(t) => {
                            tracing::info!(game_ticket_len = t.len(), "got the game ticket from demux");
                            s.game_ticket = Some(t.into_string());
                        }
                        Err(e) => tracing::error!(error = %e, "demux game ticket failed; the game gets the launcher ticket"),
                    }
                }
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

/// What we log about a request we don't understand.
#[derive(Debug, PartialEq, Eq)]
struct UnknownInfo {
    field: Option<u32>,
    req_id: Option<u32>,
    len: usize,
    hex: Option<String>,
}

/// Raw bytes are only dumped for the game API pipes; `game_start` carries Steam tickets and the stub
/// pipes carry content we know nothing about, so those log field numbers and lengths only.
fn describe_unknown(pipe: &str, raw: &[u8]) -> UnknownInfo {
    let (field, req_id) = inspect_unknown_req(raw).map_or((None, None), |(f, r)| (Some(f), r));
    let hex = matches!(pipe, "uplay_ipc" | "uplay_api_process").then(|| hex_preview(raw));
    UnknownInfo { field, req_id, len: raw.len(), hex }
}

fn log_unknown(pipe: &str, raw: &[u8]) {
    let i = describe_unknown(pipe, raw);
    tracing::warn!(pipe, field = ?i.field, req_id = ?i.req_id, len = i.len, hex = ?i.hex, "unhandled request");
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
        // The handshake reply is constant, so it goes out whatever the request held: a field we
        // can't parse must never block the launch.
        match GameStartIn::decode(frame.as_slice()).ok().and_then(|m| m.info().cloned()) {
            Some(info) => {
                tracing::info!(
                    launcher_build = ?info.launcher_build,
                    product_id = ?info.product_id,
                    args = %String::from_utf8_lossy(info.game_args.as_deref().unwrap_or_default()),
                    has_steam = info.steam.is_some(),
                    "game_start request"
                );
                match info.steam.as_ref() {
                    Some(steam) => {
                        let (st, tickets) = (state.clone(), SteamTickets::from(steam));
                        tokio::spawn(async move { st.login(tickets).await });
                    }
                    None => tracing::error!("game_start request has no Steam block; cannot sign in"),
                }
            }
            None => log_unknown("game_start", &frame),
        }
        for out in GameStartOut::handshake() {
            write_frame(&mut w, &out.encode_to_vec()).await?;
        }
    }
    w.shutdown().await.ok();
    Ok(())
}

/// `uplay_api_process_ipc_pipe_`: register each game process.
pub async fn handle_api_process<S>(stream: S, state: Arc<AppState>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let _open = GameConnGuard::new(state, false);
    let (mut r, mut w) = tokio::io::split(stream);
    while let Some(frame) = read_frame(&mut r).await? {
        match ApiProcessIn::decode(frame.as_slice()) {
            Ok(ApiProcessIn { register: Some(reg) }) => {
                tracing::info!(product = reg.product_id, pid = reg.pid, api_version = reg.api_version, "game process registered");
                write_frame(&mut w, &ApiProcessOut::registered().encode_to_vec()).await?;
            }
            Ok(_) => log_unknown("uplay_api_process", &frame),
            // Registration is the only request seen on this pipe and its reply is constant: answer it
            // even if a field changed shape, rather than leave the game waiting.
            Err(_) => {
                log_unknown("uplay_api_process", &frame);
                write_frame(&mut w, &ApiProcessOut::registered().encode_to_vec()).await?;
            }
        }
    }
    Ok(())
}

/// Counts a game connection as open for its lifetime (for the idle-exit timer).
struct GameConnGuard {
    state: Arc<AppState>,
    ipc: bool,
}

impl GameConnGuard {
    fn new(state: Arc<AppState>, ipc: bool) -> Self {
        state.game_served.store(true, Ordering::SeqCst);
        state.game_active.fetch_add(1, Ordering::SeqCst);
        if ipc {
            state.ipc_served.store(true, Ordering::SeqCst);
            state.ipc_active.fetch_add(1, Ordering::SeqCst);
        }
        Self { state, ipc }
    }
}

impl Drop for GameConnGuard {
    fn drop(&mut self) {
        *self.state.game_last_close.lock().unwrap() = Some(Instant::now());
        if self.ipc {
            self.state.ipc_active.fetch_sub(1, Ordering::SeqCst);
        }
        self.state.game_active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `uplay_ipc_pipe_`: the game API. Requests are answered in order, except avatars, which are fetched
/// concurrently so a slow download never holds up other replies.
pub async fn handle_ipc<S>(stream: S, state: Arc<AppState>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let _open = GameConnGuard::new(state.clone(), true);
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
            let (ticket, source) = match s.game_ticket {
                Some(t) => (t, "demux game ticket"),
                None => (s.ticket, "launcher ticket"),
            };
            tracing::info!(ticket_len = ticket.len(), source, "InitRsp ticket");
            let savegames = state.prepare_savegames(&account.profile_id).await;
            let rsp = InitRsp::new(account, state.product_id, vec![state.product_id], ticket)
                .with_app_id(game_app_id(state.product_id))
                .with_savegames(savegames);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_dumps_hex_only_on_pipes_without_secrets() {
        let raw = [0x0a, 0x03, b'T', b'K', b'N'];
        assert!(describe_unknown("uplay_ipc", &raw).hex.is_some());
        assert!(describe_unknown("uplay_api_process", &raw).hex.is_some());
        // game_start carries Steam tickets; stub pipes carry unknown content.
        let gs = describe_unknown("game_start", &raw);
        assert_eq!((gs.field, gs.len, gs.hex), (Some(1), 5, None));
        assert_eq!(describe_unknown(r"\\.\pipe\terminal_1_uplay_overlay_ipc_pipe_", &raw).hex, None);
    }
}
