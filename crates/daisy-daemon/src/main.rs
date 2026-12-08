//! daisy-daemon.exe: runs as `upc.exe` (from the Zero-Connect runtime folder, see `setup`) and serves the game's pipes
//! and the Daisy control pipe; run directly, it runs the subcommands in [`daisy_daemon::cli::USAGE`].
//!
//! Settings come from `DAISY_*` environment variables, falling back to the old `UPC_LITE_*` names.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{fmt, EnvFilter};
use daisy_daemon::account_choice::{self, AccountPrefs, OwnershipCache};
use daisy_daemon::accounts::{default_index_path, AccountStore, CredentialManager, StoredAccount};
use daisy_daemon::auth::{UbiServicesAuth, UBISERVICES_URL, UBI_APP_ID_CONNECT};
use daisy_daemon::cdn::CdnClient;
use daisy_daemon::{chat, club};
use daisy_daemon::cli::{AccountsCommand, Cli, Command, InstallArgs, ListenArgs, RunArgs, SetupAction, SetupArgs, USAGE};
use daisy_daemon::listen;
use daisy_daemon::commands::{self, CommandError, InstallOutcome};
use daisy_daemon::console::{ensure_console, StdioPrompter};
use daisy_daemon::dmx::{DmxClient, DmxDenuvoProvider, GameTicketProvider, OwnedGames, OwnedGamesProvider, OwnershipObserver, WarmDemux};
use daisy_daemon::overlay_method::OverlayMethodCache;
use daisy_daemon::launch_cache::{self, SessionCache, TokenCache};
use daisy_daemon::events::{ErrorInfo, Event, EventSink, NdjsonSink, TextSink};
use daisy_daemon::friends::{self, DmxFriendsProvider};
use daisy_daemon::games::{self, WindowsInstallRegistry};
use daisy_daemon::avatars::{self, CdnAvatarProvider, AVATAR_CDN_URL};
use daisy_daemon::handler::{AppState, AvatarProvider, LauncherDirFor, StubAvatarProvider};
use daisy_daemon::launch_gate::{self, WaitEvent};
use daisy_daemon::launcher_registry::WindowsLauncherRegistry;
use daisy_daemon::lifecycle::{wait_after_child_exit, wait_for_exit, DEFAULT_GRACE, DEFAULT_STARTUP_TIMEOUT};
use daisy_daemon::overlay_spawn;
use daisy_daemon::pipes::{self, PipeNames};
use daisy_daemon::proto::SIEGE_PRODUCT_ID;
use daisy_daemon::runtime::{self, LauncherKey};
use daisy_daemon::{env_var, env_var_os, library, verify, weblogin, webview_login};

/// The Millennium plugin recognises a Daisy build at the launcher's `upc.exe` path by this byte string; `#[used]`
/// keeps it through LTO and stripping.
#[used]
static LITE_MARKER: [u8; 18] = *b"UPC-LITE-MARKER-v1";

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// `friends`: how long to wait for more status pushes after the last one before listing, and at most in all.
const FRIENDS_SETTLE: Duration = Duration::from_secs(3);
const FRIENDS_LIMIT: Duration = Duration::from_secs(15);

/// After the game process `run` started exits, how long the pipes stay up in case it relaunched itself (a hand-off to
/// `UbisoftGameLauncher.exe` gets launcher mode's longer timeouts instead; see [`wait_after_child_exit`]).
const RELAUNCH_GRACE: Duration = Duration::from_secs(10);

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from))
}

fn open_log() -> Option<File> {
    let dir = env_var_os("LOG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("daisy")))?;
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join("daisy-daemon.log");
    if fs::metadata(&path).map(|m| m.len() > MAX_LOG_BYTES).unwrap_or(false) {
        let _ = fs::rename(&path, dir.join("daisy-daemon.old.log"));
    }
    OpenOptions::new().create(true).append(true).open(path).ok()
}

fn init_logging() {
    let level = env_var("LOG").unwrap_or_else(|| "info".into());
    // HTTP internals stay quiet even at trace, so request headers (tickets) never reach the log.
    let filter = EnvFilter::try_new(format!("{level},hyper=info,hyper_util=info,reqwest=info,rustls=info,h2=info"))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let file_layer = open_log().map(|f| fmt::layer().with_ansi(false).with_writer(Mutex::new(f)));
    let stderr_layer = cfg!(debug_assertions).then(|| fmt::layer().with_writer(std::io::stderr));
    tracing_subscriber::registry().with(filter).with(file_layer).with(stderr_layer).init();
}

fn session_id() -> Option<u32> {
    pipes::current_session_id().inspect_err(|e| tracing::error!(error = %e, "cannot determine Windows session id")).ok()
}

/// Hold a per-session named mutex for the life of the process; `false` if another daisy-daemon has it.
fn claim_single_instance(sid: u32) -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = format!("Local\\daisy-daemon-session-{sid}").encode_utf16().chain([0]).collect();
    // SAFETY: valid NUL-terminated name, default security; the handle is deliberately never closed.
    let h = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if h.is_null() {
        tracing::warn!(error = %std::io::Error::last_os_error(), "could not create single-instance mutex; continuing");
        return true;
    }
    // SAFETY: reads the calling thread's last-error value set by CreateMutexW.
    unsafe { GetLastError() != ERROR_ALREADY_EXISTS }
}

/// The demux client `DAISY_DMX_ADDR` asks for (production by default; `off` disables it).
fn dmx_from_env() -> Option<DmxClient> {
    match env_var("DMX_ADDR").as_deref() {
        Some("off") => {
            tracing::warn!(
                "demux disabled (DAISY_DMX_ADDR / UPC_LITE_DMX_ADDR = off): the game gets the launcher ticket and no Denuvo activation"
            );
            None
        }
        Some(addr) => match addr.rsplit_once(':').and_then(|(h, p)| Some((h, p.parse::<u16>().ok()?))) {
            Some((host, port)) => Some(DmxClient::tls(host, port)),
            None => {
                tracing::error!(%addr, "DAISY_DMX_ADDR / UPC_LITE_DMX_ADDR must be host:port or off; demux disabled");
                None
            }
        },
        None => Some(DmxClient::production()),
    }
}

/// Demux for one launch, if enabled: the game-ticket fetch (`InitRsp.8`) leaves its connection open for Denuvo.
fn warm_demux() -> Option<Arc<WarmDemux>> {
    dmx_from_env().map(|c| Arc::new(recording_overlay_methods(WarmDemux::new(c))))
}

/// [`warm_demux`] for a launch signed in with one of the stored `accounts`: what demux says such an account owns is
/// kept in the ownership cache (written then, during the launch; never by an idle listener).
fn warm_demux_recording(accounts: &[StoredAccount]) -> Option<Arc<WarmDemux>> {
    let demux = recording_overlay_methods(WarmDemux::new(dmx_from_env()?));
    let Some(cache) = daisy_daemon::data_dir().map(|d| OwnershipCache::in_dir(&d)) else { return Some(Arc::new(demux)) };
    let stored: Vec<String> = accounts.iter().map(|a| a.profile_id.clone()).collect();
    let observe: OwnershipObserver = Arc::new(move |profile: &str, products: &[u32]| {
        if !stored.iter().any(|p| p == profile) {
            return;
        }
        if let Err(e) = cache.record(profile, products) {
            tracing::warn!(error = %e, "cannot update the account ownership cache");
        }
    });
    Some(Arc::new(demux.with_ownership_observer(observe)))
}

/// Game tickets and Denuvo activation (`uplay_aux_ipc_pipe_`) through `demux`, with Denuvo tokens kept on disk across
/// launches; without demux, activation reports offline.
fn with_demux(mut state: AppState, demux: Option<&Arc<WarmDemux>>) -> AppState {
    if let Some(d) = demux {
        state = state.with_game_tickets(d.clone()).with_denuvo(Arc::new(DmxDenuvoProvider::warm(d.clone())));
    }
    match launch_cache::default_dir("activations") {
        Some(dir) => state.with_token_cache(Arc::new(TokenCache::new(dir))),
        None => state,
    }
}

/// Live friends and presence for the overlay, unless demux is disabled or `DAISY_FRIENDS=off`.
///
/// Demux keeps one live connection per account, and a new sign-in closes the older connection. So `friends_service`
/// connects only once the game's `InitReq` is answered: by then the Denuvo activation (`uplay_aux`), which reuses the
/// game-ticket connection, is over. A game that never sends `InitReq` still gets friends after
/// [`FRIENDS_START_FALLBACK`].
fn spawn_friends(state: &Arc<AppState>) {
    if let Some(f) = friends_after_init(state) {
        drop(tokio::spawn(f));
    }
    // Launcher mode and `run` serve one game per process: their session ends with the process (and `state.close()`
    // stops these with it).
    for f in chat_and_club_after_init(state) {
        state.spawn(f);
    }
}

