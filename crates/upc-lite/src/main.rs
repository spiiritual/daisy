//! upc-lite.exe — sits at the real `upc.exe` path (via `upcswap install`) and serves Siege's pipes.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{fmt, EnvFilter};
use upc_lite::auth::{UbiServicesAuth, UBISERVICES_URL, UBI_APP_ID_CONNECT};
use upc_lite::dmx::DmxClient;
use upc_lite::cli::Cli;
use upc_lite::avatars::{CdnAvatarProvider, AVATAR_CDN_URL};
use upc_lite::handler::{AppState, AvatarProvider, StubAvatarProvider};
use upc_lite::lifecycle::{wait_for_exit, DEFAULT_GRACE, DEFAULT_STARTUP_TIMEOUT};
use upc_lite::pipes::{self, PipeNames};
use upc_lite::proto::SIEGE_PRODUCT_ID;

const MARKER_LEN: usize = upcswap::LITE_MARKER.len();

/// `upcswap` recognises a upc-lite build by this byte string. A byte-array copy in our own `#[used]`
/// static survives LTO and stripping in every profile.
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
    if let Some(d) = std::env::var_os("UPC_LITE_LOG_DIR") {
        return Some(PathBuf::from(d));
    }
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("upc-lite"))
}

fn open_log() -> Option<File> {
    let dir = log_dir()?;
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join("upc-lite.log");
    if fs::metadata(&path).map(|m| m.len() > MAX_LOG_BYTES).unwrap_or(false) {
        let _ = fs::rename(&path, dir.join("upc-lite.old.log"));
    }
    OpenOptions::new().create(true).append(true).open(path).ok()
}

fn init_logging() {
    let level = std::env::var("UPC_LITE_LOG").unwrap_or_else(|_| "info".into());
    // HTTP internals stay quiet even at trace, so request headers (tickets) never reach the log.
    let filter = EnvFilter::try_new(format!("{level},hyper=info,hyper_util=info,reqwest=info,rustls=info,h2=info"))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let file_layer = open_log().map(|f| fmt::layer().with_ansi(false).with_writer(Mutex::new(f)));
    let stderr_layer = cfg!(debug_assertions).then(|| fmt::layer().with_writer(std::io::stderr));
    tracing_subscriber::registry().with(filter).with(file_layer).with(stderr_layer).init();
}

/// Hold a per-session named mutex for the life of the process; `false` if another upc-lite has it.
fn claim_single_instance(sid: u32) -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = format!("Local\\upc-lite-session-{sid}").encode_utf16().chain([0]).collect();
    // SAFETY: valid NUL-terminated name, default security; the handle is deliberately never closed.
    let h = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if h.is_null() {
        tracing::warn!(error = %std::io::Error::last_os_error(), "could not create single-instance mutex; continuing");
        return true;
    }
    // SAFETY: reads the calling thread's last-error value set by CreateMutexW.
    unsafe { GetLastError() != ERROR_ALREADY_EXISTS }
}

async fn run(cli: Cli, sid: u32) -> ExitCode {
    let base = std::env::var("UPC_LITE_UBI_URL").unwrap_or_else(|_| UBISERVICES_URL.into());
    let product_id = cli.uplay_id.unwrap_or(SIEGE_PRODUCT_ID);
    let app_id = std::env::var("UPC_LITE_UBI_APP_ID").unwrap_or_else(|_| UBI_APP_ID_CONNECT.into());
    tracing::info!(product_id, %app_id, "UbiServices application id");
    let auth = Arc::new(UbiServicesAuth::new(base, app_id));
    let avatars: Arc<dyn AvatarProvider> = match std::env::var("UPC_LITE_AVATAR_URL").ok().as_deref() {
        Some("off") => {
            tracing::warn!("avatars disabled (UPC_LITE_AVATAR_URL=off)");
            Arc::new(StubAvatarProvider)
        }
        Some(url) => Arc::new(CdnAvatarProvider::new(url)),
        None => Arc::new(CdnAvatarProvider::new(AVATAR_CDN_URL)),
    };
    let mut state = AppState::new(auth, avatars, product_id);
    // Saves go under the launcher's own directory (`InitRsp.17`), like the real upc.exe's.
    let launcher_dir = std::env::var_os("UPC_LITE_LAUNCHER_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok()?.parent().map(PathBuf::from));
    match launcher_dir {
        Some(dir) => state = state.with_launcher_dir(dir),
        None => tracing::warn!("cannot locate upc-lite's directory; the game gets no savegame directory"),
    }
    match std::env::var("UPC_LITE_DMX_ADDR").ok().as_deref() {
        Some("off") => tracing::warn!("demux disabled (UPC_LITE_DMX_ADDR=off): the game gets the launcher ticket"),
        Some(addr) => match addr.rsplit_once(':').and_then(|(h, p)| Some((h, p.parse::<u16>().ok()?))) {
            Some((host, port)) => state = state.with_game_tickets(Arc::new(DmxClient::tls(host, port))),
            None => tracing::error!(%addr, "UPC_LITE_DMX_ADDR must be host:port or off; demux disabled"),
        },
        None => state = state.with_game_tickets(Arc::new(DmxClient::production())),
    }
    let state = Arc::new(state);

    let (stop, stop_rx) = watch::channel(false);
    let mut server = tokio::spawn(pipes::serve_all(PipeNames::for_session(sid), state.clone(), stop_rx, cli.bind_stub_pipes));

    let code = tokio::select! {
        r = &mut server => {
            // The server task is finished; return without awaiting its handle again.
            return match r {
                Ok(Ok(())) => { tracing::info!("pipe server stopped"); ExitCode::SUCCESS }
                Ok(Err(e)) => { tracing::error!(error = %e, "pipe server failed"); ExitCode::FAILURE }
                Err(e) => { tracing::error!(error = %e, "pipe server panicked"); ExitCode::FAILURE }
            };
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
    code
}

fn main() -> ExitCode {
    let marker = std::hint::black_box(&LITE_MARKER);
    init_logging();
    let cli = Cli::parse(std::env::args().skip(1));
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        marker = %String::from_utf8_lossy(marker),
        uplay_id = ?cli.uplay_id,
        steam_mode = cli.steam_mode,
        game_starter = cli.game_starter,
        bind_stub_pipes = cli.bind_stub_pipes,
        "upc-lite starting"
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
        tracing::info!(sid, "upc-lite is already running in this session; exiting");
        return ExitCode::SUCCESS;
    }

    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "cannot start async runtime");
            return ExitCode::FAILURE;
        }
    };
    let code = rt.block_on(run(cli, sid));
    rt.shutdown_timeout(Duration::from_secs(1));
    code
}
