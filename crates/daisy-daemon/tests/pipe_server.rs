use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets, UBI_APP_ID_SIEGE};
use daisy_daemon::dmx::{DmxError, GameTicket, GameTicketProvider};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::handler::{AppState, StubAvatarProvider};
use daisy_daemon::pipes::{self, PipeNames};
use daisy_daemon::proto::*;
use daisy_ipc::DaemonEvent;
use prost::Message;
use tokio::io::{AsyncBufReadExt, BufReader, Lines, ReadHalf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::watch;
use tokio::time::timeout;

const UNO: u32 = 3352;

struct FakeAuth {
    calls: Mutex<Vec<SteamTickets>>,
    delay: Duration,
}

#[async_trait]
impl AuthProvider for FakeAuth {
    async fn login_steam(&self, steam: &SteamTickets) -> Result<AccountSession, AuthError> {
        self.calls.lock().unwrap().push(steam.clone());
        tokio::time::sleep(self.delay).await;
        Ok(AccountSession {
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
        })
    }
}

/// Stands in for demux: hands out GAME_TICKET (or fails) and records what it was asked with.
struct FakeGameTickets {
    fail: bool,
    calls: Mutex<Vec<(String, String, u32)>>,
    steam: Mutex<Vec<SteamTickets>>,
}

impl FakeGameTickets {
    fn new(fail: bool) -> Arc<Self> {
        Arc::new(Self { fail, calls: Mutex::new(Vec::new()), steam: Mutex::new(Vec::new()) })
    }
}

#[async_trait]
impl GameTicketProvider for FakeGameTickets {
    async fn game_ticket(&self, s: &AccountSession, steam: &SteamTickets, product_id: u32) -> Result<GameTicket, DmxError> {
        self.calls.lock().unwrap().push((s.ticket.clone(), s.session_id.clone(), product_id));
        self.steam.lock().unwrap().push(steam.clone());
        if self.fail {
            return Err(DmxError::TicketRefused { result: Some(3) });
        }
        Ok(GameTicket::new("GAME_TICKET"))
    }
}

static N: AtomicU32 = AtomicU32::new(0);

fn unique_names() -> PipeNames {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
    PipeNames::with_prefix(&format!("daisy_test_{}_{}_{}_", std::process::id(), N.fetch_add(1, Ordering::SeqCst), nanos))
}

struct Server {
    names: PipeNames,
    auth: Arc<FakeAuth>,
    state: Arc<AppState>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Server {
    /// Stop serving and check `serve_all` ends cleanly.
    async fn shut_down(self) {
        self.stop.send(true).unwrap();
        timeout(Duration::from_secs(5), self.task).await.expect("serve_all stops on shutdown").unwrap().expect("a clean Ok");
    }
}

/// `serve_all` on `names` for `product`, with the state `configure` makes.
fn start_on(names: PipeNames, product: u32, auth_delay: Duration, configure: impl FnOnce(AppState) -> AppState) -> Server {
    let auth = Arc::new(FakeAuth { calls: Mutex::new(Vec::new()), delay: auth_delay });
    let state = Arc::new(configure(AppState::new(auth.clone(), Arc::new(StubAvatarProvider), product)));
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(pipes::serve_all(names.clone(), state.clone(), rx, false));
    Server { names, auth, state, stop, task }
}

fn start(auth_delay: Duration) -> Server {
    start_on(unique_names(), SIEGE_PRODUCT_ID, auth_delay, |s| s)
}

fn start_custom(product: u32, configure: impl FnOnce(AppState) -> AppState) -> Server {
    start_on(unique_names(), product, Duration::ZERO, configure)
}

async fn connect(path: &str) -> NamedPipeClient {
    for _ in 0..200 {
        match ClientOptions::new().open(path) {
            Ok(c) => return c,
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    panic!("could not connect to {path}");
}

async fn send<M: Message>(c: &mut NamedPipeClient, m: &M) {
    write_frame(c, &m.encode_to_vec()).await.unwrap();
}

async fn send_raw(c: &mut NamedPipeClient, b: &[u8]) {
    write_frame(c, b).await.unwrap();
}

async fn recv<M: Message + Default>(c: &mut NamedPipeClient) -> M {
    let f = timeout(Duration::from_secs(10), read_frame(c)).await.expect("reply timed out").unwrap().expect("pipe closed");
    M::decode(f.as_slice()).unwrap()
}

async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(f(), "timed out waiting for {what}");
}

fn init_req(product_id: u32, pid: u32) -> IpcReq {
    IpcReq { init: Some(InitReq { product_id, pid, api_version: 1, ..Default::default() }), ..Default::default() }
}

fn product_req(req_id: u32) -> IpcReq {
    IpcReq { product: Some(ProductReq { header: Some(ReqHeader { req_id }) }), ..Default::default() }
}

/// Send `InitReq` on a fresh `uplay_ipc` connection and return the connection and its `InitRsp`.
async fn connect_init(names: &PipeNames, product_id: u32, pid: u32) -> (NamedPipeClient, InitRsp) {
    let mut ipc = connect(&names.ipc).await;
    send(&mut ipc, &init_req(product_id, pid)).await;
    let init = recv::<IpcRsp>(&mut ipc).await.init.expect("InitRsp");
    (ipc, init)
}

fn game_start_in() -> GameStartIn {
    GameStartIn {
        request: Some(GameStartRequest {
            info: Some(GameStartInfo {
                launcher_build: Some(13423),
                product_id: Some(SIEGE_PRODUCT_ID),
                game_args: Some(b" -uplay_steam_mode".to_vec()),
                steam: Some(SteamBlock {
                    steam_id: Some("7656".into()),
                    app_id: Some(359550),
                    auth_blob: Some(vec![0x08, 0x02]),
                    ticket_b64: Some(SteamTicketB64 { id: Some(1), ticket: Some("STEAM_B64".into()) }),
                    session_ticket_hex: Some("beef".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        }),
    }
}

/// A `game_start` request without a Steam block (a direct `run` launch), for `product` if given.
fn game_start_without_steam(product: Option<u32>) -> GameStartIn {
    let mut req = game_start_in();
    let info = req.request.as_mut().unwrap().info.as_mut().unwrap();
    info.steam = None;
    if let Some(p) = product {
        info.product_id = Some(p);
    }
    req
}

/// The overlay injection method a test server (no cached configurations) grants `req`: the SDK for a Steam launch
/// or Siege, the game starter's own injection (`Default`) for a Steam-less UNO launch.
fn expected_overlay(req: &GameStartIn) -> OverlayInjectionMethod {
    let info = req.info().unwrap();
    match (info.steam.is_some(), info.product_id) {
        (false, Some(UNO)) => OverlayInjectionMethod::Default,
        _ => OverlayInjectionMethod::Sdk,
    }
}

/// Send `req` on `game_start` and check the full progress + result handshake comes back.
async fn game_start(names: &PipeNames, req: &GameStartIn) {
    let mut gs = connect(&names.game_start).await;
    send(&mut gs, req).await;
    expect_handshake(&mut gs, expected_overlay(req)).await;
}

async fn expect_handshake(gs: &mut NamedPipeClient, overlay: OverlayInjectionMethod) {
    for expected in GameStartOut::handshake(overlay) {
        assert_eq!(recv::<GameStartOut>(gs).await, expected, "the normal progress + result frames");
    }
}

async fn do_game_start(names: &PipeNames) {
    game_start(names, &game_start_in()).await;
}

/// One Siege stage: register on api_process, then init + product/overlay/store/avatar on uplay_ipc.
async fn do_stage(names: &PipeNames, pid: u32) {
    let mut api = connect(&names.api_process).await;
    send(&mut api, &ApiProcessIn { register: Some(ProcessRegIn { product_id: 1843, pid, api_version: 33556736, unknown5: 1 }) }).await;
    let out: ApiProcessOut = recv(&mut api).await;
    assert_eq!(out, ApiProcessOut::registered(OverlayInjectionMethod::Sdk), "Siege on Steam: its SDK loads the overlay");

    let mut ipc = connect(&names.ipc).await;
    send(&mut ipc, &IpcReq { init: Some(InitReq { product_id: 1843, pid, api_version: 33556736, ..Default::default() }), ..Default::default() }).await;
    let rsp: IpcRsp = recv(&mut ipc).await;
    let init = rsp.init.expect("InitRsp");
    assert_eq!(init.result, 1);
    assert_eq!(init.ticket, "FAKE_TICKET", "no demux provider: the launcher ticket");
    assert_eq!(init.product_id, 1843);
    assert_eq!(init.app.as_ref().map(|a| a.app_id.as_str()), Some(UBI_APP_ID_SIEGE), "InitRsp.22 carries Siege's app id");
    assert_eq!(init.owned_products, vec![1843]);
    let acct = init.account.unwrap();
    assert_eq!((acct.profile_id.as_str(), acct.display_name.as_str(), acct.username.as_str()), ("prof-1", "Disp", "user"));
    assert_eq!((acct.email.as_str(), acct.country.as_str()), ("e@example.com", "US"));

    send(&mut ipc, &product_req(65536)).await;
    assert_eq!(recv::<IpcRsp>(&mut ipc).await, IpcRsp::product(65536, vec![ProductEntry::base_game(1843)]));

    send(&mut ipc, &IpcReq { overlay: Some(OverlayReq { body: Some(OverlayReqBody { req_id: 786432, kind: 6 }) }), ..Default::default() }).await;
    assert_eq!(recv::<IpcRsp>(&mut ipc).await, IpcRsp::overlay(786432));

    send(&mut ipc, &IpcReq { store: Some(StoreReq { header: Some(ReqHeader { req_id: 131072 }) }), ..Default::default() }).await;
    assert_eq!(recv::<IpcRsp>(&mut ipc).await, IpcRsp::store(131072));

    let avatar = AvatarReq { body: Some(AvatarReqBody { req_id: 327680, profile_id: "prof-2".into(), size: 2 }) };
    send(&mut ipc, &IpcReq { avatar: Some(avatar), ..Default::default() }).await;
    let rsp: IpcRsp = recv(&mut ipc).await;
    let body = rsp.avatar.expect("AvatarRsp").body.unwrap();
    assert_eq!(body.req_id, 327680);
    assert!(body.pixels.is_empty(), "stub provider has no avatar");
}

type ControlLines = Lines<BufReader<ReadHalf<NamedPipeClient>>>;

/// A control-pipe client: its lines and write half.
async fn control(names: &PipeNames) -> (ControlLines, tokio::io::WriteHalf<NamedPipeClient>) {
    let (r, w) = tokio::io::split(connect(&names.control).await);
    (BufReader::new(r).lines(), w)
}

async fn next_event(lines: &mut ControlLines) -> DaemonEvent {
    let line = timeout(Duration::from_secs(10), lines.next_line()).await.unwrap().unwrap().unwrap();
    daisy_ipc::from_line(&line).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn full_launch_sequence_three_pipes() {
    let s = start(Duration::ZERO);
    do_game_start(&s.names).await;
    for pid in [7084, 7012, 10628] {
        do_stage(&s.names, pid).await;
    }
    let calls = s.auth.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].ticket.as_deref(), Some("CAI="));
    assert_eq!(calls[0].app_id, 359550);
    assert!(s.state.ipc_served());
    s.shut_down().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn init_waits_for_game_start_login() {
    let s = start(Duration::from_millis(300));
    let mut ipc = connect(&s.names.ipc).await;
    send(&mut ipc, &init_req(1843, 1)).await;
    // Init arrives before game_start: the reply must wait for the login, not go out empty.
    let names = s.names.clone();
    tokio::spawn(async move { do_game_start(&names).await });
    let rsp: IpcRsp = recv(&mut ipc).await;
    assert_eq!(rsp.init.unwrap().ticket, "FAKE_TICKET");
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn handles_multi_stage_connections() {
    let s = start(Duration::ZERO);
    do_game_start(&s.names).await;
    let mut a = connect(&s.names.ipc).await;
    let mut b = connect(&s.names.ipc).await;
    eventually("both stages connected at once", || s.state.ipc_active() == 2).await;
    for (c, id) in [(&mut a, 1u32), (&mut b, 2)] {
        send(c, &init_req(1843, id)).await;
        send(c, &product_req(id)).await;
    }
    for (c, id) in [(&mut b, 2u32), (&mut a, 1)] {
        let r: IpcRsp = recv(c).await;
        assert_eq!(r.init.unwrap().ticket, "FAKE_TICKET");
        let r: IpcRsp = recv(c).await;
        assert_eq!(r.product.unwrap().list.unwrap().req_id, id);
    }
    drop(a);
    drop(b);
    eventually("no connection left", || s.state.ipc_active() == 0).await;
    assert!(s.state.game_idle_since().is_some());
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_ipc_request_does_not_drop_connection() {
    let s = start(Duration::ZERO);
    let mut ipc = connect(&s.names.ipc).await;
    // 42 { 1 { 1: 65540 } }
    send_raw(&mut ipc, &[0xd2, 0x02, 0x06, 0x0a, 0x04, 0x08, 0x84, 0x80, 0x04]).await;
    // Not even protobuf.
    send_raw(&mut ipc, &[0xff, 0xff, 0xff]).await;
    send(&mut ipc, &product_req(65536)).await;
    let rsp: IpcRsp = recv(&mut ipc).await;
    assert_eq!(rsp.product.unwrap().list.unwrap().req_id, 65536);
    s.stop.send(true).unwrap();
}

#[test]
fn pipe_names_derive_from_session() {
    let sid = pipes::current_session_id().unwrap();
    let n = PipeNames::for_session(sid);
    assert_eq!(n.game_start, format!(r"\\.\pipe\terminal_{sid}_game_start_ipc_pipe_"));
    assert_eq!(n.api_process, format!(r"\\.\pipe\terminal_{sid}_uplay_api_process_ipc_pipe_"));
    assert_eq!(n.ipc, format!(r"\\.\pipe\terminal_{sid}_uplay_ipc_pipe_"));
    assert_eq!(n.control, format!(r"\\.\pipe\terminal_{sid}_daisy_control"));
    assert_eq!(n.control, daisy_ipc::control_pipe_name(sid));
    assert!(n.stubs.iter().any(|p| p.ends_with("upc_api_process_ipc_pipe_standard")));
    assert_eq!(n.aux, format!(r"\\.\pipe\terminal_{sid}_uplay_aux_ipc_pipe_"));
    assert!(!n.stubs.contains(&n.aux), "the aux pipe is served, not stubbed");
}

/// UNO.exe's first message on `uplay_aux_ipc_pipe_`, over a real named pipe served by `serve_all` (no stub flag).
#[tokio::test(flavor = "multi_thread")]
async fn aux_pipe_answers_unos_init_request() {
    use daisy_daemon::uplay_aux::{InitResult, Rsp};
    let s = start(Duration::ZERO);
    let mut aux = connect(&s.names.aux).await;
    send_raw(&mut aux, &[0x08, 0x01, 0x12, 0x03, 0x08, 0x98, 0x1a]).await;
    let rsp: Rsp = recv(&mut aux).await;
    assert_eq!(rsp.request_id, Some(1));
    let init = rsp.init_rsp.expect("InitRsp");
    assert_eq!(init.result, InitResult::Success as i32);
    assert_eq!(init.uplay_pid, Some(std::process::id()), "the pipe server's own pid");
    assert!(s.state.game_served(), "an aux connection counts as the game");
    s.shut_down().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn game_start_handshake_survives_undecodable_request() {
    let s = start(Duration::ZERO);
    let mut gs = connect(&s.names.game_start).await;
    // Not protobuf at all: the launcher must still get its handshake (and nothing is injected on a guess).
    send_raw(&mut gs, &[0xff, 0xff, 0xff]).await;
    expect_handshake(&mut gs, OverlayInjectionMethod::Sdk).await;
    assert!(s.auth.calls.lock().unwrap().is_empty(), "no tickets, no login");
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn game_start_non_utf8_path_still_signs_in() {
    let s = start(Duration::ZERO);
    // Field 10 (exe path) in a legacy code page: 0xE9 alone is not UTF-8.
    let mut msg = game_start_in();
    msg.request.as_mut().unwrap().info.as_mut().unwrap().game_exe = Some(b"C:\\Jeux\\caf\xe9\\RainbowSix.exe".to_vec());
    game_start(&s.names, &msg).await;
    eventually("the sign-in", || !s.auth.calls.lock().unwrap().is_empty()).await;
    assert_eq!(s.auth.calls.lock().unwrap()[0].ticket.as_deref(), Some("CAI="));
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn init_carries_the_demux_game_ticket_or_falls_back_to_the_launcher_ticket() {
    for fail in [false, true] {
        let g = FakeGameTickets::new(fail);
        let tickets = g.clone();
        let s = start_custom(SIEGE_PRODUCT_ID, move |st| st.with_game_tickets(tickets));
        do_game_start(&s.names).await;
        let (_ipc, init) = connect_init(&s.names, 1843, 1).await;
        // Asked with the launcher ticket and session id from sign-in, for Siege.
        assert_eq!(*g.calls.lock().unwrap(), [("FAKE_TICKET".to_string(), "sess".to_string(), 1843)]);
        if fail {
            assert_eq!(init.ticket, "FAKE_TICKET");
        } else {
            assert_eq!(init.ticket, "GAME_TICKET");
            assert_eq!(init.app.unwrap().app_id, UBI_APP_ID_SIEGE);
            // …and with the Steam proof from game_start, which demux's ownership_service gets before the ticket.
            let steam = g.steam.lock().unwrap()[0].clone();
            assert_eq!((steam.steam_id.as_str(), steam.app_id), ("7656", 359550));
            assert_eq!((steam.ticket_b64.as_deref(), steam.session_ticket_hex.as_deref()), (Some("STEAM_B64"), Some("beef")));
            assert_eq!(s.state.session().unwrap().game_ticket.as_deref(), Some("GAME_TICKET"));
        }
        s.stop.send(true).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn init_sends_and_creates_the_savegame_directory_only_with_a_launcher_dir() {
    let launcher = tempfile::tempdir().unwrap();
    let dir = launcher.path().to_path_buf();
    let s = start_custom(SIEGE_PRODUCT_ID, move |st| st.with_launcher_dir(dir));
    do_game_start(&s.names).await;
    let (_ipc, init) = connect_init(&s.names, 1843, 1).await;
    // <launcher dir>/savegames/<Account.1>/<product>/ with forward slashes, like the real launcher.
    let want = format!("{}/savegames/prof-1/1843/", launcher.path().to_string_lossy().replace('\\', "/"));
    assert_eq!(init.savegames.unwrap().path, want);
    assert!(launcher.path().join("savegames").join("prof-1").join("1843").is_dir(), "created before replying");
    // The captured 11–20 settings ride along: 15 is the overlay (on, SDK: Siege's Steam launch).
    assert_eq!(init.overlay, Some(InitInts::new(Some(1), Some(3))));
    assert_eq!(init.friend_init, Some(FriendInit { friend_list: vec![], is_available: Some(true) }));
    assert_eq!(init.cross_boot_init, Some(CrossBootInit {}));
    s.stop.send(true).unwrap();

    let s = start(Duration::ZERO);
    do_game_start(&s.names).await;
    assert!(connect_init(&s.names, 1843, 1).await.1.savegames.is_none());
    s.stop.send(true).unwrap();
}

/// `listen` with several stored accounts: it expects the first, but whichever one demux gave the game ticket signs
/// in, and the savegame directory follows that account (the Ubisoft launcher's folder holds only some accounts' saves).
#[tokio::test(flavor = "multi_thread")]
async fn the_savegame_directory_follows_the_account_that_signed_in() {
    let ubi = tempfile::tempdir().unwrap();
    let daisy = tempfile::tempdir().unwrap();
    let (ubi_dir, daisy_dir) = (ubi.path().to_path_buf(), daisy.path().to_path_buf());
    let pick: daisy_daemon::handler::LauncherDirFor =
        Arc::new(move |profile: &str| Some(if profile == "prof-alt" { ubi_dir.clone() } else { daisy_dir.clone() }));
    let first_guess = daisy.path().to_path_buf();
    let s = start_custom(SIEGE_PRODUCT_ID, move |st| {
        st.with_launcher_dir(first_guess).with_launcher_dir_for(pick).with_init_timeout(Duration::from_secs(60)).expect_session("prof-main")
    });
    let alt = AccountSession { profile_id: "prof-alt".into(), ticket: "T".into(), game_ticket: Some("G".into()), ..Default::default() };
    s.state.set_session(alt);
    let (_ipc, init) = timeout(Duration::from_secs(5), connect_init(&s.names, 1843, 77)).await.unwrap();
    let want = format!("{}/savegames/prof-alt/1843/", ubi.path().to_string_lossy().replace('\\', "/"));
    assert_eq!(init.savegames.unwrap().path, want);
    assert!(ubi.path().join("savegames").join("prof-alt").join("1843").is_dir());
    assert!(!daisy.path().join("savegames").exists(), "nothing made for the account that didn't sign in");
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn game_pipes_still_served_when_the_control_pipe_name_is_taken() {
    use tokio::net::windows::named_pipe::ServerOptions;
    let names = unique_names();
    // Someone else already owns the control pipe name.
    let _squatter = ServerOptions::new().first_pipe_instance(true).create(&names.control).unwrap();
    let s = start_on(names, SIEGE_PRODUCT_ID, Duration::ZERO, |st| st);
    do_game_start(&s.names).await;
    do_stage(&s.names, 7084).await;
    assert!(!s.task.is_finished(), "serve_all keeps running without the control pipe");
    assert_eq!(s.state.control_clients(), 0, "nothing of ours answered on the squatted name");
    s.shut_down().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn control_pipe_serves_snapshot_and_overlay_pushes() {
    use daisy_ipc::UiCommand;
    use tokio::io::AsyncWriteExt;
    let s = start(Duration::ZERO);
    let mut ipc = connect(&s.names.ipc).await;
    send(&mut ipc, &init_req(1843, 31337)).await;
    do_game_start(&s.names).await;
    assert!(recv::<IpcRsp>(&mut ipc).await.init.is_some());

    let (mut lines, mut w) = control(&s.names).await;
    match next_event(&mut lines).await {
        DaemonEvent::Snapshot { session, active_game_pids, product_id, overlay_open, .. } => {
            assert_eq!(session.unwrap().profile_id, "prof-1");
            assert_eq!((active_game_pids, product_id, overlay_open), (vec![31337], 1843, false));
        }
        e => panic!("expected a snapshot, got {e:?}"),
    }

    w.write_all(daisy_ipc::to_line(&UiCommand::SetOverlayOpen { open: true }).unwrap().as_bytes()).await.unwrap();
    assert_eq!(recv::<IpcRsp>(&mut ipc).await, IpcRsp::overlay_state(true));
    // daisy-app goes away with the overlay open: the game is told it is hidden.
    drop(lines);
    drop(w);
    assert_eq!(recv::<IpcRsp>(&mut ipc).await, IpcRsp::overlay_state(false));
    s.stop.send(true).unwrap();
}

/// `run`: a non-Steam product, already signed in. `InitReq` is answered at once with the stored account and the
/// game's ticket, nothing asks the Steam auth provider, and a stray Steam `game_start` doesn't replace the account.
#[tokio::test(flavor = "multi_thread")]
async fn preauthenticated_session_serves_a_non_steam_game() {
    let launcher = tempfile::tempdir().unwrap();
    let session = AccountSession {
        profile_id: "prof-direct".into(),
        user_id: "user-direct".into(),
        display_name: "Direct".into(),
        username: "direct_user".into(),
        email: "d@example.com".into(),
        country: "FR".into(),
        ticket: "LAUNCHER_TICKET".into(),
        session_id: "sess-d".into(),
        expiration: None,
        game_ticket: Some("UNO_GAME_TICKET".into()),
        game_app_id: None,
        game_space_id: None,
    };
    let dir = launcher.path().to_path_buf();
    // Long init timeout: a reply waiting on login would time the test out.
    let s = start_custom(UNO, move |st| st.with_launcher_dir(dir).with_init_timeout(Duration::from_secs(60)).with_session(session));
    assert!(s.state.preauthenticated());

    let (mut ipc, init) = timeout(Duration::from_secs(5), connect_init(&s.names, UNO, 4242)).await.expect("no wait for game_start");
    assert_eq!(init.result, 1);
    assert_eq!(init.ticket, "UNO_GAME_TICKET");
    assert_eq!((init.product_id, init.owned_products.clone()), (UNO, vec![UNO]));
    assert_eq!(init.app, None, "no known UbiServices app id for this product");
    let acct = init.account.unwrap();
    assert_eq!((acct.profile_id.as_str(), acct.display_name.as_str(), acct.username.as_str()), ("prof-direct", "Direct", "direct_user"));
    let want = format!("{}/savegames/prof-direct/{UNO}/", launcher.path().to_string_lossy().replace('\\', "/"));
    assert_eq!(init.savegames.unwrap().path, want);

    send(&mut ipc, &product_req(7)).await;
    assert_eq!(recv::<IpcRsp>(&mut ipc).await, IpcRsp::product(7, vec![ProductEntry::base_game(UNO)]));

    // The control pipe's snapshot shows the direct session and product.
    let (mut lines, _w) = control(&s.names).await;
    match next_event(&mut lines).await {
        DaemonEvent::Snapshot { session, active_game_pids, product_id, .. } => {
            assert_eq!(session.unwrap().profile_id, "prof-direct");
            assert_eq!((active_game_pids, product_id), (vec![4242], UNO));
        }
        e => panic!("expected a snapshot, got {e:?}"),
    }

    do_game_start(&s.names).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(s.auth.calls.lock().unwrap().is_empty(), "the Steam provider is never asked");
    assert_eq!(s.state.session().unwrap().profile_id, "prof-direct");
    s.stop.send(true).unwrap();
}

/// The game's UbiServices app id from demux's owned-games list goes into `InitRsp.22` for any product, and wins over
/// the built-in table (which only knows Siege).
#[tokio::test(flavor = "multi_thread")]
async fn init_rsp_carries_the_app_id_from_demux() {
    const UNO_APP_ID: &str = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
    for product in [UNO, SIEGE_PRODUCT_ID] {
        let session = AccountSession {
            profile_id: "prof-direct".into(),
            game_ticket: Some("GAME_TICKET".into()),
            game_app_id: Some(UNO_APP_ID.into()),
            ..Default::default()
        };
        let s = start_custom(product, |st| st.with_session(session));
        let (_ipc, init) = connect_init(&s.names, product, 1).await;
        assert_eq!(init.app.map(|a| a.app_id).as_deref(), Some(UNO_APP_ID), "product {product}");
        s.stop.send(true).unwrap();
    }
}

/// A session installed while a UI is connected reaches it as `SessionUpdated` plus a fresh `Snapshot`.
#[tokio::test(flavor = "multi_thread")]
async fn set_session_notifies_control_clients() {
    let s = start(Duration::ZERO);
    let (mut lines, _w) = control(&s.names).await;
    assert!(matches!(next_event(&mut lines).await, DaemonEvent::Snapshot { session: None, .. }));
    assert!(!s.state.preauthenticated());

    s.state.set_session(AccountSession { profile_id: "prof-x".into(), display_name: "X".into(), ..Default::default() });
    match next_event(&mut lines).await {
        DaemonEvent::SessionUpdated { session } => assert_eq!(session.profile_id, "prof-x"),
        e => panic!("expected SessionUpdated, got {e:?}"),
    }
    match next_event(&mut lines).await {
        DaemonEvent::Snapshot { session, product_id, .. } => {
            assert_eq!((session.unwrap().profile_id.as_str(), product_id), ("prof-x", SIEGE_PRODUCT_ID));
        }
        e => panic!("expected Snapshot, got {e:?}"),
    }
    s.stop.send(true).unwrap();
}

/// `run 3352`, live: `UNO.exe` hands off to `UbisoftGameLauncher.exe`, which sends `game_start` for 3352 with no
/// Steam block. With a pre-authenticated session that's a normal start: the full success handshake goes out, the Steam
/// provider isn't asked, and the game's `InitReq` gets the stored account.
#[tokio::test(flavor = "multi_thread")]
async fn preauthenticated_game_start_without_steam_succeeds() {
    let session = AccountSession {
        profile_id: "prof-direct".into(),
        display_name: "Direct".into(),
        ticket: "LAUNCHER_TICKET".into(),
        game_ticket: Some("UNO_GAME_TICKET".into()),
        ..Default::default()
    };
    let s = start_custom(UNO, |st| st.with_session(session));
    assert!(!s.state.game_start_seen());

    let mut req = game_start_without_steam(Some(UNO));
    req.request.as_mut().unwrap().info.as_mut().unwrap().game_args = Some(Vec::new());
    game_start(&s.names, &req).await;
    assert!(s.state.game_start_seen());

    let (_ipc, init) = connect_init(&s.names, UNO, 99).await;
    assert_eq!((init.ticket.as_str(), init.account.unwrap().profile_id.as_str()), ("UNO_GAME_TICKET", "prof-direct"));
    assert!(s.auth.calls.lock().unwrap().is_empty(), "no Steam sign-in attempted");
    s.stop.send(true).unwrap();
}

/// `run`'s fix for the game starter hanging: its `-gamelauncher_wait_handle` is released only once the `game_start`
/// grant (`StartGrantedRsp`) has been written, not before.
#[tokio::test(flavor = "multi_thread")]
async fn game_start_grant_releases_the_launcher_wait_handle() {
    use daisy_daemon::launch_gate::{release_on_grant, WaitEvent};
    let session = AccountSession { profile_id: "prof-direct".into(), ticket: "T".into(), ..Default::default() };
    let s = start_custom(UNO, |st| st.with_session(session));

    let event = Arc::new(WaitEvent::new().unwrap());
    let releaser = release_on_grant(s.state.clone(), event.clone());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!s.state.start_granted() && !event.is_signaled(), "nothing granted yet: the launcher must keep waiting");

    game_start(&s.names, &game_start_without_steam(Some(UNO))).await;
    timeout(Duration::from_secs(5), releaser).await.expect("released after the grant").unwrap();
    assert!(s.state.start_granted());
    assert!(event.is_signaled(), "the game starter may now create the game process");
    s.stop.send(true).unwrap();
}

/// Without a session, a Steam-less `game_start` still gets its handshake (a launch is never blocked on it), and
/// `wait_start_granted` returns at once when the grant went out before anyone waited.
#[tokio::test(flavor = "multi_thread")]
async fn game_start_without_steam_or_session_still_answers_and_the_grant_is_remembered() {
    let s = start(Duration::ZERO);
    game_start(&s.names, &game_start_without_steam(None)).await;
    assert!(s.auth.calls.lock().unwrap().is_empty());
    assert!(s.state.session().is_none());
    eventually("the grant", || s.state.start_granted()).await;
    timeout(Duration::from_secs(1), s.state.wait_start_granted()).await.expect("already granted");
    s.stop.send(true).unwrap();
}

fn direct_session(ticket: &str) -> AccountSession {
    AccountSession { profile_id: "prof-direct".into(), ticket: ticket.into(), display_name: "Direct".into(), ..Default::default() }
}

/// `run` starts the game before its sign-in has finished: `game_start` is granted at once, `InitReq` waits for the
/// session and gets it as soon as it is set; a failed sign-in releases the wait with an empty session.
#[tokio::test(flavor = "multi_thread")]
async fn run_starts_the_game_while_the_sign_in_is_still_running() {
    let s = start_custom(UNO, |st| st.with_init_timeout(Duration::from_secs(60)).expect_session("prof-direct"));
    assert!(s.state.preauthenticated());
    assert_eq!(s.state.profile_hint().as_deref(), Some("prof-direct"), "known before the sign-in finishes");

    // No session yet, but the game starter is let through immediately.
    timeout(Duration::from_secs(5), game_start(&s.names, &game_start_without_steam(Some(UNO)))).await.expect("granted without waiting");
    assert!(s.state.start_granted());
    assert!(s.auth.calls.lock().unwrap().is_empty());

    // InitReq waits for the session...
    let mut ipc = connect(&s.names.ipc).await;
    send(&mut ipc, &init_req(UNO, 4242)).await;
    assert!(timeout(Duration::from_millis(200), read_frame(&mut ipc)).await.is_err(), "InitRsp waits for the sign-in");
    // Friends (a second demux sign-in) wait for the answered InitReq, so they can't drop the Denuvo connection.
    assert!(timeout(Duration::from_millis(50), s.state.wait_for_game_init()).await.is_err(), "not before InitRsp");
    // ...and is answered the moment it lands.
    let mut session = direct_session("LAUNCHER_TICKET");
    session.game_ticket = Some("UNO_GAME_TICKET".into());
    s.state.set_session(session);
    let init = recv::<IpcRsp>(&mut ipc).await.init.expect("InitRsp");
    assert_eq!((init.ticket.as_str(), init.account.unwrap().profile_id.as_str()), ("UNO_GAME_TICKET", "prof-direct"));
    timeout(Duration::from_secs(5), s.state.wait_for_game_init()).await.expect("game initialized after InitRsp");
    s.stop.send(true).unwrap();

    // A failed sign-in: the waiting InitReq gets an empty account instead of hanging.
    let s = start_custom(UNO, |st| st.with_init_timeout(Duration::from_secs(60)).expect_session("prof-direct"));
    let mut ipc = connect(&s.names.ipc).await;
    send(&mut ipc, &init_req(UNO, 4243)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    s.state.fail_login();
    let init = recv::<IpcRsp>(&mut ipc).await.init.expect("InitRsp");
    assert_eq!((init.ticket.as_str(), init.account.unwrap().profile_id.as_str()), ("", ""));
    s.stop.send(true).unwrap();
}

/// A Steam sign-in whose user lookup only finishes once the demux game ticket is being fetched, and vice versa: the
/// launch only completes if the two run side by side.
struct SplitAuth {
    rendezvous: Arc<tokio::sync::Barrier>,
}

#[async_trait]
impl AuthProvider for SplitAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        unreachable!("the launch uses the split sign-in")
    }
    async fn login_steam_session(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Ok(AccountSession { profile_id: "prof-1".into(), ticket: "STEAM_SESSION".into(), display_name: "Disp".into(), ..Default::default() })
    }
    async fn user_details(&self, _: &AccountSession) -> Option<daisy_daemon::auth::UserDetails> {
        timeout(Duration::from_secs(5), self.rendezvous.wait()).await.ok()?;
        Some(daisy_daemon::auth::UserDetails { email: Some("e@example.com".into()), username: Some("user".into()), ..Default::default() })
    }
}

struct RendezvousTickets(Arc<tokio::sync::Barrier>);

#[async_trait]
impl GameTicketProvider for RendezvousTickets {
    async fn game_ticket(&self, _: &AccountSession, _: &SteamTickets, _: u32) -> Result<GameTicket, DmxError> {
        timeout(Duration::from_secs(5), self.0.wait()).await.map_err(|_| DmxError::TimedOut("rendezvous"))?;
        Ok(GameTicket::new("GAME_TICKET"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn steam_sign_in_runs_the_user_lookup_alongside_the_demux_ticket() {
    let rendezvous = Arc::new(tokio::sync::Barrier::new(2));
    let names = unique_names();
    let state = Arc::new(
        AppState::new(Arc::new(SplitAuth { rendezvous: rendezvous.clone() }), Arc::new(StubAvatarProvider), SIEGE_PRODUCT_ID)
            .with_game_tickets(Arc::new(RendezvousTickets(rendezvous))),
    );
    let (stop, rx) = watch::channel(false);
    tokio::spawn(pipes::serve_all(names.clone(), state.clone(), rx, false));
    do_game_start(&names).await;
    let (_ipc, init) = connect_init(&names, SIEGE_PRODUCT_ID, 7084).await;
    assert_eq!(init.ticket, "GAME_TICKET", "the demux ticket arrived");
    let acct = init.account.unwrap();
    assert_eq!((acct.email.as_str(), acct.username.as_str(), acct.display_name.as_str()), ("e@example.com", "user", "Disp"), "and the user lookup");
    stop.send(true).unwrap();
}

/// The game asks for the overlay before daisy-app runs: the UI that connects next is told right after its snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn an_overlay_request_made_before_the_ui_runs_reaches_it_when_it_connects() {
    let s = start_custom(UNO, |st| st.with_session(direct_session("T")));
    let (mut ipc, _) = connect_init(&s.names, UNO, 4242).await;
    assert!(!s.state.overlay_show_pending());
    let show = OverlayShowWrap { req: Some(OverlayShowReq { req_id: 9, section: 3 }), ..Default::default() };
    send(&mut ipc, &IpcReq { overlay_show: Some(show), ..Default::default() }).await;
    assert_eq!(recv::<IpcRsp>(&mut ipc).await, IpcRsp::overlay_show(9));
    eventually("the request is kept", || s.state.overlay_show_pending()).await;

    let (mut lines, _w) = control(&s.names).await;
    assert!(matches!(next_event(&mut lines).await, DaemonEvent::Snapshot { .. }));
    assert_eq!(next_event(&mut lines).await, DaemonEvent::OverlayShowRequested { section: 3, game_pid: Some(4242) });
    assert!(!s.state.overlay_show_pending(), "delivered once");
    s.stop.send(true).unwrap();
}

async fn register(names: &PipeNames, product_id: u32, pid: u32) -> ProcessRegOut {
    let mut api = connect(&names.api_process).await;
    send(&mut api, &ApiProcessIn { register: Some(ProcessRegIn { product_id, pid, api_version: 1, unknown5: 1 }) }).await;
    recv::<ApiProcessOut>(&mut api).await.registered.expect("InitProcessRsp")
}

/// UNO through `run` (no Steam, its configuration not seen yet): Ubisoft's game starter loads the overlay into the new
/// process (`Default`), and the process registration and `InitRsp` say the same, so the SDK doesn't load it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_launch_of_uno_has_the_game_starter_load_the_overlay() {
    let s = start_custom(UNO, |st| st.with_session(direct_session("T")));
    game_start(&s.names, &game_start_without_steam(Some(UNO))).await; // checks StartGrantedRsp {1: 1, 8: 2}
    let reg = register(&s.names, UNO, 7).await;
    assert_eq!((reg.result, reg.overlay_enabled, reg.overlay_injection_method, reg.devmode), (1, 1, 2, 0));
    let (_ipc, init) = connect_init(&s.names, UNO, 7).await;
    assert_eq!(init.overlay, Some(InitInts::new(Some(1), Some(2))));
    assert_eq!(s.state.overlay_injection(), OverlayInjectionMethod::Default);
    s.stop.send(true).unwrap();
}

/// A game that connects without asking the game starter: nothing loaded the overlay into it, so its SDK must.
#[tokio::test(flavor = "multi_thread")]
async fn a_game_that_skipped_the_game_starter_gets_the_sdk() {
    let s = start_custom(UNO, |st| st.with_session(direct_session("T")));
    assert_eq!(register(&s.names, UNO, 7).await.overlay_injection_method, 3);
    let (_ipc, init) = connect_init(&s.names, UNO, 7).await;
    assert_eq!(init.overlay, Some(InitInts::new(Some(1), Some(3))));
    s.stop.send(true).unwrap();
}

/// What the product's configuration said (kept from an earlier ownership list) beats the fallback: here UNO's says
/// `sdk` and Siege's (on Steam, normally `sdk`) says nothing, i.e. `Default`.
#[tokio::test(flavor = "multi_thread")]
async fn the_products_configuration_decides_the_method() {
    use daisy_daemon::dmx::{OwnedGame, OwnedGames};
    use daisy_daemon::overlay_method::OverlayMethodCache;
    let dir = tempfile::tempdir().unwrap();
    let cache = OverlayMethodCache::in_dir(dir.path());
    let game = |id: u32, cfg: &str| OwnedGame { product_id: Some(id), configuration: Some(cfg.as_bytes().to_vec()), ..Default::default() };
    let configs = [game(UNO, "root:\n  overlay_injection_method: sdk\n"), game(SIEGE_PRODUCT_ID, "root:\n  name: l1\n")];
    cache.record(&OwnedGames { games: configs.to_vec() }).unwrap();

    let c = cache.clone();
    let s = start_custom(UNO, move |st| st.with_session(direct_session("T")).with_overlay_methods(c));
    let mut gs = connect(&s.names.game_start).await;
    send(&mut gs, &game_start_without_steam(Some(UNO))).await;
    expect_handshake(&mut gs, OverlayInjectionMethod::Sdk).await;
    assert_eq!(register(&s.names, UNO, 7).await.overlay_injection_method, 3);
    s.stop.send(true).unwrap();

    let s = start_custom(SIEGE_PRODUCT_ID, move |st| st.with_overlay_methods(cache));
    let mut gs = connect(&s.names.game_start).await;
    send(&mut gs, &game_start_in()).await;
    expect_handshake(&mut gs, OverlayInjectionMethod::Default).await;
    assert_eq!(register(&s.names, SIEGE_PRODUCT_ID, 7).await.overlay_injection_method, 2);
    s.stop.send(true).unwrap();
}