/// [`spawn_friends`]'s work as a future (the listener owns it per game session); `None` when friends are off.
fn friends_after_init(state: &Arc<AppState>) -> Option<impl Future<Output = ()> + Send + 'static> {
    if env_var("FRIENDS").as_deref() == Some("off") {
        tracing::warn!("friends disabled (DAISY_FRIENDS / UPC_LITE_FRIENDS = off): the overlay shows no friends");
        return None;
    }
    let dmx = dmx_from_env()?;
    let state = state.clone();
    Some(async move {
        let waited = std::time::Instant::now();
        let initialized = tokio::time::timeout(FRIENDS_START_FALLBACK, state.wait_for_game_init()).await.is_ok();
        tracing::info!(initialized, waited_ms = waited.elapsed().as_millis() as u64, "friends: starting after the game's InitReq");
        friends::run(state, Arc::new(DmxFriendsProvider::new(dmx))).await;
    })
}

/// Friends start this long after the pipes even if no game sends `InitReq`.
const FRIENDS_START_FALLBACK: Duration = Duration::from_secs(90);

/// Chat (channels plus the live notification websocket) and the Club panel for a game session, as futures the
/// session owns (aborted with it). Like friends, neither touches the network before the game's `InitReq` is answered,
/// so they never compete with the launch or the Denuvo activation. Each is off when its backend is (see
/// [`app_state`]).
fn chat_and_club_after_init(state: &Arc<AppState>) -> Vec<std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'static>>> {
    let mut out: Vec<std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'static>>> = Vec::new();
    if state.chat().backend().is_some() {
        let st = state.clone();
        out.push(Box::pin(after_game_init(state, "chat", async move {
            chat::run(st, Arc::new(daisy_daemon::notifications::UbiNotifications::default())).await
        })));
    }
    if state.club().backend().is_some() {
        let st = state.clone();
        out.push(Box::pin(after_game_init(state, "club", club::run(st))));
    }
    out
}

/// `f`, once the game's `InitReq` has been answered (or after [`FRIENDS_START_FALLBACK`] if it never is).
fn after_game_init(state: &Arc<AppState>, what: &'static str, f: impl Future<Output = ()> + Send + 'static) -> impl Future<Output = ()> + Send + 'static {
    let state = state.clone();
    async move {
        let waited = std::time::Instant::now();
        let initialized = tokio::time::timeout(FRIENDS_START_FALLBACK, state.wait_for_game_init()).await.is_ok();
        tracing::info!(initialized, waited_ms = waited.elapsed().as_millis() as u64, "{what}: starting after the game's InitReq");
        drop(state);
        f.await
    }
}

/// UbiServices under the configured base URL and application id (`DAISY_UBI_URL`, `DAISY_UBI_APP_ID`).
fn ubiservices(product_id: u32) -> Arc<UbiServicesAuth> {
    let base = env_var("UBI_URL").unwrap_or_else(|| UBISERVICES_URL.into());
    let app_id = env_var("UBI_APP_ID").unwrap_or_else(|| UBI_APP_ID_CONNECT.into());
    tracing::info!(product_id, %app_id, "UbiServices application id");
    Arc::new(UbiServicesAuth::new(base, app_id))
}

/// Launcher mode's savegame root: see [`runtime::launcher_mode_save_root`].
fn launcher_mode_dir() -> Option<PathBuf> {
    let exe_dir = exe_dir();
    let original = exe_dir.as_deref().is_some_and(runtime::is_runtime_dir).then(original_ubisoft_dir).flatten();
    runtime::launcher_mode_save_root(env_var_os("LAUNCHER_DIR").map(PathBuf::from), exe_dir, original, daisy_daemon::data_dir())
}

/// `%ProgramFiles%\Daisy` (admin-only): where `setup` puts the runtime and its backup.
fn machine_root() -> Option<PathBuf> {
    runtime::machine_root(|k| std::env::var_os(k))
}

/// The Ubisoft Connect folder, even after `setup` pointed `InstallDir` at the runtime: from the machine backup, else
/// (no machine backup) a per-user backup's original or the standard folder if it has `savegames`. Read-only.
fn original_ubisoft_dir() -> Option<PathBuf> {
    let load = |dir: PathBuf| runtime::Backup::load(&dir.join(runtime::BACKUP_FILE)).ok().flatten();
    let backup = machine_root().and_then(load);
    let current = runtime::WindowsLauncherKey.read_install_dir().ok().flatten();
    let fallbacks = match backup {
        Some(_) => Vec::new(),
        None => runtime::launcher_dir_fallbacks(daisy_daemon::data_dir().and_then(load).as_ref(), |k| std::env::var_os(k)),
    };
    runtime::original_launcher_dir_or_fallback(current.as_deref(), backup.as_ref(), &fallbacks)
}

/// The shared pipe state for `product_id`: avatars as configured, saves under `launcher_dir/savegames/`.
fn app_state(auth: Arc<UbiServicesAuth>, product_id: u32, launcher_dir: Option<PathBuf>) -> AppState {
    let avatars: Arc<dyn AvatarProvider> = match env_var("AVATAR_URL").as_deref() {
        Some("off") => {
            tracing::warn!("avatars disabled (DAISY_AVATAR_URL / UPC_LITE_AVATAR_URL = off)");
            Arc::new(StubAvatarProvider)
        }
        url => {
            let p = CdnAvatarProvider::new(url.unwrap_or(AVATAR_CDN_URL));
            match daisy_daemon::data_dir() {
                Some(d) => Arc::new(p.with_disk_cache(d.join("avatars"), avatars::DISK_TTL)),
                None => Arc::new(p),
            }
        }
    };
    // The same UbiServices client resolves names for "add friend".
    let mut state = AppState::new(auth.clone(), avatars, product_id).with_profiles(auth);
    // Chat and the Club share one HTTP client; neither makes a request until the session's tasks start them.
    let web = Arc::new(daisy_daemon::ubiapi::UbiApi::default());
    match env_var("CHAT").as_deref() {
        Some("off") => tracing::warn!("chat disabled (DAISY_CHAT / UPC_LITE_CHAT = off)"),
        _ => state = state.with_chat(Arc::new(chat::ChannelService::new(web.clone()))),
    }
    match env_var("CLUB").as_deref() {
        Some("off") => tracing::warn!("Club disabled (DAISY_CLUB / UPC_LITE_CLUB = off)"),
        _ => state = state.with_club(Arc::new(club::UbiClub::new(web))),
    }
    if let Some(cache) = overlay_methods() {
        state = state.with_overlay_methods(cache);
    }
    match launcher_dir {
        Some(dir) => state.with_launcher_dir(dir),
        None => {
            tracing::warn!("cannot locate daisy-daemon's directory; the game gets no savegame directory");
            state
        }
    }
}

/// `<data dir>\overlay-injection.json`: what product configurations say about loading the in-game overlay.
fn overlay_methods() -> Option<OverlayMethodCache> {
    daisy_daemon::data_dir().map(|d| OverlayMethodCache::in_dir(&d))
}

/// Keep what each ownership list `demux` reads says about the overlay (during a launch only, like ownership).
fn recording_overlay_methods(demux: WarmDemux) -> WarmDemux {
    let Some(cache) = overlay_methods() else { return demux };
    demux.with_owned_games_observer(Arc::new(move |games: &OwnedGames| {
        if let Err(e) = cache.record(games) {
            tracing::warn!(error = %e, "cannot update the overlay injection cache");
        }
    }))
}

/// `library`'s ownership lists, also kept in the overlay injection cache (so the first launch already knows).
struct RecordingOwnedGames<'a> {
    inner: &'a dyn OwnedGamesProvider,
    cache: Option<OverlayMethodCache>,
}

#[async_trait::async_trait]
impl OwnedGamesProvider for RecordingOwnedGames<'_> {
    async fn owned_games(&self, session: &daisy_daemon::auth::AccountSession) -> Result<OwnedGames, daisy_daemon::dmx::DmxError> {
        let list = self.inner.owned_games(session).await?;
        if let Some(Err(e)) = self.cache.as_ref().map(|c| c.record(&list)) {
            tracing::warn!(error = %e, "library: cannot update the overlay injection cache");
        }
        Ok(list)
    }
}

/// Start the overlay UI (`daisy-app`) whenever a game is connected and no UI is, until `stop`. `None` when
/// `DAISY_OVERLAY=off` or there's no `daisy-app.exe` to start.
fn spawn_overlay(state: &Arc<AppState>, stop: watch::Receiver<bool>) -> Option<JoinHandle<()>> {
    let launcher = overlay_launcher()?;
    Some(tokio::spawn(overlay_spawn::supervise(state.clone(), launcher, stop, overlay_spawn::SuperviseOptions::default())))
}

