//! `uplay_overlay_ipc_pipe_`: drawing `daisy-app` inside the game through Ubisoft's own signed `overlay64.dll`, which
//! the game's Ubisoft SDK (`uplay_r2*.dll`) loads. Nothing of ours is injected; the DLL composites a shared-memory
//! surface over the game's frames, exclusive fullscreen included.
//!
//! **The DLL** connects once, just before the game's `InitReq` on `uplay_ipc`, and never retries, so the pipe must
//! already be up then (`listen` binds it when the session starts, on the game's first connection). Once the game's
//! renderer is up it sends `StartReq {width, height, pid}`. We answer with the names of a fresh `width * height * 4`
//! BGRA (premultiplied alpha) surface and its named mutex ([`SharedSurface`]); a `ResizeReq` moves to a new surface.
//! Each `ViewUpdatedRsp {dirty rectangles, version}` tells it to copy new pixels; it answers `BufferReadyReq` once it
//! has, and only then may the next update go out (updates in between are merged). `UiOpenedPush` / `UiClosedPush` make
//! it hand the game's keyboard and mouse to us (`Win32KeyMessageReq`, `Mouse*Req`, IME) and give them back.
//!
//! **The bridge to `daisy-app`** (control pipe, `daisy_ipc`): the app is told each surface
//! ([`DaemonEvent::OverlaySurfaceUpdated`] / [`DaemonEvent::OverlaySurfaceClosed`], and in snapshots), writes its
//! pixels straight into the mapping, and says so with `UiCommand::OverlayFrameReady`; we send `ViewUpdatedRsp` and
//! report [`DaemonEvent::OverlayFrameConsumed`] when the game has copied everything. Pixels never cross a pipe.
//! `UiCommand::SetOverlayOpen` (the same command as for a windowed overlay) opens and closes it in game; while open,
//! input goes to the app as [`DaemonEvent::OverlayInput`]. The daemon closes it itself on the DLL's `CloseUiReq`, when
//! the game loses focus, when the DLL goes away, and when the last app client leaves (then also wiping the pixels, so
//! nothing stale stays over the game).
//!
//! Every connection, its reader task and its surface belong to the connection's task: aborting it (session teardown)
//! closes the pipe, unmaps the view and closes both handles. Logs carry sizes, names we made up and counts, never key
//! codes or text.
//!
//! Wire types: [`crate::overlay_proto`]. Framing: `u32` big-endian length + protobuf, like every other pipe.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use daisy_ipc::{DaemonEvent, OverlayImeAction, OverlayInput, OverlayRect, OverlaySurfaceInfo};
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::auth::game_app_id;
use crate::framing::{read_frame, write_frame};
use crate::handler::AppState;
use crate::overlay_proto::*;

// ───────────────────────────── shared-memory surface ─────────────────────────────

/// Largest surface we allocate (an 8K frame is ~132 MB).
pub const MAX_SURFACE_BYTES: usize = 256 * 1024 * 1024;

/// How long the daemon waits for the surface mutex before wiping the pixels anyway (it only touches them to clear).
const LOCK_TIMEOUT_MS: u32 = 100;

