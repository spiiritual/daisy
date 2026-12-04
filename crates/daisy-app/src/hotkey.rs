//! Global `Shift+F2` via `RegisterHotKey` on a dedicated message-loop thread (no low-level keyboard hook).

use std::sync::mpsc;
use std::thread::JoinHandle;

use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT, MOD_SHIFT, VK_F2};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_HOTKEY, WM_QUIT, WM_USER,
};

const HOTKEY_ID: i32 = 1;

/// The registered hotkey. Dropping it unregisters the hotkey and stops the thread.
pub struct Hotkey {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Hotkey {
    /// Register `Shift+F2`; `on_press` runs on the hotkey thread for every press (auto-repeat suppressed).
    pub fn register_shift_f2(on_press: impl Fn() + Send + 'static) -> Result<Self, String> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let thread = std::thread::Builder::new()
            .name("daisy-hotkey".into())
            .spawn(move || unsafe {
                let mut msg: MSG = std::mem::zeroed();
                // Make sure this thread has a message queue before anyone PostThreadMessage()s to it.
                PeekMessageW(&mut msg, std::ptr::null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
                let tid = GetCurrentThreadId();
                if RegisterHotKey(std::ptr::null_mut(), HOTKEY_ID, MOD_SHIFT | MOD_NOREPEAT, VK_F2 as u32) == 0 {
                    let err = std::io::Error::last_os_error();
                    let _ = ready_tx.send(Err(format!("RegisterHotKey(Shift+F2) failed: {err}")));
                    return;
                }
                let _ = ready_tx.send(Ok(tid));
                // GetMessageW returns 0 on WM_QUIT and -1 on error.
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    if msg.message == WM_HOTKEY && msg.wParam == HOTKEY_ID as usize {
                        on_press();
                    }
                }
                UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID);
                tracing::debug!("hotkey thread exiting");
            })
            .map_err(|e| format!("spawn hotkey thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self { thread_id, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err("hotkey thread died before registering".into()),
        }
    }
}

impl Drop for Hotkey {
    fn drop(&mut self) {
        unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
