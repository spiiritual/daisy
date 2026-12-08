//! The in-game overlay end to end over in-memory streams: a fake `overlay64.dll` on `uplay_overlay_ipc_pipe_`, a fake
//! game on `uplay_ipc` and a fake `daisy-app` on the control pipe, all through the daemon's real handlers and real
//! shared memory (the "app" writes pixels into the mapping the "DLL" reads, by the names the protocols carry).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets, UBI_APP_ID_SIEGE};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::handler::{handle_control, handle_ipc, AppState, StubAvatarProvider};
use daisy_daemon::overlay::{handle_overlay, SharedSurface};
use daisy_daemon::overlay_proto::*;
use daisy_daemon::proto::*;
use daisy_ipc::{DaemonEvent, OverlayImeAction, OverlayInput, OverlayRect, OverlaySurfaceInfo, UiCommand};
use prost::Message;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(150);
// Captured on `uplay_ipc_pipe_` (`captures/overlay.jsonl`).
const STATE_SHOWING: &str = "32043a020802";
const STATE_HIDDEN: &str = "32043a020803";

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

struct NoAuth;

#[async_trait]
impl AuthProvider for NoAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

fn state() -> Arc<AppState> {
    Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), SIEGE_PRODUCT_ID).with_init_timeout(Duration::from_millis(20)))
}

/// A fake `overlay64.dll`.
struct Dll {
    io: DuplexStream,
}

impl Dll {
    fn connect(st: &Arc<AppState>) -> Self {
        let (client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(handle_overlay(server, st.clone()));
        Self { io: client }
    }

    async fn send(&mut self, req: Req) {
        write_frame(&mut self.io, &Upstream { req: Some(req) }.encode_to_vec()).await.unwrap();
    }

    async fn recv(&mut self) -> Downstream {
        let f = timeout(WAIT, read_frame(&mut self.io)).await.expect("frame timed out").unwrap().expect("pipe closed");
        Downstream::decode(f.as_slice()).unwrap()
    }

    async fn assert_quiet(&mut self) {
        if let Ok(f) = timeout(QUIET, read_frame(&mut self.io)).await {
            panic!("unexpected frame to the DLL: {:?}", f.map(|f| f.map(|b| Downstream::decode(b.as_slice()))));
        }
    }

    async fn start(&mut self, width: u32, height: u32, pid: u32) -> StartSuccessRsp {
        self.send(Req { start: Some(StartReq { width, height, pid }), ..Default::default() }).await;
        let ok = self.recv().await.rsp.and_then(|r| r.start).and_then(|s| s.success).expect("StartSuccessRsp");
        assert_eq!(self.recv().await, Downstream::cursor_change(CURSOR_ARROW), "CursorChangePush follows StartRsp");
        ok
    }

    async fn view_updated(&mut self) -> ViewUpdatedRsp {
        let d = self.recv().await;
        d.rsp.and_then(|r| r.view_updated).unwrap_or_else(|| panic!("expected ViewUpdatedRsp"))
    }

    async fn buffer_ready(&mut self) {
        self.send(Req { buffer_ready: Some(BufferReadyReq {}), ..Default::default() }).await;
    }

    async fn key(&mut self, message: i32, vk: i32) {
        self.send(Req { win32_key_message: Some(Win32KeyMessageReq { message, w_param: vk, l_param: 1 }), ..Default::default() }).await;
    }
}

/// A fake daisy-app on the control pipe.
struct Ui {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    w: WriteHalf<DuplexStream>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Ui {
    async fn connect(st: &Arc<AppState>) -> (Self, DaemonEvent) {
        let (client, server) = tokio::io::duplex(1 << 16);
        let task = tokio::spawn(handle_control(server, st.clone()));
        let (r, w) = tokio::io::split(client);
        let mut ui = Self { lines: BufReader::new(r).lines(), w, task };
        let first = ui.any_event().await;
        assert!(matches!(first, DaemonEvent::Snapshot { .. }));
        (ui, first)
    }