/// A named, pagefile-backed BGRA surface (`CreateFileMappingW(INVALID_HANDLE_VALUE, …)` + `MapViewOfFile`) and its
/// named mutex. Names carry no `Local\`/`Global\` prefix, like the real launcher's, so they live in the session's
/// namespace. Unmapped and closed on drop; the DLL's and the app's own handles keep the objects alive until they let
/// go too.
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

    /// Open an existing surface by name, as `overlay64.dll` and `daisy-app` do (used by tests).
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
    /// thread, so it must be released on the thread that took it (no `.await` in between). If another holder keeps it
    /// for more than [`LOCK_TIMEOUT_MS`], `f` runs anyway (a torn frame beats a stuck daemon).
    pub fn with_lock<R>(&mut self, f: impl FnOnce(&mut [u8]) -> R) -> R {
        use windows_sys::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{ReleaseMutex, WaitForSingleObject};
        // SAFETY: `self.mutex` is a live mutex handle for as long as `self` exists.
        let wait = unsafe { WaitForSingleObject(self.mutex, LOCK_TIMEOUT_MS) };
        let owned = wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED;
        if !owned {
            tracing::warn!(mutex = %self.mutex_name, wait, "overlay surface mutex not acquired; writing anyway");
        }
        // SAFETY: `view` maps exactly `len` bytes and lives until Drop; `&mut self` makes this the only reference
        // in this process (other processes only ever write under the mutex).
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

/// Distinguishes surfaces across connections and resizes within this daemon (the `generation` daisy-app sees).
static SURFACE_SEQ: AtomicU64 = AtomicU64::new(1);

/// A new surface named `daisy_overlay_view_<pid>_<seq>` / `daisy_overlay_mutex_<pid>_<seq>`, and its `seq`; a name
/// left over from an earlier daemon (whose objects the game still holds) is skipped.
fn allocate_surface(pid: u32, width: u32, height: u32) -> io::Result<(SharedSurface, u64)> {
    let mut last = None;
    for _ in 0..8 {
        let seq = SURFACE_SEQ.fetch_add(1, Ordering::Relaxed);
        let (name, mutex) = (format!("daisy_overlay_view_{pid}_{seq}"), format!("daisy_overlay_mutex_{pid}_{seq}"));
        match SharedSurface::create(&name, &mutex, width, height) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            r => return r.map(|s| (s, seq)),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
}

// ───────────────────────────── connections, as the rest of the daemon sees them ─────────────────────────────

/// What the rest of the daemon asks of an overlay connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OverlayCommand {
    /// The overlay was shown or hidden ([`AppState::set_overlay_open`]).
    Ui { open: bool },
    /// daisy-app drew into surface `generation`.
    FrameReady { generation: u64, dirty: Vec<OverlayRect> },
    /// Show Win32 cursor `IDC_*` id.
    Cursor(u32),
    Ime(OverlayImeAction),
    /// No overlay UI is left: wipe the pixels, so nothing stale stays over the game.
    Clear,
}

/// Open `uplay_overlay_ipc_pipe_` connections (one per game process with `overlay64.dll`).
#[derive(Default)]
pub struct OverlayRegistry {
    conns: Mutex<HashMap<u64, OverlayConn>>,
    next_id: AtomicU64,
}

struct OverlayConn {
    commands: mpsc::UnboundedSender<OverlayCommand>,
    /// Its current surface; `None` until `StartReq`.
    surface: Option<OverlaySurfaceInfo>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl OverlayRegistry {
    fn register(&self) -> (u64, mpsc::UnboundedReceiver<OverlayCommand>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (commands, rx) = mpsc::unbounded_channel();
        lock(&self.conns).insert(id, OverlayConn { commands, surface: None });
        (id, rx)
    }

    fn set_surface(&self, id: u64, surface: OverlaySurfaceInfo) {
        if let Some(c) = lock(&self.conns).get_mut(&id) {
            c.surface = Some(surface);
        }
    }

    fn unregister(&self, id: u64) {
        lock(&self.conns).remove(&id);
    }

    /// Every current surface, by game pid.
    pub fn surfaces(&self) -> Vec<OverlaySurfaceInfo> {
        let mut v: Vec<_> = lock(&self.conns).values().filter_map(|c| c.surface.clone()).collect();
        v.sort_by_key(|s| (s.game_pid, s.generation));
        v
    }

    /// Connections that have a surface (answered `StartReq`).
    pub fn started(&self) -> usize {
        lock(&self.conns).values().filter(|c| c.surface.is_some()).count()
    }

    /// Send `cmd` to every connection, started or not (one that starts later must still know whether the overlay is
    /// open). Returns how many took it.
    pub(crate) fn broadcast(&self, cmd: OverlayCommand) -> usize {
        lock(&self.conns).values().filter(|c| c.commands.send(cmd.clone()).is_ok()).count()
    }

    /// Send `cmd` to the connection whose surface belongs to `game_pid`; whether there was one.
    pub(crate) fn send_to(&self, game_pid: u32, cmd: OverlayCommand) -> bool {
        lock(&self.conns)
            .values()
            .find(|c| c.surface.as_ref().is_some_and(|s| s.game_pid == game_pid))
            .is_some_and(|c| c.commands.send(cmd).is_ok())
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

/// What a connection should do next, in order.
// A handful live at a time, briefly: boxing the messages would buy nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq)]
enum Out {
    Send(Downstream),
    Emit(DaemonEvent),
    /// Record the connection's (new) surface in the registry.
    Surface(OverlaySurfaceInfo),
    /// [`AppState::set_overlay_open`]`(false)`, which comes back as [`OverlayCommand::Ui`] (and so `UiClosedPush`).
    Close(&'static str),
}

/// Dirty rectangles kept separately before they are merged into their bounding box.
const MAX_DIRTY: usize = 8;

/// Mouse moves go to daisy-app at most this often (the DLL may report every raw move); the last one always does.
pub const MOVE_INTERVAL: Duration = Duration::from_millis(4);

struct Session {
    product_id: u32,
    pid: u32,
    surface: Option<SharedSurface>,
    generation: u64,
    /// The overlay is open, as last heard from [`OverlayCommand::Ui`] (the DLL is told once it has a surface).
    open: bool,
    /// Last `ViewUpdatedRsp.version` sent.
    version: u32,
    /// No `ViewUpdatedRsp` is awaiting its `BufferReadyReq`.
    buffer_ready: bool,
    /// Changed areas not announced yet (the DLL is still copying the previous update).
    pending: Vec<Rectangle>,
    last_move_sent: Option<Instant>,
    /// A mouse move held back by [`MOVE_INTERVAL`].
    pending_move: Option<(i32, i32)>,
}

impl Session {
    fn new(product_id: u32, open: bool) -> Self {
        Self {
            product_id,
            pid: 0,
            surface: None,
            generation: 0,
            open,
            version: 0,
            buffer_ready: true,
            pending: Vec::new(),
            last_move_sent: None,
            pending_move: None,
        }
    }

    fn full(&self) -> Option<Rectangle> {
        self.surface.as_ref().map(|s| Rectangle::full(s.width(), s.height()))
    }

    fn info(&self) -> Option<OverlaySurfaceInfo> {
        let s = self.surface.as_ref()?;
        Some(OverlaySurfaceInfo {
            game_pid: self.pid,
            generation: self.generation,
            width: s.width(),
            height: s.height(),
            mapping_name: s.name().to_owned(),
            mutex_name: s.mutex_name().to_owned(),
        })
    }

    /// Announce the pending dirty areas, unless the DLL is still copying the previous update (then they go out on its
    /// `BufferReadyReq`).
    fn flush(&mut self) -> Option<Out> {
        if self.pending.is_empty() || !self.buffer_ready || self.surface.is_none() {
            return None;
        }
        self.buffer_ready = false;
        self.version = self.version.wrapping_add(1);
        let dirty = std::mem::take(&mut self.pending);
        tracing::trace!(version = self.version, rects = dirty.len(), "ViewUpdatedRsp");
        Some(Out::Send(Downstream::view_updated(dirty, self.version)))
    }

    fn mark_dirty(&mut self, rects: impl IntoIterator<Item = Rectangle>) {
        self.pending.extend(rects);
        if self.pending.len() > MAX_DIRTY {
            let b = bounding_box(&self.pending);
            self.pending = vec![b];
        }
    }

    /// A new surface (start or resize): announced to the registry and daisy-app; anything outstanding on the old one
    /// is moot (the DLL never acknowledges it against the new one).
    fn adopt(&mut self, surface: SharedSurface, seq: u64) -> Vec<Out> {
        self.surface = Some(surface);
        self.generation = seq;
        self.buffer_ready = true;
        self.pending.clear();
        let info = self.info().expect("just set");
        tracing::info!(pid = self.pid, generation = seq, width = info.width, height = info.height, "overlay surface ready");
        vec![Out::Surface(info.clone()), Out::Emit(DaemonEvent::OverlaySurfaceUpdated { surface: info })]
    }

    fn start(&mut self, req: StartReq, app_id: Option<String>, space_id: Option<String>) -> Vec<Out> {
        tracing::info!(width = req.width, height = req.height, pid = req.pid, "overlay StartReq");
        let (surface, seq) = match allocate_surface(req.pid, req.width, req.height) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, width = req.width, height = req.height, "cannot create the overlay surface; StartFailureRsp");
                return vec![Out::Send(Downstream::start_failure())];
            }
        };
        let rsp = StartSuccessRsp {
            shared_memory_name: surface.name().to_owned(),
            shared_memory_mutex_name: surface.mutex_name().to_owned(),
            product_id: self.product_id,
            ubiservices_application_id: app_id,
            ubiservices_space_id: space_id,
            virtual_controls_enabled: Some(false),
        };
        self.pid = req.pid;
        let mut out = vec![Out::Send(Downstream::start_success(rsp)), Out::Send(Downstream::cursor_change(CURSOR_ARROW))];
        out.extend(self.adopt(surface, seq));
        if self.open {
            // Opened before the game's renderer was up: it takes the input over now.
            out.push(Out::Send(Downstream::ui_opened(true)));
        }
        out
    }

    fn resize(&mut self, req: ResizeReq) -> Vec<Out> {
        tracing::info!(width = req.width, height = req.height, "overlay ResizeReq");
        if self.surface.is_none() {
            tracing::warn!("ResizeReq before StartReq; ResizeFailureRsp");
            return vec![Out::Send(Downstream::resize_failure())];
        }
        let (surface, seq) = match allocate_surface(self.pid, req.width, req.height) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "cannot resize the overlay surface; ResizeFailureRsp");
                return vec![Out::Send(Downstream::resize_failure())];
            }
        };
        let rsp = Downstream::resize_success(surface.name().to_owned(), surface.mutex_name().to_owned());
        let mut out = vec![Out::Send(rsp)];
        out.extend(self.adopt(surface, seq));
        out
    }

    fn ui(&mut self, open: bool) -> Vec<Out> {
        if self.open == open {
            return Vec::new();
        }
        self.open = open;
        if open {
            self.last_move_sent = None;
        } else {
            self.pending_move = None;
        }
        if self.surface.is_none() {
            return Vec::new();
        }
        tracing::info!(open, pid = self.pid, "in-game overlay {}", if open { "opened" } else { "closed" });
        vec![Out::Send(if open { Downstream::ui_opened(true) } else { Downstream::ui_closed(true) })]
    }

    fn frame_ready(&mut self, generation: u64, dirty: &[OverlayRect]) -> Vec<Out> {
        let Some(full) = self.full() else {
            tracing::debug!(generation, "OverlayFrameReady with no surface; ignored");
            return Vec::new();
        };
        if generation != self.generation {
            tracing::debug!(generation, current = self.generation, "OverlayFrameReady for a replaced surface; ignored");
            return Vec::new();
        }
        if dirty.is_empty() {
            self.mark_dirty([full]);
        } else {
            let clipped: Vec<_> = dirty.iter().filter_map(|r| clip(r, full)).collect();
            if clipped.is_empty() {
                return Vec::new();
            }
            self.mark_dirty(clipped);
        }
        self.flush().into_iter().collect()
    }

    fn buffer_ready(&mut self) -> Vec<Out> {
        self.buffer_ready = true;
        if let Some(o) = self.flush() {
            return vec![o];
        }
        if self.surface.is_none() {
            return Vec::new();
        }
        vec![Out::Emit(DaemonEvent::OverlayFrameConsumed { game_pid: self.pid, generation: self.generation })]
    }

    /// Wipe the pixels (no UI is left to draw them) and announce it.
    fn clear(&mut self) -> Vec<Out> {
        let Some(full) = self.full() else { return Vec::new() };
        if let Some(s) = self.surface.as_mut() {
            s.with_lock(|p| p.fill(0));
        }
        tracing::info!(pid = self.pid, "overlay surface cleared");
        self.mark_dirty([full]);
        self.flush().into_iter().collect()
    }

    fn input(&mut self, input: OverlayInput, now: Instant) -> Vec<Out> {
        if !self.open {
            return Vec::new();
        }
        let mut out = self.flush_move(now);
        out.push(Out::Emit(DaemonEvent::OverlayInput { game_pid: self.pid, input }));
        out
    }

    fn mouse_moved(&mut self, x: i32, y: i32, now: Instant) -> Vec<Out> {
        if !self.open {
            return Vec::new();
        }
        if self.last_move_sent.is_some_and(|t| now.duration_since(t) < MOVE_INTERVAL) {
            self.pending_move = Some((x, y));
            return Vec::new();
        }
        self.pending_move = None;
        self.last_move_sent = Some(now);
        vec![Out::Emit(DaemonEvent::OverlayInput { game_pid: self.pid, input: OverlayInput::MouseMove { x, y } })]
    }

    /// The held-back mouse move, if any (before any other input, and when its interval is over).
    fn flush_move(&mut self, now: Instant) -> Vec<Out> {
        match self.pending_move.take() {
            Some((x, y)) => {
                self.last_move_sent = Some(now);
                vec![Out::Emit(DaemonEvent::OverlayInput { game_pid: self.pid, input: OverlayInput::MouseMove { x, y } })]
            }
            None => Vec::new(),
        }
    }

    /// When the held-back mouse move is due.
    fn move_deadline(&self) -> Option<Instant> {
        self.pending_move.and(self.last_move_sent).map(|t| t + MOVE_INTERVAL)
    }

    fn command(&mut self, cmd: OverlayCommand) -> Vec<Out> {
        match cmd {
            OverlayCommand::Ui { open } => self.ui(open),
            OverlayCommand::FrameReady { generation, dirty } => self.frame_ready(generation, &dirty),
            OverlayCommand::Cursor(id) if self.surface.is_some() => vec![Out::Send(Downstream::cursor_change(id))],
            OverlayCommand::Ime(OverlayImeAction::ClearComposition) if self.surface.is_some() => {
                vec![Out::Send(Downstream::ime_clear_composition())]
            }
            OverlayCommand::Ime(OverlayImeAction::SelectCandidate { index }) if self.surface.is_some() => {
                vec![Out::Send(Downstream::ime_select_candidate(index))]
            }
            OverlayCommand::Cursor(_) | OverlayCommand::Ime(_) => Vec::new(),
            OverlayCommand::Clear => self.clear(),
        }
    }

    /// One request from the DLL. `ids`: the game's UbiServices application and space ids, asked for on `StartReq` only.
    fn request(&mut self, req: Req, raw: &[u8], now: Instant, ids: impl FnOnce() -> (Option<String>, Option<String>)) -> Vec<Out> {
        if let Some(r) = req.start {
            let (app, space) = ids();
            self.start(r, app, space)
        } else if let Some(r) = req.resize {
            self.resize(r)
        } else if req.buffer_ready.is_some() {
            self.buffer_ready()
        } else if let Some(m) = req.mouse_moved {
            self.mouse_moved(m.x, m.y, now)
        } else if let Some(k) = req.win32_key_message {
            // Raw lParam bits (bit 31 set on key-up) are kept as they are.
            self.input(OverlayInput::Key { message: k.message as u32, w_param: k.w_param as u32, l_param: k.l_param as u32 }, now)
        } else if let Some(m) = req.mouse_button_pressed {
            self.input(OverlayInput::MouseDown { button: m.button }, now)
        } else if let Some(m) = req.mouse_button_released {
            self.input(OverlayInput::MouseUp { button: m.button }, now)
        } else if let Some(m) = req.mouse_double_click {
            self.input(OverlayInput::MouseDoubleClick { button: m.button }, now)
        } else if let Some(m) = req.mouse_wheel_moved {
            self.input(OverlayInput::Wheel { dx: m.scroll_x, dy: m.scroll_y }, now)
        } else if let Some(t) = req.ime_commit_text {
            self.input(OverlayInput::ImeCommit { text: t.text.unwrap_or_default() }, now)
        } else if let Some(c) = req.ime_set_composition {
            self.input(OverlayInput::ImeComposition { text: c.text.unwrap_or_default(), start: c.composition_start }, now)
        } else if req.ime_cancel_composition.is_some() {
            self.input(OverlayInput::ImeCancel, now)
        } else if let Some(c) = req.ime_update_candidates {
            self.input(OverlayInput::ImeCandidates { candidates: c.candidates, selected: c.selected_index }, now)
        } else if req.close_ui.is_some() {
            tracing::info!(open = self.open, "overlay CloseUiReq");
            if self.open { vec![Out::Close("the game closed it")] } else { Vec::new() }
        } else if let Some(f) = req.focus_event {
            tracing::debug!(focus = ?f.focus, open = self.open, "overlay FocusEventReq");
            if self.open && f.focus == Some(false) { vec![Out::Close("the game lost focus")] } else { Vec::new() }
        } else if req.refresh_ui.is_some() {
            tracing::info!("overlay RefreshUiReq; announcing the whole surface again");
            if let Some(full) = self.full() {
                self.mark_dirty([full]);
            }
            self.flush().into_iter().collect()
        } else if let Some(f) = req.update_fps {
            tracing::trace!(fps = f.fps, "overlay UpdateFpsReq");
            Vec::new()
        } else {
            tracing::debug!(req_field = ?req_field(raw), len = raw.len(), "overlay request not handled");
            Vec::new()
        }
    }
}

