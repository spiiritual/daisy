//! `uplay_overlay_ipc_pipe_`: drawing into the game through Ubisoft's own `overlay64.dll` (proof of concept).
//!
//! The DLL, loaded in the game, connects once at start-up and sends `StartReq {width, height, pid}`. We answer with the
//! names of a `width * height * 4` BGRA (premultiplied alpha) shared-memory surface and its named mutex; the DLL maps
//! them and composites the surface over the game's frames, even in exclusive fullscreen. Each time we change the pixels
//! we send `ViewUpdatedRsp {dirty rectangles, version}`; the DLL answers `BufferReadyReq` once it has copied them, and
//! only then may the next update go out (later redraws are coalesced into one). Input reaches us as
//! `Win32KeyMessageReq` / `Mouse*Req` while the overlay is open.
//!
//! The POC draws a fixed test card: the game's "Open Overlay" button (`IpcReq.9` on `uplay_ipc`) or `Shift+F2` opens
//! it; `Esc`, a right click, `CloseUiReq` or `Shift+F2` close it. Opening and closing also push
//! `OverlayStateChangedPush` on `uplay_ipc` ([`AppState::set_overlay_open`]), so the game frees / takes back the cursor.
//!
//! Wire types: [`crate::overlay_proto`]. Framing: `u32` big-endian length + protobuf, like every other pipe.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

use crate::auth::game_app_id;
use crate::framing::{read_frame, write_frame};
use crate::handler::AppState;
use crate::overlay_proto::*;

// ───────────────────────────── shared-memory surface ─────────────────────────────

/// Largest surface we allocate (an 8K frame is ~132 MB).
pub const MAX_SURFACE_BYTES: usize = 256 * 1024 * 1024;

/// How long a paint waits for the DLL to release the surface mutex before drawing anyway.
const LOCK_TIMEOUT_MS: u32 = 200;

/// A named, pagefile-backed BGRA surface (`CreateFileMappingW(INVALID_HANDLE_VALUE, …)` + `MapViewOfFile`) and its
/// named mutex. Names carry no `Local\`/`Global\` prefix, like the real launcher's, so they live in the session's
/// namespace. Unmapped and closed on drop; the DLL's own handles keep the objects alive until it lets go too.
pub struct SharedSurface {
    mapping: windows_sys::Win32::Foundation::HANDLE,
    view: *mut u8,
    mutex: windows_sys::Win32::Foundation::HANDLE,
    len: usize,
    width: u32,
    height: u32,
    name: String,
    mutex_name: String,
}

// SAFETY: the handles and the view are process-wide, not thread-bound; `&mut self` serialises our access to the view.
// (The mutex *ownership* is thread-bound, which is why `with_lock` acquires and releases it within one call.)
unsafe impl Send for SharedSurface {}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// `width * height * 4`, if non-empty and within [`MAX_SURFACE_BYTES`].
pub fn surface_len(width: u32, height: u32) -> Option<usize> {
    let len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    (len > 0 && len <= MAX_SURFACE_BYTES).then_some(len)
}

impl SharedSurface {
    /// Create a fresh, zeroed surface. `AlreadyExists` if either name is taken (the caller picks another).
    pub fn create(name: &str, mutex_name: &str, width: u32, height: u32) -> io::Result<Self> {
        use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, FILE_MAP_ALL_ACCESS, PAGE_READWRITE};
        use windows_sys::Win32::System::Threading::CreateMutexW;

