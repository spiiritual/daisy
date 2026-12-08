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
    descendants_of(root, &processes())
}

/// Every live process as `(pid, parent pid)`; empty if the snapshot fails.
fn processes() -> Vec<(u32, u32)> {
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
    procs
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

/// Resolves once a process has exited. Normally without polling: a dedicated OS thread blocks in
/// `WaitForMultipleObjects` on the process handle (opened with `SYNCHRONIZE` only) and a cancel event. A process we
/// may not wait on (an elevated one) is polled once a second instead, by exit code, or failing even that by its
/// presence in the process list. Dropping the watch signals the cancel event, so the thread and its handles go away
/// with it.
pub struct PidWatch {
    pid: u32,
    exited: tokio::sync::oneshot::Receiver<()>,
    cancel: Option<Arc<std::os::windows::io::OwnedHandle>>,
}

/// How the watch thread learns of the exit.
enum Watched {
    /// Waits on the process handle (`SYNCHRONIZE`).
    Wait(std::os::windows::io::OwnedHandle),
    /// Polls the exit code (`PROCESS_QUERY_LIMITED_INFORMATION`; holding the handle keeps the pid from being reused).
    ExitCode(std::os::windows::io::OwnedHandle),
    /// Polls the process list for the pid (no access at all).
    Presence,
}

/// The poll interval when the process can't be waited on.
const WATCH_POLL_MS: u32 = 1000;

impl PidWatch {
    /// Watch `pid`. A process that no longer exists (`ERROR_INVALID_PARAMETER`) counts as exited at once; one we
    /// aren't allowed to wait on is polled. `Err` only when the watch itself can't be set up (no event, no thread);
    /// nothing is left behind then.
    pub fn new(pid: u32) -> io::Result<Self> {
        use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
        use windows_sys::Win32::System::Threading::{PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE};
        let gone = |e: &io::Error| e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32);
        let how = if pid == 0 {
            None
        } else {
            match open_process(pid, PROCESS_SYNCHRONIZE) {
                Ok(h) => Some(Watched::Wait(h)),
                Err(e) if gone(&e) => None,
                Err(e) => match open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
                    Ok(h) => {
                        tracing::warn!(pid, error = %e, "cannot wait on the process; polling its exit code");
                        Some(Watched::ExitCode(h))
                    }
                    Err(e2) if gone(&e2) => None,
                    Err(e2) => {
                        tracing::warn!(pid, error = %e2, "cannot open the process; polling the process list for it");
                        Some(Watched::Presence)
                    }
                },
            }
        };
        match how {
            Some(how) => Self::start(pid, how),
            None => {
                let (tx, exited) = tokio::sync::oneshot::channel();
                let _ = tx.send(());
                Ok(Self { pid, exited, cancel: None })
            }
        }
    }

    fn start(pid: u32, how: Watched) -> io::Result<Self> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        // SAFETY: an unnamed, non-inheritable, manual-reset event, initially unsignalled; checked, then owned.
        let cancel = unsafe {
            let h = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            if h.is_null() {
                return Err(io::Error::last_os_error());
            }
            Arc::new(OwnedHandle::from_raw_handle(h))
        };
        let (tx, exited) = tokio::sync::oneshot::channel();
        let thread_cancel = cancel.clone();
        // On failure the closure (and the handles it owns) is dropped.
        std::thread::Builder::new().name(format!("daisy-watch-{pid}")).spawn(move || {
            if watch_until_exit(pid, how, &thread_cancel) {
                let _ = tx.send(());
            }
        })?;
        Ok(Self { pid, exited, cancel: Some(cancel) })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Resolves when the process has exited; never once the watch was cancelled.
    pub async fn exited(&mut self) {
        if (&mut self.exited).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// A watch that polls (tests: the paths taken for processes we can't wait on).
    #[doc(hidden)]
    pub fn polling(pid: u32, by_exit_code: bool) -> io::Result<Self> {
        use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
        let how = if by_exit_code { Watched::ExitCode(open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?) } else { Watched::Presence };
        Self::start(pid, how)
    }
}

