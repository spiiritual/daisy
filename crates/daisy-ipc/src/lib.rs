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

/// One chat message (Ubisoft's channel service, `TEXT_MESSAGE`s only).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessageInfo {
    pub id: String,
    pub channel_id: String,
    /// The sender's Ubisoft profile id (ours for messages we sent).
    pub author_id: String,
    pub text: String,
    /// When it was sent, as Ubisoft reports it (RFC 3339, UTC).
    pub created_at: String,
}

/// A chat channel the signed-in player is a member of (a direct message, a group or a party).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatChannelInfo {
    pub id: String,
    /// The other member of a direct message channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_profile_id: Option<String>,
    /// What to call the channel: the other member's name for a DM (from the friends list), else the channel's own name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// When the last message was sent (RFC 3339, UTC); channels are listed newest first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_time: Option<String>,
    #[serde(default)]
    pub unread_count: u32,
    /// The messages loaded so far, oldest first (the latest page, plus whatever arrived live).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<ChatMessageInfo>,
}

/// The player's Ubisoft Connect level (meta progression) and Units balance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaProgressionInfo {
    pub level: u32,
    /// XP earned toward the next level.
    pub xp: u64,
    /// XP the next level needs.
    pub next_level_xp: u64,
    /// Units balance (spent on rewards).
    pub units: u32,
}

/// A Ubisoft Connect challenge for the running game: a classic one (permanent) or a periodic one (weekly / event).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub periodic: bool,
    pub completed: bool,
    pub progress: u64,
    pub target: u64,
    /// Connect XP for completing it.
    pub xp_prize: u32,
    /// An in-game prize besides the XP (e.g. "Renown"), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prize_label: Option<String>,
    /// When a periodic challenge ends (RFC 3339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_date: Option<String>,
}

/// A Ubisoft Connect reward for the running game, bought with Units.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewardInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Units it costs (the current, possibly discounted, cost).
    pub cost: u32,
    /// E.g. "Legendary".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rarity: Option<String>,
    pub redeemed: bool,
    pub locked: bool,
    /// What [`UiCommand::RedeemReward`] passes back as its `source` (Ubisoft's `viewer.meta.source`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// An achievement of the running game, as Ubisoft Connect tracks it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AchievementInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<u64>,
}

/// Everything the Club panel shows, as of the last fetch ([`DaemonEvent::ClubUpdated`] carries the same fields).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClubInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progression: Option<MetaProgressionInfo>,
    #[serde(default)]
    pub challenges: Vec<ChallengeInfo>,
    #[serde(default)]
    pub rewards: Vec<RewardInfo>,
    #[serde(default)]
    pub achievements: Vec<AchievementInfo>,
    /// A fetch is under way (the lists are the previous fetch's, possibly empty).
    #[serde(default)]
    pub loading: bool,
    /// The last fetch failed, or partly failed (short, for people; never a ticket).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ClubInfo {
    /// This state as a [`DaemonEvent::ClubUpdated`].
    pub fn to_event(&self) -> DaemonEvent {
        DaemonEvent::ClubUpdated {
            progression: self.progression,
            challenges: self.challenges.clone(),
            rewards: self.rewards.clone(),
            achievements: self.achievements.clone(),
            loading: self.loading,
            error: self.error.clone(),
        }
    }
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
    SendChatMessage,
    RedeemReward,
}

// ───────────────────────────── the in-game overlay surface ─────────────────────────────

/// A game's in-game overlay surface: Ubisoft's own signed `overlay64.dll`, loaded by the game's Ubisoft SDK,
/// composites these pixels over the game's frames (exclusive fullscreen included). Nothing of ours runs in the game.
///
/// **Layout.** A named, pagefile-backed file mapping of exactly `width * height * 4` bytes, no header: BGRA8 with
/// **premultiplied** alpha, rows top to bottom, stride `width * 4`. All zero (fully transparent) when created. Both
/// names are in the session-local namespace (no `Local\` / `Global\` prefix): open them as given with
/// `OpenFileMappingW(FILE_MAP_WRITE, FALSE, mapping_name)` and `OpenMutexW(SYNCHRONIZE | MUTEX_MODIFY_STATE, FALSE,
/// mutex_name)`.
///
/// **Drawing.** `WaitForSingleObject(mutex)` (treat `WAIT_ABANDONED` as acquired; give up after ~100 ms), write the
/// pixels, `ReleaseMutex` on the same thread, then send [`UiCommand::OverlayFrameReady`]. The game copies the dirty
/// rectangles under the same mutex. Frames marked ready while the game is still copying an earlier one are merged
/// into one update; [`DaemonEvent::OverlayFrameConsumed`] says everything marked so far has been copied.
///
/// A resize replaces the surface (new names, new `generation`); a surface is only valid until the next
/// [`DaemonEvent::OverlaySurfaceUpdated`] or [`DaemonEvent::OverlaySurfaceClosed`] for its `game_pid`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlaySurfaceInfo {
    /// The game process the surface belongs to (`overlay64.dll`'s `StartReq.pid`).
    pub game_pid: u32,
    /// Unique per surface within the daemon; [`UiCommand::OverlayFrameReady`] names it so a frame drawn into a
    /// surface that has since been replaced is ignored.
    pub generation: u64,
    /// The game's back-buffer size, in pixels.
    pub width: u32,
    pub height: u32,
    /// The file mapping holding the pixels.
    pub mapping_name: String,
    /// The named mutex held while either side touches the pixels.
    pub mutex_name: String,
}

