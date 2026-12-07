//! `uplay_overlay_ipc_pipe_` (`overlay64.dll`) end to end over in-memory streams, together with the game's `uplay_ipc`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets, UBI_APP_ID_SIEGE};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::handler::{handle_ipc, AppState, StubAvatarProvider};
use daisy_daemon::overlay::{draw_test_card, handle_overlay, SharedSurface};
use daisy_daemon::overlay_proto::*;
use daisy_daemon::proto::*;
use prost::Message;
use tokio::io::DuplexStream;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
// Captured on `uplay_ipc_pipe_` (`captures/overlay.jsonl`).
const SHOW_REQ: &str = "4a080a060880803c1001";
const SHOW_RSP: &str = "32080a060880803c1001";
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

async fn recv(io: &mut DuplexStream) -> Vec<u8> {
    timeout(WAIT, read_frame(io)).await.expect("frame timed out").unwrap().expect("pipe closed")
}

async fn assert_quiet(io: &mut DuplexStream) {
    if let Ok(f) = timeout(Duration::from_millis(150), read_frame(io)).await {
        panic!("unexpected frame: {f:?}");
    }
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
        Downstream::decode(recv(&mut self.io).await.as_slice()).unwrap()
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

    async fn key_down(&mut self, vk: i32) {
        self.send(Req { win32_key_message: Some(Win32KeyMessageReq { message: 0x100, w_param: vk, l_param: 1 }), ..Default::default() }).await;
    }
}

/// The game on `uplay_ipc`, past `InitReq`.
async fn game(st: &Arc<AppState>, pid: u32) -> DuplexStream {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    tokio::spawn(handle_ipc(server, st.clone()));
    let init = IpcReq { init: Some(InitReq { product_id: 1843, pid, api_version: 1, ..Default::default() }), ..Default::default() };
    write_frame(&mut client, &init.encode_to_vec()).await.unwrap();
    assert!(IpcRsp::decode(recv(&mut client).await.as_slice()).unwrap().init.is_some());
    client
}

fn card(w: u32, h: u32) -> Vec<u8> {
    let mut p = vec![0u8; (w * h * 4) as usize];
    draw_test_card(&mut p, w, h);
    p
}

#[tokio::test]
async fn open_from_the_game_then_close_with_esc() {
    let st = state();
    let pid = std::process::id();
    let (w, h) = (640, 360);
    let mut dll = Dll::connect(&st);
    let start = dll.start(w, h, pid).await;
    assert_eq!(start.product_id, 1843);
    assert_eq!(start.ubiservices_application_id.as_deref(), Some(UBI_APP_ID_SIEGE));
    assert_eq!(start.virtual_controls_enabled, Some(false));
    assert!(start.shared_memory_name.starts_with(&format!("daisy_overlay_view_{pid}_")), "{}", start.shared_memory_name);
    assert!(start.shared_memory_mutex_name.starts_with(&format!("daisy_overlay_mutex_{pid}_")));
    assert_eq!(st.overlays().started(), 1);

    // What overlay64.dll maps: zeroed (transparent) to begin with.
    let mut surface = SharedSurface::open(&start.shared_memory_name, &start.shared_memory_mutex_name, w, h).unwrap();
    assert!(surface.snapshot().iter().all(|&b| b == 0));

    // Siege's "Open Overlay" button.
    let mut game = game(&st, pid).await;
    write_frame(&mut game, &unhex(SHOW_REQ)).await.unwrap();
    assert_eq!(recv(&mut game).await, unhex(SHOW_RSP));

    // Card drawn → ViewUpdatedRsp(full frame, v1) → UiOpenedPush → OverlayStateChangedPush(2) on uplay_ipc.
    let v = dll.view_updated().await;
    assert_eq!((v.dirty_rectangles, v.version), (vec![Rectangle::full(w, h)], 1));
    assert_eq!(dll.recv().await, Downstream::ui_opened(true));
    assert_eq!(recv(&mut game).await, unhex(STATE_SHOWING));
    assert!(st.overlay_open());
    assert_eq!(surface.snapshot(), card(w, h), "the test card is in shared memory");

    // Input while open: logged, no reply; a left click doesn't close.
    dll.send(Req { mouse_moved: Some(MouseMovedReq { x: 10, y: 20, modifiers: None, is_virtual: None }), ..Default::default() }).await;
    dll.send(Req { mouse_button_pressed: Some(MouseButtonPressedReq { button: 0 }), ..Default::default() }).await;
    dll.send(Req { update_fps: Some(UpdateFpsReq { fps: 144 }), ..Default::default() }).await;
    assert_quiet(&mut dll.io).await;

    dll.send(Req { buffer_ready: Some(BufferReadyReq {}), ..Default::default() }).await;
    dll.key_down(0x1B).await; // Esc

    // UiClosedPush → OverlayStateChangedPush(3) → cleared buffer, ViewUpdatedRsp(v2).
    assert_eq!(dll.recv().await, Downstream::ui_closed(true));
    assert_eq!(recv(&mut game).await, unhex(STATE_HIDDEN));
    let v = dll.view_updated().await;
    assert_eq!((v.dirty_rectangles, v.version), (vec![Rectangle::full(w, h)], 2));
    assert!(!st.overlay_open());
    assert!(surface.snapshot().iter().all(|&b| b == 0), "cleared");
    assert_quiet(&mut dll.io).await;
    assert_quiet(&mut game).await;
}

