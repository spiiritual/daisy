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

/// What a friend picker is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PickerPurpose {
    /// The game wants to know who was picked (`ShowFriendSelectionUIReq` / `OverlayShowFriendSelectionReq`); it
    /// does whatever it does with them itself.
    #[default]
    Select,
    /// The game asked us to invite whoever is picked to it (`ShowInviteFriendsToGameUIReq`): the daemon sends the
    /// invites.
    Invite,
}

/// A game is waiting for the user to pick friends ([`DaemonEvent::FriendPickerRequested`]). Answer it with
/// [`UiCommand::SubmitFriendPicker`] (an empty selection cancels).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendPicker {
    /// Daemon-assigned; unique for the daemon's lifetime.
    pub picker_id: u32,
    /// The game process that asked, if its connection has sent `InitReq`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_pid: Option<u32>,
    /// The Ubisoft product the game is (for the picker's title).
    pub product_id: u32,
    /// Only these profile ids may be picked; empty: any friend.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed: Vec<String>,
    /// The most friends that may be picked (at least 1).
    pub max_picks: u32,
    #[serde(default)]
    pub purpose: PickerPurpose,
}

/// A game invite a friend sent us.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameInviteInfo {
    /// Daemon-assigned; answer with [`UiCommand::RespondGameInvite`].
    pub invite_id: u32,
    pub from_profile_id: String,
    /// The sender's name as our friends list knows it.
    pub from_name: String,
    pub product_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
}

/// Which [`UiCommand`] an [`DaemonEvent::ActionResult`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ActionKind {
    AcceptFriendRequest,
    DeclineFriendRequest,
    AddFriend,
    SendGameInvite,
    RespondGameInvite,
    SubmitFriendPicker,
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
        /// Friend pickers games are still waiting on (oldest first). Absent from older daemons (empty).
        #[serde(default)]
        pickers: Vec<FriendPicker>,
        /// Game invites not yet answered (oldest first). Absent from older daemons (empty).
        #[serde(default)]
        invites: Vec<GameInviteInfo>,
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
    /// A game wants the user to pick friends (its "invite friends" button). The overlay should open the picker.
    FriendPickerRequested { picker: FriendPicker },
    /// A picker is no longer waiting (answered, cancelled, or its game went away): close it if it is showing.
    FriendPickerClosed { picker_id: u32 },
    /// A friend invited us to a game.
    GameInviteReceived { invite: GameInviteInfo },
    /// An invite was answered (here or by the game) or withdrawn.
    GameInviteClosed { invite_id: u32 },
    /// The outcome of an action command, sent only to the client that asked. `message` is for people (a toast):
    /// short, never a ticket or other secret.
    ActionResult { action_id: u64, action: ActionKind, ok: bool, message: String },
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
    // The commands below are actions: each carries a client-chosen `action_id` and is answered with exactly one
    // [`DaemonEvent::ActionResult`] carrying it.
    /// Accept someone's friend request (`friends_service` `AcceptFriendshipReq`).
    AcceptFriendRequest { action_id: u64, profile_id: String },
    /// Decline someone's friend request (`DeclineFriendshipReq`).
    DeclineFriendRequest { action_id: u64, profile_id: String },
    /// Send a friend request to the Ubisoft player with this name (looked up with UbiServices, then
    /// `RequestFriendshipsReq`).
    AddFriend { action_id: u64, name: String },
    /// Invite a friend to the running game (`JoinGameInvitationReq`).
    SendGameInvite { action_id: u64, profile_id: String },
    /// Accept or decline a [`GameInviteInfo`].
    RespondGameInvite { action_id: u64, invite_id: u32, accept: bool },
    /// Answer a [`FriendPicker`]: the picked profile ids (at most `max_picks`, all allowed); empty cancels.
    SubmitFriendPicker { action_id: u64, picker_id: u32, selected: Vec<String> },
}

impl UiCommand {
    /// The `action_id` of an action command (one answered by [`DaemonEvent::ActionResult`]).
    pub fn action_id(&self) -> Option<u64> {
        match self {
            UiCommand::AcceptFriendRequest { action_id, .. }
            | UiCommand::DeclineFriendRequest { action_id, .. }
            | UiCommand::AddFriend { action_id, .. }
            | UiCommand::SendGameInvite { action_id, .. }
            | UiCommand::RespondGameInvite { action_id, .. }
            | UiCommand::SubmitFriendPicker { action_id, .. } => Some(*action_id),
            UiCommand::SetOverlayOpen { .. } | UiCommand::RequestSnapshot | UiCommand::SetPresence { .. } | UiCommand::RefreshFriends => {
                None
            }
        }
    }