/// A rectangle of an [`OverlaySurfaceInfo`], in pixels (`x + width <= surface width`, likewise for y).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Player input the game forwarded to the overlay. Only sent while the overlay is open: closed, the game keeps all
/// input to itself. Values are passed through exactly as overlay64.dll reports them: coordinates are presumably surface
/// pixels (the DLL's StartReq size), but that has not been confirmed against a live game yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum OverlayInput {
    /// A raw Win32 keyboard message: `WM_KEYDOWN`/`WM_KEYUP`/`WM_SYSKEYDOWN`/`WM_SYSKEYUP` (virtual-key in
    /// `w_param`) or `WM_CHAR`/`WM_SYSCHAR` (UTF-16 unit in `w_param`), with its `lParam` bits as Windows sets them.
    Key { message: u32, w_param: u32, l_param: u32 },
    MouseMove { x: i32, y: i32 },
    /// Buttons as `overlay64.dll` numbers them: `0` left and `2` right (seen live); other values are passed on as
    /// they come.
    MouseDown { button: i32 },
    MouseUp { button: i32 },
    MouseDoubleClick { button: i32 },
    /// Wheel deltas as overlay64.dll reports them (units and sign not yet observed live; Windows' own are 120 per
    /// notch, positive = away from the player).
    Wheel { dx: i32, dy: i32 },
    /// IME: text committed by an input method (CJK and others).
    ImeCommit { text: String },
    /// IME: the composition in progress (replace any previous one); `start` is the caret position in it.
    ImeComposition { text: String, start: Option<i32> },
    /// IME: the composition was cancelled.
    ImeCancel,
    /// IME: the candidate list to show, and the highlighted one.
    ImeCandidates { candidates: Vec<String>, selected: Option<u32> },
}

/// An IME instruction for the game's input method (see [`UiCommand::OverlayIme`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum OverlayImeAction {
    /// Drop the composition in progress.
    ClearComposition,
    /// Choose candidate `index` of the last [`OverlayInput::ImeCandidates`].
    SelectCandidate { index: u32 },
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
        /// Chat channels, newest first. Absent from older daemons (empty).
        #[serde(default)]
        chat_channels: Vec<ChatChannelInfo>,
        /// The Club panel's state. Absent from older daemons (empty). Boxed to keep every event small; the wire
        /// form is the plain object.
        #[serde(default)]
        club: Box<ClubInfo>,
        /// In-game overlay surfaces, one per game process that has one. Absent from older daemons (empty).
        #[serde(default)]
        overlay_surfaces: Vec<OverlaySurfaceInfo>,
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
    /// The chat channel list changed (complete list, newest first; each with the messages loaded so far).
    ChatUpdated { channels: Vec<ChatChannelInfo> },
    /// The latest page of a channel's messages, oldest first (answers [`UiCommand::LoadChatMessages`]).
    ChatMessages { channel_id: String, messages: Vec<ChatMessageInfo> },
    /// A new message in one of our channels (from someone else, or one we sent from here or elsewhere).
    ChatMessageReceived { message: ChatMessageInfo },
    /// The Club panel's state changed (a fetch started, finished or failed, or a reward was redeemed).
    ClubUpdated {
        progression: Option<MetaProgressionInfo>,
        challenges: Vec<ChallengeInfo>,
        rewards: Vec<RewardInfo>,
        achievements: Vec<AchievementInfo>,
        loading: bool,
        error: Option<String>,
    },
    /// A game has a new in-game overlay surface (it started, or was resized and moved to a new one). Draw the overlay
    /// for that game into it instead of a window; see [`OverlaySurfaceInfo`].
    OverlaySurfaceUpdated { surface: OverlaySurfaceInfo },
    /// The game's surface is gone (`overlay64.dll` disconnected: the process exited or reloaded it). Stop drawing
    /// into it; if the overlay was showing there, the daemon has already closed it.
    OverlaySurfaceClosed { game_pid: u32, generation: u64 },
    /// The game has copied every frame marked with [`UiCommand::OverlayFrameReady`] so far: the next one goes out at
    /// once. Draw at most one frame per event to match the game's frame rate.
    OverlayFrameConsumed { game_pid: u32, generation: u64 },
    /// Input the game forwarded while the overlay is open (see [`OverlayInput`]).
    OverlayInput { game_pid: u32, input: OverlayInput },
}

