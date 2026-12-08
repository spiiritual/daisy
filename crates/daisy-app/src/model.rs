//! The overlay's state, independent of GPUI and Win32.

use daisy_ipc::{
    ActionKind, ChatChannelInfo, ChatMessageInfo, ClubInfo, DaemonEvent, FriendInfo, FriendPicker, FriendRequestInfo,
    GameInviteInfo, OverlayInput, OverlaySurfaceInfo, PresenceStatus, SessionSummary,
};

use crate::control::ControlMsg;
use crate::state::Panel;

/// The panel the game's "Open Overlay" request asks for (`OverlayShowReq.section`, `uplaydll.OverlaySection`):
/// `2` Achievements, `4` Chat, `5` Friends, `6` Party and `10` PendingGameInvites (both Friends), `7` Rewards,
/// `11` Challenges, `12` GameOptions (Settings). `0` Show, `1` Home, `3` Actions, `8` Shop, `9` ProductActivation: none.
pub fn panel_for_section(section: u32) -> Option<Panel> {
    Some(match section {
        2 => Panel::Achievements,
        4 => Panel::Chat,
        5 | 6 | 10 => Panel::Friends,
        7 => Panel::Rewards,
        11 => Panel::Challenges,
        12 => Panel::Settings,
        _ => return None,
    })
}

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
    /// Already open: bring this panel up (the game asked for a section).
    ShowPanel(Panel),
    /// The game wants a friend picked (or friends invited): show the picker, opening the overlay if needed.
    ShowPicker(FriendPicker),
    /// That picker is done (answered, cancelled, or the game went away).
    PickerClosed(u32),
    /// A friend invited us to a game: tell the user.
    InviteReceived(GameInviteInfo),
    /// A new chat message (someone else's, or our own sent one coming back) was added to its channel.
    ChatMessage(ChatMessageInfo),
    /// The daemon answered one of our actions.
    ActionResult { action_id: u64, action: ActionKind, ok: bool, message: String },
    /// The control pipe dropped: pending actions won't be answered.
    ConnectionLost,
    /// The daemon that started us is gone: quit (no orphan overlay).
    Quit,
    /// `game_pid`'s surface `generation` took every frame sent so far: the next may go out.
    FrameConsumed { game_pid: u32, generation: u64 },
    /// The player's input in `game_pid`, for the overlay drawn there.
    SurfaceInput { game_pid: u32, input: OverlayInput },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverlayModel {
    /// Connected to `daisy-daemon`'s control pipe.
    pub connected: bool,
    pub session: Option<SessionSummary>,
    pub active_game_pids: Vec<u32>,
    /// Bumped whenever `active_game_pids` changes (a game started or ended).
    pub games_rev: u64,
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
    /// Open friend pickers (oldest first) and game invites, as the daemon has them.
    pub pickers: Vec<FriendPicker>,
    pub invites: Vec<GameInviteInfo>,
    /// Bumped whenever `invites` changes.
    pub invites_rev: u64,
    /// Chat channels (newest first) with the messages loaded so far, as the daemon has them.
    pub chat_channels: Vec<ChatChannelInfo>,
    /// Bumped whenever `chat_channels` changes.
    pub chat_rev: u64,
    /// Level, Units, challenges, rewards and achievements of the running game.
    pub club: ClubInfo,
    /// Bumped whenever `club` changes.
    pub club_rev: u64,
    /// In-game overlay surfaces (`overlay64.dll`), at most one per game process: the overlay draws into the game's
    /// surface instead of its topmost window (see [`crate::offscreen`] and [`OverlayModel::surface_for`]).
    pub overlay_surfaces: Vec<OverlaySurfaceInfo>,
    /// Started by `daisy-daemon` (`--daemon-pid`): quit when its control pipe goes away instead of waiting for
    /// another daemon.
    pub quit_with_daemon: bool,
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
                let was = std::mem::replace(&mut self.connected, false);
                // The daemon cancels its pickers when its last UI goes; its invites come back with the next snapshot.
                self.pickers.clear();
                self.set_invites(Vec::new());
                if was && self.quit_with_daemon { Intent::Quit } else { Intent::ConnectionLost }
            }
            ControlMsg::Event(ev) => self.apply_event(ev),
        }
    }

    fn set_invites(&mut self, invites: Vec<GameInviteInfo>) {
        if invites != self.invites {
            self.invites = invites;
            self.invites_rev += 1;
        }
    }

    fn apply_event(&mut self, ev: DaemonEvent) -> Intent {
        match ev {
            DaemonEvent::Snapshot {
                session,
                active_game_pids,
                product_id,
                overlay_open: _,
                friends,
                requests,
                presence,
                pickers,
                invites,
                chat_channels,
                club,
                overlay_surfaces,
            } => {
                self.overlay_surfaces = overlay_surfaces;
                self.set_chat(chat_channels);
                self.set_club(*club);
                // `overlay_open` is the daemon's view; the UI is the authority (the control client re-asserts
                // `SetOverlayOpen { open: true }` after a reconnect if the overlay is still up).
                self.session = session;
                self.set_game_pids(active_game_pids);
                self.product_id = Some(product_id);
                self.set_friends(friends, requests);
                self.presence = Some(presence);
                self.set_invites(invites);
                self.pickers = pickers;
                // A game is waiting on a picker (we connected late, or reconnected): show the newest.
                self.pickers.last().cloned().map_or(Intent::None, Intent::ShowPicker)
            }
            DaemonEvent::FriendsUpdated { friends, requests } => {
                self.set_friends(friends, requests);
                Intent::None
            }
            DaemonEvent::OverlayShowRequested { section, game_pid } => {
                if self.open {
                    // Already up: just record who asked, and bring up what it asked for; don't re-run the open flow.
                    self.last_trigger = Some(TriggerSource::InGame { section });
                    panel_for_section(section).map_or(Intent::None, Intent::ShowPanel)
                } else {
                    Intent::Open { source: TriggerSource::InGame { section }, game_pid }
                }
            }
            DaemonEvent::FriendPickerRequested { picker } => {
                self.pickers.retain(|p| p.picker_id != picker.picker_id);
                self.pickers.push(picker.clone());
                Intent::ShowPicker(picker)
            }
            DaemonEvent::FriendPickerClosed { picker_id } => {
                self.pickers.retain(|p| p.picker_id != picker_id);
                Intent::PickerClosed(picker_id)
            }
            DaemonEvent::GameInviteReceived { invite } => {
                let mut invites: Vec<_> = self.invites.iter().filter(|i| i.invite_id != invite.invite_id).cloned().collect();
                invites.push(invite.clone());
                self.set_invites(invites);
                Intent::InviteReceived(invite)
            }
            DaemonEvent::GameInviteClosed { invite_id } => {
                let invites = self.invites.iter().filter(|i| i.invite_id != invite_id).cloned().collect();
                self.set_invites(invites);
                Intent::None
            }
            DaemonEvent::ActionResult { action_id, action, ok, message } => Intent::ActionResult { action_id, action, ok, message },
            DaemonEvent::SessionUpdated { session } => {
                self.session = Some(session);
                Intent::None
            }
            DaemonEvent::GamePidsUpdated { active_game_pids } => {
                self.set_game_pids(active_game_pids);
                Intent::None
            }
            // The daemon echoing our own `SetOverlayOpen`, or its fail-safe close while we were disconnected; the
            // UI stays the authority on whether its window is shown (as for `Snapshot.overlay_open`).
            DaemonEvent::OverlayStateChanged { .. } => Intent::None,
            DaemonEvent::ChatUpdated { channels } => {
                self.set_chat(channels);
                Intent::None
            }
            DaemonEvent::ChatMessages { channel_id, messages } => {
                if let Some(c) = self.chat_channels.iter_mut().find(|c| c.id == channel_id) {
                    if c.messages != messages {
                        c.messages = messages;
                        self.chat_rev += 1;
                    }
                }
                Intent::None
            }
            DaemonEvent::ChatMessageReceived { message } => {
                if self.add_chat_message(&message) { Intent::ChatMessage(message) } else { Intent::None }
            }
            DaemonEvent::ClubUpdated { progression, challenges, rewards, achievements, loading, error } => {
                self.set_club(ClubInfo { progression, challenges, rewards, achievements, loading, error });
                Intent::None
            }
            DaemonEvent::OverlaySurfaceUpdated { surface } => {
                self.overlay_surfaces.retain(|s| s.game_pid != surface.game_pid);
                self.overlay_surfaces.push(surface);
                Intent::None
            }
            DaemonEvent::OverlaySurfaceClosed { game_pid, generation } => {
                self.overlay_surfaces.retain(|s| !(s.game_pid == game_pid && s.generation == generation));
                Intent::None
            }
            DaemonEvent::OverlayFrameConsumed { game_pid, generation } => Intent::FrameConsumed { game_pid, generation },
            DaemonEvent::OverlayInput { game_pid, input } => Intent::SurfaceInput { game_pid, input },
        }
    }

    fn set_chat(&mut self, channels: Vec<ChatChannelInfo>) {
        if channels != self.chat_channels {
            self.chat_channels = channels;
            self.chat_rev += 1;
        }
    }

    fn set_club(&mut self, club: ClubInfo) {
        if club != self.club {
            self.club = club;
            self.club_rev += 1;
        }
    }

    /// Whether `author` is the signed-in player.
    pub fn is_me(&self, author: &str) -> bool {
        self.session.as_ref().is_some_and(|s| !s.profile_id.is_empty() && s.profile_id == author)
    }

    /// Add a live message to its channel (moved to the top; someone else's counts as unread until acked). False for a
    /// duplicate (the send's echo and the websocket both bring ours) or a channel not listed yet (the daemon lists it
    /// with `ChatUpdated`).
    fn add_chat_message(&mut self, m: &ChatMessageInfo) -> bool {
        let mine = self.is_me(&m.author_id);
        let Some(i) = self.chat_channels.iter().position(|c| c.id == m.channel_id) else { return false };
        if self.chat_channels[i].messages.iter().any(|x| x.id == m.id) {
            return false;
        }
        let mut c = self.chat_channels.remove(i);
        c.messages.push(m.clone());
        c.last_message_time = Some(m.created_at.clone());
        if !mine {
            c.unread_count += 1;
        }
        self.chat_channels.insert(0, c);
        self.chat_rev += 1;
        true
    }

    /// We tell Ubisoft we read `channel_id` up to its last message: its unread count is 0 from now (the daemon's next
    /// `ChatUpdated` says the same). The message id to ack, if there is anything unread.
    pub fn ack_chat(&mut self, channel_id: &str) -> Option<String> {
        let c = self.chat_channels.iter_mut().find(|c| c.id == channel_id && c.unread_count > 0)?;
        let last = c.messages.last()?.id.clone();
        c.unread_count = 0;
        self.chat_rev += 1;
        Some(last)
    }

    /// The channel is listed but none of its messages are loaded yet.
    pub fn chat_unloaded(&self, channel_id: &str) -> bool {
        self.chat_channels.iter().any(|c| c.id == channel_id && c.messages.is_empty())
    }

    fn set_game_pids(&mut self, pids: Vec<u32>) {
        if pids != self.active_game_pids {
            self.active_game_pids = pids;
            self.games_rev += 1;
        }
    }

    pub fn game_running(&self) -> bool {
        !self.active_game_pids.is_empty()
    }

    fn set_friends(&mut self, friends: Vec<FriendInfo>, requests: Vec<FriendRequestInfo>) {
        self.friends = friends;
        self.requests = requests;
        self.friends_rev += 1;
    }

    /// The overlay hotkey: toggle.
    pub fn hotkey(&self) -> Intent {
        if self.open { Intent::Close } else { Intent::Open { source: TriggerSource::Hotkey, game_pid: None } }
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

    /// The surface to draw the overlay into: `preferred`'s (the game that asked), else the first running game's,
    /// else any. `None`: no game has one, so the overlay uses its topmost window.
    pub fn surface_for(&self, preferred: Option<u32>) -> Option<&OverlaySurfaceInfo> {
        let by_pid = |pid: u32| self.overlay_surfaces.iter().find(|s| s.game_pid == pid);
        self.candidate_pids(preferred).into_iter().find_map(by_pid).or_else(|| self.overlay_surfaces.first())
    }
}