fn open_process(pid: u32, access: u32) -> io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::System::Threading::OpenProcess;
    // SAFETY: checked for null, then owned (closed exactly once).
    unsafe {
        let h = OpenProcess(access, 0, pid);
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(std::os::windows::io::OwnedHandle::from_raw_handle(h))
    }
}

/// Block until the process exits (`true`) or `cancel` is signalled (`false`). A failed wait counts as an exit, so a
/// watch never hangs on a process that may be gone.
fn watch_until_exit(pid: u32, how: Watched, cancel: &std::os::windows::io::OwnedHandle) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::STILL_ACTIVE;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForMultipleObjects, INFINITE};
    match how {
        Watched::Wait(process) => {
            let handles = [process.as_raw_handle(), cancel.as_raw_handle()];
            // SAFETY: both handles stay open for the call (owned by this thread and the watch).
            let r = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            match r {
                WAIT_OBJECT_0 => true,
                r if r == WAIT_OBJECT_0 + 1 => false,
                r => {
                    tracing::warn!(pid, result = r, error = %io::Error::last_os_error(), "the process wait failed; treating the process as exited");
                    true
                }
            }
        }
        Watched::ExitCode(process) => loop {
            let mut code = 0u32;
            // SAFETY: our own open handle and a valid out pointer.
            if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } == 0 {
                tracing::warn!(pid, error = %io::Error::last_os_error(), "cannot read the process's exit code; treating it as exited");
                return true;
            }
            if code != STILL_ACTIVE as u32 {
                return true;
            }
            if cancelled_within(cancel, WATCH_POLL_MS) {
                return false;
            }
        },
        Watched::Presence => loop {
            if !processes().iter().any(|&(p, _)| p == pid) {
                return true;
            }
            if cancelled_within(cancel, WATCH_POLL_MS) {
                return false;
            }
        },
    }
}

/// Wait up to `ms` for `cancel`; whether it was signalled.
fn cancelled_within(cancel: &std::os::windows::io::OwnedHandle, ms: u32) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    // SAFETY: our own open event handle.
    match unsafe { WaitForSingleObject(cancel.as_raw_handle(), ms) } {
        WAIT_OBJECT_0 => true,
        WAIT_TIMEOUT => false,
        _ => {
            std::thread::sleep(std::time::Duration::from_millis(u64::from(ms)));
            false
        }
    }
}

impl Drop for PidWatch {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        if let Some(c) = &self.cancel {
            // SAFETY: our own event handle, still open (the thread holds the other reference).
            unsafe { SetEvent(c.as_raw_handle()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pid_watch_sees_a_process_exit_and_a_missing_one() {
        let mut child = std::process::Command::new("cmd.exe")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut w = PidWatch::new(child.id()).unwrap();
        assert!(tokio::time::timeout(std::time::Duration::from_millis(200), w.exited()).await.is_err(), "still running");
        child.kill().unwrap();
        child.wait().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), w.exited()).await.expect("exit seen");
        // Gone already (ERROR_INVALID_PARAMETER): resolves at once.
        let mut gone = PidWatch::new(child.id()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), gone.exited()).await.expect("gone");
        // Dropping a watch on a live process ends its thread (no handle or thread outlives it).
        let mut live = std::process::Command::new("cmd.exe").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
        drop(PidWatch::new(live.id()).unwrap());
        live.kill().unwrap();
        live.wait().unwrap();
    }

    #[tokio::test]
    async fn a_process_that_cannot_be_waited_on_is_polled() {
        for by_exit_code in [true, false] {
            let mut child = std::process::Command::new("cmd.exe")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut w = PidWatch::polling(child.id(), by_exit_code).unwrap();
            assert!(tokio::time::timeout(std::time::Duration::from_millis(1500), w.exited()).await.is_err(), "still running");
            child.kill().unwrap();
            child.wait().unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), w.exited()).await.expect("exit seen by polling");
            // Cancelling a polling watch ends its thread promptly.
            let mut live = std::process::Command::new("cmd.exe").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
            drop(PidWatch::polling(live.id(), by_exit_code).unwrap());
            live.kill().unwrap();
            live.wait().unwrap();
        }
    }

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
