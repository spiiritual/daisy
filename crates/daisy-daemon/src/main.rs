//! daisy-daemon.exe — sits at the real `upc.exe` path (via `upcswap install`), serves the game's pipes and the Daisy
//! control pipe. Run directly, it also signs in Ubisoft accounts, lists their games and starts installed non-Steam
//! games, verifies installed games' files, installs, updates and uninstalls games from the CDN, lists friends, and
//! sets up Zero-Connect mode (`login`, `accounts`, `games`, `library`, `friends`, `run`, `verify`, `install`, `update`,
//! `uninstall`, `setup`; see [`daisy_daemon::cli::USAGE`]).
//!
//! Settings come from `DAISY_*` environment variables, falling back to the old `UPC_LITE_*` names.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{fmt, EnvFilter};
use daisy_daemon::accounts::{default_index_path, AccountStore, CredentialManager};
use daisy_daemon::auth::{UbiServicesAuth, UBISERVICES_URL, UBI_APP_ID_CONNECT};
use daisy_daemon::cdn::CdnClient;
use daisy_daemon::cli::{AccountsCommand, Cli, Command, InstallArgs, RunArgs, SetupAction, SetupArgs, USAGE};
use daisy_daemon::runtime::{self, LauncherKey};
use daisy_daemon::events::{Event, EventSink, NdjsonSink, TextSink};
use daisy_daemon::launcher_registry::WindowsLauncherRegistry;
use daisy_daemon::commands;
use daisy_daemon::console::{ensure_console, StdioPrompter};
use daisy_daemon::dmx::{DmxClient, DmxDenuvoProvider, GameTicketProvider, OwnedGamesProvider};
use daisy_daemon::friends::{self, DmxFriendsProvider};
use daisy_daemon::games::{self, WindowsInstallRegistry};
use daisy_daemon::library;
use daisy_daemon::verify;
use daisy_daemon::{weblogin, webview_login};
use daisy_daemon::avatars::{CdnAvatarProvider, AVATAR_CDN_URL};
use daisy_daemon::handler::{AppState, AvatarProvider, StubAvatarProvider};
use daisy_daemon::launch_gate::{self, WaitEvent};
use daisy_daemon::lifecycle::{wait_after_child_exit, wait_for_exit, DEFAULT_GRACE, DEFAULT_STARTUP_TIMEOUT};
use daisy_daemon::overlay_spawn;
use daisy_daemon::pipes::{self, PipeNames};
use daisy_daemon::proto::SIEGE_PRODUCT_ID;
use daisy_daemon::{env_var, env_var_os};

const MARKER_LEN: usize = upcswap::LITE_MARKER.len();

/// `upcswap` recognises a daisy-daemon (formerly upc-lite) build by this byte string. A byte-array copy in our
/// own `#[used]` static survives LTO and stripping in every profile.
#[used]
static LITE_MARKER: [u8; MARKER_LEN] = {
    let mut a = [0u8; MARKER_LEN];
    let mut i = 0;
    while i < MARKER_LEN {
        a[i] = upcswap::LITE_MARKER[i];
        i += 1;
    }
    a
};

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

fn log_dir() -> Option<PathBuf> {
    if let Some(d) = env_var_os("LOG_DIR") {
        return Some(PathBuf::from(d));
    }
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("daisy"))
}

