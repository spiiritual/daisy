//! Drawing the overlay **inside** a game through its in-game overlay surface (Ubisoft's signed `overlay64.dll`,
//! which composites a shared-memory BGRA framebuffer over the game's frames, exclusive fullscreen included; see
//! [`OverlaySurfaceInfo`]). Nothing of ours runs in the game.
//!
//! While a game has a surface, the GPUI window stays shown but DWM-cloaked, off every monitor, not topmost, and
//! never activated: the game keeps the foreground (an exclusive-fullscreen game is never minimized). After each frame
//! GPUI draws, the view reads it back with `Window::render_to_image()` (premultiplied RGBA; `PrintWindow` loses the
//! alpha), and a [`Compositor`] swaps it to BGRA, writes the changed rectangle into the surface under its mutex and
//! returns the [`UiCommand::OverlayFrameReady`] to send. A [`Pacer`] keeps that to one frame per
//! [`DaemonEvent::OverlayFrameConsumed`](daisy_ipc::DaemonEvent::OverlayFrameConsumed).
//!
//! The game forwards the player's input while the overlay is open; an [`InputMapper`] turns it into window messages
//! posted to our own window (in order, through GPUI's message loop), and the [`subclass`] applies the modifier keys
//! at the moment each message is handled, filters the characters (see [`CharFilter`]) and reports GPUI's cursor.
//!
//! Without a surface (a game whose SDK has no overlay, or before it connects) the overlay keeps its topmost window.

use std::io;
use std::time::{Duration, Instant};

use daisy_ipc::{OverlayInput, OverlayRect, OverlaySurfaceInfo, UiCommand};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM};
use windows_sys::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, VirtualQuery, FILE_MAP_WRITE, MEMORY_BASIC_INFORMATION,
    MEMORY_MAPPED_VIEW_ADDRESS,
};
use windows_sys::Win32::System::Threading::{
    OpenMutexW, ReleaseMutex, WaitForSingleObject, MUTEX_MODIFY_STATE, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    WM_CHAR, WM_DEADCHAR, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSCHAR, WM_SYSDEADCHAR,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::win32::Hwnd;

// ───────────────────────────── pixels ─────────────────────────────

/// Copy a `w`×`h` RGBA image into a `sw`×`sh` BGRA frame: top-left aligned, clipped, the rest transparent.
/// (`render_to_image` is the window's client area, which is sized to the surface; this only matters for the frame or
/// two around a resize.)
pub fn rgba_into_bgra(rgba: &[u8], w: u32, h: u32, out: &mut Vec<u8>, sw: u32, sh: u32) {
    let (w, h, sw, sh) = (w as usize, h as usize, sw as usize, sh as usize);
    out.clear();
    out.resize(sw * sh * 4, 0);
    let (cw, ch) = (w.min(sw), h.min(sh));
    for y in 0..ch {
        let src = &rgba[y * w * 4..(y * w + cw) * 4];
        let dst = &mut out[y * sw * 4..(y * sw + cw) * 4];
        for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
            *d = [s[2], s[1], s[0], s[3]];
        }
    }
}

/// The smallest rectangle holding every pixel that differs between two `w`×`h` 4-byte-per-pixel frames.
pub fn dirty_rect(prev: &[u8], next: &[u8], w: u32, h: u32) -> Option<OverlayRect> {
    let stride = w as usize * 4;
    fn row_of(f: &[u8], y: usize, stride: usize) -> &[u8] {
        &f[y * stride..(y + 1) * stride]
    }
    let row = |f, y| row_of(f, y, stride);
    let rows = 0..h as usize;
    let top = rows.clone().find(|&y| row(prev, y) != row(next, y))?;
    let bottom = rows.rev().find(|&y| row(prev, y) != row(next, y)).unwrap_or(top);
    let (mut left, mut right) = (w as usize, 0usize);
    for y in top..=bottom {
        let (a, b) = (row(prev, y), row(next, y));
        if a == b {
            continue;
        }
        let px = |x: usize| a[x * 4..x * 4 + 4] != b[x * 4..x * 4 + 4];
        if let Some(l) = (0..left).find(|&x| px(x)) {
            left = l;
        }
        if let Some(r) = (right..w as usize).rev().find(|&x| px(x)) {
            right = right.max(r);
        }
    }
    Some(OverlayRect { x: left as u32, y: top as u32, width: (right + 1 - left) as u32, height: (bottom + 1 - top) as u32 })
}

/// Copy `rect` of a `w`-pixel-wide 4-byte-per-pixel frame from `src` into `dst` (same layout).
pub fn copy_rect(src: &[u8], dst: &mut [u8], w: u32, rect: OverlayRect) {
    let stride = w as usize * 4;
    let (x0, x1) = (rect.x as usize * 4, (rect.x + rect.width) as usize * 4);
    for y in rect.y as usize..(rect.y + rect.height) as usize {
        let r = y * stride;
        dst[r + x0..r + x1].copy_from_slice(&src[r + x0..r + x1]);
    }
}

// ───────────────────────────── the shared-memory surface ─────────────────────────────

/// How long to wait for the game to let go of the surface's mutex before skipping a frame.
const MUTEX_TIMEOUT_MS: u32 = 100;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A game's surface, opened for writing (see [`OverlaySurfaceInfo`] for the protocol).
pub struct SharedSurface {
    mapping: HANDLE,
    mutex: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}

