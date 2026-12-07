//! Ubisoft friends and presence: demux's `friends_service`, kept open for as long as the daemon has a session.
//!
//! Schema: `proto_friends/friends.proto` (package `mg.protocol.friends`), read from the descriptor in a running
//! `upc.exe` (build 13423); only the messages used here are declared. The captured exchange
//! (`captures/uno-denuvo.jsonl` L33–L90) is, inside demux's `2 {1 {1: <conn>, 2: <u32-BE framed payload>}}`:
//!
//! 1. open `friends_service` (demux request);
//! 2. `Req {1: id, 22: InitializeReq {1: proto_version 1, 4: activity_status, 5: <UbiServices ticket>, 6: "en-US",
//!    7: is_staging false, 8: <session id>}}` → `Rsp {1: id, 22: InitializeRsp {1: success, 2: [Relationship]}}`;
//!    every relationship of the account: friends (`relation 3`), pending requests (`1` sent, `2` received) and
//!    blocked players (`blacklisted`, `relation 0`);
//! 3. pushes `Downstream {2: Push {2: PushUpdatedStatus {1: Status, 2: is_initial_status}}}`, one per online friend
//!    right after initializing and again on every change; `Push.1 PushUpdatedRelationship` when a relationship changes;
//! 4. `Req.13 SetGameReq {1?: Game {1: uplay_id, 3: product_name}}` (empty = not in a game) → `Rsp.13 {1: success}`;
//! 5. `Req.18 SetActivityStatusReq {1: Normal | Away | Busy | Invisible}` → `Rsp.18 {1: success}` (declared, not
//!    captured): how [`daisy_ipc::UiCommand::SetPresence`] reaches Ubisoft.
//!
//! The connection is what makes us "online" to friends, so it stays open: a client `KeepAlivePush` goes out every
//! [`KEEP_ALIVE_INTERVAL`], and the driver ([`spawn`]) reconnects with back-off when it drops. Nothing here logs a
//! ticket, a session id or a friend's name: only counts and result codes.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use daisy_ipc::{FriendGame, FriendInfo, FriendRequestInfo, PresenceStatus};
use prost::Message;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use crate::auth::AccountSession;
use crate::dmx::{service_push, DataMessage, DmxClient, DmxError, Progress, Session as DemuxSession};
use crate::framing::{read_frame, write_frame};
use crate::handler::AppState;
use crate::MAX_FRAME_LEN;

pub const FRIENDS_SERVICE: &str = "friends_service";
/// `InitializeReq.proto_version`, as the real launcher sends it.
pub const PROTO_VERSION: u32 = 1;
/// `InitializeReq.localization`, as the real launcher sends it.
pub const LOCALIZATION: &str = "en-US";
/// How often a client `KeepAlivePush` goes out on the long-lived connection (the real launcher sent one ~100 s in).
pub const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(60);
/// Reconnect back-off after a failure: doubles from the first value up to the second.
pub const RETRY_MIN: Duration = Duration::from_secs(5);
pub const RETRY_MAX: Duration = Duration::from_secs(300);
/// How long a connection must have been up (since its `InitializeRsp`) for the back-off to start over at [`RETRY_MIN`].
pub const HEALTHY_AFTER: Duration = Duration::from_secs(30);
/// The display name of a relationship that came without one.
pub const UNKNOWN_NAME: &str = "Ubisoft player";

const STEP_OPEN: &str = "opened friends_service";

// ───────────────────────────── friends_service messages ─────────────────────────────
// Every field optional (proto2 `required` included), so a message missing one still decodes. Names and other free
// text are `bytes`: invalid UTF-8 in one friend's name must not make the whole list undecodable.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum Relation {
    NoRelationship = 0,
    PendingSentInvite = 1,
    PendingReceivedInvite = 2,
    Friends = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum OnlineStatus {
    Offline = 0,
    Online = 1,
    InGame = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum ActivityStatus {
    Normal = 0,
    Away = 1,
    Busy = 2,
    Invisible = 3,
}

#[derive(Clone, PartialEq, Message)]
pub struct FriendsUpstream {
    #[prost(message, optional, tag = "1")]
    pub request: Option<FriendsReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct FriendsDownstream {
    #[prost(message, optional, tag = "1")]
    pub response: Option<FriendsRsp>,
    #[prost(message, optional, tag = "2")]
    pub push: Option<FriendsPush>,
}

#[derive(Clone, PartialEq, Message)]
pub struct FriendsReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "4")]
    pub accept_friendship: Option<UserReq>,
    #[prost(message, optional, tag = "7")]
    pub decline_friendship: Option<UserReq>,
    #[prost(message, optional, tag = "13")]
    pub set_game: Option<SetGameReq>,
    #[prost(message, optional, tag = "14")]
    pub join_game_invitation: Option<JoinGameInvitationReq>,
    /// `RequestFriendshipsReq {1: [Friend]}` (`Req.9` is the deprecated single-user form).
    #[prost(message, optional, tag = "17")]
    pub request_friendships: Option<RequestFriendshipsReq>,
    #[prost(message, optional, tag = "18")]
    pub set_activity_status: Option<SetActivityStatusReq>,
    #[prost(message, optional, tag = "20")]
    pub decline_game_invite: Option<DeclineGameInviteReq>,
    #[prost(message, optional, tag = "22")]
    pub initialize: Option<InitializeReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct FriendsRsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    /// `AcceptFriendshipRsp {1: ok}`.
    #[prost(message, optional, tag = "4")]
    pub accept_friendship: Option<SuccessRsp>,
    /// `DeclineFriendshipRsp {1: ok}`.
    #[prost(message, optional, tag = "7")]
    pub decline_friendship: Option<SuccessRsp>,
    #[prost(message, optional, tag = "13")]
    pub set_game: Option<SuccessRsp>,
    /// `JoinGameInvitationRsp {1: ok}`.
    #[prost(message, optional, tag = "14")]
    pub join_game_invitation: Option<SuccessRsp>,
    /// `RequestFriendshipsRsp {1: [ok]}` (one per user asked).
    #[prost(message, optional, tag = "17")]
    pub request_friendships: Option<RequestFriendshipsRsp>,
    #[prost(message, optional, tag = "18")]
    pub set_activity_status: Option<SuccessRsp>,
    /// `DeclineGameInviteRsp {1: success}`.
    #[prost(message, optional, tag = "20")]
    pub decline_game_invite: Option<SuccessRsp>,
    #[prost(message, optional, tag = "22")]
    pub initialize: Option<InitializeRsp>,
}

/// Every `{1: ok | success}` response: `SetGameRsp`, `SetActivityStatusRsp`, `AcceptFriendshipRsp`,
/// `DeclineFriendshipRsp`, `JoinGameInvitationRsp`, `DeclineGameInviteRsp`.
#[derive(Clone, PartialEq, Message)]
pub struct SuccessRsp {
    #[prost(bool, optional, tag = "1")]
    pub success: Option<bool>,
}

/// `AcceptFriendshipReq` / `DeclineFriendshipReq`: `{1: Friend}` (only `account_id` needed).
#[derive(Clone, PartialEq, Message)]
pub struct UserReq {
    #[prost(message, optional, tag = "1")]
    pub user: Option<Friend>,
}

#[derive(Clone, PartialEq, Message)]
pub struct RequestFriendshipsReq {
    #[prost(message, repeated, tag = "1")]
    pub users: Vec<Friend>,
}

#[derive(Clone, PartialEq, Message)]
pub struct RequestFriendshipsRsp {
    #[prost(bool, repeated, packed = "false", tag = "1")]
    pub ok: Vec<bool>,
}