fn open_log() -> Option<File> {
    let dir = log_dir()?;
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

/// The demux game-ticket provider (`InitRsp.8`), if demux is enabled.
fn game_tickets_from_env() -> Option<Arc<dyn GameTicketProvider>> {
    dmx_from_env().map(|c| Arc::new(c) as Arc<dyn GameTicketProvider>)
}

/// Denuvo activation (`uplay_aux_ipc_pipe_`) through demux when it is enabled; without it, activation reports offline.
fn with_denuvo_from_env(state: AppState) -> AppState {
    match dmx_from_env() {
        Some(c) => state.with_denuvo(Arc::new(DmxDenuvoProvider::new(c))),
        None => state,
    }
}

/// `friends`: how long to wait for more status pushes after the last one before listing…
const FRIENDS_SETTLE: Duration = Duration::from_secs(3);
/// …and at most this long in all.
const FRIENDS_LIMIT: Duration = Duration::from_secs(15);

/// Live friends and presence for the overlay (demux's `friends_service`, held open for the session), unless demux is
/// disabled or `DAISY_FRIENDS=off`.
fn spawn_friends(state: &Arc<AppState>) {
    if env_var("FRIENDS").as_deref() == Some("off") {
        tracing::warn!("friends disabled (DAISY_FRIENDS / UPC_LITE_FRIENDS = off): the overlay shows no friends");
        return;
    }
    if let Some(dmx) = dmx_from_env() {
        friends::spawn(state.clone(), Arc::new(DmxFriendsProvider::new(dmx)));
    }
}

/// UbiServices under the configured base URL and application id (`DAISY_UBI_URL`, `DAISY_UBI_APP_ID`).
fn ubiservices(product_id: u32) -> Arc<UbiServicesAuth> {
    let base = env_var("UBI_URL").unwrap_or_else(|| UBISERVICES_URL.into());
    let app_id = env_var("UBI_APP_ID").unwrap_or_else(|| UBI_APP_ID_CONNECT.into());
    tracing::info!(product_id, %app_id, "UbiServices application id");
    Arc::new(UbiServicesAuth::new(base, app_id))
}

/// Launcher mode's savegame root: `DAISY_LAUNCHER_DIR`, else daisy-daemon's own directory (swapped in at `upc.exe`'s
/// path, that is the real launcher's directory, like the real upc.exe's saves). From a Zero-Connect runtime folder:
/// the original Ubisoft Connect folder's saves if there are any, else `%LOCALAPPDATA%\daisy` (see
/// [`runtime::launcher_mode_save_root`]).
fn launcher_mode_dir() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from));
    let original = exe_dir.as_deref().is_some_and(runtime::is_runtime_dir).then(original_ubisoft_dir).flatten();
    runtime::launcher_mode_save_root(env_var_os("LAUNCHER_DIR").map(PathBuf::from), exe_dir, original, daisy_daemon::data_dir())
}

/// The Ubisoft Connect folder, even after `setup` pointed `InstallDir` at the runtime (from the backup). Read-only.
fn original_ubisoft_dir() -> Option<PathBuf> {
    let backup = runtime_backup_path().and_then(|p| runtime::Backup::load(&p).ok().flatten());
    let current = runtime::WindowsLauncherKey.read_install_dir().ok().flatten();
    runtime::original_launcher_dir(current.as_deref(), backup.as_ref())
}

/// `%ProgramFiles%\Daisy` (admin-only): where `setup` puts the runtime and its backup.
fn machine_root() -> Option<PathBuf> {
    runtime::machine_root(|k| std::env::var_os(k))
}

/// `%ProgramFiles%\Daisy\runtime-backup.json`.
fn runtime_backup_path() -> Option<PathBuf> {
    machine_root().map(|d| d.join(runtime::BACKUP_FILE))
}

/// The shared pipe state for `product_id`: avatars as configured, saves under `launcher_dir/savegames/`.
fn app_state(auth: Arc<UbiServicesAuth>, product_id: u32, launcher_dir: Option<PathBuf>) -> AppState {
    let avatars: Arc<dyn AvatarProvider> = match env_var("AVATAR_URL").as_deref() {
        Some("off") => {
            tracing::warn!("avatars disabled (DAISY_AVATAR_URL / UPC_LITE_AVATAR_URL = off)");
            Arc::new(StubAvatarProvider)
        }
        Some(url) => Arc::new(CdnAvatarProvider::new(url)),
        None => Arc::new(CdnAvatarProvider::new(AVATAR_CDN_URL)),
    };
    // The same UbiServices client resolves names for "add friend".
    let mut state = AppState::new(auth.clone(), avatars, product_id).with_profiles(auth);
    match launcher_dir {
        Some(dir) => state = state.with_launcher_dir(dir),
        None => tracing::warn!("cannot locate daisy-daemon's directory; the game gets no savegame directory"),
    }
    state
}

