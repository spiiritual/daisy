//! When daisy-daemon should quit on its own.

use std::time::Duration;

use crate::handler::AppState;

/// Siege restarts itself twice during start-up; in the recon launch no launcher pipe was connected for 24 s between
/// stages (27 s on `uplay_ipc`), so "no game connected" only means "game gone" after well over that.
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

/// Polls `state` every `poll` until the game has been gone for `grace` or never came within `startup`, both read
/// from `limits` on each poll.
async fn wait(state: &AppState, poll: Duration, limits: impl Fn() -> (Duration, Duration)) -> ExitReason {
    let started = tokio::time::Instant::now();
    loop {
        let (grace, startup) = limits();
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

/// `run`'s rule once the process it started has exited. A game's own exe often just hands off to the launcher chain
/// (`UNO.exe` → `UbisoftGameLauncher.exe` → `game_start` → the real game), so until a `game_start` request arrives
/// both limits are `quick` (a self-relaunch); after one, launcher mode's `handoff_grace` / `handoff_startup` apply.
pub async fn wait_after_child_exit(
    state: &AppState,
    quick: Duration,
    handoff_grace: Duration,
    handoff_startup: Duration,
    poll: Duration,
) -> ExitReason {
    wait(state, poll, || if state.game_start_seen() { (handoff_grace, handoff_startup) } else { (quick, quick) }).await
}

/// Resolve when daisy-daemon should exit; polls `state` every `poll`.
pub async fn wait_for_exit(state: &AppState, grace: Duration, startup_timeout: Duration, poll: Duration) -> ExitReason {
    wait(state, poll, || (grace, startup_timeout)).await
}