/// `JoinGameInvitationReq {1: account_id_to, 3: Game, 2?: deprecated_product_name}`.
#[derive(Clone, PartialEq, Message)]
pub struct JoinGameInvitationReq {
    #[prost(string, optional, tag = "1")]
    pub account_id_to: Option<String>,
    #[prost(message, optional, tag = "3")]
    pub game: Option<Game>,
}

/// `DeclineGameInviteReq {1: account_id}` (the inviter's).
#[derive(Clone, PartialEq, Message)]
pub struct DeclineGameInviteReq {
    #[prost(string, optional, tag = "1")]
    pub account_id: Option<String>,
}

/// `JoinGameInvite {1: account_id_from, 3: Game, 2?: deprecated_product_name}`, pushed as
/// `Push.3 PushJoinGameInvitation {1: JoinGameInvite}`.
#[derive(Clone, PartialEq, Message)]
pub struct JoinGameInvite {
    #[prost(string, optional, tag = "1")]
    pub account_id_from: Option<String>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub deprecated_product_name: Option<Vec<u8>>,
    #[prost(message, optional, tag = "3")]
    pub game: Option<Game>,
}

#[derive(Clone, PartialEq, Message)]
pub struct PushJoinGameInvitation {
    #[prost(message, optional, tag = "1")]
    pub invite: Option<JoinGameInvite>,
}

/// `GameSession {1?: game_session_id, 4?: game_session_id_v2, 2: game_session_data, 3: joinable, 5?: size,
/// 6?: max_size}`: what a friend needs to join us. Carried inside [`Game::game_session`] as its encoded bytes
/// (wire-identical to the embedded message).
#[derive(Clone, PartialEq, Message)]
pub struct GameSession {
    #[prost(uint64, optional, tag = "1")]
    pub game_session_id: Option<u64>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub game_session_data: Option<Vec<u8>>,
    #[prost(bool, optional, tag = "3")]
    pub joinable: Option<bool>,
    #[prost(string, optional, tag = "4")]
    pub game_session_id_v2: Option<String>,
    #[prost(uint32, optional, tag = "5")]
    pub size: Option<u32>,
    #[prost(uint32, optional, tag = "6")]
    pub max_size: Option<u32>,
}

/// `InitializeReq`. Carries the UbiServices ticket and session id, so its `Debug` shows neither.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct InitializeReq {
    #[prost(uint32, optional, tag = "1")]
    pub proto_version: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub game: Option<Game>,
    #[prost(enumeration = "ActivityStatus", optional, tag = "4")]
    pub activity_status: Option<i32>,
    #[prost(string, optional, tag = "5")]
    pub ubi_ticket: Option<String>,
    #[prost(string, optional, tag = "6")]
    pub localization: Option<String>,
    #[prost(bool, optional, tag = "7")]
    pub is_staging: Option<bool>,
    /// `sessiond_id` (sic) in the schema: the UbiServices session id.
    #[prost(string, optional, tag = "8")]
    pub session_id: Option<String>,
}

impl fmt::Debug for InitializeReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InitializeReq")
            .field("proto_version", &self.proto_version)
            .field("activity_status", &self.activity_status)
            .field("ubi_ticket_len", &self.ubi_ticket.as_ref().map(String::len))
            .field("localization", &self.localization)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct InitializeRsp {
    #[prost(bool, optional, tag = "1")]
    pub success: Option<bool>,
    #[prost(message, repeated, tag = "2")]
    pub relationships: Vec<Relationship>,
}

