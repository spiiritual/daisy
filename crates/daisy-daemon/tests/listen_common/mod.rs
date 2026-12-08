//! Shared by `tests/listen.rs` and `tests/listen_stress.rs`: a fake game-session factory and a fake `daisy-app`.
#![allow(dead_code)]

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::handler::{AppState, StubAvatarProvider};
use daisy_daemon::listen::{self, CtlCommand, ListenConfig, SessionFactory, SessionParts, SessionRequest};
use daisy_daemon::overlay_spawn::{OverlayChild, OverlayLauncher, SuperviseOptions};
use daisy_daemon::pipes::PipeNames;
use daisy_daemon::proto::*;
use prost::Message;
use tokio::io::AsyncBufReadExt;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::task::JoinSet;
use tokio::time::timeout;

pub struct FakeAuth;

#[async_trait]
impl AuthProvider for FakeAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

pub fn session() -> AccountSession {
    AccountSession {
        profile_id: "prof-1".into(),
        user_id: "prof-1".into(),
        display_name: "Disp".into(),
        username: "user".into(),
        email: "e@example.com".into(),
        country: "US".into(),
        ticket: "FAKE_TICKET".into(),
        session_id: "sess".into(),
        expiration: None,
        game_ticket: None,
        game_app_id: None,
        game_space_id: None,
    }
}

static N: AtomicU32 = AtomicU32::new(0);

/// Unique game pipe names and a unique control pipe, so tests never touch the real ones.
pub fn unique_names() -> (PipeNames, String) {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
    let prefix = format!("daisy_listen_test_{}_{}_{}_", std::process::id(), N.fetch_add(1, Ordering::SeqCst), nanos);
    let ctl = format!(r"\\.\pipe\{prefix}ctl");
    (PipeNames::with_prefix(&prefix), ctl)
}

/// Quick timings for tests.
pub fn config(names: &PipeNames, ctl: &str) -> ListenConfig {
    let mut c = ListenConfig::new(names.clone(), ctl.to_string());
    c.grace = Duration::from_millis(300);
    c.startup_timeout = Duration::from_secs(5);
    c.prewarm_timeout = Duration::from_millis(400);
    c.peek_timeout = Duration::from_millis(500);
    c.poll = Duration::from_millis(25);
    c.retry_cap = Duration::from_millis(200);
    c.ctl_read_timeout = Duration::from_secs(2);
    c.overlay = SuperviseOptions {
        poll: Duration::from_millis(20),
        settle: Duration::ZERO,
        launch_delay: Duration::ZERO,
        grace: Duration::from_secs(3),
        ..SuperviseOptions::default()
    };
    c
}

/// A game session's state with a session already set; its background work holds the state until aborted.
pub struct FakeSessions {
    pub requests: Mutex<Vec<SessionRequest>>,
    pub states: Mutex<Vec<Weak<AppState>>>,
    pub overlay: Option<Arc<FakeOverlay>>,
    /// Starting a session for this product panics.
    pub panic_on: Option<u32>,
}

impl FakeSessions {
    pub fn new(overlay: Option<Arc<FakeOverlay>>) -> Arc<Self> {
        Arc::new(Self { requests: Mutex::new(Vec::new()), states: Mutex::new(Vec::new()), overlay, panic_on: None })
    }