/// App → daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum UiCommand {
    /// The overlay is now shown (`true`) or hidden (`false`); the daemon tells every game connection. Games with an
    /// in-game surface then hand their keyboard and mouse to the overlay ([`DaemonEvent::OverlayInput`]) while it is
    /// shown, and take them back when it is hidden.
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
    /// Send `text` to channel `channel_id`; with no channel, to the direct message channel with
    /// `recipient_profile_id` (opened first if there is none yet).
    SendChatMessage { action_id: u64, channel_id: Option<String>, recipient_profile_id: Option<String>, text: String },
    /// Redeem a [`RewardInfo`] with Units (`source` is the reward's own [`RewardInfo::source`]).
    RedeemReward { action_id: u64, reward_id: String, source: Option<String> },
    // Not actions (no `ActionResult`):
    /// Load the latest page of a channel's messages; answered with [`DaemonEvent::ChatMessages`].
    LoadChatMessages { channel_id: String },
    /// Mark a channel read up to `message_id` (Ubisoft's read marker; the unread count drops to 0).
    AckChatChannel { channel_id: String, message_id: String },
    /// Fetch the Club panel again (level, challenges, rewards, achievements).
    RefreshClub,
    /// New pixels are in `game_pid`'s surface `generation` (see [`OverlaySurfaceInfo`]): the game picks up the `dirty`
    /// rectangles (empty: the whole surface). Ignored for a surface that has been replaced or closed.
    OverlayFrameReady { game_pid: u32, generation: u64, dirty: Vec<OverlayRect> },
    /// Show Windows cursor `cursor` (an `IDC_*` id, e.g. `32512` arrow, `32649` hand, `32513` I-beam) over the
    /// overlay in `game_pid`.
    SetOverlayCursor { game_pid: u32, cursor: u32 },
    /// Tell `game_pid`'s input method what to do (see [`OverlayInput`]'s IME events).
    OverlayIme { game_pid: u32, action: OverlayImeAction },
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
            | UiCommand::SubmitFriendPicker { action_id, .. }
            | UiCommand::SendChatMessage { action_id, .. }
            | UiCommand::RedeemReward { action_id, .. } => Some(*action_id),
            UiCommand::SetOverlayOpen { .. }
            | UiCommand::RequestSnapshot
            | UiCommand::SetPresence { .. }
            | UiCommand::RefreshFriends
            | UiCommand::LoadChatMessages { .. }
            | UiCommand::AckChatChannel { .. }
            | UiCommand::RefreshClub
            | UiCommand::OverlayFrameReady { .. }
            | UiCommand::SetOverlayCursor { .. }
            | UiCommand::OverlayIme { .. } => None,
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
            UiCommand::SendChatMessage { .. } => ActionKind::SendChatMessage,
            UiCommand::RedeemReward { .. } => ActionKind::RedeemReward,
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
            chat_channels: vec![channel("c1", 2)],
            club: Box::new(club()),
            overlay_surfaces: vec![surface()],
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
                chat_channels: vec![],
                club: Box::new(ClubInfo { loading: true, ..Default::default() }),
                overlay_surfaces: vec![],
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

    fn surface() -> OverlaySurfaceInfo {
        OverlaySurfaceInfo {
            game_pid: 4242,
            generation: 3,
            width: 1920,
            height: 1080,
            mapping_name: "daisy_overlay_view_4242_3".into(),
            mutex_name: "daisy_overlay_mutex_4242_3".into(),
        }
    }

    #[test]
    fn overlay_surface_events_and_commands_round_trip() {
        // The exact wire form daisy-app parses.
        assert_eq!(
            to_line(&DaemonEvent::OverlaySurfaceUpdated { surface: surface() }).unwrap(),
            "{\"type\":\"OverlaySurfaceUpdated\",\"surface\":{\"game_pid\":4242,\"generation\":3,\"width\":1920,\
             \"height\":1080,\"mapping_name\":\"daisy_overlay_view_4242_3\",\"mutex_name\":\"daisy_overlay_mutex_4242_3\"}}\n"
        );
        assert_eq!(
            to_line(&DaemonEvent::OverlayInput { game_pid: 1, input: OverlayInput::Key { message: 0x100, w_param: 0x1b, l_param: 0xC001_0001 } }).unwrap(),
            "{\"type\":\"OverlayInput\",\"game_pid\":1,\"input\":{\"kind\":\"Key\",\"message\":256,\"w_param\":27,\"l_param\":3221291009}}\n"
        );
        assert_eq!(
            to_line(&UiCommand::OverlayFrameReady { game_pid: 1, generation: 3, dirty: vec![OverlayRect { x: 0, y: 0, width: 4, height: 2 }] }).unwrap(),
            "{\"type\":\"OverlayFrameReady\",\"game_pid\":1,\"generation\":3,\"dirty\":[{\"x\":0,\"y\":0,\"width\":4,\"height\":2}]}\n"
        );
        assert_eq!(
            to_line(&UiCommand::OverlayIme { game_pid: 1, action: OverlayImeAction::SelectCandidate { index: 2 } }).unwrap(),
            "{\"type\":\"OverlayIme\",\"game_pid\":1,\"action\":{\"kind\":\"SelectCandidate\",\"index\":2}}\n"
        );
        let inputs = [
            OverlayInput::MouseMove { x: -1, y: 5 },
            OverlayInput::MouseDown { button: 0 },
            OverlayInput::MouseUp { button: 2 },
            OverlayInput::MouseDoubleClick { button: 0 },
            OverlayInput::Wheel { dx: 0, dy: -120 },
            OverlayInput::ImeCommit { text: "日本".into() },
            OverlayInput::ImeComposition { text: "にほ".into(), start: Some(2) },
            OverlayInput::ImeCancel,
            OverlayInput::ImeCandidates { candidates: vec!["日本".into(), "二本".into()], selected: Some(0) },
        ];
        for input in inputs {
            let e = DaemonEvent::OverlayInput { game_pid: 7, input };
            assert_eq!(from_line::<DaemonEvent>(&to_line(&e).unwrap()).unwrap(), e);
        }
        for e in [
            DaemonEvent::OverlaySurfaceClosed { game_pid: 7, generation: 3 },
            DaemonEvent::OverlayFrameConsumed { game_pid: 7, generation: 3 },
        ] {
            assert_eq!(from_line::<DaemonEvent>(&to_line(&e).unwrap()).unwrap(), e);
        }
        for c in [
            UiCommand::OverlayFrameReady { game_pid: 7, generation: 3, dirty: vec![] },
            UiCommand::SetOverlayCursor { game_pid: 7, cursor: 32649 },
            UiCommand::OverlayIme { game_pid: 7, action: OverlayImeAction::ClearComposition },
        ] {
            assert_eq!(c.action_id(), None, "not an action: {c:?}");
            assert_eq!(from_line::<UiCommand>(&to_line(&c).unwrap()).unwrap(), c);
        }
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
            DaemonEvent::Snapshot { friends, requests, presence, active_game_pids, pickers, invites, chat_channels, club, overlay_surfaces, .. } => {
                assert!(friends.is_empty() && requests.is_empty() && pickers.is_empty() && invites.is_empty());
                assert!(chat_channels.is_empty() && overlay_surfaces.is_empty());
                assert_eq!(*club, ClubInfo::default());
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

    fn message(id: &str, channel: &str) -> ChatMessageInfo {
        ChatMessageInfo { id: id.into(), channel_id: channel.into(), author_id: "a".into(), text: "gg".into(), created_at: "2026-12-08T10:00:00Z".into() }
    }

    fn channel(id: &str, unread: u32) -> ChatChannelInfo {
        ChatChannelInfo {
            id: id.into(),
            other_profile_id: Some("f1".into()),
            name: Some("Kestrel".into()),
            last_message_time: Some("2026-12-08T10:00:00Z".into()),
            unread_count: unread,
            messages: vec![message("m1", id)],
        }
    }

    fn club() -> ClubInfo {
        ClubInfo {
            progression: Some(MetaProgressionInfo { level: 36, xp: 17850, next_level_xp: 18000, units: 110 }),
            challenges: vec![ChallengeInfo {
                id: "ch".into(),
                name: "Competitive SMG Master".into(),
                description: "d".into(),
                periodic: true,
                completed: false,
                progress: 3,
                target: 7,
                xp_prize: 50,
                prize_label: Some("Renown".into()),
                end_date: Some("2026-12-15T09:00:00Z".into()),
            }],
            rewards: vec![RewardInfo {
                id: "r".into(),
                name: "7-Day Booster".into(),
                description: "d".into(),
                cost: 140,
                rarity: Some("Legendary".into()),
                redeemed: false,
                locked: false,
                source: Some("UbiConnect".into()),
            }],
            achievements: vec![AchievementInfo {
                id: "1".into(),
                name: "a".into(),
                description: "d".into(),
                completed: true,
                completed_at: Some("2024-02-12T21:22:42".into()),
                progress: None,
                target: None,
            }],
            loading: false,
            error: None,
        }
    }

    #[test]
    fn chat_and_club_events_and_commands_round_trip() {
        let c = club();
        let events = [
            DaemonEvent::ChatUpdated { channels: vec![channel("c1", 0), ChatChannelInfo { id: "g".into(), ..Default::default() }] },
            DaemonEvent::ChatMessages { channel_id: "c1".into(), messages: vec![message("m1", "c1"), message("m2", "c1")] },
            DaemonEvent::ChatMessageReceived { message: message("m3", "c1") },
            c.to_event(),
            ClubInfo { loading: true, error: Some("Couldn't load challenges".into()), ..Default::default() }.to_event(),
        ];
        for e in events {
            assert_eq!(from_line::<DaemonEvent>(&to_line(&e).unwrap()).unwrap(), e);
        }
        assert_eq!(
            to_line(&DaemonEvent::ChatMessageReceived { message: message("m3", "c1") }).unwrap(),
            "{\"type\":\"ChatMessageReceived\",\"message\":{\"id\":\"m3\",\"channel_id\":\"c1\",\"author_id\":\"a\",\"text\":\"gg\",\
             \"created_at\":\"2026-12-08T10:00:00Z\"}}\n"
        );
        // ClubUpdated carries exactly ClubInfo's fields.
        match c.to_event() {
            DaemonEvent::ClubUpdated { progression, challenges, rewards, achievements, loading, error } => {
                assert_eq!(ClubInfo { progression, challenges, rewards, achievements, loading, error }, c);
            }
            other => panic!("{other:?}"),
        }

        let actions = [
            UiCommand::SendChatMessage { action_id: 10, channel_id: Some("c1".into()), recipient_profile_id: None, text: "hi".into() },
            UiCommand::SendChatMessage { action_id: 11, channel_id: None, recipient_profile_id: Some("f1".into()), text: "hi".into() },
            UiCommand::RedeemReward { action_id: 12, reward_id: "r".into(), source: Some("UbiConnect".into()) },
        ];
        for c in &actions {
            assert!(c.action_id().is_some());
            assert_eq!(&from_line::<UiCommand>(&to_line(c).unwrap()).unwrap(), c);
        }
        assert_eq!(actions[0].action_kind(), Some(ActionKind::SendChatMessage));
        assert_eq!(actions[2].action_kind(), Some(ActionKind::RedeemReward));
        assert_eq!(
            to_line(&actions[1]).unwrap(),
            "{\"type\":\"SendChatMessage\",\"action_id\":11,\"channel_id\":null,\"recipient_profile_id\":\"f1\",\"text\":\"hi\"}\n"
        );
        for c in [
            UiCommand::LoadChatMessages { channel_id: "c1".into() },
            UiCommand::AckChatChannel { channel_id: "c1".into(), message_id: "m1".into() },
            UiCommand::RefreshClub,
        ] {
            assert_eq!((c.action_id(), c.action_kind()), (None, None));
            assert_eq!(from_line::<UiCommand>(&to_line(&c).unwrap()).unwrap(), c);
        }
        assert_eq!(to_line(&UiCommand::RefreshClub).unwrap(), "{\"type\":\"RefreshClub\"}\n");
        // A minimal channel parses with defaults.
        let ch: ChatChannelInfo = serde_json::from_str(r#"{"id":"x"}"#).unwrap();
        assert_eq!(ch, ChatChannelInfo { id: "x".into(), ..Default::default() });
    }

    #[test]
    fn session_summary_has_no_secret_fields() {
        let json = serde_json::to_value(SessionSummary::default()).unwrap();
        let mut keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["display_name", "profile_id", "username"]);
    }
}