        let len = surface_len(width, height)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("bad overlay size {width}x{height}")))?;
        let mut s = Self::empty(name, mutex_name, width, height, len);
        let already = io::Error::new(io::ErrorKind::AlreadyExists, format!("{name} or {mutex_name} already exists"));

        let wname = wide(name);
        // SAFETY: pagefile-backed mapping (INVALID_HANDLE_VALUE) of `len` bytes, default security, NUL-terminated name.
        // GetLastError is read straight after, on the same thread.
        let (mapping, existed) = unsafe {
            let h = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, (len as u64 >> 32) as u32, len as u32, wname.as_ptr());
            (h, GetLastError() == ERROR_ALREADY_EXISTS)
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        s.mapping = mapping; // closed by Drop from here on
        if existed {
            return Err(already);
        }
        // SAFETY: maps the whole mapping we just created; checked for null below.
        let view = unsafe { MapViewOfFile(s.mapping, FILE_MAP_ALL_ACCESS, 0, 0, len) };
        if view.Value.is_null() {
            return Err(io::Error::last_os_error());
        }
        s.view = view.Value.cast();

        let wmutex = wide(mutex_name);
        // SAFETY: unowned named mutex, default security, NUL-terminated name.
        let (mutex, existed) = unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, wmutex.as_ptr());
            (h, GetLastError() == ERROR_ALREADY_EXISTS)
        };
        if mutex.is_null() {
            return Err(io::Error::last_os_error());
        }
        s.mutex = mutex;
        if existed {
            return Err(already);
        }
        // A new pagefile-backed section is zero-filled by the OS: the surface starts fully transparent.
        Ok(s)
    }

    /// Open an existing surface by name, as `overlay64.dll` does (used by tests and diagnostics).
    pub fn open(name: &str, mutex_name: &str, width: u32, height: u32) -> io::Result<Self> {
        use windows_sys::Win32::System::Memory::{MapViewOfFile, OpenFileMappingW, FILE_MAP_ALL_ACCESS};
        use windows_sys::Win32::System::Threading::{OpenMutexW, MUTEX_ALL_ACCESS};

        let len = surface_len(width, height).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let mut s = Self::empty(name, mutex_name, width, height, len);
        // SAFETY: NUL-terminated names; every result is checked before use and closed by Drop.
        unsafe {
            s.mapping = OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide(name).as_ptr());
            if s.mapping.is_null() {
                return Err(io::Error::last_os_error());
            }
            let view = MapViewOfFile(s.mapping, FILE_MAP_ALL_ACCESS, 0, 0, len);
            if view.Value.is_null() {
                return Err(io::Error::last_os_error());
            }
            s.view = view.Value.cast();
            s.mutex = OpenMutexW(MUTEX_ALL_ACCESS, 0, wide(mutex_name).as_ptr());
            if s.mutex.is_null() {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(s)
    }

    fn empty(name: &str, mutex_name: &str, width: u32, height: u32, len: usize) -> Self {
        Self {
            mapping: std::ptr::null_mut(),
            view: std::ptr::null_mut(),
            mutex: std::ptr::null_mut(),
            len,
            width,
            height,
            name: name.to_owned(),
            mutex_name: mutex_name.to_owned(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn mutex_name(&self) -> &str {
        &self.mutex_name
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Run `f` on the pixels while holding the named mutex. Synchronous on purpose: a Win32 mutex is owned by a
    /// thread, so it must be released on the thread that took it (no `.await` in between). If the DLL holds it for
    /// more than [`LOCK_TIMEOUT_MS`], `f` runs anyway (a torn frame beats a stuck daemon).
    pub fn with_lock<R>(&mut self, f: impl FnOnce(&mut [u8]) -> R) -> R {
        use windows_sys::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{ReleaseMutex, WaitForSingleObject};
        // SAFETY: `self.mutex` is a live mutex handle for as long as `self` exists.
        let wait = unsafe { WaitForSingleObject(self.mutex, LOCK_TIMEOUT_MS) };
        let owned = wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED;
        if !owned {
            tracing::warn!(mutex = %self.mutex_name, wait, "overlay surface mutex not acquired; drawing anyway");
        }
        // SAFETY: `view` maps exactly `len` bytes and lives until Drop; `&mut self` makes this the only reference.
        let pixels = unsafe { std::slice::from_raw_parts_mut(self.view, self.len) };
        let r = f(pixels);
        if owned {
            // SAFETY: we own the mutex on this thread (acquired above).
            unsafe { ReleaseMutex(self.mutex) };
        }
        r
    }

    /// A copy of the pixels (taken under the mutex).
    pub fn snapshot(&mut self) -> Vec<u8> {
        self.with_lock(|p| p.to_vec())
    }
}

impl Drop for SharedSurface {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS};
        // SAFETY: each handle/view is either null (never created) or ours and released exactly once, here.
        unsafe {
            if !self.view.is_null() {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view.cast() });
            }
            if !self.mapping.is_null() {
                CloseHandle(self.mapping);
            }
            if !self.mutex.is_null() {
                CloseHandle(self.mutex);
            }
        }
    }
}

/// Distinguishes surfaces across connections and resizes within this daemon.
static SURFACE_SEQ: AtomicU64 = AtomicU64::new(1);

