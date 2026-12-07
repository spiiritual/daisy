//! Friends & presence: `friends_service` on a scripted local demux peer, and the driver → control pipe path with a
//! fake provider. No network.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::dmx::{
    AuthenticateRsp, DataMessage, DmxClient, DmxError, Downstream, OpenConnectionRsp, Push, Rsp, Upstream,
};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::friends::{
    self, fetch_once, ActionError, ActivityStatus, DmxFriendsProvider, Friend, FriendAction, FriendsBook, FriendsCommand,
    FriendsDownstream, FriendsEvent, FriendsProvider, FriendsPush, FriendsReq, FriendsRsp, FriendsUpstream, Game,
    InitializeRsp, JoinGameInvite, OnlineStatus, PushJoinGameInvitation, PushUpdatedStatus, Relation, Relationship,
    RequestFriendshipsRsp, SetGameReq, Status, SuccessRsp,
};
use daisy_daemon::handler::{handle_control, AppState, StubAvatarProvider};
use daisy_ipc::{DaemonEvent, FriendGame, FriendInfo, FriendRequestInfo, PresenceStatus, UiCommand};
use prost::Message;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;

const TICKET: &str = "UBI_TICKET_SECRET";
const SESSION_ID: &str = "SESSION_ID_SECRET";
const CONN: u32 = 7;
const WAIT: Duration = Duration::from_secs(5);

fn session(profile: &str) -> AccountSession {
    AccountSession {
        profile_id: profile.into(),
        display_name: "spiiritual".into(),
        ticket: TICKET.into(),
        session_id: SESSION_ID.into(),
        ..Default::default()
    }
}

fn user(id: &str, name: &str) -> Friend {
    Friend { account_id: Some(id.into()), name_on_platform: Some(name.as_bytes().to_vec()), nickname: None, is_favorite: Some(false) }
}

fn rel(id: &str, name: &str, relation: Relation) -> Relationship {
    Relationship { blacklisted: Some(false), friend: Some(user(id, name)), relation: Some(relation as i32) }
}

fn status(id: &str, online: OnlineStatus, activity: ActivityStatus, game: Option<(u32, &str)>) -> Status {
    Status {
        user: Some(Friend { account_id: Some(id.into()), ..Default::default() }),
        online_status: Some(online as i32),
        game: game.map(|(g, n)| Game { uplay_id: Some(g), game_session: None, product_name: Some(n.as_bytes().to_vec()) }),
        activity_status: Some(activity as i32),
        localized_rich_presence: None,
    }
}

fn status_push(s: Status) -> FriendsDownstream {
    FriendsDownstream {
        response: None,
        push: Some(FriendsPush {
            updated_status: Some(PushUpdatedStatus { status: Some(s), is_initial_status: Some(true) }),
            ..Default::default()
        }),
    }
}

fn be32(m: &[u8]) -> Vec<u8> {
    let mut v = (m.len() as u32).to_be_bytes().to_vec();
    v.extend_from_slice(m);
    v
}

fn data_push(conn: u32, data: Vec<u8>) -> Downstream {
    Downstream { response: None, push: Some(Push { data: Some(DataMessage { connection_id: Some(conn), data: Some(data) }), client_version: None }) }
}

async fn send<S: AsyncWrite + Unpin, M: Message>(s: &mut S, m: &M) {
    write_frame(s, &m.encode_to_vec()).await.unwrap();
}

/// What the peer saw from the client.
#[derive(Debug, Default)]
struct Seen {
    services: Vec<String>,
    requests: Vec<FriendsReq>,
    keep_alives: usize,
}