#[cfg(test)]
mod tests {
    use daisy_ipc::{ChallengeInfo, MetaProgressionInfo};

    use super::*;

    fn session(display: &str, user: &str) -> SessionSummary {
        SessionSummary { profile_id: "p".into(), display_name: display.into(), username: user.into() }
    }

    fn picker(id: u32) -> FriendPicker {
        FriendPicker { picker_id: id, max_picks: 1, ..Default::default() }
    }

    fn invite(id: u32) -> GameInviteInfo {
        GameInviteInfo { invite_id: id, from_profile_id: "f".into(), from_name: "Vireo".into(), product_id: 3352, product_name: None }
    }

    fn snapshot(session: Option<SessionSummary>, pickers: Vec<FriendPicker>, invites: Vec<GameInviteInfo>) -> ControlMsg {
        ControlMsg::Event(DaemonEvent::Snapshot {
            session,
            active_game_pids: vec![7084],
            product_id: 1843,
            overlay_open: false,
            friends: vec![],
            requests: vec![],
            presence: PresenceStatus::Away,
            pickers,
            invites,
            chat_channels: vec![],
            club: Box::default(),
            overlay_surfaces: vec![surface(1)],
        })
    }

    fn surface(generation: u64) -> OverlaySurfaceInfo {
        OverlaySurfaceInfo {
            game_pid: 7084,
            generation,
            width: 1920,
            height: 1080,
            mapping_name: format!("daisy-overlay-{generation}"),
            mutex_name: format!("daisy-overlay-mutex-{generation}"),
        }
    }