/// A new surface named `daisy_overlay_view_<pid>_<seq>` / `daisy_overlay_mutex_<pid>_<seq>`; a name left over from
/// an earlier daemon (whose objects the game still holds) is skipped.
fn allocate_surface(pid: u32, width: u32, height: u32) -> io::Result<SharedSurface> {
    let mut last = None;
    for _ in 0..8 {
        let seq = SURFACE_SEQ.fetch_add(1, Ordering::Relaxed);
        let (name, mutex) = (format!("daisy_overlay_view_{pid}_{seq}"), format!("daisy_overlay_mutex_{pid}_{seq}"));
        match SharedSurface::create(&name, &mutex, width, height) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            r => return r,
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
}

// ───────────────────────────── the test card ─────────────────────────────

/// Premultiplied BGRA for straight `r, g, b` at alpha `a` (rounded).
pub const fn premultiply(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    const fn m(c: u8, a: u8) -> u8 {
        ((c as u32 * a as u32 + 127) / 255) as u8
    }
    [m(b, a), m(g, a), m(r, a), a]
}

pub const CARD_WIDTH: u32 = 520;
pub const CARD_HEIGHT: u32 = 260;
pub const CARD_BORDER: u32 = 2;
/// `rgba(18, 20, 26, 0.85)`, premultiplied: `[22, 17, 15, 217]`.
pub const PANEL_BGRA: [u8; 4] = premultiply(18, 20, 26, 217);
/// Daisy yellow `#FFD23F`, opaque.
pub const BORDER_BGRA: [u8; 4] = premultiply(0xFF, 0xD2, 0x3F, 0xFF);
/// The three swatches, left to right, in the card's top-left corner.
pub const SWATCHES: [[u8; 4]; 3] = [premultiply(255, 0, 0, 255), premultiply(0, 255, 0, 255), premultiply(0, 0, 255, 255)];
pub const SWATCH_SIZE: u32 = 40;
/// From the card's outer edge to the first swatch.
pub const SWATCH_INSET: u32 = 24;
pub const SWATCH_GAP: u32 = 16;

/// `(x, y, w, h)` of `[x0, x1) × [y0, y1)` style rectangles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    fn intersect(self, o: Rect) -> Rect {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = (self.x + self.w).min(o.x + o.w);
        let y1 = (self.y + self.h).min(o.y + o.h);
        Rect { x: x0, y: y0, w: x1.saturating_sub(x0), h: y1.saturating_sub(y0) }
    }

    fn inset(self, d: u32) -> Rect {
        Rect { x: self.x + d, y: self.y + d, w: self.w.saturating_sub(2 * d), h: self.h.saturating_sub(2 * d) }
    }
}

/// The card, centred (and shrunk to fit a frame smaller than 520×260).
pub fn card_rect(width: u32, height: u32) -> Rect {
    let (w, h) = (CARD_WIDTH.min(width), CARD_HEIGHT.min(height));
    Rect { x: (width - w) / 2, y: (height - h) / 2, w, h }
}

/// Swatch `i` (0 = red, 1 = green, 2 = blue) before clipping.
pub fn swatch_rect(card: Rect, i: u32) -> Rect {
    Rect { x: card.x + SWATCH_INSET + i * (SWATCH_SIZE + SWATCH_GAP), y: card.y + SWATCH_INSET, w: SWATCH_SIZE, h: SWATCH_SIZE }
}

fn fill(pixels: &mut [u8], width: u32, r: Rect, bgra: [u8; 4]) {
    if r.w == 0 || r.h == 0 {
        return;
    }
    for y in r.y..r.y + r.h {
        let row = (y as usize * width as usize + r.x as usize) * 4;
        pixels[row..row + r.w as usize * 4].as_chunks_mut::<4>().0.fill(bgra);
    }
}

/// Draw the test card into a `width × height` BGRA buffer: transparent everywhere but a centred charcoal panel with
/// a 2 px daisy-yellow border and red, green and blue squares in its top-left corner.
pub fn draw_test_card(pixels: &mut [u8], width: u32, height: u32) {
    debug_assert_eq!(pixels.len(), width as usize * height as usize * 4);
    pixels.fill(0);
    let card = card_rect(width, height);
    fill(pixels, width, card, BORDER_BGRA);
    let inner = card.inset(CARD_BORDER);
    fill(pixels, width, inner, PANEL_BGRA);
    for (i, c) in SWATCHES.into_iter().enumerate() {
        fill(pixels, width, swatch_rect(card, i as u32).intersect(inner), c);
    }
}

// ───────────────────────────── connections, as the rest of the daemon sees them ─────────────────────────────

/// Asks an overlay connection to do something on another pipe's behalf.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayCommand {
    /// The game asked for the overlay (`IpcReq.9`).
    Open,
}

/// Open `uplay_overlay_ipc_pipe_` connections (one per game process with `overlay64.dll`).
#[derive(Default)]
pub struct OverlayRegistry {
    conns: Mutex<HashMap<u64, OverlayConn>>,
    next_id: AtomicU64,
}