    async fn any_event(&mut self) -> DaemonEvent {
        let line = timeout(WAIT, self.lines.next_line()).await.expect("event timed out").unwrap().expect("control pipe closed");
        daisy_ipc::from_line(&line).unwrap()
    }

    /// The next overlay-related event (others, like the game pid list, are skipped).
    async fn event(&mut self) -> DaemonEvent {
        loop {
            if let e @ (DaemonEvent::OverlaySurfaceUpdated { .. }
            | DaemonEvent::OverlaySurfaceClosed { .. }
            | DaemonEvent::OverlayFrameConsumed { .. }
            | DaemonEvent::OverlayInput { .. }
            | DaemonEvent::OverlayStateChanged { .. }
            | DaemonEvent::Snapshot { .. }) = self.any_event().await
            {
                return e;
            }
        }
    }

    async fn assert_quiet(&mut self) {
        let deadline = tokio::time::Instant::now() + QUIET;
        while let Ok(line) = tokio::time::timeout_at(deadline, self.lines.next_line()).await {
            let e: DaemonEvent = daisy_ipc::from_line(&line.unwrap().unwrap()).unwrap();
            assert!(matches!(e, DaemonEvent::GamePidsUpdated { .. }), "unexpected event: {e:?}");
        }
    }

    async fn send(&mut self, c: &UiCommand) {
        self.w.write_all(daisy_ipc::to_line(c).unwrap().as_bytes()).await.unwrap();
    }

    async fn surface(&mut self) -> OverlaySurfaceInfo {
        match self.event().await {
            DaemonEvent::OverlaySurfaceUpdated { surface } => surface,
            e => panic!("expected OverlaySurfaceUpdated, got {e:?}"),
        }
    }

