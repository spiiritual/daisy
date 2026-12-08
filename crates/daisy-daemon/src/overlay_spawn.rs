//! Starting `daisy-app` (the overlay UI) while a game is connected and no UI is, and making sure it never outlives
//! the daemon: the child is created suspended, put in a kill-on-close Job Object and only then resumed, so Windows
//! kills it even if the daemon crashes. Crashes are retried with a doubling back-off per game session
//! ([`SuperviseOptions`]); a launch error waits for the next game session.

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
    /// `daisy-app.exe --daemon-pid <ours>`.
    pub fn daisy_app(exe: impl Into<PathBuf>) -> Self {
        Self { exe: exe.into(), args: vec![DAEMON_PID_ARG.into(), std::process::id().to_string().into()] }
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
    /// Always `Some` from [`JobChild::spawn`]; `None` once [`JobChild::close_job`] ran.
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

/// Resume the threads of `pid`, created with `CREATE_SUSPENDED` (`Child` doesn't keep the main thread's handle, so it
/// is found in a thread snapshot).
fn resume_suspended(pid: u32) -> io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
    // SAFETY: the snapshot and thread handles are checked, then owned (closed exactly once) by `OwnedHandle`;
    // THREADENTRY32 is plain data, zeroed with its `dwSize` set as the API requires.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snap = OwnedHandle::from_raw_handle(snap);
        let raw = snap.as_raw_handle();
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed = 0;
        let mut more = Thread32First(raw, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                let t = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if t.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let t = OwnedHandle::from_raw_handle(t);
                if ResumeThread(t.as_raw_handle()) == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                resumed += 1;
            }
            more = Thread32Next(raw, &mut entry) != 0;
        }
        if resumed == 0 {
            return Err(io::Error::new(io::ErrorKind::NotFound, "the suspended process has no thread to resume"));
        }
    }
    Ok(())
}

impl JobChild {
    /// Start `exe args…` suspended, put it in a fresh kill-on-close job and only then let it run. Fails closed: on any
    /// error nothing is left running.
    pub fn spawn(exe: &Path, args: &[OsString]) -> io::Result<Self> {
        use std::os::windows::process::CommandExt;
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // Below the game, so the overlay's start-up and idle work never compete with it.
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        let job = Job::kill_on_close()?;
        let mut child = std::process::Command::new(exe)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED | BELOW_NORMAL_PRIORITY_CLASS)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        if let Err(e) = job.assign(&child).and_then(|()| resume_suspended(child.id())) {
            tracing::error!(error = %e, "cannot put daisy-app in its kill-on-close job; terminating it");
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        Ok(Self { child, job: Some(job) })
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
    /// How long after a game connects before daisy-app is started, so its GPU/CPU start-up stays out of the game's
    /// loading screen. An overlay request from the game starts it at once.
    pub launch_delay: Duration,
    /// On stop: how long the child gets to quit on its own before it is killed.
    pub grace: Duration,
    /// Relaunches after the child died on its own, per game session (reset by a child that lived `healthy_after`).
    pub max_restarts: u32,
    /// Wait before the first relaunch; doubled for each further one (1 s, 2 s, 4 s…).
    pub backoff: Duration,
    /// A child that ran this long before exiting was healthy: its exit doesn't count against the next ones.
    pub healthy_after: Duration,
}

impl Default for SuperviseOptions {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(250),
            settle: Duration::from_millis(1500),
            launch_delay: Duration::from_secs(3),
            grace: Duration::from_secs(3),
            max_restarts: 3,
            backoff: Duration::from_secs(1),
            healthy_after: Duration::from_secs(30),
        }
    }
}

/// A game connection is open right now.
fn game_running(state: &AppState) -> bool {
    state.game_served() && state.game_idle_since().is_none()
}

