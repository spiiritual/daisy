//! Games ↔ overlay social flows on `uplay_ipc`: friend pickers, game invites (both ways) and the multiplayer session a
//! game publishes so friends can join it.
//!
//! Wire types: the subset of `mg.protocol.uplaydll` (`proto_uplaydll/UplayDll.proto`, decoded from the
//! `FileDescriptorProto` embedded in `uplay_r264.dll`; exact, not inferred) these flows use. **None of these exchanges
//! has been captured from a real game yet**: tags and field types are the schema's, behaviour (when a game sends what,
//! what it does with the answer) is our reading of it. See `docs/protocol.md` → "Friend pickers and game invites".
//!
//! - `Req.7 FriendsReq`: `.5 ShowFriendSelectionUIReq {1: requestId, 2?: {1: [allowedAccountIds]}}` →
//!   `Rsp.4 FriendsRsp.7 ShowFriendSelectionUIRsp {1: requestId, 2?: success {1: accountId} | 3?: cancelled {} |
//!   4?: emptyList {}}`; `.8 InviteFriendToGameReq {1: requestId, 2: accountId}` → `FriendsRsp.8 {1: requestId,
//!   2: OperationResult}`; `.9 ShowInviteFriendsToGameUIReq {1: [allowedAccountIds]}` (no answer: we send the invites);
//!   `.14 FriendsGameInviteAcceptReq {1?: inviteId, 2?: isAccepted}` (the game answering an invite we pushed).
//! - Pushes: `FriendsRsp.13 FriendsGameInvitePush {1?: inviteId, 2?: fromAccountId}`, `FriendsRsp.3
//!   FriendsGameInviteAcceptedPush {1: GameSession {1: id, 2: data, 3?: joinability}, 2: accountId}`.
//! - `Req.9 OverlayReq.7 OverlayShowFriendSelectionReq {1: requestId, 2: [userIds]}` → `Rsp.6 OverlayRsp.6
//!   OverlayShowFriendSelectionRsp {1: requestId, 2: OperationResult, 3: [selectedIds]}`.
//! - `Req.24 MultiplayerReq`: `.1 MultiplayerSessionSetReq {1: requestId, 2?: MultiplayerSession}`, `.2
//!   MultiplayerInviteReq {1: requestId, 2: userId}`, `.4 MultiplayerInviteAnswerReq {1: requestId, 2: senderId,
//!   3: isAccepted}` → `Rsp.16 MultiplayerRsp.1/.2/.3 {1: requestId, 2: OperationResult}`; pushes `.4
//!   MultiplayerInviteReceivedPush {1: senderId, 2: session}`, `.5 MultiplayerInviteAcceptedPush {1: senderId,
//!   2: session}`. `MultiplayerSession {1: id, 2: joinability, 3: size, 4: maxSize, 5?: internalData}`.
//! - `Req.5 SetGameSessionReq {1: GameSession}` / `Req.6 ClearGameSessionReq {}`: the session friends join.
//!
//! A connection whose `InitReq` set `subSystemMultiplayer` (`InitReq.9`) gets the `MultiplayerRsp` pushes, any other
//! the `FriendsRsp` ones.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use daisy_ipc::{ActionKind, DaemonEvent, FriendPicker, GameInviteInfo, PickerPurpose, UiCommand};
use prost::Message;

use crate::friends::{self, ActionError, FriendAction};
use crate::handler::AppState;
use crate::proto::{IpcRsp, OverlayRspMsg};

// ───────────────────────────── wire types (`mg.protocol.uplaydll`) ─────────────────────────────

/// `OperationResult`.
pub mod op {
    pub const OK: u32 = 1;
    pub const INVALID_ARGUMENT: u32 = 2;
    pub const CONNECTION_ERROR: u32 = 3;
    pub const NOT_FOUND: u32 = 4;
    pub const UNAVAILABLE: u32 = 8;
    pub const DECLINED: u32 = 9;
    pub const INTERNAL_ERROR: u32 = 10;
}

/// `GameSessionJoinability`: `0` JoinableByFriends, `1` InviteOnly, `2` Closed.
pub const JOINABLE_BY_FRIENDS: i32 = 0;
pub const CLOSED: i32 = 2;

/// `MultiplayerSessionJoinability`: `1` Closed, `2` InviteOnly, `3` FriendsOnly, `4` Open.
pub const MP_CLOSED: i32 = 1;
pub const MP_FRIENDS_ONLY: i32 = 3;

/// `uplaydll.GameSession {1: id, 2: data, 3?: joinability}`.
#[derive(Clone, PartialEq, Message)]
pub struct DllGameSession {
    #[prost(uint64, optional, tag = "1")]
    pub id: Option<u64>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub data: Option<Vec<u8>>,
    #[prost(int32, optional, tag = "3")]
    pub joinability: Option<i32>,
}

