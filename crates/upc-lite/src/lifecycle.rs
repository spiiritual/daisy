//! When upc-lite should quit on its own.

use std::time::Duration;

use crate::handler::AppState;

/// Siege restarts itself twice during start-up (three `uplay_ipc` connections, seconds apart), so
/// "no game connected" only means "game gone" after this long.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(15);
/// If no game ever connects (e.g. the launch failed), don't hold the pipes forever.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// The game connected, then every `uplay_ipc` connection stayed closed for the grace period.
    GameExited,
    /// No `uplay_ipc` connection within the startup timeout.
    NoGameConnected,
}

/// Resolve when upc-lite should exit; polls `state` every `poll`.
pub async fn wait_for_exit(state: &AppState, grace: Duration, startup_timeout: Duration, poll: Duration) -> ExitReason {
    let started = tokio::time::Instant::now();
    loop {
        if let Some(since) = state.ipc_idle_since() {
            if since.elapsed() >= grace {
                return ExitReason::GameExited;
            }
        } else if !state.ipc_served() && started.elapsed() >= startup_timeout {
            return ExitReason::NoGameConnected;
        }
        tokio::time::sleep(poll).await;
    }
}