    #[test]
    fn overlay_surfaces_follow_the_daemon() {
        let mut m = OverlayModel::default();
        m.apply_control(snapshot(None, vec![], vec![]));
        assert_eq!(m.overlay_surfaces, [surface(1)]);
        let ev = |e| ControlMsg::Event(e);
        // A resize replaces the game's surface.
        assert_eq!(m.apply_control(ev(DaemonEvent::OverlaySurfaceUpdated { surface: surface(2) })), Intent::None);
        assert_eq!(m.overlay_surfaces, [surface(2)]);
        // A close for an old generation is ignored; for the current one it goes.
        m.apply_control(ev(DaemonEvent::OverlaySurfaceClosed { game_pid: 7084, generation: 1 }));
        assert_eq!(m.overlay_surfaces.len(), 1);
        m.apply_control(ev(DaemonEvent::OverlaySurfaceClosed { game_pid: 7084, generation: 2 }));
        assert!(m.overlay_surfaces.is_empty());
        // Pacing and input go to the view.
        assert_eq!(
            m.apply_control(ev(DaemonEvent::OverlayFrameConsumed { game_pid: 7084, generation: 2 })),
            Intent::FrameConsumed { game_pid: 7084, generation: 2 }
        );
        let input = OverlayInput::MouseMove { x: 3, y: 4 };
        assert_eq!(
            m.apply_control(ev(DaemonEvent::OverlayInput { game_pid: 7084, input: input.clone() })),
            Intent::SurfaceInput { game_pid: 7084, input }
        );
    }

