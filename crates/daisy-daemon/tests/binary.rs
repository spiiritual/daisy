use std::fs;
use std::sync::Arc;
use std::time::Duration;

use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::cli::Cli;
use daisy_daemon::handler::{handle_ipc, AppState, StubAvatarProvider};
use daisy_daemon::lifecycle::{wait_for_exit, ExitReason};

#[test]
fn binary_passes_upcswap_install() {
    let exe = env!("CARGO_BIN_EXE_daisy-daemon");
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("upc.exe"), b"the real Ubisoft launcher").unwrap();

    upcswap::install(dir.path(), exe.as_ref(), false).expect("upcswap accepts the daisy-daemon binary");
    assert_eq!(upcswap::status(dir.path()), upcswap::State::Lite);
    assert_eq!(fs::read(dir.path().join("upc.exe")).unwrap(), fs::read(exe).unwrap());

    upcswap::restore(dir.path(), false).unwrap();
    assert_eq!(upcswap::status(dir.path()), upcswap::State::Real);
    assert_eq!(fs::read(dir.path().join("upc.exe")).unwrap(), b"the real Ubisoft launcher");
}

#[test]
fn cli_accepts_ubisoft_flags() {
    let args = ["-upc_uplay_id", "1843", "-uplay_steam_mode", "-upc_game_starter", "-unknown_flag", "foo"];
    let cli = Cli::parse(args.iter().map(|s| s.to_string()));
    assert_eq!(cli.uplay_id, Some(1843));
    assert!(cli.steam_mode);
    assert!(cli.game_starter);
    assert!(!cli.bind_stub_pipes);
    assert_eq!(cli.ignored, vec!["-unknown_flag".to_string(), "foo".to_string()]);

    let cli = Cli::parse(
        ["-upc_uplay_id", "1843", "-upc_old_patch_version", "13416", "--bind-stub-pipes", "-upc_uplay_id"]
            .iter()
            .map(|s| s.to_string()),
    );
    assert_eq!(cli.uplay_id, Some(1843), "a trailing flag without value is ignored, not fatal");
    assert!(cli.bind_stub_pipes);

    let cli = Cli::parse(["-upc_uplay_id", "notanumber"].iter().map(|s| s.to_string()));
    assert_eq!(cli.uplay_id, None);
    assert_eq!(Cli::parse(std::iter::empty()).uplay_id, None);
}

struct NoAuth;

#[async_trait::async_trait]
impl AuthProvider for NoAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

fn state() -> Arc<AppState> {
    Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 1843))
}

#[tokio::test]
async fn lifecycle_exits_after_grace_once_game_leaves() {
    let st = state();
    let ms = Duration::from_millis;

    // Nobody ever connects: exit after the startup timeout.
    let r = wait_for_exit(&st, ms(100), ms(150), ms(10)).await;
    assert_eq!(r, ExitReason::NoGameConnected);

    // A game connects: no exit while it stays connected.
    let st = state();
    let (client, server) = tokio::io::duplex(1024);
    let conn = tokio::spawn(handle_ipc(server, st.clone()));
    let early = tokio::time::timeout(ms(300), wait_for_exit(&st, ms(100), ms(150), ms(10))).await;
    assert!(early.is_err(), "must not exit while a uplay_ipc connection is open");

    // Game closes the pipe: exit once it has been gone for the grace period.
    drop(client);
    conn.await.unwrap().unwrap();
    let t = std::time::Instant::now();
    let r = wait_for_exit(&st, ms(200), ms(150), ms(10)).await;
    assert_eq!(r, ExitReason::GameExited);
    assert!(t.elapsed() >= ms(150), "waited roughly the grace period");
}

/// If the launcher pipes are already taken (real upc.exe running), daisy-daemon logs and exits 1 — no panic.
#[tokio::test(flavor = "multi_thread")]
async fn binary_exits_cleanly_when_pipes_taken() {
    use tokio::net::windows::named_pipe::ServerOptions;
    let sid = daisy_daemon::pipes::current_session_id().unwrap();
    let names = daisy_daemon::pipes::PipeNames::for_session(sid);
    // Hold the game_start pipe ourselves; if the real launcher already holds it, that works too.
    let _held = ServerOptions::new().first_pipe_instance(true).create(&names.game_start).ok();

    let logs = tempfile::tempdir().unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_daisy-daemon"))
        .args(["-upc_uplay_id", "1843", "-uplay_steam_mode", "-upc_game_starter"])
        .env("DAISY_LOG_DIR", logs.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(20), child.wait()).await.expect("exits promptly").unwrap();
    assert_eq!(status.code(), Some(1), "clean failure exit, not a panic (101)");
    let log = fs::read_to_string(logs.path().join("daisy-daemon.log")).unwrap();
    assert!(log.contains("pipe server failed"), "{log}");
    assert!(log.contains("UPC-LITE-MARKER-v1"));
}

