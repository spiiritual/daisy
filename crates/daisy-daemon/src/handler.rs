//! What daisy-daemon says on each pipe. Transport-agnostic: every handler takes any async byte stream.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use daisy_ipc::{DaemonEvent, FriendInfo, FriendRequestInfo, SessionSummary, UiCommand};
use prost::Message;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, WriteHalf};
use tokio::sync::{broadcast, mpsc, watch};

use crate::auth::{game_app_id, AccountSession, AuthProvider, SteamTickets};
use crate::chat::{ChatBackend, ChatState};
use crate::club::{ClubBackend, ClubState};
use crate::dmx::GameTicketProvider;
use crate::framing::{read_frame, write_frame};
use crate::friends::FriendsState;
use crate::overlay::{OverlayCommand, OverlayRegistry};
use crate::overlay_method::{self, OverlayMethodCache};
use crate::profiles::ProfileLookup;
use crate::proto::*;
use crate::social::SocialState;
use crate::uplay_aux::{AuxState, DenuvoProvider};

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

/// Where a profile's saves go: the launcher directory whose `savegames/` `InitRsp.17` points into.
pub type LauncherDirFor = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

/// Shared by every pipe connection.
pub struct AppState {
    auth: Arc<dyn AuthProvider>,
    avatars: Arc<dyn AvatarProvider>,
    /// Demux game tickets after sign-in; `None`: the game gets the launcher ticket.
    game_tickets: Option<Arc<dyn GameTicketProvider>>,
    product_id: u32,
    init_timeout: Duration,
    /// Saves go under `<dir>/savegames/` (`InitRsp.17`); `None`: no savegame directory is sent.
    launcher_dir: Option<PathBuf>,
    /// The save root for the profile that signed in, when that depends on which account it is (see
    /// [`AppState::with_launcher_dir_for`]); takes precedence over `launcher_dir`.
    launcher_dir_for: Option<LauncherDirFor>,
    session: watch::Sender<Option<AccountSession>>,
    /// A login attempt has finished (successfully or not), so waiters stop early.
    login_done: watch::Sender<bool>,
    /// The session comes from [`AppState::set_session`] (a direct launch), not a `game_start` Steam login.
    preauthenticated: AtomicBool,
    /// The Steam tickets of a `game_start` that came while a stored-account sign-in was under way, kept in case that
    /// sign-in fails ([`AppState::fall_back_to_steam`]). Its lock also orders that hand-over against `game_start`.
    steam_fallback: Mutex<Option<SteamTickets>>,
    /// The profile `run` is signing in (known before the sign-in finishes; see [`AppState::expect_session`]).
    expected_profile: Option<String>,
    game_start_seen: AtomicBool,
    /// The `game_start` grant has been written; `run` then releases `-gamelauncher_wait_handle`.
    start_granted: watch::Sender<bool>,
    ipc_active: AtomicUsize,
    ipc_served: AtomicBool,
    /// A game's `InitReq` has been answered (its Denuvo activation, which comes first, is over).
    game_initialized: watch::Sender<bool>,
    /// Open `uplay_api_process` or `uplay_ipc` connections (Siege's middle stage only opens the former).
    game_active: AtomicUsize,
    game_served: AtomicBool,
    game_last_close: Mutex<Option<Instant>>,
    /// Pids the game processes registered on `uplay_api_process`.
    registered_pids: Mutex<Vec<u32>>,
    /// Open `uplay_ipc` connections by id, for server-initiated pushes.
    ipc_conns: Mutex<HashMap<u64, IpcConn>>,
    next_conn_id: AtomicU64,
    /// Held while pushing, so overlay state pushes go out in the order they were set.
    overlay_open: Mutex<bool>,
    /// `overlay64.dll` connections and their in-game surfaces (`crate::overlay`).
    overlays: OverlayRegistry,
    /// What product configurations said about the overlay ([`crate::overlay_method`]).
    overlay_methods: Option<OverlayMethodCache>,
    /// This session's overlay injection method: decided once (at `game_start`, or when a game connects without one)
    /// so the game starter, the process registration and `InitRsp` all say the same.
    overlay_injection: OnceLock<OverlayInjectionMethod>,
    /// An `OverlayShowReq` that came while no UI was connected, and when: the next UI to connect within
    /// [`PENDING_SHOW_TTL`] gets it.
    pending_show: Mutex<Option<(Instant, DaemonEvent)>>,
    events: broadcast::Sender<DaemonEvent>,
    control_clients: Mutex<usize>,
    aux: AuxState,
    friends: FriendsState,
    social: SocialState,
    /// Chat channels and messages (fed by `crate::chat::run`).
    chat: ChatState,
    /// The Club panel (fed by `crate::club::run`).
    club: ClubState,
    /// Finds players by name for "Add friend".
    profiles: Option<Arc<dyn ProfileLookup>>,
    /// The session is over ([`AppState::close`]): tasks started with [`AppState::spawn`] stop.
    closed: watch::Sender<bool>,
}

/// One open `uplay_ipc` connection.
struct IpcConn {
    /// Unprompted frames; the connection's writer task drains it.
    push: mpsc::UnboundedSender<IpcRsp>,
    /// From its `InitReq`.
    pid: Option<u32>,
    /// `InitRsp` has gone out: only then does it get pushes.
    ready: bool,
    /// Its `InitReq` set `subSystemMultiplayer`: invites go to it as `MultiplayerRsp` pushes.
    multiplayer: bool,
}