/// `Friend`: a user (any user, not only a friend).
#[derive(Clone, PartialEq, Message)]
pub struct Friend {
    /// The UbiServices profile id (a UUID).
    #[prost(string, optional, tag = "1")]
    pub account_id: Option<String>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub name_on_platform: Option<Vec<u8>>,
    /// Our own nickname for them.
    #[prost(bytes = "vec", optional, tag = "3")]
    pub nickname: Option<Vec<u8>>,
    #[prost(bool, optional, tag = "4")]
    pub is_favorite: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Relationship {
    #[prost(bool, optional, tag = "1")]
    pub blacklisted: Option<bool>,
    #[prost(message, optional, tag = "2")]
    pub friend: Option<Friend>,
    #[prost(enumeration = "Relation", optional, tag = "3")]
    pub relation: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Game {
    #[prost(uint32, optional, tag = "1")]
    pub uplay_id: Option<u32>,
    /// `GameSession` (join data), kept raw: we only show what is being played.
    #[prost(bytes = "vec", optional, tag = "2")]
    pub game_session: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "3")]
    pub product_name: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SetGameReq {
    #[prost(message, optional, tag = "1")]
    pub game: Option<Game>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SetActivityStatusReq {
    #[prost(enumeration = "ActivityStatus", optional, tag = "1")]
    pub activity_status: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Status {
    #[prost(message, optional, tag = "1")]
    pub user: Option<Friend>,
    #[prost(enumeration = "OnlineStatus", optional, tag = "2")]
    pub online_status: Option<i32>,
    #[prost(message, optional, tag = "3")]
    pub game: Option<Game>,
    #[prost(enumeration = "ActivityStatus", optional, tag = "6")]
    pub activity_status: Option<i32>,
    #[prost(bytes = "vec", optional, tag = "7")]
    pub localized_rich_presence: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub struct FriendsPush {
    #[prost(message, optional, tag = "1")]
    pub updated_relationship: Option<PushUpdatedRelationship>,
    #[prost(message, optional, tag = "2")]
    pub updated_status: Option<PushUpdatedStatus>,
    #[prost(message, optional, tag = "3")]
    pub join_game_invitation: Option<PushJoinGameInvitation>,
}

#[derive(Clone, PartialEq, Message)]
pub struct PushUpdatedRelationship {
    #[prost(message, optional, tag = "1")]
    pub relationship: Option<Relationship>,
}

#[derive(Clone, PartialEq, Message)]
pub struct PushUpdatedStatus {
    #[prost(message, optional, tag = "1")]
    pub status: Option<Status>,
    #[prost(bool, optional, tag = "2")]
    pub is_initial_status: Option<bool>,
}

// The parts of demux's own envelope this module needs beyond `crate::dmx`: the client keep-alive and the server's
// "connection closed" push (`Push.2`, e.g. `Connection_MultipleLogin`).

#[derive(Clone, PartialEq, Message)]
struct KeepAliveUpstream {
    #[prost(message, optional, tag = "2")]
    push: Option<KeepAlivePush>,
}

#[derive(Clone, PartialEq, Message)]
struct KeepAlivePush {
    #[prost(message, optional, tag = "3")]
    keep_alive: Option<Empty>,
}

#[derive(Clone, PartialEq, Message)]
struct Empty {}

#[derive(Clone, PartialEq, Message)]
struct DemuxDownstream {
    #[prost(message, optional, tag = "2")]
    push: Option<DemuxPush>,
}

#[derive(Clone, PartialEq, Message)]
struct DemuxPush {
    #[prost(message, optional, tag = "1")]
    data: Option<DataMessage>,
    /// `ConnectionClosedPush`, kept raw (its error code is only logged).
    #[prost(bytes = "vec", optional, tag = "2")]
    connection_closed: Option<Vec<u8>>,
}

/// `Upstream {2: Push {3: KeepAlivePush {}}}`: `12 02 1a 00`, as captured (`captures/dl.jsonl` L76).
pub fn keep_alive_frame() -> Vec<u8> {
    KeepAliveUpstream { push: Some(KeepAlivePush { keep_alive: Some(Empty {}) }) }.encode_to_vec()
}

// ───────────────────────────── building requests ─────────────────────────────

fn request(id: u32, r: FriendsReq) -> FriendsUpstream {
    FriendsUpstream { request: Some(FriendsReq { request_id: Some(id), ..r }) }
}

/// `InitializeReq` as the real launcher sends it, showing us as `activity`.
pub fn initialize_req(id: u32, session: &AccountSession, activity: ActivityStatus) -> FriendsUpstream {
    request(id, FriendsReq {
        initialize: Some(InitializeReq {
            proto_version: Some(PROTO_VERSION),
            game: None,
            activity_status: Some(activity as i32),
            ubi_ticket: Some(session.ticket.clone()),
            localization: Some(LOCALIZATION.into()),
            is_staging: Some(false),
            session_id: Some(session.session_id.clone()),
        }),
        ..Default::default()
    })
}

/// `SetGameReq`: `None` = not in a game (what the launcher sends right after initializing).
pub fn set_game_req(id: u32, game: Option<Game>) -> FriendsUpstream {
    request(id, FriendsReq { set_game: Some(SetGameReq { game }), ..Default::default() })
}

pub fn set_activity_req(id: u32, activity: ActivityStatus) -> FriendsUpstream {
    request(id, FriendsReq {
        set_activity_status: Some(SetActivityStatusReq { activity_status: Some(activity as i32) }),
        ..Default::default()
    })
}

fn user(profile_id: &str) -> Friend {
    Friend { account_id: Some(profile_id.to_owned()), ..Default::default() }
}

/// The request that carries out `action`.
pub fn action_req(id: u32, action: &FriendAction) -> FriendsUpstream {
    let r = match action {
        FriendAction::Accept { profile_id } => {
            FriendsReq { accept_friendship: Some(UserReq { user: Some(user(profile_id)) }), ..Default::default() }
        }
        FriendAction::Decline { profile_id } => {
            FriendsReq { decline_friendship: Some(UserReq { user: Some(user(profile_id)) }), ..Default::default() }
        }
        FriendAction::Request { profile_id } => {
            FriendsReq { request_friendships: Some(RequestFriendshipsReq { users: vec![user(profile_id)] }), ..Default::default() }
        }
        FriendAction::InviteToGame { profile_id, game } => FriendsReq {
            join_game_invitation: Some(JoinGameInvitationReq { account_id_to: Some(profile_id.clone()), game: Some(game.clone()) }),
            ..Default::default()
        },
        FriendAction::DeclineGameInvite { profile_id } => FriendsReq {
            decline_game_invite: Some(DeclineGameInviteReq { account_id: Some(profile_id.clone()) }),
            ..Default::default()
        },
    };
    request(id, r)
}

/// Whether a response answers an action, and if so whether it succeeded: `Some(true)` only for an explicit
/// `ok`/`success`. `None`: not an action response (`SetGameRsp`, `SetActivityStatusRsp`, …).
pub fn action_outcome(r: &FriendsRsp) -> Option<bool> {
    let flag = |s: &Option<SuccessRsp>| s.as_ref().map(|s| s.success == Some(true));
    flag(&r.accept_friendship)
        .or_else(|| flag(&r.decline_friendship))
        .or_else(|| flag(&r.join_game_invitation))
        .or_else(|| flag(&r.decline_game_invite))
        .or_else(|| r.request_friendships.as_ref().map(|f| !f.ok.is_empty() && f.ok.iter().all(|ok| *ok)))
}

/// A [`Game`] to invite friends to: `uplay_id`, its name if known, and the session the game published
/// (`SetGameSessionReq` on `uplay_ipc`), if any.
pub fn invite_game(product_id: u32, product_name: Option<&str>, session: Option<&GameSession>) -> Game {
    Game {
        uplay_id: Some(product_id),
        game_session: session.map(Message::encode_to_vec),
        product_name: product_name.map(|n| n.as_bytes().to_vec()),
    }
}

// ───────────────────────────── presence mapping ─────────────────────────────

/// The kind of an action, for logs (never its profile ids).
pub fn action_name(a: &FriendAction) -> &'static str {
    match a {
        FriendAction::Accept { .. } => "AcceptFriendshipReq",
        FriendAction::Decline { .. } => "DeclineFriendshipReq",
        FriendAction::Request { .. } => "RequestFriendshipsReq",
        FriendAction::InviteToGame { .. } => "JoinGameInvitationReq",
        FriendAction::DeclineGameInvite { .. } => "DeclineGameInviteReq",
    }
}

/// What we send for the presence the UI picked. `Offline` can't be picked; it means `Invisible`.
pub fn activity_for(p: PresenceStatus) -> ActivityStatus {
    match p {
        PresenceStatus::Online => ActivityStatus::Normal,
        PresenceStatus::Away => ActivityStatus::Away,
        PresenceStatus::DoNotDisturb => ActivityStatus::Busy,
        PresenceStatus::Invisible | PresenceStatus::Offline => ActivityStatus::Invisible,
    }
}

/// A friend's presence from their `Status`. Invisible friends are sent to us as offline; if one ever arrives as
/// `Invisible`, it is shown as offline too.
pub fn presence_of(online: OnlineStatus, activity: ActivityStatus) -> PresenceStatus {
    match (online, activity) {
        (OnlineStatus::Offline, _) | (_, ActivityStatus::Invisible) => PresenceStatus::Offline,
        (_, ActivityStatus::Away) => PresenceStatus::Away,
        (_, ActivityStatus::Busy) => PresenceStatus::DoNotDisturb,
        (_, ActivityStatus::Normal) => PresenceStatus::Online,
    }
}

fn text(b: &Option<Vec<u8>>) -> Option<String> {
    let s = String::from_utf8_lossy(b.as_deref()?).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

// ───────────────────────────── the friends book ─────────────────────────────

/// What a friends connection reports.
#[derive(Clone, Debug, PartialEq)]
pub enum FriendsEvent {
    /// The full relationship list (`InitializeRsp`): replaces everything known.
    Relationships(Vec<Relationship>),
    /// One relationship changed (`PushUpdatedRelationship`).
    Relationship(Relationship),
    /// Someone's status changed (`PushUpdatedStatus`).
    Status(Status),
    /// A friend invited us to a game (`PushJoinGameInvitation`).
    GameInvite(JoinGameInvite),
    /// The answer to [`FriendsCommand::Action`] `id`.
    ActionDone { id: u64, result: Result<(), ActionError> },
}

/// Something the user asked of `friends_service`.
#[derive(Clone, Debug, PartialEq)]
pub enum FriendAction {
    /// `AcceptFriendshipReq` (`Req.4`).
    Accept { profile_id: String },
    /// `DeclineFriendshipReq` (`Req.7`).
    Decline { profile_id: String },
    /// `RequestFriendshipsReq` (`Req.17`) for one user.
    Request { profile_id: String },
    /// `JoinGameInvitationReq` (`Req.14`).
    InviteToGame { profile_id: String, game: Game },
    /// `DeclineGameInviteReq` (`Req.20`), naming the inviter.
    DeclineGameInvite { profile_id: String },
}

/// Why a [`FriendAction`] didn't happen. The `Display` text is for people (overlay toasts).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionError {
    /// No `friends_service` connection is up right now.
    NotConnected,
    /// The connection dropped before Ubisoft answered.
    ConnectionLost,
    /// No answer within [`ACTION_TIMEOUT`].
    TimedOut,
    /// Ubisoft answered "not ok".
    Rejected,
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ActionError::NotConnected => "Not connected to Ubisoft friends right now",
            ActionError::ConnectionLost => "The connection to Ubisoft friends dropped; try again",
            ActionError::TimedOut => "Ubisoft didn't answer in time",
            ActionError::Rejected => "Ubisoft refused it",
        })
    }
}

impl std::error::Error for ActionError {}

/// How long a [`FriendAction`] waits for Ubisoft's answer.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, Default)]
struct Entry {
    name: Option<String>,
    relation: Option<Relation>,
    blacklisted: bool,
    favorite: bool,
    presence: PresenceStatus,
    game: Option<FriendGame>,
    /// Whether a status has been seen (until then a friend is offline).
    has_status: bool,
}

