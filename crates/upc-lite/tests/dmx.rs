//! The demux client against a scripted local peer (no network).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite};
use upc_lite::auth::AccountSession;
use upc_lite::dmx::*;
use upc_lite::framing::{read_frame, write_frame};

const LAUNCHER_TICKET: &str = "LAUNCHER_TICKET_SECRET";
const SESSION_ID: &str = "11111111-2222-3333-4444-555555555555";
const GAME_TICKET: &str = "eyJlbmMiOiJBMTI4Q0JD.GAME_TICKET_SECRET.sig";

fn session() -> AccountSession {
    AccountSession { ticket: LAUNCHER_TICKET.into(), session_id: SESSION_ID.into(), ..Default::default() }
}

#[derive(Clone, Copy, Default)]
struct Script {
    auth_success: u32,
    open_success: u32,
    /// Refuse the first ticket request with this result (the client then sends InitializeReq and retries).
    refuse_first_with: Option<u32>,
    /// Refuse every ticket request.
    always_refuse: bool,
    /// Close right after authentication.
    close_after_auth: bool,
}

impl Script {
    fn ok() -> Self {
        Self { auth_success: 1, open_success: 1, ..Default::default() }
    }
}

/// Everything the client sent, decoded.
#[derive(Default)]
struct Seen {
    raw: Vec<Vec<u8>>,
    ownership: Vec<OwnershipReq>,
    ownership_raw: Vec<Vec<u8>>,
}

const CONN: u32 = 2;

fn data_push(conn: u32, data: Vec<u8>) -> Downstream {
    Downstream { response: None, push: Some(Push { data: Some(DataMessage { connection_id: Some(conn), data: Some(data) }), client_version: None }) }
}

fn be32(m: &[u8]) -> Vec<u8> {
    let mut v = (m.len() as u32).to_be_bytes().to_vec();
    v.extend_from_slice(m);
    v
}

async fn send<S: AsyncWrite + Unpin, M: Message>(s: &mut S, m: &M) {
    write_frame(s, &m.encode_to_vec()).await.unwrap();
}

/// Plays dmx.upc.ubisoft.com.
async fn peer<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, script: Script, seen: Arc<Mutex<Seen>>) {
    let mut tickets_asked = 0;
    while let Ok(Some(frame)) = read_frame(&mut s).await {
        seen.lock().unwrap().raw.push(frame.clone());
        let up = Upstream::decode(frame.as_slice()).unwrap();
        if let Some(req) = up.request {
            let id = req.request_id;
            if req.authenticate.is_some() {
                // Noise first: a push for another connection and a response to some other request.
                send(&mut s, &data_push(99, be32(b"\x08\x01"))).await;
                send(&mut s, &Downstream { response: Some(Rsp { request_id: Some(77), ..Default::default() }), push: None }).await;
                let a = AuthenticateRsp { success: Some(script.auth_success) };
                send(&mut s, &Downstream { response: Some(Rsp { request_id: id, authenticate: Some(a), open_connection: None }), push: None }).await;
                if script.close_after_auth {
                    return;
                }
            } else if req.open_connection.is_some() {
                let o = OpenConnectionRsp { connection_id: Some(CONN), success: Some(script.open_success) };
                send(&mut s, &Downstream { response: Some(Rsp { request_id: id, authenticate: None, open_connection: Some(o) }), push: None }).await;
            }
        } else if let Some(Push { data: Some(d), .. }) = up.push {
            assert_eq!(d.connection_id, Some(CONN));
            let data = d.data.unwrap();
            let n = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
            assert_eq!(n + 4, data.len(), "one u32-BE framed ownership message per push");
            let inner = data[4..].to_vec();
            let req = OwnershipUpstream::decode(inner.as_slice()).unwrap().request.unwrap();
            {
                let mut g = seen.lock().unwrap();
                g.ownership.push(req.clone());
                g.ownership_raw.push(inner);
            }
            let rid = req.request_id;
            let reply = if req.initialize.is_some() {
                OwnershipRsp { request_id: rid, game_ticket: None }
            } else {
                tickets_asked += 1;
                let refuse = script.always_refuse || (tickets_asked == 1 && script.refuse_first_with.is_some());
                let r = if refuse {
                    GameTicketRsp { result: Some(script.refuse_first_with.unwrap_or(5)), ticket: None }
                } else {
                    GameTicketRsp { result: Some(1), ticket: Some(GAME_TICKET.into()) }
                };
                OwnershipRsp { request_id: rid, game_ticket: Some(r) }
            };
            // An unrelated ownership message first, then the reply split across two data pushes.
            let mut bytes = be32(&OwnershipDownstream { response: Some(OwnershipRsp { request_id: Some(500), game_ticket: None }) }.encode_to_vec());
            bytes.extend(be32(&OwnershipDownstream { response: Some(reply) }.encode_to_vec()));
            let cut = bytes.len() - 7;
            send(&mut s, &data_push(CONN, bytes[..cut].to_vec())).await;
            send(&mut s, &data_push(CONN, bytes[cut..].to_vec())).await;
        }
    }
}

async fn run(script: Script) -> (Result<GameTicket, DmxError>, Arc<Mutex<Seen>>) {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let seen = Arc::new(Mutex::new(Seen::default()));
    let p = tokio::spawn(peer(server, script, seen.clone()));
    let r = tokio::time::timeout(Duration::from_secs(10), fetch_game_ticket(&mut client, &session(), 1843)).await.expect("no hang");
    drop(client);
    p.await.unwrap();
    (r, seen)
}

