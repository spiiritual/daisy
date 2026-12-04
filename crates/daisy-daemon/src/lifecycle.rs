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