/// Everything known about the account's relationships and its friends' statuses. Pure state: [`Self::apply`]
/// folds [`FriendsEvent`]s in, [`Self::view`] gives what the UI shows.
#[derive(Clone, Debug, Default)]
pub struct FriendsBook {
    entries: BTreeMap<String, Entry>,
}

impl FriendsBook {
    pub fn apply(&mut self, ev: FriendsEvent) {
        match ev {
            FriendsEvent::Relationships(list) => {
                // Statuses survive a re-initialize (pushes for them may have raced ahead of the response).
                let old = std::mem::take(&mut self.entries);
                for r in list {
                    self.relationship(r, &old);
                }
            }
            FriendsEvent::Relationship(r) => {
                let old = BTreeMap::new();
                self.relationship(r, &old);
            }
            FriendsEvent::Status(s) => self.status(s),
            FriendsEvent::GameInvite(_) | FriendsEvent::ActionDone { .. } => {}
        }
    }

    fn relationship(&mut self, r: Relationship, old: &BTreeMap<String, Entry>) {
        let Some(user) = r.friend.as_ref() else { return };
        let Some(id) = user.account_id.clone().filter(|id| !id.is_empty()) else { return };
        let relation = r.relation();
        let blacklisted = r.blacklisted.unwrap_or(false);
        if relation == Relation::NoRelationship && !blacklisted {
            // Unfriended / request withdrawn: forget it, but keep a status we might still get pushes for.
            if let Some(e) = self.entries.get_mut(&id) {
                e.relation = None;
            }
            return;
        }
        let mut e = self.entries.remove(&id).or_else(|| old.get(&id).cloned()).unwrap_or_default();
        e.name = text(&user.nickname).or_else(|| text(&user.name_on_platform)).or(e.name);
        e.favorite = user.is_favorite.unwrap_or(e.favorite);
        e.relation = Some(relation);
        e.blacklisted = blacklisted;
        self.entries.insert(id, e);
    }

    fn status(&mut self, s: Status) {
        let Some(id) = s.user.as_ref().and_then(|u| u.account_id.clone()).filter(|id| !id.is_empty()) else { return };
        let e = self.entries.entry(id).or_default();
        if let Some(name) = s.user.as_ref().and_then(|u| text(&u.name_on_platform)) {
            e.name.get_or_insert(name);
        }
        let online = s.online_status();
        e.presence = presence_of(online, s.activity_status());
        e.game = match (online, &s.game) {
            (OnlineStatus::InGame, Some(g)) if e.presence != PresenceStatus::Offline => {
                Some(FriendGame { product_id: g.uplay_id.unwrap_or(0), name: text(&g.product_name) })
            }
            (OnlineStatus::InGame, None) if e.presence != PresenceStatus::Offline => Some(FriendGame::default()),
            _ => None,
        };
        e.has_status = true;
    }

    /// Accepted friends (sorted with [`daisy_ipc::sort_friends`]) and pending incoming requests (by name). Blocked
    /// players and requests we sent are left out.
    pub fn view(&self) -> (Vec<FriendInfo>, Vec<FriendRequestInfo>) {
        let name = |e: &Entry| e.name.clone().unwrap_or_else(|| UNKNOWN_NAME.into());
        let mut friends = Vec::new();
        let mut requests = Vec::new();
        for (id, e) in &self.entries {
            if e.blacklisted {
                continue;
            }
            match e.relation {
                Some(Relation::Friends) => friends.push(FriendInfo {
                    profile_id: id.clone(),
                    display_name: name(e),
                    presence: if e.has_status { e.presence } else { PresenceStatus::Offline },
                    game: e.game.clone(),
                    favorite: e.favorite,
                }),
                Some(Relation::PendingReceivedInvite) => {
                    requests.push(FriendRequestInfo { profile_id: id.clone(), display_name: name(e) })
                }
                _ => {}
            }
        }
        daisy_ipc::sort_friends(&mut friends);
        requests.sort_by(|a, b| (a.display_name.to_lowercase(), &a.profile_id).cmp(&(b.display_name.to_lowercase(), &b.profile_id)));
        (friends, requests)
    }

    /// Everyone we have a name for, by profile id.
    pub fn names(&self) -> HashMap<String, String> {
        self.entries.iter().filter_map(|(id, e)| Some((id.clone(), e.name.clone()?))).collect()
    }

    /// What we call `profile_id` (nickname, else their name), if we know them.
    pub fn name_of(&self, profile_id: &str) -> Option<String> {
        self.entries.get(profile_id).and_then(|e| e.name.clone())
    }

    /// Whether `profile_id` is an accepted friend.
    pub fn is_friend(&self, profile_id: &str) -> bool {
        self.entries.get(profile_id).is_some_and(|e| !e.blacklisted && e.relation == Some(Relation::Friends))
    }

    /// `(friends, incoming requests, sent requests, blocked)`, for logs.
    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let mut c = (0, 0, 0, 0);
        for e in self.entries.values() {
            match (e.blacklisted, e.relation) {
                (true, _) => c.3 += 1,
                (false, Some(Relation::Friends)) => c.0 += 1,
                (false, Some(Relation::PendingReceivedInvite)) => c.1 += 1,
                (false, Some(Relation::PendingSentInvite)) => c.2 += 1,
                _ => {}
            }
        }
        c
    }
}

// ───────────────────────────── the provider ─────────────────────────────

/// What the driver asks of a running friends connection.
#[derive(Clone, Debug, PartialEq)]
pub enum FriendsCommand {
    /// Show us as this (`SetActivityStatusReq`).
    SetActivity(ActivityStatus),
    /// End this connection cleanly; the driver reconnects at once (a fresh `InitializeRsp`).
    Refresh,
    /// Carry out `action`; answer with [`FriendsEvent::ActionDone`] `{id, ..}` once Ubisoft has (a connection that
    /// ends first needn't: the driver fails what is outstanding).
    Action { id: u64, action: FriendAction },
}

/// A friends connection: demux in production, a fake in tests.
#[async_trait]
pub trait FriendsProvider: Send + Sync {
    /// Connect as `session`, showing us as `activity`; report what happens on `events` and carry out `commands`.
    /// Runs until the connection drops (an error), or `Ok` after [`FriendsCommand::Refresh`] / when either channel
    /// closes.
    async fn run(
        &self,
        session: &AccountSession,
        activity: ActivityStatus,
        events: mpsc::UnboundedSender<FriendsEvent>,
        commands: &mut mpsc::UnboundedReceiver<FriendsCommand>,
    ) -> Result<(), DmxError>;
}

/// `friends_service` on demux.
pub struct DmxFriendsProvider {
    client: DmxClient,
}

impl DmxFriendsProvider {
    pub fn new(client: DmxClient) -> Self {
        Self { client }
    }
}

/// Aborts the task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Every complete u32-BE service frame at the front of `inbox`.
fn take_service_frames(inbox: &mut Vec<u8>) -> Result<Vec<Vec<u8>>, DmxError> {
    let mut out = Vec::new();
    let mut at = 0;
    while inbox.len() - at >= 4 {
        let n = u32::from_be_bytes(inbox[at..at + 4].try_into().expect("4 bytes")) as usize;
        if n > MAX_FRAME_LEN {
            return Err(DmxError::Protocol(format!("friends frame length {n} exceeds limit")));
        }
        if inbox.len() - at - 4 < n {
            break;
        }
        out.push(inbox[at + 4..at + 4 + n].to_vec());
        at += 4 + n;
    }
    inbox.drain(..at);
    Ok(out)
}

/// The event a server push carries, if any.
fn push_event(p: FriendsPush) -> Option<FriendsEvent> {
    if let Some(r) = p.updated_relationship.and_then(|r| r.relationship) {
        return Some(FriendsEvent::Relationship(r));
    }
    if let Some(i) = p.join_game_invitation.and_then(|j| j.invite) {
        return Some(FriendsEvent::GameInvite(i));
    }
    p.updated_status.and_then(|s| s.status).map(FriendsEvent::Status)
}

