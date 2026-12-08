//! Win32 plumbing for the overlay: session id, finding the game's main window, topmost placement and the
//! foreground (focus) handoff between the game and the overlay. No hooks, no injection: we only look at and move
//! our own window, and ask the window manager to activate windows.

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GetClientRect, GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SetForegroundWindow, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE, GW_OWNER, HWND_TOPMOST, LWA_ALPHA, SET_WINDOW_POS_FLAGS,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SW_RESTORE, SW_SHOW,
    SW_SHOWNOACTIVATE,
    WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};

/// A window handle we can hold across threads/closures (HWNDs are process-global integers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hwnd(pub isize);

impl Hwnd {
    pub fn raw(self) -> HWND {
        self.0 as HWND
    }
    pub fn from_raw(h: HWND) -> Option<Self> {
        (!h.is_null()).then_some(Self(h as isize))
    }
    pub fn is_alive(self) -> bool {
        unsafe { IsWindow(self.raw()) != 0 }
    }
}

/// Screen rectangle in physical pixels (the process is per-monitor DPI aware via gpui's manifest).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
    /// 0 for empty/inverted rects.
    pub fn area(&self) -> i64 {
        self.width().max(0) as i64 * self.height().max(0) as i64
    }
    fn from_win(r: RECT) -> Self {
        Self { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
    }
}

/// The largest non-empty candidate (ties: the first one, i.e. topmost in Z order for `EnumWindows`).
pub fn pick_largest<H: Copy>(candidates: impl IntoIterator<Item = (H, Rect)>) -> Option<(H, Rect)> {
    let mut best: Option<(H, Rect)> = None;
    for (h, r) in candidates {
        if r.area() > 0 && best.is_none_or(|(_, b)| r.area() > b.area()) {
            best = Some((h, r));
        }
    }
    best
}

/// Block until process `pid` exits. `Ok(())` once it has (or if there is no such process); `Err` if it can't be
/// watched (then the caller relies on something else, e.g. the control pipe closing).
pub fn wait_for_process_exit(pid: u32) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE};
    // SAFETY: plain handle open / wait / close; the handle is closed exactly once.
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            let e = std::io::Error::last_os_error();
            // No process with that id: it is already gone.
            return if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) { Ok(()) } else { Err(e) };
        }
        let r = WaitForSingleObject(h, INFINITE);
        let e = std::io::Error::last_os_error();
        CloseHandle(h);
        if r == WAIT_OBJECT_0 { Ok(()) } else { Err(e) }
    }
}

/// `ProcessIdToSessionId(GetCurrentProcessId())`, or 1 (the usual interactive session) if that fails.
pub fn current_session_id() -> u32 {
    let mut sid = 0u32;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) } != 0 {
        sid
    } else {
        tracing::warn!("ProcessIdToSessionId failed: {}; assuming session 1", std::io::Error::last_os_error());
        1
    }
}

/// Visible, un-owned, non-minimised top-level windows of `pid` with their window rects.
fn top_level_windows_of(pid: u32) -> Vec<(Hwnd, Rect)> {
    struct Ctx {
        pid: u32,
        out: Vec<(Hwnd, Rect)>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut Ctx);
        let mut owner_pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut owner_pid);
        if owner_pid == ctx.pid
            && IsWindowVisible(hwnd) != 0
            && IsIconic(hwnd) == 0
            && GetWindow(hwnd, GW_OWNER).is_null()
        {
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut r) != 0 {
                ctx.out.push((Hwnd(hwnd as isize), Rect::from_win(r)));
            }
        }
        1
    }
    let mut ctx = Ctx { pid, out: Vec::new() };
    unsafe { EnumWindows(Some(cb), &mut ctx as *mut Ctx as LPARAM) };
    ctx.out
}

/// The main window of the first pid in `pids` that has one (largest visible top-level window).
pub fn find_game_window(pids: &[u32]) -> Option<Hwnd> {
    pids.iter().find_map(|&pid| pick_largest(top_level_windows_of(pid)).map(|(h, _)| h))
}

