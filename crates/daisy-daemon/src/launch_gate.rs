//! `-gamelauncher_wait_handle`: the event `UbisoftGameLauncher.exe` waits on before it starts the game.
//!
//! The game starter (`UplayConnection.cpp`) handles the `game_start` grant (`StartGrantedRsp`) by building the game's
//! command line, then, if it was given a wait handle, `WaitForSingleObject(handle, INFINITE)` + `CloseHandle`, and only
//! then `CreateProcess` on `-upc_exe_path`. So whoever passes the handle must signal it once the grant is sent, or the
//! launcher waits forever. Without the flag it starts the game at once.

use std::io;
use std::sync::Arc;

use windows_sys::Win32::Foundation::{CloseHandle, GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use crate::handler::AppState;

/// An inheritable, manual-reset, initially unsignalled event, like the one `upc.exe` passes. Closed on drop; the
/// launcher closes its own inherited copy after the wait.
#[derive(Debug)]
pub struct WaitEvent(HANDLE);

// SAFETY: an event handle may be used and closed from any thread.
unsafe impl Send for WaitEvent {}
unsafe impl Sync for WaitEvent {}

impl WaitEvent {
    pub fn new() -> io::Result<Self> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: 1,
        };
        // SAFETY: valid attributes; manual reset, initially unsignalled, unnamed.
        let h = unsafe { CreateEventW(&sa, 1, 0, std::ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(h))
    }

    /// The handle's value, as passed on the command line (the child inherits it under the same value).
    pub fn value(&self) -> u64 {
        self.0 as usize as u64
    }

    /// Lets the waiting game starter go on and start the game.
    pub fn signal(&self) -> io::Result<()> {
        // SAFETY: our own open event handle.
        if unsafe { SetEvent(self.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Whether the event is signalled (a zero-timeout wait).
    pub fn is_signaled(&self) -> bool {
        // SAFETY: our own open event handle; a zero timeout never blocks.
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }

    /// Whether child processes inherit the handle (they must, for the value on the command line to mean anything).
    pub fn is_inheritable(&self) -> bool {
        let mut flags = 0u32;
        // SAFETY: our own open handle; `flags` is a valid out pointer.
        unsafe { GetHandleInformation(self.0, &mut flags) != 0 && flags & HANDLE_FLAG_INHERIT != 0 }
    }
}

/// Signals `event` once `state` has granted a `game_start` request, as `upc.exe` does: the game starter then creates
/// the game process. The task ends after signalling.
pub fn release_on_grant(state: Arc<AppState>, event: Arc<WaitEvent>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        state.wait_start_granted().await;
        match event.signal() {
            Ok(()) => tracing::info!("game_start granted; released the game starter's wait handle"),
            Err(e) => tracing::error!(error = %e, "cannot signal the game starter's wait handle"),
        }
    })
}

impl Drop for WaitEvent {
    fn drop(&mut self) {
        // SAFETY: our own handle, closed once.
        unsafe { CloseHandle(self.0) };
    }
}