#[tokio::test]
async fn fetches_the_game_ticket_like_the_launcher() {
    let (r, seen) = run(Script::ok()).await;
    assert_eq!(r.unwrap().as_str(), GAME_TICKET);
    let seen = seen.lock().unwrap();

    // 1. Client version push, byte for byte: 2 {4 {1: 13423}}.
    assert_eq!(seen.raw[0], [0x12, 0x05, 0x22, 0x03, 0x08, 0xef, 0x68]);
    // 2. Authenticate: 1 {1: 0, 2 {1 {3: ticket}, 2: "uplay_pc", 4: 0}} — the zeros are written explicitly.
    let auth = Upstream::decode(seen.raw[1].as_slice()).unwrap().request.unwrap();
    assert_eq!(auth.request_id, Some(0));
    let a = auth.authenticate.unwrap();
    assert_eq!(a.token.unwrap().ubi_ticket.as_deref(), Some(LAUNCHER_TICKET));
    assert_eq!((a.client_id.as_deref(), a.unknown4), (Some("uplay_pc"), Some(0)));
    assert!(seen.raw[1].starts_with(&[0x0a]) && seen.raw[1][2..4] == [0x08, 0x00], "request id 0 is explicit");
    // 3. Open ownership_service.
    let open = Upstream::decode(seen.raw[2].as_slice()).unwrap().request.unwrap();
    assert_eq!(open.request_id, Some(1));
    assert_eq!(open.open_connection.unwrap().service_name.as_deref(), Some("ownership_service"));
    // 4. One ticket request, no InitializeReq: 1 {1: id, 14 {1: 1843, 2: 0, 3: 1843}, 30: ticket, 31: session id}.
    assert_eq!(seen.ownership.len(), 1);
    let t = &seen.ownership[0];
    assert!(t.initialize.is_none());
    assert_eq!(t.game_ticket.clone().unwrap(), GameTicketReq { product_id: Some(1843), unknown2: Some(0), product_id_2: Some(1843) });
    assert_eq!((t.ubi_ticket.as_deref(), t.ubi_session_id.as_deref()), (Some(LAUNCHER_TICKET), Some(SESSION_ID)));
    // 14 {08 b3 0e 10 00 18 b3 0e}: the 0 is explicit, as captured.
    assert!(seen.ownership_raw[0].windows(10).any(|w| w == [0x72, 0x08, 0x08, 0xb3, 0x0e, 0x10, 0x00, 0x18, 0xb3, 0x0e]));
}

#[tokio::test]
async fn retries_after_initialize_when_refused() {
    let (r, seen) = run(Script { refuse_first_with: Some(3), ..Script::ok() }).await;
    assert_eq!(r.unwrap().as_str(), GAME_TICKET);
    let seen = seen.lock().unwrap();
    let kinds: Vec<_> = seen.ownership.iter().map(|o| (o.request_id, o.initialize.is_some(), o.game_ticket.is_some())).collect();
    assert_eq!(kinds, [(Some(1), false, true), (Some(2), true, false), (Some(3), false, true)]);
    // InitializeReq exactly as captured: 2 {2: 1, 3: 7, 5: 0}.
    assert_eq!(seen.ownership[1].initialize.clone().unwrap(), InitializeReq { unknown2: Some(1), unknown3: Some(7), unknown5: Some(0) });
}

#[tokio::test]
async fn reports_failures_without_leaking_tickets() {
    let cases = [
        (Script { always_refuse: true, refuse_first_with: Some(4), ..Script::ok() }, "result = Some(4)"),
        (Script { auth_success: 0, ..Script::ok() }, "rejected authentication"),
        (Script { open_success: 0, ..Script::ok() }, "refused to open ownership_service"),
        (Script { close_after_auth: true, ..Script::ok() }, "closed"),
    ];
    for (script, want) in cases {
        let err = run(script).await.0.unwrap_err();
        let text = format!("{err} {err:?}");
        assert!(text.contains(want), "{text}");
        for secret in [LAUNCHER_TICKET, SESSION_ID, "GAME_TICKET_SECRET"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

#[test]
fn debug_output_redacts_tickets() {
    let req = OwnershipReq { ubi_ticket: Some(LAUNCHER_TICKET.into()), ubi_session_id: Some(SESSION_ID.into()), ..Default::default() };
    let rsp = GameTicketRsp { result: Some(1), ticket: Some(GAME_TICKET.into()) };
    let auth = AuthenticateReq { token: Some(Token { ubi_ticket: Some(LAUNCHER_TICKET.into()) }), client_id: None, unknown4: None };
    let text = format!("{req:?} {rsp:?} {auth:?}");
    for secret in [LAUNCHER_TICKET, SESSION_ID, "GAME_TICKET_SECRET"] {
        assert!(!text.contains(secret), "{text}");
    }
}

#[tokio::test]
async fn client_over_tcp_and_timeout() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s2 = seen.clone();
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        peer(sock, Script::ok(), s2).await;
        // A second connection that never answers.
        let (_sock, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let client = DmxClient::plaintext_for_tests("127.0.0.1", port);
    let t = client.game_ticket(&session(), 1843).await.unwrap();
    assert_eq!(t.len(), GAME_TICKET.len());
    assert!(!format!("{t:?}").contains("GAME_TICKET_SECRET"));

    let slow = DmxClient::plaintext_for_tests("127.0.0.1", port).with_timeout(Duration::from_millis(200));
    assert!(matches!(slow.game_ticket(&session(), 1843).await, Err(DmxError::Timeout)));
}