/// Start the overlay UI (`daisy-app`) whenever a game is connected and no UI is, until `stop`; see
/// [`overlay_spawn`]. `None` when `DAISY_OVERLAY=off` or there's no `daisy-app.exe` to start.
fn spawn_overlay(state: &Arc<AppState>, stop: watch::Receiver<bool>) -> Option<tokio::task::JoinHandle<()>> {
    if !overlay_spawn::overlay_enabled(env_var("OVERLAY").as_deref()) {
        tracing::warn!("overlay UI disabled (DAISY_OVERLAY = off): daisy-app is not started");
        return None;
    }
    let daemon_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from));
    let Some(exe) = overlay_spawn::locate_app(env_var_os("APP_EXE"), daemon_dir.as_deref()) else {
        tracing::warn!("no daisy-app.exe next to daisy-daemon (or DAISY_APP_EXE); the overlay UI won't start by itself");
        return None;
    };
    let launcher = Arc::new(overlay_spawn::ProcessLauncher::daisy_app(exe));
    Some(tokio::spawn(overlay_spawn::supervise(state.clone(), launcher, stop, overlay_spawn::SuperviseOptions::default())))
}

/// After `stop` has been sent: give the overlay supervisor time to let daisy-app quit (or kill it).
async fn stop_overlay(overlay: Option<tokio::task::JoinHandle<()>>) {
    if let Some(task) = overlay {
        let grace = overlay_spawn::SuperviseOptions::default().grace + Duration::from_secs(1);
        let _ = tokio::time::timeout(grace, task).await;
    }
}

async fn run(cli: Cli, sid: u32) -> ExitCode {
    let product_id = cli.uplay_id.unwrap_or(SIEGE_PRODUCT_ID);
    let mut state = app_state(ubiservices(product_id), product_id, launcher_mode_dir());
    if let Some(p) = game_tickets_from_env() {
        state = state.with_game_tickets(p);
    }
    let state = Arc::new(with_denuvo_from_env(state));
    spawn_friends(&state);

    let (stop, stop_rx) = watch::channel(false);
    let overlay = spawn_overlay(&state, stop_rx.clone());
    let mut server = tokio::spawn(pipes::serve_all(PipeNames::for_session(sid), state.clone(), stop_rx, cli.bind_stub_pipes));

    let code = tokio::select! {
        r = &mut server => {
            // The server task is finished; return without awaiting its handle again.
            let _ = stop.send(true);
            stop_overlay(overlay).await;
            return server_result(r);
        }
        reason = wait_for_exit(&state, DEFAULT_GRACE, DEFAULT_STARTUP_TIMEOUT, Duration::from_secs(1)) => {
            tracing::info!(?reason, "exiting");
            ExitCode::SUCCESS
        }
        // `Ok(())` only: if the console handler can't be registered (windowless build), this branch
        // is disabled rather than firing at once.
        Ok(()) = tokio::signal::ctrl_c() => {
            tracing::info!("Ctrl+C; exiting");
            ExitCode::SUCCESS
        }
    };
    let _ = stop.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    stop_overlay(overlay).await;
    code
}

fn server_result(r: Result<std::io::Result<()>, tokio::task::JoinError>) -> ExitCode {
    match r {
        Ok(Ok(())) => { tracing::info!("pipe server stopped"); ExitCode::SUCCESS }
        Ok(Err(e)) => { tracing::error!(error = %e, "pipe server failed"); ExitCode::FAILURE }
        Err(e) => { tracing::error!(error = %e, "pipe server panicked"); ExitCode::FAILURE }
    }
}

/// After the game process we started exits, how long the pipes stay up in case it relaunched itself (a relaunched
/// process isn't our child, but it reconnects to the pipes). A hand-off to `UbisoftGameLauncher.exe` (a `game_start`
/// request) gets launcher mode's longer timeouts instead; see [`wait_after_child_exit`].
const RELAUNCH_GRACE: Duration = Duration::from_secs(10);