/// What to do with one service frame after initialization: `false` once the driver has gone away. `actions` maps
/// our outstanding request ids to the driver's action ids.
fn handle_frame(frame: &[u8], events: &mpsc::UnboundedSender<FriendsEvent>, actions: &mut HashMap<u32, u64>) -> bool {
    match FriendsDownstream::decode(frame) {
        Ok(FriendsDownstream { push: Some(p), .. }) => match push_event(p) {
            Some(ev) => events.send(ev).is_ok(),
            None => {
                tracing::debug!(len = frame.len(), "friends: push we don't use");
                true
            }
        },
        Ok(FriendsDownstream { response: Some(r), .. }) => {
            let action = r.request_id.and_then(|rid| actions.remove(&rid));
            if let Some(id) = action {
                let ok = action_outcome(&r).unwrap_or(false);
                tracing::info!(request_id = ?r.request_id, ok, "friends: action response");
                return events.send(FriendsEvent::ActionDone { id, result: if ok { Ok(()) } else { Err(ActionError::Rejected) } }).is_ok();
            }
            let set_game = r.set_game.and_then(|s| s.success);
            let set_activity = r.set_activity_status.and_then(|s| s.success);
            tracing::info!(request_id = ?r.request_id, ?set_game, ?set_activity, "friends: response");
            true
        }
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(len = frame.len(), error = %e, "friends: undecodable frame; skipped");
            true
        }
    }
}

#[async_trait]
impl FriendsProvider for DmxFriendsProvider {
    async fn run(
        &self,
        session: &AccountSession,
        activity: ActivityStatus,
        events: mpsc::UnboundedSender<FriendsEvent>,
        commands: &mut mpsc::UnboundedReceiver<FriendsCommand>,
    ) -> Result<(), DmxError> {
        let progress = Progress::new();
        let setup = async {
            let mut stream = self.client.connect(&progress).await?;
            let mut s = DemuxSession::new(&mut stream);
            s.handshake(session, &progress).await?;
            let conn = s.open(1, FRIENDS_SERVICE, STEP_OPEN, &progress).await?;
            s.send(&service_push(conn, &initialize_req(1, session, activity))).await?;
            let mut early = Vec::new();
            let init = s
                .service_recv(conn, |f| match FriendsDownstream::decode(f) {
                    Ok(FriendsDownstream { response: Some(FriendsRsp { request_id: Some(1), initialize: Some(i), .. }), .. }) => Some(i),
                    Ok(FriendsDownstream { push: Some(p), .. }) => {
                        early.push(p);
                        None
                    }
                    _ => None,
                })
                .await?;
            let leftover = s.inboxes.remove(&conn).unwrap_or_default();
            Ok::<_, DmxError>((stream, conn, init, early, leftover))
        };
        let (stream, conn, init, early, mut inbox) = match tokio::time::timeout(self.client.timeout(), setup).await {
            Ok(r) => r?,
            Err(_) => return Err(DmxError::TimedOut(progress.last())),
        };
        if init.success != Some(true) {
            return Err(DmxError::Protocol(format!("friends_service InitializeRsp success = {:?}", init.success)));
        }
        let mut book = FriendsBook::default();
        book.apply(FriendsEvent::Relationships(init.relationships.clone()));
        let (friends, incoming, sent, blocked) = book.counts();
        tracing::info!(conn_id = conn, friends, incoming, sent, blocked, ?activity, "friends: initialized");
        if events.send(FriendsEvent::Relationships(init.relationships)).is_err() {
            return Ok(());
        }
        for ev in early.into_iter().filter_map(push_event) {
            if events.send(ev).is_err() {
                return Ok(());
            }
        }

        let (mut r, mut w) = tokio::io::split(stream);
        // Like the launcher: say we're not in a game.
        write_frame(&mut w, &service_push(conn, &set_game_req(2, None)).encode_to_vec()).await?;
        let mut next_id = 3u32;

        // Frames are read on their own task: `read_frame` isn't cancel safe, a channel receive is. The task holds the
        // read half, so it must die with this future (also when the driver drops it for a new session), or the old
        // demux connection would stay open next to the new one.
        let (frames_tx, mut frames) = mpsc::channel::<std::io::Result<Option<Vec<u8>>>>(64);
        let _reader = AbortOnDrop(tokio::spawn(async move {
            loop {
                let f = read_frame(&mut r).await;
                let end = !matches!(f, Ok(Some(_)));
                if frames_tx.send(f).await.is_err() || end {
                    break;
                }
            }
        }));
        let start = tokio::time::Instant::now() + KEEP_ALIVE_INTERVAL;
        let mut keep_alive = tokio::time::interval_at(start, KEEP_ALIVE_INTERVAL);
        let mut actions: HashMap<u32, u64> = HashMap::new();

        let result = 'conn: loop {
            // Service frames that arrived with the InitializeRsp (or before the split).
            let pending = match take_service_frames(&mut inbox) {
                Ok(f) => f,
                Err(e) => break Err(e),
            };
            for f in pending {
                if !handle_frame(&f, &events, &mut actions) {
                    break 'conn Ok(());
                }
            }
            tokio::select! {
                f = frames.recv() => match f {
                    None | Some(Ok(None)) => break Err(DmxError::Closed),
                    Some(Err(e)) => break Err(e.into()),
                    Some(Ok(Some(raw))) => match DemuxDownstream::decode(raw.as_slice()) {
                        Ok(DemuxDownstream { push: Some(DemuxPush { connection_closed: Some(c), .. }) }) => {
                            tracing::warn!(detail_len = c.len(), "friends: demux closed the connection (ConnectionClosedPush)");
                            break Err(DmxError::Closed);
                        }
                        Ok(DemuxDownstream { push: Some(DemuxPush { data: Some(d), .. }) }) if d.connection_id == Some(conn) => {
                            inbox.extend_from_slice(d.data.as_deref().unwrap_or_default());
                        }
                        Ok(_) => tracing::debug!(len = raw.len(), "friends: demux message for another connection"),
                        Err(e) => tracing::warn!(len = raw.len(), error = %e, "friends: undecodable demux frame"),
                    },
                },
                cmd = commands.recv() => match cmd {
                    None | Some(FriendsCommand::Refresh) => break Ok(()),
                    Some(FriendsCommand::SetActivity(a)) => {
                        tracing::info!(activity = ?a, request_id = next_id, "friends: SetActivityStatusReq");
                        if let Err(e) = write_frame(&mut w, &service_push(conn, &set_activity_req(next_id, a)).encode_to_vec()).await {
                            break Err(e.into());
                        }
                        next_id = next_id.wrapping_add(1).max(3);
                    }
                    Some(FriendsCommand::Action { id, action }) => {
                        // The kind only: no profile ids in the log.
                        tracing::info!(action = action_name(&action), request_id = next_id, "friends: action request");
                        actions.insert(next_id, id);
                        if let Err(e) = write_frame(&mut w, &service_push(conn, &action_req(next_id, &action)).encode_to_vec()).await {
                            break Err(e.into());
                        }
                        next_id = next_id.wrapping_add(1).max(3);
                    }
                },
                _ = keep_alive.tick() => {
                    tracing::trace!("friends: demux keep-alive");
                    if let Err(e) = write_frame(&mut w, &keep_alive_frame()).await {
                        break Err(e.into());
                    }
                }
            }
        };
        w.shutdown().await.ok();
        result
    }
}