/// What starts `daisy-app`; `None` when `DAISY_OVERLAY=off` or there's no `daisy-app.exe` to start.
fn overlay_launcher() -> Option<Arc<dyn overlay_spawn::OverlayLauncher>> {
    if !overlay_spawn::overlay_enabled(env_var("OVERLAY").as_deref()) {
        tracing::warn!("overlay UI disabled (DAISY_OVERLAY = off): daisy-app is not started");
        return None;
    }
    let Some(exe) = overlay_spawn::locate_app(env_var_os("APP_EXE"), exe_dir().as_deref()) else {
        tracing::warn!("no daisy-app.exe next to daisy-daemon (or DAISY_APP_EXE); the overlay UI won't start by itself");
        return None;
    };
    Some(Arc::new(overlay_spawn::ProcessLauncher::daisy_app(exe)))
}

/// The pipe server and overlay supervisor for one launch.
struct Serving {
    state: Arc<AppState>,
    stop: watch::Sender<bool>,
    overlay: Option<JoinHandle<()>>,
    server: JoinHandle<std::io::Result<()>>,
}

/// Why serving ends: the pipe server task finished on its own, or we decided to exit.
enum Ended {
    Server(Result<std::io::Result<()>, JoinError>),
    Exit(ExitCode),
}

impl Serving {
    fn start(state: AppState, sid: u32, bind_stub_pipes: bool) -> Self {
        let state = Arc::new(state);
        spawn_friends(&state);
        let (stop, stop_rx) = watch::channel(false);
        let overlay = spawn_overlay(&state, stop_rx.clone());
        let server = tokio::spawn(pipes::serve_all(PipeNames::for_session(sid), state.clone(), stop_rx, bind_stub_pipes));
        Self { state, stop, overlay, server }
    }

    /// Stop the pipes, then give the overlay supervisor time to let daisy-app quit (or kill it).
    async fn finish(self, ended: Ended) -> ExitCode {
        let _ = self.stop.send(true);
        let code = match ended {
            Ended::Exit(code) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), self.server).await;
                Ok(code)
            }
            // The server task is finished; its handle must not be awaited again.
            Ended::Server(r) => Err(r),
        };
        if let Some(task) = self.overlay {
            let grace = overlay_spawn::SuperviseOptions::default().grace + Duration::from_secs(1);
            let _ = tokio::time::timeout(grace, task).await;
        }
        code.unwrap_or_else(|r| match r {
            Ok(Ok(())) => {
                tracing::info!("pipe server stopped");
                ExitCode::SUCCESS
            }
            Ok(Err(e)) => {
                tracing::error!(error = %e, "pipe server failed");
                ExitCode::FAILURE
            }
            Err(e) => {
                tracing::error!(error = %e, "pipe server panicked");
                ExitCode::FAILURE
            }
        })
    }
}

/// Launcher mode: serve the pipes until the game is gone.
async fn run(cli: Cli, sid: u32) -> ExitCode {
    let product_id = cli.uplay_id.unwrap_or(SIEGE_PRODUCT_ID);
    let state = app_state(ubiservices(product_id), product_id, launcher_mode_dir());
    let mut s = Serving::start(with_demux(state, warm_demux().as_ref()), sid, cli.bind_stub_pipes);
    let ended = tokio::select! {
        r = &mut s.server => Ended::Server(r),
        reason = wait_for_exit(&s.state, DEFAULT_GRACE, DEFAULT_STARTUP_TIMEOUT, Duration::from_secs(1)) => {
            tracing::info!(?reason, "exiting");
            Ended::Exit(ExitCode::SUCCESS)
        }
        // `Ok(())` only: if the console handler can't be registered (windowless build), this branch is disabled
        // rather than firing at once.
        Ok(()) = tokio::signal::ctrl_c() => {
            tracing::info!("Ctrl+C; exiting");
            Ended::Exit(ExitCode::SUCCESS)
        }
    };
    s.finish(ended).await
}

/// `run <product_id>`: find the game and account locally, bind the pipes and start the game at once; sign in (a cached
/// session, else the remember-me ticket) and fetch the demux ticket meanwhile, while the game starts up. `game_start`
/// is granted without waiting; the game's `InitReq` waits for the session. Exits when the game is gone.
async fn run_game(args: RunArgs, sid: u32) -> ExitCode {
    let t0 = std::time::Instant::now();
    let ms = move || t0.elapsed().as_millis() as u64;
    let Some(store) = account_store() else { return ExitCode::FAILURE };
    let target = match commands::resolve_run(&args, &store, &WindowsInstallRegistry) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "run: cannot start the game");
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let profile_id = target.account.profile_id.clone();
    tracing::info!(product_id = target.product_id, account = %profile_id, exe = %target.executable.display(), ms = ms(), "run: resolved locally");
    let save_root = commands::run_launcher_dir(
        env_var_os("LAUNCHER_DIR").map(PathBuf::from),
        original_ubisoft_dir(),
        daisy_daemon::data_dir(),
        &profile_id,
        target.product_id,
    );
    if let Err(e) = pause_listener(sid).await {
        tracing::error!(error = %e, "run: cannot start the game");
        eprintln!("error: {e}");
        return ExitCode::FAILURE;
    }
    let auth = ubiservices(target.product_id);
    let demux = warm_demux_recording(std::slice::from_ref(&target.account));
    // A slow refresh plus a demux retry must not time `InitReq` out into an empty account.
    let state = with_demux(app_state(auth.clone(), target.product_id, save_root), demux.as_ref())
        .with_init_timeout(RUN_INIT_TIMEOUT)
        .expect_session(profile_id);
    let mut s = Serving::start(state, sid, args.bind_stub_pipes);
    tracing::info!(ms = ms(), "run: pipes up");

    // Sign-in and the demux ticket run alongside the game's start-up. `signed_in` turns `Some(false)` when it fails,
    // panics or ends without a session (the guard), and the game is then stopped rather than left running signed out.
    let (signed_in_tx, signed_in) = watch::channel(None::<bool>);
    {
        let (account, product_id) = (target.account.clone(), target.product_id);
        let guard = SignInGuard { state: s.state.clone(), result: signed_in_tx };
        tokio::spawn(async move {
            let cache = launch_cache::default_dir("sessions").map(SessionCache::new);
            let tickets = demux.as_ref().map(|d| d.as_ref() as &dyn GameTicketProvider);
            match commands::authenticate_run(&store, auth.as_ref(), &account, product_id, tickets, cache.as_ref()).await {
                Ok((session, source)) => {
                    tracing::info!(?source, has_game_ticket = session.game_ticket.is_some(), ms = ms(), "run: signed in");
                    guard.state.set_session(session);
                    guard.result.send_replace(Some(true));
                }
                Err(e) => {
                    tracing::error!(error = %e, ms = ms(), "run: sign-in failed; stopping the game");
                    eprintln!("error: {e}");
                    // The guard reports the failure when it drops, right here.
                }
            }
        });
    }

    // Like the real upc.exe: hand the game to UbisoftGameLauncher.exe, which does the game_start handshake and starts
    // it. Only without one is the game's exe started directly.
    let game_launcher = game_launcher();
    let wait_event = game_launcher.as_ref().and_then(|_| wait_event()).map(Arc::new);
    let plan = commands::plan_launch(&target, game_launcher.as_deref(), wait_event.as_deref().map(WaitEvent::value));
    tracing::info!(
        program = %plan.program.display(),
        via_game_launcher = plan.via_game_launcher,
        wait_handle = ?wait_event.as_deref().map(WaitEvent::value),
        "run: starting"
    );
    // The game starter blocks on the wait handle right before it creates the game process: release it once the
    // game_start grant has gone out, as upc.exe does. Without this it waits forever.
    if let Some(event) = wait_event.clone() {
        launch_gate::release_on_grant(s.state.clone(), event);
    }
    let mut child = match tokio::process::Command::new(&plan.program).args(&plan.args).current_dir(&plan.current_dir).spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, program = %plan.program.display(), "run: cannot start the game");
            eprintln!("error: cannot start {}: {e}", plan.program.display());
            return s.finish(Ended::Exit(ExitCode::FAILURE)).await;
        }
    };
    let child_pid = child.id();
    tracing::info!(pid = ?child_pid, ms = ms(), "run: game started");
    {
        let state = s.state.clone();
        tokio::spawn(async move {
            state.wait_start_granted().await;
            tracing::info!(ms = ms(), "run: game_start granted");
        });
    }

    let ended = tokio::select! {
        r = &mut s.server => Ended::Server(r),
        () = sign_in_failed(signed_in.clone()) => {
            // Still our child: its descendants (the game it started) can be found by parent pid.
            let tree: Vec<u32> = child_pid.map(launch_gate::descendants).unwrap_or_default();
            if let Err(e) = child.start_kill() {
                tracing::debug!(error = %e, "run: the game starter had already exited");
            }
            let _ = child.wait().await;
            stop_signed_out_game(&s.state, tree);
            Ended::Exit(ExitCode::FAILURE)
        }
        status = child.wait() => {
            tracing::info!(?status, "run: game process exited; waiting in case it relaunched itself or handed off to the launcher");
            tokio::select! {
                r = &mut s.server => Ended::Server(r),
                () = sign_in_failed(signed_in.clone()) => {
                    stop_signed_out_game(&s.state, Vec::new());
                    Ended::Exit(ExitCode::FAILURE)
                }
                reason = wait_after_child_exit(&s.state, RELAUNCH_GRACE, DEFAULT_GRACE, DEFAULT_STARTUP_TIMEOUT, Duration::from_millis(500)) => {
                    tracing::info!(?reason, "run: exiting");
                    Ended::Exit(ExitCode::SUCCESS)
                }
                Ok(()) = tokio::signal::ctrl_c() => Ended::Exit(ExitCode::SUCCESS),
            }
        }
        reason = wait_for_exit(&s.state, DEFAULT_GRACE, DEFAULT_STARTUP_TIMEOUT, Duration::from_secs(1)) => {
            tracing::info!(?reason, "run: game pipes idle; exiting");
            Ended::Exit(ExitCode::SUCCESS)
        }
        Ok(()) = tokio::signal::ctrl_c() => {
            tracing::info!("Ctrl+C; exiting");
            Ended::Exit(ExitCode::SUCCESS)
        }
    };
    let code = s.finish(ended).await;
    // A sign-in that failed after the game was gone still makes the exit code say so.
    if *signed_in.borrow() == Some(false) {
        ExitCode::FAILURE
    } else {
        code
    }
}