struct OverlayConn {
    commands: mpsc::UnboundedSender<OverlayCommand>,
    /// The game pid from `StartReq`; `None` until the surface exists.
    pid: Option<u32>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl OverlayRegistry {
    fn register(&self) -> (u64, mpsc::UnboundedReceiver<OverlayCommand>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (commands, rx) = mpsc::unbounded_channel();
        lock(&self.conns).insert(id, OverlayConn { commands, pid: None });
        (id, rx)
    }

    fn set_started(&self, id: u64, pid: u32) {
        if let Some(c) = lock(&self.conns).get_mut(&id) {
            c.pid = Some(pid);
        }
    }

    fn unregister(&self, id: u64) {
        lock(&self.conns).remove(&id);
    }

    /// Connections that have a surface (answered `StartReq`).
    pub fn started(&self) -> usize {
        lock(&self.conns).values().filter(|c| c.pid.is_some()).count()
    }

    /// Ask the started connections of `game_pid` to open the overlay, or every started connection if none of them
    /// belongs to `game_pid` (or it is unknown). Returns how many were asked.
    pub fn request_open(&self, game_pid: Option<u32>) -> usize {
        let conns = lock(&self.conns);
        let started = || conns.values().filter(|c| c.pid.is_some());
        let matching = started().filter(|c| game_pid.is_some() && c.pid == game_pid).count();
        let targets: Vec<_> = if matching > 0 { started().filter(|c| c.pid == game_pid).collect() } else { started().collect() };
        targets.into_iter().filter(|c| c.commands.send(OverlayCommand::Open).is_ok()).count()
    }
}

struct RegistrationGuard {
    state: Arc<AppState>,
    id: u64,
}

impl Drop for RegistrationGuard {
    fn drop(&mut self) {
        self.state.overlays().unregister(self.id);
    }
}

// ───────────────────────────── one connection's state machine ─────────────────────────────

const WM_KEYDOWN: i32 = 0x0100;
const WM_KEYUP: i32 = 0x0101;
const WM_SYSKEYDOWN: i32 = 0x0104;
const WM_SYSKEYUP: i32 = 0x0105;
const VK_SHIFT: i32 = 0x10;
const VK_LSHIFT: i32 = 0xA0;
const VK_RSHIFT: i32 = 0xA1;
const VK_ESCAPE: i32 = 0x1B;
const VK_F2: i32 = 0x71;
/// `lParam` bit 30: the key was already down (auto-repeat).
const KEY_WAS_DOWN: i32 = 1 << 30;
/// The button number a right click arrives as.
const RIGHT_BUTTON: i32 = 1;

/// What the connection should do next, in order.
// A handful live at a time, briefly: boxing the message would buy nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq)]
enum Out {
    Send(Downstream),
    /// [`AppState::set_overlay_open`] (pushes `OverlayStateChangedPush` on `uplay_ipc`).
    SetOverlayOpen(bool),
}

/// Whether Shift is physically held right now (fallback for when the DLL doesn't forward the Shift key itself).
fn shift_held_globally() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: no pointers; reads the global async key state.
    unsafe { GetAsyncKeyState(VK_SHIFT) < 0 }
}

struct Session {
    product_id: u32,
    pid: u32,
    surface: Option<SharedSurface>,
    open: bool,
    /// Last `ViewUpdatedRsp.version` sent.
    version: u32,
    /// No `ViewUpdatedRsp` is awaiting its `BufferReadyReq`.
    buffer_ready: bool,
    /// A redraw happened while the DLL was still busy with the previous one.
    update_pending: bool,
    /// Shift is down, from the `WM_KEYDOWN`/`WM_KEYUP` the DLL forwarded.
    shift_down: bool,
    shift_held: fn() -> bool,
}

impl Session {
    fn new(product_id: u32) -> Self {
        Self {
            product_id,
            pid: 0,
            surface: None,
            open: false,
            version: 0,
            buffer_ready: true,
            update_pending: false,
            shift_down: false,
            shift_held: shift_held_globally,
        }
    }

    /// Repaint the whole surface: the card while open, transparent otherwise.
    fn paint(&mut self) {
        let open = self.open;
        if let Some(s) = self.surface.as_mut() {
            let (w, h) = (s.width(), s.height());
            s.with_lock(|p| if open { draw_test_card(p, w, h) } else { p.fill(0) });
        }
    }

    /// A full-frame `ViewUpdatedRsp`, unless the DLL hasn't acknowledged the previous one yet (then it goes out on the
    /// next `BufferReadyReq`, merged with any other redraws in between).
    fn view_update(&mut self) -> Option<Out> {
        let s = self.surface.as_ref()?;
        if !self.buffer_ready {
            tracing::trace!("view update deferred until BufferReadyReq");
            self.update_pending = true;
            return None;
        }
        self.buffer_ready = false;
        self.update_pending = false;
        self.version = self.version.wrapping_add(1);
        tracing::debug!(version = self.version, "ViewUpdatedRsp");
        Some(Out::Send(Downstream::view_updated(vec![Rectangle::full(s.width(), s.height())], self.version)))
    }