/// Plays dmx.upc.ubisoft.com's `friends_service`. `close_with` ends the session with a `ConnectionClosedPush` once
/// the client has sent that many friends requests.
async fn peer<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, seen: Arc<Mutex<Seen>>, close_after: Option<usize>) {
    while let Ok(Some(frame)) = read_frame(&mut s).await {
        if frame == friends::keep_alive_frame() {
            seen.lock().unwrap().keep_alives += 1;
            continue;
        }
        let up = Upstream::decode(frame.as_slice()).unwrap();
        if let Some(req) = up.request {
            if req.authenticate.is_some() {
                let a = AuthenticateRsp { success: Some(1) };
                send(&mut s, &Downstream { response: Some(Rsp { request_id: req.request_id, authenticate: Some(a), open_connection: None }), push: None }).await;
            } else if let Some(o) = req.open_connection {
                seen.lock().unwrap().services.push(o.service_name.unwrap_or_default());
                let o = OpenConnectionRsp { connection_id: Some(CONN), success: Some(1) };
                send(&mut s, &Downstream { response: Some(Rsp { request_id: req.request_id, authenticate: None, open_connection: Some(o) }), push: None }).await;
            }
            continue;
        }
        let Some(Push { data: Some(d), .. }) = up.push else { continue };
        assert_eq!(d.connection_id, Some(CONN));
        let data = d.data.unwrap();
        let req = FriendsUpstream::decode(&data[4..]).unwrap().request.unwrap();
        let n = {
            let mut g = seen.lock().unwrap();
            g.requests.push(req.clone());
            g.requests.len()
        };
        if close_after == Some(n) {
            // Downstream {2: Push {2: ConnectionClosedPush {1: 2 (MultipleLogin)}}}
            write_frame(&mut s, &[0x12, 0x04, 0x12, 0x02, 0x08, 0x02]).await.unwrap();
            continue;
        }
        if req.initialize.is_some() {
            let init = InitializeRsp {
                success: Some(true),
                relationships: vec![
                    rel("f-kes", "Kestrel_9", Relation::Friends),
                    rel("f-vir", "Vireo", Relation::Friends),
                    rel("f-null", "nullbyte", Relation::Friends),
                    rel("r-cor", "Corvid", Relation::PendingReceivedInvite),
                    rel("s-out", "Outgoing", Relation::PendingSentInvite),
                    Relationship { blacklisted: Some(true), friend: Some(Friend { account_id: Some("b-1".into()), ..Default::default() }), relation: Some(0) },
                ],
            };
            let rsp = FriendsDownstream {
                response: Some(FriendsRsp { request_id: req.request_id, initialize: Some(init), ..Default::default() }),
                push: None,
            };
            // The response and the first status push in one byte stream, split across three demux pushes.
            let mut bytes = be32(&rsp.encode_to_vec());
            bytes.extend(be32(&status_push(status("f-kes", OnlineStatus::InGame, ActivityStatus::Normal, Some((635, "Rainbow Six Siege")))).encode_to_vec()));
            for chunk in bytes.chunks(bytes.len() / 3 + 1) {
                send(&mut s, &data_push(CONN, chunk.to_vec())).await;
            }
            // Noise for another connection.
            send(&mut s, &data_push(99, be32(b"\x08\x01"))).await;
        } else if req.set_game.is_some() {
            let rsp = FriendsRsp { request_id: req.request_id, set_game: Some(SuccessRsp { success: Some(true) }), ..Default::default() };
            send(&mut s, &data_push(CONN, be32(&FriendsDownstream { response: Some(rsp), push: None }.encode_to_vec()))).await;
            let later = status_push(status("f-vir", OnlineStatus::Online, ActivityStatus::Away, None));
            send(&mut s, &data_push(CONN, be32(&later.encode_to_vec()))).await;
        } else if req.set_activity_status.is_some() {
            let rsp = FriendsRsp { request_id: req.request_id, set_activity_status: Some(SuccessRsp { success: Some(true) }), ..Default::default() };
            send(&mut s, &data_push(CONN, be32(&FriendsDownstream { response: Some(rsp), push: None }.encode_to_vec()))).await;
        } else if req.accept_friendship.is_some() {
            let rsp = FriendsRsp { request_id: req.request_id, accept_friendship: Some(SuccessRsp { success: Some(true) }), ..Default::default() };
            send(&mut s, &data_push(CONN, be32(&FriendsDownstream { response: Some(rsp), push: None }.encode_to_vec()))).await;
        } else if req.decline_friendship.is_some() {
            // Refused.
            let rsp = FriendsRsp { request_id: req.request_id, decline_friendship: Some(SuccessRsp { success: Some(false) }), ..Default::default() };
            send(&mut s, &data_push(CONN, be32(&FriendsDownstream { response: Some(rsp), push: None }.encode_to_vec()))).await;
        } else if req.request_friendships.is_some() {
            let rsp = FriendsRsp { request_id: req.request_id, request_friendships: Some(RequestFriendshipsRsp { ok: vec![true] }), ..Default::default() };
            send(&mut s, &data_push(CONN, be32(&FriendsDownstream { response: Some(rsp), push: None }.encode_to_vec()))).await;
            // And a friend invites us to a game.
            let invite = JoinGameInvite {
                account_id_from: Some("f-kes".into()),
                deprecated_product_name: None,
                game: Some(Game { uplay_id: Some(3352), game_session: Some(vec![0x08, 0x07]), product_name: Some(b"UNO".to_vec()) }),
            };
            let push = FriendsPush { join_game_invitation: Some(PushJoinGameInvitation { invite: Some(invite) }), ..Default::default() };
            send(&mut s, &data_push(CONN, be32(&FriendsDownstream { response: None, push: Some(push) }.encode_to_vec()))).await;
        }
        // Any other request (e.g. JoinGameInvitationReq) goes unanswered: the action times out.
    }
}