impl SharedSurface {
    pub fn open(info: &OverlaySurfaceInfo) -> io::Result<Self> {
        let len = info.width as usize * info.height as usize * 4;
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty overlay surface"));
        }
        // SAFETY: plain handle opens; every handle and the view are released on each error path or in `Drop`.
        unsafe {
            let mapping = OpenFileMappingW(FILE_MAP_WRITE, 0, wide(&info.mapping_name).as_ptr());
            if mapping.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mutex = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE, 0, wide(&info.mutex_name).as_ptr());
            if mutex.is_null() {
                let e = io::Error::last_os_error();
                CloseHandle(mapping);
                return Err(e);
            }
            let view = MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, 0);
            let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            let queried = !view.Value.is_null()
                && VirtualQuery(view.Value, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) != 0;
            let surface = Self { mapping, mutex, view, len };
            if view.Value.is_null() || !queried {
                return Err(io::Error::last_os_error());
            }
            if mbi.RegionSize < len {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("overlay surface mapping is {} bytes, want {len}", mbi.RegionSize)));
            }
            Ok(surface)
        }
    }

    /// Hold the surface's mutex while `f` writes the pixels (`width * height * 4` bytes, BGRA, premultiplied).
    pub fn write<R>(&mut self, f: impl FnOnce(&mut [u8]) -> R) -> io::Result<R> {
        // SAFETY: the view is at least `len` bytes (checked in `open`) and stays mapped while `self` lives; the game
        // only touches it under the same mutex, held here until after `f`.
        unsafe {
            match WaitForSingleObject(self.mutex, MUTEX_TIMEOUT_MS) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => {}
                _ => return Err(io::Error::new(io::ErrorKind::TimedOut, "the game holds the overlay surface")),
            }
            let pixels = std::slice::from_raw_parts_mut(self.view.Value.cast::<u8>(), self.len);
            let r = f(pixels);
            ReleaseMutex(self.mutex);
            Ok(r)
        }
    }
}

impl Drop for SharedSurface {
    fn drop(&mut self) {
        // SAFETY: each was opened in `open` and is released exactly once.
        unsafe {
            if !self.view.Value.is_null() {
                UnmapViewOfFile(self.view);
            }
            CloseHandle(self.mutex);
            CloseHandle(self.mapping);
        }
    }
}

// ───────────────────────────── pacing ─────────────────────────────

/// One frame per `OverlayFrameConsumed`: the game copies the dirty pixels at its own frame rate, so there is no point
/// drawing faster. A frame that was asked for while one is in flight waits for the next `OverlayFrameConsumed` (or for
/// [`Pacer::STALL`], should that event be lost).
#[derive(Debug, Default)]
pub struct Pacer {
    in_flight_since: Option<Instant>,
    pending: bool,
}

impl Pacer {
    pub const STALL: Duration = Duration::from_millis(500);

    pub fn can_send(&self, now: Instant) -> bool {
        self.in_flight_since.is_none_or(|t| now.duration_since(t) >= Self::STALL)
    }
    pub fn sent(&mut self, now: Instant) {
        self.in_flight_since = Some(now);
        self.pending = false;
    }
    /// A newer frame exists but has to wait.
    pub fn defer(&mut self) {
        self.pending = true;
    }
    /// The game caught up. Whether a deferred frame should go out now.
    pub fn consumed(&mut self) -> bool {
        self.in_flight_since = None;
        std::mem::take(&mut self.pending)
    }
    /// A deferred frame that waited out a lost `OverlayFrameConsumed`.
    pub fn overdue(&self, now: Instant) -> bool {
        self.pending && self.can_send(now)
    }
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

// ───────────────────────────── a game's surface, end to end ─────────────────────────────

/// The surface the overlay draws into: the open mapping, what was last written there, and the pacing.
pub struct Compositor {
    pub info: OverlaySurfaceInfo,
    surface: SharedSurface,
    /// The pixels last written (all zero, like a new surface, until the first frame).
    prev: Vec<u8>,
    scratch: Vec<u8>,
    pub pacer: Pacer,
}

impl Compositor {
    pub fn open(info: OverlaySurfaceInfo) -> io::Result<Self> {
        let surface = SharedSurface::open(&info)?;
        let len = info.width as usize * info.height as usize * 4;
        Ok(Self { info, surface, prev: vec![0; len], scratch: Vec::with_capacity(len), pacer: Pacer::default() })
    }

    pub fn game_pid(&self) -> u32 {
        self.info.game_pid
    }

    pub fn is(&self, game_pid: u32, generation: u64) -> bool {
        self.info.game_pid == game_pid && self.info.generation == generation
    }

    fn ready(&self, rect: OverlayRect) -> UiCommand {
        UiCommand::OverlayFrameReady { game_pid: self.info.game_pid, generation: self.info.generation, dirty: vec![rect] }
    }

    /// Write a captured `w`×`h` RGBA frame: only the part that changed. `None` when nothing did.
    pub fn present(&mut self, rgba: &[u8], w: u32, h: u32) -> io::Result<Option<UiCommand>> {
        let (sw, sh) = (self.info.width, self.info.height);
        let mut next = std::mem::take(&mut self.scratch);
        rgba_into_bgra(rgba, w, h, &mut next, sw, sh);
        let Some(rect) = dirty_rect(&self.prev, &next, sw, sh) else {
            self.scratch = next;
            return Ok(None);
        };
        match self.surface.write(|dst| copy_rect(&next, dst, sw, rect)) {
            Ok(()) => {
                self.scratch = std::mem::replace(&mut self.prev, next);
                Ok(Some(self.ready(rect)))
            }
            Err(e) => {
                self.scratch = next;
                Err(e)
            }
        }
    }

    /// Make the whole surface transparent again (nothing of ours over the game). `None` if it already is.
    pub fn clear(&mut self) -> io::Result<Option<UiCommand>> {
        let (sw, sh) = (self.info.width, self.info.height);
        let mut zero = std::mem::take(&mut self.scratch);
        zero.clear();
        zero.resize(self.prev.len(), 0);
        let Some(rect) = dirty_rect(&self.prev, &zero, sw, sh) else {
            self.scratch = zero;
            return Ok(None);
        };
        let written = self.surface.write(|dst| copy_rect(&zero, dst, sw, rect));
        match written {
            Ok(()) => {
                self.scratch = std::mem::replace(&mut self.prev, zero);
                Ok(Some(self.ready(rect)))
            }
            Err(e) => {
                self.scratch = zero;
                Err(e)
            }
        }
    }
}

/// What changes when the surface the overlay should use (`wanted`) differs from the one in use (`current`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceChange {
    /// Same surface (or still none).
    Keep,
    /// From the topmost window into `new`.
    Enter(OverlaySurfaceInfo),
    /// Into another surface. `clear_old`: the old one belongs to another game that still shows it, so wipe our pixels
    /// there first (a resize replaces the game's own surface, whose old mapping is then unused).
    Switch { new: OverlaySurfaceInfo, clear_old: bool },
    /// No surface any more (the game's `overlay64.dll` went away): back to the topmost window.
    Leave,
}