// ───────────────────────────── shared state + driver ─────────────────────────────

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Shared {
    friends: Vec<FriendInfo>,
    requests: Vec<FriendRequestInfo>,
    presence: PresenceStatus,
    control: Option<mpsc::UnboundedSender<FriendsCommand>>,
    /// A connection has initialized and not ended since.
    connected: bool,
    /// Our names for people (friends, requests, the sent and the blocked), from the last book published.
    names: HashMap<String, String>,
    /// Actions sent to the connection and not yet answered.
    pending: HashMap<u64, oneshot::Sender<Result<(), ActionError>>>,
    next_action: u64,
}

/// The friends part of [`AppState`]: the latest list (for snapshots) and the way to the running connection.
#[derive(Default)]
pub struct FriendsState {
    shared: Mutex<Shared>,
}

impl FriendsState {
    pub fn friends(&self) -> Vec<FriendInfo> {
        lock(&self.shared).friends.clone()
    }

    pub fn requests(&self) -> Vec<FriendRequestInfo> {
        lock(&self.shared).requests.clone()
    }

    /// The presence we show (or will show once connected).
    pub fn presence(&self) -> PresenceStatus {
        lock(&self.shared).presence
    }

    /// Store a new list; `true` if it differs from the last one.
    pub(crate) fn replace(&self, friends: Vec<FriendInfo>, requests: Vec<FriendRequestInfo>) -> bool {
        let mut s = lock(&self.shared);
        if s.friends == friends && s.requests == requests {
            return false;
        }
        s.friends = friends;
        s.requests = requests;
        true
    }

    /// [`daisy_ipc::UiCommand::SetPresence`]: remembered (and used for the next connection), and sent to Ubisoft at
    /// once if connected. `Offline` is stored as `Invisible`.
    pub fn set_presence(&self, p: PresenceStatus) {
        let p = if p == PresenceStatus::Offline { PresenceStatus::Invisible } else { p };
        let mut s = lock(&self.shared);
        let changed = s.presence != p;
        s.presence = p;
        tracing::info!(presence = ?p, changed, connected = s.control.is_some(), "friends: presence set");
        if changed {
            if let Some(c) = &s.control {
                let _ = c.send(FriendsCommand::SetActivity(activity_for(p)));
            }
        }
    }

    /// [`daisy_ipc::UiCommand::RefreshFriends`]: `false` if no friends service is running.
    pub fn refresh(&self) -> bool {
        lock(&self.shared).control.as_ref().is_some_and(|c| c.send(FriendsCommand::Refresh).is_ok())
    }

    /// Whether a friends connection is up (initialized and not ended since).
    pub fn connected(&self) -> bool {
        lock(&self.shared).connected
    }

    /// Whether `profile_id` is in the friends list.
    pub fn is_friend(&self, profile_id: &str) -> bool {
        lock(&self.shared).friends.iter().any(|f| f.profile_id == profile_id)
    }

    /// Our name for `profile_id`, if we know them.
    pub fn name_of(&self, profile_id: &str) -> Option<String> {
        lock(&self.shared).names.get(profile_id).cloned()
    }

    /// Carry out `action` on the running connection and wait (at most [`ACTION_TIMEOUT`]) for Ubisoft's answer.
    pub async fn perform(&self, action: FriendAction) -> Result<(), ActionError> {
        let (rx, id) = {
            let mut s = lock(&self.shared);
            if !s.connected {
                return Err(ActionError::NotConnected);
            }
            let Some(control) = s.control.clone() else { return Err(ActionError::NotConnected) };
            s.next_action += 1;
            let id = s.next_action;
            let (tx, rx) = oneshot::channel();
            // Registered before sending, so a connection that ends at once still fails it (see `fail_pending`).
            s.pending.insert(id, tx);
            if control.send(FriendsCommand::Action { id, action }).is_err() {
                s.pending.remove(&id);
                return Err(ActionError::NotConnected);
            }
            (rx, id)
        };
        match tokio::time::timeout(ACTION_TIMEOUT, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(ActionError::ConnectionLost),
            Err(_) => {
                lock(&self.shared).pending.remove(&id);
                Err(ActionError::TimedOut)
            }
        }
    }

    /// Answer action `id` (no-op if it already was, or timed out).
    fn complete(&self, id: u64, result: Result<(), ActionError>) {
        if let Some(tx) = lock(&self.shared).pending.remove(&id) {
            let _ = tx.send(result);
        }
    }

    /// Fail every outstanding action (the connection ended) and mark us disconnected.
    fn disconnected(&self, why: ActionError) {
        let pending: Vec<_> = {
            let mut s = lock(&self.shared);
            s.connected = false;
            s.pending.drain().map(|(_, tx)| tx).collect()
        };
        for tx in pending {
            let _ = tx.send(Err(why.clone()));
        }
    }

    fn set_connected(&self) {
        lock(&self.shared).connected = true;
    }

    fn set_names(&self, names: HashMap<String, String>) {
        lock(&self.shared).names = names;
    }

    fn attach(&self) -> mpsc::UnboundedReceiver<FriendsCommand> {
        let (tx, rx) = mpsc::unbounded_channel();
        lock(&self.shared).control = Some(tx);
        rx
    }
}

/// A command that arrived while no connection was up: actions are answered "not connected" at once (a reconnect
/// must not replay them later), the rest are already reflected in [`FriendsState`].
fn reject_stale(state: &AppState, cmd: FriendsCommand) {
    if let FriendsCommand::Action { id, .. } = cmd {
        state.friends().complete(id, Err(ActionError::NotConnected));
    }
}

enum Ended {
    Run(Result<(), DmxError>),
    NewSession,
    Stopped,
}

/// Keep a friends connection open for the daemon's session (waiting for one if there is none yet), publishing every
/// change to UI clients ([`AppState::publish_friends`]); reconnect when it drops (back-off [`RETRY_MIN`] …
/// [`RETRY_MAX`]), at once on [`FriendsCommand::Refresh`], and with the new session when it changes.
pub fn spawn(state: Arc<AppState>, provider: Arc<dyn FriendsProvider>) -> tokio::task::JoinHandle<()> {
    let commands = state.friends().attach();
    tokio::spawn(drive(state, provider, commands))
}

async fn drive(state: Arc<AppState>, provider: Arc<dyn FriendsProvider>, mut commands: mpsc::UnboundedReceiver<FriendsCommand>) {
    let mut sessions = state.subscribe_session();
    let mut delay = RETRY_MIN;
    loop {
        let session = loop {
            if let Some(s) = sessions.borrow_and_update().clone() {
                break s;
            }
            if sessions.changed().await.is_err() {
                return;
            }
        };
        // Commands sent while disconnected are stale: the new connection initializes with the stored presence, and
        // actions are answered "not connected". (Drain first, then read the presence, so one picked in between still
        // reaches the connection.)
        while let Ok(c) = commands.try_recv() {
            reject_stale(&state, c);
        }
        let activity = activity_for(state.friends().presence());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut book = FriendsBook::default();
        let mut initialized = false;
        let mut up_since = None;
        let ended = {
            let run = provider.run(&session, activity, tx, &mut commands);
            tokio::pin!(run);
            loop {
                tokio::select! {
                    r = &mut run => break Ended::Run(r),
                    Some(ev) = rx.recv() => {
                        // Statuses arrive one push each right after initializing: publish once they've settled.
                        let mut changed = false;
                        let mut next = Some(ev);
                        while let Some(ev) = next {
                            changed |= absorb(&state, &mut book, &mut initialized, ev);
                            next = rx.try_recv().ok();
                        }
                        if initialized && up_since.is_none() {
                            up_since = Some(tokio::time::Instant::now());
                            state.friends().set_connected();
                        }
                        if changed {
                            publish(&state, &book);
                        }
                    }
                    r = sessions.changed() => break if r.is_err() { Ended::Stopped } else { Ended::NewSession },
                }
            }
        };
        let mut changed = false;
        while let Ok(ev) = rx.try_recv() {
            changed |= absorb(&state, &mut book, &mut initialized, ev);
        }
        state.friends().disconnected(ActionError::ConnectionLost);
        if initialized && changed {
            publish(&state, &book);
        }
        // Only a connection that stayed up a while earns a quick retry: a server that accepts and then kicks us
        // (e.g. `MultipleLogin`) keeps backing off.
        if up_since.is_some_and(|t: tokio::time::Instant| t.elapsed() >= HEALTHY_AFTER) {
            delay = RETRY_MIN;
        }
        match ended {
            Ended::Stopped => return,
            Ended::NewSession => {
                tracing::info!("friends: new session; reconnecting");
                // Invites came to the old account session: they can't be answered from the new one.
                state.drop_all_invites();
            }
            Ended::Run(Ok(())) => tracing::info!("friends: reconnecting (refresh)"),
            Ended::Run(Err(e)) => {
                tracing::warn!(error = %e, retry_in = ?delay, "friends: connection lost");
                let wait = tokio::time::sleep(delay);
                tokio::pin!(wait);
                delay = (delay * 2).min(RETRY_MAX);
                loop {
                    tokio::select! {
                        _ = &mut wait => break,
                        r = sessions.changed() => { if r.is_err() { return } break }
                        cmd = commands.recv() => match cmd {
                            None => return,
                            Some(FriendsCommand::Refresh) => break,
                            // A presence is already stored in `FriendsState` (the next connection initializes with
                            // it); an action is answered "not connected".
                            Some(c) => reject_stale(&state, c),
                        },
                    }
                }
            }
        }
    }
}

