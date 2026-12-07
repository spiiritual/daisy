//! Starting `daisy-app` (the overlay UI) while a game is served, and making sure it never outlives the daemon.
//!
//! - **Which exe:** `DAISY_APP_EXE` (a path), else `daisy-app.exe` next to `daisy-daemon.exe` ([`locate_app`]).
//!   `DAISY_OVERLAY=off` turns the whole thing off ([`overlay_enabled`]).
//! - **When:** once a game connection is open ([`AppState::game_idle_since`] is `None` after
//!   [`AppState::game_served`]) and no UI is connected to the control pipe — a `daisy-app` the user started
//!   themselves (it reconnects every second) gets [`SuperviseOptions::settle`] to show up first. If our child dies while
//!   the game is still running it is restarted, at most [`SuperviseOptions::max_restarts`] times; a launch error (no
//!   exe, access denied) is not retried.
//! - **Never an orphan:** the child runs in a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so Windows kills it
//!   when the daemon's last handle to the job closes, even if the daemon crashes. On a clean stop the child, which
//!   was started with [`DAEMON_PID_ARG`], quits by itself when the control pipe closes; whatever is left after
//!   [`SuperviseOptions::grace`] is killed.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use crate::handler::AppState;

/// `daisy-app`'s file name, looked for next to `daisy-daemon.exe`.
pub const APP_EXE_NAME: &str = "daisy-app.exe";
/// Tells `daisy-app` it belongs to this daemon: quit when that process exits or the control pipe drops.
pub const DAEMON_PID_ARG: &str = "--daemon-pid";

/// `DAISY_APP_EXE` if it names a file, else `daisy-app.exe` in `daemon_dir` (if it exists).
pub fn locate_app(override_path: Option<OsString>, daemon_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_path.filter(|p| !p.is_empty()).map(PathBuf::from) {
        if p.is_file() {
            return Some(p);
        }
        tracing::warn!(path = %p.display(), "DAISY_APP_EXE does not exist; looking next to daisy-daemon");
    }
    let sibling = daemon_dir?.join(APP_EXE_NAME);
    sibling.is_file().then_some(sibling)
}

/// Whether the overlay UI should be started, from `DAISY_OVERLAY` (`off`, `0`, `false` or `no` disable it).
pub fn overlay_enabled(setting: Option<&str>) -> bool {
    !matches!(setting.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("off" | "0" | "false" | "no"))
}

/// Starts the overlay UI. A fake in tests.
pub trait OverlayLauncher: Send + Sync {
    fn launch(&self) -> io::Result<Box<dyn OverlayChild>>;
}

/// A started overlay UI process.
pub trait OverlayChild: Send {
    fn pid(&self) -> u32;
    /// Whether it has exited (non-blocking).
    fn has_exited(&mut self) -> bool;
    /// Kill it now (no-op once it has exited).
    fn kill(&mut self);
}

/// Starts `exe args…` without a console window, in a kill-on-close Job Object.
pub struct ProcessLauncher {
    exe: PathBuf,
    args: Vec<OsString>,
}

impl ProcessLauncher {
    pub fn new(exe: impl Into<PathBuf>, args: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        Self { exe: exe.into(), args: args.into_iter().map(Into::into).collect() }
    }

    /// `daisy-app.exe --daemon-pid <ours>`.
    pub fn daisy_app(exe: impl Into<PathBuf>) -> Self {
        Self::new(exe, [OsString::from(DAEMON_PID_ARG), OsString::from(std::process::id().to_string())])
    }
}

impl OverlayLauncher for ProcessLauncher {
    fn launch(&self) -> io::Result<Box<dyn OverlayChild>> {
        Ok(Box::new(JobChild::spawn(&self.exe, &self.args)?))
    }
}

/// A child process bound to a kill-on-close Job Object.
pub struct JobChild {
    child: std::process::Child,
    /// `None` if the job couldn't be set up (the child then only dies with an explicit kill).
    job: Option<Job>,
}

