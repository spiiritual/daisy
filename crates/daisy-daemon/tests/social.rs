//! Friend and invite actions end to end: the overlay's control pipe ↔ AppState ↔ a fake `friends_service` and
//! UbiServices profile lookup, and the game's side on `uplay_ipc` (friend pickers, game invites). No network.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::dmx::DmxError;
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::friends::{
    self, ActionError, ActivityStatus, Friend, FriendAction, FriendsCommand, FriendsEvent, FriendsProvider, Game,
    GameSession, JoinGameInvite, Relation, Relationship,
};
use daisy_daemon::handler::{handle_control, handle_ipc, AppState, StubAvatarProvider};
use daisy_daemon::profiles::{ProfileLookup, ProfileMatch};
use daisy_daemon::proto::{InitReq, IpcReq, IpcRsp};
use daisy_daemon::social::{DllGameSession, FriendSelectionFilter, IpcFriendsReq, SetGameSessionReq, ShowFriendSelectionUiReq};
use daisy_ipc::{DaemonEvent, PickerPurpose, UiCommand};
use prost::Message;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const UNO: u32 = 3352;

struct NoAuth;

#[async_trait]
impl AuthProvider for NoAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

fn rel(id: &str, name: &str, relation: Relation) -> Relationship {
    let friend = Friend { account_id: Some(id.into()), name_on_platform: Some(name.as_bytes().to_vec()), ..Default::default() };
    Relationship { blacklisted: Some(false), friend: Some(friend), relation: Some(relation as i32) }
}

/// A `friends_service` that answers every action ok, except those naming `"refuses"` (rejected) or `"silent"` (never
/// answered), and lets the test push events.
#[derive(Default)]
struct FakeFriends {
    actions: Mutex<Vec<FriendAction>>,
    events: Mutex<Option<mpsc::UnboundedSender<FriendsEvent>>>,
}

fn target(a: &FriendAction) -> &str {
    match a {
        FriendAction::Accept { profile_id }
        | FriendAction::Decline { profile_id }
        | FriendAction::Request { profile_id }
        | FriendAction::InviteToGame { profile_id, .. }
        | FriendAction::DeclineGameInvite { profile_id } => profile_id,
    }
}

#[async_trait]
impl FriendsProvider for FakeFriends {
    async fn run(
        &self,
        _: &AccountSession,
        _: ActivityStatus,
        events: mpsc::UnboundedSender<FriendsEvent>,
        commands: &mut mpsc::UnboundedReceiver<FriendsCommand>,
    ) -> Result<(), DmxError> {
        events
            .send(FriendsEvent::Relationships(vec![
                rel("f-kes", "Kestrel_9", Relation::Friends),
                rel("f-vir", "Vireo", Relation::Friends),
                rel("r-cor", "Corvid", Relation::PendingReceivedInvite),
            ]))
            .unwrap();
        *self.events.lock().unwrap() = Some(events.clone());
        while let Some(c) = commands.recv().await {
            if let FriendsCommand::Action { id, action } = c {
                let who = target(&action).to_owned();
                self.actions.lock().unwrap().push(action);
                match who.as_str() {
                    "silent" => {}
                    "refuses" => events.send(FriendsEvent::ActionDone { id, result: Err(ActionError::Rejected) }).unwrap(),
                    _ => events.send(FriendsEvent::ActionDone { id, result: Ok(()) }).unwrap(),
                }
            }
        }
        Ok(())
    }
}

impl FakeFriends {
    fn push(&self, e: FriendsEvent) {
        self.events.lock().unwrap().as_ref().expect("connected").send(e).unwrap();
    }
}

/// UbiServices `/v3/profiles`: knows "Newcomer", "Kestrel_9" (a friend), "spiiritual" (us) and "refuses"; anything
/// else is not found, "boom" fails.
struct FakeProfiles;

#[async_trait]
impl ProfileLookup for FakeProfiles {
    async fn find_by_name(&self, _: &AccountSession, name: &str) -> Result<Option<ProfileMatch>, AuthError> {
        let m = |id: &str, n: &str| Ok(Some(ProfileMatch { profile_id: id.into(), name_on_platform: n.into() }));
        match name.to_ascii_lowercase().as_str() {
            "newcomer" => m("p-new", "Newcomer"),
            "kestrel_9" => m("f-kes", "Kestrel_9"),
            "spiiritual" => m("me", "spiiritual"),
            "refuses" => m("refuses", "Refuses"),
            "boom" => Err(AuthError::HttpStatus(500, String::new())),
            _ => Ok(None),
        }
    }
}

