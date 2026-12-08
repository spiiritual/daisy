//! Drive the real `daisy-app` through a game's in-game overlay surface without a game: the daemon's real control,
//! `uplay_ipc` and overlay handlers ([`daisy_daemon`]), a fake game on `uplay_ipc` and a fake `overlay64.dll` that
//! copies every frame it is told about (like the real one) and forwards scripted input.
//!
//! ```text
//! cargo build -p daisy-app
//! cargo run -p daisy-app --example fake_game_surface -- <out dir> <script file> [width height]
//! ```
//!
//! It starts `target\debug\daisy-app.exe` itself (on its own control pipe, settings in `<out dir>\data`), then runs
//! the script, one command per line:
//!
//! ```text
//! show <section>        the game's "Open Overlay" button (5 Friends, 4 Chat, ...)
//! move <x> <y>          mouse move (surface pixels)
//! click <x> <y> [r]     move, then press + release (left, or right with `r`)
//! dblclick <x> <y>      move, then down / up / double-click / up, as Windows reports it
//! drag <x0> <y0> <x1> <y1>
//! wheel <dy>
//! type <text>           key-down, WM_CHAR, key-up per character (Shift as needed), as a game forwards them
//! typekeys <text>       the same without WM_CHAR (a game that only forwards keys)
//! key <vk hex> [ctrl|shift]   one key press (e.g. `key 1b` Esc, `key 41 ctrl` Ctrl+A)
//! wait <ms>
//! snap <name>           save the surface as <out dir>\<name>.png (composited over a checkerboard)
//! expect open|closed|blank|drawn
//! ```
//!
//! Every frame, push and the foreground window are logged; the window's state (cloaked, where, size) at each snap.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use daisy_app::capture::{save_png, RgbImage};
use daisy_app::offscreen::window::is_cloaked;
use daisy_app::win32;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::handler::{handle_control, handle_ipc, AppState, StubAvatarProvider};
use daisy_daemon::overlay::{handle_overlay, SharedSurface};
use daisy_daemon::overlay_proto::*;
use daisy_daemon::proto::{InitReq, IpcReq, OverlayShowReq, OverlayShowWrap};
use prost::Message;
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::Mutex as AsyncMutex;

struct NoAuth;

#[async_trait]
impl AuthProvider for NoAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

/// What the fake DLL has seen.
#[derive(Default)]
struct Seen {
    frames: u32,
    pushes: Vec<String>,
    pixels: Vec<u8>,
    open: bool,
}

fn t0() -> Instant {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *T0.get_or_init(Instant::now)
}

macro_rules! log {
    ($($a:tt)*) => { println!("[{:>6} ms] {}", t0().elapsed().as_millis(), format!($($a)*)) };
}

struct Dll {
    w: AsyncMutex<WriteHalf<DuplexStream>>,
}

impl Dll {
    async fn send(&self, req: Req) {
        write_frame(&mut *self.w.lock().await, &Upstream { req: Some(req) }.encode_to_vec()).await.unwrap();
    }
    async fn key(&self, message: u32, vk: u32, l_param: u32) {
        let r = Win32KeyMessageReq { message: message as i32, w_param: vk as i32, l_param: l_param as i32 };
        self.send(Req { win32_key_message: Some(r), ..Default::default() }).await;
    }
    async fn mouse_move(&self, x: i32, y: i32) {
        self.send(Req { mouse_moved: Some(MouseMovedReq { x, y, modifiers: None, is_virtual: None }), ..Default::default() }).await;
    }
    async fn button(&self, button: i32, down: bool) {
        let req = if down {
            Req { mouse_button_pressed: Some(MouseButtonPressedReq { button }), ..Default::default() }
        } else {
            Req { mouse_button_released: Some(MouseButtonReleasedReq { button }), ..Default::default() }
        };
        self.send(req).await;
    }
}