    async fn disconnect(self) {
        drop(self.lines);
        drop(self.w);
        timeout(WAIT, self.task).await.expect("handler ends").unwrap().unwrap();
    }
}

/// The game on `uplay_ipc`, past `InitReq`.
async fn game(st: &Arc<AppState>, pid: u32) -> DuplexStream {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    tokio::spawn(handle_ipc(server, st.clone()));
    let init = IpcReq { init: Some(InitReq { product_id: 1843, pid, api_version: 1, ..Default::default() }), ..Default::default() };
    write_frame(&mut client, &init.encode_to_vec()).await.unwrap();
    let f = timeout(WAIT, read_frame(&mut client)).await.unwrap().unwrap().unwrap();
    assert!(IpcRsp::decode(f.as_slice()).unwrap().init.is_some());
    client
}

async fn game_frame(g: &mut DuplexStream) -> Vec<u8> {
    timeout(WAIT, read_frame(g)).await.expect("game frame timed out").unwrap().expect("pipe closed")
}

/// A recognisable premultiplied-BGRA pattern.
fn pattern(w: u32, h: u32) -> Vec<u8> {
    (0..w * h).flat_map(|i| [(i % 251) as u8, (i % 7) as u8, 9, 255]).collect()
}

async fn open_overlay(ui: &mut Ui, dll: &mut Dll) {
    ui.send(&UiCommand::SetOverlayOpen { open: true }).await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayStateChanged { open: true });
    assert_eq!(dll.recv().await, Downstream::ui_opened(true));
}

#[tokio::test]
async fn the_app_draws_straight_into_the_game_surface() {
    let st = state();
    let (mut ui, _) = Ui::connect(&st).await;
    let pid = std::process::id();
    let (w, h) = (64, 32);
    let mut dll = Dll::connect(&st);
    let start = dll.start(w, h, pid).await;
    assert_eq!(start.product_id, 1843);
    assert_eq!(start.ubiservices_application_id.as_deref(), Some(UBI_APP_ID_SIEGE));
    assert_eq!(start.virtual_controls_enabled, Some(false));

    // daisy-app is told the same surface the DLL was.
    let surface = ui.surface().await;
    assert_eq!((surface.game_pid, surface.width, surface.height), (pid, w, h));
    assert_eq!((&surface.mapping_name, &surface.mutex_name), (&start.shared_memory_name, &start.shared_memory_mutex_name));
    assert!(surface.mapping_name.starts_with(&format!("daisy_overlay_view_{pid}_")));

    // The app writes pixels into the mapping by name, under the mutex, and says so.
    let mut app = SharedSurface::open(&surface.mapping_name, &surface.mutex_name, w, h).unwrap();
    let px = pattern(w, h);
    app.with_lock(|p| p.copy_from_slice(&px));
    ui.send(&UiCommand::OverlayFrameReady { game_pid: pid, generation: surface.generation, dirty: vec![] }).await;
    let v = dll.view_updated().await;
    assert_eq!((v.dirty_rectangles, v.version), (vec![Rectangle::full(w, h)], 1));
    // What the DLL maps holds exactly the app's pixels: nothing was copied through a pipe.
    let mut game_view = SharedSurface::open(&start.shared_memory_name, &start.shared_memory_mutex_name, w, h).unwrap();
    assert_eq!(game_view.snapshot(), px);

    // Frames while the DLL copies are merged into the next update.
    ui.send(&UiCommand::OverlayFrameReady { game_pid: pid, generation: surface.generation, dirty: vec![OverlayRect { x: 1, y: 2, width: 3, height: 4 }] }).await;
    ui.send(&UiCommand::OverlayFrameReady { game_pid: pid, generation: surface.generation, dirty: vec![OverlayRect { x: 60, y: 30, width: 9, height: 9 }] }).await;
    dll.assert_quiet().await;
    dll.buffer_ready().await;
    let v = dll.view_updated().await;
    let rect = |x0, y0, x1, y1| Rectangle { top_left_pos_x: x0, top_left_pos_y: y0, bottom_right_pos_x: x1, bottom_right_pos_y: y1 };
    assert_eq!((v.dirty_rectangles, v.version), (vec![rect(1, 2, 4, 6), rect(60, 30, 64, 32)], 2));
    dll.buffer_ready().await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayFrameConsumed { game_pid: pid, generation: surface.generation });

    // A frame for another game, or an old generation, changes nothing.
    ui.send(&UiCommand::OverlayFrameReady { game_pid: pid + 1, generation: surface.generation, dirty: vec![] }).await;
    ui.send(&UiCommand::OverlayFrameReady { game_pid: pid, generation: surface.generation + 99, dirty: vec![] }).await;
    dll.assert_quiet().await;

    // Snapshots carry the surface (a reconnecting app picks it up again).
    ui.send(&UiCommand::RequestSnapshot).await;
    match ui.event().await {
        DaemonEvent::Snapshot { overlay_surfaces, .. } => assert_eq!(overlay_surfaces, vec![surface]),
        e => panic!("{e:?}"),
    }
}