pub fn surface_change(current: Option<&OverlaySurfaceInfo>, wanted: Option<&OverlaySurfaceInfo>) -> SurfaceChange {
    match (current, wanted) {
        (None, None) => SurfaceChange::Keep,
        (Some(c), Some(w)) if c == w => SurfaceChange::Keep,
        (None, Some(w)) => SurfaceChange::Enter(w.clone()),
        (Some(c), Some(w)) => SurfaceChange::Switch { new: w.clone(), clear_old: c.game_pid != w.game_pid },
        (Some(_), None) => SurfaceChange::Leave,
    }
}

// ───────────────────────────── input ─────────────────────────────

/// Posted to our window ahead of input that depends on the modifier keys: GPUI reads them with `GetKeyState`, which
/// posted messages don't update, so the [`subclass`] sets the thread's keyboard state to `wParam` ([`Mods`] bits)
/// right when the message is handled, i.e. in order with the input around it.
pub const WM_DAISY_KEYS: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x0D15;
/// GPUI's own "cursor style changed" message (`WM_USER + 1`), posted to the window with the new `HCURSOR`.
pub const WM_GPUI_CURSOR_STYLE_CHANGED: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_USER + 1;
/// Set in the `lParam` of a character the game sent (a reserved bit of keystroke `lParam`s).
pub const CHAR_FROM_GAME: isize = 1 << 28;
/// Set in the `lParam` of a character from the game's input method (IME): always typed.
pub const CHAR_FROM_IME: isize = 1 << 27;

const MK_LBUTTON: usize = 0x01;
const MK_RBUTTON: usize = 0x02;
const MK_SHIFT: usize = 0x04;
const MK_CONTROL: usize = 0x08;
const MK_MBUTTON: usize = 0x10;

const VK_SHIFT: u32 = 0x10;
const VK_CONTROL: u32 = 0x11;
const VK_MENU: u32 = 0x12;
const VK_CAPITAL: u32 = 0x14;
const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;

/// The modifier keys (and Caps Lock) as the game reported them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods(pub u8);

impl Mods {
    pub const SHIFT: u8 = 1;
    pub const CTRL: u8 = 2;
    pub const ALT: u8 = 4;
    pub const LWIN: u8 = 8;
    pub const RWIN: u8 = 16;
    pub const CAPS: u8 = 32;

    pub fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }
    fn set(&mut self, bit: u8, on: bool) {
        if on {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }

    /// The modifier a virtual-key code is (left/right variants included).
    fn bit_for(vk: u32) -> Option<u8> {
        match vk {
            VK_SHIFT | 0xA0 | 0xA1 => Some(Self::SHIFT),
            VK_CONTROL | 0xA2 | 0xA3 => Some(Self::CTRL),
            VK_MENU | 0xA4 | 0xA5 => Some(Self::ALT),
            VK_LWIN => Some(Self::LWIN),
            VK_RWIN => Some(Self::RWIN),
            _ => None,
        }
    }

    /// Write these into a 256-byte `GetKeyboardState` array (generic and left-hand keys; Caps Lock's toggle bit).
    pub fn apply(self, keys: &mut [u8; 256]) {
        let mut put = |vks: &[u32], down: bool| {
            for &vk in vks {
                keys[vk as usize] = if down { keys[vk as usize] | 0x80 } else { keys[vk as usize] & !0x80 };
            }
        };
        put(&[VK_SHIFT, 0xA0, 0xA1], false);
        put(&[VK_CONTROL, 0xA2, 0xA3], false);
        put(&[VK_MENU, 0xA4, 0xA5], false);
        put(&[VK_SHIFT, 0xA0], self.has(Self::SHIFT));
        put(&[VK_CONTROL, 0xA2], self.has(Self::CTRL));
        put(&[VK_MENU, 0xA4], self.has(Self::ALT));
        put(&[VK_LWIN], self.has(Self::LWIN));
        put(&[VK_RWIN], self.has(Self::RWIN));
        let caps = &mut keys[VK_CAPITAL as usize];
        *caps = (*caps & !1) | u8::from(self.has(Self::CAPS));
    }
}

/// A window message to post to our own window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Posted {
    pub msg: u32,
    pub wparam: usize,
    pub lparam: isize,
}

fn pack(x: i32, y: i32) -> isize {
    ((x as u16 as u32) | ((y as u16 as u32) << 16)) as i32 as isize
}

/// Turns the game's forwarded input into messages for our window. Coordinates are surface pixels, which are the
/// window's client pixels (the window is sized to the surface).
#[derive(Debug, Default)]
pub struct InputMapper {
    pos: (i32, i32),
    /// `MK_LBUTTON` / `MK_RBUTTON` / `MK_MBUTTON` held.
    buttons: usize,
    mods: Mods,
}

impl InputMapper {
    pub fn new(caps_lock: bool) -> Self {
        let mut mods = Mods::default();
        mods.set(Mods::CAPS, caps_lock);
        Self { mods, ..Default::default() }
    }

    pub fn mods(&self) -> Mods {
        self.mods
    }

    fn mk(&self) -> usize {
        let mut w = self.buttons;
        if self.mods.has(Mods::SHIFT) {
            w |= MK_SHIFT;
        }
        if self.mods.has(Mods::CTRL) {
            w |= MK_CONTROL;
        }
        w
    }

