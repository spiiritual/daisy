//! Overlay IPC (`IpcReq.9` / `IpcRsp.6`) and the Daisy control pipe, over in-memory streams.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::handler::{handle_control, handle_game_start, handle_ipc, AppState, StubAvatarProvider};
use daisy_daemon::proto::*;
use daisy_ipc::{DaemonEvent, SessionSummary, UiCommand};
use prost::Message;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf};
use tokio::time::timeout;

// Captured on `uplay_ipc_pipe_` (`captures/overlay.jsonl`).
const SHOW_REQ: &str = "4a080a060880803c1001";
const SHOW_RSP: &str = "32080a060880803c1001";
const STATE_SHOWING: &str = "32043a020802";
const STATE_HIDDEN: &str = "32043a020803";

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

struct FakeAuth;

#[async_trait]
impl AuthProvider for FakeAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Ok(AccountSession {
            profile_id: "prof-1".into(),
            user_id: "prof-1".into(),
            display_name: "Disp".into(),
            username: "user".into(),
            email: "secret@example.com".into(),
            country: "US".into(),
            ticket: "SECRET_TICKET".into(),
            session_id: "sess".into(),
            expiration: None,
            game_ticket: None,
            game_app_id: None,
            game_space_id: None,
        })
    }
}

fn state() -> Arc<AppState> {
    // No game_start in most tests: InitReq gives up waiting for a session quickly.
    Arc::new(AppState::new(Arc::new(FakeAuth), Arc::new(StubAvatarProvider), SIEGE_PRODUCT_ID).with_init_timeout(Duration::from_millis(50)))
}

const WAIT: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(150);

/// A fake game on `uplay_ipc`.
struct Game {
    io: DuplexStream,
}

impl Game {
    fn connect(st: &Arc<AppState>) -> Self {
        let (client, server) = tokio::io::duplex(1 << 20);
        tokio::spawn(handle_ipc(server, st.clone()));
        Self { io: client }
    }

    async fn send_raw(&mut self, b: &[u8]) {
        write_frame(&mut self.io, b).await.unwrap();
    }

    async fn send(&mut self, req: &IpcReq) {
        self.send_raw(&req.encode_to_vec()).await;
    }

    async fn recv_raw(&mut self) -> Vec<u8> {
        timeout(WAIT, read_frame(&mut self.io)).await.expect("frame timed out").unwrap().expect("pipe closed")
    }

    async fn recv(&mut self) -> IpcRsp {
        IpcRsp::decode(self.recv_raw().await.as_slice()).unwrap()
    }

    /// The next frame is exactly `hex`.
    async fn expect(&mut self, hex: &str) {
        assert_eq!(self.recv_raw().await, unhex(hex));
    }

    /// Nothing arrives within `d`.
    async fn assert_quiet(&mut self, d: Duration) {
        if let Ok(f) = timeout(d, read_frame(&mut self.io)).await {
            panic!("unexpected frame: {:?}", f.map(|f| f.map(|b| IpcRsp::decode(b.as_slice()))));
        }
    }

    async fn init(&mut self, pid: u32) {
        self.send(&IpcReq { init: Some(InitReq { product_id: 1843, pid, api_version: 1, ..Default::default() }), ..Default::default() }).await;
        assert!(self.recv().await.init.is_some(), "InitRsp");
    }
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

/// A fake daisy-app on the control pipe.
struct Ui {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    w: WriteHalf<DuplexStream>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Ui {
    /// Connects over a `buf`-byte pipe without reading anything yet.
    fn open(st: &Arc<AppState>, buf: usize) -> Self {
        let (client, server) = tokio::io::duplex(buf);
        let task = tokio::spawn(handle_control(server, st.clone()));
        let (r, w) = tokio::io::split(client);
        Self { lines: BufReader::new(r).lines(), w, task }
    }

    /// Connects and checks the first line is a snapshot, which it returns.
    async fn connect(st: &Arc<AppState>) -> (Self, DaemonEvent) {
        let mut ui = Self::open(st, 1 << 16);
        let first = ui.event().await;
        assert!(matches!(first, DaemonEvent::Snapshot { .. }), "first line is a snapshot: {first:?}");
        (ui, first)
    }

    async fn line(&mut self) -> String {
        timeout(WAIT, self.lines.next_line()).await.expect("event timed out").unwrap().expect("control pipe closed")
    }

    async fn event(&mut self) -> DaemonEvent {
        daisy_ipc::from_line(&self.line().await).unwrap()
    }

    async fn send(&mut self, c: &UiCommand) {
        self.w.write_all(daisy_ipc::to_line(c).unwrap().as_bytes()).await.unwrap();
    }