    #[test]
    fn the_surface_used_is_the_asking_games_then_the_first_running_one() {
        let at = |game_pid, generation| OverlaySurfaceInfo { game_pid, ..surface(generation) };
        let mut m = OverlayModel { active_game_pids: vec![1, 2], ..Default::default() };
        assert_eq!(m.surface_for(None), None, "no surface: the topmost window");
        m.overlay_surfaces = vec![at(2, 20), at(1, 10)];
        assert_eq!(m.surface_for(None).map(|s| s.game_pid), Some(1), "first running game");
        assert_eq!(m.surface_for(Some(2)).map(|s| s.game_pid), Some(2), "the game that asked");
        assert_eq!(m.surface_for(Some(3)).map(|s| s.game_pid), Some(1), "asking game without one");
        m.overlay_surfaces = vec![at(9, 90)];
        assert_eq!(m.surface_for(None).map(|s| s.game_pid), Some(9), "a surface whose game isn't listed yet");
    }

    fn msg(id: &str, channel: &str, author: &str) -> ChatMessageInfo {
        ChatMessageInfo { id: id.into(), channel_id: channel.into(), author_id: author.into(), text: format!("text {id}"), created_at: "2026-12-08T09:41:00Z".into() }
    }

    fn channel(id: &str, unread: u32, messages: Vec<ChatMessageInfo>) -> ChatChannelInfo {
        ChatChannelInfo { id: id.into(), other_profile_id: Some(format!("{id}-friend")), unread_count: unread, messages, ..Default::default() }
    }