/// The area the overlay should cover for `hwnd`: its client area in screen coordinates (equal to the window rect
/// for borderless/fullscreen games; excludes the title bar and borders in windowed mode).
pub fn client_rect_on_screen(hwnd: Hwnd) -> Option<Rect> {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        if GetClientRect(hwnd.raw(), &mut r) == 0 {
            return None;
        }
        let mut origin = POINT { x: 0, y: 0 };
        if ClientToScreen(hwnd.raw(), &mut origin) == 0 {
            return None;
        }
        let rect = Rect { left: origin.x, top: origin.y, right: origin.x + r.right, bottom: origin.y + r.bottom };
        (rect.area() > 0).then_some(rect)
    }
}

/// The primary monitor's full rect (used when no game window is known, e.g. standalone desktop testing).
pub fn primary_monitor_rect() -> Rect {
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut info) != 0 {
            Rect::from_win(info.rcMonitor)
        } else {
            Rect { left: 0, top: 0, right: 1920, bottom: 1080 }
        }
    }
}

/// The local time zone's current offset from UTC in seconds (local minus UTC, rounded to the minute).
pub fn utc_offset_secs() -> i64 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
    let secs = |t: SYSTEMTIME| {
        let f = |v: u16| i64::from(v);
        crate::live::unix_secs(f(t.wYear), f(t.wMonth), f(t.wDay), f(t.wHour), f(t.wMinute), f(t.wSecond))
    };
    // SAFETY: both only fill the struct they are given.
    let (local, utc) = unsafe {
        let (mut l, mut u) = (std::mem::zeroed(), std::mem::zeroed());
        GetLocalTime(&mut l);
        GetSystemTime(&mut u);
        (l, u)
    };
    ((secs(local) - secs(utc)) as f64 / 60.0).round() as i64 * 60
}

/// The primary monitor's effective DPI (96 = 100%): per monitor, else the system's, else 96.
pub fn primary_monitor_dpi() -> u32 {
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let (mut x, mut y) = (0u32, 0u32);
        if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut x, &mut y) == 0 && x > 0 {
            return x;
        }
        match GetDpiForSystem() {
            0 => 96,
            dpi => dpi,
        }
    }
}

/// Physical pixels → GPUI's logical pixels at `dpi` (96 = 100%; an unknown 0 counts as 100%).
pub fn to_logical(physical: i32, dpi: u32) -> f32 {
    let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
    physical as f32 / scale
}

pub fn foreground_window() -> Option<Hwnd> {
    Hwnd::from_raw(unsafe { GetForegroundWindow() })
}

/// The window a manual close hands focus back to: the game only if it was in front when the overlay opened (never
/// yank the user over from another app or monitor); with no game, whatever was in front.
pub fn restore_target(game: Option<Hwnd>, foreground: Option<Hwnd>, overlay: Hwnd) -> Option<Hwnd> {
    let fg = foreground.filter(|h| *h != overlay);
    match game {
        Some(game) => fg.filter(|h| *h == game),
        None => fg,
    }
}

pub fn window_rect(hwnd: Hwnd) -> Option<Rect> {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        (GetWindowRect(hwnd.raw(), &mut r) != 0).then(|| Rect::from_win(r))
    }
}

/// `SetWindowPos(HWND_TOPMOST)` without moving or resizing; `flags` adds to `SWP_NOMOVE | SWP_NOSIZE`.
fn set_topmost(hwnd: Hwnd, flags: SET_WINDOW_POS_FLAGS) {
    unsafe { SetWindowPos(hwnd.raw(), HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | flags) };
}

/// One-time styling of the GPUI window: tool window (no taskbar button / Alt+Tab entry) and always on top.
pub fn make_overlay_window(hwnd: Hwnd) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd.raw(), GWL_EXSTYLE) as u32;
        let new_ex = (ex & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        SetWindowLongPtrW(hwnd.raw(), GWL_EXSTYLE, new_ex as isize);
    }
    // WS_EX_TOPMOST only really takes effect through SetWindowPos(HWND_TOPMOST).
    set_topmost(hwnd, SWP_NOACTIVATE);
}

/// The window rect that gives a client area of exactly `target`, given the window's current window and client
/// rects (Windows keeps an invisible resize frame around the client area of some popup styles).
pub fn outset_for_client(target: Rect, window: Rect, client: Rect) -> Rect {
    Rect {
        left: target.left - (client.left - window.left),
        top: target.top - (client.top - window.top),
        right: target.right + (window.right - client.right),
        bottom: target.bottom + (window.bottom - client.bottom),
    }
}

