//! End to end without Ubisoft: `daisy-daemon` (its real `AppState`, friends driver and control pipe handler, with a
//! fake friends connection) → `daisy-ipc` over a named pipe → `daisy-app`'s control client → `OverlayModel` →
//! `UiState`, and the presence popover's `SetPresence` all the way back to the friends connection.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use daisy_app::control::{self, ControlMsg};
use daisy_app::data::{OverlayData, Presence};
use daisy_app::live;
use daisy_app::model::{Intent, OverlayModel};
use daisy_app::state::UiState;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::dmx::DmxError;
use daisy_daemon::friends::{
    self, ActivityStatus, Friend, FriendAction, FriendsCommand, FriendsEvent, FriendsProvider, Game, GameSession,
    JoinGameInvite, OnlineStatus, Relation, Relationship, Status,
};
use prost::Message;
use daisy_daemon::handler::{handle_control, AppState, StubAvatarProvider};
use daisy_ipc::{PresenceStatus, UiCommand};
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::mpsc::{self, unbounded_channel, UnboundedReceiver};
use tokio::time::timeout;

const T: Duration = Duration::from_secs(5);

struct NoAuth;

#[async_trait]
impl AuthProvider for NoAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

fn user(id: &str, name: &str) -> Friend {
    Friend { account_id: Some(id.into()), name_on_platform: Some(name.as_bytes().to_vec()), nickname: None, is_favorite: None }
}

fn rel(id: &str, name: &str, relation: Relation) -> Relationship {
    Relationship { blacklisted: None, friend: Some(user(id, name)), relation: Some(relation as i32) }
}

fn status(id: &str, online: OnlineStatus, activity: ActivityStatus, game: Option<&str>) -> FriendsEvent {
    FriendsEvent::Status(Status {
        user: Some(Friend { account_id: Some(id.into()), ..Default::default() }),
        online_status: Some(online as i32),
        game: game.map(|g| Game { uplay_id: Some(635), game_session: None, product_name: Some(g.as_bytes().to_vec()) }),
        activity_status: Some(activity as i32),
        localized_rich_presence: None,
    })
}

/// A friends connection that reports a fixed account, then keeps the commands it gets; actions succeed.
#[derive(Default)]
struct FakeFriends {
    activities: Mutex<Vec<ActivityStatus>>,
    commands: Mutex<Vec<FriendsCommand>>,
    events: Mutex<Option<mpsc::UnboundedSender<FriendsEvent>>>,
}

#[async_trait]
impl FriendsProvider for FakeFriends {
    async fn run(
        &self,
        _session: &AccountSession,
        activity: ActivityStatus,
        events: mpsc::UnboundedSender<FriendsEvent>,
        commands: &mut mpsc::UnboundedReceiver<FriendsCommand>,
    ) -> Result<(), DmxError> {
        self.activities.lock().unwrap().push(activity);
        let list = vec![
            rel("p-null", "nullbyte", Relation::Friends),
            rel("p-kes", "Kestrel_9", Relation::Friends),
            rel("p-bri", "Brisk", Relation::Friends),
            rel("p-vir", "Vireo", Relation::Friends),
            rel("p-cor", "Corvid", Relation::PendingReceivedInvite),
            rel("p-out", "Outgoing", Relation::PendingSentInvite),
        ];
        let _ = events.send(FriendsEvent::Relationships(list));
        let _ = events.send(status("p-kes", OnlineStatus::InGame, ActivityStatus::Normal, Some("Rainbow Six Siege")));
        let _ = events.send(status("p-bri", OnlineStatus::Online, ActivityStatus::Away, None));
        let _ = events.send(status("p-vir", OnlineStatus::Online, ActivityStatus::Normal, None));
        *self.events.lock().unwrap() = Some(events.clone());
        while let Some(c) = commands.recv().await {
            let refresh = c == FriendsCommand::Refresh;
            if let FriendsCommand::Action { id, .. } = &c {
                let _ = events.send(FriendsEvent::ActionDone { id: *id, result: Ok(()) });
            }
            self.commands.lock().unwrap().push(c);
            if refresh {
                break;
            }
        }
        Ok(())
    }
}

fn unique_pipe() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    format!(r"\\.\pipe\daisy_app_live_friends_{}_{nanos}", std::process::id())
}

/// Fold control messages into the model (as the GPUI view does) until `done` holds.
async fn pump(rx: &mut UnboundedReceiver<ControlMsg>, model: &mut OverlayModel, done: impl Fn(&OverlayModel) -> bool) {
    while !done(model) {
        let msg = timeout(T, rx.recv()).await.expect("timed out waiting for the daemon").expect("client gone");
        model.apply_control(msg);
    }
}