    #[test]
    fn chat_events_keep_the_channels_current() {
        let mut m = OverlayModel::default();
        m.apply_control(snapshot(Some(session("Daisy", "daisy_ubi")), vec![], vec![]));
        let ev = |e| ControlMsg::Event(e);
        let rev = m.chat_rev;
        m.apply_control(ev(DaemonEvent::ChatUpdated { channels: vec![channel("a", 0, vec![msg("1", "a", "x")]), channel("b", 2, vec![])] }));
        assert_eq!(m.chat_rev, rev + 1);
        assert!(m.chat_unloaded("b") && !m.chat_unloaded("a") && !m.chat_unloaded("zz"));
        // The same list again changes nothing.
        m.apply_control(ev(DaemonEvent::ChatUpdated { channels: m.chat_channels.clone() }));
        assert_eq!(m.chat_rev, rev + 1);

        // History for b.
        m.apply_control(ev(DaemonEvent::ChatMessages { channel_id: "b".into(), messages: vec![msg("2", "b", "y"), msg("3", "b", "p")] }));
        assert!(!m.chat_unloaded("b"));
        assert_eq!(m.chat_rev, rev + 2);
        // For a channel we don't know: ignored.
        m.apply_control(ev(DaemonEvent::ChatMessages { channel_id: "zz".into(), messages: vec![msg("9", "zz", "y")] }));
        assert_eq!(m.chat_rev, rev + 2);

        // A new message from someone else: moved to the top, unread, and announced once.
        let got = m.apply_control(ev(DaemonEvent::ChatMessageReceived { message: msg("4", "a", "x") }));
        assert_eq!(got, Intent::ChatMessage(msg("4", "a", "x")));
        assert_eq!((m.chat_channels[0].id.as_str(), m.chat_channels[0].unread_count), ("a", 1));
        assert_eq!(m.chat_channels[0].last_message_time.as_deref(), Some("2026-12-08T09:41:00Z"));
        assert_eq!(m.apply_control(ev(DaemonEvent::ChatMessageReceived { message: msg("4", "a", "x") })), Intent::None, "duplicate");
        // Our own (the send's echo): not unread.
        assert!(m.is_me("p") && !m.is_me("x"));
        let got = m.apply_control(ev(DaemonEvent::ChatMessageReceived { message: msg("5", "b", "p") }));
        assert_eq!(got, Intent::ChatMessage(msg("5", "b", "p")));
        assert_eq!((m.chat_channels[0].id.as_str(), m.chat_channels[0].unread_count), ("b", 2));
        // A channel not listed yet waits for `ChatUpdated`.
        assert_eq!(m.apply_control(ev(DaemonEvent::ChatMessageReceived { message: msg("6", "new", "x") })), Intent::None);

        // Reading: ack up to the last message, once.
        let rev = m.chat_rev;
        assert_eq!(m.ack_chat("a"), Some("4".into()));
        assert_eq!((m.chat_channels[1].unread_count, m.chat_rev), (0, rev + 1));
        assert_eq!(m.ack_chat("a"), None, "nothing unread");
        assert_eq!(m.ack_chat("b"), Some("5".into()));
        // Unread but nothing loaded: nothing to ack yet.
        m.apply_control(ev(DaemonEvent::ChatUpdated { channels: vec![channel("c", 3, vec![])] }));
        assert_eq!(m.ack_chat("c"), None);
    }