    async fn snapshot(&mut self) -> DaemonEvent {
        self.send(&UiCommand::RequestSnapshot).await;
        self.event().await
    }

    /// Hang up (like a crash) and wait until the daemon has noticed.
    async fn disconnect(self) {
        drop(self.lines);
        drop(self.w);
        timeout(WAIT, self.task).await.expect("handler ends").unwrap().unwrap();
    }
}

#[tokio::test]
async fn overlay_show_req_replies_and_notifies_the_ui() {
    let st = state();
    let (mut ui, snap) = Ui::connect(&st).await;
    assert_eq!(
        snap,
        DaemonEvent::Snapshot {
            session: None,
            active_game_pids: vec![],
            product_id: 1843,
            overlay_open: false,
            friends: vec![],
            requests: vec![],
            presence: daisy_ipc::PresenceStatus::Online,
            pickers: vec![],
            invites: vec![],
            chat_channels: vec![],
            club: Box::default(),
            overlay_surfaces: vec![],
        }
    );

    let mut game = Game::connect(&st);
    game.init(4242).await;
    assert_eq!(ui.event().await, DaemonEvent::GamePidsUpdated { active_game_pids: vec![4242] });

    game.send_raw(&unhex(SHOW_REQ)).await;
    assert_eq!(game.recv_raw().await, unhex(SHOW_RSP), "byte-exact OverlayShowRsp");
    assert_eq!(ui.event().await, DaemonEvent::OverlayShowRequested { section: 1, game_pid: Some(4242) });

    // The request alone doesn't open the overlay: only the UI says when it is showing.
    assert!(!st.overlay_open());
    game.assert_quiet(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn overlay_show_req_before_init_has_no_pid_and_works_without_a_ui() {
    let st = state();
    let mut game = Game::connect(&st);
    // No UI connected: the game still gets its reply.
    game.send_raw(&unhex(SHOW_REQ)).await;
    game.expect(SHOW_RSP).await;

    // The UI that connects later is told about it right after its snapshot.
    let (mut ui, _) = Ui::connect(&st).await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayShowRequested { section: 1, game_pid: None });
    let show = OverlayShowWrap { req: Some(OverlayShowReq { req_id: 983041, section: 4 }), ..Default::default() };
    game.send(&IpcReq { overlay_show: Some(show), ..Default::default() }).await;
    assert_eq!(game.recv().await, IpcRsp::overlay_show(983041));
    assert_eq!(ui.event().await, DaemonEvent::OverlayShowRequested { section: 4, game_pid: None });
}

#[tokio::test]
async fn set_overlay_open_pushes_state_to_every_ready_game_connection() {
    let st = state();
    let mut games = vec![Game::connect(&st), Game::connect(&st), Game::connect(&st)];
    games[0].init(100).await;
    games[1].init(200).await;
    games[2].init(200).await; // a second connection from the same process
    let (mut ui, _) = Ui::connect(&st).await;
    ui.send(&UiCommand::SetOverlayOpen { open: true }).await;
    for g in &mut games {
        g.expect(STATE_SHOWING).await;
    }
    assert_eq!(ui.event().await, DaemonEvent::OverlayStateChanged { open: true });
    assert!(st.overlay_open());
    match ui.snapshot().await {
        DaemonEvent::Snapshot { overlay_open, active_game_pids, .. } => {
            assert!(overlay_open);
            assert_eq!(active_game_pids, vec![100, 200]);
        }
        e => panic!("expected a snapshot, got {e:?}"),
    }

    ui.send(&UiCommand::SetOverlayOpen { open: false }).await;
    for g in &mut games {
        g.expect(STATE_HIDDEN).await;
    }
    assert_eq!(ui.event().await, DaemonEvent::OverlayStateChanged { open: false });
    assert!(!st.overlay_open());

    // A game that left no longer gets pushes, and the others still do.
    drop(games.remove(2));
    wait_until("2 uplay_ipc connections", || st.ipc_active() == 2).await;
    assert_eq!(st.set_overlay_open(true), 2);
    for g in &mut games {
        g.expect(STATE_SHOWING).await;
    }
}

#[tokio::test]
async fn unchanged_set_overlay_open_pushes_nothing() {
    let st = state();
    let mut game = Game::connect(&st);
    game.init(1).await;
    let (mut ui, _) = Ui::connect(&st).await;

    // Already closed: nothing to say.
    for open in [false, true, true] {
        ui.send(&UiCommand::SetOverlayOpen { open }).await;
    }
    game.expect(STATE_SHOWING).await;
    game.assert_quiet(QUIET).await;
    // Exactly one event for the one real change, then the snapshot we ask for.
    assert_eq!(ui.event().await, DaemonEvent::OverlayStateChanged { open: true });
    assert!(matches!(ui.snapshot().await, DaemonEvent::Snapshot { overlay_open: true, .. }));
    assert_eq!(st.set_overlay_open(true), 0, "no-op");
}

#[tokio::test]
async fn no_push_before_init_rsp_then_catch_up() {
    let st = state();
    let mut early = Game::connect(&st);
    wait_until("the connection", || st.ipc_active() == 1).await;
    assert_eq!(st.set_overlay_open(true), 0, "no connection is ready yet");
    early.assert_quiet(QUIET).await;

    // Once its InitRsp is out, a connection is told the overlay is already open, right after the InitRsp.
    early.init(7).await;
    early.expect(STATE_SHOWING).await;
    // A connection that never sent InitReq still gets nothing.
    let mut silent = Game::connect(&st);
    wait_until("2 connections", || st.ipc_active() == 2).await;
    assert_eq!(st.set_overlay_open(false), 1);
    early.expect(STATE_HIDDEN).await;
    silent.assert_quiet(QUIET).await;

    // Closed overlay: a newly initialised connection gets no catch-up push.
    silent.init(8).await;
    silent.assert_quiet(QUIET).await;
}

#[tokio::test]
async fn pushes_and_replies_do_not_interleave() {
    let st = state();
    let mut game = Game::connect(&st);
    game.init(1).await;
    // Pushes racing a reply: every frame must still decode as one whole message.
    for i in 0..20u32 {
        st.set_overlay_open(i % 2 == 0);
        game.send(&IpcReq { product: Some(ProductReq { header: Some(ReqHeader { req_id: i }) }), ..Default::default() }).await;
    }
    let (mut pushes, mut products) = (0, 0);
    while pushes + products < 40 {
        let rsp = game.recv().await;
        if rsp.overlay_v2.is_some() {
            pushes += 1;
        } else if rsp.product.is_some() {
            products += 1;
        }
    }
    assert_eq!((pushes, products), (20, 20));
}

#[tokio::test]
async fn ui_disconnect_with_overlay_open_hides_it() {
    let st = state();
    let (mut a, mut b) = (Game::connect(&st), Game::connect(&st));
    a.init(1).await;
    b.init(2).await;

    let (mut ui, _) = Ui::connect(&st).await;
    let mut events = st.subscribe_events();
    ui.send(&UiCommand::SetOverlayOpen { open: true }).await;
    a.expect(STATE_SHOWING).await;
    b.expect(STATE_SHOWING).await;
    assert_eq!(events.recv().await.unwrap(), DaemonEvent::OverlayStateChanged { open: true });

    // The UI crashes mid-overlay: the daemon closes the overlay for it, and says so.
    ui.disconnect().await;
    a.expect(STATE_HIDDEN).await;
    b.expect(STATE_HIDDEN).await;
    assert_eq!(events.try_recv().unwrap(), DaemonEvent::OverlayStateChanged { open: false });
    assert!(!st.overlay_open());
    assert_eq!(st.control_clients(), 0);

    // A restarted UI sees the overlay closed.
    let (_ui, snap) = Ui::connect(&st).await;
    assert!(matches!(snap, DaemonEvent::Snapshot { overlay_open: false, .. }));
}

#[tokio::test]
async fn fail_safe_waits_for_the_last_ui_client_and_only_fires_when_open() {
    let st = state();
    let mut game = Game::connect(&st);
    game.init(1).await;
    let mut events = st.subscribe_events();

    // Overlay closed: a UI leaving sends nothing.
    let (ui, _) = Ui::connect(&st).await;
    ui.disconnect().await;
    game.assert_quiet(QUIET).await;
    assert!(events.try_recv().is_err(), "no OverlayStateChanged");

    // Two UI clients: the overlay stays open until the last one is gone.
    let (mut first, _) = Ui::connect(&st).await;
    let (second, _) = Ui::connect(&st).await;
    assert_eq!(st.control_clients(), 2);
    first.send(&UiCommand::SetOverlayOpen { open: true }).await;
    game.expect(STATE_SHOWING).await;
    second.disconnect().await;
    game.assert_quiet(QUIET).await;
    assert!(st.overlay_open());
    first.disconnect().await;
    game.expect(STATE_HIDDEN).await;
    assert!(!st.overlay_open());
    assert_eq!(events.try_recv().unwrap(), DaemonEvent::OverlayStateChanged { open: true });
    assert_eq!(events.try_recv().unwrap(), DaemonEvent::OverlayStateChanged { open: false });
}

#[tokio::test]
async fn lagging_ui_gets_a_snapshot_and_no_stale_events() {
    let st = state();
    // A tiny pipe buffer, so the daemon blocks writing to a client that doesn't read and its events back up.
    let mut ui = Ui::open(&st, 256);
    wait_until("the control client", || st.control_clients() == 1).await;

    // Far more events than the per-client buffer holds; ends closed.
    for i in 0..400 {
        st.set_overlay_open(i % 2 == 0);
    }
    assert!(matches!(ui.event().await, DaemonEvent::Snapshot { .. }), "the connect snapshot");
    // Whatever made it out before the lag, then the catch-up snapshot with the final state…
    let mut seen = 0;
    loop {
        match ui.event().await {
            DaemonEvent::OverlayStateChanged { .. } => seen += 1,
            DaemonEvent::Snapshot { overlay_open, .. } => {
                assert!(!overlay_open);
                break;
            }
            e => panic!("unexpected {e:?}"),
        }
        assert!(seen < 400, "never lagged");
    }
    // …and nothing queued before it: the next line answers our request.
    assert!(matches!(ui.snapshot().await, DaemonEvent::Snapshot { overlay_open: false, .. }));
    ui.disconnect().await;
}

#[tokio::test]
async fn malformed_control_lines_are_ignored() {
    let st = state();
    let (mut ui, _) = Ui::connect(&st).await;
    let max = daisy_daemon::handler::MAX_CONTROL_LINE;
    // Not JSON, empty, an unknown type; invalid UTF-8; a line far over the cap (written in pieces).
    ui.w.write_all(b"not json\n\n{\"type\":\"Unknown\"}\n").await.unwrap();
    ui.w.write_all(b"\xff\xfe{\"type\"\n").await.unwrap();
    let chunk = vec![b'a'; 16 * 1024];
    for _ in 0..(3 * max / chunk.len()) {
        ui.w.write_all(&chunk).await.unwrap();
    }
    ui.w.write_all(b"\n").await.unwrap();
    // Exactly at the cap is still a line (unparseable, so ignored, but not "over-long").
    ui.w.write_all(&vec![b' '; max]).await.unwrap();
    ui.w.write_all(b"\n").await.unwrap();
    // Still alive and answering.
    assert!(matches!(ui.snapshot().await, DaemonEvent::Snapshot { .. }));
    ui.send(&UiCommand::SetOverlayOpen { open: true }).await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayStateChanged { open: true });
    assert_eq!(st.control_clients(), 1, "still connected");
}

#[tokio::test]
async fn game_pids_follow_connections() {
    let st = state();
    let (mut ui, _) = Ui::connect(&st).await;
    let mut a = Game::connect(&st);
    a.init(7084).await;
    assert_eq!(ui.event().await, DaemonEvent::GamePidsUpdated { active_game_pids: vec![7084] });
    let mut b = Game::connect(&st);
    b.init(10628).await;
    assert_eq!(ui.event().await, DaemonEvent::GamePidsUpdated { active_game_pids: vec![7084, 10628] });
    assert_eq!(st.active_game_pids(), vec![7084, 10628]);

    drop(a);
    assert_eq!(ui.event().await, DaemonEvent::GamePidsUpdated { active_game_pids: vec![10628] });
    drop(b);
    assert_eq!(ui.event().await, DaemonEvent::GamePidsUpdated { active_game_pids: vec![] });
}

#[tokio::test]
async fn sign_in_is_announced_without_secrets() {
    let st = state();
    let (mut ui, _) = Ui::connect(&st).await;

    let (mut gs, server) = tokio::io::duplex(1 << 16);
    tokio::spawn(handle_game_start(server, st.clone()));
    let start = GameStartIn {
        request: Some(GameStartRequest {
            info: Some(GameStartInfo {
                product_id: Some(SIEGE_PRODUCT_ID),
                steam: Some(SteamBlock { steam_id: Some("7656".into()), auth_blob: Some(vec![8, 2]), ..Default::default() }),
                ..Default::default()
            }),
        }),
    };
    write_frame(&mut gs, &start.encode_to_vec()).await.unwrap();

    let no_secrets = |line: &str| assert!(!line.contains("secret@example.com") && !line.contains("SECRET_TICKET"), "{line}");
    let line = ui.line().await;
    no_secrets(&line);
    let want = SessionSummary { profile_id: "prof-1".into(), display_name: "Disp".into(), username: "user".into() };
    assert_eq!(daisy_ipc::from_line::<DaemonEvent>(&line).unwrap(), DaemonEvent::SessionUpdated { session: want.clone() });

    ui.send(&UiCommand::RequestSnapshot).await;
    let line = ui.line().await;
    no_secrets(&line);
    match daisy_ipc::from_line::<DaemonEvent>(&line).unwrap() {
        DaemonEvent::Snapshot { session, .. } => assert_eq!(session, Some(want)),
        e => panic!("expected a snapshot, got {e:?}"),
    }
}