async fn wait_until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn daemon_friends_reach_the_overlay_and_presence_reaches_ubisoft() {
    // --- daisy-daemon: state, friends driver with the fake connection, control pipe server ---
    let state = Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 635));
    let fake = Arc::new(FakeFriends::default());
    friends::spawn(state.clone(), fake.clone());
    let name = unique_pipe();
    let server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
    let daemon_state = state.clone();
    tokio::spawn(async move {
        server.connect().await.unwrap();
        handle_control(server, daemon_state).await
    });

    // --- daisy-app: control client → model ---
    let (ev_tx, mut ev_rx) = unbounded_channel();
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let client = tokio::spawn(control::run(name, ev_tx, cmd_rx));
    let mut model = OverlayModel::default();
    pump(&mut ev_rx, &mut model, |m| m.presence.is_some()).await;
    assert!(model.connected && model.friends.is_empty(), "nothing before sign-in");

    // Sign-in: the driver connects, the list reaches the app.
    state.set_session(AccountSession { profile_id: "me".into(), display_name: "spiiritual".into(), ..Default::default() });
    pump(&mut ev_rx, &mut model, |m| m.friends.len() == 4).await;

    // --- the view's side: live mode starts empty (no fake HUD / pins), then shows the daemon's friends ---
    let mut ui = UiState::new(OverlayData::default());
    assert!(ui.pins.is_empty() && !ui.hud_visible() && ui.data.friends.is_empty());
    live::apply_friends(&mut ui, &model.friends, &model.requests);
    let groups: Vec<(&str, Vec<&str>)> =
        ui.friend_groups("").iter().map(|(l, fs)| (*l, fs.iter().map(|f| f.name.as_str()).collect())).collect();
    assert_eq!(
        groups,
        [
            ("Online", vec!["Vireo"]),
            ("In game", vec!["Kestrel_9"]),
            ("Away", vec!["Brisk"]),
            ("Offline", vec!["nullbyte"])
        ]
    );
    assert_eq!(ui.data.friend("p-kes").unwrap().status, "In Rainbow Six Siege");
    assert_eq!(ui.data.requests.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["Corvid"]);
    assert!(ui.data.friends_badge(), "a pending request badges Friends");

    // --- the presence popover → daemon → friends connection ---
    assert_eq!(*fake.activities.lock().unwrap(), [ActivityStatus::Normal]);
    cmd_tx.send(UiCommand::SetPresence { status: live::presence_to_ipc(Presence::DoNotDisturb) }).unwrap();
    wait_until("SetActivity(Busy) on the connection", || {
        fake.commands.lock().unwrap().contains(&FriendsCommand::SetActivity(ActivityStatus::Busy))
    })
    .await;
    assert_eq!(state.friends().presence(), PresenceStatus::DoNotDisturb);

    // A refresh reconnects showing the chosen presence; a snapshot carries it all.
    cmd_tx.send(UiCommand::RefreshFriends).unwrap();
    wait_until("the reconnect", || fake.activities.lock().unwrap().len() == 2).await;
    assert_eq!(fake.activities.lock().unwrap()[1], ActivityStatus::Busy);
    cmd_tx.send(UiCommand::RequestSnapshot).unwrap();
    let rev = model.friends_rev;
    pump(&mut ev_rx, &mut model, |m| m.friends_rev > rev).await;
    assert_eq!(model.presence, Some(PresenceStatus::DoNotDisturb));
    assert_eq!(model.friends.len(), 4);

    drop(cmd_tx);
    timeout(T, client).await.expect("client did not exit").unwrap();
}

/// The next intent `f` picks, folding everything into the model on the way (as the GPUI view does).
async fn next_intent<T>(rx: &mut UnboundedReceiver<ControlMsg>, model: &mut OverlayModel, mut f: impl FnMut(Intent) -> Option<T>) -> T {
    loop {
        let msg = timeout(T, rx.recv()).await.expect("timed out waiting for the daemon").expect("client gone");
        if let Some(t) = f(model.apply_control(msg)) {
            return t;
        }
    }
}