    #[test]
    fn club_events_replace_the_club() {
        let mut m = OverlayModel::default();
        let ev = |e| ControlMsg::Event(e);
        let progression = Some(MetaProgressionInfo { level: 12, xp: 300, next_level_xp: 1000, units: 450 });
        let challenges = vec![ChallengeInfo { id: "c".into(), ..Default::default() }];
        let up = |loading, error: Option<&str>| DaemonEvent::ClubUpdated {
            progression,
            challenges: challenges.clone(),
            rewards: vec![],
            achievements: vec![],
            loading,
            error: error.map(Into::into),
        };
        assert_eq!(m.apply_control(ev(up(true, None))), Intent::None);
        assert_eq!((m.club_rev, m.club.loading, m.club.progression), (1, true, progression));
        m.apply_control(ev(up(true, None)));
        assert_eq!(m.club_rev, 1, "unchanged");
        m.apply_control(ev(up(false, Some("Ubisoft is unreachable"))));
        assert_eq!((m.club_rev, m.club.error.as_deref()), (2, Some("Ubisoft is unreachable")));
        // The snapshot carries it too.
        m.apply_control(snapshot(None, vec![], vec![]));
        assert_eq!((m.club_rev, m.club.clone()), (3, ClubInfo::default()));
    }

    #[test]
    fn connection_and_snapshot_fill_the_model() {
        let mut m = OverlayModel::default();
        assert_eq!(m.apply_control(ControlMsg::Connected), Intent::None);
        assert!(m.connected);
        assert_eq!(m.apply_control(snapshot(Some(session("Daisy", "daisy_ubi")), vec![], vec![])), Intent::None);
        assert_eq!(m.session, Some(session("Daisy", "daisy_ubi")));
        assert_eq!((m.active_game_pids.as_slice(), m.product_id), ([7084].as_slice(), Some(1843)));
        assert_eq!((m.presence, m.friends_rev), (Some(PresenceStatus::Away), 1));

        let friend = FriendInfo { profile_id: "f".into(), display_name: "Vireo".into(), ..Default::default() };
        let req = FriendRequestInfo { profile_id: "r".into(), display_name: "Corvid".into() };
        let ev = DaemonEvent::FriendsUpdated { friends: vec![friend.clone()], requests: vec![req.clone()] };
        assert_eq!(m.apply_control(ControlMsg::Event(ev)), Intent::None);
        assert_eq!((m.friends.as_slice(), m.requests.as_slice(), m.friends_rev), ([friend].as_slice(), [req].as_slice(), 2));

        assert!(m.game_running() && m.games_rev == 1);
        m.apply_control(ControlMsg::Event(DaemonEvent::GamePidsUpdated { active_game_pids: vec![7084] }));
        assert_eq!(m.games_rev, 1, "same game: no change");
        m.apply_control(ControlMsg::Event(DaemonEvent::GamePidsUpdated { active_game_pids: vec![] }));
        assert!(!m.game_running() && m.games_rev == 2, "the game ended");
        m.apply_control(ControlMsg::Event(DaemonEvent::SessionUpdated { session: session("New", "") }));
        assert_eq!(m.session, Some(session("New", "")));
        assert_eq!(m.apply_control(ControlMsg::Disconnected), Intent::ConnectionLost);
        assert!(!m.connected);
    }

    #[test]
    fn started_by_the_daemon_quits_when_its_pipe_goes() {
        let mut m = OverlayModel { quit_with_daemon: true, ..Default::default() };
        // Not connected yet (the daemon is still starting its pipes): keep waiting.
        assert_eq!(m.apply_control(ControlMsg::Disconnected), Intent::ConnectionLost);
        m.apply_control(ControlMsg::Connected);
        assert_eq!(m.apply_control(ControlMsg::Disconnected), Intent::Quit);
    }