    /// Which action this is, for an action command.
    pub fn action_kind(&self) -> Option<ActionKind> {
        Some(match self {
            UiCommand::AcceptFriendRequest { .. } => ActionKind::AcceptFriendRequest,
            UiCommand::DeclineFriendRequest { .. } => ActionKind::DeclineFriendRequest,
            UiCommand::AddFriend { .. } => ActionKind::AddFriend,
            UiCommand::SendGameInvite { .. } => ActionKind::SendGameInvite,
            UiCommand::RespondGameInvite { .. } => ActionKind::RespondGameInvite,
            UiCommand::SubmitFriendPicker { .. } => ActionKind::SubmitFriendPicker,
            _ => return None,
        })
    }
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
            pickers: vec![FriendPicker { picker_id: 4, game_pid: Some(9), product_id: 3352, allowed: vec![], max_picks: 1, purpose: PickerPurpose::Select }],
            invites: vec![GameInviteInfo { invite_id: 2, from_profile_id: "f1".into(), from_name: "Kestrel".into(), product_id: 3352, product_name: None }],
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
                pickers: vec![],
                invites: vec![],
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
            DaemonEvent::Snapshot { friends, requests, presence, active_game_pids, pickers, invites, .. } => {
                assert!(friends.is_empty() && requests.is_empty() && pickers.is_empty() && invites.is_empty());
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
    fn action_commands_carry_their_id_and_round_trip() {
        let cmds = [
            UiCommand::AcceptFriendRequest { action_id: 1, profile_id: "p".into() },
            UiCommand::DeclineFriendRequest { action_id: 2, profile_id: "p".into() },
            UiCommand::AddFriend { action_id: 3, name: "Kestrel_9".into() },
            UiCommand::SendGameInvite { action_id: 4, profile_id: "p".into() },
            UiCommand::RespondGameInvite { action_id: 5, invite_id: 7, accept: true },
            UiCommand::SubmitFriendPicker { action_id: 6, picker_id: 8, selected: vec!["a".into(), "b".into()] },
        ];
        for (i, c) in cmds.iter().enumerate() {
            assert_eq!(c.action_id(), Some(i as u64 + 1));
            assert!(c.action_kind().is_some());
            assert_eq!(&from_line::<UiCommand>(&to_line(c).unwrap()).unwrap(), c);
        }
        assert_eq!(
            to_line(&cmds[4]).unwrap(),
            "{\"type\":\"RespondGameInvite\",\"action_id\":5,\"invite_id\":7,\"accept\":true}\n"
        );
        assert_eq!(UiCommand::RefreshFriends.action_id(), None);
        assert_eq!(UiCommand::SetOverlayOpen { open: true }.action_kind(), None);
    }

    #[test]
    fn picker_invite_and_result_events_round_trip() {
        let picker = FriendPicker { picker_id: 3, game_pid: None, product_id: 3352, allowed: vec!["x".into()], max_picks: 4, purpose: PickerPurpose::Invite };
        let line = to_line(&DaemonEvent::FriendPickerRequested { picker: picker.clone() }).unwrap();
        assert_eq!(
            line,
            "{\"type\":\"FriendPickerRequested\",\"picker\":{\"picker_id\":3,\"product_id\":3352,\"allowed\":[\"x\"],\"max_picks\":4,\"purpose\":\"Invite\"}}\n"
        );
        for e in [
            DaemonEvent::FriendPickerRequested { picker },
            DaemonEvent::FriendPickerClosed { picker_id: 3 },
            DaemonEvent::GameInviteReceived {
                invite: GameInviteInfo { invite_id: 1, from_profile_id: "f".into(), from_name: "Moth".into(), product_id: 635, product_name: Some("Siege".into()) },
            },
            DaemonEvent::GameInviteClosed { invite_id: 1 },
            DaemonEvent::ActionResult { action_id: 9, action: ActionKind::AddFriend, ok: false, message: "No Ubisoft player named x".into() },
        ] {
            assert_eq!(from_line::<DaemonEvent>(&to_line(&e).unwrap()).unwrap(), e);
        }
        // A picker from a daemon that leaves `purpose` out is a plain selection.
        let p: FriendPicker = serde_json::from_str(r#"{"picker_id":1,"product_id":2,"max_picks":1}"#).unwrap();
        assert_eq!((p.purpose, p.allowed.len(), p.game_pid), (PickerPurpose::Select, 0, None));
    }

    #[test]
    fn session_summary_has_no_secret_fields() {
        let json = serde_json::to_value(SessionSummary::default()).unwrap();
        let mut keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["display_name", "profile_id", "username"]);
    }
}