/// Keep the overlay UI running while a game is, until `stop` turns `true` (or its sender goes); then let it quit (it
/// was started with [`DAEMON_PID_ARG`], so it does when the control pipe closes) and kill what is left.
pub async fn supervise(state: Arc<AppState>, launcher: Arc<dyn OverlayLauncher>, mut stop: watch::Receiver<bool>, opts: SuperviseOptions) {
    use tokio::time::Instant;
    let start = Instant::now();
    // Our child and when it was started.
    let mut child: Option<(Box<dyn OverlayChild>, Instant)> = None;
    // Relaunches after exits in this game session, the earliest the next may happen, and whether we stopped trying
    // (until the next game session).
    let mut restarts = 0u32;
    let mut not_before: Option<Instant> = None;
    let mut gave_up = false;
    let mut was_running = false;
    // When the current game session started.
    let mut running_since: Option<Instant> = None;
    loop {
        if *stop.borrow() {
            break;
        }
        let running = game_running(&state);
        if running && !was_running && (restarts > 0 || gave_up) {
            tracing::info!("a new game session; daisy-app may be started again");
            restarts = 0;
            not_before = None;
            gave_up = false;
        }
        if running && !was_running {
            running_since = Some(Instant::now());
        }
        was_running = running;
        if let Some((c, since)) = child.as_mut() {
            if c.has_exited() {
                let lived = since.elapsed();
                tracing::warn!(pid = c.pid(), lived_ms = lived.as_millis() as u64, "daisy-app exited");
                child = None;
                if lived >= opts.healthy_after {
                    restarts = 0;
                }
                if restarts >= opts.max_restarts {
                    tracing::error!(restarts, "daisy-app keeps exiting; not starting it again until the next game");
                    gave_up = true;
                } else {
                    let wait = opts.backoff.saturating_mul(1u32 << restarts.min(16));
                    restarts += 1;
                    not_before = Some(Instant::now() + wait);
                    tracing::info!(restart = restarts, wait_ms = wait.as_millis() as u64, "restarting daisy-app after a pause");
                }
            }
        }
        let want = child.is_none()
            && !gave_up
            && start.elapsed() >= opts.settle
            && not_before.is_none_or(|t| Instant::now() >= t)
            && running
            && (running_since.is_some_and(|t| t.elapsed() >= opts.launch_delay) || state.overlay_show_pending())
            && state.control_clients() == 0;
        if want {
            not_before = None;
            match launcher.launch() {
                Ok(c) => {
                    tracing::info!(pid = c.pid(), restarts, "started daisy-app (the overlay)");
                    child = Some((c, Instant::now()));
                }
                Err(e) => {
                    tracing::error!(error = %e, "cannot start daisy-app; the overlay UI won't show until the next game");
                    gave_up = true;
                }
            }
        }
        tokio::select! {
            r = stop.changed() => if r.is_err() { break },
            _ = tokio::time::sleep(opts.poll) => {}
        }
    }
    if let Some((mut c, _)) = child {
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
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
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

    /// A child's flags: (exited on its own, killed).
    type Flags = Arc<(AtomicBool, AtomicBool)>;

    #[derive(Default)]
    struct Fake {
        launches: AtomicU32,
        last: Mutex<Option<Flags>>,
    }

    struct FakeChild(Flags);

    impl OverlayChild for FakeChild {
        fn pid(&self) -> u32 {
            42
        }
        fn has_exited(&mut self) -> bool {
            self.0 .0.load(SeqCst) || self.0 .1.load(SeqCst)
        }
        fn kill(&mut self) {
            self.0 .1.store(true, SeqCst);
        }
    }

    impl OverlayLauncher for Fake {
        fn launch(&self) -> io::Result<Box<dyn OverlayChild>> {
            self.launches.fetch_add(1, SeqCst);
            let flags = Flags::default();
            *self.last.lock().unwrap() = Some(flags.clone());
            Ok(Box::new(FakeChild(flags)))
        }
    }

    impl Fake {
        fn launches(&self) -> u32 {
            self.launches.load(SeqCst)
        }
        fn last(&self) -> Flags {
            self.last.lock().unwrap().clone().expect("launched")
        }
        /// The last child exits by itself.
        fn crash(&self) {
            self.last().0.store(true, SeqCst);
        }
    }

    fn opts() -> SuperviseOptions {
        SuperviseOptions {
            poll: Duration::from_millis(5),
            settle: Duration::ZERO,
            launch_delay: Duration::ZERO,
            grace: Duration::from_millis(60),
            max_restarts: 1,
            backoff: Duration::from_millis(5),
            healthy_after: Duration::from_secs(3600),
        }
    }

    async fn sleep_ms(ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

    /// `supervise` running in the background.
    struct Supervisor {
        stop: watch::Sender<bool>,
        task: tokio::task::JoinHandle<()>,
    }

    fn start(st: &Arc<AppState>, launcher: Arc<dyn OverlayLauncher>, o: SuperviseOptions) -> Supervisor {
        let (stop, rx) = watch::channel(false);
        Supervisor { stop, task: tokio::spawn(supervise(st.clone(), launcher, rx, o)) }
    }

    impl Supervisor {
        async fn join(self) {
            tokio::time::timeout(Duration::from_secs(2), self.task).await.unwrap().unwrap();
        }
        async fn stop(self) {
            self.stop.send(true).unwrap();
            self.join().await;
        }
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
        let fake = Arc::new(Fake::default());
        let sup = start(&st, fake.clone(), opts());
        sleep_ms(60).await;
        assert_eq!(fake.launches(), 0, "no game yet");

        let game = st.game_connection();
        sleep_ms(60).await;
        assert_eq!(fake.launches(), 1);
        sleep_ms(60).await;
        assert_eq!(fake.launches(), 1, "one is enough");

        // It crashes while the game runs: restarted once (max_restarts 1), then given up on.
        fake.crash();
        sleep_ms(60).await;
        assert_eq!(fake.launches(), 2);
        fake.crash();
        sleep_ms(60).await;
        assert_eq!(fake.launches(), 2, "gave up");
        drop(game);
        sup.stop().await;
    }

    #[tokio::test]
    async fn waits_out_the_game_loading_screen_unless_the_game_asks_for_the_overlay() {
        let st = state();
        let fake = Arc::new(Fake::default());
        let sup = start(&st, fake.clone(), SuperviseOptions { launch_delay: Duration::from_millis(200), ..opts() });
        let game = st.game_connection();
        sleep_ms(100).await;
        assert_eq!(fake.launches(), 0, "still inside the launch delay");
        sleep_ms(200).await;
        assert_eq!(fake.launches(), 1, "started once the delay passed");
        sup.stop().await;
        drop(game);

        // A new supervisor: the game asks for the overlay right away, so the delay is skipped.
        let st = state();
        let fake = Arc::new(Fake::default());
        let sup = start(&st, fake.clone(), SuperviseOptions { launch_delay: Duration::from_secs(60), ..opts() });
        let _game = st.game_connection();
        sleep_ms(50).await;
        assert_eq!(fake.launches(), 0);
        st.keep_show_request(daisy_ipc::DaemonEvent::OverlayShowRequested { section: 0, game_pid: None });
        sleep_ms(50).await;
        assert_eq!(fake.launches(), 1, "an overlay request starts it at once");
        sup.stop().await;
    }

    #[tokio::test]
    async fn restarts_back_off_and_a_new_game_resets_the_budget() {
        let st = state();
        let fake = Arc::new(Fake::default());
        let sup = start(&st, fake.clone(), SuperviseOptions { max_restarts: 2, backoff: Duration::from_millis(150), ..opts() });
        let game = st.game_connection();
        sleep_ms(60).await;
        assert_eq!(fake.launches(), 1);

        // First crash: back after 150 ms, not before.
        fake.crash();
        sleep_ms(50).await;
        assert_eq!(fake.launches(), 1, "still backing off");
        sleep_ms(250).await;
        assert_eq!(fake.launches(), 2);
        // Second crash: 300 ms this time.
        fake.crash();
        sleep_ms(180).await;
        assert_eq!(fake.launches(), 2, "the pause doubled");
        sleep_ms(400).await;
        assert_eq!(fake.launches(), 3);
        // Third crash: out of restarts for this game.
        fake.crash();
        sleep_ms(800).await;
        assert_eq!(fake.launches(), 3, "gave up for this game");

        // The game closes and another starts: a fresh budget, started at once.
        drop(game);
        sleep_ms(30).await;
        let _game = st.game_connection();
        sleep_ms(60).await;
        assert_eq!(fake.launches(), 4, "a new game session starts it again");
        sup.stop().await;
    }

    #[tokio::test]
    async fn a_child_that_lived_long_enough_does_not_use_up_the_budget() {
        let st = state();
        let fake = Arc::new(Fake::default());
        // Every child counts as healthy: no exit is held against the next one.
        let sup = start(&st, fake.clone(), SuperviseOptions { max_restarts: 1, healthy_after: Duration::ZERO, ..opts() });
        let _game = st.game_connection();
        sleep_ms(60).await;
        for n in 2..=4 {
            fake.crash();
            sleep_ms(80).await;
            assert_eq!(fake.launches(), n);
        }
        sup.stop().await;
    }

    #[tokio::test]
    async fn a_child_that_does_not_quit_is_killed_at_stop_and_a_polite_one_is_not() {
        for polite in [false, true] {
            let st = state();
            let fake = Arc::new(Fake::default());
            let _game = st.game_connection();
            let sup = start(&st, fake.clone(), opts());
            sleep_ms(60).await;
            let flags = fake.last();
            if polite {
                sup.stop.send(true).unwrap();
                // What daisy-app does when the control pipe closes.
                flags.0.store(true, SeqCst);
            } else {
                drop(sup.stop); // the sender going away counts as a stop
            }
            tokio::time::timeout(Duration::from_secs(2), sup.task).await.unwrap().unwrap();
            assert_eq!(flags.1.load(SeqCst), !polite, "killed after the grace period only if it didn't quit");
        }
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
            sleep_ms(5).await;
        }
        let _game = st.game_connection();
        let sup = start(&st, fake.clone(), opts());
        sleep_ms(60).await;
        assert_eq!(fake.launches(), 0, "the user's own daisy-app is connected");
        drop(client);
        sleep_ms(60).await;
        assert_eq!(fake.launches(), 1, "started once the UI went away");
        sup.stop().await;
    }

    #[tokio::test]
    async fn a_launch_error_is_not_retried() {
        struct Broken(AtomicU32);
        impl OverlayLauncher for Broken {
            fn launch(&self) -> io::Result<Box<dyn OverlayChild>> {
                self.0.fetch_add(1, SeqCst);
                Err(io::Error::from(io::ErrorKind::NotFound))
            }
        }
        let st = state();
        let broken = Arc::new(Broken(AtomicU32::new(0)));
        let _game = st.game_connection();
        let sup = start(&st, broken.clone(), opts());
        sleep_ms(60).await;
        sup.stop().await;
        assert_eq!(broken.0.load(SeqCst), 1);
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

    /// `cmd.exe /c <args>`.
    fn cmd(args: &[&str]) -> io::Result<JobChild> {
        let exe = std::env::var_os("ComSpec").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        let args: Vec<OsString> = ["/c"].iter().chain(args).map(OsString::from).collect();
        JobChild::spawn(&exe, &args)
    }

    const SLEEPER: &[&str] = &["ping", "-n", "30", "127.0.0.1"];

    #[test]
    fn a_real_child_dies_when_dropped() {
        let mut c = cmd(SLEEPER).unwrap();
        let pid = c.pid();
        assert!(!c.has_exited());
        assert!(!wait_gone(pid, Duration::from_millis(100)), "still running");
        drop(c);
        assert!(wait_gone(pid, Duration::from_secs(5)), "killed on drop");
    }

    #[test]
    fn a_real_child_is_resumed_after_joining_its_job() {
        // Created suspended: it can only exit by itself if it was resumed.
        let mut c = cmd(&["exit", "0"]).unwrap();
        assert!(c.job.is_some());
        assert!(wait_gone(c.pid(), Duration::from_secs(10)), "ran to completion");
        assert!(c.has_exited());
    }

    #[test]
    fn a_missing_exe_is_a_launch_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(JobChild::spawn(&dir.path().join("nope.exe"), &[]).is_err());
    }

    #[test]
    fn closing_the_job_kills_the_child_like_a_daemon_crash_would() {
        let mut c = cmd(SLEEPER).unwrap();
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