/// Fold one connection event in: list changes into `book` (returns whether the list changed), action answers to
/// their waiters, game invites to the overlay.
fn absorb(state: &AppState, book: &mut FriendsBook, initialized: &mut bool, ev: FriendsEvent) -> bool {
    match ev {
        FriendsEvent::ActionDone { id, result } => {
            state.friends().complete(id, result);
            false
        }
        FriendsEvent::GameInvite(invite) => {
            match invite.account_id_from.clone().filter(|id| !id.is_empty()) {
                Some(from) => {
                    let name = book.name_of(&from).unwrap_or_else(|| UNKNOWN_NAME.into());
                    state.receive_game_invite(from, name, invite.game.unwrap_or_default());
                }
                None => tracing::warn!("friends: game invite without a sender; ignored"),
            }
            false
        }
        ev => {
            *initialized |= matches!(ev, FriendsEvent::Relationships(_));
            book.apply(ev);
            true
        }
    }
}

fn publish(state: &AppState, book: &FriendsBook) {
    let (friends, requests) = book.view();
    state.friends().set_names(book.names());
    state.publish_friends(friends, requests);
}

/// One look at the account's friends: connect (showing us as invisible, so friends don't see us come online), wait
/// until no status has arrived for `settle` (or `limit` has passed since the start, whichever is first), and
/// disconnect. No list within `limit` is [`DmxError::TimedOut`].
pub async fn fetch_once(
    provider: &dyn FriendsProvider,
    session: &AccountSession,
    settle: Duration,
    limit: Duration,
) -> Result<(Vec<FriendInfo>, Vec<FriendRequestInfo>), DmxError> {
    let deadline = tokio::time::Instant::now() + limit;
    let (ctl, mut commands) = mpsc::unbounded_channel();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let run = provider.run(session, ActivityStatus::Invisible, tx, &mut commands);
    let collect = async move {
        let mut book = FriendsBook::default();
        let mut initialized = false;
        let mut timed_out = false;
        loop {
            let until = if initialized { (tokio::time::Instant::now() + settle).min(deadline) } else { deadline };
            match tokio::time::timeout_at(until, rx.recv()).await {
                Ok(Some(ev)) => {
                    initialized |= matches!(ev, FriendsEvent::Relationships(_));
                    book.apply(ev);
                }
                // The connection ended.
                Ok(None) => break,
                // Settled, or out of time.
                Err(_) => {
                    timed_out = !initialized;
                    break;
                }
            }
        }
        let _ = ctl.send(FriendsCommand::Refresh);
        (initialized.then_some(book), timed_out)
    };
    // `run` is bounded too: in its setup by the client's timeout, after it by the `Refresh` above.
    let (r, (book, timed_out)) = tokio::join!(run, collect);
    match (r, book) {
        (_, Some(book)) => Ok(book.view()),
        (_, None) if timed_out => Err(DmxError::TimedOut("friends list")),
        (Err(e), None) => Err(e),
        (Ok(()), None) => Err(DmxError::Closed),
    }
}