/// `Req.5 SetGameSessionReq {1: GameSession}`.
#[derive(Clone, PartialEq, Message)]
pub struct SetGameSessionReq {
    #[prost(message, optional, tag = "1")]
    pub game_session: Option<DllGameSession>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Empty {}

/// `Req.7 FriendsReq` (the parts used).
#[derive(Clone, PartialEq, Message)]
pub struct IpcFriendsReq {
    #[prost(message, optional, tag = "5")]
    pub show_friend_selection: Option<ShowFriendSelectionUiReq>,
    #[prost(message, optional, tag = "8")]
    pub invite_friend_to_game: Option<InviteFriendToGameReq>,
    #[prost(message, optional, tag = "9")]
    pub show_invite_friends_ui: Option<FriendSelectionFilter>,
    #[prost(message, optional, tag = "14")]
    pub game_invite_accept: Option<FriendsGameInviteAcceptReq>,
}

/// `FriendSelectionFilter {1: [allowedAccountIds]}`; also `ShowInviteFriendsToGameUIReq`, which has the same shape.
#[derive(Clone, PartialEq, Message)]
pub struct FriendSelectionFilter {
    #[prost(string, repeated, tag = "1")]
    pub allowed_account_ids: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ShowFriendSelectionUiReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub filter: Option<FriendSelectionFilter>,
}

#[derive(Clone, PartialEq, Message)]
pub struct InviteFriendToGameReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub account_id: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct FriendsGameInviteAcceptReq {
    #[prost(uint32, optional, tag = "1")]
    pub invite_id: Option<u32>,
    #[prost(bool, optional, tag = "2")]
    pub is_accepted: Option<bool>,
}

/// `Rsp.4 FriendsRsp` (the parts used).
#[derive(Clone, PartialEq, Message)]
pub struct IpcFriendsRsp {
    #[prost(message, optional, tag = "3")]
    pub game_invite_accepted: Option<FriendsGameInviteAcceptedPush>,
    #[prost(message, optional, tag = "7")]
    pub show_friend_selection: Option<ShowFriendSelectionUiRsp>,
    #[prost(message, optional, tag = "8")]
    pub invite_friend_to_game: Option<ResultRsp>,
    #[prost(message, optional, tag = "13")]
    pub game_invite: Option<FriendsGameInvitePush>,
}

#[derive(Clone, PartialEq, Message)]
pub struct FriendsGameInviteAcceptedPush {
    #[prost(message, optional, tag = "1")]
    pub game_session: Option<DllGameSession>,
    #[prost(string, optional, tag = "2")]
    pub account_id: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ShowFriendSelectionUiRsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub success: Option<SelectionSuccess>,
    #[prost(message, optional, tag = "3")]
    pub cancelled: Option<Empty>,
    #[prost(message, optional, tag = "4")]
    pub empty_list: Option<Empty>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SelectionSuccess {
    #[prost(string, optional, tag = "1")]
    pub account_id: Option<String>,
}

/// Every `{1: requestId, 2: OperationResult}` answer.
#[derive(Clone, PartialEq, Message)]
pub struct ResultRsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub result: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct FriendsGameInvitePush {
    #[prost(uint32, optional, tag = "1")]
    pub invite_id: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub from_account_id: Option<String>,
}

/// `OverlayReq.7 OverlayShowFriendSelectionReq {1: requestId, 2: [userIds]}`.
#[derive(Clone, PartialEq, Message)]
pub struct OverlayShowFriendSelectionReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(string, repeated, tag = "2")]
    pub user_ids: Vec<String>,
}

/// `OverlayRsp.6 OverlayShowFriendSelectionRsp {1: requestId, 2: result, 3: [selectedIds]}`.
#[derive(Clone, PartialEq, Message)]
pub struct OverlayShowFriendSelectionRsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub result: Option<u32>,
    #[prost(string, repeated, tag = "3")]
    pub selected_ids: Vec<String>,
}

/// `MultiplayerSession {1: id, 2: joinability, 3: size, 4: maxSize, 5?: internalData}`.
#[derive(Clone, PartialEq, Message)]
pub struct MultiplayerSession {
    #[prost(string, optional, tag = "1")]
    pub id: Option<String>,
    #[prost(int32, optional, tag = "2")]
    pub joinability: Option<i32>,
    #[prost(uint32, optional, tag = "3")]
    pub size: Option<u32>,
    #[prost(uint32, optional, tag = "4")]
    pub max_size: Option<u32>,
    #[prost(bytes = "vec", optional, tag = "5")]
    pub internal_data: Option<Vec<u8>>,
}

/// `Req.24 MultiplayerReq` (the parts used).
#[derive(Clone, PartialEq, Message)]
pub struct MultiplayerReq {
    #[prost(message, optional, tag = "1")]
    pub session_set: Option<MultiplayerSessionSetReq>,
    #[prost(message, optional, tag = "2")]
    pub invite: Option<MultiplayerInviteReq>,
    #[prost(message, optional, tag = "4")]
    pub invite_answer: Option<MultiplayerInviteAnswerReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MultiplayerSessionSetReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub session: Option<MultiplayerSession>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MultiplayerInviteReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub user_id: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MultiplayerInviteAnswerReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub sender_id: Option<String>,
    #[prost(bool, optional, tag = "3")]
    pub is_accepted: Option<bool>,
}

/// `Rsp.16 MultiplayerRsp` (the parts used).
#[derive(Clone, PartialEq, Message)]
pub struct MultiplayerRsp {
    #[prost(message, optional, tag = "1")]
    pub session_set: Option<ResultRsp>,
    #[prost(message, optional, tag = "2")]
    pub invite: Option<ResultRsp>,
    #[prost(message, optional, tag = "3")]
    pub invite_answer: Option<ResultRsp>,
    #[prost(message, optional, tag = "4")]
    pub invite_received: Option<MultiplayerInvitePush>,
    #[prost(message, optional, tag = "5")]
    pub invite_accepted: Option<MultiplayerInvitePush>,
}