/// The DLL's reader: copy each frame out of the surface (under its mutex, like the real DLL), then `BufferReadyReq`.
async fn dll_reader(mut r: ReadHalf<DuplexStream>, dll: Arc<Dll>, seen: Arc<Mutex<Seen>>, start: StartSuccessRsp, w: u32, h: u32) {
    let mut view = SharedSurface::open(&start.shared_memory_name, &start.shared_memory_mutex_name, w, h).expect("open the surface");
    while let Ok(Some(f)) = read_frame(&mut r).await {
        let d = Downstream::decode(f.as_slice()).unwrap();
        if let Some(v) = d.rsp.as_ref().and_then(|r| r.view_updated.as_ref()) {
            let px = view.snapshot();
            let drawn = px.as_chunks::<4>().0.iter().filter(|p| p[3] != 0).count();
            let rects: Vec<_> = v
                .dirty_rectangles
                .iter()
                .map(|r| format!("{}x{}@{},{}", r.bottom_right_pos_x - r.top_left_pos_x, r.bottom_right_pos_y - r.top_left_pos_y, r.top_left_pos_x, r.top_left_pos_y))
                .collect();
            log!("DLL  ViewUpdated v{} dirty {:?}, {} px drawn", v.version, rects, drawn);
            {
                let mut s = seen.lock().unwrap();
                s.frames += 1;
                s.pixels = px;
            }
            // The game copies at its own frame rate.
            tokio::time::sleep(Duration::from_millis(16)).await;
            dll.send(Req { buffer_ready: Some(BufferReadyReq {}), ..Default::default() }).await;
            continue;
        }
        let p = format!("{d:?}");
        log!("DLL  push {p}");
        let mut s = seen.lock().unwrap();
        if d == Downstream::ui_opened(true) {
            s.open = true;
        }
        if d == Downstream::ui_closed(true) {
            s.open = false;
        }
        s.pushes.push(p);
    }
    log!("DLL  pipe closed");
}

/// Premultiplied BGRA over a checkerboard, as RGB.
fn composite(px: &[u8], w: u32, h: u32) -> RgbImage {
    let mut out = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let bg: u32 = if ((x / 16) + (y / 16)) % 2 == 0 { 90 } else { 60 };
            let a = px[i + 3] as u32;
            for c in [px[i + 2], px[i + 1], px[i]] {
                out.push((c as u32 + bg * (255 - a) / 255).min(255) as u8);
            }
        }
    }
    RgbImage { width: w, height: h, pixels: out }
}

/// A character as the keyboard types it: virtual key, scan code, Shift needed.
fn vk_for(c: char) -> (u32, u32, bool) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, VkKeyScanW, MAPVK_VK_TO_VSC};
    // SAFETY: plain keyboard-layout lookups.
    let v = unsafe { VkKeyScanW(c as u16) } as u16;
    let vk = (v & 0xFF) as u32;
    let scan = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) };
    (vk, scan, v & 0x100 != 0)
}

const WM_KEYDOWN: u32 = 0x100;
const WM_KEYUP: u32 = 0x101;
const WM_CHAR: u32 = 0x102;

fn down_l(scan: u32) -> u32 {
    1 | (scan << 16)
}
fn up_l(scan: u32) -> u32 {
    0xC000_0001 | (scan << 16)
}

async fn press(dll: &Dll, vk: u32, ch: Option<char>, shift: bool, ctrl: bool) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VK_TO_VSC};
    let scan = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) };
    if shift {
        dll.key(WM_KEYDOWN, 0x10, down_l(0x2A)).await;
    }
    if ctrl {
        dll.key(WM_KEYDOWN, 0x11, down_l(0x1D)).await;
    }
    dll.key(WM_KEYDOWN, vk, down_l(scan)).await;
    if let Some(c) = ch {
        let mut buf = [0u16; 2];
        for unit in c.encode_utf16(&mut buf) {
            dll.key(WM_CHAR, *unit as u32, down_l(scan)).await;
        }
    }
    dll.key(WM_KEYUP, vk, up_l(scan)).await;
    if ctrl {
        dll.key(WM_KEYUP, 0x11, up_l(0x1D)).await;
    }
    if shift {
        dll.key(WM_KEYUP, 0x10, up_l(0x2A)).await;
    }
}