/// How long an overlay request made while daisy-app was not running is kept for it. Short: an overlay that pops up long
/// after the button was pressed (the player has moved on) is worse than none.
pub const PENDING_SHOW_TTL: Duration = Duration::from_secs(5);

/// How many control-pipe events may queue for a slow UI client before it is sent a fresh snapshot instead.
const EVENT_BUFFER: usize = 64;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn summary(s: &AccountSession) -> SessionSummary {
    SessionSummary {
        profile_id: s.profile_id.clone(),
        display_name: s.display_name.clone(),
        username: s.username.clone(),
    }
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
            launcher_dir_for: None,
            session: watch::channel(None).0,
            login_done: watch::channel(false).0,
            preauthenticated: AtomicBool::new(false),
            steam_fallback: Mutex::new(None),
            expected_profile: None,
            game_start_seen: AtomicBool::new(false),
            start_granted: watch::channel(false).0,
            ipc_active: AtomicUsize::new(0),
            ipc_served: AtomicBool::new(false),
            game_initialized: watch::channel(false).0,
            game_active: AtomicUsize::new(0),
            game_served: AtomicBool::new(false),
            game_last_close: Mutex::new(None),
            registered_pids: Mutex::new(Vec::new()),
            ipc_conns: Mutex::new(HashMap::new()),
            next_conn_id: AtomicU64::new(1),
            overlay_open: Mutex::new(false),
            overlays: OverlayRegistry::default(),
            overlay_methods: None,
            overlay_injection: OnceLock::new(),
            pending_show: Mutex::new(None),
            events: broadcast::channel(EVENT_BUFFER).0,
            control_clients: Mutex::new(0),
            aux: AuxState::default(),
            friends: FriendsState::default(),
            social: SocialState::default(),
            chat: ChatState::default(),
            club: ClubState::default(),
            profiles: None,
            closed: watch::channel(false).0,
        }
    }

    /// End this session: every task started with [`Self::spawn`] stops at its next await point, so nothing keeps the
    /// state (or a connection) alive after the game is gone.
    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    /// Whether [`Self::close`] was called.
    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Run `fut` until it finishes or the session is [closed](Self::close). Background work that belongs to the
    /// session goes through here rather than a bare `tokio::spawn`.
    pub fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut closed = self.closed.subscribe();
        drop(tokio::spawn(async move {
            tokio::select! {
                () = fut => {}
                _ = closed.wait_for(|c| *c) => {}
            }
        }));
    }

    pub fn product_id(&self) -> u32 {
        self.product_id
    }

    /// Read what product configurations said about the overlay from `cache` (when the game starter asks).
    pub fn with_overlay_methods(mut self, cache: OverlayMethodCache) -> Self {
        self.overlay_methods = Some(cache);
        self
    }

    /// The overlay injection method for a launch through the game starter (`game_start`), decided once per session:
    /// the product's configuration as last seen, else [`overlay_method::fallback`].
    pub fn overlay_injection_for_start(&self, product_id: u32, steam_mode: bool) -> OverlayInjectionMethod {
        *self.overlay_injection.get_or_init(|| {
            let known = self.overlay_methods.as_ref().and_then(|c| c.get(product_id));
            let (method, source) = overlay_method::choose(known, product_id, steam_mode);
            tracing::info!(product_id, steam_mode, ?method, ?source, "overlay injection method");
            method
        })
    }

    /// The method this session's game was started with. A game that connects without having asked the game starter
    /// gets `SDK`: nothing loaded the overlay into it, so only its SDK can.
    pub fn overlay_injection(&self) -> OverlayInjectionMethod {
        *self.overlay_injection.get_or_init(|| {
            let source = overlay_method::MethodSource::NoGameStarter;
            tracing::info!(product_id = self.product_id, method = ?OverlayInjectionMethod::Sdk, ?source, "overlay injection method");
            OverlayInjectionMethod::Sdk
        })
    }

    /// Look players up by name with `p` ("Add friend").
    pub fn with_profiles(mut self, p: Arc<dyn ProfileLookup>) -> Self {
        self.profiles = Some(p);
        self
    }

    pub fn profiles(&self) -> Option<&Arc<dyn ProfileLookup>> {
        self.profiles.as_ref()
    }

    /// Friend pickers, game invites and the game's published session.
    pub fn social(&self) -> &SocialState {
        &self.social
    }

    /// Chat through `backend` (nothing is fetched until `crate::chat::run` or a command asks).
    pub fn with_chat(mut self, backend: Arc<dyn ChatBackend>) -> Self {
        self.chat = ChatState::new(backend);
        self
    }

    /// The Club panel through `backend` (nothing is fetched until `crate::club::run` or a command asks).
    pub fn with_club(mut self, backend: Arc<dyn ClubBackend>) -> Self {
        self.club = ClubState::new(backend);
        self
    }

    pub fn chat(&self) -> &ChatState {
        &self.chat
    }

    pub fn club(&self) -> &ClubState {
        &self.club
    }

    /// Push `rsp` to `uplay_ipc` connection `conn` (if it is still open).
    pub(crate) fn push_to(&self, conn: u64, rsp: IpcRsp) {
        if let Some(c) = lock(&self.ipc_conns).get(&conn) {
            let _ = c.push.send(rsp);
        }
    }

    /// Push to every ready `uplay_ipc` connection what `make(multiplayer)` builds for it; how many it went to.
    pub(crate) fn push_ready(&self, make: impl Fn(bool) -> IpcRsp) -> usize {
        lock(&self.ipc_conns).values().filter(|c| c.ready && c.push.send(make(c.multiplayer)).is_ok()).count()
    }

    /// How many `uplay_ipc` connections are ready for pushes (a game is connected and initialized).
    pub(crate) fn ready_game_conns(&self) -> usize {
        lock(&self.ipc_conns).values().filter(|c| c.ready).count()
    }

    /// The game pid of `uplay_ipc` connection `conn`, once it has sent `InitReq`.
    pub(crate) fn ipc_conn_pid(&self, conn: u64) -> Option<u32> {
        lock(&self.ipc_conns).get(&conn).and_then(|c| c.pid)
    }

    /// Denuvo activation state (`uplay_aux_ipc_pipe_`).
    pub fn aux(&self) -> &AuxState {
        &self.aux
    }

    /// Answer `uplay_aux` token / burn-ticket requests with `p` (default: [`crate::uplay_aux::NoDenuvo`]).
    pub fn with_denuvo(mut self, p: Arc<dyn DenuvoProvider>) -> Self {
        self.aux = std::mem::take(&mut self.aux).with_provider(p);
        self
    }

    /// Keep Denuvo game tokens across launches in `cache` (cleared by `InvalidateCachedTokenReq`).
    pub fn with_token_cache(mut self, cache: Arc<crate::launch_cache::TokenCache>) -> Self {
        self.aux = std::mem::take(&mut self.aux).with_disk(cache);
        self
    }

    /// Counts as an open game connection until dropped (for the idle-exit timer).
    pub(crate) fn game_connection(self: &Arc<Self>) -> impl Drop {
        GameConnGuard::new(self.clone(), false)
    }

    /// Live [`DaemonEvent`]s from now on (what each control-pipe client forwards).
    pub fn subscribe_events(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events.subscribe()
    }

    pub(crate) fn emit(&self, e: DaemonEvent) {
        // An error only means no UI is connected right now.
        let _ = self.events.send(e);
    }

    /// The current state, as sent to a control client when it connects.
    pub fn snapshot(&self) -> DaemonEvent {
        DaemonEvent::Snapshot {
            session: self.session().as_ref().map(summary),
            active_game_pids: self.active_game_pids(),
            product_id: self.product_id,
            overlay_open: self.overlay_open(),
            friends: self.friends.friends(),
            requests: self.friends.requests(),
            presence: self.friends.presence(),
            pickers: self.social.pickers(),
            invites: self.social.invites(),
            chat_channels: self.chat_channels(),
            club: Box::new(self.club_info()),
            overlay_surfaces: self.overlays.surfaces(),
        }
    }

    /// `overlay64.dll` connections and their in-game surfaces.
    pub fn overlays(&self) -> &OverlayRegistry {
        &self.overlays
    }

    /// Friends, requests and our presence (fed by `crate::friends::spawn`).
    pub fn friends(&self) -> &FriendsState {
        &self.friends
    }

    /// A new friends list: kept for snapshots and, if it changed, sent to UI clients as
    /// [`DaemonEvent::FriendsUpdated`].
    pub fn publish_friends(&self, friends: Vec<FriendInfo>, requests: Vec<FriendRequestInfo>) {
        if self.friends.replace(friends.clone(), requests.clone()) {
            self.emit(DaemonEvent::FriendsUpdated { friends, requests });
        }
    }

    /// The current session and every later one (`None` until the first sign-in).
    pub fn subscribe_session(&self) -> watch::Receiver<Option<AccountSession>> {
        self.session.subscribe()
    }

    pub fn overlay_open(&self) -> bool {
        *lock(&self.overlay_open)
    }

    /// Record the overlay as open or closed. On a change, tell UI clients, push `OverlayStateChangedPush` to every
    /// ready `uplay_ipc` connection and `UiOpenedPush` / `UiClosedPush` to every `overlay64.dll` connection (which
    /// hands the game's input to the overlay, or back); returns how many `uplay_ipc` connections it was queued for
    /// (`0` when nothing changed).
    pub fn set_overlay_open(&self, open: bool) -> usize {
        let mut current = lock(&self.overlay_open);
        if *current == open {
            tracing::debug!(open, "overlay state unchanged; nothing pushed");
            return 0;
        }
        *current = open;
        // Under the lock, so UI clients and the DLLs see state changes in the order they happened.
        self.emit(DaemonEvent::OverlayStateChanged { open });
        self.overlays.broadcast(OverlayCommand::Ui { open });
        let sent = self.push_ready(|_| IpcRsp::overlay_state(open));
        tracing::info!(open, connections = sent, "OverlayStateChangedPush");
        sent
    }

    /// The connection's `InitRsp` has gone out: from now on it gets pushes, starting with "open" if the overlay is
    /// (a fresh connection assumes it's hidden).
    fn mark_ipc_ready(&self, id: u64) {
        // Same lock order as `set_overlay_open`, so a change can't slip between the two and be missed.
        let open = lock(&self.overlay_open);
        let mut conns = lock(&self.ipc_conns);
        let Some(c) = conns.get_mut(&id) else { return };
        if c.ready {
            return;
        }
        c.ready = true;
        self.game_initialized.send_replace(true);
        if *open {
            tracing::info!(pid = ?c.pid, "overlay is open; telling the newly initialised connection");
            let _ = c.push.send(IpcRsp::overlay_state(true));
        }
    }

    /// Pids of the game processes whose `uplay_ipc` connection has sent `InitReq` (sorted, no duplicates).
    pub fn active_game_pids(&self) -> Vec<u32> {
        Self::pids(&lock(&self.ipc_conns))
    }

    fn pids(conns: &HashMap<u64, IpcConn>) -> Vec<u32> {
        let mut pids: Vec<u32> = conns.values().filter_map(|c| c.pid).collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// Keep an overlay request for the next UI to connect (none is connected now).
    pub(crate) fn keep_show_request(&self, event: DaemonEvent) {
        *lock(&self.pending_show) = Some((Instant::now(), event));
    }

    /// Whether the game asked to show the overlay while no UI was connected (the overlay supervisor then starts
    /// daisy-app without waiting).
    pub fn overlay_show_pending(&self) -> bool {
        lock(&self.pending_show).as_ref().is_some_and(|(at, _)| at.elapsed() < PENDING_SHOW_TTL)
    }

    /// Every pid a game process has told us (`uplay_api_process` registration or `InitReq`), sorted, no duplicates.
    pub fn game_pids_seen(&self) -> Vec<u32> {
        let mut pids = lock(&self.registered_pids).clone();
        pids.extend(self.active_game_pids());
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// Number of control-pipe (UI) clients currently connected.
    pub fn control_clients(&self) -> usize {
        *lock(&self.control_clients)
    }

    fn register_ipc(&self) -> (u64, mpsc::UnboundedReceiver<IpcRsp>) {
        let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let (push, rx) = mpsc::unbounded_channel();
        lock(&self.ipc_conns).insert(id, IpcConn { push, pid: None, ready: false, multiplayer: false });
        (id, rx)
    }

    /// Change the registry with `f`; UI clients hear of any change to the pid list (under the lock, so in order).
    fn update_conns(&self, f: impl FnOnce(&mut HashMap<u64, IpcConn>)) {
        let mut conns = lock(&self.ipc_conns);
        let before = Self::pids(&conns);
        f(&mut conns);
        let after = Self::pids(&conns);
        if after != before {
            self.emit(DaemonEvent::GamePidsUpdated { active_game_pids: after });
        }
    }

    fn set_ipc_pid(&self, id: u64, pid: u32, multiplayer: bool) {
        self.update_conns(|conns| {
            if let Some(c) = conns.get_mut(&id) {
                c.pid = Some(pid);
                c.multiplayer = multiplayer;
            }
        });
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

    /// Saves under the directory `f` picks for the profile that signs in (`listen` doesn't know which of several
    /// stored accounts that will be until demux has answered). `f` returning `None` sends no savegame directory.
    pub fn with_launcher_dir_for(mut self, f: LauncherDirFor) -> Self {
        self.launcher_dir_for = Some(f);
        self
    }

    /// `InitRsp.17` for `account_id`, after making sure the directory exists (best effort).
    async fn prepare_savegames(&self, account_id: &str) -> Option<String> {
        let dir = match &self.launcher_dir_for {
            Some(f) => f(account_id)?,
            None => self.launcher_dir.clone()?,
        };
        let Some(path) = savegame_dir(&dir, account_id, self.product_id) else {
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

    /// A direct `run` launch whose sign-in for `profile_id` is still under way: `game_start` is granted without
    /// Steam, and `InitReq` waits until [`Self::set_session`] (or [`Self::fail_login`]).
    pub fn expect_session(mut self, profile_id: impl Into<String>) -> Self {
        self.preauthenticated.store(true, Ordering::SeqCst);
        self.expected_profile = Some(profile_id.into());
        self
    }

    /// The signed-in profile, else the one `run` is signing in.
    pub fn profile_hint(&self) -> Option<String> {
        self.session.borrow().as_ref().map(|s| s.profile_id.clone()).or_else(|| self.expected_profile.clone())
    }

    /// The sign-in failed: waiters stop and the game starts without a session.
    pub fn fail_login(&self) {
        self.login_done.send_replace(true);
    }

    /// A stored-account sign-in ([`Self::expect_session`]) failed: sign in with the Steam ticket `game_start` brought
    /// instead, as launcher mode would. Starts that sign-in if `game_start` already came; otherwise a `game_start`
    /// from now on signs in with Steam. Returns whether a Steam sign-in was started (else the caller gives up with
    /// [`Self::fail_login`]).
    pub fn fall_back_to_steam(self: &Arc<Self>) -> bool {
        let mut pending = lock(&self.steam_fallback);
        self.preauthenticated.store(false, Ordering::SeqCst);
        let Some(tickets) = pending.take() else { return false };
        drop(pending);
        tracing::info!("signing in with the game's Steam ticket instead");
        let st = self.clone();
        self.spawn(async move { st.login(tickets).await });
        true
    }

    /// Start already signed in (a direct `run` launch: no `game_start` handshake will come). See [`Self::set_session`].
    pub fn with_session(self, session: AccountSession) -> Self {
        self.set_session(session);
        self
    }

    /// Install a session signed in elsewhere and mark login as done, so `InitReq` answers at once. UI clients get
    /// [`DaemonEvent::SessionUpdated`] and a fresh [`DaemonEvent::Snapshot`].
    pub fn set_session(&self, session: AccountSession) {
        tracing::info!(profile_id = %session.profile_id, name = %session.display_name, product_id = self.product_id, "using a pre-authenticated session");
        let summary = summary(&session);
        self.preauthenticated.store(true, Ordering::SeqCst);
        self.session.send_replace(Some(session));
        self.login_done.send_replace(true);
        self.emit(DaemonEvent::SessionUpdated { session: summary });
        self.emit(self.snapshot());
    }

    /// Whether the session was handed in pre-authenticated ([`Self::set_session`]) rather than from `game_start`.
    pub fn preauthenticated(&self) -> bool {
        self.preauthenticated.load(Ordering::SeqCst)
    }

    /// Whether `UbisoftGameLauncher.exe` has sent a `game_start` request (it is starting the game for us).
    pub fn game_start_seen(&self) -> bool {
        self.game_start_seen.load(Ordering::SeqCst)
    }

    /// Whether a `game_start` grant has gone out (see [`Self::wait_start_granted`]).
    pub fn start_granted(&self) -> bool {
        *self.start_granted.borrow()
    }

    /// Resolves once a `game_start` request has been answered with the grant.
    pub async fn wait_start_granted(&self) {
        let mut rx = self.start_granted.subscribe();
        // The sender lives in `self`, so the channel can't close while we wait.
        let _ = rx.wait_for(|granted| *granted).await;
    }

    /// Number of `uplay_ipc` connections currently open.
    pub fn ipc_active(&self) -> usize {
        self.ipc_active.load(Ordering::SeqCst)
    }

    /// Whether any `uplay_ipc` connection has ever been accepted.
    pub fn ipc_served(&self) -> bool {
        self.ipc_served.load(Ordering::SeqCst)
    }

    /// Returns once a game's `InitReq` has been answered (at once if one already was).
    pub async fn wait_for_game_init(&self) {
        let mut rx = self.game_initialized.subscribe();
        let _ = rx.wait_for(|done| *done).await;
    }

    /// Whether any game process has ever connected (`uplay_api_process` or `uplay_ipc`).
    pub fn game_served(&self) -> bool {
        self.game_served.load(Ordering::SeqCst)
    }

    /// When the game was last seen leaving: `Some` only if it has connected and no game connection is open now.
    pub fn game_idle_since(&self) -> Option<Instant> {
        if !self.game_served() || self.game_active.load(Ordering::SeqCst) > 0 {
            return None;
        }
        *self.game_last_close.lock().unwrap()
    }

    async fn login(&self, tickets: SteamTickets) {
        let started = Instant::now();
        match self.auth.login_steam_session(&tickets).await {
            Ok(mut s) => {
                tracing::info!(profile_id = %s.profile_id, name = %s.display_name, ms = started.elapsed().as_millis() as u64, "signed in to UbiServices");
                // The user lookup and the demux game ticket need only the session: run them side by side. Published
                // only after both, so InitReq waits for the ticket the game needs.
                let base = s.clone();
                let details = self.auth.user_details(&base);
                let ticket = async {
                    let mut t = base.clone();
                    if let Some(p) = &self.game_tickets {
                        add_game_ticket(p.as_ref(), &mut t, &tickets, self.product_id).await;
                    }
                    (t.game_ticket, t.game_app_id, t.game_space_id)
                };
                let (details, (game_ticket, game_app_id, game_space_id)) = tokio::join!(details, ticket);
                if let Some(d) = details {
                    d.apply(&mut s);
                }
                (s.game_ticket, s.game_app_id, s.game_space_id) = (game_ticket, game_app_id, game_space_id);
                tracing::info!(ms = started.elapsed().as_millis() as u64, has_game_ticket = s.game_ticket.is_some(), "session ready");
                let session = summary(&s);
                self.session.send_replace(Some(s));
                self.emit(DaemonEvent::SessionUpdated { session });
            }
            Err(e) => tracing::error!(error = %e, "UbiServices sign-in failed; the game will start without a session"),
        }
        self.login_done.send_replace(true);
    }

    pub(crate) async fn wait_for_session(&self) -> Option<AccountSession> {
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

/// Fetch the game's own ticket from demux into `s`; on failure the game gets the launcher ticket.
pub(crate) async fn add_game_ticket(p: &dyn GameTicketProvider, s: &mut AccountSession, steam: &SteamTickets, product_id: u32) {
    match p.game_ticket(s, steam, product_id).await {
        Ok(t) => set_game_ticket(s, t),
        Err(e) => tracing::error!(error = %e, "demux game ticket failed; the game gets the launcher ticket"),
    }
}

/// Put the game's demux ticket (and the app id that came with it) into `s`.
pub(crate) fn set_game_ticket(s: &mut AccountSession, t: crate::dmx::GameTicket) {
    tracing::info!(game_ticket_len = t.len(), app_id = ?t.app_id(), space_id = ?t.space_id(), "got the game ticket from demux");
    s.game_app_id = t.app_id().map(String::from);
    s.game_space_id = t.space_id().map(String::from);
    s.game_ticket = Some(t.into_string());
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

/// Raw bytes are only dumped for the game API pipes: `game_start` carries Steam tickets and stub pipes are unknown.
fn describe_unknown(pipe: &str, raw: &[u8]) -> UnknownInfo {
    let (field, req_id) = inspect_unknown_req(raw).map_or((None, None), |(f, r)| (Some(f), r));
    let hex = matches!(pipe, "uplay_ipc" | "uplay_api_process").then(|| hex_preview(raw));
    UnknownInfo { field, req_id, len: raw.len(), hex }
}

pub(crate) fn log_unknown(pipe: &str, raw: &[u8]) {
    let i = describe_unknown(pipe, raw);
    tracing::warn!(pipe, field = ?i.field, req_id = ?i.req_id, len = i.len, hex = ?i.hex, "unhandled request");
}

type SharedWriter<S> = Arc<tokio::sync::Mutex<WriteHalf<S>>>;

async fn reply<S: AsyncWrite, M: Message>(w: &SharedWriter<S>, m: &M) -> std::io::Result<()> {
    write_frame(&mut *w.lock().await, &m.encode_to_vec()).await
}

/// `game_start_ipc_pipe_`: answer the start request at once and sign in in the background, like the real launcher.
pub async fn handle_game_start<S>(stream: S, state: Arc<AppState>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut r, mut w) = tokio::io::split(stream);
    while let Some(frame) = read_frame(&mut r).await? {
        // The handshake reply is fixed but for the overlay method: a field we can't parse must never block the launch.
        state.game_start_seen.store(true, Ordering::SeqCst);
        let info = GameStartIn::decode(frame.as_slice()).ok().and_then(|m| m.info().cloned());
        // Decided before anything else (a small local read, no network): the starter loads the overlay, or not,
        // while it creates the game process right after this answer.
        let overlay = match &info {
            Some(i) => state.overlay_injection_for_start(i.product_id.filter(|&p| p != 0).unwrap_or(state.product_id), i.steam.is_some()),
            // Unreadable: the configuration's word if known, else the SDK (never inject on a guess).
            None => state.overlay_injection_for_start(state.product_id, true),
        };
        match info {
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
                        let tickets = SteamTickets::from(steam);
                        // Under the lock `fall_back_to_steam` takes: the tickets are either kept for it or used now.
                        let mut fallback = lock(&state.steam_fallback);
                        if state.preauthenticated() {
                            tracing::info!("game_start carries a Steam ticket, but a pre-authenticated session is in use; keeping it");
                            if state.session().is_none() {
                                // Still signing in: if that fails, this ticket signs in instead.
                                *fallback = Some(tickets);
                            }
                        } else {
                            drop(fallback);
                            let st = state.clone();
                            state.spawn(async move { st.login(tickets).await });
                        }
                    }
                    // A direct `run` launch: the game's own exe hands off to UbisoftGameLauncher.exe, which asks
                    // without Steam. The session is already there; the handshake below lets the launch go on.
                    None if state.preauthenticated() => {
                        tracing::info!("game_start without Steam: using the pre-authenticated session")
                    }
                    None => tracing::error!("game_start request has no Steam block; cannot sign in"),
                }
            }
            None => log_unknown("game_start", &frame),
        }
        for out in GameStartOut::handshake(overlay) {
            write_frame(&mut w, &out.encode_to_vec()).await?;
        }
        // Only now may the game starter create the game process (it waits on `-gamelauncher_wait_handle`).
        if !state.start_granted.send_replace(true) {
            tracing::info!("game_start granted");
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
    let _open = state.game_connection();
    let (mut r, mut w) = tokio::io::split(stream);
    while let Some(frame) = read_frame(&mut r).await? {
        match ApiProcessIn::decode(frame.as_slice()) {
            Ok(ApiProcessIn { register: Some(reg) }) => {
                tracing::info!(product = reg.product_id, pid = reg.pid, api_version = reg.api_version, "game process registered");
                lock(&state.registered_pids).push(reg.pid);
            }
            Ok(_) => {
                log_unknown("uplay_api_process", &frame);
                continue;
            }
            // Registration is the only request seen here and its reply is constant: answer it even if a field
            // changed shape, rather than leave the game waiting.
            Err(_) => log_unknown("uplay_api_process", &frame),
        }
        write_frame(&mut w, &ApiProcessOut::registered(state.overlay_injection()).encode_to_vec()).await?;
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

/// Keeps a `uplay_ipc` connection in [`AppState`]'s registry for its lifetime.
struct IpcConnGuard {
    state: Arc<AppState>,
    id: u64,
}

impl Drop for IpcConnGuard {
    fn drop(&mut self) {
        // Dropping the push sender also ends the connection's push task.
        self.state.update_conns(|conns| {
            conns.remove(&self.id);
        });
        self.state.drop_social_of(self.id);
    }
}

/// `uplay_ipc_pipe_`: the game API. Requests are answered in order, except avatars (fetched concurrently so a slow
/// download never holds up other replies); pushes go out through the connection's registry entry.
pub async fn handle_ipc<S>(stream: S, state: Arc<AppState>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let _open = GameConnGuard::new(state.clone(), true);
    let (mut r, w) = tokio::io::split(stream);
    let w: SharedWriter<S> = Arc::new(tokio::sync::Mutex::new(w));
    let (conn_id, mut pushes) = state.register_ipc();
    let conn = IpcConnGuard { state: state.clone(), id: conn_id };
    {
        let w = w.clone();
        state.spawn(async move {
            while let Some(m) = pushes.recv().await {
                if let Err(e) = reply(&w, &m).await {
                    tracing::debug!(error = %e, "push not delivered");
                    break;
                }
            }
        });
    }
    while let Some(frame) = read_frame(&mut r).await? {
        let req = match IpcReq::decode(frame.as_slice()) {
            Ok(req) => req,
            Err(_) => {
                log_unknown("uplay_ipc", &frame);
                continue;
            }
        };
        if let Some(init) = req.init {
            let multiplayer = init.subsystem_multiplayer.unwrap_or(false);
            tracing::info!(product = init.product_id, pid = init.pid, api_version = init.api_version, multiplayer, "InitReq");
            state.set_ipc_pid(conn.id, init.pid, multiplayer);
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
            let app_id = s.game_app_id.clone().or_else(|| game_app_id(state.product_id).map(String::from));
            tracing::info!(app_id = ?app_id, from_demux = s.game_app_id.is_some(), "InitRsp application id");
            let (ticket, source) = match s.game_ticket {
                Some(t) => (t, "demux game ticket"),
                None => (s.ticket, "launcher ticket"),
            };
            tracing::info!(ticket_len = ticket.len(), source, "InitRsp ticket");
            let savegames = state.prepare_savegames(&account.profile_id).await;
            let rsp = InitRsp::new(account, state.product_id, vec![state.product_id], ticket)
                .with_app_id(app_id.as_deref())
                .with_savegames(savegames)
                .with_overlay(state.overlay_injection());
            reply(&w, &IpcRsp::init(rsp)).await?;
            state.mark_ipc_ready(conn.id);
        } else if let Some(p) = req.product {
            let req_id = p.header.map_or(0, |h| h.req_id);
            tracing::debug!(req_id, "ProductReq");
            reply(&w, &IpcRsp::product(req_id, vec![ProductEntry::base_game(state.product_id)])).await?;
        } else if let Some(o) = req.overlay {
            let body = o.body.unwrap_or_default();
            tracing::debug!(req_id = body.req_id, kind = body.kind, "OverlayReq");
            reply(&w, &IpcRsp::overlay(body.req_id)).await?;
        } else if let Some(sel) = req.overlay_show.as_ref().and_then(|o| o.friend_selection.clone()) {
            tracing::info!(request_id = ?sel.request_id, users = sel.user_ids.len(), "OverlayShowFriendSelectionReq");
            state.handle_overlay_friend_selection(conn.id, sel);
        } else if let Some(f) = req.friends {
            state.handle_ipc_friends(conn.id, f);
        } else if let Some(m) = req.multiplayer {
            state.handle_ipc_multiplayer(conn.id, m);
        } else if let Some(s) = req.set_game_session {
            tracing::info!(has_session = s.game_session.is_some(), "SetGameSessionReq");
            state.social().set_game_session(conn.id, s.game_session.as_ref().map(crate::social::from_dll_session));
        } else if req.clear_game_session.is_some() {
            tracing::info!("ClearGameSessionReq");
            state.social().set_game_session(conn.id, None);
        } else if let Some(o) = req.overlay_show {
            let body = o.req.unwrap_or_default();
            let game_pid = state.ipc_conn_pid(conn.id);
            let ui_clients = state.control_clients();
            tracing::info!(req_id = body.req_id, section = body.section, ?game_pid, ui_clients, "OverlayShowReq");
            reply(&w, &IpcRsp::overlay_show(body.req_id)).await?;
            let event = DaemonEvent::OverlayShowRequested { section: body.section, game_pid };
            if ui_clients == 0 {
                tracing::info!("OverlayShowReq with no daisy-app connected yet; it gets it when it connects");
                state.keep_show_request(event.clone());
            }
            state.emit(event);
        } else if let Some(s) = req.store {
            let req_id = s.header.map_or(0, |h| h.req_id);
            tracing::debug!(req_id, "StoreReq (empty catalogue)");
            reply(&w, &IpcRsp::store(req_id)).await?;
        } else if let Some(a) = req.avatar {
            let body = a.body.unwrap_or_default();
            let (st, w) = (state.clone(), w.clone());
            state.spawn(async move {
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

/// Counts a control-pipe client for its lifetime. When the last one goes, an open overlay is closed (so the game
/// takes the cursor back), in-game surfaces are wiped (nothing stale stays drawn over the game) and pending pickers
/// are cancelled.
struct ControlClientGuard {
    state: Arc<AppState>,
}

impl ControlClientGuard {
    fn new(state: Arc<AppState>) -> Self {
        *lock(&state.control_clients) += 1;
        Self { state }
    }
}

impl Drop for ControlClientGuard {
    fn drop(&mut self) {
        // Held across the fail-safe, so a client connecting meanwhile can't have its overlay closed under it.
        let mut n = lock(&self.state.control_clients);
        *n = n.saturating_sub(1);
        if *n == 0 {
            if self.state.overlay_open() {
                tracing::warn!("last daisy-app client left with the overlay open; hiding it so the game gets the cursor back");
                self.state.set_overlay_open(false);
            }
            self.state.overlays.broadcast(OverlayCommand::Clear);
            self.state.cancel_all_pickers();
        }
    }
}

async fn send_event<W: AsyncWrite + Unpin>(w: &mut W, e: &DaemonEvent) -> std::io::Result<()> {
    let line = daisy_ipc::to_line(e).map_err(std::io::Error::other)?;
    w.write_all(line.as_bytes()).await?;
    w.flush().await
}

/// Longest control-pipe line accepted (commands are tens of bytes). Longer lines are dropped, not buffered.
pub const MAX_CONTROL_LINE: usize = 64 * 1024;

/// Newline-terminated lines of at most [`MAX_CONTROL_LINE`] bytes; longer ones are skipped as they arrive (memory stays
/// bounded) and invalid UTF-8 is replaced. Cancel safe: all consumed input is recorded in `self` before an `.await`.
struct ControlLines<R> {
    r: R,
    buf: Vec<u8>,
    /// Discarding the rest of an over-long line.
    overflow: bool,
}

impl<R: tokio::io::AsyncBufRead + Unpin> ControlLines<R> {
    fn new(r: R) -> Self {
        Self { r, buf: Vec::new(), overflow: false }
    }

    /// The next line (without its `\n`), or `None` at end of stream. A partial last line is dropped.
    async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        loop {
            let avail = self.r.fill_buf().await?;
            if avail.is_empty() {
                return Ok(None);
            }
            let (chunk, end) = match avail.iter().position(|&b| b == b'\n') {
                Some(i) => (i, Some(i + 1)),
                None => (avail.len(), None),
            };
            if !self.overflow {
                if self.buf.len() + chunk > MAX_CONTROL_LINE {
                    self.overflow = true;
                    self.buf = Vec::new();
                } else {
                    self.buf.extend_from_slice(&avail[..chunk]);
                }
            }
            self.r.consume(end.unwrap_or(chunk));
            if end.is_some() {
                if std::mem::take(&mut self.overflow) {
                    tracing::warn!(max = MAX_CONTROL_LINE, "over-long control line; ignored");
                    continue;
                }
                let line = std::mem::take(&mut self.buf);
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
        }
    }
}

/// `terminal_<sid>_daisy_control`: the UI's view of the daemon. Sends a [`DaemonEvent::Snapshot`] on connect, then
/// every live [`DaemonEvent`], one JSON object per line; reads [`UiCommand`] lines.
pub async fn handle_control<S>(stream: S, state: Arc<AppState>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let _client = ControlClientGuard::new(state.clone());
    tracing::info!(clients = state.control_clients(), "daisy-app connected");
    // Subscribe before taking the snapshot, so nothing that happens in between is missed.
    let mut events = state.subscribe_events();
    // Action results go to the client that asked, not to every client.
    let (results_tx, mut results) = mpsc::unbounded_channel::<DaemonEvent>();
    let (r, mut w) = tokio::io::split(stream);
    let mut lines = ControlLines::new(BufReader::new(r));
    send_event(&mut w, &state.snapshot()).await?;
    let pending = lock(&state.pending_show).take().filter(|(at, _)| at.elapsed() < PENDING_SHOW_TTL);
    if let Some((_, show)) = pending {
        send_event(&mut w, &show).await?;
    }
    loop {
        tokio::select! {
            // All are cancel safe: a branch that loses the race loses no data.
            line = lines.next_line() => match line? {
                None => break,
                Some(line) if line.trim().is_empty() => {}
                Some(line) => match daisy_ipc::from_line::<UiCommand>(&line) {
                    Ok(cmd) if cmd.action_id().is_some() => {
                        let (st, tx) = (state.clone(), results_tx.clone());
                        state.spawn(async move {
                            let _ = tx.send(st.run_action(cmd).await);
                        });
                    }
                    Ok(UiCommand::SetOverlayOpen { open }) => {
                        state.set_overlay_open(open);
                    }
                    Ok(UiCommand::RequestSnapshot) => send_event(&mut w, &state.snapshot()).await?,
                    Ok(UiCommand::SetPresence { status }) => state.friends().set_presence(status),
                    Ok(UiCommand::RefreshFriends) => {
                        if !state.friends().refresh() {
                            tracing::info!("RefreshFriends: no friends service running");
                        }
                    }
                    Ok(UiCommand::LoadChatMessages { channel_id }) => {
                        let st = state.clone();
                        state.spawn(async move { st.load_chat_messages(&channel_id).await });
                    }
                    Ok(UiCommand::AckChatChannel { channel_id, message_id }) => {
                        let st = state.clone();
                        state.spawn(async move { st.ack_chat_channel(&channel_id, &message_id).await });
                    }
                    Ok(UiCommand::RefreshClub) => {
                        if !state.club().refresh() {
                            tracing::info!("RefreshClub: the Club isn't running (no session yet, or no backend)");
                        }
                    }
                    Ok(UiCommand::OverlayFrameReady { game_pid, generation, dirty }) => {
                        if !state.overlays.send_to(game_pid, OverlayCommand::FrameReady { generation, dirty }) {
                            tracing::debug!(game_pid, generation, "OverlayFrameReady for a game with no in-game surface; ignored");
                        }
                    }
                    Ok(UiCommand::SetOverlayCursor { game_pid, cursor }) => {
                        state.overlays.send_to(game_pid, OverlayCommand::Cursor(cursor));
                    }
                    Ok(UiCommand::OverlayIme { game_pid, action }) => {
                        state.overlays.send_to(game_pid, OverlayCommand::Ime(action));
                    }
                    // Every action command has an id, so it was taken by the first arm.
                    Ok(_) => {}
                    Err(e) => tracing::warn!(len = line.len(), error = %e, "unreadable control command; ignored"),
                },
            },
            Some(ev) = results.recv() => send_event(&mut w, &ev).await?,
            ev = events.recv() => match ev {
                Ok(e) => send_event(&mut w, &e).await?,
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "control client fell behind; resending a snapshot");
                    // Drop what is still queued: it predates the snapshot and would be stale after it.
                    events = events.resubscribe();
                    send_event(&mut w, &state.snapshot()).await?;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
        }
    }
    tracing::info!("daisy-app disconnected");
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