    fn start(&mut self, req: StartReq) -> Vec<Out> {
        tracing::info!(width = req.width, height = req.height, pid = req.pid, "overlay StartReq");
        let surface = match allocate_surface(req.pid, req.width, req.height) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, width = req.width, height = req.height, "cannot create the overlay surface; StartFailureRsp");
                return vec![Out::Send(Downstream::start_failure())];
            }
        };
        tracing::info!(view = surface.name(), mutex = surface.mutex_name(), "overlay surface ready");
        let rsp = StartSuccessRsp {
            shared_memory_name: surface.name().to_owned(),
            shared_memory_mutex_name: surface.mutex_name().to_owned(),
            product_id: self.product_id,
            ubiservices_application_id: game_app_id(self.product_id).map(str::to_owned),
            ubiservices_space_id: None,
            virtual_controls_enabled: Some(false),
        };
        self.pid = req.pid;
        self.surface = Some(surface);
        self.buffer_ready = true;
        self.update_pending = false;
        let mut out = vec![Out::Send(Downstream::start_success(rsp)), Out::Send(Downstream::cursor_change(CURSOR_ARROW))];
        if self.open {
            // A second StartReq while open: the new surface needs the card too.
            self.paint();
            out.extend(self.view_update());
        }
        out
    }

    fn resize(&mut self, req: ResizeReq) -> Vec<Out> {
        tracing::info!(width = req.width, height = req.height, "overlay ResizeReq");
        let surface = match allocate_surface(self.pid, req.width, req.height) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "cannot resize the overlay surface; ResizeFailureRsp");
                return vec![Out::Send(Downstream::resize_failure())];
            }
        };
        let rsp = Downstream::resize_success(surface.name().to_owned(), surface.mutex_name().to_owned());
        self.surface = Some(surface);
        // An update outstanding on the old surface will never be acknowledged against the new one.
        self.buffer_ready = true;
        self.update_pending = false;
        let mut out = vec![Out::Send(rsp)];
        if self.open {
            self.paint();
            out.extend(self.view_update());
        }
        out
    }

    fn open(&mut self, why: &str) -> Vec<Out> {
        if self.surface.is_none() {
            tracing::warn!(why, "overlay open requested before StartReq; ignored");
            return Vec::new();
        }
        if self.open {
            tracing::debug!(why, "overlay already open");
            return Vec::new();
        }
        tracing::info!(why, "opening the in-game overlay");
        self.open = true;
        self.paint();
        let mut out: Vec<Out> = self.view_update().into_iter().collect();
        out.push(Out::Send(Downstream::ui_opened(true)));
        out.push(Out::SetOverlayOpen(true));
        out
    }

    fn close(&mut self, why: &str) -> Vec<Out> {
        if !self.open {
            tracing::debug!(why, "overlay already closed");
            return Vec::new();
        }
        tracing::info!(why, "closing the in-game overlay");
        self.open = false;
        self.paint();
        let mut out = vec![Out::Send(Downstream::ui_closed(true)), Out::SetOverlayOpen(false)];
        out.extend(self.view_update());
        out
    }

    fn buffer_ready(&mut self) -> Vec<Out> {
        tracing::trace!(version = self.version, "BufferReadyReq");
        self.buffer_ready = true;
        if self.update_pending {
            return self.view_update().into_iter().collect();
        }
        Vec::new()
    }

    fn key(&mut self, k: Win32KeyMessageReq) -> Vec<Out> {
        tracing::info!(
            message = format_args!("{:#06x}", k.message),
            w_param = format_args!("{:#04x}", k.w_param),
            l_param = format_args!("{:#010x}", k.l_param),
            open = self.open,
            "overlay Win32KeyMessageReq"
        );
        let down = matches!(k.message, WM_KEYDOWN | WM_SYSKEYDOWN);
        let up = matches!(k.message, WM_KEYUP | WM_SYSKEYUP);
        if matches!(k.w_param, VK_SHIFT | VK_LSHIFT | VK_RSHIFT) && (down || up) {
            self.shift_down = down;
            return Vec::new();
        }
        if !down || k.l_param & KEY_WAS_DOWN != 0 {
            return Vec::new();
        }
        match k.w_param {
            VK_F2 if self.shift_down || (self.shift_held)() => {
                if self.open {
                    self.close("Shift+F2")
                } else {
                    self.open("Shift+F2")
                }
            }
            VK_ESCAPE if self.open => self.close("Esc"),
            _ => Vec::new(),
        }
    }

    fn mouse_pressed(&mut self, button: i32) -> Vec<Out> {
        tracing::info!(button, open = self.open, "overlay MouseButtonPressedReq");
        if self.open && button == RIGHT_BUTTON {
            return self.close("right click");
        }
        Vec::new()
    }

    fn request(&mut self, req: Req, raw: &[u8]) -> Vec<Out> {
        if let Some(r) = req.start {
            self.start(r)
        } else if let Some(r) = req.resize {
            self.resize(r)
        } else if let Some(k) = req.win32_key_message {
            self.key(k)
        } else if let Some(m) = req.mouse_button_pressed {
            self.mouse_pressed(m.button)
        } else if let Some(m) = req.mouse_button_released {
            tracing::info!(button = m.button, open = self.open, "overlay MouseButtonReleasedReq");
            Vec::new()
        } else if let Some(m) = req.mouse_moved {
            tracing::trace!(x = m.x, y = m.y, modifiers = ?m.modifiers, is_virtual = ?m.is_virtual, "overlay MouseMovedReq");
            Vec::new()
        } else if let Some(m) = req.mouse_wheel_moved {
            tracing::debug!(x = m.scroll_x, y = m.scroll_y, "overlay MouseWheelMovedReq");
            Vec::new()
        } else if req.close_ui.is_some() {
            self.close("CloseUiReq")
        } else if req.buffer_ready.is_some() {
            self.buffer_ready()
        } else if let Some(f) = req.update_fps {
            tracing::trace!(fps = f.fps, "overlay UpdateFpsReq");
            Vec::new()
        } else if let Some(f) = req.focus_event {
            tracing::info!(focus = ?f.focus, "overlay FocusEventReq");
            Vec::new()
        } else {
            tracing::warn!(req_field = ?req_field(raw), len = raw.len(), "unhandled overlay request");
            Vec::new()
        }
    }

    fn frame(&mut self, raw: &[u8]) -> Vec<Out> {
        match Upstream::decode(raw) {
            Ok(Upstream { req: Some(req) }) => self.request(req, raw),
            Ok(Upstream { req: None }) | Err(_) => {
                tracing::warn!(len = raw.len(), "undecodable overlay frame");
                Vec::new()
            }
        }
    }
}