/// `MultiplayerInviteReceivedPush` / `MultiplayerInviteAcceptedPush`: `{1: senderId, 2: session}`.
#[derive(Clone, PartialEq, Message)]
pub struct MultiplayerInvitePush {
    #[prost(string, optional, tag = "1")]
    pub sender_id: Option<String>,
    #[prost(message, optional, tag = "2")]
    pub session: Option<MultiplayerSession>,
}

fn result(request_id: Option<u32>, result: u32) -> Option<ResultRsp> {
    Some(ResultRsp { request_id: Some(request_id.unwrap_or(0)), result: Some(result) })
}

impl IpcRsp {
    pub fn friends(r: IpcFriendsRsp) -> Self {
        Self { friends: Some(r), ..Default::default() }
    }

    pub fn multiplayer(r: MultiplayerRsp) -> Self {
        Self { multiplayer: Some(r), ..Default::default() }
    }

    /// `ShowFriendSelectionUIRsp`: the first pick, else cancelled.
    pub fn friend_selection(request_id: Option<u32>, picked: Option<String>, empty_list: bool) -> Self {
        let mut r = ShowFriendSelectionUiRsp { request_id: Some(request_id.unwrap_or(0)), success: None, cancelled: None, empty_list: None };
        match picked {
            Some(id) => r.success = Some(SelectionSuccess { account_id: Some(id) }),
            None if empty_list => r.empty_list = Some(Empty {}),
            None => r.cancelled = Some(Empty {}),
        }
        Self::friends(IpcFriendsRsp { show_friend_selection: Some(r), ..Default::default() })
    }