    fn keys(&self) -> Posted {
        Posted { msg: WM_DAISY_KEYS, wparam: self.mods.0 as usize, lparam: 0 }
    }

    /// `overlay64.dll` numbers buttons 0 left, 2 right (and, as Windows does elsewhere, 1 middle).
    fn button(button: i32) -> Option<(usize, u32, u32)> {
        match button {
            0 => Some((MK_LBUTTON, WM_LBUTTONDOWN, WM_LBUTTONUP)),
            1 => Some((MK_MBUTTON, WM_MBUTTONDOWN, WM_MBUTTONUP)),
            2 => Some((MK_RBUTTON, WM_RBUTTONDOWN, WM_RBUTTONUP)),
            _ => None,
        }
    }

    /// The messages for one input. `client_origin`: the window's client area in screen coordinates (wheel messages
    /// carry screen coordinates).
    pub fn map(&mut self, input: &OverlayInput, client_origin: (i32, i32)) -> Vec<Posted> {
        let at = |s: &Self| pack(s.pos.0, s.pos.1);
        match *input {
            OverlayInput::MouseMove { x, y } => {
                self.pos = (x, y);
                vec![Posted { msg: WM_MOUSEMOVE, wparam: self.mk(), lparam: at(self) }]
            }
            // GPUI counts multi-clicks itself (as it does for real double clicks): a double click is a second down.
            OverlayInput::MouseDown { button } | OverlayInput::MouseDoubleClick { button } => {
                let Some((bit, down, _)) = Self::button(button) else { return vec![] };
                self.buttons |= bit;
                vec![self.keys(), Posted { msg: down, wparam: self.mk(), lparam: at(self) }]
            }
            OverlayInput::MouseUp { button } => {
                let Some((bit, _, up)) = Self::button(button) else { return vec![] };
                self.buttons &= !bit;
                vec![self.keys(), Posted { msg: up, wparam: self.mk(), lparam: at(self) }]
            }
            OverlayInput::Wheel { dx, dy } => {
                let screen = pack(client_origin.0 + self.pos.0, client_origin.1 + self.pos.1);
                let wheel = |msg, delta: i32| Posted { msg, wparam: ((delta as i16 as u16 as usize) << 16) | self.mk(), lparam: screen };
                let mut out = vec![self.keys()];
                if dy != 0 {
                    out.push(wheel(WM_MOUSEWHEEL, dy));
                }
                if dx != 0 {
                    out.push(wheel(WM_MOUSEHWHEEL, dx));
                }
                out
            }
            OverlayInput::Key { message, w_param, l_param } => self.key(message, w_param, l_param),
            OverlayInput::ImeCommit { ref text } => text
                .encode_utf16()
                .map(|unit| Posted { msg: WM_CHAR, wparam: unit as usize, lparam: CHAR_FROM_IME | 1 })
                .collect(),
            // The composition in progress and the candidate list are drawn by the game's input method, not by us.
            OverlayInput::ImeComposition { .. } | OverlayInput::ImeCancel | OverlayInput::ImeCandidates { .. } => vec![],
        }
    }

    fn key(&mut self, message: u32, w_param: u32, l_param: u32) -> Vec<Posted> {
        let lparam = (l_param as i32 as isize) & !(CHAR_FROM_GAME | CHAR_FROM_IME);
        let wparam = w_param as usize;
        match message {
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
                if let Some(bit) = Mods::bit_for(w_param) {
                    self.mods.set(bit, down);
                } else if w_param == VK_CAPITAL && down && l_param & (1 << 30) == 0 {
                    // A fresh press (not auto-repeat) toggles Caps Lock.
                    self.mods.set(Mods::CAPS, !self.mods.has(Mods::CAPS));
                }
                vec![self.keys(), Posted { msg: message, wparam, lparam }]
            }
            WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR => {
                vec![Posted { msg: message, wparam, lparam: lparam | CHAR_FROM_GAME }]
            }
            _ => vec![],
        }
    }

    /// Let go of everything (the overlay closed, or the surface changed): no key or button stays held.
    pub fn release(&mut self) -> Vec<Posted> {
        let caps = self.mods.has(Mods::CAPS);
        let mut out = Vec::new();
        for (bit, _, up) in [0, 1, 2].into_iter().filter_map(Self::button) {
            if self.buttons & bit != 0 {
                self.buttons &= !bit;
                out.push(Posted { msg: up, wparam: self.mk(), lparam: pack(self.pos.0, self.pos.1) });
            }
        }
        self.mods = Mods::default();
        self.mods.set(Mods::CAPS, caps);
        out.push(self.keys());
        out
    }
}

/// Which characters get typed. GPUI types what `TranslateMessage` makes of the key-downs we post; the game may also
/// send the characters its own `TranslateMessage` made (marked [`CHAR_FROM_GAME`]). Typing both would double every
/// letter, so: until the game has sent a character, ours are typed; from its first one on, only the game's are (that
/// one is skipped if it duplicates the character we just typed). Input-method text ([`CHAR_FROM_IME`]) always is.
#[derive(Debug, Default)]
pub struct CharFilter {
    game_sends_chars: bool,
    last_translated: Option<(usize, Instant)>,
}

/// A character typed from our own translation is a duplicate of the game's if it came this recently.
const CHAR_ECHO: Duration = Duration::from_millis(500);

impl CharFilter {
    /// Whether to type this `WM_CHAR` (`wparam`, `lparam` as handled).
    pub fn allow(&mut self, wparam: usize, lparam: isize, now: Instant) -> bool {
        if lparam & CHAR_FROM_IME != 0 {
            return true;
        }
        if lparam & CHAR_FROM_GAME != 0 {
            let echo = !self.game_sends_chars
                && self.last_translated.is_some_and(|(c, t)| c == wparam && now.duration_since(t) < CHAR_ECHO);
            self.game_sends_chars = true;
            self.last_translated = None;
            return !echo;
        }
        if self.game_sends_chars {
            return false;
        }
        self.last_translated = Some((wparam, now));
        true
    }
}

