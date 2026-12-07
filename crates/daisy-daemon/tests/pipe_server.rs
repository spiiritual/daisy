use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use prost::Message;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::watch;
use tokio::time::timeout;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets, UBI_APP_ID_SIEGE};
use daisy_daemon::dmx::{DmxError, GameTicket, GameTicketProvider};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::handler::{AppState, StubAvatarProvider};
use daisy_daemon::pipes::{self, PipeNames};
use daisy_daemon::proto::*;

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

fn unique_prefix() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
    format!("daisy_test_{}_{}_{}_", std::process::id(), N.fetch_add(1, Ordering::SeqCst), nanos)
}

struct Server {
    names: PipeNames,
    auth: Arc<FakeAuth>,
    state: Arc<AppState>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

fn start(auth_delay: Duration) -> Server {
    start_with(auth_delay, None)
}

fn start_with(auth_delay: Duration, game_tickets: Option<Arc<dyn GameTicketProvider>>) -> Server {
    start_custom(auth_delay, |state| match game_tickets {
        Some(g) => state.with_game_tickets(g),
        None => state,
    })
}

fn start_custom(auth_delay: Duration, configure: impl FnOnce(AppState) -> AppState) -> Server {
    let names = PipeNames::with_prefix(&unique_prefix());
    let auth = Arc::new(FakeAuth { calls: Mutex::new(Vec::new()), delay: auth_delay });
    let state = Arc::new(configure(AppState::new(auth.clone(), Arc::new(StubAvatarProvider), SIEGE_PRODUCT_ID)));
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(pipes::serve_all(names.clone(), state.clone(), rx, false));
    Server { names, auth, state, stop, task }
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

fn req_id_header(id: u32) -> Option<ReqHeader> {
    Some(ReqHeader { req_id: id })
}

async fn do_game_start(names: &PipeNames) {
    let mut gs = connect(&names.game_start).await;
    send(&mut gs, &game_start_in()).await;
    let expected = GameStartOut::handshake();
    for e in &expected {
        let got: GameStartOut = recv(&mut gs).await;
        assert_eq!(&got, e);
    }
}

/// One Siege stage: register on api_process, then init + product/overlay/store/avatar on uplay_ipc.
async fn do_stage(names: &PipeNames, pid: u32) {
    let mut api = connect(&names.api_process).await;
    send(&mut api, &ApiProcessIn { register: Some(ProcessRegIn { product_id: 1843, pid, api_version: 33556736, unknown5: 1 }) }).await;
    let out: ApiProcessOut = recv(&mut api).await;
    assert_eq!(out, ApiProcessOut::registered());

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

    send(&mut ipc, &IpcReq { product: Some(ProductReq { header: req_id_header(65536) }), ..Default::default() }).await;
    let rsp: IpcRsp = recv(&mut ipc).await;
    assert_eq!(rsp, IpcRsp::product(65536, vec![ProductEntry::base_game(1843)]));

    send(&mut ipc, &IpcReq { overlay: Some(OverlayReq { body: Some(OverlayReqBody { req_id: 786432, kind: 6 }) }), ..Default::default() }).await;
    let rsp: IpcRsp = recv(&mut ipc).await;
    assert_eq!(rsp, IpcRsp::overlay(786432));

    send(&mut ipc, &IpcReq { store: Some(StoreReq { header: req_id_header(131072) }), ..Default::default() }).await;
    let rsp: IpcRsp = recv(&mut ipc).await;
    assert_eq!(rsp, IpcRsp::store(131072));

    let avatar = AvatarReq { body: Some(AvatarReqBody { req_id: 327680, profile_id: "prof-2".into(), size: 2 }) };
    send(&mut ipc, &IpcReq { avatar: Some(avatar), ..Default::default() }).await;
    let rsp: IpcRsp = recv(&mut ipc).await;
    let body = rsp.avatar.expect("AvatarRsp").body.unwrap();
    assert_eq!(body.req_id, 327680);
    assert!(body.pixels.is_empty(), "stub provider has no avatar");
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

    s.stop.send(true).unwrap();
    timeout(Duration::from_secs(5), s.task).await.expect("serve_all stops on shutdown").unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn init_waits_for_game_start_login() {
    let s = start(Duration::from_millis(300));
    let mut ipc = connect(&s.names.ipc).await;
    send(&mut ipc, &IpcReq { init: Some(InitReq { product_id: 1843, pid: 1, api_version: 1, ..Default::default() }), ..Default::default() }).await;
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
    for _ in 0..100 {
        if s.state.ipc_active() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(s.state.ipc_active(), 2, "both stages connected at once");
    for (c, id) in [(&mut a, 1u32), (&mut b, 2)] {
        send(c, &IpcReq { init: Some(InitReq { product_id: 1843, pid: id, api_version: 1, ..Default::default() }), ..Default::default() }).await;
        send(c, &IpcReq { product: Some(ProductReq { header: req_id_header(id) }), ..Default::default() }).await;
    }
    for (c, id) in [(&mut b, 2u32), (&mut a, 1)] {
        let r: IpcRsp = recv(c).await;
        assert_eq!(r.init.unwrap().ticket, "FAKE_TICKET");
        let r: IpcRsp = recv(c).await;
        assert_eq!(r.product.unwrap().list.unwrap().req_id, id);
    }
    drop(a);
    drop(b);
    for _ in 0..100 {
        if s.state.ipc_active() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(s.state.ipc_active(), 0);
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
    send(&mut ipc, &IpcReq { product: Some(ProductReq { header: req_id_header(65536) }), ..Default::default() }).await;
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
    assert_eq!(n.overlay, format!(r"\\.\pipe\terminal_{sid}_uplay_overlay_ipc_pipe_"));
    assert!(n.stubs.iter().any(|p| p.ends_with("upc_api_process_ipc_pipe_standard")));
    assert!(!n.stubs.contains(&n.overlay), "the overlay pipe is served, not stubbed");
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
    s.stop.send(true).unwrap();
    timeout(Duration::from_secs(5), s.task).await.expect("serve_all stops on shutdown").unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn game_start_handshake_survives_undecodable_request() {
    let s = start(Duration::ZERO);
    let mut gs = connect(&s.names.game_start).await;
    // Not protobuf at all: the launcher must still get its handshake.
    send_raw(&mut gs, &[0xff, 0xff, 0xff]).await;
    for e in &GameStartOut::handshake() {
        let got: GameStartOut = recv(&mut gs).await;
        assert_eq!(&got, e);
    }
    assert!(s.auth.calls.lock().unwrap().is_empty(), "no tickets, no login");
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn game_start_non_utf8_path_still_signs_in() {
    let s = start(Duration::ZERO);
    let mut gs = connect(&s.names.game_start).await;
    // Field 10 (exe path) in a legacy code page: 0xE9 alone is not UTF-8.
    let mut msg = game_start_in();
    msg.request.as_mut().unwrap().info.as_mut().unwrap().game_exe = Some(b"C:\\Jeux\\caf\xe9\\RainbowSix.exe".to_vec());
    send(&mut gs, &msg).await;
    for e in &GameStartOut::handshake() {
        let got: GameStartOut = recv(&mut gs).await;
        assert_eq!(&got, e);
    }
    for _ in 0..100 {
        if !s.auth.calls.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(s.auth.calls.lock().unwrap()[0].ticket.as_deref(), Some("CAI="));
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn init_carries_the_demux_game_ticket() {
    let g = FakeGameTickets::new(false);
    let s = start_with(Duration::ZERO, Some(g.clone()));
    do_game_start(&s.names).await;
    let mut ipc = connect(&s.names.ipc).await;
    send(&mut ipc, &IpcReq { init: Some(InitReq { product_id: 1843, pid: 1, api_version: 1, ..Default::default() }), ..Default::default() }).await;
    let init = recv::<IpcRsp>(&mut ipc).await.init.unwrap();
    assert_eq!(init.ticket, "GAME_TICKET");
    assert_eq!(init.app.unwrap().app_id, UBI_APP_ID_SIEGE);
    // Asked with the launcher ticket and session id from sign-in, for Siege.
    assert_eq!(*g.calls.lock().unwrap(), [("FAKE_TICKET".to_string(), "sess".to_string(), 1843)]);
    // …and with the Steam proof from game_start, which demux's ownership_service gets before the ticket request.
    let steam = g.steam.lock().unwrap()[0].clone();
    assert_eq!((steam.steam_id.as_str(), steam.app_id), ("7656", 359550));
    assert_eq!((steam.ticket_b64.as_deref(), steam.session_ticket_hex.as_deref()), (Some("STEAM_B64"), Some("beef")));
    assert_eq!(s.state.session().unwrap().game_ticket.as_deref(), Some("GAME_TICKET"));
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn init_falls_back_to_the_launcher_ticket_when_demux_fails() {
    let g = FakeGameTickets::new(true);
    let s = start_with(Duration::ZERO, Some(g.clone()));
    do_game_start(&s.names).await;
    let mut ipc = connect(&s.names.ipc).await;
    send(&mut ipc, &IpcReq { init: Some(InitReq { product_id: 1843, pid: 1, api_version: 1, ..Default::default() }), ..Default::default() }).await;
    let init = recv::<IpcRsp>(&mut ipc).await.init.unwrap();
    assert_eq!(init.ticket, "FAKE_TICKET");
    assert_eq!(g.calls.lock().unwrap().len(), 1);
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn init_sends_and_creates_the_savegame_directory() {
    let launcher = tempfile::tempdir().unwrap();
    let dir = launcher.path().to_path_buf();
    let s = start_custom(Duration::ZERO, move |st| st.with_launcher_dir(dir));
    do_game_start(&s.names).await;
    let mut ipc = connect(&s.names.ipc).await;
    send(&mut ipc, &IpcReq { init: Some(InitReq { product_id: 1843, pid: 1, api_version: 1, ..Default::default() }), ..Default::default() }).await;
    let init = recv::<IpcRsp>(&mut ipc).await.init.unwrap();
    let path = init.savegames.unwrap().path;
    // <launcher dir>/savegames/<Account.1>/<product>/ with forward slashes, like the real launcher.
    let want = format!("{}/savegames/prof-1/1843/", launcher.path().to_string_lossy().replace('\\', "/"));
    assert_eq!(path, want);
    assert!(launcher.path().join("savegames").join("prof-1").join("1843").is_dir(), "created before replying");
    // The captured 11–20 settings ride along.
    assert_eq!(init.unknown15, Some(InitInts::new(Some(1), Some(3))));
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn init_without_a_launcher_dir_sends_no_savegame_directory() {
    let s = start(Duration::ZERO);
    do_game_start(&s.names).await;
    let mut ipc = connect(&s.names.ipc).await;
    send(&mut ipc, &IpcReq { init: Some(InitReq { product_id: 1843, pid: 1, api_version: 1, ..Default::default() }), ..Default::default() }).await;
    assert!(recv::<IpcRsp>(&mut ipc).await.init.unwrap().savegames.is_none());
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn overlay_pipe_serves_concurrent_connections() {
    use daisy_daemon::overlay_proto::{Downstream, Req, StartReq, Upstream, CURSOR_ARROW};
    let s = start(Duration::ZERO);
    let mut a = connect(&s.names.overlay).await;
    let mut b = connect(&s.names.overlay).await;
    for (c, pid) in [(&mut a, 1u32), (&mut b, 2)] {
        send(c, &Upstream { req: Some(Req { start: Some(StartReq { width: 8, height: 8, pid }), ..Default::default() }) }).await;
    }
    let mut names = Vec::new();
    for c in [&mut a, &mut b] {
        let start = recv::<Downstream>(c).await.rsp.unwrap().start.unwrap().success.expect("StartSuccessRsp");
        assert_eq!(recv::<Downstream>(c).await, Downstream::cursor_change(CURSOR_ARROW));
        names.push(start.shared_memory_name);
    }
    assert_ne!(names[0], names[1], "each connection has its own surface");
    assert_eq!(s.state.overlays().started(), 2);
    s.stop.send(true).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn game_pipes_still_served_when_the_overlay_pipe_name_is_taken() {
    use tokio::net::windows::named_pipe::ServerOptions;
    let names = PipeNames::with_prefix(&unique_prefix());
    let _squatter = ServerOptions::new().first_pipe_instance(true).create(&names.overlay).unwrap();
    let auth = Arc::new(FakeAuth { calls: Mutex::new(Vec::new()), delay: Duration::ZERO });
    let state = Arc::new(AppState::new(auth, Arc::new(StubAvatarProvider), SIEGE_PRODUCT_ID));
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(pipes::serve_all(names.clone(), state.clone(), rx, false));

    do_game_start(&names).await;
    do_stage(&names, 7084).await;
    assert!(!task.is_finished(), "serve_all keeps running without the overlay pipe");
    stop.send(true).unwrap();
    timeout(Duration::from_secs(5), task).await.expect("stops on shutdown").unwrap().expect("a clean Ok, not an error");
}

#[tokio::test(flavor = "multi_thread")]
async fn game_pipes_still_served_when_the_control_pipe_name_is_taken() {
    use tokio::net::windows::named_pipe::ServerOptions;
    let names = PipeNames::with_prefix(&unique_prefix());
    // Someone else already owns the control pipe name.
    let _squatter = ServerOptions::new().first_pipe_instance(true).create(&names.control).unwrap();

    let auth = Arc::new(FakeAuth { calls: Mutex::new(Vec::new()), delay: Duration::ZERO });
    let state = Arc::new(AppState::new(auth, Arc::new(StubAvatarProvider), SIEGE_PRODUCT_ID));
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(pipes::serve_all(names.clone(), state.clone(), rx, false));

    do_game_start(&names).await;
    do_stage(&names, 7084).await;
    assert!(!task.is_finished(), "serve_all keeps running without the control pipe");
    assert_eq!(state.control_clients(), 0, "nothing of ours answered on the squatted name");

    stop.send(true).unwrap();
    timeout(Duration::from_secs(5), task).await.expect("stops on shutdown").unwrap().expect("a clean Ok, not an error");
}

#[tokio::test(flavor = "multi_thread")]
async fn control_pipe_serves_snapshot_and_overlay_pushes() {
    use daisy_ipc::{DaemonEvent, UiCommand};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let s = start(Duration::ZERO);
    let mut ipc = connect(&s.names.ipc).await;
    send(&mut ipc, &IpcReq { init: Some(InitReq { product_id: 1843, pid: 31337, api_version: 1, ..Default::default() }), ..Default::default() }).await;
    do_game_start(&s.names).await;
    assert!(recv::<IpcRsp>(&mut ipc).await.init.is_some());

    let (r, mut w) = tokio::io::split(connect(&s.names.control).await);
    let mut lines = BufReader::new(r).lines();
    let line = timeout(Duration::from_secs(10), lines.next_line()).await.unwrap().unwrap().unwrap();
    match daisy_ipc::from_line::<DaemonEvent>(&line).unwrap() {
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
    use daisy_ipc::DaemonEvent;
    use tokio::io::{AsyncBufReadExt, BufReader};
    const UNO: u32 = 3352;
    let launcher = tempfile::tempdir().unwrap();
    let names = PipeNames::with_prefix(&unique_prefix());
    let auth = Arc::new(FakeAuth { calls: Mutex::new(Vec::new()), delay: Duration::ZERO });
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
    };
    let state = Arc::new(
        AppState::new(auth.clone(), Arc::new(StubAvatarProvider), UNO)
            .with_launcher_dir(launcher.path())
            // Long enough that a reply waiting on login would time the test out.
            .with_init_timeout(Duration::from_secs(60))
            .with_session(session),
    );
    assert!(state.preauthenticated());
    let (stop, rx) = watch::channel(false);
    let _task = tokio::spawn(pipes::serve_all(names.clone(), state.clone(), rx, false));

    let mut ipc = connect(&names.ipc).await;
    send(&mut ipc, &IpcReq { init: Some(InitReq { product_id: UNO, pid: 4242, api_version: 1, ..Default::default() }), ..Default::default() }).await;
    let init = timeout(Duration::from_secs(5), recv::<IpcRsp>(&mut ipc)).await.expect("no wait for game_start").init.unwrap();
    assert_eq!(init.result, 1);
    assert_eq!(init.ticket, "UNO_GAME_TICKET");
    assert_eq!((init.product_id, init.owned_products.clone()), (UNO, vec![UNO]));
    assert_eq!(init.app, None, "no known UbiServices app id for this product");
    let acct = init.account.unwrap();
    assert_eq!((acct.profile_id.as_str(), acct.display_name.as_str(), acct.username.as_str()), ("prof-direct", "Direct", "direct_user"));
    let want = format!("{}/savegames/prof-direct/{UNO}/", launcher.path().to_string_lossy().replace('\\', "/"));
    assert_eq!(init.savegames.unwrap().path, want);

    send(&mut ipc, &IpcReq { product: Some(ProductReq { header: req_id_header(7) }), ..Default::default() }).await;
    assert_eq!(recv::<IpcRsp>(&mut ipc).await, IpcRsp::product(7, vec![ProductEntry::base_game(UNO)]));

    // The control pipe's snapshot shows the direct session and product.
    let (r, _w) = tokio::io::split(connect(&names.control).await);
    let mut lines = BufReader::new(r).lines();
    let line = timeout(Duration::from_secs(10), lines.next_line()).await.unwrap().unwrap().unwrap();
    match daisy_ipc::from_line::<DaemonEvent>(&line).unwrap() {
        DaemonEvent::Snapshot { session, active_game_pids, product_id, .. } => {
            assert_eq!(session.unwrap().profile_id, "prof-direct");
            assert_eq!((active_game_pids, product_id), (vec![4242], UNO));
        }
        e => panic!("expected a snapshot, got {e:?}"),
    }

    do_game_start(&names).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(auth.calls.lock().unwrap().is_empty(), "the Steam provider is never asked");
    assert_eq!(state.session().unwrap().profile_id, "prof-direct");
    stop.send(true).unwrap();
}

/// The game's UbiServices app id from demux's owned-games list goes into `InitRsp.22` for any product, and wins over
/// the built-in table (which only knows Siege).
#[tokio::test(flavor = "multi_thread")]
async fn init_rsp_carries_the_app_id_from_demux() {
    const UNO_APP_ID: &str = "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
    for (product, want) in [(3352u32, UNO_APP_ID), (SIEGE_PRODUCT_ID, UNO_APP_ID)] {
        let names = PipeNames::with_prefix(&unique_prefix());
        let auth = Arc::new(FakeAuth { calls: Mutex::new(Vec::new()), delay: Duration::ZERO });
        let session = AccountSession {
            profile_id: "prof-direct".into(),
            game_ticket: Some("GAME_TICKET".into()),
            game_app_id: Some(UNO_APP_ID.into()),
            ..Default::default()
        };
        let state = Arc::new(AppState::new(auth, Arc::new(StubAvatarProvider), product).with_session(session));
        let (stop, rx) = watch::channel(false);
        let _task = tokio::spawn(pipes::serve_all(names.clone(), state, rx, false));
        let mut ipc = connect(&names.ipc).await;
        send(&mut ipc, &IpcReq { init: Some(InitReq { product_id: product, pid: 1, api_version: 1, ..Default::default() }), ..Default::default() }).await;
        let init = recv::<IpcRsp>(&mut ipc).await.init.unwrap();
        assert_eq!(init.app.map(|a| a.app_id).as_deref(), Some(want), "product {product}");
        stop.send(true).unwrap();
    }
}

/// A session installed while a UI is connected reaches it as `SessionUpdated` plus a fresh `Snapshot`.
#[tokio::test(flavor = "multi_thread")]
async fn set_session_notifies_control_clients() {
    use daisy_ipc::DaemonEvent;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let s = start(Duration::ZERO);
    let (r, _w) = tokio::io::split(connect(&s.names.control).await);
    let mut lines = BufReader::new(r).lines();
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

async fn next_event<R: tokio::io::AsyncBufRead + Unpin>(lines: &mut tokio::io::Lines<R>) -> daisy_ipc::DaemonEvent {
    let line = timeout(Duration::from_secs(10), lines.next_line()).await.unwrap().unwrap().unwrap();
    daisy_ipc::from_line(&line).unwrap()
}

/// `run 3352`, live: `UNO.exe` hands off to `UbisoftGameLauncher.exe`, which sends `game_start` for 3352 with no
/// Steam block. With a pre-authenticated session that's a normal start: the full success handshake goes out, the Steam
/// provider isn't asked, and the game's `InitReq` gets the stored account.
#[tokio::test(flavor = "multi_thread")]
async fn preauthenticated_game_start_without_steam_succeeds() {
    const UNO: u32 = 3352;
    let names = PipeNames::with_prefix(&unique_prefix());
    let auth = Arc::new(FakeAuth { calls: Mutex::new(Vec::new()), delay: Duration::ZERO });
    let session = AccountSession {
        profile_id: "prof-direct".into(),
        display_name: "Direct".into(),
        ticket: "LAUNCHER_TICKET".into(),
        game_ticket: Some("UNO_GAME_TICKET".into()),
        ..Default::default()
    };
    let state = Arc::new(AppState::new(auth.clone(), Arc::new(StubAvatarProvider), UNO).with_session(session));
    let (stop, rx) = watch::channel(false);
    let _task = tokio::spawn(pipes::serve_all(names.clone(), state.clone(), rx, false));
    assert!(!state.game_start_seen());

    let mut req = game_start_in();
    let info = req.request.as_mut().unwrap().info.as_mut().unwrap();
    info.steam = None;
    info.product_id = Some(UNO);
    info.game_args = Some(Vec::new());
    let mut gs = connect(&names.game_start).await;
    send(&mut gs, &req).await;
    for expected in GameStartOut::handshake() {
        assert_eq!(recv::<GameStartOut>(&mut gs).await, expected, "the normal progress + result frames");
    }
    assert!(state.game_start_seen());

    let mut ipc = connect(&names.ipc).await;
    send(&mut ipc, &IpcReq { init: Some(InitReq { product_id: UNO, pid: 99, api_version: 1, ..Default::default() }), ..Default::default() }).await;
    let init = recv::<IpcRsp>(&mut ipc).await.init.unwrap();
    assert_eq!((init.ticket.as_str(), init.account.unwrap().profile_id.as_str()), ("UNO_GAME_TICKET", "prof-direct"));
    assert!(auth.calls.lock().unwrap().is_empty(), "no Steam sign-in attempted");
    stop.send(true).unwrap();
}

/// `run`'s fix for the game starter hanging: its `-gamelauncher_wait_handle` is released only once the `game_start`
/// grant (`StartGrantedRsp`) has been written, not before.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn game_start_grant_releases_the_launcher_wait_handle() {
    use daisy_daemon::launch_gate::{release_on_grant, WaitEvent};
    const UNO: u32 = 3352;
    let names = PipeNames::with_prefix(&unique_prefix());
    let auth = Arc::new(FakeAuth { calls: Mutex::new(Vec::new()), delay: Duration::ZERO });
    let session = AccountSession { profile_id: "prof-direct".into(), ticket: "T".into(), ..Default::default() };
    let state = Arc::new(AppState::new(auth, Arc::new(StubAvatarProvider), UNO).with_session(session));
    let (stop, rx) = watch::channel(false);
    let _task = tokio::spawn(pipes::serve_all(names.clone(), state.clone(), rx, false));

    let event = Arc::new(WaitEvent::new().unwrap());
    let releaser = release_on_grant(state.clone(), event.clone());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!state.start_granted() && !event.is_signaled(), "nothing granted yet: the launcher must keep waiting");

    let mut req = game_start_in();
    let info = req.request.as_mut().unwrap().info.as_mut().unwrap();
    info.steam = None;
    info.product_id = Some(UNO);
    let mut gs = connect(&names.game_start).await;
    send(&mut gs, &req).await;
    for expected in GameStartOut::handshake() {
        assert_eq!(recv::<GameStartOut>(&mut gs).await, expected);
    }
    tokio::time::timeout(Duration::from_secs(5), releaser).await.expect("released after the grant").unwrap();
    assert!(state.start_granted());
    assert!(event.is_signaled(), "the game starter may now create the game process");
    stop.send(true).unwrap();
}

/// `wait_start_granted` also returns at once when the grant went out before anyone waited.
#[tokio::test(flavor = "multi_thread")]
async fn start_grant_is_remembered_for_late_waiters() {
    let s = start(Duration::ZERO);
    let mut req = game_start_in();
    req.request.as_mut().unwrap().info.as_mut().unwrap().steam = None;
    let mut gs = connect(&s.names.game_start).await;
    send(&mut gs, &req).await;
    for _ in GameStartOut::handshake() {
        recv::<GameStartOut>(&mut gs).await;
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while !s.state.start_granted() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(1), s.state.wait_start_granted()).await.expect("already granted");
    s.stop.send(true).unwrap();
}

/// Without a session, a Steam-less `game_start` still gets its handshake (a launch is never blocked on it).
#[tokio::test(flavor = "multi_thread")]
async fn game_start_without_steam_or_session_still_answers() {
    let s = start(Duration::ZERO);
    let mut req = game_start_in();
    req.request.as_mut().unwrap().info.as_mut().unwrap().steam = None;
    let mut gs = connect(&s.names.game_start).await;
    send(&mut gs, &req).await;
    for expected in GameStartOut::handshake() {
        assert_eq!(recv::<GameStartOut>(&mut gs).await, expected);
    }
    assert!(s.auth.calls.lock().unwrap().is_empty());
    assert!(s.state.session().is_none());
    s.stop.send(true).unwrap();
}