async fn listen(seen: Arc<Mutex<Seen>>, close_after: Option<usize>) -> DmxClient {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (s, _) = l.accept().await.unwrap();
        peer(s, seen, close_after).await;
    });
    DmxClient::plaintext_for_tests("127.0.0.1", port).with_timeout(WAIT)
}

async fn next(rx: &mut mpsc::UnboundedReceiver<FriendsEvent>) -> FriendsEvent {
    timeout(WAIT, rx.recv()).await.expect("event timed out").expect("events closed")
}

#[tokio::test]
async fn friends_service_initializes_streams_statuses_and_sets_presence() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let provider = DmxFriendsProvider::new(listen(seen.clone(), None).await);
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let s = session("me");
    let run = tokio::spawn(async move { provider.run(&s, ActivityStatus::Away, ev_tx, &mut cmd_rx).await });

    let mut book = FriendsBook::default();
    let first = next(&mut ev_rx).await;
    assert!(matches!(&first, FriendsEvent::Relationships(l) if l.len() == 6), "{first:?}");
    book.apply(first);
    // The status push that came in the same bytes as the InitializeRsp, then the one after SetGameReq.
    book.apply(next(&mut ev_rx).await);
    book.apply(next(&mut ev_rx).await);
    let (friends, requests) = book.view();
    assert_eq!(
        friends,
        [
            FriendInfo {
                profile_id: "f-kes".into(),
                display_name: "Kestrel_9".into(),
                presence: PresenceStatus::Online,
                game: Some(FriendGame { product_id: 635, name: Some("Rainbow Six Siege".into()) }),
                favorite: false,
            },
            FriendInfo { profile_id: "f-vir".into(), display_name: "Vireo".into(), presence: PresenceStatus::Away, game: None, favorite: false },
            FriendInfo { profile_id: "f-null".into(), display_name: "nullbyte".into(), presence: PresenceStatus::Offline, game: None, favorite: false },
        ]
    );
    assert_eq!(requests, [FriendRequestInfo { profile_id: "r-cor".into(), display_name: "Corvid".into() }]);

    cmd_tx.send(FriendsCommand::SetActivity(ActivityStatus::Busy)).unwrap();
    for _ in 0..200 {
        if seen.lock().unwrap().requests.len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    cmd_tx.send(FriendsCommand::Refresh).unwrap();
    timeout(WAIT, run).await.expect("run ends on Refresh").unwrap().expect("clean end");

    let g = seen.lock().unwrap();
    assert_eq!(g.services, ["friends_service"]);
    let init = g.requests[0].initialize.as_ref().unwrap();
    assert_eq!(g.requests[0].request_id, Some(1));
    assert_eq!(init.ubi_ticket.as_deref(), Some(TICKET));
    assert_eq!(init.session_id.as_deref(), Some(SESSION_ID));
    assert_eq!(init.activity_status, Some(ActivityStatus::Away as i32));
    assert_eq!((init.proto_version, init.localization.as_deref(), init.is_staging), (Some(1), Some("en-US"), Some(false)));
    assert_eq!(g.requests[1].set_game, Some(SetGameReq { game: None }), "not in a game, like the launcher");
    assert_eq!(g.requests[2].set_activity_status.as_ref().unwrap().activity_status, Some(ActivityStatus::Busy as i32));
}