#[tokio::test]
async fn shift_f2_toggles_and_updates_wait_for_buffer_ready() {
    let st = state();
    let mut dll = Dll::connect(&st);
    dll.start(64, 32, 1).await;

    dll.key_down(0x10).await; // Shift
    dll.key_down(0x71).await; // F2
    assert_eq!(dll.view_updated().await.version, 1);
    assert_eq!(dll.recv().await, Downstream::ui_opened(true));
    assert!(st.overlay_open());

    // Closed again before the DLL acknowledged v1: the cleared frame waits for BufferReadyReq.
    dll.key_down(0x71).await;
    assert_eq!(dll.recv().await, Downstream::ui_closed(true));
    assert_quiet(&mut dll.io).await;
    assert!(!st.overlay_open());
    dll.send(Req { buffer_ready: Some(BufferReadyReq {}), ..Default::default() }).await;
    assert_eq!(dll.view_updated().await.version, 2);
}

#[tokio::test]
async fn right_click_and_close_ui_req_close_and_resize_moves_the_surface() {
    let st = state();
    let mut dll = Dll::connect(&st);
    let first = dll.start(64, 32, 7).await;
    assert_eq!(st.overlays().request_open(Some(7)), 1);
    dll.view_updated().await;
    assert_eq!(dll.recv().await, Downstream::ui_opened(true));
    dll.send(Req { buffer_ready: Some(BufferReadyReq {}), ..Default::default() }).await;

    // Resize while open: new names, the card redrawn there and announced.
    dll.send(Req { resize: Some(ResizeReq { width: 96, height: 48 }), ..Default::default() }).await;
    let r = dll.recv().await.rsp.and_then(|r| r.resize).and_then(|r| r.success).expect("ResizeSuccessRsp");
    assert_ne!(r.shared_memory_name, first.shared_memory_name);
    let v = dll.view_updated().await;
    assert_eq!(v.dirty_rectangles, vec![Rectangle::full(96, 48)]);
    let mut surface = SharedSurface::open(&r.shared_memory_name, &r.shared_memory_mutex_name, 96, 48).unwrap();
    assert_eq!(surface.snapshot(), card(96, 48));
    dll.send(Req { buffer_ready: Some(BufferReadyReq {}), ..Default::default() }).await;

    // Right click closes.
    dll.send(Req { mouse_button_pressed: Some(MouseButtonPressedReq { button: 1 }), ..Default::default() }).await;
    assert_eq!(dll.recv().await, Downstream::ui_closed(true));
    dll.view_updated().await;
    dll.send(Req { buffer_ready: Some(BufferReadyReq {}), ..Default::default() }).await;

    // CloseUiReq closes too. (Reopened with Shift+F2: a frame, so it's handled after the BufferReadyReq above.)
    dll.key_down(0x10).await;
    dll.key_down(0x71).await;
    dll.view_updated().await;
    assert_eq!(dll.recv().await, Downstream::ui_opened(true));
    dll.send(Req { buffer_ready: Some(BufferReadyReq {}), ..Default::default() }).await;
    dll.send(Req { close_ui: Some(CloseUiReq {}), ..Default::default() }).await;
    assert_eq!(dll.recv().await, Downstream::ui_closed(true));
    assert!(!st.overlay_open());
}

#[tokio::test]
async fn show_req_goes_to_the_asking_games_overlay_and_disconnect_hides_it() {
    let st = state();
    let mut a = Dll::connect(&st);
    let mut b = Dll::connect(&st);
    a.start(32, 32, 100).await;
    b.start(32, 32, 200).await;
    // An overlay connection that never sent StartReq is never asked.
    let mut idle = Dll::connect(&st);

    let mut game = game(&st, 200).await;
    write_frame(&mut game, &unhex(SHOW_REQ)).await.unwrap();
    assert_eq!(recv(&mut game).await, unhex(SHOW_RSP));
    b.view_updated().await;
    assert_eq!(b.recv().await, Downstream::ui_opened(true));
    assert_eq!(recv(&mut game).await, unhex(STATE_SHOWING));
    assert_quiet(&mut a.io).await;
    assert_quiet(&mut idle.io).await;

    // The DLL goes away with the overlay open: the game gets its cursor back.
    drop(b);
    assert_eq!(recv(&mut game).await, unhex(STATE_HIDDEN));
    assert!(!st.overlay_open());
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
    // Nothing to open without a surface.
    assert_eq!(st.overlays().request_open(None), 0);
    dll.start(16, 16, 1).await;
}