#[tokio::test]
async fn overlay_actions_reach_ubisoft_and_results_come_back_as_toasts() {
    let state = Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 3352));
    let fake = Arc::new(FakeFriends::default());
    friends::spawn(state.clone(), fake.clone());
    state.set_session(AccountSession { profile_id: "me".into(), display_name: "spiiritual".into(), ..Default::default() });
    wait_until("friends connected", || state.friends().connected()).await;
    let name = unique_pipe();
    let server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
    let daemon_state = state.clone();
    tokio::spawn(async move {
        server.connect().await.unwrap();
        handle_control(server, daemon_state).await
    });
    let (ev_tx, mut ev_rx) = unbounded_channel();
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let client = tokio::spawn(control::run(name, ev_tx, cmd_rx));
    let mut model = OverlayModel::default();
    pump(&mut ev_rx, &mut model, |m| m.friends.len() == 4).await;
    let mut ui = UiState::new(OverlayData::default());
    live::apply_friends(&mut ui, &model.friends, &model.requests);

    // Accept Corvid's request: the panel's click → UiCommand → daemon → friends_service → ActionResult → toast.
    let cmd = ui.accept_request("p-cor").expect("live: a command");
    cmd_tx.send(cmd).unwrap();
    let (id, ok, message) = next_intent(&mut ev_rx, &mut model, |i| match i {
        Intent::ActionResult { action_id, ok, message, .. } => Some((action_id, ok, message)),
        _ => None,
    })
    .await;
    let outcome = ui.action_result(id, ok, &message);
    assert!(outcome.ok);
    assert_eq!(outcome.toast.title, "You and Corvid are now friends");
    assert!(fake.commands.lock().unwrap().iter().any(|c| matches!(c, FriendsCommand::Action { action: FriendAction::Accept { profile_id }, .. } if profile_id == "p-cor")));

    // Invite Vireo from the friends list.
    let cmd = ui.invite_friend("p-vir").expect("live: a command");
    cmd_tx.send(cmd).unwrap();
    let (id, ok, message) = next_intent(&mut ev_rx, &mut model, |i| match i {
        Intent::ActionResult { action_id, ok, message, .. } => Some((action_id, ok, message)),
        _ => None,
    })
    .await;
    assert_eq!(ui.action_result(id, ok, &message).toast.title, "Invited Vireo");
    assert!(ui.invited.contains("p-vir"));

    // Kestrel invites us: the toast, then the invite card; accepting it with no game connected fails cleanly.
    let session = GameSession { game_session_id: Some(3), ..Default::default() };
    let invite = JoinGameInvite {
        account_id_from: Some("p-kes".into()),
        deprecated_product_name: None,
        game: Some(Game { uplay_id: Some(3352), game_session: Some(session.encode_to_vec()), product_name: Some(b"UNO".to_vec()) }),
    };
    fake.events.lock().unwrap().as_ref().unwrap().send(FriendsEvent::GameInvite(invite)).unwrap();
    let received = next_intent(&mut ev_rx, &mut model, |i| match i {
        Intent::InviteReceived(inv) => Some(inv),
        _ => None,
    })
    .await;
    assert_eq!((received.from_name.as_str(), received.product_name.as_deref()), ("Kestrel_9", Some("UNO")));
    live::apply_invites(&mut ui, &model.invites);
    assert_eq!(ui.data.invite.as_ref().unwrap().invite_id, Some(received.invite_id));
    cmd_tx.send(ui.respond_invite(true).unwrap()).unwrap();
    let (id, ok, message) = next_intent(&mut ev_rx, &mut model, |i| match i {
        Intent::ActionResult { action_id, ok, message, .. } => Some((action_id, ok, message)),
        _ => None,
    })
    .await;
    let outcome = ui.action_result(id, ok, &message);
    assert!(!outcome.ok);
    assert_eq!(outcome.toast.title, "No game is connected to join Kestrel_9");
    // The failed accept didn't use the invite up: the card stays (spinner off) and the daemon still has it.
    let card = ui.data.invite.as_ref().expect("card kept");
    assert_eq!((card.invite_id, card.joining), (Some(received.invite_id), false));
    assert_eq!(model.invites.len(), 1);

    // Declined instead: now it closes.
    cmd_tx.send(ui.respond_invite(false).unwrap()).unwrap();
    let (id, ok, message) = next_intent(&mut ev_rx, &mut model, |i| match i {
        Intent::ActionResult { action_id, ok, message, .. } => Some((action_id, ok, message)),
        _ => None,
    })
    .await;
    assert!(ui.action_result(id, ok, &message).ok, "{message}");
    assert_eq!(ui.data.invite, None);
    // Its `GameInviteClosed` (broadcast) may come before or after the result (to us only).
    pump(&mut ev_rx, &mut model, |m| m.invites.is_empty()).await;

    drop(cmd_tx);
    timeout(T, client).await.expect("client did not exit").unwrap();
}

#[tokio::test]
async fn actions_without_a_daemon_fail_at_once() {
    // Nobody serves this pipe: the client keeps retrying, and answers actions itself.
    let (ev_tx, mut ev_rx) = unbounded_channel();
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let client = tokio::spawn(control::run(unique_pipe(), ev_tx, cmd_rx));
    let mut ui = UiState::new(OverlayData::default());
    ui.data.requests.push(daisy_app::data::FriendRequest {
        id: "p-cor".into(),
        name: "Corvid".into(),
        tint: daisy_app::data::AvatarTint::Steel,
        sub: String::new(),
    });
    cmd_tx.send(ui.accept_request("p-cor").unwrap()).unwrap();
    let mut model = OverlayModel::default();
    let (id, ok, message) = next_intent(&mut ev_rx, &mut model, |i| match i {
        Intent::ActionResult { action_id, ok, message, .. } => Some((action_id, ok, message)),
        _ => None,
    })
    .await;
    assert!(!ok);
    assert_eq!(message, "Not connected to daisy-daemon");
    assert!(!ui.action_result(id, ok, &message).ok);
    assert!(!ui.request_pending("p-cor"));
    drop(cmd_tx);
    timeout(T, client).await.expect("client did not exit").unwrap();
}