/// `run <product_id>`: sign in from the stored account, serve the pipes already signed in, start the game and exit
/// when it's gone.
async fn run_game(args: RunArgs, sid: u32) -> ExitCode {
    let store = match account_store() {
        Ok(s) => s,
        Err(code) => return code,
    };
    let auth = ubiservices(args.product_id);
    let tickets = game_tickets_from_env();
    let prepared = match commands::prepare_run(&args, &store, auth.as_ref(), tickets.as_deref(), &WindowsInstallRegistry).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(error = %e, "run: cannot start the game");
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(
        product_id = prepared.product_id,
        account = %prepared.account.profile_id,
        exe = %prepared.executable.display(),
        has_game_ticket = prepared.session.game_ticket.is_some(),
        "run: signed in; starting the game"
    );
    // Saves: the Ubisoft launcher's existing ones for this profile + product if there are any, else
    // %LOCALAPPDATA%\daisy\savegames (never next to the binary, which for a dev build is target\).
    let save_root = commands::run_launcher_dir(
        env_var_os("LAUNCHER_DIR").map(PathBuf::from),
        original_ubisoft_dir(),
        daisy_daemon::data_dir(),
        &prepared.session.profile_id,
        prepared.product_id,
    );
    let state = Arc::new(with_denuvo_from_env(app_state(auth, prepared.product_id, save_root)).with_session(prepared.session.clone()));
    spawn_friends(&state);

    let (stop, stop_rx) = watch::channel(false);
    let overlay = spawn_overlay(&state, stop_rx.clone());
    let mut server = tokio::spawn(pipes::serve_all(PipeNames::for_session(sid), state.clone(), stop_rx, args.bind_stub_pipes));

    // Like the real upc.exe: hand the game to UbisoftGameLauncher.exe, which does the game_start handshake and starts
    // it. Only without one is the game's exe started directly.
    let game_launcher = game_launcher();
    let wait_event = game_launcher.as_ref().and_then(|_| wait_event()).map(Arc::new);
    let plan = commands::plan_launch(&prepared, game_launcher.as_deref(), wait_event.as_deref().map(WaitEvent::value));
    tracing::info!(
        program = %plan.program.display(),
        via_game_launcher = plan.via_game_launcher,
        wait_handle = ?wait_event.as_deref().map(WaitEvent::value),
        "run: starting"
    );
    // The game starter blocks on the wait handle right before it creates the game process: release it once the
    // game_start grant has gone out, as upc.exe does. Without this it waits forever.
    if let Some(event) = wait_event.clone() {
        launch_gate::release_on_grant(state.clone(), event);
    }
    let mut child = match tokio::process::Command::new(&plan.program).args(&plan.args).current_dir(&plan.current_dir).spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, program = %plan.program.display(), "run: cannot start the game");
            eprintln!("error: cannot start {}: {e}", plan.program.display());
            let _ = stop.send(true);
            let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
            stop_overlay(overlay).await;
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(pid = ?child.id(), "run: game started");

    let code = tokio::select! {
        r = &mut server => {
            let _ = stop.send(true);
            stop_overlay(overlay).await;
            return server_result(r);
        }
        status = child.wait() => {
            tracing::info!(?status, "run: game process exited; waiting in case it relaunched itself or handed off to the launcher");
            tokio::select! {
                r = &mut server => {
                    let _ = stop.send(true);
                    stop_overlay(overlay).await;
                    return server_result(r);
                }
                reason = wait_after_child_exit(&state, RELAUNCH_GRACE, DEFAULT_GRACE, DEFAULT_STARTUP_TIMEOUT, Duration::from_millis(500)) => {
                    tracing::info!(?reason, "run: exiting");
                    ExitCode::SUCCESS
                }
                Ok(()) = tokio::signal::ctrl_c() => ExitCode::SUCCESS,
            }
        }
        reason = wait_for_exit(&state, DEFAULT_GRACE, DEFAULT_STARTUP_TIMEOUT, Duration::from_secs(1)) => {
            tracing::info!(?reason, "run: game pipes idle; exiting");
            ExitCode::SUCCESS
        }
        Ok(()) = tokio::signal::ctrl_c() => {
            tracing::info!("Ctrl+C; exiting");
            ExitCode::SUCCESS
        }
    };
    let _ = stop.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    stop_overlay(overlay).await;
    code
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
    let mut dirs = Vec::new();
    if let Some(d) = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)) {
        dirs.push(d);
    }
    dirs.extend(games::ubisoft_launcher_dir());
    dirs.extend(original_ubisoft_dir());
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

fn account_store() -> Result<AccountStore<CredentialManager>, ExitCode> {
    match default_index_path() {
        Some(path) => Ok(AccountStore::new(path, CredentialManager)),
        None => {
            eprintln!("error: cannot locate %LOCALAPPDATA% for the account index");
            Err(ExitCode::FAILURE)
        }
    }
}

fn report<T>(r: Result<T, impl std::fmt::Display>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::error!(error = %e, "command failed");
            eprintln!("error: {e}");
            None
        }
    }
}