#[tokio::test]
async fn opening_hands_input_to_the_app_and_closing_gives_it_back() {
    let st = state();
    let (mut ui, _) = Ui::connect(&st).await;
    let mut dll = Dll::connect(&st);
    dll.start(32, 32, 77).await;
    ui.surface().await;
    let mut g = game(&st, 77).await;

    // Closed: the game keeps its input; nothing reaches the app.
    dll.key(0x100, 0x41).await;
    dll.send(Req { mouse_button_pressed: Some(MouseButtonPressedReq { button: 0 }), ..Default::default() }).await;
    ui.assert_quiet().await;

    open_overlay(&mut ui, &mut dll).await;
    assert_eq!(game_frame(&mut g).await, unhex(STATE_SHOWING), "the game frees the cursor");

    dll.key(0x100, 0x1B).await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayInput { game_pid: 77, input: OverlayInput::Key { message: 0x100, w_param: 0x1B, l_param: 1 } });
    dll.send(Req { mouse_moved: Some(MouseMovedReq { x: 10, y: 20, modifiers: None, is_virtual: None }), ..Default::default() }).await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayInput { game_pid: 77, input: OverlayInput::MouseMove { x: 10, y: 20 } });
    dll.send(Req { mouse_wheel_moved: Some(MouseWheelMovedReq { scroll_x: 0, scroll_y: -120 }), ..Default::default() }).await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayInput { game_pid: 77, input: OverlayInput::Wheel { dx: 0, dy: -120 } });

    // The app closes it (e.g. on Esc): the DLL and the game are told.
    ui.send(&UiCommand::SetOverlayOpen { open: false }).await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayStateChanged { open: false });
    assert_eq!(dll.recv().await, Downstream::ui_closed(true));
    assert_eq!(game_frame(&mut g).await, unhex(STATE_HIDDEN));
    dll.key(0x100, 0x41).await;
    ui.assert_quiet().await;

    // The DLL closes it itself (CloseUiReq), and so does the game losing focus.
    open_overlay(&mut ui, &mut dll).await;
    assert_eq!(game_frame(&mut g).await, unhex(STATE_SHOWING));
    dll.send(Req { close_ui: Some(CloseUiReq {}), ..Default::default() }).await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayStateChanged { open: false });
    assert_eq!(dll.recv().await, Downstream::ui_closed(true));
    assert_eq!(game_frame(&mut g).await, unhex(STATE_HIDDEN));

    open_overlay(&mut ui, &mut dll).await;
    assert_eq!(game_frame(&mut g).await, unhex(STATE_SHOWING));
    dll.send(Req { focus_event: Some(FocusEventReq { focus: Some(false) }), ..Default::default() }).await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayStateChanged { open: false });
    assert_eq!(dll.recv().await, Downstream::ui_closed(true));
    assert!(!st.overlay_open());
}

#[tokio::test]
async fn cursor_and_ime_commands_reach_the_right_game() {
    let st = state();
    let (mut ui, _) = Ui::connect(&st).await;
    let mut a = Dll::connect(&st);
    let mut b = Dll::connect(&st);
    a.start(16, 16, 100).await;
    b.start(16, 16, 200).await;
    ui.send(&UiCommand::SetOverlayCursor { game_pid: 200, cursor: 32649 }).await;
    assert_eq!(b.recv().await, Downstream::cursor_change(32649));
    ui.send(&UiCommand::OverlayIme { game_pid: 200, action: OverlayImeAction::SelectCandidate { index: 1 } }).await;
    assert_eq!(b.recv().await, Downstream::ime_select_candidate(1));
    ui.send(&UiCommand::SetOverlayCursor { game_pid: 999, cursor: 32649 }).await;
    a.assert_quiet().await;
    b.assert_quiet().await;
}

#[tokio::test]
async fn opening_before_the_renderer_is_up_still_reaches_the_dll() {
    let st = state();
    let (mut ui, _) = Ui::connect(&st).await;
    // Connected (as the DLL does, just before InitReq) but no StartReq yet.
    let mut dll = Dll::connect(&st);
    tokio::time::sleep(Duration::from_millis(50)).await;
    ui.send(&UiCommand::SetOverlayOpen { open: true }).await;
    assert_eq!(ui.event().await, DaemonEvent::OverlayStateChanged { open: true });
    dll.assert_quiet().await;
    // StartReq: the surface, then UiOpenedPush at once.
    dll.start(16, 16, 5).await;
    assert_eq!(dll.recv().await, Downstream::ui_opened(true));
}