/// Move/resize the (hidden) overlay so its client area covers `rect`, topmost, without activating it.
pub fn place_topmost(hwnd: Hwnd, rect: Rect) {
    place(hwnd, rect, true);
}

/// Move/resize the overlay so its client area is exactly `rect`, topmost or not, without activating it.
pub fn place(hwnd: Hwnd, rect: Rect, topmost: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::HWND_NOTOPMOST;
    let insert_after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
    let mut want = rect;
    for _ in 0..3 {
        unsafe {
            SetWindowPos(hwnd.raw(), insert_after, want.left, want.top, want.width(), want.height(), SWP_NOACTIVATE);
        }
        // A move across monitors with different DPI makes GPUI apply the WM_DPICHANGED suggested rect, and the
        // client area may be inset from the window rect; re-assert until the client area is exactly `rect`.
        match (window_rect(hwnd), client_rect_on_screen(hwnd)) {
            (Some(w), Some(c)) if c == rect => {
                tracing::trace!(?w, "overlay placed");
                break;
            }
            (Some(w), Some(c)) => want = outset_for_client(rect, w, c),
            _ => break,
        }
    }
}

/// Show, raise and activate the overlay. Returns whether it actually became the foreground window.
pub fn show_and_focus(hwnd: Hwnd) -> bool {
    unsafe { ShowWindow(hwnd.raw(), SW_SHOW) };
    set_topmost(hwnd, SWP_SHOWWINDOW);
    force_foreground(hwnd)
}

pub fn hide(hwnd: Hwnd) {
    unsafe { ShowWindow(hwnd.raw(), SW_HIDE) };
}

/// Show the overlay topmost without activating it (the closed-state HUD / toasts layer).
pub fn show_no_activate(hwnd: Hwnd) {
    unsafe { ShowWindow(hwnd.raw(), SW_SHOWNOACTIVATE) };
    set_topmost(hwnd, SWP_NOACTIVATE | SWP_SHOWWINDOW);
}

/// Make the overlay ignore the mouse and never take focus (closed state: HUD and toasts over a playable game), or
/// interactive again (open state). The window stays `WS_EX_LAYERED` once set; with a fully opaque layered alpha
/// that only changes hit testing, not how the DirectComposition content is drawn.
pub fn set_click_through(hwnd: Hwnd, on: bool) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd.raw(), GWL_EXSTYLE) as u32;
        let new_ex = if on {
            ex | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE
        } else {
            ex & !(WS_EX_TRANSPARENT | WS_EX_NOACTIVATE)
        };
        if new_ex == ex {
            return;
        }
        SetWindowLongPtrW(hwnd.raw(), GWL_EXSTYLE, new_ex as isize);
        if new_ex & WS_EX_LAYERED != 0 && ex & WS_EX_LAYERED == 0 {
            SetLayeredWindowAttributes(hwnd.raw(), 0, 255, LWA_ALPHA);
        }
    }
    set_topmost(hwnd, SWP_NOACTIVATE | SWP_FRAMECHANGED);
}

/// What a manual close does to the window focus goes back to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handoff {
    /// It is gone (or there is none): leave focus alone.
    Nothing,
    /// Bring it back to the foreground.
    Focus,
    /// It minimized itself when the overlay took the foreground (an exclusive-fullscreen game does): `SW_RESTORE`
    /// it, then bring it to the foreground.
    RestoreAndFocus,
}

pub fn handoff(alive: bool, minimized: bool) -> Handoff {
    match (alive, minimized) {
        (false, _) => Handoff::Nothing,
        (true, false) => Handoff::Focus,
        (true, true) => Handoff::RestoreAndFocus,
    }
}

/// Give the foreground back to `target` after a manual close (restoring it first if it minimized).
pub fn hand_back_focus(target: Hwnd) -> Handoff {
    let plan = handoff(target.is_alive(), unsafe { IsIconic(target.raw()) } != 0);
    match plan {
        Handoff::Nothing => {}
        Handoff::Focus => {
            force_foreground(target);
        }
        Handoff::RestoreAndFocus => {
            tracing::info!("the game minimized while the overlay was open: restoring it");
            unsafe { ShowWindow(target.raw(), SW_RESTORE) };
            force_foreground(target);
        }
    }
    plan
}