fn new_runtime() -> Option<tokio::runtime::Runtime> {
    match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => Some(rt),
        Err(e) => {
            tracing::error!(error = %e, "cannot start async runtime");
            None
        }
    }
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
    ensure_console(false);
    let pid = args.product_id;
    let sink = event_sink(args.json);
    let fail = |e: &dyn std::fmt::Display, info: daisy_daemon::events::ErrorInfo| {
        tracing::error!(error = %e, "install failed");
        sink.emit(Event::InstallFinished { product_id: pid, ok: false, manifest: None, install_dir: None, up_to_date: false, downloaded: 0, error: Some(info) });
        if !args.json {
            eprintln!("error: {e}");
        }
        ExitCode::FAILURE
    };
    let store = match account_store() {
        Ok(s) => s,
        Err(code) => return code,
    };
    let Some(dmx) = dmx_from_env() else {
        let e = commands::CommandError::Input("demux is disabled (DAISY_DMX_ADDR=off); installing needs it".into());
        return fail(&e, e.event_error());
    };
    let Some(rt) = new_runtime() else { return ExitCode::FAILURE };
    let auth = ubiservices(0);
    let uninstall_command = std::env::current_exe().ok().map(|exe| format!("\"{}\" uninstall {pid}", exe.display()));
    let env = commands::InstallEnv {
        store: &store,
        auth: auth.as_ref(),
        dmx,
        cdn: CdnClient::new(),
        installs: &WindowsInstallRegistry,
        launcher: &WindowsLauncherRegistry,
        default_root: daisy_daemon::data_dir().map(|d| d.join("games")),
        uninstall_command,
        events: sink.as_ref(),
    };
    let r = rt.block_on(commands::install_game(&args, update, &env));
    rt.shutdown_timeout(Duration::from_secs(1));
    match r {
        Ok(commands::InstallOutcome::UpToDate { manifest_id, install_dir }) => {
            sink.emit(Event::InstallFinished {
                product_id: pid,
                ok: true,
                manifest: Some(manifest_id.clone()),
                install_dir: Some(install_dir.display().to_string()),
                up_to_date: true,
                downloaded: 0,
                error: None,
            });
            if !args.json {
                println!("Product {pid} is up to date ({manifest_id}) in {}.", install_dir.display());
            }
            ExitCode::SUCCESS
        }
        Ok(commands::InstallOutcome::Installed { report, install_dir }) => {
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
            sink.emit(Event::InstallFinished {
                product_id: pid,
                ok: true,
                manifest: Some(report.manifest_id.clone()),
                install_dir: Some(install_dir.display().to_string()),
                up_to_date: false,
                downloaded: report.bytes_downloaded,
                error: None,
            });
            if !args.json {
                println!(
                    "Installed {} in {}: {} files ({} already right), {} slices downloaded ({:.1} MiB), {} reused from disk.",
                    report.manifest_id,
                    install_dir.display(),
                    report.files_total,
                    report.files_unchanged,
                    report.slices_downloaded,
                    report.bytes_downloaded as f64 / (1024.0 * 1024.0),
                    report.slices_copied + report.slices_resumed
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(&e, e.event_error()),
    }
}

/// `setup`: Zero-Connect mode. `--json` prints one object: the report, or `{"ok": false, "error": {kind, message}}`.
fn setup_command(args: SetupArgs) -> ExitCode {
    ensure_console(false);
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
    let r: Result<serde_json::Value, runtime::RuntimeError> = match args.action {
        SetupAction::Status => runtime::status(&runtime_dir, &backup, &key).map(|s| {
            if !args.json {
                print!("{}", format_status(&s));
            }
            serde_json::json!({ "ok": true, "status": s })
        }),
        SetupAction::Restore => runtime::restore(&backup, &key).map(|rep| {
            if !args.json {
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
            let Some(rt) = new_runtime() else { return ExitCode::FAILURE };
            let fetcher = runtime::HttpRangeFetcher::new();
            let env = runtime::SetupEnv {
                key: &key,
                fetcher: &fetcher,
                signatures: &runtime::Authenticode,
                daemon_exe,
                installer_url: runtime::INSTALLER_URL.into(),
            };
            if !args.json {
                println!("Setting up the Daisy runtime in {}…", runtime_dir.display());
            }
            let r = rt.block_on(runtime::setup(args.source, &runtime_dir, &backup, &env));
            rt.shutdown_timeout(Duration::from_secs(1));
            r.map(|mut rep| {
                rep.warnings.extend(user_dir_warning);
                if !args.json {
                    print!("{}", format_setup(&rep));
                }
                serde_json::json!({ "ok": true, "setup": rep })
            })
        }
    };
    match r {
        Ok(v) => {
            if args.json {
                println!("{}", commands::ascii_json(&v));
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            tracing::error!(error = %e, "setup failed");
            if args.json {
                let v = serde_json::json!({ "ok": false, "error": { "kind": e.kind(), "message": e.to_string() } });
                println!("{}", commands::ascii_json(&v));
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
    let ok = |b: bool| if b { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    match cmd {
        Command::Help => {
            ensure_console(false);
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Command::Games { json } => {
            ensure_console(false);
            let Some(list) = report(games::discover(&WindowsInstallRegistry)) else { return ExitCode::FAILURE };
            if json {
                println!("{}", commands::ascii_json(&commands::games_json(&list)));
            } else {
                print!("{}", commands::format_games(&list));
            }
            ExitCode::SUCCESS
        }
        Command::Library { account, json, installs } => {
            ensure_console(false);
            let store = match account_store() {
                Ok(s) => s,
                Err(code) => return code,
            };
            let Some(rt) = new_runtime() else { return ExitCode::FAILURE };
            let auth = ubiservices(0);
            let dmx = dmx_from_env();
            let provider = dmx.as_ref().map(|d| d as &dyn OwnedGamesProvider);
            let r = rt.block_on(commands::library(
                &store,
                auth.as_ref(),
                provider,
                &WindowsInstallRegistry,
                account.as_deref(),
                &installs,
            ));
            let Some(lib) = report(r) else { return ExitCode::FAILURE };
            if json {
                println!("{}", commands::ascii_json(&lib));
            } else {
                print!("{}", library::format_library(&lib.games));
                for e in &lib.errors {
                    eprintln!("warning: {} ({}): {}", e.display_name, e.profile_id, e.error);
                }
            }
            ExitCode::SUCCESS
        }
        Command::Friends { account, json } => {
            ensure_console(false);
            let store = match account_store() {
                Ok(s) => s,
                Err(code) => return code,
            };
            let Some(dmx) = dmx_from_env() else {
                eprintln!("error: demux is disabled (DAISY_DMX_ADDR=off)");
                return ExitCode::FAILURE;
            };
            let Some(rt) = new_runtime() else { return ExitCode::FAILURE };
            let auth = ubiservices(0);
            let r = rt.block_on(async {
                let acct = store.resolve(account.as_deref()).map_err(|e| e.to_string())?;
                let session = commands::sign_in(&store, auth.as_ref(), &acct).await.map_err(|e| e.to_string())?;
                let provider = DmxFriendsProvider::new(dmx);
                friends::fetch_once(&provider, &session, FRIENDS_SETTLE, FRIENDS_LIMIT).await.map_err(|e| e.to_string())
            });
            let Some((list, requests)) = report(r) else { return ExitCode::FAILURE };
            // Names stay on stdout; the log only gets counts.
            tracing::info!(friends = list.len(), requests = requests.len(), "friends listed");
            if json {
                println!("{}", commands::ascii_json(&serde_json::json!({ "friends": list, "requests": requests })));
            } else {
                print!("{}", friends::format_friends(&list, &requests));
            }
            ExitCode::SUCCESS
        }
        Command::Accounts(action) => {
            ensure_console(false);
            let store = match account_store() {
                Ok(s) => s,
                Err(code) => return code,
            };
            match action {
                AccountsCommand::List { json } => {
                    let Some(list) = report(store.list()) else { return ExitCode::FAILURE };
                    if json {
                        println!("{}", commands::ascii_json(&commands::accounts_json(&list)));
                    } else {
                        print!("{}", commands::format_accounts(&list));
                    }
                    ExitCode::SUCCESS
                }
                AccountsCommand::Default(sel) => ok(report(store.set_default(&sel))
                    .map(|a| println!("Default account: {} ({})", a.display_name, a.profile_id))
                    .is_some()),
                AccountsCommand::Remove(sel) => ok(report(store.remove(&sel))
                    .map(|a| println!("Removed {} ({}) and its saved sign-in.", a.display_name, a.profile_id))
                    .is_some()),
            }
        }
        Command::Login { cli: false, .. } => {
            ensure_console(false);
            let store = match account_store() {
                Ok(s) => s,
                Err(code) => return code,
            };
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
            let Some(rt) = new_runtime() else { return ExitCode::FAILURE };
            let auth = ubiservices(0);
            let r = rt.block_on(commands::complete_web_login(auth.as_ref(), &store, &capture));
            ok(report(r)
                .map(|a| {
                    let default = if a.default { " (default)" } else { "" };
                    println!("Signed in as {} ({}){default}.", a.display_name, a.profile_id);
                })
                .is_some())
        }
        Command::Login { cli: true, email } => {
            ensure_console(true);
            let store = match account_store() {
                Ok(s) => s,
                Err(code) => return code,
            };
            let Some(rt) = new_runtime() else { return ExitCode::FAILURE };
            let auth = ubiservices(0);
            let r = rt.block_on(commands::login(auth.as_ref(), &store, email, &mut StdioPrompter));
            ok(report(r)
                .map(|a| {
                    let default = if a.default { " (default)" } else { "" };
                    println!("Signed in as {} ({}){default}.", a.display_name, a.profile_id);
                })
                .is_some())
        }
        Command::Verify { product_id, dir, json } => {
            ensure_console(false);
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
            if json {
                println!("{}", commands::ascii_json(&report));
            } else {
                print!("{}", verify::format_report(&report));
            }
            if report.is_clean() { ExitCode::SUCCESS } else { ExitCode::from(3) }
        }
        Command::Setup(args) => setup_command(args),
        Command::Install(args) => install_command(args, false),
        Command::Update(args) => install_command(args, true),
        Command::Uninstall { product_id, dir, json } => {
            ensure_console(false);
            let sink = event_sink(json);
            let daisy_root = daisy_daemon::data_dir().map(|d| d.join("games"));
            let r = commands::uninstall_game(
                product_id,
                dir,
                &WindowsInstallRegistry,
                daisy_root.as_deref(),
                &WindowsLauncherRegistry,
                sink.as_ref(),
            );
            let finished = match &r {
                Ok(rep) => Event::UninstallFinished {
                    product_id,
                    ok: true,
                    removed_files: rep.removed_files,
                    kept_files: rep.kept_files,
                    error: None,
                },
                Err(e) => Event::UninstallFinished { product_id, ok: false, removed_files: 0, kept_files: 0, error: Some(e.event_error()) },
            };
            sink.emit(finished);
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
        Command::Run(args) => {
            let sid = match pipes::current_session_id() {
                Ok(sid) => sid,
                Err(e) => {
                    tracing::error!(error = %e, "cannot determine Windows session id");
                    return ExitCode::FAILURE;
                }
            };
            if !claim_single_instance(sid) {
                tracing::error!(sid, "run: daisy-daemon is already serving this session");
                eprintln!("error: another daisy-daemon is already running in this session");
                return ExitCode::FAILURE;
            }
            let Some(rt) = new_runtime() else { return ExitCode::FAILURE };
            let code = rt.block_on(run_game(args, sid));
            rt.shutdown_timeout(Duration::from_secs(1));
            code
        }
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

    let sid = match pipes::current_session_id() {
        Ok(sid) => sid,
        Err(e) => {
            tracing::error!(error = %e, "cannot determine Windows session id");
            return ExitCode::FAILURE;
        }
    };
    if !claim_single_instance(sid) {
        tracing::info!(sid, "daisy-daemon is already running in this session; exiting");
        return ExitCode::SUCCESS;
    }

    let Some(rt) = new_runtime() else { return ExitCode::FAILURE };
    let code = rt.block_on(run(cli, sid));
    rt.shutdown_timeout(Duration::from_secs(1));
    code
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
            Command::Games { .. } => write!(f, "games"),
            Command::Library { .. } => write!(f, "library"),
            Command::Friends { .. } => write!(f, "friends"),
            Command::Run(r) => write!(f, "run {}", r.product_id),
            Command::Verify { product_id, .. } => write!(f, "verify {product_id}"),
            Command::Install(a) => write!(f, "install {}", a.product_id),
            Command::Update(a) => write!(f, "update {}", a.product_id),
            Command::Uninstall { product_id, .. } => write!(f, "uninstall {product_id}"),
            Command::Setup(a) => write!(f, "setup {:?} {:?}", a.action, a.source),
            Command::Help => write!(f, "help"),
        }
    }
}
