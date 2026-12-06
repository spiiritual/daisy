//! The overlay's state, independent of GPUI and Win32.

use daisy_ipc::{DaemonEvent, FriendInfo, FriendRequestInfo, PresenceStatus, SessionSummary};

use crate::control::ControlMsg;

/// What opened the overlay most recently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerSource {
    Hotkey,
    /// The game's own "Open Overlay" button (`IpcReq.9`), with its `OverlayShowReq.section`.
    InGame { section: u32 },
}

impl std::fmt::Display for TriggerSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TriggerSource::Hotkey => f.write_str("Shift+F2"),
            TriggerSource::InGame { section } => write!(f, "In-game button (section {section})"),
        }
    }
}

/// What the UI should do in response to an event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Intent {
    None,
    /// Show the overlay over the game. `game_pid` is the process that asked, if known (preferred for the HWND lookup).
    Open { source: TriggerSource, game_pid: Option<u32> },
    Close,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverlayModel {
    /// Connected to `daisy-daemon`'s control pipe.
    pub connected: bool,
    pub session: Option<SessionSummary>,
    pub active_game_pids: Vec<u32>,
    /// `None` until the first snapshot.
    pub product_id: Option<u32>,
    /// Whether the overlay window is currently shown (owned by the UI; set via [`OverlayModel::set_open`]).
    pub open: bool,
    pub last_trigger: Option<TriggerSource>,
    /// The account's friends (sorted by the daemon) and pending incoming friend requests.
    pub friends: Vec<FriendInfo>,
    pub requests: Vec<FriendRequestInfo>,
    /// The presence the daemon shows us as; `None` until the first snapshot.
    pub presence: Option<PresenceStatus>,
    /// Bumped whenever `friends` / `requests` / `presence` change, so the view knows to re-apply them.
    pub friends_rev: u64,
}

impl OverlayModel {
    /// Fold one control-pipe message into the model and say what the UI should do about it.
    pub fn apply_control(&mut self, msg: ControlMsg) -> Intent {
        match msg {
            ControlMsg::Connected => {
                self.connected = true;
                Intent::None
            }
            ControlMsg::Disconnected => {
                self.connected = false;
                Intent::None
            }
            ControlMsg::Event(ev) => self.apply_event(ev),
        }
    }

    fn apply_event(&mut self, ev: DaemonEvent) -> Intent {
        match ev {
            DaemonEvent::Snapshot { session, active_game_pids, product_id, overlay_open: _, friends, requests, presence } => {
                // `overlay_open` is the daemon's view; the UI is the authority (the control client re-asserts
                // `SetOverlayOpen { open: true }` after a reconnect if the overlay is still up).
                self.session = session;
                self.active_game_pids = active_game_pids;
                self.product_id = Some(product_id);
                self.set_friends(friends, requests);
                self.presence = Some(presence);
                Intent::None
            }
            DaemonEvent::FriendsUpdated { friends, requests } => {
                self.set_friends(friends, requests);
                Intent::None
            }
            DaemonEvent::OverlayShowRequested { section, game_pid } => {
                if self.open {
                    // Already up: just record who asked; don't re-run the open flow.
                    self.last_trigger = Some(TriggerSource::InGame { section });
                    Intent::None
                } else {
                    Intent::Open { source: TriggerSource::InGame { section }, game_pid }
                }
            }
            DaemonEvent::SessionUpdated { session } => {
                self.session = Some(session);
                Intent::None
            }
            DaemonEvent::GamePidsUpdated { active_game_pids } => {
                self.active_game_pids = active_game_pids;
                Intent::None
            }
            // The daemon echoing our own `SetOverlayOpen`, or its fail-safe close while we were disconnected; the
            // UI stays the authority on whether its window is shown (as for `Snapshot.overlay_open`).
            DaemonEvent::OverlayStateChanged { .. } => Intent::None,
        }
    }

    fn set_friends(&mut self, friends: Vec<FriendInfo>, requests: Vec<FriendRequestInfo>) {
        self.friends = friends;
        self.requests = requests;
        self.friends_rev += 1;
    }

    /// `Shift+F2`: toggle.
    pub fn hotkey(&self) -> Intent {
        if self.open {
            Intent::Close
        } else {
            Intent::Open { source: TriggerSource::Hotkey, game_pid: None }
        }
    }

    /// Record that the UI actually opened (with `source`) or closed the overlay.
    pub fn set_open(&mut self, open: bool, source: Option<TriggerSource>) {
        self.open = open;
        if let Some(source) = source {
            self.last_trigger = Some(source);
        }
    }

    /// Pids to search for the game window, the one that asked first.
    pub fn candidate_pids(&self, preferred: Option<u32>) -> Vec<u32> {
        let mut pids: Vec<u32> = preferred.into_iter().collect();
        pids.extend(self.active_game_pids.iter().copied().filter(|p| Some(*p) != preferred));
        pids
    }