/// The next event that isn't a relationship list or status.
async fn next_other(rx: &mut mpsc::UnboundedReceiver<FriendsEvent>) -> FriendsEvent {
    loop {
        match next(rx).await {
            FriendsEvent::Relationships(_) | FriendsEvent::Status(_) => {}
            e => return e,
        }
    }
}

#[tokio::test]
async fn actions_go_out_as_friends_requests_and_their_answers_come_back() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let provider = DmxFriendsProvider::new(listen(seen.clone(), None).await);
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let s = session("me");
    let run = tokio::spawn(async move { provider.run(&s, ActivityStatus::Normal, ev_tx, &mut cmd_rx).await });
    assert!(matches!(next(&mut ev_rx).await, FriendsEvent::Relationships(_)));

    let action = |id, action| FriendsCommand::Action { id, action };
    cmd_tx.send(action(11, FriendAction::Accept { profile_id: "r-cor".into() })).unwrap();
    assert_eq!(next_other(&mut ev_rx).await, FriendsEvent::ActionDone { id: 11, result: Ok(()) });
    cmd_tx.send(action(12, FriendAction::Decline { profile_id: "r-cor".into() })).unwrap();
    assert_eq!(next_other(&mut ev_rx).await, FriendsEvent::ActionDone { id: 12, result: Err(ActionError::Rejected) });
    cmd_tx.send(action(13, FriendAction::Request { profile_id: "p-new".into() })).unwrap();
    assert_eq!(next_other(&mut ev_rx).await, FriendsEvent::ActionDone { id: 13, result: Ok(()) });
    // The invite the peer pushes after the friend request.
    let FriendsEvent::GameInvite(inv) = next_other(&mut ev_rx).await else { panic!("expected a game invite") };
    assert_eq!(inv.account_id_from.as_deref(), Some("f-kes"));
    assert_eq!(inv.game.unwrap().uplay_id, Some(3352));

    cmd_tx.send(FriendsCommand::Refresh).unwrap();
    timeout(WAIT, run).await.unwrap().unwrap().unwrap();

    let g = seen.lock().unwrap();
    let by_kind = |f: fn(&FriendsReq) -> bool| g.requests.iter().find(|r| f(r)).cloned().unwrap();
    let accept = by_kind(|r| r.accept_friendship.is_some());
    assert_eq!(accept.accept_friendship.unwrap().user.unwrap().account_id.as_deref(), Some("r-cor"));
    let request = by_kind(|r| r.request_friendships.is_some());
    let users = request.request_friendships.unwrap().users;
    assert_eq!(users.iter().map(|u| u.account_id.as_deref().unwrap()).collect::<Vec<_>>(), ["p-new"]);
    // Request ids are unique on the connection.
    let mut ids: Vec<_> = g.requests.iter().map(|r| r.request_id.unwrap()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), g.requests.len());
}

#[test]
fn action_requests_have_the_schema_tags() {
    // FriendsUpstream {1: Req {1: id, 4: AcceptFriendshipReq {1: Friend {1: "a"}}}}
    let accept = friends::action_req(2, &FriendAction::Accept { profile_id: "a".into() }).encode_to_vec();
    assert_eq!(accept, [0x0a, 0x09, 0x08, 0x02, 0x22, 0x05, 0x0a, 0x03, 0x0a, 0x01, b'a']);
    // Req.17 RequestFriendshipsReq {1: [Friend]}
    let request = friends::action_req(2, &FriendAction::Request { profile_id: "a".into() }).encode_to_vec();
    assert_eq!(request, [0x0a, 0x0a, 0x08, 0x02, 0x8a, 0x01, 0x05, 0x0a, 0x03, 0x0a, 0x01, b'a']);
    // Req.20 DeclineGameInviteReq {1: "a"}
    let decline = friends::action_req(2, &FriendAction::DeclineGameInvite { profile_id: "a".into() }).encode_to_vec();
    assert_eq!(decline, [0x0a, 0x08, 0x08, 0x02, 0xa2, 0x01, 0x03, 0x0a, 0x01, b'a']);
}

