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
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, GWL_EXSTYLE, GW_OWNER, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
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
        if self.width() <= 0 || self.height() <= 0 {
            0
        } else {
            self.width() as i64 * self.height() as i64
        }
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

pub fn foreground_window() -> Option<Hwnd> {
    Hwnd::from_raw(unsafe { GetForegroundWindow() })
}

pub fn window_rect(hwnd: Hwnd) -> Option<Rect> {
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        (GetWindowRect(hwnd.raw(), &mut r) != 0).then(|| Rect::from_win(r))
    }
}

/// One-time styling of the GPUI window: tool window (no taskbar button / Alt+Tab entry) and always on top.
pub fn make_overlay_window(hwnd: Hwnd) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd.raw(), GWL_EXSTYLE) as u32;
        let new_ex = (ex & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        SetWindowLongPtrW(hwnd.raw(), GWL_EXSTYLE, new_ex as isize);
        // WS_EX_TOPMOST only really takes effect through SetWindowPos(HWND_TOPMOST).
        SetWindowPos(hwnd.raw(), HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

/// Move/resize the (hidden) overlay over `rect`, topmost, without activating it.
pub fn place_topmost(hwnd: Hwnd, rect: Rect) {
    for _ in 0..2 {
        unsafe {
            SetWindowPos(
                hwnd.raw(),
                HWND_TOPMOST,
                rect.left,
                rect.top,
                rect.width(),
                rect.height(),
                SWP_NOACTIVATE,
            );
        }
        // A move across monitors with different DPI makes GPUI apply the WM_DPICHANGED suggested rect; re-assert ours.
        if window_rect(hwnd) == Some(rect) {
            break;
        }
    }
}

/// Show, raise and activate the overlay. Returns whether it actually became the foreground window.
pub fn show_and_focus(hwnd: Hwnd) -> bool {
    unsafe {
        ShowWindow(hwnd.raw(), SW_SHOW);
        SetWindowPos(hwnd.raw(), HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
    }
    force_foreground(hwnd)
}

pub fn hide(hwnd: Hwnd) {
    unsafe { ShowWindow(hwnd.raw(), SW_HIDE) };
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

    fn r(l: i32, t: i32, rr: i32, b: i32) -> Rect {
        Rect { left: l, top: t, right: rr, bottom: b }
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
    fn session_id_and_primary_monitor_are_sane() {
        let _ = current_session_id();
        assert!(primary_monitor_rect().area() > 0);
    }

    #[test]
    fn no_window_for_a_pid_that_does_not_exist() {
        assert_eq!(find_game_window(&[u32::MAX - 3]), None);
    }
}