#[tokio::test]
async fn the_dll_going_away_closes_its_surface_and_the_overlay() {
    let st = state();
    let (mut ui, _) = Ui::connect(&st).await;
    let mut dll = Dll::connect(&st);
    dll.start(16, 16, 31).await;
    let surface = ui.surface().await;
    let mut g = game(&st, 31).await;
    open_overlay(&mut ui, &mut dll).await;
    assert_eq!(game_frame(&mut g).await, unhex(STATE_SHOWING));

    drop(dll);
    assert_eq!(ui.event().await, DaemonEvent::OverlaySurfaceClosed { game_pid: 31, generation: surface.generation });
    assert_eq!(ui.event().await, DaemonEvent::OverlayStateChanged { open: false });
    assert_eq!(game_frame(&mut g).await, unhex(STATE_HIDDEN), "the game gets its cursor back");
    assert!(st.overlays().surfaces().is_empty());
    // Our handles are closed: once nobody else holds them, the objects are gone.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(SharedSurface::open(&surface.mapping_name, &surface.mutex_name, 16, 16).is_err(), "surface freed");
}

#[tokio::test]
async fn the_last_app_leaving_wipes_the_pixels_and_closes() {
    let st = state();
    let (mut ui, _) = Ui::connect(&st).await;
    let mut dll = Dll::connect(&st);
    let start = dll.start(8, 8, 41).await;
    let surface = ui.surface().await;
    let mut app = SharedSurface::open(&surface.mapping_name, &surface.mutex_name, 8, 8).unwrap();
    app.with_lock(|p| p.fill(200));
    ui.send(&UiCommand::OverlayFrameReady { game_pid: 41, generation: surface.generation, dirty: vec![] }).await;
    assert_eq!(dll.view_updated().await.version, 1);
    dll.buffer_ready().await;
    open_overlay(&mut ui, &mut dll).await;

    ui.disconnect().await; // like a crash
    assert_eq!(dll.recv().await, Downstream::ui_closed(true));
    let v = dll.view_updated().await;
    assert_eq!((v.dirty_rectangles, v.version), (vec![Rectangle::full(8, 8)], 2));
    let mut game_view = SharedSurface::open(&start.shared_memory_name, &start.shared_memory_mutex_name, 8, 8).unwrap();
    assert!(game_view.snapshot().iter().all(|&b| b == 0), "nothing stale stays over the game");
    assert!(!st.overlay_open());
}

#[tokio::test]
async fn resize_moves_to_a_new_surface() {
    let st = state();
    let (mut ui, _) = Ui::connect(&st).await;
    let mut dll = Dll::connect(&st);
    dll.start(16, 16, 51).await;
    let first = ui.surface().await;
    dll.send(Req { resize: Some(ResizeReq { width: 32, height: 8 }), ..Default::default() }).await;
    let r = dll.recv().await.rsp.and_then(|r| r.resize).and_then(|r| r.success).expect("ResizeSuccessRsp");
    let second = ui.surface().await;
    assert_eq!((second.width, second.height, &second.mapping_name), (32, 8, &r.shared_memory_name));
    assert!(second.generation > first.generation);
    // A frame still aimed at the old surface is dropped; the new one goes out.
    ui.send(&UiCommand::OverlayFrameReady { game_pid: 51, generation: first.generation, dirty: vec![] }).await;
    dll.assert_quiet().await;
    ui.send(&UiCommand::OverlayFrameReady { game_pid: 51, generation: second.generation, dirty: vec![] }).await;
    assert_eq!(dll.view_updated().await.dirty_rectangles, vec![Rectangle::full(32, 8)]);
}

#[tokio::test]
async fn bad_start_size_fails_and_unknown_requests_are_ignored() {
    let st = state();
    let mut dll = Dll::connect(&st);
    // Req.12 GetConfigurationReq (not handled): ignored, connection stays up.
    write_frame(&mut dll.io, &[0x0a, 0x02, 0x62, 0x00]).await.unwrap();
    dll.send(Req { start: Some(StartReq { width: 0, height: 1080, pid: 1 }), ..Default::default() }).await;
    assert_eq!(dll.recv().await, Downstream::start_failure());
    assert_eq!(st.overlays().started(), 0);
    dll.start(16, 16, 1).await;
    assert_eq!(st.overlays().started(), 1);
}