/// `InitReq`'s wait for `run`'s background sign-in (launcher mode keeps [`daisy_daemon::handler::DEFAULT_INIT_TIMEOUT`]).
const RUN_INIT_TIMEOUT: Duration = Duration::from_secs(45);

/// Reports `run`'s background sign-in as failed (and releases `InitReq` waiters) unless it set a session: on an error,
/// a panic, or the task ending any other way.
struct SignInGuard {
    state: Arc<AppState>,
    result: watch::Sender<Option<bool>>,
}

impl Drop for SignInGuard {
    fn drop(&mut self) {
        if self.result.borrow().is_none() {
            self.result.send_replace(Some(false));
            self.state.fail_login();
        }
    }
}

/// The listener's game sessions: what `run` does for a game started elsewhere (Steam, a shortcut). With stored
/// accounts it signs in at once (the DPAPI session cache, else the remember-me ticket) and fetches the demux ticket
/// while the game's `InitReq` waits, trying the accounts in [`account_choice::candidates`] order (the one `prewarm`
/// named, the game's `accounts prefer` for `steam_id` then for every Steam account, the default if it owns the game,
/// other owners, the rest) until demux gives one a game ticket. Without any it serves like launcher mode: a
/// `game_start` signs in with its Steam ticket; a game that connects directly is answered at once, signed out,
/// rather than left waiting.
///
/// Nothing is read from disk until a game connects: the preferences and the ownership cache are read in `start`.
struct ListenSessions {
    steam_id: Option<String>,
}

impl ListenSessions {
    /// Who to try, best first; empty with no stored accounts.
    fn sign_in_order<S: daisy_daemon::accounts::SecretStore>(
        &self,
        store: &AccountStore<S>,
        req: &listen::SessionRequest,
    ) -> Result<Vec<account_choice::Candidate>, daisy_daemon::accounts::AccountError> {
        let accounts = store.list()?;
        if accounts.is_empty() {
            return Ok(Vec::new());
        }
        let requested = req.account.as_deref().and_then(|sel| {
            store
                .resolve(Some(sel))
                .inspect_err(|e| tracing::warn!(error = %e, "listen: the requested account isn't stored; choosing one"))
                .ok()
        });
        let data = daisy_daemon::data_dir();
        let preferred = data.as_deref().map_or_else(Vec::new, |d| {
            AccountPrefs::in_dir(d).preferred(req.product_id, self.steam_id.as_deref()).unwrap_or_else(|e| {
                tracing::warn!(error = %e, "listen: cannot read the game account preferences; ignoring them");
                Vec::new()
            })
        });
        let ownership = data.as_deref().map(|d| OwnershipCache::in_dir(d).load()).unwrap_or_default();
        let requested = requested.map(|a| a.profile_id);
        Ok(account_choice::candidates(&accounts, req.product_id, requested.as_deref(), &preferred, &ownership))
    }
}

impl listen::SessionFactory for ListenSessions {
    fn start(&self, req: &listen::SessionRequest) -> listen::SessionParts {
        let t0 = std::time::Instant::now();
        let product_id = req.product_id;
        let auth = ubiservices(product_id);
        let mut tasks = tokio::task::JoinSet::new();
        let store = default_index_path().map(|p| AccountStore::new(p, CredentialManager));
        let order = store.as_ref().map(|s| self.sign_in_order(s, req));
        let state = match (store, order) {
            (Some(store), Some(Ok(order))) if !order.is_empty() => {
                let accounts: Vec<StoredAccount> = order.iter().map(|c| c.account.clone()).collect();
                let first = accounts[0].profile_id.clone();
                let demux = warm_demux_recording(&accounts);
                // Saves go where the account that ends up signed in has them.
                let (env_dir, original, data) = (env_var_os("LAUNCHER_DIR").map(PathBuf::from), original_ubisoft_dir(), daisy_daemon::data_dir());
                let save_root: LauncherDirFor =
                    Arc::new(move |profile: &str| commands::run_launcher_dir(env_dir.clone(), original.clone(), data.clone(), profile, product_id));
                let state = with_demux(app_state(auth.clone(), product_id, save_root(&first)), demux.as_ref())
                    .with_launcher_dir_for(save_root)
                    .with_init_timeout(RUN_INIT_TIMEOUT)
                    .expect_session(first);
                let state = Arc::new(state);
                let tried: Vec<String> = order.iter().map(|c| format!("{} ({:?})", c.account.profile_id, c.reason)).collect();
                tracing::info!(product_id, steam_id = ?self.steam_id, order = ?tried, trigger = ?req.trigger, "listen: signing in");
                // Reports the sign-in as failed (releasing `InitReq`) unless it set a session, however the task ends.
                let guard = SignInGuard { state: state.clone(), result: watch::channel(None).0 };
                tasks.spawn(async move {
                    let cache = launch_cache::default_dir("sessions").map(SessionCache::new);
                    let tickets = demux.as_ref().map(|d| d.as_ref() as &dyn GameTicketProvider);
                    match commands::authenticate_candidates(&store, auth.as_ref(), &accounts, product_id, tickets, cache.as_ref()).await {
                        Ok(chosen) => {
                            let ms = t0.elapsed().as_millis() as u64;
                            let has_game_ticket = chosen.session.game_ticket.is_some();
                            tracing::info!(source = ?chosen.source, account = %chosen.account.profile_id, has_game_ticket, ms, "listen: signed in");
                            guard.state.set_session(chosen.session);
                            guard.result.send_replace(Some(true));
                        }
                        // Every stored account failed (all remember-me tickets expired, say): a game started from Steam
                        // still signs in with its Steam ticket, as without stored accounts.
                        Err(e) if guard.state.fall_back_to_steam() => {
                            tracing::warn!(error = %e, "listen: no stored account could sign in; using the game's Steam ticket");
                            // The Steam sign-in releases InitReq itself, signed in or not.
                            guard.result.send_replace(Some(true));
                        }
                        Err(e) => tracing::error!(error = %e, "listen: sign-in failed; the game is answered signed out"),
                    }
                });
                state
            }
            (store, order) => {
                match order {
                    Some(Err(e)) => tracing::warn!(error = %e, "listen: no stored account to sign in with"),
                    Some(Ok(_)) => tracing::warn!("listen: no stored account to sign in with; run `daisy-daemon login`"),
                    None if store.is_none() => tracing::warn!("listen: cannot locate the account index"),
                    None => {}
                }
                let state = Arc::new(with_demux(app_state(auth, product_id, launcher_mode_dir()), warm_demux().as_ref()));
                if req.trigger != listen::Trigger::GameStart {
                    state.fail_login();
                }
                state
            }
        };
        if let Some(f) = friends_after_init(&state) {
            tasks.spawn(f);
        }
        for f in chat_and_club_after_init(&state) {
            tasks.spawn(f);
        }
        listen::SessionParts { state, tasks, overlay: overlay_launcher() }
    }
}