fn window_state(app_pid: u32) -> String {
    // The cloaked window is "visible" to EnumWindows (shown, just not composed on screen).
    match win32::find_game_window(&[app_pid]) {
        Some(h) => {
            let r = win32::window_rect(h).unwrap_or_default();
            let c = win32::client_rect_on_screen(h).unwrap_or_default();
            let mon = win32::primary_monitor_rect();
            let on_screen = r.right > mon.left && r.left < mon.right && r.bottom > mon.top && r.top < mon.bottom;
            format!("shown, cloaked={}, client {}x{} at ({},{}), overlaps primary monitor={on_screen}", is_cloaked(h), c.width(), c.height(), c.left, c.top)
        }
        None => "hidden".into(),
    }
}

fn fg() -> String {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    match win32::foreground_window() {
        Some(h) => {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(h.raw(), &mut pid) };
            format!("{:#x} (pid {pid})", h.0)
        }
        None => "none".into(),
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let _ = t0();
    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(args.next().expect("out dir"));
    let script = std::fs::read_to_string(args.next().expect("script file"))?;
    let w: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(1280);
    let h: u32 = args.next().and_then(|v| v.parse().ok()).unwrap_or(720);
    std::fs::create_dir_all(out.join("data"))?;
    let pipe = format!(r"\\.\pipe\daisy_surface_demo_{}", std::process::id());

    let state = Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 1843));
    state.set_session(AccountSession { profile_id: "demo".into(), display_name: "spiiritual".into(), ..Default::default() });
    let mut server = ServerOptions::new().first_pipe_instance(true).create(&pipe)?;
    let st = state.clone();
    let pipe2 = pipe.clone();
    tokio::spawn(async move {
        loop {
            if server.connect().await.is_err() {
                return;
            }
            let client = std::mem::replace(&mut server, ServerOptions::new().create(&pipe2).unwrap());
            log!("APP  connected to the control pipe");
            tokio::spawn(handle_control(client, st.clone()));
        }
    });

    // The game (this process stands in for it): `uplay_ipc` past InitReq.
    let game_pid = std::process::id();
    let (mut game, server) = tokio::io::duplex(1 << 16);
    tokio::spawn(handle_ipc(server, state.clone()));
    let init = IpcReq { init: Some(InitReq { product_id: 1843, pid: game_pid, api_version: 1, ..Default::default() }), ..Default::default() };
    write_frame(&mut game, &init.encode_to_vec()).await?;
    let _ = read_frame(&mut game).await?;
    let (mut game_r, game_w) = tokio::io::split(game);
    tokio::spawn(async move { while let Ok(Some(_)) = read_frame(&mut game_r).await {} });
    let game_w = Arc::new(AsyncMutex::new(game_w));

    // overlay64.dll: StartReq once the "renderer" is up.
    let (client, server) = tokio::io::duplex(1 << 20);
    tokio::spawn(handle_overlay(server, state.clone()));
    let (mut r, wr) = tokio::io::split(client);
    let dll = Arc::new(Dll { w: AsyncMutex::new(wr) });
    dll.send(Req { start: Some(StartReq { width: w, height: h, pid: game_pid }), ..Default::default() }).await;
    let start = loop {
        let f = read_frame(&mut r).await?.expect("dll pipe");
        let d = Downstream::decode(f.as_slice()).unwrap();
        if let Some(s) = d.rsp.and_then(|r| r.start).and_then(|s| s.success) {
            break s;
        }
    };
    log!("DLL  surface {}x{}: {} / {}", w, h, start.shared_memory_name, start.shared_memory_mutex_name);
    let seen = Arc::new(Mutex::new(Seen::default()));
    tokio::spawn(dll_reader(r, dll.clone(), seen.clone(), start, w, h));

    // The real daisy-app.
    let exe = std::env::current_exe()?.parent().and_then(Path::parent).map(|d| d.join("daisy-app.exe")).expect("target dir");
    let mut child = std::process::Command::new(&exe)
        .env("DAISY_CONTROL_PIPE", &pipe)
        .env("DAISY_DATA_DIR", out.join("data"))
        .env("RUST_LOG", "daisy_app=info")
        .stdout(std::fs::File::create(out.join("daisy-app.log"))?)
        .stderr(std::fs::File::create(out.join("daisy-app.err.log"))?)
        .spawn()?;
    let app_pid = child.id();
    log!("APP  started {} (pid {app_pid}); foreground {}", exe.display(), fg());
    tokio::time::sleep(Duration::from_millis(3000)).await;
    let fg_before = win32::foreground_window();

    let snap = |name: &str| {
        let s = seen.lock().unwrap();
        if s.pixels.is_empty() {
            log!("SNAP {name}: no frame yet");
            return;
        }
        let path = out.join(format!("{name}.png"));
        save_png(&composite(&s.pixels, w, h), &path).unwrap();
        let drawn = s.pixels.as_chunks::<4>().0.iter().filter(|p| p[3] != 0).count();
        log!("SNAP {name}: {} frames so far, {drawn} px drawn -> {}", s.frames, path.display());
    };

    let mut failures = 0;
    for line in script.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let a: Vec<&str> = line.split_whitespace().collect();
        let n = |i: usize| a.get(i).and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
        log!("STEP {line}");
        match a[0] {
            "show" => {
                let req = IpcReq { overlay_show: Some(OverlayShowWrap { req: Some(OverlayShowReq { req_id: 1, section: n(1) as u32 }), friend_selection: None }), ..Default::default() };
                write_frame(&mut *game_w.lock().await, &req.encode_to_vec()).await?;
            }
            "move" => dll.mouse_move(n(1), n(2)).await,
            "click" | "dblclick" => {
                let button = if a.get(3) == Some(&"r") { 2 } else { 0 };
                dll.mouse_move(n(1), n(2)).await;
                dll.button(button, true).await;
                dll.button(button, false).await;
                if a[0] == "dblclick" {
                    dll.send(Req { mouse_double_click: Some(MouseDoubleClickReq { button }), ..Default::default() }).await;
                    dll.button(button, false).await;
                }
            }
            "drag" => {
                dll.mouse_move(n(1), n(2)).await;
                dll.button(0, true).await;
                for i in 1..=10 {
                    dll.mouse_move(n(1) + (n(3) - n(1)) * i / 10, n(2) + (n(4) - n(2)) * i / 10).await;
                    tokio::time::sleep(Duration::from_millis(16)).await;
                }
                dll.button(0, false).await;
            }
            "wheel" => dll.send(Req { mouse_wheel_moved: Some(MouseWheelMovedReq { scroll_x: 0, scroll_y: n(1) }), ..Default::default() }).await,
            "type" | "typekeys" => {
                let text = line.split_once(' ').map_or("", |x| x.1);
                for c in text.chars() {
                    let (vk, _, shift) = vk_for(c);
                    press(&dll, vk, (a[0] == "type").then_some(c), shift, false).await;
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            }
            "key" => {
                let vk = u32::from_str_radix(a[1], 16).unwrap();
                press(&dll, vk, (vk == 0x1B).then_some('\u{1b}'), a.get(2) == Some(&"shift"), a.get(2) == Some(&"ctrl")).await;
            }
            "wait" => tokio::time::sleep(Duration::from_millis(n(1) as u64)).await,
            "snap" => {
                snap(a[1]);
                log!("WIN  {}; foreground {}", window_state(app_pid), fg());
            }
            "expect" => {
                let s = seen.lock().unwrap();
                let drawn = s.pixels.as_chunks::<4>().0.iter().filter(|p| p[3] != 0).count();
                let ok = match a[1] {
                    "open" => s.open,
                    "closed" => !s.open,
                    "blank" => drawn == 0,
                    "drawn" => drawn > 0,
                    _ => false,
                };
                log!("{} expect {} (open={}, {drawn} px drawn)", if ok { "PASS" } else { "FAIL" }, a[1], s.open);
                failures += u32::from(!ok);
            }
            other => log!("unknown step {other:?}"),
        }
    }

    let same_fg = win32::foreground_window() == fg_before;
    log!("{} foreground unchanged throughout ({} -> {})", if same_fg { "PASS" } else { "FAIL" }, fg_before.map_or(0, |h| h.0), fg());
    failures += u32::from(!same_fg);
    let frames = seen.lock().unwrap().frames;
    log!("DONE {frames} frames, {failures} failures; {:?}", seen.lock().unwrap().pushes.iter().filter(|p| p.contains("cursor")).count());
    let _ = child.kill();
    std::process::exit(failures as i32);
}