#[tokio::test]
async fn connection_closed_push_ends_the_run_with_an_error() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let provider = DmxFriendsProvider::new(listen(seen.clone(), Some(2)).await);
    let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
    let (_cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let r = timeout(WAIT, provider.run(&session("me"), ActivityStatus::Normal, ev_tx, &mut cmd_rx)).await.expect("ends");
    assert!(matches!(r, Err(DmxError::Closed)), "{r:?}");
}

#[tokio::test]
async fn fetch_once_connects_invisibly_and_returns_the_settled_list() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let provider = DmxFriendsProvider::new(listen(seen.clone(), None).await);
    let (friends, requests) = fetch_once(&provider, &session("me"), Duration::from_millis(300), WAIT).await.unwrap();
    assert_eq!(friends.iter().map(|f| f.display_name.as_str()).collect::<Vec<_>>(), ["Kestrel_9", "Vireo", "nullbyte"]);
    assert_eq!(requests.len(), 1);
    let g = seen.lock().unwrap();
    assert_eq!(g.requests[0].initialize.as_ref().unwrap().activity_status, Some(ActivityStatus::Invisible as i32));
}

// ───────────── driver → AppState → control pipe, with a fake provider ─────────────

struct NoAuth;

#[async_trait]
impl AuthProvider for NoAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

/// Plays a friends connection: sends a fixed list, then records commands until Refresh.
#[derive(Default)]
struct FakeProvider {
    runs: Mutex<Vec<(String, ActivityStatus)>>,
    commands: Mutex<Vec<FriendsCommand>>,
}

#[async_trait]
impl FriendsProvider for FakeProvider {
    async fn run(
        &self,
        session: &AccountSession,
        activity: ActivityStatus,
        events: mpsc::UnboundedSender<FriendsEvent>,
        commands: &mut mpsc::UnboundedReceiver<FriendsCommand>,
    ) -> Result<(), DmxError> {
        let n = {
            let mut runs = self.runs.lock().unwrap();
            runs.push((session.profile_id.clone(), activity));
            runs.len()
        };
        let mut list = vec![rel("f-kes", "Kestrel_9", Relation::Friends), rel("r-cor", "Corvid", Relation::PendingReceivedInvite)];
        if n > 1 {
            list.push(rel("f-new", "Newcomer", Relation::Friends));
        }
        events.send(FriendsEvent::Relationships(list)).unwrap();
        events.send(FriendsEvent::Status(status("f-kes", OnlineStatus::InGame, ActivityStatus::Normal, Some((3352, "UNO"))))).unwrap();
        while let Some(c) = commands.recv().await {
            let refresh = c == FriendsCommand::Refresh;
            self.commands.lock().unwrap().push(c);
            if refresh {
                return Ok(());
            }
        }
        Ok(())
    }
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn driver_publishes_friends_to_the_ui_and_forwards_presence() {
    let state = Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 3352));
    let provider = Arc::new(FakeProvider::default());
    friends::spawn(state.clone(), provider.clone());

    // A UI connected before sign-in: empty lists.
    let (client, server) = tokio::io::duplex(1 << 16);
    tokio::spawn(handle_control(server, state.clone()));
    let (r, mut w) = tokio::io::split(client);
    let mut lines = BufReader::new(r).lines();
    let mut event = async || -> DaemonEvent {
        daisy_ipc::from_line(&timeout(WAIT, lines.next_line()).await.expect("event").unwrap().unwrap()).unwrap()
    };
    match event().await {
        DaemonEvent::Snapshot { friends, requests, presence, .. } => {
            assert!(friends.is_empty() && requests.is_empty());
            assert_eq!(presence, PresenceStatus::Online);
        }
        e => panic!("{e:?}"),
    }
    // Picked before sign-in: the first connection initializes with it.
    w.write_all(daisy_ipc::to_line(&UiCommand::SetPresence { status: PresenceStatus::DoNotDisturb }).unwrap().as_bytes()).await.unwrap();
    wait_until("presence stored", || state.friends().presence() == PresenceStatus::DoNotDisturb).await;

    state.set_session(session("me"));
    let friends_ev = loop {
        match event().await {
            e @ DaemonEvent::FriendsUpdated { .. } => break e,
            DaemonEvent::SessionUpdated { .. } | DaemonEvent::Snapshot { .. } => {}
            e => panic!("{e:?}"),
        }
    };
    let DaemonEvent::FriendsUpdated { friends, requests } = friends_ev else { unreachable!() };
    assert_eq!(friends.len(), 1);
    assert_eq!(friends[0].display_name, "Kestrel_9");
    assert_eq!(friends[0].game, Some(FriendGame { product_id: 3352, name: Some("UNO".into()) }));
    assert_eq!(requests[0].display_name, "Corvid");
    assert_eq!(provider.runs.lock().unwrap()[0], ("me".to_owned(), ActivityStatus::Busy));

    // Presence while connected goes straight to the connection; Refresh reconnects and re-publishes.
    w.write_all(daisy_ipc::to_line(&UiCommand::SetPresence { status: PresenceStatus::Away }).unwrap().as_bytes()).await.unwrap();
    w.write_all(daisy_ipc::to_line(&UiCommand::RefreshFriends).unwrap().as_bytes()).await.unwrap();
    let DaemonEvent::FriendsUpdated { friends, .. } = event().await else { panic!("expected the refreshed list") };
    assert_eq!(friends.iter().map(|f| f.display_name.as_str()).collect::<Vec<_>>(), ["Kestrel_9", "Newcomer"]);
    assert_eq!(*provider.commands.lock().unwrap(), [FriendsCommand::SetActivity(ActivityStatus::Away), FriendsCommand::Refresh]);
    assert_eq!(provider.runs.lock().unwrap()[1].1, ActivityStatus::Away);

    w.write_all(daisy_ipc::to_line(&UiCommand::RequestSnapshot).unwrap().as_bytes()).await.unwrap();
    match event().await {
        DaemonEvent::Snapshot { friends, requests, presence, .. } => {
            assert_eq!(friends.len(), 2);
            assert_eq!(requests.len(), 1);
            assert_eq!(presence, PresenceStatus::Away);
        }
        e => panic!("{e:?}"),
    }
}

