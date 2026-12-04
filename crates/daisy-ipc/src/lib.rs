//! The Daisy control pipe: how `daisy-daemon` and `daisy-app` talk.
//!
//! Transport: the named pipe [`control_pipe_name`], one JSON object per line (`\n`-terminated) in each direction.
//! The daemon sends [`DaemonEvent`]s (a [`DaemonEvent::Snapshot`] first, on every connect); the app sends
//! [`UiCommand`]s. Nothing secret ever crosses this pipe: no tickets, emails or CD keys.
//!
//! This crate is deliberately tiny (serde only) so the UI can depend on it without pulling in networking or TLS.

use serde::{Deserialize, Serialize};

/// `\\.\pipe\terminal_<sid>_daisy_control` for Windows session `session_id`.
pub fn control_pipe_name(session_id: u32) -> String {
    format!(r"\\.\pipe\terminal_{session_id}_daisy_control")
}

/// Who is signed in, as far as the UI needs to know. Never carries tickets, emails or other secrets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub profile_id: String,
    pub display_name: String,
    pub username: String,
}

/// Daemon → app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DaemonEvent {
    /// The whole current state; sent on connect and in answer to [`UiCommand::RequestSnapshot`].
    Snapshot {
        session: Option<SessionSummary>,
        /// Pids of the game processes with an initialised `uplay_ipc` connection (sorted, no duplicates).
        active_game_pids: Vec<u32>,
        product_id: u32,
        overlay_open: bool,
    },
    /// The game asked for the overlay (`IpcReq.9`, e.g. Siege's "Open Overlay" button).
    OverlayShowRequested {
        /// `OverlayShowReq.2` (`1` = home/default).
        section: u32,
        /// The pid of the game process that asked, if its connection has sent `InitReq`.
        game_pid: Option<u32>,
    },
    /// UbiServices sign-in succeeded.
    SessionUpdated { session: SessionSummary },
    /// The set of connected game processes changed.
    GamePidsUpdated { active_game_pids: Vec<u32> },
    /// The daemon's overlay state changed (a [`UiCommand::SetOverlayOpen`] that changed it, or the daemon closing
    /// the overlay itself when the last UI client disconnected). Not sent for no-op commands.
    OverlayStateChanged { open: bool },
}

/// App → daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum UiCommand {
    /// The overlay is now shown (`true`) or hidden (`false`); the daemon tells every game connection.
    SetOverlayOpen { open: bool },
    /// Ask for a fresh [`DaemonEvent::Snapshot`].
    RequestSnapshot,
}

/// One message as a protocol line: compact JSON plus the trailing `\n`.
pub fn to_line<T: Serialize>(msg: &T) -> serde_json::Result<String> {
    let mut s = serde_json::to_string(msg)?;
    s.push('\n');
    Ok(s)
}

/// Parse one protocol line (surrounding whitespace, including the `\n` / `\r\n`, is ignored).
pub fn from_line<'a, T: Deserialize<'a>>(line: &'a str) -> serde_json::Result<T> {
    serde_json::from_str(line.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_name_is_per_session() {
        assert_eq!(control_pipe_name(1), r"\\.\pipe\terminal_1_daisy_control");
        assert_eq!(control_pipe_name(42), r"\\.\pipe\terminal_42_daisy_control");
    }

    #[test]
    fn events_are_tagged_json_lines() {
        let e = DaemonEvent::OverlayShowRequested { section: 1, game_pid: Some(7084) };
        let line = to_line(&e).unwrap();
        assert_eq!(line, "{\"type\":\"OverlayShowRequested\",\"section\":1,\"game_pid\":7084}\n");
        assert_eq!(from_line::<DaemonEvent>(&line).unwrap(), e);

        let snap = DaemonEvent::Snapshot {
            session: Some(SessionSummary { profile_id: "p".into(), display_name: "D".into(), username: "u".into() }),
            active_game_pids: vec![1, 2],
            product_id: 1843,
            overlay_open: false,
        };
        let line = to_line(&snap).unwrap();
        assert_eq!(line.matches('\n').count(), 1, "exactly one line");
        assert!(line.ends_with('\n'));
        assert_eq!(from_line::<DaemonEvent>(&line).unwrap(), snap);

        for e in [
            DaemonEvent::Snapshot { session: None, active_game_pids: vec![], product_id: 1843, overlay_open: true },
            DaemonEvent::SessionUpdated { session: SessionSummary::default() },
            DaemonEvent::GamePidsUpdated { active_game_pids: vec![3] },
            DaemonEvent::OverlayStateChanged { open: true },
        ] {
            assert_eq!(from_line::<DaemonEvent>(&to_line(&e).unwrap()).unwrap(), e);
        }
    }

    #[test]
    fn commands_round_trip_and_accept_crlf() {
        assert_eq!(to_line(&UiCommand::SetOverlayOpen { open: true }).unwrap(), "{\"type\":\"SetOverlayOpen\",\"open\":true}\n");
        assert_eq!(to_line(&UiCommand::RequestSnapshot).unwrap(), "{\"type\":\"RequestSnapshot\"}\n");
        assert_eq!(from_line::<UiCommand>("{\"type\":\"SetOverlayOpen\",\"open\":false}\r\n").unwrap(), UiCommand::SetOverlayOpen { open: false });
        assert_eq!(from_line::<UiCommand>("{\"type\":\"RequestSnapshot\"}").unwrap(), UiCommand::RequestSnapshot);
        assert!(from_line::<UiCommand>("{\"type\":\"Nope\"}").is_err());
    }

    #[test]
    fn session_summary_has_no_secret_fields() {
        let json = serde_json::to_value(SessionSummary::default()).unwrap();
        let mut keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["display_name", "profile_id", "username"]);
    }
}