    #[test]
    fn pickers_invites_and_results_become_intents() {
        let mut m = OverlayModel::default();
        let ev = |e| ControlMsg::Event(e);
        assert_eq!(m.apply_control(ev(DaemonEvent::FriendPickerRequested { picker: picker(1) })), Intent::ShowPicker(picker(1)));
        assert_eq!(m.pickers, [picker(1)]);
        assert_eq!(m.apply_control(ev(DaemonEvent::FriendPickerClosed { picker_id: 1 })), Intent::PickerClosed(1));
        assert!(m.pickers.is_empty());

        assert_eq!(m.apply_control(ev(DaemonEvent::GameInviteReceived { invite: invite(4) })), Intent::InviteReceived(invite(4)));
        assert_eq!((m.invites.as_slice(), m.invites_rev), ([invite(4)].as_slice(), 1));
        assert_eq!(m.apply_control(ev(DaemonEvent::GameInviteClosed { invite_id: 4 })), Intent::None);
        assert_eq!((m.invites.len(), m.invites_rev), (0, 2));

        let result = DaemonEvent::ActionResult { action_id: 9, action: ActionKind::AddFriend, ok: false, message: "No".into() };
        assert_eq!(
            m.apply_control(ev(result)),
            Intent::ActionResult { action_id: 9, action: ActionKind::AddFriend, ok: false, message: "No".into() }
        );

        // A snapshot with a picker waiting (we connected late) shows it; the invites come along.
        let snap = snapshot(None, vec![picker(2), picker(3)], vec![invite(5)]);
        assert_eq!(m.apply_control(snap), Intent::ShowPicker(picker(3)));
        assert_eq!(m.invites, [invite(5)]);
        // Disconnected: the daemon cancels pickers; invites come back with the next snapshot.
        m.apply_control(ControlMsg::Disconnected);
        assert!(m.pickers.is_empty() && m.invites.is_empty());
    }

    #[test]
    fn game_sections_pick_panels() {
        assert_eq!(panel_for_section(5), Some(Panel::Friends));
        assert_eq!(panel_for_section(10), Some(Panel::Friends));
        assert_eq!(panel_for_section(4), Some(Panel::Chat));
        assert_eq!(panel_for_section(11), Some(Panel::Challenges));
        assert_eq!(panel_for_section(12), Some(Panel::Settings));
        assert_eq!(panel_for_section(1), None);
        let mut m = OverlayModel::default();
        m.set_open(true, Some(TriggerSource::Hotkey));
        let req = DaemonEvent::OverlayShowRequested { section: 5, game_pid: Some(1) };
        assert_eq!(m.apply_control(ControlMsg::Event(req)), Intent::ShowPanel(Panel::Friends));
    }

    #[test]
    fn in_game_request_opens_only_when_closed() {
        let mut m = OverlayModel::default();
        let req = DaemonEvent::OverlayShowRequested { section: 3, game_pid: Some(42) };
        let intent = m.apply_control(ControlMsg::Event(req.clone()));
        assert_eq!(intent, Intent::Open { source: TriggerSource::InGame { section: 3 }, game_pid: Some(42) });
        m.set_open(true, Some(TriggerSource::InGame { section: 3 }));
        assert_eq!(m.last_trigger.unwrap().to_string(), "In-game button (section 3)");

        m.set_open(true, Some(TriggerSource::Hotkey));
        assert_eq!(m.apply_control(ControlMsg::Event(req)), Intent::None, "already open (section 3 has no panel)");
        assert_eq!(m.last_trigger, Some(TriggerSource::InGame { section: 3 }));
    }

    #[test]
    fn hotkey_toggles() {
        let mut m = OverlayModel::default();
        assert_eq!(m.hotkey(), Intent::Open { source: TriggerSource::Hotkey, game_pid: None });
        m.set_open(true, Some(TriggerSource::Hotkey));
        assert_eq!(m.last_trigger.unwrap().to_string(), "Shift+F2");
        assert_eq!(m.hotkey(), Intent::Close);
        m.set_open(false, None);
        assert_eq!(m.last_trigger, Some(TriggerSource::Hotkey), "closing keeps the last trigger");
    }

    #[test]
    fn candidate_pids_put_the_requester_first_without_duplicates() {
        let m = OverlayModel { active_game_pids: vec![1, 2, 3], ..Default::default() };
        assert_eq!(m.candidate_pids(Some(2)), [2, 1, 3]);
        assert_eq!(m.candidate_pids(Some(9)), [9, 1, 2, 3]);
        assert_eq!(m.candidate_pids(None), [1, 2, 3]);
    }
}