/// `SetForegroundWindow`, falling back to briefly attaching to the current foreground thread's input queue when the
/// foreground lock refuses us (e.g. the open came from the daemon rather than from our own hotkey).
pub fn force_foreground(hwnd: Hwnd) -> bool {
    unsafe {
        if SetForegroundWindow(hwnd.raw()) != 0 && GetForegroundWindow() == hwnd.raw() {
            return true;
        }
        let fg = GetForegroundWindow();
        let fg_tid = if fg.is_null() { 0 } else { GetWindowThreadProcessId(fg, std::ptr::null_mut()) };
        let my_tid = GetCurrentThreadId();
        if fg_tid != 0 && fg_tid != my_tid && AttachThreadInput(my_tid, fg_tid, 1) != 0 {
            BringWindowToTop(hwnd.raw());
            SetForegroundWindow(hwnd.raw());
            AttachThreadInput(my_tid, fg_tid, 0);
        }
        let ok = GetForegroundWindow() == hwnd.raw();
        if !ok {
            tracing::warn!("could not bring the overlay to the foreground (foreground lock)");
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect { left, top, right, bottom }
    }

    #[test]
    fn rect_area_ignores_empty() {
        assert_eq!(r(0, 0, 10, 20).area(), 200);
        assert_eq!(r(5, 5, 5, 100).area(), 0);
        assert_eq!(r(10, 10, 0, 0).area(), 0);
    }

    #[test]
    fn pick_largest_skips_empty_and_prefers_first_on_ties() {
        assert_eq!(pick_largest::<u8>([]), None);
        assert_eq!(pick_largest([(1, r(0, 0, 0, 0))]), None);
        let got = pick_largest([(1, r(0, 0, 100, 100)), (2, r(0, 0, 1920, 1080)), (3, r(0, 0, 1920, 1080))]);
        assert_eq!(got.map(|(h, _)| h), Some(2));
    }

    #[test]
    fn outset_compensates_an_inset_client_area() {
        // Window at the monitor rect, client inset 8px left/right/bottom: grow the window by that frame.
        let got = outset_for_client(r(0, 0, 1920, 1080), r(0, 0, 1920, 1080), r(8, 0, 1912, 1072));
        assert_eq!(got, r(-8, 0, 1928, 1088));
        let same = outset_for_client(r(10, 10, 50, 50), r(0, 0, 100, 100), r(0, 0, 100, 100));
        assert_eq!(same, r(10, 10, 50, 50));
    }

    #[test]
    fn focus_goes_back_to_the_game_only_if_it_was_in_front() {
        let (game, browser, overlay) = (Hwnd(1), Hwnd(2), Hwnd(3));
        assert_eq!(restore_target(Some(game), Some(game), overlay), Some(game));
        assert_eq!(restore_target(Some(game), Some(browser), overlay), None, "the user was elsewhere");
        assert_eq!(restore_target(Some(game), None, overlay), None);
        assert_eq!(restore_target(None, Some(browser), overlay), Some(browser));
        assert_eq!(restore_target(None, Some(overlay), overlay), None);
    }

    #[test]
    fn a_minimized_game_is_restored_before_it_gets_focus_back() {
        assert_eq!(handoff(true, false), Handoff::Focus);
        assert_eq!(handoff(true, true), Handoff::RestoreAndFocus, "exclusive fullscreen minimized itself");
        assert_eq!(handoff(false, true), Handoff::Nothing, "the game is gone");
        assert_eq!(hand_back_focus(Hwnd(0x7FFF_0001)), Handoff::Nothing, "no such window: nothing touched");
    }

    #[test]
    fn physical_pixels_scale_to_logical() {
        // A 1920-px-wide monitor at 100 / 125 / 150 / 200 % scaling.
        for (dpi, logical) in [(96, 1920.0), (120, 1536.0), (144, 1280.0), (192, 960.0)] {
            assert_eq!(to_logical(1920, dpi), logical, "dpi {dpi}");
        }
        assert_eq!(to_logical(1080, 144), 720.0);
        assert_eq!(to_logical(1920, 0), 1920.0, "unknown DPI: 100%");
        assert!(primary_monitor_dpi() >= 96);
    }

    #[test]
    fn session_id_and_primary_monitor_are_sane() {
        let _ = current_session_id();
        assert!(primary_monitor_rect().area() > 0);
    }

    #[test]
    fn no_window_for_a_pid_that_does_not_exist() {
        assert_eq!(find_game_window(&[u32::MAX - 3]), None);
    }
}