struct Setup {
    state: Arc<AppState>,
    friends: Arc<FakeFriends>,
}

async fn setup(with_profiles: bool) -> Setup {
    let mut state = AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), UNO).with_init_timeout(Duration::from_millis(20));
    if with_profiles {
        state = state.with_profiles(Arc::new(FakeProfiles));
    }
    let state = Arc::new(state);
    let fake = Arc::new(FakeFriends::default());
    friends::spawn(state.clone(), fake.clone());
    state.set_session(AccountSession { profile_id: "me".into(), display_name: "spiiritual".into(), ..Default::default() });
    for _ in 0..500 {
        if state.friends().connected() && fake.events.lock().unwrap().is_some() {
            return Setup { state, friends: fake };
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("friends never connected");
}

/// An overlay on the control pipe.
struct Ui {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    w: WriteHalf<DuplexStream>,
    next_action: u64,
}

impl Ui {
    async fn connect(st: &Arc<AppState>) -> Self {
        let (client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(handle_control(server, st.clone()));
        let (r, w) = tokio::io::split(client);
        let mut ui = Ui { lines: BufReader::new(r).lines(), w, next_action: 0 };
        assert!(matches!(ui.event().await, DaemonEvent::Snapshot { .. }));
        ui
    }

    async fn event(&mut self) -> DaemonEvent {
        let line = timeout(WAIT, self.lines.next_line()).await.expect("event timed out").unwrap().expect("pipe closed");
        daisy_ipc::from_line(&line).unwrap()
    }

    /// The next event `f` picks, skipping the rest.
    async fn wait_for<T>(&mut self, mut f: impl FnMut(DaemonEvent) -> Option<T>) -> T {
        loop {
            if let Some(t) = f(self.event().await) {
                return t;
            }
        }
    }

    async fn send(&mut self, c: &UiCommand) {
        self.w.write_all(daisy_ipc::to_line(c).unwrap().as_bytes()).await.unwrap();
    }

    fn id(&mut self) -> u64 {
        self.next_action += 1;
        self.next_action
    }

    /// Send an action and wait for its result: `(ok, message)`.
    async fn act(&mut self, make: impl FnOnce(u64) -> UiCommand) -> (bool, String) {
        let id = self.id();
        let cmd = make(id);
        let kind = cmd.action_kind().unwrap();
        self.send(&cmd).await;
        self.wait_for(|e| match e {
            DaemonEvent::ActionResult { action_id, action, ok, message } if action_id == id => {
                assert_eq!(action, kind);
                Some((ok, message))
            }
            _ => None,
        })
        .await
    }
}

/// The game on `uplay_ipc`, past `InitReq`.
struct GameConn(DuplexStream);

impl GameConn {
    async fn connect(st: &Arc<AppState>, multiplayer: bool) -> Self {
        let (mut client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(handle_ipc(server, st.clone()));
        let init = InitReq { product_id: UNO, pid: std::process::id(), api_version: 1, subsystem_multiplayer: multiplayer.then_some(true) };
        write_frame(&mut client, &IpcReq { init: Some(init), ..Default::default() }.encode_to_vec()).await.unwrap();
        let mut g = GameConn(client);
        assert!(g.recv().await.init.is_some());
        g
    }

    async fn send(&mut self, req: IpcReq) {
        write_frame(&mut self.0, &req.encode_to_vec()).await.unwrap();
    }

    async fn recv(&mut self) -> IpcRsp {
        let f = timeout(WAIT, read_frame(&mut self.0)).await.expect("frame timed out").unwrap().expect("pipe closed");
        IpcRsp::decode(f.as_slice()).unwrap()
    }
}

fn friends_req(r: IpcFriendsReq) -> IpcReq {
    IpcReq { friends: Some(r), ..Default::default() }
}

#[tokio::test]
async fn friend_request_actions_reach_friends_service_and_answer_the_ui() {
    let s = setup(true).await;
    let mut ui = Ui::connect(&s.state).await;

    let (ok, msg) = ui.act(|id| UiCommand::AcceptFriendRequest { action_id: id, profile_id: "r-cor".into() }).await;
    assert!(ok, "{msg}");
    assert_eq!(msg, "You and Corvid are now friends");
    let (ok, msg) = ui.act(|id| UiCommand::DeclineFriendRequest { action_id: id, profile_id: "refuses".into() }).await;
    assert!(!ok);
    assert!(msg.contains("refused"), "{msg}");

    let (ok, msg) = ui.act(|id| UiCommand::AddFriend { action_id: id, name: "  newcomer ".into() }).await;
    assert!(ok, "{msg}");
    assert_eq!(msg, "Friend request sent to Newcomer");

    assert_eq!(
        *s.friends.actions.lock().unwrap(),
        [
            FriendAction::Accept { profile_id: "r-cor".into() },
            FriendAction::Decline { profile_id: "refuses".into() },
            FriendAction::Request { profile_id: "p-new".into() },
        ]
    );
}

#[tokio::test]
async fn add_friend_refuses_what_it_cannot_send() {
    let s = setup(true).await;
    let mut ui = Ui::connect(&s.state).await;
    for (name, want) in [
        ("", "Type a Ubisoft name"),
        ("nobody", "No Ubisoft player named nobody"),
        ("boom", "Couldn't look up boom"),
        ("spiiritual", "That's you"),
        ("Kestrel_9", "Kestrel_9 is already your friend"),
    ] {
        let (ok, msg) = ui.act(|id| UiCommand::AddFriend { action_id: id, name: name.into() }).await;
        assert!(!ok, "{name}");
        assert_eq!(msg, want);
    }
    assert!(s.friends.actions.lock().unwrap().is_empty(), "nothing sent");

    // Without a profile lookup.
    let s = setup(false).await;
    let mut ui = Ui::connect(&s.state).await;
    let (ok, msg) = ui.act(|id| UiCommand::AddFriend { action_id: id, name: "newcomer".into() }).await;
    assert!(!ok);
    assert_eq!(msg, "Can't look players up right now");
}

#[tokio::test]
async fn results_go_only_to_the_ui_that_asked() {
    let s = setup(true).await;
    let mut asker = Ui::connect(&s.state).await;
    let mut other = Ui::connect(&s.state).await;
    let (ok, _) = asker.act(|id| UiCommand::AcceptFriendRequest { action_id: id, profile_id: "r-cor".into() }).await;
    assert!(ok);
    other.send(&UiCommand::RequestSnapshot).await;
    // The other UI's next event is the snapshot it asked for, not someone else's result.
    assert!(matches!(other.event().await, DaemonEvent::Snapshot { .. }));
}

#[tokio::test]
async fn game_friend_picker_round_trip() {
    let s = setup(true).await;
    let mut ui = Ui::connect(&s.state).await;
    let mut game = GameConn::connect(&s.state, false).await;

    game.send(friends_req(IpcFriendsReq {
        show_friend_selection: Some(ShowFriendSelectionUiReq { request_id: Some(5), filter: None }),
        ..Default::default()
    }))
    .await;
    let picker = ui.wait_for(|e| match e {
        DaemonEvent::FriendPickerRequested { picker } => Some(picker),
        _ => None,
    })
    .await;
    assert_eq!((picker.product_id, picker.max_picks, picker.purpose), (UNO, 1, PickerPurpose::Select));
    assert_eq!(picker.game_pid, Some(std::process::id()));

    // A pending request isn't a friend: refused, and the picker stays open.
    let (ok, msg) = ui.act(|id| UiCommand::SubmitFriendPicker { action_id: id, picker_id: picker.picker_id, selected: vec!["r-cor".into()] }).await;
    assert!(!ok);
    assert_eq!(msg, "Corvid can't be picked here");
    let (ok, msg) = ui.act(|id| UiCommand::SubmitFriendPicker { action_id: id, picker_id: picker.picker_id, selected: vec!["f-kes".into(), "f-vir".into()] }).await;
    assert!(!ok);
    assert_eq!(msg, "Pick at most 1");

    let (ok, msg) = ui.act(|id| UiCommand::SubmitFriendPicker { action_id: id, picker_id: picker.picker_id, selected: vec!["f-kes".into()] }).await;
    assert!(ok, "{msg}");
    let sel = game.recv().await.friends.unwrap().show_friend_selection.unwrap();
    assert_eq!(sel.request_id, Some(5));
    assert_eq!(sel.success.unwrap().account_id.as_deref(), Some("f-kes"));
    assert!(s.state.social().pickers().is_empty());

    // Again, cancelled from the overlay (an empty selection).
    game.send(friends_req(IpcFriendsReq {
        show_friend_selection: Some(ShowFriendSelectionUiReq { request_id: Some(6), filter: None }),
        ..Default::default()
    }))
    .await;
    let picker = ui.wait_for(|e| match e {
        DaemonEvent::FriendPickerRequested { picker } => Some(picker),
        _ => None,
    })
    .await;
    let (ok, msg) = ui.act(|id| UiCommand::SubmitFriendPicker { action_id: id, picker_id: picker.picker_id, selected: vec![] }).await;
    assert!(ok);
    assert_eq!(msg, "Cancelled");
    let sel = game.recv().await.friends.unwrap().show_friend_selection.unwrap();
    assert_eq!((sel.request_id, sel.cancelled.is_some()), (Some(6), true));

    // Nobody allowed is a friend: emptyList at once, no picker.
    game.send(friends_req(IpcFriendsReq {
        show_friend_selection: Some(ShowFriendSelectionUiReq {
            request_id: Some(7),
            filter: Some(FriendSelectionFilter { allowed_account_ids: vec!["stranger".into()] }),
        }),
        ..Default::default()
    }))
    .await;
    let sel = game.recv().await.friends.unwrap().show_friend_selection.unwrap();
    assert_eq!((sel.request_id, sel.empty_list.is_some()), (Some(7), true));
}

#[tokio::test]
async fn invite_picker_sends_game_invites_with_the_published_session() {
    let s = setup(true).await;
    let mut ui = Ui::connect(&s.state).await;
    let mut game = GameConn::connect(&s.state, false).await;
    // Published by the game (SetGameSessionReq has no answer; the connection handles requests in order).
    let published = DllGameSession { id: Some(77), data: None, joinability: None };
    game.send(IpcReq { set_game_session: Some(SetGameSessionReq { game_session: Some(published) }), ..Default::default() }).await;

    game.send(friends_req(IpcFriendsReq { show_invite_friends_ui: Some(FriendSelectionFilter::default()), ..Default::default() })).await;
    let picker = ui.wait_for(|e| match e {
        DaemonEvent::FriendPickerRequested { picker } => Some(picker),
        _ => None,
    })
    .await;
    assert_eq!(picker.purpose, PickerPurpose::Invite);
    let (ok, msg) = ui.act(|id| UiCommand::SubmitFriendPicker { action_id: id, picker_id: picker.picker_id, selected: vec!["f-kes".into(), "f-vir".into()] }).await;
    assert!(ok, "{msg}");
    assert_eq!(msg, "Invited 2 friends");

    // And straight from the friends list.
    let (ok, msg) = ui.act(|id| UiCommand::SendGameInvite { action_id: id, profile_id: "f-vir".into() }).await;
    assert!(ok);
    assert_eq!(msg, "Invited Vireo");
    let (ok, msg) = ui.act(|id| UiCommand::SendGameInvite { action_id: id, profile_id: "r-cor".into() }).await;
    assert!(!ok);
    assert_eq!(msg, "Corvid isn't in your friends list");

    {
        let actions = s.friends.actions.lock().unwrap();
        assert_eq!(actions.len(), 3);
        for a in actions.iter() {
            let FriendAction::InviteToGame { game, .. } = a else { panic!("{a:?}") };
            assert_eq!(game.uplay_id, Some(UNO));
            let session = GameSession::decode(game.game_session.as_deref().unwrap()).unwrap();
            assert_eq!(session.game_session_id, Some(77));
        }
    }
    assert!(s.state.social().game_session().is_some());

    // The session goes with the game that published it: later invites don't point friends at a dead lobby.
    drop(game);
    for _ in 0..500 {
        if s.state.social().game_session().is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(s.state.social().game_session().is_none(), "cleared when its game disconnected");
}

#[tokio::test]
async fn a_session_set_from_another_connection_survives_a_different_game_leaving() {
    let s = setup(true).await;
    let other = GameConn::connect(&s.state, false).await;
    s.state.social().set_game_session(u64::MAX, Some(GameSession { game_session_id: Some(5), ..Default::default() }));
    drop(other);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.state.social().game_session().and_then(|g| g.game_session_id), Some(5));
}

fn invite(from: &str, product: u32) -> FriendsEvent {
    let session = GameSession { game_session_id: Some(9), game_session_data: Some(b"lobby".to_vec()), joinable: Some(true), ..Default::default() };
    FriendsEvent::GameInvite(JoinGameInvite {
        account_id_from: Some(from.into()),
        deprecated_product_name: None,
        game: Some(Game { uplay_id: Some(product), game_session: Some(session.encode_to_vec()), product_name: Some(b"UNO".to_vec()) }),
    })
}

#[tokio::test]
async fn received_invites_reach_the_overlay_and_the_game_and_can_be_answered() {
    let s = setup(true).await;
    let mut ui = Ui::connect(&s.state).await;
    let mut game = GameConn::connect(&s.state, false).await;

    s.friends.push(invite("f-kes", UNO));
    let inv = ui.wait_for(|e| match e {
        DaemonEvent::GameInviteReceived { invite } => Some(invite),
        _ => None,
    })
    .await;
    assert_eq!((inv.from_profile_id.as_str(), inv.from_name.as_str(), inv.product_id), ("f-kes", "Kestrel_9", UNO));
    assert_eq!(inv.product_name.as_deref(), Some("UNO"));
    let push = game.recv().await.friends.unwrap().game_invite.unwrap();
    assert_eq!((push.invite_id, push.from_account_id.as_deref()), (Some(inv.invite_id), Some("f-kes")));

    let (ok, msg) = ui.act(|id| UiCommand::RespondGameInvite { action_id: id, invite_id: inv.invite_id, accept: true }).await;
    assert!(ok, "{msg}");
    assert_eq!(msg, "Joining Kestrel_9");
    let accepted = game.recv().await.friends.unwrap().game_invite_accepted.unwrap();
    assert_eq!(accepted.account_id.as_deref(), Some("f-kes"));
    let session = accepted.game_session.unwrap();
    assert_eq!((session.id, session.data.as_deref()), (Some(9), Some(&b"lobby"[..])));
    // Answered once only.
    let (ok, msg) = ui.act(|id| UiCommand::RespondGameInvite { action_id: id, invite_id: inv.invite_id, accept: true }).await;
    assert!(!ok);
    assert_eq!(msg, "That invite is no longer open");

    // Declined: friends_service hears about it.
    s.friends.push(invite("f-vir", UNO));
    let inv = ui.wait_for(|e| match e {
        DaemonEvent::GameInviteReceived { invite } => Some(invite),
        _ => None,
    })
    .await;
    let (ok, msg) = ui.act(|id| UiCommand::RespondGameInvite { action_id: id, invite_id: inv.invite_id, accept: false }).await;
    assert!(ok);
    assert_eq!(msg, "Declined Vireo’s invite");
    assert_eq!(*s.friends.actions.lock().unwrap(), [FriendAction::DeclineGameInvite { profile_id: "f-vir".into() }]);
    assert!(s.state.social().invites().is_empty());
}

#[tokio::test]
async fn multiplayer_games_get_multiplayer_pushes_and_other_games_invites_stay_in_the_overlay() {
    let s = setup(true).await;
    let mut ui = Ui::connect(&s.state).await;
    let mut game = GameConn::connect(&s.state, true).await;

    s.friends.push(invite("f-kes", UNO));
    let inv = ui.wait_for(|e| match e {
        DaemonEvent::GameInviteReceived { invite } => Some(invite),
        _ => None,
    })
    .await;
    let push = game.recv().await.multiplayer.unwrap().invite_received.unwrap();
    assert_eq!(push.sender_id.as_deref(), Some("f-kes"));
    assert_eq!(push.session.unwrap().id.as_deref(), Some("9"));
    let (ok, _) = ui.act(|id| UiCommand::RespondGameInvite { action_id: id, invite_id: inv.invite_id, accept: true }).await;
    assert!(ok);
    assert_eq!(game.recv().await.multiplayer.unwrap().invite_accepted.unwrap().sender_id.as_deref(), Some("f-kes"));

    // For another game: shown, but accepting can't join it from here.
    s.friends.push(invite("f-vir", 635));
    let inv = ui.wait_for(|e| match e {
        DaemonEvent::GameInviteReceived { invite } => Some(invite),
        _ => None,
    })
    .await;
    let (ok, msg) = ui.act(|id| UiCommand::RespondGameInvite { action_id: id, invite_id: inv.invite_id, accept: true }).await;
    assert!(!ok);
    assert_eq!(msg, "Vireo invited you to UNO, which isn't the game running");
    // A refused accept doesn't use the invite up: it can still be declined.
    assert_eq!(s.state.social().invites().iter().map(|i| i.invite_id).collect::<Vec<_>>(), [inv.invite_id]);
    let (ok, msg) = ui.act(|id| UiCommand::RespondGameInvite { action_id: id, invite_id: inv.invite_id, accept: false }).await;
    assert!(ok, "{msg}");
    assert!(s.state.social().invites().is_empty());
}

#[tokio::test]
async fn accepting_with_no_game_connected_keeps_the_invite_for_later() {
    let s = setup(true).await;
    let mut ui = Ui::connect(&s.state).await;
    s.friends.push(invite("f-kes", UNO));
    let inv = ui.wait_for(|e| match e {
        DaemonEvent::GameInviteReceived { invite } => Some(invite),
        _ => None,
    })
    .await;
    let (ok, msg) = ui.act(|id| UiCommand::RespondGameInvite { action_id: id, invite_id: inv.invite_id, accept: true }).await;
    assert!(!ok);
    assert_eq!(msg, "No game is connected to join Kestrel_9");
    assert_eq!(s.state.social().invites().len(), 1, "still open");

    // The game starts: now it goes through.
    let mut game = GameConn::connect(&s.state, false).await;
    let (ok, msg) = ui.act(|id| UiCommand::RespondGameInvite { action_id: id, invite_id: inv.invite_id, accept: true }).await;
    assert!(ok, "{msg}");
    assert!(game.recv().await.friends.unwrap().game_invite_accepted.is_some());
    assert!(s.state.social().invites().is_empty());
}

#[tokio::test]
async fn a_new_friends_session_closes_old_invites() {
    let s = setup(true).await;
    let mut ui = Ui::connect(&s.state).await;
    s.friends.push(invite("f-kes", UNO));
    let inv = ui.wait_for(|e| match e {
        DaemonEvent::GameInviteReceived { invite } => Some(invite),
        _ => None,
    })
    .await;
    // Signed in again (a new account session): the friends connection starts over.
    s.state.set_session(AccountSession { profile_id: "me".into(), display_name: "spiiritual".into(), ..Default::default() });
    let closed = ui.wait_for(|e| match e {
        DaemonEvent::GameInviteClosed { invite_id } => Some(invite_id),
        _ => None,
    })
    .await;
    assert_eq!(closed, inv.invite_id);
    assert!(s.state.social().invites().is_empty());
}

#[tokio::test]
async fn pickers_are_cancelled_when_the_last_overlay_leaves() {
    let s = setup(true).await;
    let ui = Ui::connect(&s.state).await;
    let mut game = GameConn::connect(&s.state, false).await;
    game.send(friends_req(IpcFriendsReq {
        show_friend_selection: Some(ShowFriendSelectionUiReq { request_id: Some(8), filter: None }),
        ..Default::default()
    }))
    .await;
    for _ in 0..500 {
        if !s.state.social().pickers().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(s.state.social().pickers().len(), 1);
    drop(ui);
    let sel = game.recv().await.friends.unwrap().show_friend_selection.unwrap();
    assert_eq!((sel.request_id, sel.cancelled.is_some()), (Some(8), true));
    assert!(s.state.social().pickers().is_empty());
}

#[tokio::test]
async fn actions_fail_cleanly_without_a_friends_connection() {
    let state = Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), UNO).with_profiles(Arc::new(FakeProfiles)));
    let mut ui = Ui::connect(&state).await;
    let (ok, msg) = ui.act(|id| UiCommand::AcceptFriendRequest { action_id: id, profile_id: "r-cor".into() }).await;
    assert!(!ok);
    assert!(msg.contains("Not connected"), "{msg}");
    let (ok, msg) = ui.act(|id| UiCommand::RespondGameInvite { action_id: id, invite_id: 99, accept: true }).await;
    assert!(!ok);
    assert_eq!(msg, "That invite is no longer open");
    let (ok, _) = ui.act(|id| UiCommand::SubmitFriendPicker { action_id: id, picker_id: 4, selected: vec![] }).await;
    assert!(!ok);
}