/// `r` clipped to `full` as a `Rectangle` (bottom-right exclusive); `None` if nothing is left.
fn clip(r: &OverlayRect, full: Rectangle) -> Option<Rectangle> {
    let x0 = r.x.min(full.bottom_right_pos_x);
    let y0 = r.y.min(full.bottom_right_pos_y);
    let x1 = r.x.saturating_add(r.width).min(full.bottom_right_pos_x);
    let y1 = r.y.saturating_add(r.height).min(full.bottom_right_pos_y);
    (x1 > x0 && y1 > y0).then_some(Rectangle { top_left_pos_x: x0, top_left_pos_y: y0, bottom_right_pos_x: x1, bottom_right_pos_y: y1 })
}

fn bounding_box(rects: &[Rectangle]) -> Rectangle {
    rects.iter().skip(1).fold(rects[0], |b, r| Rectangle {
        top_left_pos_x: b.top_left_pos_x.min(r.top_left_pos_x),
        top_left_pos_y: b.top_left_pos_y.min(r.top_left_pos_y),
        bottom_right_pos_x: b.bottom_right_pos_x.max(r.bottom_right_pos_x),
        bottom_right_pos_y: b.bottom_right_pos_y.max(r.bottom_right_pos_y),
    })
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

/// How many read-but-unhandled frames may queue (mouse moves arrive in bursts).
const FRAME_QUEUE: usize = 256;

/// `uplay_overlay_ipc_pipe_`: one `overlay64.dll` connection. See the module docs.
pub async fn handle_overlay<S>(stream: S, state: Arc<AppState>) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut r, mut w) = tokio::io::split(stream);
    // Registered before the overlay state is read, so no change can fall in between (a duplicate is harmless).
    let (id, mut commands) = state.overlays().register();
    let _registered = RegistrationGuard { state: state.clone(), id };
    tracing::info!(conn = id, "overlay64.dll connected");

    // Frames are read on their own task (`read_frame` isn't cancel safe, a channel receive is). It lives in a local
    // JoinSet, so it is aborted (and the pipe's read half dropped) whenever this future is, teardown included.
    let (frames_tx, mut frames) = mpsc::channel::<io::Result<Vec<u8>>>(FRAME_QUEUE);
    let mut reader = JoinSet::new();
    reader.spawn(async move {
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

    let mut session = Session::new(state.product_id(), state.overlay_open());
    let result = async {
        loop {
            let deadline = session.move_deadline();
            let outs = tokio::select! {
                f = frames.recv() => match f {
                    None => break,
                    Some(Err(e)) => return Err(e),
                    Some(Ok(raw)) => match Upstream::decode(raw.as_slice()) {
                        Ok(Upstream { req: Some(req) }) => session.request(req, &raw, Instant::now(), || {
                            let s = state.session();
                            let app = s.as_ref().and_then(|s| s.game_app_id.clone()).or_else(|| game_app_id(state.product_id()).map(str::to_owned));
                            (app, s.and_then(|s| s.game_space_id))
                        }),
                        Ok(Upstream { req: None }) | Err(_) => {
                            tracing::warn!(len = raw.len(), "undecodable overlay frame");
                            Vec::new()
                        }
                    },
                },
                Some(cmd) = commands.recv() => session.command(cmd),
                () = sleep_until(deadline), if deadline.is_some() => session.flush_move(Instant::now()),
            };
            for o in outs {
                match o {
                    Out::Send(d) => write_frame(&mut w, &d.encode_to_vec()).await?,
                    Out::Emit(e) => state.emit(e),
                    Out::Surface(s) => state.overlays().set_surface(id, s),
                    Out::Close(why) => {
                        tracing::info!(why, "closing the in-game overlay");
                        state.set_overlay_open(false);
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    reader.abort_all();
    if session.surface.is_some() {
        state.emit(DaemonEvent::OverlaySurfaceClosed { game_pid: session.pid, generation: session.generation });
        // Unregister first, so `started()` counts only the others.
        state.overlays().unregister(id);
        if state.overlay_open() && state.overlays().started() == 0 {
            tracing::warn!("overlay64.dll went away with the overlay open in game; closing it so the game keeps its cursor");
            state.set_overlay_open(false);
        }
    }
    tracing::info!(conn = id, "overlay64.dll disconnected");
    result
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d.into()).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sends(outs: &[Out]) -> Vec<&Downstream> {
        outs.iter().filter_map(|o| if let Out::Send(d) = o { Some(d) } else { None }).collect()
    }

    fn view_update(o: &Out) -> Option<(Vec<Rectangle>, u32)> {
        match o {
            Out::Send(d) => d.rsp.as_ref()?.view_updated.as_ref().map(|v| (v.dirty_rectangles.clone(), v.version)),
            _ => None,
        }
    }

    fn started(open: bool) -> Session {
        let mut s = Session::new(1843, open);
        let out = s.start(StartReq { width: 32, height: 16, pid: std::process::id() }, Some("app".into()), Some("space".into()));
        let rsp = sends(&out)[0].rsp.as_ref().unwrap().start.as_ref().unwrap().success.clone().unwrap();
        assert_eq!((rsp.product_id, rsp.ubiservices_application_id.as_deref(), rsp.ubiservices_space_id.as_deref()), (1843, Some("app"), Some("space")));
        assert_eq!(sends(&out)[1], &Downstream::cursor_change(CURSOR_ARROW));
        s
    }

    fn rect(x: u32, y: u32, width: u32, height: u32) -> OverlayRect {
        OverlayRect { x, y, width, height }
    }

    fn r(x0: u32, y0: u32, x1: u32, y1: u32) -> Rectangle {
        Rectangle { top_left_pos_x: x0, top_left_pos_y: y0, bottom_right_pos_x: x1, bottom_right_pos_y: y1 }
    }

    #[test]
    fn start_announces_the_surface_and_opens_if_already_open() {
        let s = started(false);
        assert!(s.surface.is_some());
        let mut s = Session::new(1843, true);
        let out = s.start(StartReq { width: 8, height: 8, pid: 9 }, None, None);
        let info = s.info().unwrap();
        assert!(info.mapping_name.starts_with("daisy_overlay_view_9_") && info.mutex_name.starts_with("daisy_overlay_mutex_9_"));
        assert!(out.contains(&Out::Surface(info.clone())));
        assert!(out.contains(&Out::Emit(DaemonEvent::OverlaySurfaceUpdated { surface: info })));
        assert_eq!(sends(&out).last(), Some(&&Downstream::ui_opened(true)), "opened before the renderer was up");
    }

    #[test]
    fn frames_wait_for_buffer_ready_merge_and_report_consumed() {
        let mut s = started(false);
        let generation = s.generation;
        let out = s.frame_ready(generation, &[]);
        assert_eq!(view_update(&out[0]), Some((vec![r(0, 0, 32, 16)], 1)));
        // Two more frames while the DLL is copying: nothing goes out yet.
        assert!(s.frame_ready(generation, &[rect(0, 0, 4, 4)]).is_empty());
        assert!(s.frame_ready(generation, &[rect(30, 14, 10, 10)]).is_empty(), "clipped to the surface");
        // BufferReadyReq: one update with both areas.
        let out = s.buffer_ready();
        assert_eq!(view_update(&out[0]), Some((vec![r(0, 0, 4, 4), r(30, 14, 32, 16)], 2)));
        // Nothing pending at the next one: daisy-app hears everything was copied.
        assert_eq!(s.buffer_ready(), vec![Out::Emit(DaemonEvent::OverlayFrameConsumed { game_pid: s.pid, generation })]);
    }

    #[test]
    fn stale_and_empty_frames_are_ignored_and_many_rects_merge() {
        let mut s = started(false);
        let g = s.generation;
        assert!(s.frame_ready(g + 1000, &[]).is_empty(), "another surface's frame");
        assert!(s.frame_ready(g, &[rect(40, 40, 5, 5)]).is_empty(), "entirely outside");
        s.frame_ready(g, &[]);
        let many: Vec<_> = (0..10).map(|i| rect(i, i, 1, 1)).collect();
        assert!(s.frame_ready(g, &many).is_empty());
        assert_eq!(view_update(&s.buffer_ready()[0]), Some((vec![r(0, 0, 10, 10)], 2)), "merged into the bounding box");
        let mut none = Session::new(1843, false);
        assert!(none.frame_ready(0, &[]).is_empty(), "no surface yet");
    }

    #[test]
    fn resize_moves_to_a_new_generation() {
        let mut s = started(false);
        let first = s.info().unwrap();
        s.frame_ready(first.generation, &[]); // outstanding on the old surface
        let out = s.resize(ResizeReq { width: 48, height: 24 });
        let rsp = sends(&out)[0].rsp.as_ref().unwrap().resize.as_ref().unwrap().success.clone().unwrap();
        let second = s.info().unwrap();
        assert_ne!(rsp.shared_memory_name, first.mapping_name);
        assert_eq!((second.width, second.height, &second.mapping_name), (48, 24, &rsp.shared_memory_name));
        assert!(second.generation > first.generation);
        assert!(out.contains(&Out::Emit(DaemonEvent::OverlaySurfaceUpdated { surface: second.clone() })));
        assert!(s.frame_ready(first.generation, &[]).is_empty(), "the old surface's frames are ignored");
        assert_eq!(view_update(&s.frame_ready(second.generation, &[])[0]), Some((vec![r(0, 0, 48, 24)], 2)), "not blocked by the old update");
        assert_eq!(s.resize(ResizeReq { width: 0, height: 24 }), vec![Out::Send(Downstream::resize_failure())]);
        assert_eq!(Session::new(1, false).resize(ResizeReq { width: 4, height: 4 }), vec![Out::Send(Downstream::resize_failure())]);
    }

    #[test]
    fn ui_state_is_pushed_once_and_gates_input() {
        let mut s = started(false);
        let key = Req { win32_key_message: Some(Win32KeyMessageReq { message: 0x100, w_param: 0x41, l_param: 1 }), ..Default::default() };
        let now = Instant::now();
        assert!(s.request(key.clone(), &[], now, || (None, None)).is_empty(), "closed: the game keeps its input");
        assert_eq!(s.command(OverlayCommand::Ui { open: true }), vec![Out::Send(Downstream::ui_opened(true))]);
        assert!(s.command(OverlayCommand::Ui { open: true }).is_empty(), "no repeat");
        let out = s.request(key, &[], now, || (None, None));
        assert_eq!(out, vec![Out::Emit(DaemonEvent::OverlayInput { game_pid: s.pid, input: OverlayInput::Key { message: 0x100, w_param: 0x41, l_param: 1 } })]);
        // Key-up lParam keeps bit 31.
        let up = Req { win32_key_message: Some(Win32KeyMessageReq { message: 0x101, w_param: 0x41, l_param: 0xC000_0001u32 as i32 }), ..Default::default() };
        assert!(matches!(&s.request(up, &[], now, || (None, None))[0], Out::Emit(DaemonEvent::OverlayInput { input: OverlayInput::Key { l_param: 0xC000_0001, .. }, .. })));
        let dbl = Req { mouse_double_click: Some(MouseDoubleClickReq { button: 0 }), ..Default::default() };
        assert!(matches!(&s.request(dbl, &[], now, || (None, None))[0], Out::Emit(DaemonEvent::OverlayInput { input: OverlayInput::MouseDoubleClick { button: 0 }, .. })));
        let ime = Req { ime_commit_text: Some(ImeCommitText { text: Some("日本".into()) }), ..Default::default() };
        assert!(matches!(&s.request(ime, &[], now, || (None, None))[0], Out::Emit(DaemonEvent::OverlayInput { input: OverlayInput::ImeCommit { .. }, .. })));
        assert_eq!(s.command(OverlayCommand::Ui { open: false }), vec![Out::Send(Downstream::ui_closed(true))]);
    }

    #[test]
    fn close_ui_and_focus_loss_close_only_when_open() {
        let mut s = started(false);
        let now = Instant::now();
        let close = Req { close_ui: Some(CloseUiReq {}), ..Default::default() };
        let blur = Req { focus_event: Some(FocusEventReq { focus: Some(false) }), ..Default::default() };
        assert!(s.request(close.clone(), &[], now, || (None, None)).is_empty());
        assert!(s.request(blur.clone(), &[], now, || (None, None)).is_empty());
        s.command(OverlayCommand::Ui { open: true });
        assert_eq!(s.request(close, &[], now, || (None, None)), vec![Out::Close("the game closed it")]);
        assert_eq!(s.request(blur, &[], now, || (None, None)), vec![Out::Close("the game lost focus")]);
        let focus = Req { focus_event: Some(FocusEventReq { focus: Some(true) }), ..Default::default() };
        assert!(s.request(focus, &[], now, || (None, None)).is_empty());
    }

    #[test]
    fn mouse_moves_are_thinned_but_the_last_one_arrives_first() {
        let mut s = started(true);
        let t0 = Instant::now();
        let moved = |x| Req { mouse_moved: Some(MouseMovedReq { x, y: 0, modifiers: None, is_virtual: None }), ..Default::default() };
        assert_eq!(s.request(moved(1), &[], t0, || (None, None)).len(), 1);
        assert!(s.request(moved(2), &[], t0 + Duration::from_millis(1), || (None, None)).is_empty());
        assert!(s.request(moved(3), &[], t0 + Duration::from_millis(2), || (None, None)).is_empty());
        assert_eq!(s.move_deadline(), Some(t0 + MOVE_INTERVAL));
        // A click flushes the held-back move first, so it lands where the cursor is.
        let click = Req { mouse_button_pressed: Some(MouseButtonPressedReq { button: 0 }), ..Default::default() };
        let out = s.request(click, &[], t0 + Duration::from_millis(3), || (None, None));
        assert!(matches!(&out[0], Out::Emit(DaemonEvent::OverlayInput { input: OverlayInput::MouseMove { x: 3, .. }, .. })), "{out:?}");
        assert!(matches!(&out[1], Out::Emit(DaemonEvent::OverlayInput { input: OverlayInput::MouseDown { button: 0 }, .. })));
        assert_eq!(s.move_deadline(), None);
        // A resting position is sent when its interval is over.
        s.request(moved(4), &[], t0 + Duration::from_millis(4), || (None, None));
        assert!(s.request(moved(5), &[], t0 + Duration::from_millis(5), || (None, None)).is_empty());
        assert!(matches!(&s.flush_move(t0 + Duration::from_millis(8))[0], Out::Emit(DaemonEvent::OverlayInput { input: OverlayInput::MouseMove { x: 5, .. }, .. })));
    }

    #[test]
    fn clear_wipes_and_announces_refresh_reannounces() {
        let mut s = started(false);
        let info = s.info().unwrap();
        let mut app = SharedSurface::open(&info.mapping_name, &info.mutex_name, info.width, info.height).unwrap();
        app.with_lock(|p| p.fill(0x7f));
        let out = s.command(OverlayCommand::Clear);
        assert_eq!(view_update(&out[0]), Some((vec![r(0, 0, 32, 16)], 1)));
        assert!(app.snapshot().iter().all(|&b| b == 0));
        s.buffer_ready();
        let refresh = Req { refresh_ui: Some(RefreshUiReq {}), ..Default::default() };
        assert_eq!(view_update(&s.request(refresh, &[], Instant::now(), || (None, None))[0]), Some((vec![r(0, 0, 32, 16)], 2)));
    }

    #[test]
    fn cursor_and_ime_need_a_surface() {
        let mut none = Session::new(1, false);
        assert!(none.command(OverlayCommand::Cursor(32649)).is_empty());
        let mut s = started(false);
        assert_eq!(s.command(OverlayCommand::Cursor(32649)), vec![Out::Send(Downstream::cursor_change(32649))]);
        assert_eq!(s.command(OverlayCommand::Ime(OverlayImeAction::SelectCandidate { index: 2 })), vec![Out::Send(Downstream::ime_select_candidate(2))]);
        assert_eq!(s.command(OverlayCommand::Ime(OverlayImeAction::ClearComposition)), vec![Out::Send(Downstream::ime_clear_composition())]);
    }

    #[test]
    fn surface_is_zeroed_shared_and_freed() {
        let pid = std::process::id();
        let (mut a, _) = allocate_surface(pid, 64, 32).unwrap();
        assert!(a.name().starts_with(&format!("daisy_overlay_view_{pid}_")));
        assert!(a.mutex_name().starts_with(&format!("daisy_overlay_mutex_{pid}_")));
        assert!(a.snapshot().iter().all(|&b| b == 0), "starts transparent");

        // What the DLL and daisy-app do: open both by name and share the pixels.
        let mut b = SharedSurface::open(a.name(), a.mutex_name(), 64, 32).unwrap();
        b.with_lock(|p| p[..4].copy_from_slice(&[1, 2, 3, 4]));
        assert_eq!(&a.snapshot()[..4], &[1, 2, 3, 4]);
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
        let mut s = Session::new(1843, false);
        assert_eq!(s.start(StartReq { width: 0, height: 1080, pid: 1 }, None, None), vec![Out::Send(Downstream::start_failure())]);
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
