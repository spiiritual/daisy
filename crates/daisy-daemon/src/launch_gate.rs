//! `-gamelauncher_wait_handle`: after the `game_start` grant, `UbisoftGameLauncher.exe` waits on this event
//! (`INFINITE`) before `CreateProcess`, so whoever passes it must signal it once the grant is sent.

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

/// The pids descending from `root` in `procs` (`(pid, parent pid)` pairs), children before grandchildren.
pub fn descendants_of(root: u32, procs: &[(u32, u32)]) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, ppid) in procs {
            if ppid == parent && pid != root && pid != 0 && !out.contains(&pid) {
                out.push(pid);
                frontier.push(pid);
            }
        }
    }
    out
}

/// `root`'s live descendants. Only call it while holding a handle to `root` (so its pid can't have been reused).
pub fn descendants(root: u32) -> Vec<u32> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let mut procs = Vec::new();
    // SAFETY: a process snapshot read with a correctly sized entry, then closed.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e);
        while ok != 0 {
            procs.push((e.th32ProcessID, e.th32ParentProcessID));
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    descendants_of(root, &procs)
}

/// Terminate process `pid` (exit code 1). Never our own process.
pub fn terminate(pid: u32) -> io::Result<()> {
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    if pid == 0 || pid == std::process::id() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "refusing to terminate this pid"));
    }
    // SAFETY: a terminate-only handle to `pid`, closed right after use.
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let ok = TerminateProcess(h, 1);
        let err = io::Error::last_os_error();
        CloseHandle(h);
        if ok == 0 {
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descendants_follow_the_parent_chain_only() {
        // 10 → 11 → 12, 10 → 13; 20 is unrelated; 14's parent is itself (snapshots can show that) and 0 is skipped.
        let procs = [(11, 10), (12, 11), (13, 10), (20, 1), (21, 20), (14, 14), (0, 10)];
        let mut d = descendants_of(10, &procs);
        d.sort_unstable();
        assert_eq!(d, [11, 12, 13]);
        assert!(descendants_of(14, &procs).is_empty(), "a self-parented entry is not its own descendant");
        assert!(descendants_of(99, &procs).is_empty());
    }

    #[test]
    fn never_terminates_itself() {
        assert!(terminate(std::process::id()).is_err());
        assert!(terminate(0).is_err());
    }
}
