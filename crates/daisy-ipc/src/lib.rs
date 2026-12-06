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

/// A presence: a friend's, or the one we show to our friends.
///
/// Ubisoft's `friends_service` splits it in two (`Status.OnlineStatus` Offline / Online / InGame, and
/// `Status.ActivityStatus` Normal / Away / Busy / Invisible); here it is one value, and "in game" is
/// [`FriendInfo::game`] being set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PresenceStatus {
    #[default]
    Online,
    Away,
    /// `ActivityStatus.Busy`.
    DoNotDisturb,
    /// Signed in but shown to friends as offline. Never reported for a friend (they look [`Self::Offline`]).
    Invisible,
    Offline,
}

impl PresenceStatus {
    /// The statuses we can pick for ourselves ([`UiCommand::SetPresence`]).
    pub const SELF_SETTABLE: [PresenceStatus; 4] =
        [PresenceStatus::Online, PresenceStatus::Away, PresenceStatus::DoNotDisturb, PresenceStatus::Invisible];
}

/// The game a friend is in.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendGame {
    /// The Ubisoft product (uplay) id, e.g. `635` for Rainbow Six Siege.
    pub product_id: u32,
    /// The product name as the friend's launcher reported it, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One accepted friend. No secrets: ids and names are what any friend of theirs can see.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendInfo {
    pub profile_id: String,
    pub display_name: String,
    pub presence: PresenceStatus,
    /// Set while they are in a game (`OnlineStatus.InGame`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game: Option<FriendGame>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub favorite: bool,
}

impl FriendInfo {
    /// Display group, in list order: 0 online, 1 in game, 2 away, 3 offline.
    pub fn group_rank(&self) -> u8 {
        match self.presence {
            PresenceStatus::Offline | PresenceStatus::Invisible => 3,
            PresenceStatus::Away => 2,
            _ if self.game.is_some() => 1,
            PresenceStatus::Online | PresenceStatus::DoNotDisturb => 0,
        }
    }
}

/// Sort for display: online, in game, away, offline; favourites first in each group, then by name (case-insensitive),
/// then by id so the order is total.
pub fn sort_friends(friends: &mut [FriendInfo]) {
    friends.sort_by(|a, b| {
        (a.group_rank(), !a.favorite, a.display_name.to_lowercase(), &a.profile_id).cmp(&(
            b.group_rank(),
            !b.favorite,
            b.display_name.to_lowercase(),
            &b.profile_id,
        ))
    });
}

/// A pending friend request someone sent us.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendRequestInfo {
    pub profile_id: String,
    pub display_name: String,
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
        /// Accepted friends, sorted by [`sort_friends`]. Absent from older daemons (empty).
        #[serde(default)]
        friends: Vec<FriendInfo>,
        /// Pending incoming friend requests. Absent from older daemons (empty).
        #[serde(default)]
        requests: Vec<FriendRequestInfo>,
        /// The presence we show to friends (the last [`UiCommand::SetPresence`]). Absent from older daemons.
        #[serde(default)]
        presence: PresenceStatus,
    },
    /// The friends list or the pending requests changed. Both are complete lists, `friends` sorted by
    /// [`sort_friends`].
    FriendsUpdated { friends: Vec<FriendInfo>, requests: Vec<FriendRequestInfo> },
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
    /// Show us to friends as `status` (one of [`PresenceStatus::SELF_SETTABLE`]; `Offline` is treated as `Invisible`).
    SetPresence { status: PresenceStatus },
    /// Reload the friends list from Ubisoft (reconnects the friends service).
    RefreshFriends,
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
            friends: vec![friend("f1", "Kestrel", PresenceStatus::Online, Some(635))],
            requests: vec![FriendRequestInfo { profile_id: "r1".into(), display_name: "Corvid".into() }],
            presence: PresenceStatus::Away,
        };
        let line = to_line(&snap).unwrap();
        assert_eq!(line.matches('\n').count(), 1, "exactly one line");
        assert!(line.ends_with('\n'));
        assert_eq!(from_line::<DaemonEvent>(&line).unwrap(), snap);

        for e in [
            DaemonEvent::Snapshot {
                session: None,
                active_game_pids: vec![],
                product_id: 1843,
                overlay_open: true,
                friends: vec![],
                requests: vec![],
                presence: PresenceStatus::Online,
            },
            DaemonEvent::FriendsUpdated { friends: vec![friend("a", "A", PresenceStatus::Offline, None)], requests: vec![] },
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

    fn friend(id: &str, name: &str, presence: PresenceStatus, game: Option<u32>) -> FriendInfo {
        FriendInfo {
            profile_id: id.into(),
            display_name: name.into(),
            presence,
            game: game.map(|product_id| FriendGame { product_id, name: None }),
            favorite: false,
        }
    }

    #[test]
    fn snapshots_from_older_daemons_still_parse() {
        let old = r#"{"type":"Snapshot","session":null,"active_game_pids":[7],"product_id":3352,"overlay_open":false}"#;
        match from_line::<DaemonEvent>(old).unwrap() {
            DaemonEvent::Snapshot { friends, requests, presence, active_game_pids, .. } => {
                assert!(friends.is_empty() && requests.is_empty());
                assert_eq!(presence, PresenceStatus::Online);
                assert_eq!(active_game_pids, [7]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn friend_commands_and_events_are_tagged() {
        assert_eq!(
            to_line(&UiCommand::SetPresence { status: PresenceStatus::DoNotDisturb }).unwrap(),
            "{\"type\":\"SetPresence\",\"status\":\"DoNotDisturb\"}\n"
        );
        assert_eq!(to_line(&UiCommand::RefreshFriends).unwrap(), "{\"type\":\"RefreshFriends\"}\n");
        let line = to_line(&DaemonEvent::FriendsUpdated {
            friends: vec![FriendInfo {
                game: Some(FriendGame { product_id: 635, name: Some("Rainbow Six Siege".into()) }),
                ..friend("f", "Moth", PresenceStatus::Online, None)
            }],
            requests: vec![],
        })
        .unwrap();
        assert_eq!(
            line,
            "{\"type\":\"FriendsUpdated\",\"friends\":[{\"profile_id\":\"f\",\"display_name\":\"Moth\",\"presence\":\"Online\",\
             \"game\":{\"product_id\":635,\"name\":\"Rainbow Six Siege\"}}],\"requests\":[]}\n"
        );
    }

    #[test]
    fn friends_sort_online_in_game_away_offline() {
        use PresenceStatus::*;
        let mut list = vec![
            friend("1", "zed", Offline, None),
            friend("2", "Away guy", Away, Some(635)),
            friend("3", "beta", Online, Some(3352)),
            friend("4", "Alpha", Online, Some(635)),
            friend("5", "busy", DoNotDisturb, None),
            friend("6", "Carl", Online, None),
            FriendInfo { favorite: true, ..friend("7", "zz fav", Offline, None) },
        ];
        sort_friends(&mut list);
        let names: Vec<_> = list.iter().map(|f| f.display_name.as_str()).collect();
        assert_eq!(names, ["busy", "Carl", "Alpha", "beta", "Away guy", "zz fav", "zed"]);
    }

    #[test]
    fn session_summary_has_no_secret_fields() {
        let json = serde_json::to_value(SessionSummary::default()).unwrap();
        let mut keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["display_name", "profile_id", "username"]);
    }
}