/// One demux connection the multi-connection peer served: what it saw and whether the client has closed it.
#[derive(Default)]
struct Conn {
    seen: Arc<Mutex<Seen>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

/// Like [`listen`], for any number of connections, one after another or at once.
async fn listen_many(conns: Arc<Mutex<Vec<Conn>>>) -> DmxClient {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            let c = Conn::default();
            let (seen, closed) = (c.seen.clone(), c.closed.clone());
            conns.lock().unwrap().push(c);
            tokio::spawn(async move {
                peer(s, seen, None).await;
                closed.store(true, std::sync::atomic::Ordering::SeqCst);
            });
        }
    });
    DmxClient::plaintext_for_tests("127.0.0.1", port).with_timeout(WAIT)
}

#[tokio::test]
async fn a_new_session_closes_the_old_demux_connection_before_the_new_one_is_used() {
    let conns = Arc::new(Mutex::new(Vec::<Conn>::new()));
    let state = Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 635));
    friends::spawn(state.clone(), Arc::new(DmxFriendsProvider::new(listen_many(conns.clone()).await)));

    state.set_session(session("me"));
    wait_until("the first connection's list", || state.friends().friends().len() == 3).await;
    let initialized = |i: usize| {
        let g = conns.lock().unwrap();
        g.get(i).is_some_and(|c| c.seen.lock().unwrap().requests.iter().any(|r| r.initialize.is_some()))
    };
    assert!(initialized(0));

    // Signed in again (e.g. another account): the driver drops the running connection. Its reader task must go with
    // it, or the old socket would stay open next to the new one (a `MultipleLogin` waiting to happen).
    state.set_session(AccountSession { ticket: "SECOND_TICKET".into(), ..session("me") });
    let closed = |i: usize| conns.lock().unwrap().get(i).is_some_and(|c| c.closed.load(std::sync::atomic::Ordering::SeqCst));
    wait_until("the old connection to close", || closed(0)).await;
    wait_until("the new connection to initialize", || initialized(1)).await;
    let still_up = !closed(1);
    let g = conns.lock().unwrap();
    let ticket = g[1].seen.lock().unwrap().requests.iter().find_map(|r| r.initialize.as_ref()?.ubi_ticket.clone());
    assert_eq!(ticket.as_deref(), Some("SECOND_TICKET"));
    assert!(still_up, "the new connection stays up");
    assert_eq!(g.len(), 2, "no third connection");
}