// ───────────────────────────── the window ─────────────────────────────

/// Win32 side: cloaking, the off-monitor placement, posting, the window subclass, cursor ids.
pub mod window {
    use super::*;
    use windows_sys::Win32::Foundation::BOOL;
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAK, DWMWA_CLOAKED};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, GetWindowLongPtrW, LoadImageW, PostMessageW, SetLayeredWindowAttributes, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_NOTOPMOST, IMAGE_CURSOR, LR_DEFAULTSIZE, LR_SHARED, LWA_ALPHA,
        SM_CXVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SW_SHOWNOACTIVATE,
        WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    };

    use crate::win32::{self, Rect};

    /// DWM-cloak the window (hidden from the screen, still drawn). Only works from inside our own process.
    pub fn set_cloaked(hwnd: Hwnd, on: bool) -> bool {
        let v: BOOL = on.into();
        // SAFETY: a BOOL-sized attribute on our own window.
        let hr = unsafe { DwmSetWindowAttribute(hwnd.raw(), DWMWA_CLOAK as u32, (&v as *const BOOL).cast(), 4) };
        if hr != 0 {
            tracing::warn!(hr = format!("{hr:#x}"), on, "DwmSetWindowAttribute(DWMWA_CLOAK) failed");
        }
        hr == 0
    }

    pub fn is_cloaked(hwnd: Hwnd) -> bool {
        let mut v: u32 = 0;
        // SAFETY: a u32-sized attribute of our own window.
        let hr = unsafe { DwmGetWindowAttribute(hwnd.raw(), DWMWA_CLOAKED as u32, (&mut v as *mut u32).cast(), 4) };
        hr == 0 && v != 0
    }

    /// Where the hidden window's client area goes: right of every monitor (so it is never over anything, even if
    /// the cloak were lifted), `w`×`h` physical pixels.
    pub fn offscreen_rect(w: u32, h: u32) -> Rect {
        // SAFETY: plain metric reads.
        let (vx, vy, vw) =
            unsafe { (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN), GetSystemMetrics(SM_CXVIRTUALSCREEN)) };
        let left = vx + vw.max(0) + 64;
        Rect { left, top: vy, right: left + w as i32, bottom: vy + h as i32 }
    }

    /// The window as the surface's drawing board: cloaked, click-through, never activated, not topmost, off-monitor
    /// at the surface's size, shown without activation (GPUI only draws a shown window).
    pub fn show_for_surface(hwnd: Hwnd, w: u32, h: u32) {
        set_cloaked(hwnd, true);
        // SAFETY: style bits and placement of our own window.
        unsafe {
            let ex = GetWindowLongPtrW(hwnd.raw(), GWL_EXSTYLE) as u32;
            let new_ex = (ex & !(WS_EX_TOPMOST | WS_EX_APPWINDOW))
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE
                | WS_EX_TRANSPARENT
                | WS_EX_LAYERED;
            if new_ex != ex {
                SetWindowLongPtrW(hwnd.raw(), GWL_EXSTYLE, new_ex as isize);
                if ex & WS_EX_LAYERED == 0 {
                    SetLayeredWindowAttributes(hwnd.raw(), 0, 255, LWA_ALPHA);
                }
            }
            SetWindowPos(hwnd.raw(), HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE);
        }
        win32::place(hwnd, offscreen_rect(w, h), false);
        // SAFETY: as above.
        unsafe { ShowWindow(hwnd.raw(), SW_SHOWNOACTIVATE) };
    }

    /// Back to the topmost-window overlay: hidden, uncloaked, topmost again (shown again by the usual open flow).
    pub fn leave_surface(hwnd: Hwnd) {
        win32::hide(hwnd);
        set_cloaked(hwnd, false);
        win32::make_overlay_window(hwnd);
    }

    /// Caps Lock as this thread last saw it (the game reports changes from then on).
    pub fn caps_lock_on() -> bool {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
        // SAFETY: a plain key state read.
        unsafe { GetKeyState(VK_CAPITAL as i32) & 1 != 0 }
    }

    pub fn post(hwnd: Hwnd, messages: &[Posted]) {
        for m in messages {
            // SAFETY: posting to our own window.
            if unsafe { PostMessageW(hwnd.raw(), m.msg, m.wparam, m.lparam) } == 0 {
                tracing::warn!(msg = m.msg, "PostMessageW failed: {}", io::Error::last_os_error());
            }
        }
    }

    /// The `IDC_*` id of a system cursor handle GPUI picked (`None`: no cursor, or not a system one).
    pub fn cursor_id(hcursor: isize) -> Option<u32> {
        const IDS: [u32; 14] = [32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649, 32650, 32651];
        if hcursor == 0 {
            return None;
        }
        IDS.into_iter().find(|&id| {
            // SAFETY: LR_SHARED system cursors are owned by the system; nothing to free. Same flags as GPUI's.
            let h = unsafe { LoadImageW(std::ptr::null_mut(), id as usize as *const u16, IMAGE_CURSOR, 0, 0, LR_DEFAULTSIZE | LR_SHARED) };
            h as isize == hcursor
        })
    }
}

/// A subclass of the GPUI window procedure (our own window, on the GPUI thread):
/// - [`WM_DAISY_KEYS`]: set the thread's modifier key state, in order with the posted input.
/// - GPUI's cursor-style message: report the new cursor (so the game can show it over the overlay).
/// - While compositing: drop `WM_MOUSELEAVE` (the real mouse is never over the hidden window, so Windows would
///   report every forwarded move as having left at once), filter characters ([`CharFilter`]), and keep system
///   characters / `WM_SYSKEYDOWN` away from `DefWindowProc` (no menu mode, no beeps, no Alt+F4 on our window).
pub mod subclass {
    use std::cell::{Cell, RefCell};