    pub fn started(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    pub fn last_request(&self) -> SessionRequest {
        self.requests.lock().unwrap().last().cloned().expect("a session was started")
    }

    /// Sessions whose state is still alive.
    pub fn live_states(&self) -> usize {
        self.states.lock().unwrap().iter().filter(|w| w.strong_count() > 0).count()
    }
}

impl SessionFactory for FakeSessions {
    fn start(&self, req: &SessionRequest) -> SessionParts {
        if self.panic_on == Some(req.product_id) {
            panic!("the factory can't build product {}", req.product_id);
        }
        let state = Arc::new(AppState::new(Arc::new(FakeAuth), Arc::new(StubAvatarProvider), req.product_id));
        state.set_session(session());
        let mut tasks = JoinSet::new();
        // Like friends_service: runs (holding the state) until the session is torn down.
        let st = state.clone();
        tasks.spawn(async move {
            st.wait_for_game_init().await;
            std::future::pending::<()>().await;
        });
        self.requests.lock().unwrap().push(req.clone());
        self.states.lock().unwrap().push(Arc::downgrade(&state));
        SessionParts { state, tasks, overlay: self.overlay.clone().map(|o| o as Arc<dyn OverlayLauncher>) }
    }
}

/// A fake `daisy-app`: connects to the control pipe and quits when that connection closes, like the real one.
pub struct FakeOverlay {
    control: String,
    pub launches: AtomicU32,
    /// Quit on its own (its control connection closed).
    pub quit: Arc<AtomicU32>,
    pub killed: Arc<AtomicU32>,
}

impl FakeOverlay {
    pub fn new(control: &str) -> Arc<Self> {
        Arc::new(Self {
            control: control.to_string(),
            launches: AtomicU32::new(0),
            quit: Arc::new(AtomicU32::new(0)),
            killed: Arc::new(AtomicU32::new(0)),
        })
    }
}

impl OverlayLauncher for FakeOverlay {
    fn launch(&self) -> io::Result<Box<dyn OverlayChild>> {
        let n = self.launches.fetch_add(1, Ordering::SeqCst) + 1;
        let exited = Arc::new(AtomicBool::new(false));
        let (path, e, quit) = (self.control.clone(), exited.clone(), self.quit.clone());
        tokio::spawn(async move {
            let Some(c) = try_connect(&path).await else {
                e.store(true, Ordering::SeqCst);
                return;
            };
            let mut lines = tokio::io::BufReader::new(c).lines();
            while let Ok(Some(_)) = lines.next_line().await {}
            quit.fetch_add(1, Ordering::SeqCst);
            e.store(true, Ordering::SeqCst);
        });
        Ok(Box::new(FakeChild { pid: 90_000 + n, exited, killed: self.killed.clone() }))
    }
}

struct FakeChild {
    pid: u32,
    exited: Arc<AtomicBool>,
    killed: Arc<AtomicU32>,
}

impl OverlayChild for FakeChild {
    fn pid(&self) -> u32 {
        self.pid
    }
    fn has_exited(&mut self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }
    fn kill(&mut self) {
        if !self.exited.swap(true, Ordering::SeqCst) {
            self.killed.fetch_add(1, Ordering::SeqCst);
        }
    }
}

async fn try_connect(path: &str) -> Option<NamedPipeClient> {
    for _ in 0..200 {
        match ClientOptions::new().open(path) {
            Ok(c) => return Some(c),
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    None
}

pub async fn connect(path: &str) -> NamedPipeClient {
    try_connect(path).await.unwrap_or_else(|| panic!("could not connect to {path}"))
}

pub async fn send<M: Message>(c: &mut NamedPipeClient, m: &M) {
    write_frame(c, &m.encode_to_vec()).await.unwrap();
}

pub async fn recv<M: Message + Default>(c: &mut NamedPipeClient) -> M {
    let f = timeout(Duration::from_secs(10), read_frame(c)).await.expect("reply timed out").unwrap().expect("pipe closed");
    M::decode(f.as_slice()).unwrap()
}

pub fn init_req(product_id: u32, pid: u32) -> IpcReq {
    IpcReq { init: Some(InitReq { product_id, pid, api_version: 1, ..Default::default() }), ..Default::default() }
}

/// A game process's `InitReq` on `uplay_ipc`; the open connection and its `InitRsp`.
pub async fn game_init(names: &PipeNames, product_id: u32, pid: u32) -> (NamedPipeClient, InitRsp) {
    let mut ipc = connect(&names.ipc).await;
    send(&mut ipc, &init_req(product_id, pid)).await;
    let init = recv::<IpcRsp>(&mut ipc).await.init.expect("InitRsp");
    (ipc, init)
}

pub async fn ctl(ctl: &str, cmd: CtlCommand) -> Option<String> {
    listen::send_ctl(ctl, &cmd, Duration::from_secs(10)).await.expect("control request")
}

pub async fn status(path: &str) -> String {
    ctl(path, CtlCommand::Status).await.unwrap_or_else(|| "not running".into())
}

/// Wait (up to `limit`) until the listener reports `want`.
pub async fn wait_status(path: &str, want: &str, limit: Duration) {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let s = status(path).await;
        if s == want {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "status stayed {s:?}, expected {want:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub async fn eventually(what: &str, limit: Duration, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + limit;
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