/// `listen`: serve, or send one control request to the running listener.
fn listen_command(args: ListenArgs) -> ExitCode {
    let Some(sid) = session_id() else { return ExitCode::FAILURE };
    let ctl = listen::ctl_pipe_name(sid);
    let request = match args {
        ListenArgs::Serve { watch_pid, steam_id } => return serve_listener(sid, watch_pid, steam_id),
        ListenArgs::Stop { now: false } => listen::CtlCommand::Stop,
        ListenArgs::Stop { now: true } => listen::CtlCommand::StopNow,
        ListenArgs::Status => listen::CtlCommand::Status,
        ListenArgs::Prewarm { product_id, account } => listen::CtlCommand::Prewarm { product_id, account },
    };
    let is_stop = matches!(request, listen::CtlCommand::Stop | listen::CtlCommand::StopNow);
    let Some(r) = block_on(listen::send_ctl(&ctl, &request, Duration::from_secs(60))) else { return ExitCode::FAILURE };
    match r {
        Ok(None) => {
            println!("not running");
            // `--stop` with nothing to stop has done its job.
            exit(is_stop)
        }
        Ok(Some(reply)) => {
            println!("{reply}");
            exit(!reply.starts_with("err") && !reply.starts_with("busy"))
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn serve_listener(sid: u32, watch_pid: Option<u32>, steam_id: Option<String>) -> ExitCode {
    let _instance = match listen::claim_instance() {
        Ok(Some(h)) => h,
        Ok(None) => {
            tracing::info!("listen: a listener is already running in this session; exiting");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            tracing::error!(error = %e, "listen: cannot create the single-instance mutex");
            return ExitCode::FAILURE;
        }
    };
    let cfg = listen::ListenConfig::new(PipeNames::for_session(sid), listen::ctl_pipe_name(sid));
    let r = block_on(async move {
        tokio::select! {
            r = listen::listen(cfg, Arc::new(ListenSessions { steam_id }), watch_pid) => r,
            Ok(()) = tokio::signal::ctrl_c() => Ok(listen::ListenExit::Stopped),
        }
    });
    match r {
        Some(Ok(exit)) => {
            tracing::info!(?exit, "listen: exiting");
            ExitCode::SUCCESS
        }
        Some(Err(e)) => {
            tracing::error!(error = %e, "listen: stopped on an error");
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
        None => ExitCode::FAILURE,
    }
}

/// How long `run` waits for a busy listener (a game session in its post-game grace, or taking its pipes back).
const PAUSE_WAIT: Duration = Duration::from_secs(90);

/// A dormant listener holds the game pipes: ask it to let go of them for this process (`run`); it takes them back
/// when this process exits, crash or not. A busy listener (a game session, which ends at most `DEFAULT_GRACE` after
/// its game) is asked again every second for up to [`PAUSE_WAIT`]. `Err` when it still can't.
async fn pause_listener(sid: u32) -> Result<(), String> {
    let pause = listen::CtlCommand::Pause { pid: std::process::id() };
    let deadline = tokio::time::Instant::now() + PAUSE_WAIT;
    let mut waiting = false;
    loop {
        match listen::send_ctl(&listen::ctl_pipe_name(sid), &pause, Duration::from_secs(10)).await {
            Ok(None) => return Ok(()),
            Ok(Some(reply)) if reply.starts_with("ok") => {
                tracing::info!(waited = waiting, "run: the listener let go of the game pipes until this process exits");
                return Ok(());
            }
            Ok(Some(reply)) if reply.starts_with("busy") && tokio::time::Instant::now() < deadline => {
                if !waiting {
                    tracing::info!(%reply, wait_s = PAUSE_WAIT.as_secs(), "run: the Daisy listener is busy; waiting for it to give up the game pipes");
                    eprintln!("Waiting for the Daisy listener to finish its game session…");
                    waiting = true;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Ok(Some(reply)) => return Err(format!("the Daisy listener can't give up the game pipes: {reply}")),
            Err(e) => {
                // Binding will say whether the pipes are really taken.
                tracing::warn!(error = %e, "run: the listener did not answer a pause request");
                return Ok(());
            }
        }
    }
}

/// Launcher mode while a listener holds the pipes: if it is dormant or already serving this product, it serves the
/// game, so this `upc.exe` has nothing to do.
fn listener_serving(sid: u32, product_id: u32) -> bool {
    let status = block_on(listen::send_ctl(&listen::ctl_pipe_name(sid), &listen::CtlCommand::Status, Duration::from_secs(2)));
    matches!(status, Some(Ok(Some(s))) if listen::serves_product(&s, product_id))
}

/// Resolves once `run`'s sign-in has failed; never if it succeeds.
async fn sign_in_failed(mut rx: watch::Receiver<Option<bool>>) {
    let failed = matches!(rx.wait_for(|r| r.is_some()).await.map(|r| *r), Ok(Some(false)));
    if !failed {
        std::future::pending::<()>().await;
    }
}

/// Stop the game processes of a launch whose sign-in failed: `tree` (the game starter's descendants) and every
/// process that identified itself as the game on our pipes.
fn stop_signed_out_game(state: &AppState, tree: Vec<u32>) {
    let mut pids = tree;
    pids.extend(state.game_pids_seen());
    pids.sort_unstable();
    pids.dedup();
    for pid in &pids {
        match launch_gate::terminate(*pid) {
            Ok(()) => tracing::warn!(pid, "run: stopped the game: it would have run signed out"),
            Err(e) => tracing::debug!(pid, error = %e, "run: could not stop a game process (already gone?)"),
        }
    }
    if pids.is_empty() {
        tracing::warn!("run: sign-in failed before the game started; stopped the game starter");
    }
}

/// `UbisoftGameLauncher.exe`: `DAISY_GAME_LAUNCHER` (a path, or `off` to start games directly), else the one next to
/// daisy-daemon (it sits at `upc.exe`'s path), else the one in the Ubisoft launcher's install directory.
fn game_launcher() -> Option<PathBuf> {
    match env_var_os("GAME_LAUNCHER") {
        Some(v) if v == "off" => {
            tracing::warn!("UbisoftGameLauncher.exe disabled (DAISY_GAME_LAUNCHER=off): starting the game directly");
            return None;
        }
        Some(v) => {
            let p = PathBuf::from(v);
            if p.is_file() {
                return Some(p);
            }
            tracing::warn!(path = %p.display(), "DAISY_GAME_LAUNCHER does not exist; looking in the usual places");
        }
        None => {}
    }
    let dirs: Vec<PathBuf> = exe_dir().into_iter().chain(games::ubisoft_launcher_dir()).chain(original_ubisoft_dir()).collect();
    let found = commands::find_game_launcher(&dirs);
    if found.is_none() {
        tracing::warn!(searched = ?dirs, "no UbisoftGameLauncher.exe found; starting the game directly");
    }
    found
}

/// The `-gamelauncher_wait_handle` event, like the real upc.exe passes; signalled once `game_start` is granted.
/// `DAISY_GAMELAUNCHER_WAIT_HANDLE=off` leaves the flag out (the game starter then starts the game without waiting).
fn wait_event() -> Option<WaitEvent> {
    if env_var("GAMELAUNCHER_WAIT_HANDLE").as_deref() == Some("off") {
        return None;
    }
    WaitEvent::new()
        .inspect_err(|e| tracing::warn!(error = %e, "cannot create the game starter's wait handle; leaving it out"))
        .ok()
}

fn account_store() -> Option<AccountStore<CredentialManager>> {
    let store = default_index_path().map(|path| AccountStore::new(path, CredentialManager));
    if store.is_none() {
        eprintln!("error: cannot locate %LOCALAPPDATA% for the account index");
    }
    store
}

/// `<data dir>\account-prefs.json`.
fn account_prefs() -> Option<AccountPrefs> {
    let prefs = daisy_daemon::data_dir().map(|d| AccountPrefs::in_dir(&d));
    if prefs.is_none() {
        eprintln!("error: cannot locate %LOCALAPPDATA% for the game account preferences");
    }
    prefs
}

fn report<T>(r: Result<T, impl std::fmt::Display>) -> Option<T> {
    r.inspect_err(|e| {
        tracing::error!(error = %e, "command failed");
        eprintln!("error: {e}");
    })
    .ok()
}

/// Run `f` to completion on a fresh runtime; `None` if the runtime can't start.
fn block_on<F: Future>(f: F) -> Option<F::Output> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .inspect_err(|e| tracing::error!(error = %e, "cannot start async runtime"))
        .ok()?;
    let out = rt.block_on(f);
    rt.shutdown_timeout(Duration::from_secs(1));
    Some(out)
}

fn exit(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_json<T: serde::Serialize + ?Sized>(v: &T) {
    println!("{}", commands::ascii_json(v));
}

/// `v` as one line of ASCII JSON with `--json`, else the text `text` makes of it.
fn print_as<T: serde::Serialize + ?Sized>(json: bool, v: &T, text: impl FnOnce(&T) -> String) {
    if json {
        print_json(v);
    } else {
        print!("{}", text(v));
    }
}

fn signed_in(r: Result<StoredAccount, CommandError>) -> ExitCode {
    exit(report(r)
        .map(|a| println!("Signed in as {} ({}){}.", a.display_name, a.profile_id, if a.default { " (default)" } else { "" }))
        .is_some())
}

/// NDJSON on stdout with `--json`, a status line on stderr otherwise.
fn event_sink(json: bool) -> Box<dyn EventSink> {
    if json {
        Box::new(NdjsonSink::new(std::io::stdout()))
    } else {
        Box::new(TextSink)
    }
}

/// `install` / `update`.
fn install_command(args: InstallArgs, update: bool) -> ExitCode {
    let pid = args.product_id;
    let sink = event_sink(args.json);
    let finished = |manifest: Option<String>, install_dir: Option<String>, up_to_date, downloaded, error: Option<ErrorInfo>| {
        sink.emit(Event::InstallFinished { product_id: pid, ok: error.is_none(), manifest, install_dir, up_to_date, downloaded, error })
    };
    let fail = |e: &CommandError| {
        tracing::error!(error = %e, "install failed");
        finished(None, None, false, 0, Some(e.event_error()));
        if !args.json {
            eprintln!("error: {e}");
        }
        ExitCode::FAILURE
    };
    let Some(store) = account_store() else { return ExitCode::FAILURE };
    let Some(dmx) = dmx_from_env() else {
        return fail(&CommandError::Input("demux is disabled (DAISY_DMX_ADDR=off); installing needs it".into()));
    };
    let auth = ubiservices(0);
    let env = commands::InstallEnv {
        store: &store,
        auth: auth.as_ref(),
        dmx,
        cdn: CdnClient::new(),
        installs: &WindowsInstallRegistry,
        launcher: &WindowsLauncherRegistry,
        default_root: daisy_daemon::data_dir().map(|d| d.join("games")),
        uninstall_command: std::env::current_exe().ok().map(|exe| format!("\"{}\" uninstall {pid}", exe.display())),
        events: sink.as_ref(),
    };
    let Some(r) = block_on(commands::install_game(&args, update, &env)) else { return ExitCode::FAILURE };
    match r {
        Ok(InstallOutcome::UpToDate { manifest_id, install_dir }) => {
            finished(Some(manifest_id.clone()), Some(install_dir.display().to_string()), true, 0, None);
            if !args.json {
                println!("Product {pid} is up to date ({manifest_id}) in {}.", install_dir.display());
            }
        }
        Ok(InstallOutcome::Installed { report, install_dir }) => {
            tracing::info!(
                product_id = pid,
                manifest = %report.manifest_id,
                files = report.files_total,
                unchanged = report.files_unchanged,
                downloaded = report.slices_downloaded,
                copied = report.slices_copied,
                resumed = report.slices_resumed,
                bytes = report.bytes_downloaded,
                "install finished"
            );
            let dir = install_dir.display().to_string();
            finished(Some(report.manifest_id.clone()), Some(dir.clone()), false, report.bytes_downloaded, None);
            if !args.json {
                println!(
                    "Installed {} in {dir}: {} files ({} already right), {} slices downloaded ({:.1} MiB), {} reused from disk.",
                    report.manifest_id,
                    report.files_total,
                    report.files_unchanged,
                    report.slices_downloaded,
                    report.bytes_downloaded as f64 / (1024.0 * 1024.0),
                    report.slices_copied + report.slices_resumed
                );
            }
        }
        Err(e) => return fail(&e),
    }
    ExitCode::SUCCESS
}

/// `uninstall`.
fn uninstall_command(product_id: u32, dir: Option<PathBuf>, json: bool) -> ExitCode {
    let sink = event_sink(json);
    let daisy_root = daisy_daemon::data_dir().map(|d| d.join("games"));
    let r = commands::uninstall_game(product_id, dir, &WindowsInstallRegistry, daisy_root.as_deref(), &WindowsLauncherRegistry, sink.as_ref());
    sink.emit(match &r {
        Ok(rep) => Event::UninstallFinished {
            product_id,
            ok: true,
            removed_files: rep.removed_files,
            kept_files: rep.kept_files,
            error: None,
        },
        Err(e) => Event::UninstallFinished { product_id, ok: false, removed_files: 0, kept_files: 0, error: Some(e.event_error()) },
    });
    match r {
        Ok(rep) => {
            tracing::info!(product_id, removed = rep.removed_files, kept = rep.kept_files, "uninstall finished");
            if !json {
                println!(
                    "Removed {} files and {} folders{}; {} other files kept.",
                    rep.removed_files,
                    rep.removed_dirs,
                    if rep.removed_shortcuts > 0 { format!(", {} shortcuts", rep.removed_shortcuts) } else { String::new() },
                    rep.kept_files
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            tracing::error!(error = %e, "uninstall failed");
            if !json {
                eprintln!("error: {e}");
            }
            ExitCode::FAILURE
        }
    }
}

/// `setup`: Zero-Connect mode. `--json` prints one object: the report, or `{"ok": false, "error": {kind, message}}`.
fn setup_command(args: SetupArgs) -> ExitCode {
    let Some(root) = machine_root() else {
        eprintln!("error: cannot locate %ProgramFiles% for Daisy's runtime folder");
        return ExitCode::FAILURE;
    };
    let runtime_dir = args.dir.clone().unwrap_or_else(|| root.join(runtime::RUNTIME_DIR_NAME));
    let backup = root.join(runtime::BACKUP_FILE);
    // A --dir a non-admin can write is allowed (the person chose it) but flagged.
    let user_dirs: Vec<PathBuf> = ["USERPROFILE", "LOCALAPPDATA", "APPDATA", "TEMP", "TMP"]
        .iter()
        .filter_map(|k| std::env::var_os(k).map(PathBuf::from))
        .chain(daisy_daemon::data_dir())
        .collect();
    let user_dir_warning = runtime::user_writable_warning(&runtime_dir, &user_dirs);
    let key = runtime::WindowsLauncherKey;
    let legacy = runtime::LegacyOrigin::from_env(daisy_daemon::data_dir().as_deref(), |k| std::env::var_os(k));
    let text = !args.json;
    let r: Result<serde_json::Value, runtime::RuntimeError> = match args.action {
        SetupAction::Status => runtime::status(&runtime_dir, &backup, &key, std::env::current_exe().ok().as_deref()).map(|s| {
            if text {
                print!("{}", format_status(&s));
            }
            serde_json::json!({ "ok": true, "status": s })
        }),
        SetupAction::Restore => runtime::restore(&backup, legacy.user_backup.as_deref(), &key).map(|rep| {
            if text {
                match &rep.install_dir {
                    Some(d) => println!("Restored InstallDir to {d}."),
                    None => println!("Removed InstallDir again (there was none before setup)."),
                }
                println!("Backup {} removed. The runtime folder was left as is.", rep.backup_removed.display());
            }
            serde_json::json!({ "ok": true, "restore": rep })
        }),
        SetupAction::Setup => {
            let daemon_exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: {}", runtime::RuntimeError::NoDaemonExe(e.to_string()));
                    return ExitCode::FAILURE;
                }
            };
            let fetcher = runtime::HttpRangeFetcher::new();
            let env = runtime::SetupEnv {
                key: &key,
                fetcher: &fetcher,
                signatures: &runtime::Authenticode,
                daemon_exe,
                installer_url: runtime::INSTALLER_URL.into(),
                legacy,
            };
            if text {
                println!("Setting up the Daisy runtime in {}…", runtime_dir.display());
            }
            let Some(r) = block_on(runtime::setup(args.source, &runtime_dir, &backup, &env)) else { return ExitCode::FAILURE };
            r.map(|mut rep| {
                rep.warnings.extend(user_dir_warning);
                if text {
                    print!("{}", format_setup(&rep));
                }
                serde_json::json!({ "ok": true, "setup": rep })
            })
        }
    };
    match r {
        Ok(v) => {
            if args.json {
                print_json(&v);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            tracing::error!(error = %e, "setup failed");
            if args.json {
                print_json(&serde_json::json!({ "ok": false, "error": { "kind": e.kind(), "message": e.to_string() } }));
            } else {
                eprintln!("error: {e}");
            }
            ExitCode::FAILURE
        }
    }
}

fn format_setup(r: &runtime::SetupReport) -> String {
    let mut s = String::new();
    match (&r.source, &r.origin) {
        (Some(src), Some(origin)) => s += &format!(
            "Staged {} runtime files (launcher build {}) from {} ({origin}).\n",
            r.staged.len(),
            r.version,
            if *src == runtime::Source::Local { "Ubisoft Connect" } else { "Ubisoft's CDN" }
        ),
        _ => s += &format!("The runtime (launcher build {}) was already complete; nothing downloaded.\n", r.version),
    }
    if r.upc_exe_updated {
        s += "Copied daisy-daemon in as upc.exe.\n";
    }
    if r.backup_created {
        s += &format!("Saved the original InstallDir ({:?}) to {}.\n", r.original_install_dir, r.backup_path.display());
    }
    if r.registry_changed {
        s += &format!("InstallDir now points at {}.\n", r.install_dir);
    } else {
        s += &format!("InstallDir already pointed at {}.\n", r.install_dir);
    }
    for w in &r.warnings {
        s += &format!("warning: {w}\n");
    }
    s += "Undo with: daisy-daemon setup --restore (administrator terminal)\n";
    s
}

fn format_status(st: &runtime::Status) -> String {
    let mut s = format!(
        "Runtime folder: {}\n  ready: {}{}\n",
        st.runtime_dir.display(),
        if st.runtime_ready { "yes" } else { "no" },
        match (&st.source, &st.version) {
            (Some(src), Some(v)) => format!(" (from {src}, launcher build {v})"),
            _ => String::new(),
        }
    );
    for f in &st.files {
        s += &format!("  {} {}{}\n", if f.ok { "ok     " } else { "PROBLEM" }, f.name, f.problem.as_ref().map(|p| format!(": {p}")).unwrap_or_default());
    }
    s += &format!(
        "{}: {}\n  games use the Daisy runtime: {}\n",
        st.registry_key,
        st.install_dir.as_deref().unwrap_or("(not set)"),
        if st.active { "yes" } else { "no" }
    );
    if st.upc_outdated {
        s += "  upc.exe there is an older daisy-daemon: run setup again to update it.\n";
    }
    if st.backup_present {
        s += &format!(
            "Backup {}: --restore puts back {}\n",
            st.backup_path.display(),
            st.backup_original.as_deref().map(|o| format!("{o:?}")).unwrap_or_else(|| "no value (deletes InstallDir)".into())
        );
    } else {
        s += &format!("No backup at {} (setup hasn't changed InstallDir).\n", st.backup_path.display());
    }
    s
}

/// The direct-use subcommands. Everything printed for the person goes to stdout/stderr; the log gets no emails,
/// passwords or tickets.
fn direct(cmd: Command) -> ExitCode {
    match &cmd {
        // The listener runs in the background: no console window.
        Command::Run(_) | Command::Listen(ListenArgs::Serve { .. }) => {}
        // A console of our own: a shell that doesn't wait for a GUI program would read the same keystrokes.
        Command::Login { cli: true, .. } => ensure_console(true),
        _ => ensure_console(false),
    }
    match cmd {
        Command::Help => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Command::Games { json } => {
            let Some(list) = report(games::discover(&WindowsInstallRegistry)) else { return ExitCode::FAILURE };
            if json {
                print_json(&commands::games_json(&list));
            } else {
                print!("{}", commands::format_games(&list));
            }
            ExitCode::SUCCESS
        }
        Command::Library { account, json, installs } => {
            let Some(store) = account_store() else { return ExitCode::FAILURE };
            let auth = ubiservices(0);
            let dmx = dmx_from_env();
            let recording = dmx.as_ref().map(|d| RecordingOwnedGames { inner: d, cache: overlay_methods() });
            let provider = recording.as_ref().map(|d| d as &dyn OwnedGamesProvider);
            let ownership = daisy_daemon::data_dir().map(|d| OwnershipCache::in_dir(&d));
            let r = block_on(commands::library(
                &store,
                auth.as_ref(),
                provider,
                &WindowsInstallRegistry,
                account.as_deref(),
                &installs,
                ownership.as_ref(),
            ));
            let Some(lib) = r.and_then(report) else { return ExitCode::FAILURE };
            if json {
                print_json(&lib);
            } else {
                print!("{}", library::format_library(&lib.games));
                for e in &lib.errors {
                    eprintln!("warning: {} ({}): {}", e.display_name, e.profile_id, e.error);
                }
            }
            ExitCode::SUCCESS
        }
        Command::Friends { account, json } => {
            let Some(store) = account_store() else { return ExitCode::FAILURE };
            let Some(dmx) = dmx_from_env() else {
                eprintln!("error: demux is disabled (DAISY_DMX_ADDR=off)");
                return ExitCode::FAILURE;
            };
            let auth = ubiservices(0);
            let r = block_on(async {
                let acct = store.resolve(account.as_deref()).map_err(|e| e.to_string())?;
                let session = commands::sign_in(&store, auth.as_ref(), &acct).await.map_err(|e| e.to_string())?;
                let provider = DmxFriendsProvider::new(dmx);
                friends::fetch_once(&provider, &session, FRIENDS_SETTLE, FRIENDS_LIMIT).await.map_err(|e| e.to_string())
            });
            let Some((list, requests)) = r.and_then(report) else { return ExitCode::FAILURE };
            // Names stay on stdout; the log only gets counts.
            tracing::info!(friends = list.len(), requests = requests.len(), "friends listed");
            print_as(json, &serde_json::json!({ "friends": list, "requests": requests }), |_| friends::format_friends(&list, &requests));
            ExitCode::SUCCESS
        }
        Command::Accounts(action) => {
            let Some(store) = account_store() else { return ExitCode::FAILURE };
            match action {
                AccountsCommand::List { json } => {
                    let Some(list) = report(store.list()) else { return ExitCode::FAILURE };
                    if json {
                        print_json(&commands::accounts_json(&list));
                    } else {
                        print!("{}", commands::format_accounts(&list));
                    }
                    ExitCode::SUCCESS
                }
                AccountsCommand::Default(sel) => exit(report(store.set_default(&sel))
                    .map(|a| println!("Default account: {} ({})", a.display_name, a.profile_id))
                    .is_some()),
                AccountsCommand::Remove(sel) => {
                    let sessions = launch_cache::default_dir("sessions").map(SessionCache::new);
                    let tokens = launch_cache::default_dir("activations").map(TokenCache::new);
                    let data = daisy_daemon::data_dir();
                    let prefs = data.as_deref().map(AccountPrefs::in_dir);
                    let ownership = data.as_deref().map(OwnershipCache::in_dir);
                    let caches = commands::AccountCaches {
                        sessions: sessions.as_ref(),
                        tokens: tokens.as_ref(),
                        prefs: prefs.as_ref(),
                        ownership: ownership.as_ref(),
                    };
                    exit(report(commands::remove_account(&store, &sel, caches))
                        .map(|a| println!("Removed {} ({}) and its saved sign-in.", a.display_name, a.profile_id))
                        .is_some())
                }
                AccountsCommand::Prefer { product_id, account, steam_id } => {
                    let Some(prefs) = account_prefs() else { return ExitCode::FAILURE };
                    exit(report(commands::prefer_account(&store, &prefs, product_id, &account, steam_id.as_deref()))
                        .map(|a| {
                            let scope = steam_id.as_deref().map_or_else(|| "every Steam account".to_string(), |s| format!("Steam account {s}"));
                            println!("Product {product_id} now signs in with {} ({}) for {scope}.", a.display_name, a.profile_id);
                        })
                        .is_some())
                }
                AccountsCommand::ClearPreference { product_id, steam_id } => {
                    let Some(prefs) = account_prefs() else { return ExitCode::FAILURE };
                    let Some(removed) = report(prefs.clear(product_id, steam_id.as_deref())) else { return ExitCode::FAILURE };
                    println!("{}", if removed { "Preference cleared." } else { "There was no such preference." });
                    ExitCode::SUCCESS
                }
                AccountsCommand::Preferences { steam_id, json } => {
                    let Some(prefs) = account_prefs() else { return ExitCode::FAILURE };
                    let Some(list) = report(prefs.list()) else { return ExitCode::FAILURE };
                    let accounts = store.list().unwrap_or_default();
                    if json {
                        print_json(&commands::prefs_json(&list, &accounts, steam_id.as_deref()));
                    } else {
                        print!("{}", commands::format_prefs(&list, &accounts, steam_id.as_deref()));
                    }
                    ExitCode::SUCCESS
                }
            }
        }
        Command::Login { cli: false, .. } => {
            let Some(store) = account_store() else { return ExitCode::FAILURE };
            println!("Opening Ubisoft's sign-in page in a new window…");
            // On this (main) thread, before any runtime: the window's thread must be a COM single-threaded apartment.
            let capture = match webview_login::sign_in(&weblogin::login_url()) {
                Ok(Some(c)) => c,
                Ok(None) => {
                    eprintln!("The sign-in window was closed before signing in; nothing was saved.");
                    return ExitCode::FAILURE;
                }
                Err(e) => {
                    tracing::error!(error = %e, "web login unavailable");
                    eprintln!("error: {e}");
                    eprintln!("You can sign in at the prompt instead: daisy-daemon login --cli");
                    return ExitCode::FAILURE;
                }
            };
            let auth = ubiservices(0);
            block_on(commands::complete_web_login(auth.as_ref(), &store, &capture)).map_or(ExitCode::FAILURE, signed_in)
        }
        Command::Login { cli: true, email } => {
            let Some(store) = account_store() else { return ExitCode::FAILURE };
            let auth = ubiservices(0);
            block_on(commands::login(auth.as_ref(), &store, email, &mut StdioPrompter)).map_or(ExitCode::FAILURE, signed_in)
        }
        Command::Verify { product_id, dir, json } => {
            // A status line on stderr (text mode only), at most a few times a second.
            let last = Mutex::new(std::time::Instant::now());
            let status = |p: verify::Progress| {
                let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed() >= Duration::from_millis(250) || p.files_done == p.files_total {
                    *last = std::time::Instant::now();
                    let pct = if p.bytes_total > 0 { p.bytes_hashed as f64 * 100.0 / p.bytes_total as f64 } else { 100.0 };
                    eprint!("\rverifying: {}/{} files, {pct:5.1}%   ", p.files_done, p.files_total);
                }
            };
            let opts = verify::VerifyOptions { progress: (!json).then_some(&status as &(dyn Fn(verify::Progress) + Sync)), ..Default::default() };
            let r = commands::verify(product_id, dir, &WindowsInstallRegistry, &opts);
            if !json {
                eprint!("\r{:60}\r", "");
            }
            let Some(report) = report(r) else { return ExitCode::FAILURE };
            tracing::info!(
                product_id,
                manifest = %report.manifest_id,
                files = report.files_total,
                problems = report.problems.len(),
                elapsed_ms = report.elapsed_ms,
                "verify finished"
            );
            print_as(json, &report, verify::format_report);
            if report.is_clean() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(3)
            }
        }
        Command::Setup(args) => setup_command(args),
        Command::Install(args) => install_command(args, false),
        Command::Update(args) => install_command(args, true),
        Command::Uninstall { product_id, dir, json } => uninstall_command(product_id, dir, json),
        Command::Run(args) => {
            let Some(sid) = session_id() else { return ExitCode::FAILURE };
            if !claim_single_instance(sid) {
                tracing::error!(sid, "run: daisy-daemon is already serving this session");
                eprintln!("error: another daisy-daemon is already running in this session");
                return ExitCode::FAILURE;
            }
            block_on(run_game(args, sid)).unwrap_or(ExitCode::FAILURE)
        }
        Command::Listen(args) => listen_command(args),
        Command::Serve(_) => unreachable!("launcher mode is handled by main"),
    }
}

fn main() -> ExitCode {
    let marker = std::hint::black_box(&LITE_MARKER);
    init_logging();
    let cli = match Command::parse(std::env::args().skip(1)) {
        Ok(Command::Serve(cli)) => cli,
        Ok(cmd) => {
            tracing::info!(version = env!("CARGO_PKG_VERSION"), command = ?CommandKind(&cmd), "daisy-daemon command");
            return direct(cmd);
        }
        Err(e) => {
            ensure_console(false);
            eprintln!("error: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        marker = %String::from_utf8_lossy(marker),
        uplay_id = ?cli.uplay_id,
        steam_mode = cli.steam_mode,
        game_starter = cli.game_starter,
        bind_stub_pipes = cli.bind_stub_pipes,
        "daisy-daemon starting"
    );
    if !cli.ignored.is_empty() {
        tracing::info!(ignored = ?cli.ignored, "ignoring unknown launcher arguments");
    }
    let Some(sid) = session_id() else { return ExitCode::FAILURE };
    if !claim_single_instance(sid) {
        tracing::info!(sid, "daisy-daemon is already running in this session; exiting");
        return ExitCode::SUCCESS;
    }
    if listener_serving(sid, cli.uplay_id.unwrap_or(SIEGE_PRODUCT_ID)) {
        tracing::info!(sid, "the Daisy listener holds the game pipes and serves the game; exiting");
        return ExitCode::SUCCESS;
    }
    block_on(run(cli, sid)).unwrap_or(ExitCode::FAILURE)
}

/// What a command is, for the log: never its arguments (an email may be among them).
struct CommandKind<'a>(&'a Command);

impl std::fmt::Debug for CommandKind<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Command::Serve(_) => write!(f, "serve"),
            Command::Login { cli: false, .. } => write!(f, "login (web)"),
            Command::Login { cli: true, .. } => write!(f, "login --cli"),
            Command::Accounts(AccountsCommand::List { .. }) => write!(f, "accounts list"),
            Command::Accounts(AccountsCommand::Default(_)) => write!(f, "accounts default"),
            Command::Accounts(AccountsCommand::Remove(_)) => write!(f, "accounts remove"),
            Command::Accounts(AccountsCommand::Prefer { product_id, .. }) => write!(f, "accounts prefer {product_id}"),
            Command::Accounts(AccountsCommand::ClearPreference { product_id, .. }) => write!(f, "accounts prefer {product_id} --clear"),
            Command::Accounts(AccountsCommand::Preferences { .. }) => write!(f, "accounts prefer --list"),
            Command::Games { .. } => write!(f, "games"),
            Command::Library { .. } => write!(f, "library"),
            Command::Friends { .. } => write!(f, "friends"),
            Command::Run(r) => write!(f, "run {}", r.product_id),
            Command::Verify { product_id, .. } => write!(f, "verify {product_id}"),
            Command::Install(a) => write!(f, "install {}", a.product_id),
            Command::Update(a) => write!(f, "update {}", a.product_id),
            Command::Uninstall { product_id, .. } => write!(f, "uninstall {product_id}"),
            Command::Setup(a) => write!(f, "setup {:?} {:?}", a.action, a.source),
            Command::Listen(ListenArgs::Serve { watch_pid, steam_id }) => {
                write!(f, "listen (watch pid {watch_pid:?}, steam account given: {})", steam_id.is_some())
            }
            Command::Listen(ListenArgs::Stop { now }) => write!(f, "listen --stop{}", if *now { " --now" } else { "" }),
            Command::Listen(ListenArgs::Status) => write!(f, "listen --status"),
            Command::Listen(ListenArgs::Prewarm { product_id, .. }) => write!(f, "listen --prewarm {product_id}"),
            Command::Help => write!(f, "help"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoAuth;

    #[async_trait::async_trait]
    impl daisy_daemon::auth::AuthProvider for NoAuth {
        async fn login_steam(&self, _: &daisy_daemon::auth::SteamTickets) -> Result<daisy_daemon::auth::AccountSession, daisy_daemon::auth::AuthError> {
            Err(daisy_daemon::auth::AuthError::MissingTicket)
        }
    }

    fn pending_state() -> Arc<AppState> {
        let state = AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 3352).expect_session("prof-1");
        Arc::new(state.with_init_timeout(Duration::from_secs(60)))
    }

    #[tokio::test]
    async fn a_sign_in_task_that_dies_reports_failure() {
        let state = pending_state();
        let (tx, rx) = watch::channel(None);
        let task = tokio::spawn({
            let guard = SignInGuard { state: state.clone(), result: tx };
            async move {
                let _guard = guard;
                panic!("sign-in task crashed");
            }
        });
        assert!(task.await.is_err());
        tokio::time::timeout(Duration::from_secs(2), sign_in_failed(rx)).await.expect("failure reported");
        assert_eq!(state.profile_hint().as_deref(), Some("prof-1"), "no session was installed");
    }

    #[tokio::test]
    async fn a_successful_sign_in_never_reports_failure() {
        let state = pending_state();
        let (tx, rx) = watch::channel(None);
        let guard = SignInGuard { state: state.clone(), result: tx };
        state.set_session(daisy_daemon::auth::AccountSession { profile_id: "prof-1".into(), ..Default::default() });
        guard.result.send_replace(Some(true));
        drop(guard);
        assert!(tokio::time::timeout(Duration::from_millis(200), sign_in_failed(rx)).await.is_err(), "never resolves");
    }
}
