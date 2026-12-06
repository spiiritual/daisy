//! When daisy-daemon should quit on its own.

use std::time::Duration;

use crate::handler::AppState;

/// Siege restarts itself twice during start-up. In the recon launch no launcher pipe was connected
/// for 24 s between stages (27 s on `uplay_ipc`), so "no game connected" only means "game gone"
/// after well over that.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(60);
/// If no game ever connects (e.g. the launch failed), don't hold the pipes forever.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// The game connected, then every game connection stayed closed for the grace period.
    GameExited,
    /// No game connection within the startup timeout.
    NoGameConnected,
}

/// `run`'s rule once the process it started has exited. A game's own exe often just hands off to the launcher chain
/// (`UNO.exe` → `UbisoftGameLauncher.exe` → `game_start` → the real game), so:
///
/// - until a `game_start` request arrives, it's treated as a self-relaunch: exit if no game connects, or the game
///   leaves, within `quick`;
/// - once one has (`AppState::game_start_seen`), the game is starting the launcher way: wait as long as launcher mode
///   does (`handoff_grace` / `handoff_startup`, normally [`DEFAULT_GRACE`] / [`DEFAULT_STARTUP_TIMEOUT`]).
pub async fn wait_after_child_exit(
    state: &AppState,
    quick: Duration,
    handoff_grace: Duration,
    handoff_startup: Duration,
    poll: Duration,
) -> ExitReason {
    let started = tokio::time::Instant::now();
    loop {
        let (grace, startup) = if state.game_start_seen() { (handoff_grace, handoff_startup) } else { (quick, quick) };
        if let Some(since) = state.game_idle_since() {
            if since.elapsed() >= grace {
                return ExitReason::GameExited;
            }
        } else if !state.game_served() && started.elapsed() >= startup {
            return ExitReason::NoGameConnected;
        }
        tokio::time::sleep(poll).await;
    }
}

/// Resolve when daisy-daemon should exit; polls `state` every `poll`.
pub async fn wait_for_exit(state: &AppState, grace: Duration, startup_timeout: Duration, poll: Duration) -> ExitReason {
    let started = tokio::time::Instant::now();
    loop {
        if let Some(since) = state.game_idle_since() {
            if since.elapsed() >= grace {
                return ExitReason::GameExited;
            }
        } else if !state.game_served() && started.elapsed() >= startup_timeout {
            return ExitReason::NoGameConnected;
        }
        tokio::time::sleep(poll).await;
    }
}