struct Job(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: a job handle is a process-wide kernel handle, usable from any thread.
unsafe impl Send for Job {}

impl Job {
    /// A new anonymous job whose processes are killed when its last handle closes.
    fn kill_on_close() -> io::Result<Self> {
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        // SAFETY: an unnamed job with default security; checked for null.
        let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Job(h);
        // SAFETY: zeroed is a valid JOBOBJECT_EXTENDED_LIMIT_INFORMATION; we pass its exact size.
        let ok = unsafe {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    fn assign(&self, child: &std::process::Child) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: both handles are live for the call.
        if unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: ours, closed exactly once. Closing the last handle kills every process still in the job.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

impl JobChild {
    pub fn spawn(exe: &Path, args: &[OsString]) -> io::Result<Self> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let job = Job::kill_on_close().inspect_err(|e| tracing::warn!(error = %e, "cannot create the overlay's job object")).ok();
        let child = std::process::Command::new(exe)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let job = job.and_then(|j| match j.assign(&child) {
            Ok(()) => Some(j),
            Err(e) => {
                tracing::warn!(error = %e, "cannot put the overlay in its job object; it is killed on our exit instead");
                None
            }
        });
        Ok(Self { child, job })
    }

    /// Close the job handle (kills what is in the job), keeping the `Child` around (tests: a daemon crash).
    pub fn close_job(&mut self) {
        self.job = None;
    }
}

impl OverlayChild for JobChild {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn has_exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    fn kill(&mut self) {
        if !self.has_exited() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for JobChild {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Timing for [`supervise`].
#[derive(Clone, Debug)]
pub struct SuperviseOptions {
    /// How often the conditions are checked.
    pub poll: Duration,
    /// How long after the start a UI that was already running gets to reconnect before ours is launched.
    pub settle: Duration,
    /// On stop: how long the child gets to quit on its own before it is killed.
    pub grace: Duration,
    /// Relaunches after the child died on its own.
    pub max_restarts: u32,
}

impl Default for SuperviseOptions {
    fn default() -> Self {
        Self { poll: Duration::from_millis(250), settle: Duration::from_millis(1500), grace: Duration::from_secs(3), max_restarts: 2 }
    }
}

/// A game connection is open right now.
fn game_running(state: &AppState) -> bool {
    state.game_served() && state.game_idle_since().is_none()
}

/// Keep the overlay UI running while a game is (see the module docs) until `stop` turns `true` (or its sender goes);
/// then let it quit and kill what is left.
pub async fn supervise(state: Arc<AppState>, launcher: Arc<dyn OverlayLauncher>, mut stop: watch::Receiver<bool>, opts: SuperviseOptions) {
    let start = tokio::time::Instant::now();
    let mut child: Option<Box<dyn OverlayChild>> = None;
    let mut launches = 0u32;
    let mut gave_up = false;
    loop {
        if *stop.borrow() {
            break;
        }
        if let Some(c) = child.as_mut() {
            if c.has_exited() {
                tracing::warn!(pid = c.pid(), "daisy-app exited");
                child = None;
            }
        }
        let want = child.is_none()
            && !gave_up
            && start.elapsed() >= opts.settle
            && game_running(&state)
            && state.control_clients() == 0;
        if want {
            if launches > opts.max_restarts {
                tracing::error!(launches, "daisy-app keeps exiting; not starting it again");
                gave_up = true;
            } else {
                match launcher.launch() {
                    Ok(c) => {
                        launches += 1;
                        tracing::info!(pid = c.pid(), launches, "started daisy-app (the overlay)");
                        child = Some(c);
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "cannot start daisy-app; the overlay UI won't show");
                        gave_up = true;
                    }
                }
            }
        }
        tokio::select! {
            r = stop.changed() => if r.is_err() { break },
            _ = tokio::time::sleep(opts.poll) => {}
        }
    }
    if let Some(mut c) = child {
        let deadline = tokio::time::Instant::now() + opts.grace;
        while !c.has_exited() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(opts.poll.min(Duration::from_millis(50))).await;
        }
        if c.has_exited() {
            tracing::info!(pid = c.pid(), "daisy-app quit with the daemon");
        } else {
            tracing::warn!(pid = c.pid(), "daisy-app still running at shutdown; killing it");
            c.kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Mutex;

    use super::*;
    use crate::handler::StubAvatarProvider;

    struct NoAuth;

    #[async_trait::async_trait]
    impl crate::auth::AuthProvider for NoAuth {
        async fn login_steam(&self, _: &crate::auth::SteamTickets) -> Result<crate::auth::AccountSession, crate::auth::AuthError> {
            Err(crate::auth::AuthError::MissingTicket)
        }
    }

    fn state() -> Arc<AppState> {
        Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 3352))
    }

    #[derive(Default)]
    struct Fake {
        launches: AtomicU32,
        /// The last child's flags: (exited on its own, killed).
        last: Mutex<Option<Arc<(AtomicBool, AtomicBool)>>>,
        /// Children exit by themselves when the stop comes (like daisy-app when the pipe closes).
        polite: bool,
    }

    struct FakeChild(Arc<(AtomicBool, AtomicBool)>);

    impl OverlayChild for FakeChild {
        fn pid(&self) -> u32 {
            42
        }
        fn has_exited(&mut self) -> bool {
            self.0 .0.load(Ordering::SeqCst) || self.0 .1.load(Ordering::SeqCst)
        }
        fn kill(&mut self) {
            self.0 .1.store(true, Ordering::SeqCst);
        }
    }

    impl OverlayLauncher for Fake {
        fn launch(&self) -> io::Result<Box<dyn OverlayChild>> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            let flags = Arc::new((AtomicBool::new(false), AtomicBool::new(false)));
            *self.last.lock().unwrap() = Some(flags.clone());
            Ok(Box::new(FakeChild(flags)))
        }
    }

    impl Fake {
        fn last(&self) -> Arc<(AtomicBool, AtomicBool)> {
            self.last.lock().unwrap().clone().expect("launched")
        }
    }

    fn opts() -> SuperviseOptions {
        SuperviseOptions { poll: Duration::from_millis(5), settle: Duration::ZERO, grace: Duration::from_millis(60), max_restarts: 1 }
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(60)).await;
    }

    #[test]
    fn locates_the_override_or_the_sibling() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(locate_app(None, Some(dir.path())), None);
        let sibling = dir.path().join(APP_EXE_NAME);
        std::fs::write(&sibling, b"").unwrap();
        assert_eq!(locate_app(None, Some(dir.path())), Some(sibling.clone()));
        let custom = dir.path().join("custom-app.exe");
        std::fs::write(&custom, b"").unwrap();
        assert_eq!(locate_app(Some(custom.clone().into_os_string()), Some(dir.path())), Some(custom));
        // A missing override falls back to the sibling; an empty one is ignored.
        assert_eq!(locate_app(Some(dir.path().join("nope.exe").into_os_string()), Some(dir.path())), Some(sibling.clone()));
        assert_eq!(locate_app(Some(OsString::new()), Some(dir.path())), Some(sibling));
        assert_eq!(locate_app(None, None), None);
    }

    #[test]
    fn overlay_setting() {
        for off in ["off", "OFF", " 0 ", "false", "no"] {
            assert!(!overlay_enabled(Some(off)), "{off}");
        }
        for on in [None, Some("on"), Some("1"), Some("")] {
            assert!(overlay_enabled(on), "{on:?}");
        }
    }

    #[tokio::test]
    async fn starts_only_while_a_game_runs_and_stops_with_the_daemon() {
        let st = state();
        let fake = Arc::new(Fake { polite: false, ..Default::default() });
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(supervise(st.clone(), fake.clone(), rx, opts()));
        settle().await;
        assert_eq!(fake.launches.load(Ordering::SeqCst), 0, "no game yet");

        let game = st.game_connection();
        settle().await;
        assert_eq!(fake.launches.load(Ordering::SeqCst), 1);
        settle().await;
        assert_eq!(fake.launches.load(Ordering::SeqCst), 1, "one is enough");

        // It crashes while the game runs: restarted once (max_restarts 1), then given up on.
        fake.last().0.store(true, Ordering::SeqCst);
        settle().await;
        assert_eq!(fake.launches.load(Ordering::SeqCst), 2);
        fake.last().0.store(true, Ordering::SeqCst);
        settle().await;
        assert_eq!(fake.launches.load(Ordering::SeqCst), 2, "gave up");
        drop(game);

        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_child_that_does_not_quit_is_killed_at_stop() {
        let st = state();
        let fake = Arc::new(Fake::default());
        let (stop, rx) = watch::channel(false);
        let _game = st.game_connection();
        let task = tokio::spawn(supervise(st.clone(), fake.clone(), rx, opts()));
        settle().await;
        let flags = fake.last();
        drop(stop); // the sender going away counts as a stop
        tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        assert!(flags.1.load(Ordering::SeqCst), "killed after the grace period");
    }

    #[tokio::test]
    async fn a_child_that_quits_by_itself_is_not_killed() {
        let st = state();
        let fake = Arc::new(Fake { polite: true, ..Default::default() });
        let (stop, rx) = watch::channel(false);
        let _game = st.game_connection();
        let task = tokio::spawn(supervise(st.clone(), fake.clone(), rx, opts()));
        settle().await;
        let flags = fake.last();
        stop.send(true).unwrap();
        // What daisy-app does when the control pipe closes.
        flags.0.store(fake.polite, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        assert!(!flags.1.load(Ordering::SeqCst), "not killed");
    }

    #[tokio::test]
    async fn not_started_while_a_ui_is_connected() {
        let st = state();
        let fake = Arc::new(Fake::default());
        let (client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(crate::handler::handle_control(server, st.clone()));
        for _ in 0..200 {
            if st.control_clients() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let _game = st.game_connection();
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(supervise(st.clone(), fake.clone(), rx, opts()));
        settle().await;
        assert_eq!(fake.launches.load(Ordering::SeqCst), 0, "the user's own daisy-app is connected");
        drop(client);
        settle().await;
        assert_eq!(fake.launches.load(Ordering::SeqCst), 1, "started once the UI went away");
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[test]
    fn a_launch_error_is_not_retried() {
        struct Broken(AtomicU32);
        impl OverlayLauncher for Broken {
            fn launch(&self) -> io::Result<Box<dyn OverlayChild>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let st = state();
            let broken = Arc::new(Broken(AtomicU32::new(0)));
            let _game = st.game_connection();
            let (stop, rx) = watch::channel(false);
            let task = tokio::spawn(supervise(st, broken.clone(), rx, opts()));
            settle().await;
            stop.send(true).unwrap();
            task.await.unwrap();
            assert_eq!(broken.0.load(Ordering::SeqCst), 1);
        });
    }

    fn wait_gone(pid: u32, within: Duration) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
        // SAFETY: plain handle open/wait/close.
        unsafe {
            let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if h.is_null() {
                return true; // already gone
            }
            let r = WaitForSingleObject(h, within.as_millis() as u32);
            CloseHandle(h);
            r == WAIT_OBJECT_0
        }
    }

    fn sleeper() -> (PathBuf, Vec<OsString>) {
        let cmd = std::env::var_os("ComSpec").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        (cmd, ["/c", "ping", "-n", "30", "127.0.0.1"].into_iter().map(OsString::from).collect())
    }

    #[test]
    fn a_real_child_dies_when_dropped() {
        let (exe, args) = sleeper();
        let mut c = JobChild::spawn(&exe, &args).unwrap();
        let pid = c.pid();
        assert!(!c.has_exited());
        assert!(!wait_gone(pid, Duration::from_millis(100)), "still running");
        drop(c);
        assert!(wait_gone(pid, Duration::from_secs(5)), "killed on drop");
    }

    #[test]
    fn closing_the_job_kills_the_child_like_a_daemon_crash_would() {
        let (exe, args) = sleeper();
        let mut c = JobChild::spawn(&exe, &args).unwrap();
        let pid = c.pid();
        assert!(c.job.is_some(), "job object set up");
        c.close_job();
        assert!(wait_gone(pid, Duration::from_secs(5)), "the job's kill-on-close took it down");
        assert!(c.has_exited());
    }

    #[test]
    fn process_launcher_passes_the_daemon_pid() {
        let l = ProcessLauncher::daisy_app("daisy-app.exe");
        assert_eq!(l.args, [OsString::from(DAEMON_PID_ARG), OsString::from(std::process::id().to_string())]);
    }
}