    use tokio::sync::mpsc::UnboundedSender;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, SetKeyboardState};
    use windows_sys::Win32::UI::WindowsAndMessaging::{CallWindowProcW, SetWindowLongPtrW, GWLP_WNDPROC};

    use super::*;

    const WM_MOUSELEAVE: u32 = 0x02A3;

    thread_local! {
        static PREV: Cell<isize> = const { Cell::new(0) };
        static COMPOSITING: Cell<bool> = const { Cell::new(false) };
        static CHARS: RefCell<CharFilter> = RefCell::new(CharFilter::default());
        static CURSOR_TX: RefCell<Option<UnboundedSender<isize>>> = const { RefCell::new(None) };
    }

    /// Install once, on the GPUI thread, for the overlay window. GPUI's cursor changes go to `cursor_tx`.
    pub fn install(hwnd: Hwnd, cursor_tx: UnboundedSender<isize>) {
        if PREV.get() != 0 {
            return;
        }
        CURSOR_TX.with_borrow_mut(|tx| *tx = Some(cursor_tx));
        // SAFETY: replacing our own window's procedure; the previous one is called for everything we pass on.
        let prev = unsafe { SetWindowLongPtrW(hwnd.raw(), GWLP_WNDPROC, proc as *const () as isize) };
        if prev == 0 {
            tracing::warn!("cannot subclass the overlay window: {}", io::Error::last_os_error());
        }
        PREV.set(prev);
    }

    /// Whether the window is drawing into a surface (input comes from the game).
    pub fn set_compositing(on: bool) {
        if COMPOSITING.replace(on) != on {
            // A new game (or none): it has to prove again that it sends characters.
            CHARS.with_borrow_mut(|c| *c = CharFilter::default());
            if !on {
                set_mods(Mods::default());
            }
        }
    }

    fn set_mods(mods: Mods) {
        let mut keys = [0u8; 256];
        // SAFETY: 256-byte buffers, as both require.
        unsafe {
            GetKeyboardState(keys.as_mut_ptr());
            mods.apply(&mut keys);
            SetKeyboardState(keys.as_ptr());
        }
    }

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let mut lparam = lparam;
        if msg == WM_DAISY_KEYS {
            set_mods(Mods(wparam as u8));
            return 0;
        }
        if msg == WM_GPUI_CURSOR_STYLE_CHANGED {
            CURSOR_TX.with_borrow(|tx| {
                if let Some(tx) = tx {
                    let _ = tx.send(lparam);
                }
            });
        }
        if COMPOSITING.get() {
            match msg {
                WM_MOUSELEAVE | WM_SYSCHAR | WM_SYSDEADCHAR | WM_DEADCHAR | WM_SYSKEYDOWN => return 0,
                WM_CHAR => {
                    if !CHARS.with_borrow_mut(|c| c.allow(wparam, lparam, Instant::now())) {
                        return 0;
                    }
                    lparam &= !(CHAR_FROM_GAME | CHAR_FROM_IME);
                }
                _ => {}
            }
        }
        // SAFETY: the window procedure we replaced (a `WNDPROC`), stored by `install`.
        let prev: windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC = std::mem::transmute(PREV.get());
        CallWindowProcW(prev, hwnd, msg, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, PAGE_READWRITE};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    fn info(game_pid: u32, generation: u64) -> OverlaySurfaceInfo {
        OverlaySurfaceInfo { game_pid, generation, width: 4, height: 3, mapping_name: String::new(), mutex_name: String::new() }
    }

    #[test]
    fn rgba_becomes_bgra_clipped_and_padded() {
        // 2×2 RGBA: red, green / blue, half-transparent white (premultiplied).
        let rgba = [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 128, 128, 128, 128];
        let mut out = Vec::new();
        rgba_into_bgra(&rgba, 2, 2, &mut out, 3, 2);
        #[rustfmt::skip]
        let want = [
            0, 0, 255, 255,  0, 255, 0, 255,  0, 0, 0, 0,
            255, 0, 0, 255,  128, 128, 128, 128,  0, 0, 0, 0,
        ];
        assert_eq!(out, want, "BGRA, alpha kept, padded with transparent");
        rgba_into_bgra(&rgba, 2, 2, &mut out, 1, 1);
        assert_eq!(out, [0, 0, 255, 255], "clipped to the surface");
    }

    #[test]
    fn dirty_rect_bounds_every_change() {
        let (w, h) = (5u32, 4u32);
        let prev = vec![0u8; (w * h * 4) as usize];
        assert_eq!(dirty_rect(&prev, &prev, w, h), None);
        let mut next = prev.clone();
        let mut poke = |x: u32, y: u32| next[((y * w + x) * 4 + 3) as usize] = 9;
        poke(3, 1);
        poke(1, 2);
        assert_eq!(dirty_rect(&prev, &next, w, h), Some(OverlayRect { x: 1, y: 1, width: 3, height: 2 }));
        let mut one = prev.clone();
        one[((3 * w + 4) * 4) as usize] = 1;
        assert_eq!(dirty_rect(&prev, &one, w, h), Some(OverlayRect { x: 4, y: 3, width: 1, height: 1 }));
    }

    #[test]
    fn copy_rect_copies_only_the_rect() {
        let w = 3u32;
        let src: Vec<u8> = (0..(w * 2 * 4) as u8).collect();
        let mut dst = vec![0u8; src.len()];
        copy_rect(&src, &mut dst, w, OverlayRect { x: 1, y: 1, width: 2, height: 1 });
        let mut want = vec![0u8; src.len()];
        want[16..24].copy_from_slice(&src[16..24]);
        assert_eq!(dst, want);
    }

    #[test]
    fn pacer_sends_one_frame_per_consumed() {
        let t0 = Instant::now();
        let mut p = Pacer::default();
        assert!(p.can_send(t0));
        p.sent(t0);
        assert!(!p.can_send(t0 + Duration::from_millis(10)));
        p.defer();
        assert!(!p.overdue(t0 + Duration::from_millis(10)));
        assert!(p.consumed(), "the deferred frame goes out when the game caught up");
        assert!(!p.consumed(), "only once");
        p.sent(t0);
        p.defer();
        assert!(p.overdue(t0 + Pacer::STALL), "a lost OverlayFrameConsumed does not stall the overlay");
    }

    #[test]
    fn surface_changes() {
        let (a1, a2, b) = (info(1, 1), info(1, 2), info(2, 3));
        assert_eq!(surface_change(None, None), SurfaceChange::Keep);
        assert_eq!(surface_change(Some(&a1), Some(&a1)), SurfaceChange::Keep);
        assert_eq!(surface_change(None, Some(&a1)), SurfaceChange::Enter(a1.clone()));
        assert_eq!(surface_change(Some(&a1), Some(&a2)), SurfaceChange::Switch { new: a2.clone(), clear_old: false }, "resized");
        assert_eq!(surface_change(Some(&a2), Some(&b)), SurfaceChange::Switch { new: b.clone(), clear_old: true }, "other game");
        assert_eq!(surface_change(Some(&b), None), SurfaceChange::Leave);
    }

    fn msgs(m: &[Posted]) -> Vec<u32> {
        m.iter().map(|p| p.msg).collect()
    }

    #[test]
    fn mouse_input_maps_to_client_messages() {
        let mut m = InputMapper::new(false);
        let mv = m.map(&OverlayInput::MouseMove { x: 300, y: 200 }, (5000, 0));
        assert_eq!(mv, [Posted { msg: WM_MOUSEMOVE, wparam: 0, lparam: (200 << 16) | 300 }]);
        // Buttons land where the last move was, and are held during moves (drags).
        let down = m.map(&OverlayInput::MouseDown { button: 0 }, (5000, 0));
        assert_eq!(msgs(&down), [WM_DAISY_KEYS, WM_LBUTTONDOWN]);
        assert_eq!((down[1].wparam, down[1].lparam), (MK_LBUTTON, (200 << 16) | 300));
        let drag = m.map(&OverlayInput::MouseMove { x: 310, y: 205 }, (5000, 0));
        assert_eq!(drag[0].wparam, MK_LBUTTON);
        let up = m.map(&OverlayInput::MouseUp { button: 0 }, (5000, 0));
        assert_eq!((up[1].msg, up[1].wparam), (WM_LBUTTONUP, 0));
        assert_eq!(msgs(&m.map(&OverlayInput::MouseDoubleClick { button: 2 }, (0, 0))), [WM_DAISY_KEYS, WM_RBUTTONDOWN]);
        assert!(m.map(&OverlayInput::MouseDown { button: 7 }, (0, 0)).is_empty(), "unknown buttons are dropped");
    }

    #[test]
    fn wheel_uses_screen_coordinates() {
        let mut m = InputMapper::new(false);
        m.map(&OverlayInput::MouseMove { x: 10, y: 20 }, (0, 0));
        let w = m.map(&OverlayInput::Wheel { dx: 0, dy: -120 }, (4000, -30));
        assert_eq!(msgs(&w), [WM_DAISY_KEYS, WM_MOUSEWHEEL]);
        assert_eq!(w[1].wparam >> 16, 0xFF88, "-120 in the high word");
        assert_eq!(w[1].lparam, pack(4010, -10));
        let h = m.map(&OverlayInput::Wheel { dx: 120, dy: 0 }, (0, 0));
        assert_eq!(msgs(&h), [WM_DAISY_KEYS, WM_MOUSEHWHEEL]);
    }

    #[test]
    fn modifiers_are_tracked_and_set_before_each_key() {
        let mut m = InputMapper::new(false);
        let key = |m: &mut InputMapper, message, vk, l: u32| m.map(&OverlayInput::Key { message, w_param: vk, l_param: l }, (0, 0));
        let shift = key(&mut m, WM_KEYDOWN, VK_SHIFT, 0x002A_0001);
        assert_eq!(shift[0], Posted { msg: WM_DAISY_KEYS, wparam: Mods::SHIFT as usize, lparam: 0 }, "Shift is down while its own key-down is handled");
        assert_eq!(shift[1], Posted { msg: WM_KEYDOWN, wparam: VK_SHIFT as usize, lparam: 0x002A_0001 });
        let r = key(&mut m, WM_KEYDOWN, 0x52, 0x0013_0001);
        assert_eq!(r[0].wparam, Mods::SHIFT as usize, "Shift+R");
        // Shift-click: the button message carries MK_SHIFT too.
        let click = m.map(&OverlayInput::MouseDown { button: 0 }, (0, 0));
        assert_eq!(click[1].wparam, MK_LBUTTON | MK_SHIFT);
        key(&mut m, WM_KEYUP, VK_SHIFT, 0xC02A_0001);
        key(&mut m, WM_KEYDOWN, 0xA2, 0x001D_0001); // left Ctrl
        assert_eq!(m.mods(), Mods(Mods::CTRL));
        key(&mut m, WM_KEYDOWN, VK_CAPITAL, 0x003A_0001);
        key(&mut m, WM_KEYDOWN, VK_CAPITAL, 0x403A_0001); // auto-repeat: no toggle
        assert!(m.mods().has(Mods::CAPS));
        // Let go of everything: the held button comes up, modifiers clear, Caps Lock stays.
        let rel = m.release();
        assert_eq!(msgs(&rel), [WM_LBUTTONUP, WM_DAISY_KEYS]);
        assert_eq!(rel[1].wparam, Mods::CAPS as usize);
    }

    #[test]
    fn characters_are_marked_and_ime_text_is_typed() {
        let mut m = InputMapper::new(false);
        let c = m.map(&OverlayInput::Key { message: WM_CHAR, w_param: 'a' as u32, l_param: 0x001E_0001 }, (0, 0));
        assert_eq!(c, [Posted { msg: WM_CHAR, wparam: 'a' as usize, lparam: 0x001E_0001 | CHAR_FROM_GAME }]);
        let ime = m.map(&OverlayInput::ImeCommit { text: "日😀".into() }, (0, 0));
        assert_eq!(ime.iter().map(|p| p.wparam as u16).collect::<Vec<_>>(), "日😀".encode_utf16().collect::<Vec<_>>());
        assert!(ime.iter().all(|p| p.msg == WM_CHAR && p.lparam & CHAR_FROM_IME != 0));
        let k = m.map(&OverlayInput::Key { message: WM_KEYDOWN, w_param: 0x41, l_param: (CHAR_FROM_GAME | 1) as u32 }, (0, 0));
        assert_eq!(k[1].lparam & CHAR_FROM_GAME, 0, "only characters carry the mark");
    }

    #[test]
    fn modifier_state_lands_in_the_keyboard_array() {
        let mut keys = [0u8; 256];
        keys[VK_CAPITAL as usize] = 1;
        keys[0x41] = 0x80;
        Mods(Mods::SHIFT | Mods::CTRL).apply(&mut keys);
        assert_eq!((keys[0x10], keys[0xA0], keys[0x11], keys[0xA2], keys[0x12]), (0x80, 0x80, 0x80, 0x80, 0));
        assert_eq!(keys[VK_CAPITAL as usize], 0, "Caps Lock off");
        assert_eq!(keys[0x41], 0x80, "other keys untouched");
        Mods::default().apply(&mut keys);
        assert_eq!((keys[0x10], keys[0xA0], keys[0x11]), (0, 0, 0));
    }

    #[test]
    fn characters_are_typed_once() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        // A game that never sends characters: our own translation types.
        let mut f = CharFilter::default();
        assert!(f.allow('a' as usize, 1, t) && f.allow('b' as usize, 1, ms(5)));
        // A game that does: its first character echoes ours and is skipped; from then on only its own are typed.
        let mut f = CharFilter::default();
        assert!(f.allow('a' as usize, 1, t));
        assert!(!f.allow('a' as usize, CHAR_FROM_GAME | 1, ms(20)), "echo of the one we typed");
        assert!(!f.allow('b' as usize, 1, ms(40)), "ours are dropped now");
        assert!(f.allow('b' as usize, CHAR_FROM_GAME | 1, ms(41)));
        // The game's character arriving before ours: typed, and ours dropped.
        let mut f = CharFilter::default();
        assert!(f.allow('x' as usize, CHAR_FROM_GAME | 1, t));
        assert!(!f.allow('x' as usize, 1, ms(1)));
        // Input-method text always goes through.
        assert!(f.allow(0x65E5, CHAR_FROM_IME | 1, ms(2)));
    }

    /// The real protocol against a real mapping + mutex, created here the way the daemon does.
    #[test]
    fn writes_frames_into_a_real_surface() {
        let id = format!("daisy-test-{}-{:?}", std::process::id(), std::thread::current().id());
        let (w, h) = (8u32, 4u32);
        let len = (w * h * 4) as usize;
        let s = OverlaySurfaceInfo { game_pid: 1, generation: 7, width: w, height: h, mapping_name: format!("{id}-map"), mutex_name: format!("{id}-mtx") };
        // SAFETY: test-owned handles, closed at the end.
        let (mapping, mutex, view) = unsafe {
            let mapping = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, len as u32, wide(&s.mapping_name).as_ptr());
            let mutex = CreateMutexW(std::ptr::null(), 0, wide(&s.mutex_name).as_ptr());
            assert!(!mapping.is_null() && !mutex.is_null());
            (mapping, mutex, MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, len))
        };
        // SAFETY: the test's own view, `len` bytes.
        let game_side = || unsafe { std::slice::from_raw_parts(view.Value.cast::<u8>(), len).to_vec() };

        let mut c = Compositor::open(s.clone()).expect("open the surface");
        // A 2×1 frame: an opaque red pixel and a transparent one.
        let mut rgba = vec![0u8; len];
        rgba[..4].copy_from_slice(&[255, 0, 0, 255]);
        let ready = c.present(&rgba, w, h).unwrap();
        assert_eq!(ready, Some(UiCommand::OverlayFrameReady { game_pid: 1, generation: 7, dirty: vec![OverlayRect { x: 0, y: 0, width: 1, height: 1 }] }));
        assert_eq!(&game_side()[..8], &[0, 0, 255, 255, 0, 0, 0, 0], "BGRA in the game's mapping");
        assert_eq!(c.present(&rgba, w, h).unwrap(), None, "nothing changed, nothing sent");
        let cleared = c.clear().unwrap();
        assert!(matches!(cleared, Some(UiCommand::OverlayFrameReady { .. })));
        assert!(game_side().iter().all(|b| *b == 0), "transparent again");
        assert_eq!(c.clear().unwrap(), None);

        // The game holding the mutex: the frame is skipped, not blocked on forever.
        let holder = std::thread::spawn({
            let name = s.mutex_name.clone();
            move || unsafe {
                let m = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE, 0, wide(&name).as_ptr());
                WaitForSingleObject(m, 1000);
                std::thread::sleep(Duration::from_millis(300));
                ReleaseMutex(m);
                CloseHandle(m);
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        let err = c.present(&rgba, w, h).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        holder.join().unwrap();
        assert!(c.present(&rgba, w, h).unwrap().is_some(), "the frame goes out once the game lets go");

        assert!(Compositor::open(OverlaySurfaceInfo { mapping_name: format!("{id}-missing"), ..s }).is_err());
        drop(c);
        // SAFETY: closing the test's own handles.
        unsafe {
            UnmapViewOfFile(view);
            CloseHandle(mutex);
            CloseHandle(mapping);
        }
    }
}