    /// `OverlayShowFriendSelectionRsp` (result ok; a cancel is an empty selection).
    pub fn overlay_friend_selection(request_id: Option<u32>, selected: Vec<String>) -> Self {
        Self {
            overlay_v2: Some(OverlayRspMsg {
                friend_selection: Some(OverlayShowFriendSelectionRsp {
                    request_id: Some(request_id.unwrap_or(0)),
                    result: Some(op::OK),
                    selected_ids: selected,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

// ───────────────────────────── session conversions ─────────────────────────────

/// What a game published with `SetGameSessionReq`, as `friends_service` carries it.
pub fn from_dll_session(s: &DllGameSession) -> friends::GameSession {
    friends::GameSession {
        game_session_id: s.id,
        game_session_data: Some(s.data.clone().unwrap_or_default()),
        joinable: Some(s.joinability.unwrap_or(JOINABLE_BY_FRIENDS) != CLOSED),
        ..Default::default()
    }
}

/// What a game published with `MultiplayerSessionSetReq`, as `friends_service` carries it.
pub fn from_mp_session(s: &MultiplayerSession) -> friends::GameSession {
    friends::GameSession {
        game_session_id: None,
        game_session_id_v2: s.id.clone(),
        game_session_data: Some(s.internal_data.clone().unwrap_or_default()),
        joinable: Some(s.joinability.unwrap_or(MP_CLOSED) != MP_CLOSED),
        size: s.size,
        max_size: s.max_size,
    }
}

/// An invite's session, for `FriendsGameInviteAcceptedPush` (`id` and `data` are required: `0` / empty if unknown).
pub fn to_dll_session(s: Option<&friends::GameSession>) -> DllGameSession {
    DllGameSession {
        id: Some(s.and_then(|s| s.game_session_id).unwrap_or(0)),
        data: Some(s.and_then(|s| s.game_session_data.clone()).unwrap_or_default()),
        joinability: Some(if s.is_none_or(|s| s.joinable != Some(false)) { JOINABLE_BY_FRIENDS } else { CLOSED }),
    }
}

/// An invite's session, for the `Multiplayer*Push`es.
pub fn to_mp_session(s: Option<&friends::GameSession>) -> MultiplayerSession {
    MultiplayerSession {
        id: Some(s.and_then(|s| s.game_session_id_v2.clone().or_else(|| s.game_session_id.map(|i| i.to_string()))).unwrap_or_default()),
        joinability: Some(if s.is_none_or(|s| s.joinable != Some(false)) { MP_FRIENDS_ONLY } else { MP_CLOSED }),
        size: Some(s.and_then(|s| s.size).unwrap_or(0)),
        max_size: Some(s.and_then(|s| s.max_size).unwrap_or(0)),
        internal_data: s.and_then(|s| s.game_session_data.clone()),
    }
}

/// The session inside a `friends_service` [`friends::Game`], if it carries one that decodes.
pub fn game_session_of(g: &friends::Game) -> Option<friends::GameSession> {
    friends::GameSession::decode(g.game_session.as_deref()?).ok()
}

/// `OperationResult` for an action error.
pub fn op_result(e: &ActionError) -> u32 {
    match e {
        ActionError::NotConnected => op::UNAVAILABLE,
        ActionError::ConnectionLost | ActionError::TimedOut => op::CONNECTION_ERROR,
        ActionError::Rejected => op::INTERNAL_ERROR,
    }
}

// ───────────────────────────── state ─────────────────────────────

/// The most friends an invite picker allows at once.
pub const MAX_INVITE_PICKS: u32 = 8;
/// A picker requested while no overlay is connected is cancelled if none connects within this long, so the game
/// isn't left waiting on a UI that will never come.
pub const PICKER_NO_UI_GRACE: Duration = Duration::from_secs(15);

/// How a picker's answer gets back to its game.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerReply {
    /// `ShowFriendSelectionUIRsp` (one pick).
    FriendSelection { request_id: Option<u32> },
    /// `OverlayShowFriendSelectionRsp` (any number of picks).
    OverlaySelection { request_id: Option<u32> },
    /// `ShowInviteFriendsToGameUIReq`: no answer; we invite the picks.
    InviteToGame,
}

#[derive(Clone, Debug)]
pub struct PendingPicker {
    pub info: FriendPicker,
    /// The `uplay_ipc` connection waiting on it.
    pub conn: u64,
    pub reply: PickerReply,
}

#[derive(Clone, Debug)]
pub struct ReceivedInvite {
    pub info: GameInviteInfo,
    pub game: friends::Game,
}

#[derive(Default)]
struct Inner {
    next_picker: u32,
    pickers: BTreeMap<u32, PendingPicker>,
    next_invite: u32,
    invites: BTreeMap<u32, ReceivedInvite>,
    game_session: Option<friends::GameSession>,
    /// The `uplay_ipc` connection that published `game_session`; it goes with that connection.
    session_conn: Option<u64>,
}

/// Pickers games are waiting on, invites we received, and the session the game published.
#[derive(Default)]
pub struct SocialState {
    inner: Mutex<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SocialState {
    pub fn pickers(&self) -> Vec<FriendPicker> {
        lock(&self.inner).pickers.values().map(|p| p.info.clone()).collect()
    }

    pub fn invites(&self) -> Vec<GameInviteInfo> {
        lock(&self.inner).invites.values().map(|i| i.info.clone()).collect()
    }

    pub fn picker(&self, id: u32) -> Option<PendingPicker> {
        lock(&self.inner).pickers.get(&id).cloned()
    }

    fn add_picker(&self, mut info: FriendPicker, conn: u64, reply: PickerReply) -> FriendPicker {
        let mut s = lock(&self.inner);
        s.next_picker += 1;
        info.picker_id = s.next_picker;
        s.pickers.insert(info.picker_id, PendingPicker { info: info.clone(), conn, reply });
        info
    }

    fn take_picker(&self, id: u32) -> Option<PendingPicker> {
        lock(&self.inner).pickers.remove(&id)
    }

    fn take_pickers_of(&self, conn: u64) -> Vec<PendingPicker> {
        let mut s = lock(&self.inner);
        let ids: Vec<u32> = s.pickers.iter().filter(|(_, p)| p.conn == conn).map(|(id, _)| *id).collect();
        ids.into_iter().filter_map(|id| s.pickers.remove(&id)).collect()
    }

    fn take_all_pickers(&self) -> Vec<PendingPicker> {
        std::mem::take(&mut lock(&self.inner).pickers).into_values().collect()
    }

    /// Register an invite; an older one from the same sender is replaced (returned, to be closed).
    fn add_invite(&self, mut info: GameInviteInfo, game: friends::Game) -> (GameInviteInfo, Option<u32>) {
        let mut s = lock(&self.inner);
        let old = s.invites.iter().find(|(_, i)| i.info.from_profile_id == info.from_profile_id).map(|(id, _)| *id);
        if let Some(id) = old {
            s.invites.remove(&id);
        }
        s.next_invite += 1;
        info.invite_id = s.next_invite;
        s.invites.insert(info.invite_id, ReceivedInvite { info: info.clone(), game });
        (info, old)
    }

    fn invite(&self, id: u32) -> Option<ReceivedInvite> {
        lock(&self.inner).invites.get(&id).cloned()
    }

    fn take_invite(&self, id: u32) -> Option<ReceivedInvite> {
        lock(&self.inner).invites.remove(&id)
    }

    /// Put back an invite taken by [`Self::take_invite`], under the same id.
    fn restore_invite(&self, id: u32, inv: ReceivedInvite) -> GameInviteInfo {
        let info = inv.info.clone();
        lock(&self.inner).invites.insert(id, inv);
        info
    }

    /// Forget every invite (they belonged to a friends session that ended); their ids, to be closed.
    fn take_all_invites(&self) -> Vec<u32> {
        std::mem::take(&mut lock(&self.inner).invites).into_keys().collect()
    }

    fn invite_from(&self, sender: &str) -> Option<u32> {
        lock(&self.inner).invites.iter().find(|(_, i)| i.info.from_profile_id == sender).map(|(id, _)| *id)
    }

    /// The session friends we invite will join (`None`: the game published none, or cleared it).
    pub fn game_session(&self) -> Option<friends::GameSession> {
        lock(&self.inner).game_session.clone()
    }

    /// The session `conn` (the `uplay_ipc` connection that published it) set; `None` clears it.
    pub fn set_game_session(&self, conn: u64, s: Option<friends::GameSession>) {
        let mut inner = lock(&self.inner);
        inner.game_session = s;
        inner.session_conn = inner.game_session.as_ref().map(|_| conn);
    }

    /// `conn` closed: forget the session it published, if the current one is its. Whether one was cleared.
    fn clear_session_of(&self, conn: u64) -> bool {
        let mut inner = lock(&self.inner);
        if inner.session_conn != Some(conn) {
            return false;
        }
        inner.session_conn = None;
        inner.game_session.take().is_some()
    }
}

// ───────────────────────────── flows ─────────────────────────────

/// Friends that may be picked: all of them, or those in `allowed` when it isn't empty.
fn eligible(state: &AppState, allowed: &[String]) -> usize {
    state.friends().friends().iter().filter(|f| allowed.is_empty() || allowed.contains(&f.profile_id)).count()
}

/// A game asked for a picker: register it, tell the overlay (opening the in-game one too) and make sure the game isn't
/// left waiting forever if no overlay ever answers.
fn open_picker(state: &Arc<AppState>, conn: u64, allowed: Vec<String>, max_picks: u32, purpose: PickerPurpose, reply: PickerReply) {
    let info = FriendPicker {
        picker_id: 0,
        game_pid: state.ipc_conn_pid(conn),
        product_id: state.product_id(),
        allowed,
        max_picks: max_picks.max(1),
        purpose,
    };
    let picker = state.social().add_picker(info, conn, reply);
    let id = picker.picker_id;
    tracing::info!(picker_id = id, ?purpose, max_picks = picker.max_picks, allowed = picker.allowed.len(), ui_clients = state.control_clients(), "friend picker requested");
    state.overlays().request_open(picker.game_pid);
    state.emit(DaemonEvent::FriendPickerRequested { picker });
    let st = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(PICKER_NO_UI_GRACE).await;
        if st.control_clients() == 0 && st.social().picker(id).is_some() {
            tracing::warn!(picker_id = id, "no overlay answered the friend picker; cancelling it");
            st.cancel_picker(id);
        }
    });
}

impl AppState {
    /// `uplay_ipc` `Req.7 FriendsReq`.
    pub(crate) fn handle_ipc_friends(self: &Arc<Self>, conn: u64, req: IpcFriendsReq) {
        if let Some(r) = req.show_friend_selection {
            let allowed = r.filter.map(|f| f.allowed_account_ids).unwrap_or_default();
            if eligible(self, &allowed) == 0 {
                tracing::info!(request_id = ?r.request_id, "ShowFriendSelectionUIReq: no friend to pick; emptyList");
                self.push_to(conn, IpcRsp::friend_selection(r.request_id, None, true));
                return;
            }
            open_picker(self, conn, allowed, 1, PickerPurpose::Select, PickerReply::FriendSelection { request_id: r.request_id });
        } else if let Some(r) = req.invite_friend_to_game {
            let st = self.clone();
            tokio::spawn(async move {
                let to = r.account_id.unwrap_or_default();
                let code = match st.invite_to_game(&to).await {
                    Ok(()) => op::OK,
                    Err(e) => op_result(&e),
                };
                tracing::info!(request_id = ?r.request_id, result = code, "InviteFriendToGameRsp");
                let rsp = IpcFriendsRsp { invite_friend_to_game: result(r.request_id, code), ..Default::default() };
                st.push_to(conn, IpcRsp::friends(rsp));
            });
        } else if let Some(r) = req.show_invite_friends_ui {
            if eligible(self, &r.allowed_account_ids) == 0 {
                tracing::info!("ShowInviteFriendsToGameUIReq: no friend to invite; ignored");
                return;
            }
            open_picker(self, conn, r.allowed_account_ids, MAX_INVITE_PICKS, PickerPurpose::Invite, PickerReply::InviteToGame);
        } else if let Some(r) = req.game_invite_accept {
            let Some(id) = r.invite_id else { return };
            let st = self.clone();
            let accept = r.is_accepted.unwrap_or(false);
            tokio::spawn(async move {
                if let Err(e) = st.respond_game_invite(id, accept).await {
                    tracing::warn!(invite_id = id, accept, error = %e, "the game's invite answer failed");
                }
            });
        } else {
            tracing::warn!("uplay_ipc FriendsReq we don't handle; ignored");
        }
    }

    /// `uplay_ipc` `Req.9 OverlayReq.7 OverlayShowFriendSelectionReq`.
    pub(crate) fn handle_overlay_friend_selection(self: &Arc<Self>, conn: u64, req: OverlayShowFriendSelectionReq) {
        if eligible(self, &req.user_ids) == 0 {
            tracing::info!(request_id = ?req.request_id, "OverlayShowFriendSelectionReq: no friend to pick; empty answer");
            self.push_to(conn, IpcRsp::overlay_friend_selection(req.request_id, Vec::new()));
            return;
        }
        let max = if req.user_ids.is_empty() { MAX_INVITE_PICKS } else { req.user_ids.len() as u32 };
        open_picker(self, conn, req.user_ids, max, PickerPurpose::Select, PickerReply::OverlaySelection { request_id: req.request_id });
    }

    /// `uplay_ipc` `Req.24 MultiplayerReq`.
    pub(crate) fn handle_ipc_multiplayer(self: &Arc<Self>, conn: u64, req: MultiplayerReq) {
        if let Some(r) = req.session_set {
            self.social().set_game_session(conn, r.session.as_ref().map(from_mp_session));
            tracing::info!(request_id = ?r.request_id, has_session = r.session.is_some(), "MultiplayerSessionSetReq");
            self.push_to(conn, IpcRsp::multiplayer(MultiplayerRsp { session_set: result(r.request_id, op::OK), ..Default::default() }));
        } else if let Some(r) = req.invite {
            let st = self.clone();
            tokio::spawn(async move {
                let code = match st.invite_to_game(r.user_id.as_deref().unwrap_or_default()).await {
                    Ok(()) => op::OK,
                    Err(e) => op_result(&e),
                };
                st.push_to(conn, IpcRsp::multiplayer(MultiplayerRsp { invite: result(r.request_id, code), ..Default::default() }));
            });
        } else if let Some(r) = req.invite_answer {
            let st = self.clone();
            tokio::spawn(async move {
                let code = match st.social().invite_from(r.sender_id.as_deref().unwrap_or_default()) {
                    None => op::NOT_FOUND,
                    Some(id) => match st.respond_game_invite(id, r.is_accepted.unwrap_or(false)).await {
                        Ok(_) => op::OK,
                        Err(_) => op::INTERNAL_ERROR,
                    },
                };
                st.push_to(conn, IpcRsp::multiplayer(MultiplayerRsp { invite_answer: result(r.request_id, code), ..Default::default() }));
            });
        } else {
            tracing::warn!("uplay_ipc MultiplayerReq we don't handle; ignored");
        }
    }

    /// Invite `profile_id` to this game (`JoinGameInvitationReq`), with the session the game published, if any.
    pub async fn invite_to_game(&self, profile_id: &str) -> Result<(), ActionError> {
        let session = self.social().game_session();
        let game = friends::invite_game(self.product_id(), None, session.as_ref());
        self.friends().perform(FriendAction::InviteToGame { profile_id: profile_id.to_owned(), game }).await
    }

    /// A friend invited us (`friends_service` `PushJoinGameInvitation`): tell the overlay, and the game if the invite is
    /// for it.
    pub fn receive_game_invite(&self, from: String, from_name: String, game: friends::Game) {
        let product_id = game.uplay_id.unwrap_or(0);
        let product_name = game.product_name.as_deref().map(|n| String::from_utf8_lossy(n).trim().to_owned()).filter(|n| !n.is_empty());
        let info = GameInviteInfo { invite_id: 0, from_profile_id: from.clone(), from_name, product_id, product_name };
        let session = game_session_of(&game);
        let (info, replaced) = self.social().add_invite(info, game);
        tracing::info!(invite_id = info.invite_id, product_id, has_session = session.is_some(), "game invite received");
        if let Some(old) = replaced {
            self.emit(DaemonEvent::GameInviteClosed { invite_id: old });
        }
        if product_id == self.product_id() {
            let id = info.invite_id;
            self.push_ready(|multiplayer| {
                if multiplayer {
                    IpcRsp::multiplayer(MultiplayerRsp {
                        invite_received: Some(MultiplayerInvitePush { sender_id: Some(from.clone()), session: Some(to_mp_session(session.as_ref())) }),
                        ..Default::default()
                    })
                } else {
                    IpcRsp::friends(IpcFriendsRsp {
                        game_invite: Some(FriendsGameInvitePush { invite_id: Some(id), from_account_id: Some(from.clone()) }),
                        ..Default::default()
                    })
                }
            });
        }
        self.emit(DaemonEvent::GameInviteReceived { invite: info });
    }

    /// Accept (hand the session to the game) or decline (tell Ubisoft) invite `id`. The `Ok` text is for people.
    ///
    /// An accept is checked first (the invite is for the game running, and a game is connected to take it): one that
    /// can't go through leaves the invite open, to be accepted once the game runs, or declined. A decline always closes
    /// it, even if telling Ubisoft fails.
    pub async fn respond_game_invite(&self, id: u32, accept: bool) -> Result<String, String> {
        let Some(inv) = self.social().invite(id) else { return Err("That invite is no longer open".into()) };
        let who = inv.info.from_name.clone();
        let from = inv.info.from_profile_id.clone();
        if accept {
            if inv.info.product_id != self.product_id() {
                let game = inv.info.product_name.clone().unwrap_or_else(|| format!("product {}", inv.info.product_id));
                return Err(format!("{who} invited you to {game}, which isn't the game running"));
            }
            if self.ready_game_conns() == 0 {
                return Err(format!("No game is connected to join {who}"));
            }
        }
        let Some(inv) = self.social().take_invite(id) else { return Err("That invite is no longer open".into()) };
        self.emit(DaemonEvent::GameInviteClosed { invite_id: id });
        if !accept {
            tracing::info!(invite_id = id, "declining a game invite");
            return match self.friends().perform(FriendAction::DeclineGameInvite { profile_id: from }).await {
                Ok(()) => Ok(format!("Declined {who}’s invite")),
                Err(e) => Err(format!("Couldn't decline {who}’s invite: {e}")),
            };
        }
        let session = game_session_of(&inv.game);
        let sent = self.push_ready(|multiplayer| {
            if multiplayer {
                IpcRsp::multiplayer(MultiplayerRsp {
                    invite_accepted: Some(MultiplayerInvitePush { sender_id: Some(from.clone()), session: Some(to_mp_session(session.as_ref())) }),
                    ..Default::default()
                })
            } else {
                IpcRsp::friends(IpcFriendsRsp {
                    game_invite_accepted: Some(FriendsGameInviteAcceptedPush {
                        game_session: Some(to_dll_session(session.as_ref())),
                        account_id: Some(from.clone()),
                    }),
                    ..Default::default()
                })
            }
        });
        tracing::info!(invite_id = id, connections = sent, has_session = session.is_some(), "game invite accepted; handed to the game");
        if sent == 0 {
            // The game went away between the check and the push: the invite is still good.
            let info = self.social().restore_invite(id, inv);
            self.emit(DaemonEvent::GameInviteReceived { invite: info });
            return Err(format!("No game is connected to join {who}"));
        }
        Ok(format!("Joining {who}"))
    }

    /// Answer picker `id` with `selected` (empty: cancel). Validated first: friends only, within `allowed` and
    /// `max_picks`. The `Ok` text is for people.
    pub async fn submit_picker(&self, id: u32, selected: Vec<String>) -> Result<String, String> {
        let Some(p) = self.social().picker(id) else { return Err("The game is no longer waiting for that pick".into()) };
        if selected.len() > p.info.max_picks as usize {
            return Err(format!("Pick at most {}", p.info.max_picks));
        }
        if let Some(bad) = selected.iter().find(|s| !self.friends().is_friend(s) || (!p.info.allowed.is_empty() && !p.info.allowed.contains(s))) {
            let name = self.friends().name_of(bad).unwrap_or_else(|| "That player".into());
            return Err(format!("{name} can't be picked here"));
        }
        // Taken only now: a refused submission leaves the picker open for another try.
        let Some(p) = self.social().take_picker(id) else { return Err("The game is no longer waiting for that pick".into()) };
        self.emit(DaemonEvent::FriendPickerClosed { picker_id: id });
        let n = selected.len();
        tracing::info!(picker_id = id, picked = n, "friend picker answered");
        match p.reply {
            PickerReply::FriendSelection { request_id } => {
                self.push_to(p.conn, IpcRsp::friend_selection(request_id, selected.into_iter().next(), false));
                Ok(if n == 0 { "Cancelled".into() } else { "Sent to the game".into() })
            }
            PickerReply::OverlaySelection { request_id } => {
                self.push_to(p.conn, IpcRsp::overlay_friend_selection(request_id, selected));
                Ok(if n == 0 { "Cancelled".into() } else { "Sent to the game".into() })
            }
            PickerReply::InviteToGame => {
                if n == 0 {
                    return Ok("Cancelled".into());
                }
                let mut failed = Vec::new();
                for who in &selected {
                    if let Err(e) = self.invite_to_game(who).await {
                        failed.push((self.friends().name_of(who).unwrap_or_else(|| who.clone()), e));
                    }
                }
                match failed.as_slice() {
                    [] if n == 1 => Ok(format!("Invited {}", self.friends().name_of(&selected[0]).unwrap_or_else(|| "1 friend".into()))),
                    [] => Ok(format!("Invited {n} friends")),
                    [(who, e)] if n == 1 => Err(format!("Couldn't invite {who}: {e}")),
                    f => Err(format!("{} of {n} invites failed: {}", f.len(), f[0].1)),
                }
            }
        }
    }

    /// Tell the game its picker was cancelled and close it in the overlay.
    pub fn cancel_picker(&self, id: u32) {
        if let Some(p) = self.social().take_picker(id) {
            self.answer_cancelled(&p);
        }
    }

    /// Cancel every picker (the last overlay client left).
    pub(crate) fn cancel_all_pickers(&self) {
        for p in self.social().take_all_pickers() {
            self.answer_cancelled(&p);
        }
    }

    /// A game connection closed: its pickers are gone (nothing to answer).
    /// `uplay_ipc` connection `conn` closed: close the pickers it waited on and forget the session it published.
    pub(crate) fn drop_social_of(&self, conn: u64) {
        for p in self.social().take_pickers_of(conn) {
            tracing::info!(picker_id = p.info.picker_id, "the game waiting on a friend picker went away");
            self.emit(DaemonEvent::FriendPickerClosed { picker_id: p.info.picker_id });
        }
        if self.social().clear_session_of(conn) {
            tracing::info!("the game that published a session went away; session cleared");
        }
    }

    /// The friends connection started over (a new account session): invites received on the old one are void.
    pub(crate) fn drop_all_invites(&self) {
        let ids = self.social().take_all_invites();
        if !ids.is_empty() {
            tracing::info!(count = ids.len(), "friends session ended; closing its game invites");
        }
        for id in ids {
            self.emit(DaemonEvent::GameInviteClosed { invite_id: id });
        }
    }

    fn answer_cancelled(&self, p: &PendingPicker) {
        match &p.reply {
            PickerReply::FriendSelection { request_id } => self.push_to(p.conn, IpcRsp::friend_selection(*request_id, None, false)),
            PickerReply::OverlaySelection { request_id } => self.push_to(p.conn, IpcRsp::overlay_friend_selection(*request_id, Vec::new())),
            PickerReply::InviteToGame => {}
        }
        self.emit(DaemonEvent::FriendPickerClosed { picker_id: p.info.picker_id });
    }

    /// Send "Add friend" for `name`: look the player up, then `RequestFriendshipsReq`. The `Ok` text is for people.
    pub async fn add_friend(&self, name: &str) -> Result<String, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Type a Ubisoft name".into());
        }
        let Some(session) = self.session() else { return Err("Not signed in to Ubisoft".into()) };
        let Some(profiles) = self.profiles() else { return Err("Can't look players up right now".into()) };
        let found = match profiles.find_by_name(&session, name).await {
            Ok(Some(p)) => p,
            Ok(None) => return Err(format!("No Ubisoft player named {name}")),
            Err(e) => {
                tracing::warn!(error = %e, "profile lookup failed");
                return Err(format!("Couldn't look up {name}"));
            }
        };
        let shown = if found.name_on_platform.is_empty() { name.to_owned() } else { found.name_on_platform.clone() };
        if found.profile_id == session.profile_id {
            return Err("That's you".into());
        }
        if self.friends().is_friend(&found.profile_id) {
            return Err(format!("{shown} is already your friend"));
        }
        match self.friends().perform(FriendAction::Request { profile_id: found.profile_id }).await {
            Ok(()) => Ok(format!("Friend request sent to {shown}")),
            Err(e) => Err(format!("Couldn't send {shown} a request: {e}")),
        }
    }

    /// Carry out an action command from the control pipe; its [`DaemonEvent::ActionResult`].
    pub async fn run_action(&self, cmd: UiCommand) -> DaemonEvent {
        let (Some(action_id), Some(action)) = (cmd.action_id(), cmd.action_kind()) else {
            return DaemonEvent::ActionResult { action_id: 0, action: ActionKind::AddFriend, ok: false, message: "Not an action".into() };
        };
        let name = |id: &str| self.friends().name_of(id).unwrap_or_else(|| friends::UNKNOWN_NAME.into());
        let r: Result<String, String> = match cmd {
            UiCommand::AcceptFriendRequest { profile_id, .. } => {
                let who = name(&profile_id);
                self.friends()
                    .perform(FriendAction::Accept { profile_id })
                    .await
                    .map(|()| format!("You and {who} are now friends"))
                    .map_err(|e| format!("Couldn't accept {who}: {e}"))
            }
            UiCommand::DeclineFriendRequest { profile_id, .. } => {
                let who = name(&profile_id);
                self.friends()
                    .perform(FriendAction::Decline { profile_id })
                    .await
                    .map(|()| format!("Declined {who}’s request"))
                    .map_err(|e| format!("Couldn't decline {who}: {e}"))
            }
            UiCommand::AddFriend { name, .. } => self.add_friend(&name).await,
            UiCommand::SendGameInvite { profile_id, .. } => {
                let who = name(&profile_id);
                if !self.friends().is_friend(&profile_id) {
                    Err(format!("{who} isn't in your friends list"))
                } else {
                    self.invite_to_game(&profile_id).await.map(|()| format!("Invited {who}")).map_err(|e| format!("Couldn't invite {who}: {e}"))
                }
            }
            UiCommand::RespondGameInvite { invite_id, accept, .. } => self.respond_game_invite(invite_id, accept).await,
            UiCommand::SubmitFriendPicker { picker_id, selected, .. } => self.submit_picker(picker_id, selected).await,
            _ => Err("Not an action".into()),
        };
        let (ok, message) = match r {
            Ok(m) => (true, m),
            Err(m) => (false, m),
        };
        tracing::info!(action_id, ?action, ok, "control action finished");
        DaemonEvent::ActionResult { action_id, action, ok, message }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friend_selection_answers_have_the_schema_layout() {
        // Rsp {4: FriendsRsp {7: {1: 5, 2: {1: "a"}}}}
        let ok = IpcRsp::friend_selection(Some(5), Some("a".into()), false).encode_to_vec();
        assert_eq!(ok, [0x22, 0x09, 0x3a, 0x07, 0x08, 0x05, 0x12, 0x03, 0x0a, 0x01, b'a']);
        // Cancelled: {1: 5, 3: {}}; empty list: {1: 5, 4: {}}.
        assert_eq!(IpcRsp::friend_selection(Some(5), None, false).encode_to_vec(), [0x22, 0x06, 0x3a, 0x04, 0x08, 0x05, 0x1a, 0x00]);
        assert_eq!(IpcRsp::friend_selection(Some(5), None, true).encode_to_vec(), [0x22, 0x06, 0x3a, 0x04, 0x08, 0x05, 0x22, 0x00]);
        // Rsp {6: OverlayRsp {6: {1: 2, 2: 1, 3: "x"}}}
        assert_eq!(
            IpcRsp::overlay_friend_selection(Some(2), vec!["x".into()]).encode_to_vec(),
            [0x32, 0x09, 0x32, 0x07, 0x08, 0x02, 0x10, 0x01, 0x1a, 0x01, b'x']
        );
    }

    #[test]
    fn requests_decode_from_schema_bytes() {
        // Req {7: FriendsReq {5: {1: 9, 2: {1: "p1"}}}}
        let raw = [&[0x3a, 0x0a, 0x2a, 0x08, 0x08, 0x09, 0x12, 0x04, 0x0a, 0x02][..], b"p1"].concat();
        let req = crate::proto::IpcReq::decode(raw.as_slice()).unwrap();
        let sel = req.friends.unwrap().show_friend_selection.unwrap();
        assert_eq!(sel.request_id, Some(9));
        assert_eq!(sel.filter.unwrap().allowed_account_ids, ["p1"]);
        // Req {24: MultiplayerReq {2: {1: 3, 2: "u"}}}
        let raw = [0xc2, 0x01, 0x07, 0x12, 0x05, 0x08, 0x03, 0x12, 0x01, b'u'];
        let mp = crate::proto::IpcReq::decode(&raw[..]).unwrap().multiplayer.unwrap().invite.unwrap();
        assert_eq!((mp.request_id, mp.user_id.as_deref()), (Some(3), Some("u")));
    }

    #[test]
    fn sessions_convert_both_ways() {
        let dll = DllGameSession { id: Some(42), data: Some(b"lobby".to_vec()), joinability: Some(JOINABLE_BY_FRIENDS) };
        let f = from_dll_session(&dll);
        assert_eq!((f.game_session_id, f.joinable), (Some(42), Some(true)));
        assert_eq!(to_dll_session(Some(&f)), dll);
        // Through friends_service's Game (bytes) and back.
        let g = friends::invite_game(3352, Some("UNO"), Some(&f));
        assert_eq!(game_session_of(&g), Some(f.clone()));
        let mp = to_mp_session(Some(&f));
        assert_eq!((mp.id.as_deref(), mp.joinability, mp.internal_data.as_deref()), (Some("42"), Some(MP_FRIENDS_ONLY), Some(&b"lobby"[..])));
        let closed = from_mp_session(&MultiplayerSession { joinability: Some(MP_CLOSED), ..Default::default() });
        assert_eq!(closed.joinable, Some(false));
        // No session at all: required fields still present.
        assert_eq!(to_dll_session(None), DllGameSession { id: Some(0), data: Some(vec![]), joinability: Some(JOINABLE_BY_FRIENDS) });
    }
}