/// `daisy-daemon friends`, as text: one line per friend (in list order), then the incoming requests.
pub fn format_friends(friends: &[FriendInfo], requests: &[FriendRequestInfo]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if friends.is_empty() {
        out.push_str("No friends.\n");
    }
    for f in friends {
        let presence = match (&f.game, f.presence) {
            (Some(g), PresenceStatus::Online | PresenceStatus::DoNotDisturb) => match &g.name {
                Some(n) => format!("in {n}"),
                None => format!("in game {}", g.product_id),
            },
            (_, p) => format!("{p:?}").to_lowercase(),
        };
        let fav = if f.favorite { " *" } else { "" };
        let _ = writeln!(out, "{:<28} {:<24} {}{fav}", f.display_name, presence, f.profile_id);
    }
    if !requests.is_empty() {
        let _ = writeln!(out, "\nFriend requests ({}):", requests.len());
        for r in requests {
            let _ = writeln!(out, "{:<28} {}", r.display_name, r.profile_id);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friends_as_text() {
        let friends = [
            FriendInfo {
                profile_id: "p1".into(),
                display_name: "Kestrel_9".into(),
                presence: PresenceStatus::Online,
                game: Some(FriendGame { product_id: 635, name: Some("Rainbow Six Siege".into()) }),
                favorite: true,
            },
            FriendInfo { profile_id: "p2".into(), display_name: "Brisk".into(), presence: PresenceStatus::Away, ..Default::default() },
        ];
        let requests = [FriendRequestInfo { profile_id: "p3".into(), display_name: "Corvid".into() }];
        let text = format_friends(&friends, &requests);
        let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
        assert!(lines[0].starts_with("Kestrel_9") && lines[0].contains("in Rainbow Six Siege") && lines[0].ends_with("p1 *"));
        assert!(lines[1].starts_with("Brisk") && lines[1].contains("away"));
        assert_eq!(lines[3], "Friend requests (1):");
        assert!(lines[4].starts_with("Corvid") && lines[4].ends_with("p3"));
        assert_eq!(format_friends(&[], &[]), "No friends.\n");
    }

    fn user(id: &str, name: &str) -> Friend {
        Friend { account_id: Some(id.into()), name_on_platform: Some(name.as_bytes().to_vec()), nickname: Some(vec![]), is_favorite: Some(false) }
    }

    fn rel(id: &str, name: &str, relation: Relation, blacklisted: bool) -> Relationship {
        Relationship { blacklisted: Some(blacklisted), friend: Some(user(id, name)), relation: Some(relation as i32) }
    }

    fn status(id: &str, online: OnlineStatus, activity: ActivityStatus, game: Option<(u32, &str)>) -> Status {
        Status {
            user: Some(Friend { account_id: Some(id.into()), ..Default::default() }),
            online_status: Some(online as i32),
            game: game.map(|(id, name)| Game { uplay_id: Some(id), game_session: None, product_name: Some(name.as_bytes().to_vec()) }),
            activity_status: Some(activity as i32),
            localized_rich_presence: Some(vec![]),
        }
    }

    #[test]
    fn keep_alive_is_the_captured_four_bytes() {
        assert_eq!(keep_alive_frame(), [0x12, 0x02, 0x1a, 0x00]);
    }

    #[test]
    fn set_game_requests_have_the_captured_lengths() {
        // L47: `SetGameReq {}` (18 bytes on demux); L77: UNO (3352, "UNO") (28 bytes). Connection id 1, request 1/3.
        assert_eq!(service_push(1, &set_game_req(1, None)).encoded_len(), 18);
        let uno = Game { uplay_id: Some(3352), game_session: None, product_name: Some(b"UNO".to_vec()) };
        assert_eq!(service_push(1, &set_game_req(3, Some(uno))).encoded_len(), 28);
    }

    #[test]
    fn initialize_matches_the_captured_layout_and_hides_secrets() {
        // L36: 3596 bytes with a 3518-character ticket, "en-US" and a UUID session id, request 2 on connection 1.
        let session = AccountSession { ticket: "T".repeat(3518), session_id: "S".repeat(36), ..Default::default() };
        let up = initialize_req(2, &session, ActivityStatus::Normal);
        assert_eq!(service_push(1, &up).encoded_len(), 3596);
        let dbg = format!("{up:?}");
        assert!(!dbg.contains("TTTT") && !dbg.contains("SSSS"), "{dbg}");
        assert!(dbg.contains("ubi_ticket_len: Some(3518)"));
    }

    #[test]
    fn relationships_and_statuses_make_a_sorted_view() {
        let mut b = FriendsBook::default();
        b.apply(FriendsEvent::Relationships(vec![
            rel("a", "Zed", Relation::Friends, false),
            rel("b", "alpha", Relation::Friends, false),
            rel("c", "Kestrel", Relation::Friends, false),
            rel("d", "Corvid", Relation::PendingReceivedInvite, false),
            rel("e", "Sent", Relation::PendingSentInvite, false),
            Relationship { blacklisted: Some(true), friend: Some(Friend { account_id: Some("x".into()), ..Default::default() }), relation: Some(0) },
            rel("f", "Away", Relation::Friends, false),
        ]));
        assert_eq!(b.counts(), (4, 1, 1, 1));
        b.apply(FriendsEvent::Status(status("c", OnlineStatus::InGame, ActivityStatus::Normal, Some((635, "Rainbow Six Siege")))));
        b.apply(FriendsEvent::Status(status("b", OnlineStatus::Online, ActivityStatus::Normal, None)));
        b.apply(FriendsEvent::Status(status("f", OnlineStatus::Online, ActivityStatus::Away, None)));
        let (friends, requests) = b.view();
        let names: Vec<_> = friends.iter().map(|f| (f.display_name.as_str(), f.presence)).collect();
        assert_eq!(
            names,
            [
                ("alpha", PresenceStatus::Online),
                ("Kestrel", PresenceStatus::Online),
                ("Away", PresenceStatus::Away),
                ("Zed", PresenceStatus::Offline)
            ]
        );
        assert_eq!(friends[1].game, Some(FriendGame { product_id: 635, name: Some("Rainbow Six Siege".into()) }));
        assert_eq!(requests, [FriendRequestInfo { profile_id: "d".into(), display_name: "Corvid".into() }]);

        // Kestrel goes offline: no game; Corvid's request is accepted (a relationship push without a name).
        b.apply(FriendsEvent::Status(status("c", OnlineStatus::Offline, ActivityStatus::Normal, None)));
        b.apply(FriendsEvent::Relationship(Relationship {
            blacklisted: Some(false),
            friend: Some(Friend { account_id: Some("d".into()), ..Default::default() }),
            relation: Some(Relation::Friends as i32),
        }));
        // Zed unfriends us.
        b.apply(FriendsEvent::Relationship(rel("a", "Zed", Relation::NoRelationship, false)));
        let (friends, requests) = b.view();
        assert!(requests.is_empty());
        let names: Vec<_> = friends.iter().map(|f| f.display_name.as_str()).collect();
        assert_eq!(names, ["alpha", "Away", "Corvid", "Kestrel"]);
        assert!(friends.iter().all(|f| f.game.is_none()));
    }

    #[test]
    fn statuses_before_the_list_and_reinitialize_keep_statuses() {
        let mut b = FriendsBook::default();
        b.apply(FriendsEvent::Status(status("a", OnlineStatus::Online, ActivityStatus::Busy, None)));
        b.apply(FriendsEvent::Relationships(vec![rel("a", "Moth", Relation::Friends, false)]));
        assert_eq!(b.view().0[0].presence, PresenceStatus::DoNotDisturb);
        b.apply(FriendsEvent::Relationships(vec![rel("a", "Moth", Relation::Friends, false)]));
        assert_eq!(b.view().0[0].presence, PresenceStatus::DoNotDisturb);
    }

    #[test]
    fn nameless_and_bad_utf8_names() {
        let mut b = FriendsBook::default();
        let bad = Friend { account_id: Some("a".into()), name_on_platform: Some(vec![0x66, 0xff, 0x6f]), ..Default::default() };
        let none = Friend { account_id: Some("b".into()), ..Default::default() };
        b.apply(FriendsEvent::Relationships(vec![
            Relationship { blacklisted: Some(false), friend: Some(bad), relation: Some(3) },
            Relationship { blacklisted: Some(false), friend: Some(none), relation: Some(3) },
        ]));
        let names: Vec<_> = b.view().0.into_iter().map(|f| f.display_name).collect();
        assert_eq!(names, ["f\u{fffd}o", UNKNOWN_NAME]);
    }

    #[test]
    fn presence_maps_both_ways() {
        for p in PresenceStatus::SELF_SETTABLE {
            assert_eq!(presence_of(OnlineStatus::Online, activity_for(p)), if p == PresenceStatus::Invisible { PresenceStatus::Offline } else { p });
        }
        assert_eq!(activity_for(PresenceStatus::Offline), ActivityStatus::Invisible);
        assert_eq!(presence_of(OnlineStatus::Offline, ActivityStatus::Away), PresenceStatus::Offline);
    }

    #[test]
    fn service_frames_split_and_wait_for_the_rest() {
        let mut inbox = vec![0, 0, 0, 2, 0xaa, 0xbb, 0, 0, 0, 3, 0xcc];
        assert_eq!(take_service_frames(&mut inbox).unwrap(), vec![vec![0xaa, 0xbb]]);
        assert_eq!(inbox, [0, 0, 0, 3, 0xcc]);
        inbox.extend([0xdd, 0xee]);
        assert_eq!(take_service_frames(&mut inbox).unwrap(), vec![vec![0xcc, 0xdd, 0xee]]);
        assert!(inbox.is_empty());
        let mut huge = vec![0xff, 0xff, 0xff, 0xff];
        assert!(take_service_frames(&mut huge).is_err());
    }

    #[test]
    fn decodes_a_captured_shape_status_push() {
        // L43's layout: Push {2: PushUpdatedStatus {1: Status {1: Friend {1: id}, 2: 2, 3: Game {1: 635, 3: name},
        // 5: 0, 6: 0, 7: ""}, 2: true}}.
        let mut status_bytes = status("a", OnlineStatus::InGame, ActivityStatus::Normal, Some((635, "Siege"))).encode_to_vec();
        status_bytes.extend([0x28, 0x00]); // voip_status 0, a field we don't declare
        let mut updated = vec![0x0a, status_bytes.len() as u8];
        updated.extend(&status_bytes);
        updated.extend([0x10, 0x01]);
        let mut push = vec![0x12, updated.len() as u8];
        push.extend(&updated);
        let mut down = vec![0x12, push.len() as u8];
        down.extend(&push);
        let d = FriendsDownstream::decode(down.as_slice()).unwrap();
        let ev = push_event(d.push.unwrap()).unwrap();
        let mut b = FriendsBook::default();
        b.apply(FriendsEvent::Relationships(vec![rel("a", "A", Relation::Friends, false)]));
        b.apply(ev);
        assert_eq!(b.view().0[0].game.as_ref().map(|g| g.product_id), Some(635));
    }
}