    /// `display_name (username)`, or `Not signed in`.
    pub fn user_label(&self) -> String {
        match &self.session {
            None => "Not signed in".into(),
            Some(s) => match (s.display_name.is_empty(), s.username.is_empty()) {
                (true, true) => "Not signed in".into(),
                (false, true) => s.display_name.clone(),
                (true, false) => s.username.clone(),
                (false, false) if s.display_name == s.username => s.display_name.clone(),
                (false, false) => format!("{} ({})", s.display_name, s.username),
            },
        }
    }

    pub fn pids_label(&self) -> String {
        if self.active_game_pids.is_empty() {
            "No game connected".into()
        } else {
            self.active_game_pids.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")
        }
    }

    pub fn product_label(&self) -> String {
        self.product_id.map_or_else(|| "—".into(), |p| p.to_string())
    }

    pub fn trigger_label(&self) -> String {
        self.last_trigger.map_or_else(|| "—".into(), |t| t.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(display: &str, user: &str) -> SessionSummary {
        SessionSummary { profile_id: "p".into(), display_name: display.into(), username: user.into() }
    }

    #[test]
    fn connection_and_snapshot_fill_the_model() {
        let mut m = OverlayModel::default();
        assert_eq!(m.apply_control(ControlMsg::Connected), Intent::None);
        assert!(m.connected);
        let snap = DaemonEvent::Snapshot {
            session: Some(session("Daisy", "daisy_ubi")),
            active_game_pids: vec![7084],
            product_id: 1843,
            overlay_open: false,
            friends: vec![],
            requests: vec![],
            presence: PresenceStatus::Away,
        };
        assert_eq!(m.apply_control(ControlMsg::Event(snap)), Intent::None);
        assert_eq!(m.user_label(), "Daisy (daisy_ubi)");
        assert_eq!(m.pids_label(), "7084");
        assert_eq!(m.product_label(), "1843");
        assert_eq!((m.presence, m.friends_rev), (Some(PresenceStatus::Away), 1));

        let friend = FriendInfo { profile_id: "f".into(), display_name: "Vireo".into(), ..Default::default() };
        let req = FriendRequestInfo { profile_id: "r".into(), display_name: "Corvid".into() };
        let ev = DaemonEvent::FriendsUpdated { friends: vec![friend.clone()], requests: vec![req.clone()] };
        assert_eq!(m.apply_control(ControlMsg::Event(ev)), Intent::None);
        assert_eq!((m.friends.as_slice(), m.requests.as_slice(), m.friends_rev), ([friend].as_slice(), [req].as_slice(), 2));

        m.apply_control(ControlMsg::Event(DaemonEvent::GamePidsUpdated { active_game_pids: vec![] }));
        assert_eq!(m.pids_label(), "No game connected");
        m.apply_control(ControlMsg::Disconnected);
        assert!(!m.connected);
    }

    #[test]
    fn in_game_request_opens_only_when_closed() {
        let mut m = OverlayModel::default();
        let req = DaemonEvent::OverlayShowRequested { section: 3, game_pid: Some(42) };
        let intent = m.apply_control(ControlMsg::Event(req.clone()));
        assert_eq!(intent, Intent::Open { source: TriggerSource::InGame { section: 3 }, game_pid: Some(42) });
        m.set_open(true, Some(TriggerSource::InGame { section: 3 }));
        assert_eq!(m.trigger_label(), "In-game button (section 3)");

        m.set_open(true, Some(TriggerSource::Hotkey));
        assert_eq!(m.apply_control(ControlMsg::Event(req)), Intent::None, "already open");
        assert_eq!(m.last_trigger, Some(TriggerSource::InGame { section: 3 }));
    }

    #[test]
    fn hotkey_toggles() {
        let mut m = OverlayModel::default();
        assert_eq!(m.hotkey(), Intent::Open { source: TriggerSource::Hotkey, game_pid: None });
        m.set_open(true, Some(TriggerSource::Hotkey));
        assert_eq!(m.trigger_label(), "Shift+F2");
        assert_eq!(m.hotkey(), Intent::Close);
        m.set_open(false, None);
        assert_eq!(m.last_trigger, Some(TriggerSource::Hotkey), "closing keeps the last trigger");
    }

    #[test]
    fn labels_handle_missing_data() {
        let mut m = OverlayModel::default();
        assert_eq!(m.user_label(), "Not signed in");
        assert_eq!(m.product_label(), "—");
        assert_eq!(m.trigger_label(), "—");
        m.session = Some(session("", "only_user"));
        assert_eq!(m.user_label(), "only_user");
        m.session = Some(session("Same", "Same"));
        assert_eq!(m.user_label(), "Same");
        m.apply_control(ControlMsg::Event(DaemonEvent::SessionUpdated { session: session("New", "") }));
        assert_eq!(m.user_label(), "New");
    }

    #[test]
    fn candidate_pids_put_the_requester_first_without_duplicates() {
        let m = OverlayModel { active_game_pids: vec![1, 2, 3], ..Default::default() };
        assert_eq!(m.candidate_pids(Some(2)), [2, 1, 3]);
        assert_eq!(m.candidate_pids(Some(9)), [9, 1, 2, 3]);
        assert_eq!(m.candidate_pids(None), [1, 2, 3]);
    }
}