#[test]
fn default_grace_covers_observed_stage_gap() {
    // Recon (siege-1 launch): no launcher pipe was connected from 18:59:42 to 19:00:06 (24 s), and
    // uplay_ipc was closed for 27 s between stages. The grace period must comfortably exceed that.
    assert!(daisy_daemon::lifecycle::DEFAULT_GRACE >= Duration::from_secs(60));
}

#[tokio::test]
async fn lifecycle_counts_api_process_as_game_present() {
    use daisy_daemon::handler::handle_api_process;
    let ms = Duration::from_millis;
    let st = state();

    // Stage 1 opens and closes uplay_ipc; stage 2 only holds uplay_api_process.
    let (ipc_client, ipc_server) = tokio::io::duplex(1024);
    let ipc = tokio::spawn(handle_ipc(ipc_server, st.clone()));
    let (api_client, api_server) = tokio::io::duplex(1024);
    let api = tokio::spawn(handle_api_process(api_server, st.clone()));
    drop(ipc_client);
    ipc.await.unwrap().unwrap();

    let early = tokio::time::timeout(ms(300), wait_for_exit(&st, ms(100), ms(150), ms(10))).await;
    assert!(early.is_err(), "an open uplay_api_process connection means the game is still there");

    drop(api_client);
    api.await.unwrap().unwrap();
    let r = tokio::time::timeout(ms(2000), wait_for_exit(&st, ms(100), ms(150), ms(10))).await.unwrap();
    assert_eq!(r, ExitReason::GameExited);
}

#[tokio::test]
async fn lifecycle_startup_timeout_respects_api_process_only_game() {
    use daisy_daemon::handler::handle_api_process;
    let ms = Duration::from_millis;
    let st = state();
    let (_api_client, api_server) = tokio::io::duplex(1024);
    tokio::spawn(handle_api_process(api_server, st.clone()));
    let r = tokio::time::timeout(ms(400), wait_for_exit(&st, ms(100), ms(150), ms(10))).await;
    assert!(r.is_err(), "a connected game process is not 'no game connected'");
}

/// `run` after its child exits: a plain exit (no `game_start`) ends quickly, but once `UbisoftGameLauncher.exe` has
/// sent `game_start` the daemon waits for the game like launcher mode does (live: UNO.exe → UbisoftGameLauncher.exe,
/// and a 10 s "relaunch" wait used to quit before UNO itself connected).
#[tokio::test]
async fn lifecycle_after_child_exit_waits_for_a_launcher_handoff() {
    use daisy_daemon::framing::write_frame;
    use daisy_daemon::handler::handle_game_start;
    use daisy_daemon::lifecycle::wait_after_child_exit;
    use daisy_daemon::proto::GameStartIn;
    use prost::Message;
    let ms = Duration::from_millis;

    // No hand-off: exit after the quick timeout.
    let st = state();
    let r = tokio::time::timeout(ms(2000), wait_after_child_exit(&st, ms(100), ms(5000), ms(5000), ms(10))).await;
    assert_eq!(r.unwrap(), ExitReason::NoGameConnected);

    // A game_start arrives: the quick timeout no longer applies.
    let st = state();
    let (mut client, server) = tokio::io::duplex(4096);
    let gs = tokio::spawn(handle_game_start(server, st.clone()));
    write_frame(&mut client, &GameStartIn::default().encode_to_vec()).await.unwrap();
    for _ in 0..100 {
        if st.game_start_seen() {
            break;
        }
        tokio::time::sleep(ms(10)).await;
    }
    assert!(st.game_start_seen());
    let early = tokio::time::timeout(ms(400), wait_after_child_exit(&st, ms(100), ms(150), ms(5000), ms(10))).await;
    assert!(early.is_err(), "the launcher is starting the game: keep the pipes up");

    // The game connects, then leaves: exit after the hand-off grace.
    let (ipc_client, ipc_server) = tokio::io::duplex(1024);
    let ipc = tokio::spawn(handle_ipc(ipc_server, st.clone()));
    tokio::time::sleep(ms(20)).await;
    drop(ipc_client);
    ipc.await.unwrap().unwrap();
    let r = tokio::time::timeout(ms(2000), wait_after_child_exit(&st, ms(100), ms(150), ms(5000), ms(10))).await;
    assert_eq!(r.unwrap(), ExitReason::GameExited);
    drop(client);
    gs.await.unwrap().unwrap();
}