/// Initializes (unless `silent`), then sends a status every 50 ms until told to stop.
struct Chatty {
    silent: bool,
}

#[async_trait]
impl FriendsProvider for Chatty {
    async fn run(
        &self,
        _: &AccountSession,
        _: ActivityStatus,
        events: mpsc::UnboundedSender<FriendsEvent>,
        commands: &mut mpsc::UnboundedReceiver<FriendsCommand>,
    ) -> Result<(), DmxError> {
        if !self.silent {
            events.send(FriendsEvent::Relationships(vec![rel("f-kes", "Kestrel_9", Relation::Friends)])).unwrap();
        }
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        let mut online = false;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    online = !online;
                    if !self.silent {
                        let s = if online { OnlineStatus::Online } else { OnlineStatus::Offline };
                        let _ = events.send(FriendsEvent::Status(status("f-kes", s, ActivityStatus::Normal, None)));
                    }
                }
                _ = commands.recv() => return Ok(()),
            }
        }
    }
}

#[tokio::test]
async fn fetch_once_stops_at_its_limit_even_if_statuses_never_settle() {
    let started = std::time::Instant::now();
    let (friends, _) = fetch_once(&Chatty { silent: false }, &session("me"), Duration::from_millis(300), Duration::from_millis(600))
        .await
        .unwrap();
    assert_eq!(friends.len(), 1);
    assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());

    let r = fetch_once(&Chatty { silent: true }, &session("me"), Duration::from_millis(300), Duration::from_millis(600)).await;
    assert!(matches!(r, Err(DmxError::TimedOut(_))), "{r:?}");
}

/// Initializes, stays up for `up_for[n]` (run n), then is kicked.
struct Kicked {
    up_for: Vec<Duration>,
    starts: Mutex<Vec<tokio::time::Instant>>,
}

#[async_trait]
impl FriendsProvider for Kicked {
    async fn run(
        &self,
        _: &AccountSession,
        _: ActivityStatus,
        events: mpsc::UnboundedSender<FriendsEvent>,
        _: &mut mpsc::UnboundedReceiver<FriendsCommand>,
    ) -> Result<(), DmxError> {
        let n = {
            let mut s = self.starts.lock().unwrap();
            s.push(tokio::time::Instant::now());
            s.len() - 1
        };
        let _ = events.send(FriendsEvent::Relationships(vec![]));
        tokio::time::sleep(self.up_for.get(n).copied().unwrap_or_default()).await;
        Err(DmxError::Closed)
    }
}

#[tokio::test(start_paused = true)]
async fn back_off_only_starts_over_after_a_healthy_connection() {
    let state = Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 635));
    let s = Duration::from_secs;
    let kicked = Arc::new(Kicked { up_for: vec![s(0), s(0), s(0), s(31), s(0)], starts: Mutex::default() });
    friends::spawn(state.clone(), kicked.clone());
    state.set_session(session("me"));
    while kicked.starts.lock().unwrap().len() < 5 {
        tokio::time::sleep(s(1)).await;
    }
    let starts = kicked.starts.lock().unwrap().clone();
    let gaps: Vec<u64> = starts.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
    // Kicked right after initializing: 5, 10, 20 s (no reset). Up 31 s before the kick: back to 5 s after it.
    assert_eq!(gaps, [5, 10, 20, 31 + 5]);
}

#[test]
fn nothing_secret_reaches_the_control_pipe() {
    let mut book = FriendsBook::default();
    book.apply(FriendsEvent::Relationships(vec![rel("f", "Kestrel", Relation::Friends)]));
    let (friends, requests) = book.view();
    let line = daisy_ipc::to_line(&DaemonEvent::FriendsUpdated { friends, requests }).unwrap();
    assert!(!line.contains(TICKET) && !line.contains(SESSION_ID));
}