/// The `Req` field number inside `Upstream {1: Req {n: …}}`, for logging requests we don't declare.
fn req_field(raw: &[u8]) -> Option<u64> {
    fn varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = *buf.get(*pos)?;
            *pos += 1;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }
    let mut pos = 0;
    (varint(raw, &mut pos)? == (1 << 3 | 2)).then_some(())?;
    varint(raw, &mut pos)?; // Req's length
    Some(varint(raw, &mut pos)? >> 3)
}

/// How many decoded-but-unhandled frames may queue (mouse moves arrive in bursts).
const FRAME_QUEUE: usize = 256;

/// `uplay_overlay_ipc_pipe_`: one `overlay64.dll` connection. See the module docs.
pub async fn handle_overlay<S>(stream: S, state: Arc<AppState>) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut r, mut w) = tokio::io::split(stream);
    let (id, mut commands) = state.overlays().register();
    let _registered = RegistrationGuard { state: state.clone(), id };
    tracing::info!(conn = id, "overlay64.dll connected");

    // Frames are read on their own task: `read_frame` isn't cancel safe, a channel receive is.
    let (frames_tx, mut frames) = mpsc::channel::<io::Result<Vec<u8>>>(FRAME_QUEUE);
    let reader = tokio::spawn(async move {
        loop {
            let f = read_frame(&mut r).await.transpose();
            let end = !matches!(f, Some(Ok(_)));
            if let Some(f) = f {
                if frames_tx.send(f).await.is_err() {
                    break;
                }
            }
            if end {
                break;
            }
        }
    });

    let mut session = Session::new(state.product_id());
    // The pid this connection is registered as started with.
    let mut announced: Option<u32> = None;
    let result = async {
        loop {
            let outs = tokio::select! {
                f = frames.recv() => match f {
                    None => break,
                    Some(Err(e)) => return Err(e),
                    Some(Ok(raw)) => {
                        let outs = session.frame(&raw);
                        if session.surface.is_some() && announced != Some(session.pid) {
                            state.overlays().set_started(id, session.pid);
                            announced = Some(session.pid);
                        }
                        outs
                    }
                },
                Some(cmd) = commands.recv() => match cmd {
                    OverlayCommand::Open => session.open("OverlayShowReq on uplay_ipc"),
                },
            };
            for o in outs {
                match o {
                    Out::Send(d) => write_frame(&mut w, &d.encode_to_vec()).await?,
                    Out::SetOverlayOpen(open) => {
                        state.set_overlay_open(open);
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    reader.abort();
    if session.open {
        tracing::warn!("overlay64.dll disconnected with the overlay open; telling the game it is hidden");
        state.set_overlay_open(false);
    }
    tracing::info!(conn = id, "overlay64.dll disconnected");
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(p: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * width as usize + x as usize) * 4;
        p[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn colours_are_premultiplied_bgra() {
        assert_eq!(PANEL_BGRA, [22, 17, 15, 217]);
        assert_eq!(BORDER_BGRA, [0x3F, 0xD2, 0xFF, 0xFF]);
        assert_eq!(SWATCHES, [[0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255]]);
        // Premultiplied: no channel exceeds alpha.
        assert!(PANEL_BGRA[..3].iter().all(|&c| c <= PANEL_BGRA[3]));
        assert_eq!(premultiply(255, 255, 255, 128), [128, 128, 128, 128]);
        assert_eq!(premultiply(200, 100, 50, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn test_card_layout() {
        let (w, h) = (1280u32, 720u32);
        let mut p = vec![0xAAu8; (w * h * 4) as usize];
        draw_test_card(&mut p, w, h);
        let card = card_rect(w, h);
        assert_eq!(card, Rect { x: 380, y: 230, w: 520, h: 260 });
        // Outside the card: fully transparent.
        assert_eq!(px(&p, w, 0, 0), [0; 4]);
        assert_eq!(px(&p, w, card.x - 1, card.y + 10), [0; 4]);
        assert_eq!(px(&p, w, card.x + card.w, card.y + card.h - 1), [0; 4]);
        // The 2 px border on every side.
        for (x, y) in [(card.x, card.y), (card.x + 1, card.y + 1), (card.x + card.w - 1, card.y + 100), (card.x + 200, card.y + card.h - 2)] {
            assert_eq!(px(&p, w, x, y), BORDER_BGRA, "border at {x},{y}");
        }
        // Panel just inside the border and in the centre.
        assert_eq!(px(&p, w, card.x + 2, card.y + 2), PANEL_BGRA);
        assert_eq!(px(&p, w, w / 2, h / 2), PANEL_BGRA);
        // Red, green, blue left to right, 40×40, 24 px in from the card's corner.
        for (i, c) in SWATCHES.iter().enumerate() {
            let s = swatch_rect(card, i as u32);
            assert_eq!(px(&p, w, s.x, s.y), *c);
            assert_eq!(px(&p, w, s.x + 39, s.y + 39), *c);
            assert_eq!(px(&p, w, s.x + 40, s.y), PANEL_BGRA, "gap after swatch {i}");
        }
        assert_eq!(swatch_rect(card, 0), Rect { x: 404, y: 254, w: 40, h: 40 });
        assert_eq!(px(&p, w, 404, 254), [0, 0, 255, 255], "red is B=0 G=0 R=255");
        assert_eq!(px(&p, w, 460, 254), [0, 255, 0, 255]);
        assert_eq!(px(&p, w, 516, 254), [255, 0, 0, 255], "blue is B=255");
    }

    #[test]
    fn test_card_fits_tiny_frames() {
        for (w, h) in [(1, 1), (3, 2), (100, 50), (520, 260), (521, 30)] {
            let mut p = vec![0u8; (w * h * 4) as usize];
            draw_test_card(&mut p, w, h);
            assert_eq!(px(&p, w, 0, 0), BORDER_BGRA, "{w}x{h}");
        }
    }

    #[test]
    fn surface_is_zeroed_shared_and_freed() {
        let pid = std::process::id();
        let mut a = allocate_surface(pid, 64, 32).unwrap();
        assert!(a.name().starts_with(&format!("daisy_overlay_view_{pid}_")));
        assert!(a.mutex_name().starts_with(&format!("daisy_overlay_mutex_{pid}_")));
        assert!(a.snapshot().iter().all(|&b| b == 0), "starts transparent");

        // What the DLL does: open both by name and see our pixels.
        let mut b = SharedSurface::open(a.name(), a.mutex_name(), 64, 32).unwrap();
        a.with_lock(|p| draw_test_card(p, 64, 32));
        assert_eq!(b.snapshot(), a.snapshot());
        // Names can't be reused while alive.
        let dup = SharedSurface::create(a.name(), "daisy_overlay_unused_mutex", 64, 32).err().unwrap();
        assert_eq!(dup.kind(), io::ErrorKind::AlreadyExists);

        let (name, mutex) = (a.name().to_owned(), a.mutex_name().to_owned());
        drop(a);
        drop(b);
        assert!(SharedSurface::open(&name, &mutex, 64, 32).is_err(), "gone once every handle is closed");
    }

    #[test]
    fn bad_sizes_are_rejected() {
        assert_eq!(surface_len(0, 1080), None);
        assert_eq!(surface_len(1920, 0), None);
        assert_eq!(surface_len(u32::MAX, u32::MAX), None);
        assert_eq!(surface_len(1920, 1080), Some(1920 * 1080 * 4));
        assert!(SharedSurface::create("daisy_overlay_bad", "daisy_overlay_bad_m", 0, 0).is_err());
    }

    fn sends(outs: &[Out]) -> Vec<&Downstream> {
        outs.iter().filter_map(|o| if let Out::Send(d) = o { Some(d) } else { None }).collect()
    }

    fn version(o: &Out) -> Option<u32> {
        match o {
            Out::Send(d) => d.rsp.as_ref()?.view_updated.as_ref().map(|v| v.version),
            _ => None,
        }
    }

    fn started() -> Session {
        let mut s = Session::new(1843);
        s.shift_held = || false;
        let out = s.start(StartReq { width: 32, height: 16, pid: std::process::id() });
        assert_eq!(out.len(), 2);
        s
    }

    fn key(message: i32, w_param: i32) -> Win32KeyMessageReq {
        Win32KeyMessageReq { message, w_param, l_param: 1 }
    }

    #[test]
    fn redraws_wait_for_buffer_ready_and_coalesce() {
        let mut s = started();
        let out = s.open("test");
        assert_eq!(version(&out[0]), Some(1));
        // Closed and reopened before the DLL acknowledged: no ViewUpdatedRsp yet.
        let out = s.close("test");
        assert!(out.iter().all(|o| version(o).is_none()), "{out:?}");
        let out = s.open("test");
        assert!(out.iter().all(|o| version(o).is_none()), "{out:?}");
        // One BufferReadyReq: exactly one update, carrying the latest pixels.
        let out = s.buffer_ready();
        assert_eq!(out.iter().filter_map(version).collect::<Vec<_>>(), vec![2]);
        assert!(s.buffer_ready().is_empty(), "nothing pending");
    }

    #[test]
    fn shift_f2_toggles_and_esc_closes() {
        let mut s = started();
        // F2 alone does nothing.
        assert!(s.key(key(WM_KEYDOWN, VK_F2)).is_empty());
        assert!(s.key(key(WM_KEYDOWN, VK_LSHIFT)).is_empty());
        let out = s.key(key(WM_KEYDOWN, VK_F2));
        assert!(out.contains(&Out::SetOverlayOpen(true)), "{out:?}");
        // Auto-repeat of the same press doesn't toggle back.
        assert!(s.key(Win32KeyMessageReq { message: WM_KEYDOWN, w_param: VK_F2, l_param: KEY_WAS_DOWN | 1 }).is_empty());
        s.buffer_ready();
        let out = s.key(key(WM_KEYDOWN, VK_F2));
        assert!(out.contains(&Out::SetOverlayOpen(false)), "Shift+F2 closes: {out:?}");
        s.buffer_ready();
        assert!(s.key(key(WM_KEYUP, VK_LSHIFT)).is_empty());
        assert!(s.key(key(WM_KEYDOWN, VK_F2)).is_empty(), "shift released");
        // Esc only closes.
        assert!(s.key(key(WM_KEYDOWN, VK_ESCAPE)).is_empty());
        s.open("test");
        let out = s.key(key(WM_KEYDOWN, VK_ESCAPE));
        assert_eq!(sends(&out)[0], &Downstream::ui_closed(true));
    }

    #[test]
    fn right_click_and_close_ui_close() {
        let mut s = started();
        s.open("test");
        assert!(s.mouse_pressed(0).is_empty(), "left click keeps it open");
        assert!(s.mouse_pressed(RIGHT_BUTTON).contains(&Out::SetOverlayOpen(false)));
        s.buffer_ready();
        s.open("test");
        let out = s.request(Req { close_ui: Some(CloseUiReq {}), ..Default::default() }, &[]);
        assert!(out.contains(&Out::SetOverlayOpen(false)));
    }

    #[test]
    fn open_needs_a_surface() {
        let mut s = Session::new(1843);
        assert!(s.open("test").is_empty());
        assert!(!s.open);
    }

    #[test]
    fn resize_reallocates_and_repaints_when_open() {
        let mut s = started();
        let first = s.surface.as_ref().unwrap().name().to_owned();
        s.open("test"); // update 1 outstanding
        let out = s.resize(ResizeReq { width: 48, height: 24 });
        let rsp = sends(&out)[0].rsp.as_ref().unwrap().resize.as_ref().unwrap().success.clone().unwrap();
        assert_ne!(rsp.shared_memory_name, first);
        assert_eq!(out.iter().filter_map(version).collect::<Vec<_>>(), vec![2], "the new surface is announced at once");
        let mut dll = SharedSurface::open(&rsp.shared_memory_name, &rsp.shared_memory_mutex_name, 48, 24).unwrap();
        let mut want = vec![0u8; 48 * 24 * 4];
        draw_test_card(&mut want, 48, 24);
        assert_eq!(dll.snapshot(), want);
        assert_eq!(s.resize(ResizeReq { width: 0, height: 24 }), vec![Out::Send(Downstream::resize_failure())]);
    }

    #[test]
    fn req_field_names_unknown_requests() {
        // Upstream {1: Req {12: {}}} (GetConfigurationReq)
        assert_eq!(req_field(&[0x0a, 0x02, 0x62, 0x00]), Some(12));
        // Upstream {1: Req {21: {1: 60}}}
        assert_eq!(req_field(&[0x0a, 0x05, 0xaa, 0x01, 0x02, 0x08, 0x3c]), Some(21));
        assert_eq!(req_field(&[0x12, 0x00]), None);
    }
}
