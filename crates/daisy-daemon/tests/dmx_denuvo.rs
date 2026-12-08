//! Denuvo activation through demux (`ownership_service` `GetOwnershipToken` + `denuvo_service`), checked against the
//! cold-cache UNO capture (`captures/uno-denuvo-cold.jsonl`, lines 50, 58, 85–88) and against a scripted local demux.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::dmx::*;
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::handler::{AppState, StubAvatarProvider};
use daisy_daemon::uplay_aux::{self, ActivateReq, ErrorType, GetBurnTicketReq, GetCachedOrFreshTokenReq, InitReq, OperationResult};
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream};
use tokio::time::timeout;

const UNO: u32 = 3352;
const LAUNCHER_TICKET: &str = "LAUNCHER_TICKET_SECRET";
const SESSION_ID: &str = "11111111-2222-3333-4444-555555555555";
const OWNERSHIP_TOKEN: &str = "eyJlbmMiOiJBMTI4Q0JD.OWNERSHIP_TOKEN_SECRET.sig";
const REQUEST_TOKEN: &[u8] = b"DENUVO_REQUEST_TOKEN_SECRET";
const GAME_TOKEN: &[u8] = b"DENUVO_GAME_TOKEN_SECRET";
const EXPIRATION: u64 = 1796412111;
const OWNERSHIP_CONN: u32 = 2;
const DENUVO_CONN: u32 = 3;

fn session() -> AccountSession {
    AccountSession { ticket: LAUNCHER_TICKET.into(), session_id: SESSION_ID.into(), ..Default::default() }
}

fn be32(m: &[u8]) -> Vec<u8> {
    let mut v = (m.len() as u32).to_be_bytes().to_vec();
    v.extend_from_slice(m);
    v
}

async fn send<S: AsyncWrite + Unpin>(s: &mut S, m: Downstream) {
    write_frame(s, &m.encode_to_vec()).await.unwrap();
}

fn data_push(conn: u32, data: Vec<u8>) -> Downstream {
    Downstream { response: None, push: Some(Push { data: Some(DataMessage { connection_id: Some(conn), data: Some(data) }), client_version: None, connection_closed: None }) }
}

// ───────────────────────────── the capture, field for field ─────────────────────────────
// The capture keeps structure and lengths, not secrets: placeholders of the captured lengths must encode to exactly the
// captured frame lengths (the `len` of each record is the demux frame payload, without its u32 prefix).

#[test]
fn open_denuvo_service_matches_l50_and_l58() {
    // L50 out (22 bytes): 1 {1: 3, 3 {2: "denuvo_service"}}.
    let open = Upstream {
        request: Some(Req { request_id: Some(3), authenticate: None, open_connection: Some(OpenConnectionReq { service_name: Some(DENUVO_SERVICE.into()) }) }),
        push: None,
    };
    assert_eq!(open.encode_to_vec(), b"\x0a\x14\x08\x03\x1a\x10\x12\x0edenuvo_service");
    // L58 in (10 bytes): 1 {1: 3, 3 {1: 3, 2: 1}}.
    let rsp = Downstream::decode(&b"\x0a\x08\x08\x03\x1a\x04\x08\x03\x10\x01"[..]).unwrap().response.unwrap();
    assert_eq!(rsp.request_id, Some(3));
    assert_eq!(rsp.open_connection, Some(OpenConnectionRsp { connection_id: Some(3), success: Some(1) }));
}

#[test]
fn get_ownership_token_matches_l85_and_l86() {
    // L85 out (3587 bytes): 2 {1 {1: 2, 2: be32(1 {1: 3, 28 {1: 3352}, 30: <jwe 3518>, 31: <uuid>})}}.
    let req = OwnershipReq {
        request_id: Some(3),
        ownership_token: Some(OwnershipTokenReq { product_id: Some(UNO) }),
        ubi_ticket: Some("t".repeat(3518)),
        ubi_session_id: Some(SESSION_ID.into()),
        ..Default::default()
    };
    let up = service_push(2, &OwnershipUpstream { request: Some(req.clone()) });
    assert_eq!(up.encode_to_vec().len(), 3587);
    let inner = OwnershipUpstream { request: Some(req) }.encode_to_vec();
    // Field 28 {1: 3352} right after the request id: e2 01 03 08 98 1a.
    assert_eq!(inner[3..11], [0x08, 0x03, 0xe2, 0x01, 0x03, 0x08, 0x98, 0x1a]);

    // L86 in (992 bytes): 2 {1 {1: 2, 2: be32(1 {1: 3, 27 {1: 1, 2: <jwe 957>, 3: 1796412111}})}}.
    let token = "o".repeat(957);
    let rsp = OwnershipRsp {
        request_id: Some(3),
        ownership_token: Some(OwnershipTokenRsp { result: Some(1), token: Some(token.clone()), expiration: Some(EXPIRATION) }),
        ..Default::default()
    };
    let down = data_push(2, be32(&OwnershipDownstream { response: Some(rsp) }.encode_to_vec()));
    let wire = down.encode_to_vec();
    assert_eq!(wire.len(), 992);
    let d = Downstream::decode(wire.as_slice()).unwrap().push.unwrap().data.unwrap().data.unwrap();
    let got = OwnershipDownstream::decode(&d[4..]).unwrap().response.unwrap().ownership_token.unwrap();
    assert_eq!((got.result, got.token.as_deref(), got.expiration), (Some(1), Some(token.as_str()), Some(EXPIRATION)));
}

#[test]
fn denuvo_game_token_matches_l87_and_l88() {
    // L87 out (2690 bytes): 2 {1 {1: 3, 2: be32(1 {1: 1, 2 {1: <jwe 957>, 2: <1704 bytes>}})}}.
    let req = DenuvoReq {
        request_id: Some(1),
        game_token: Some(DenuvoGameTokenReq { ownership_token: Some("o".repeat(957)), request_token: Some(vec![b'r'; 1704]) }),
    };
    let up = service_push(3, &DenuvoUpstream { request: Some(req) });
    assert_eq!(up.encode_to_vec().len(), 2690);

    // L88 in (2382 bytes): 2 {1 {1: 3, 2: be32(1 {1: 1, 3 {1: <2356 bytes>}})}}.
    let rsp = DenuvoRsp { request_id: Some(1), game_token: Some(DenuvoGameTokenRsp { game_token: Some(vec![b'g'; 2356]) }) };
    let wire = data_push(3, be32(&DenuvoDownstream { response: Some(rsp.clone()) }.encode_to_vec())).encode_to_vec();
    assert_eq!(wire.len(), 2382);
    let d = Downstream::decode(wire.as_slice()).unwrap().push.unwrap().data.unwrap().data.unwrap();
    assert_eq!(DenuvoDownstream::decode(&d[4..]).unwrap().response, Some(rsp));
}

#[test]
fn debug_output_redacts_denuvo_tokens() {
    let req = DenuvoGameTokenReq { ownership_token: Some(OWNERSHIP_TOKEN.into()), request_token: Some(REQUEST_TOKEN.to_vec()) };
    let rsp = DenuvoGameTokenRsp { game_token: Some(GAME_TOKEN.to_vec()) };
    let own = OwnershipTokenRsp { result: Some(1), token: Some(OWNERSHIP_TOKEN.into()), expiration: Some(EXPIRATION) };
    let text = format!("{req:?} {rsp:?} {own:?}");
    for secret in ["OWNERSHIP_TOKEN_SECRET", "DENUVO_REQUEST_TOKEN_SECRET", "DENUVO_GAME_TOKEN_SECRET"] {
        assert!(!text.contains(secret), "{text}");
    }
}

// ───────────────────────────── a scripted demux ─────────────────────────────

#[derive(Clone, Copy)]
struct Script {
    denuvo_open_success: u32,
    /// `GetOwnershipToken` answers this result, and no token unless it is 1.
    ownership_result: u32,
    /// `denuvo_service` answers without a game token.
    refuse_game_token: bool,
    /// Demux drops this connection (another sign-in with the account) with a `ConnectionClosedPush`, then goes silent
    /// without hanging up, as the real server did.
    kick: Option<Kick>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kick {
    /// Right after answering the game ticket, while the connection is parked.
    AfterTicket,
    /// Instead of answering the Denuvo request.
    OnDenuvo,
}

impl Script {
    fn ok() -> Self {
        Self { denuvo_open_success: 1, ownership_result: 1, refuse_game_token: false, kick: None }
    }
}

/// `Downstream {2: Push {2: ConnectionClosedPush {1: 2 (MultipleLogin)}}}`.
fn connection_closed() -> Downstream {
    Downstream { response: None, push: Some(Push { data: None, client_version: None, connection_closed: Some(vec![0x08, 0x02]) }) }
}

/// Read and ignore everything until the client hangs up.
async fn silent<S: AsyncRead + Unpin>(mut s: S) {
    while let Ok(Some(_)) = read_frame(&mut s).await {}
}

#[derive(Debug, PartialEq)]
enum Sent {
    Version,
    Auth(Option<u32>),
    Open(Option<u32>, String),
    Ownership(OwnershipReq),
    Denuvo(DenuvoReq),
}

#[derive(Default)]
struct Seen {
    sent: Vec<Sent>,
    /// Raw service payloads (inside the u32 prefix), per connection.
    service_raw: Vec<(u32, Vec<u8>)>,
}

/// Plays dmx.upc.ubisoft.com for one Denuvo activation.
async fn peer<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, script: Script, seen: Arc<Mutex<Seen>>) {
    while let Ok(Some(frame)) = read_frame(&mut s).await {
        let up = Upstream::decode(frame.as_slice()).unwrap();
        if let Some(req) = up.request {
            let id = req.request_id;
            if req.authenticate.is_some() {
                seen.lock().unwrap().sent.push(Sent::Auth(id));
                let a = AuthenticateRsp { success: Some(1) };
                send(&mut s, Downstream { response: Some(Rsp { request_id: id, authenticate: Some(a), open_connection: None }), push: None }).await;
            } else if let Some(o) = req.open_connection {
                let name = o.service_name.unwrap_or_default();
                let (conn, success) = match name.as_str() {
                    OWNERSHIP_SERVICE => (OWNERSHIP_CONN, 1),
                    DENUVO_SERVICE => (DENUVO_CONN, script.denuvo_open_success),
                    other => panic!("unexpected service {other}"),
                };
                seen.lock().unwrap().sent.push(Sent::Open(id, name));
                let o = OpenConnectionRsp { connection_id: Some(conn), success: Some(success) };
                send(&mut s, Downstream { response: Some(Rsp { request_id: id, authenticate: None, open_connection: Some(o) }), push: None }).await;
            }
            continue;
        }
        let Some(push) = up.push else { continue };
        if push.client_version.is_some() {
            seen.lock().unwrap().sent.push(Sent::Version);
            continue;
        }
        let d = push.data.unwrap();
        let conn = d.connection_id.unwrap();
        let data = d.data.unwrap();
        assert_eq!(u32::from_be_bytes(data[..4].try_into().unwrap()) as usize + 4, data.len(), "one framed message per push");
        let inner = data[4..].to_vec();
        seen.lock().unwrap().service_raw.push((conn, inner.clone()));
        if conn == OWNERSHIP_CONN {
            let req = OwnershipUpstream::decode(inner.as_slice()).unwrap().request.unwrap();
            seen.lock().unwrap().sent.push(Sent::Ownership(req.clone()));
            let rsp = if req.initialize.is_some() {
                OwnershipRsp { request_id: req.request_id, initialize: Some(InitializeRsp { result: Some(1), owned_games: None }), ..Default::default() }
            } else if req.game_ticket.is_some() {
                let t = GameTicketRsp { result: Some(1), ticket: Some("GAME_TICKET".into()) };
                OwnershipRsp { request_id: req.request_id, game_ticket: Some(t), ..Default::default() }
            } else {
                let ok = script.ownership_result == 1;
                let t = OwnershipTokenRsp {
                    result: Some(script.ownership_result),
                    token: ok.then(|| OWNERSHIP_TOKEN.into()),
                    expiration: ok.then_some(EXPIRATION),
                };
                OwnershipRsp { request_id: req.request_id, ownership_token: Some(t), ..Default::default() }
            };
            let ticket = rsp.game_ticket.is_some();
            let bytes = be32(&OwnershipDownstream { response: Some(rsp) }.encode_to_vec());
            send(&mut s, data_push(OWNERSHIP_CONN, bytes)).await;
            if ticket && script.kick == Some(Kick::AfterTicket) {
                send(&mut s, connection_closed()).await;
                return silent(s).await;
            }
        } else {
            assert_eq!(conn, DENUVO_CONN);
            let req = DenuvoUpstream::decode(inner.as_slice()).unwrap().request.unwrap();
            seen.lock().unwrap().sent.push(Sent::Denuvo(req.clone()));
            if script.kick == Some(Kick::OnDenuvo) {
                send(&mut s, connection_closed()).await;
                return silent(s).await;
            }
            let token = (!script.refuse_game_token).then(|| GAME_TOKEN.to_vec());
            let rsp = DenuvoRsp { request_id: req.request_id, game_token: Some(DenuvoGameTokenRsp { game_token: token }) };
            // Noise first: an ownership message nobody asked for, then the answer split over two pushes, with an
            // unrelated denuvo message in front of it.
            send(&mut s, data_push(OWNERSHIP_CONN, be32(b"\x0a\x02\x08\x63"))).await;
            let mut bytes = be32(&DenuvoDownstream { response: Some(DenuvoRsp { request_id: Some(77), game_token: None }) }.encode_to_vec());
            bytes.extend(be32(&DenuvoDownstream { response: Some(rsp) }.encode_to_vec()));
            let (a, b) = bytes.split_at(bytes.len() / 2);
            send(&mut s, data_push(DENUVO_CONN, a.to_vec())).await;
            send(&mut s, data_push(DENUVO_CONN, b.to_vec())).await;
        }
    }
}

async fn activate(script: Script) -> (Result<Vec<u8>, DmxError>, Arc<Mutex<Seen>>, Progress) {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let seen = Arc::new(Mutex::new(Seen::default()));
    let p = tokio::spawn(peer(server, script, seen.clone()));
    let progress = Progress::new();
    let r = timeout(Duration::from_secs(10), fetch_denuvo_token(&mut client, &session(), UNO, REQUEST_TOKEN, &progress)).await.expect("no hang");
    drop(client);
    p.await.unwrap();
    (r, seen, progress)
}

#[tokio::test]
async fn fetches_the_denuvo_game_token_like_the_launcher() {
    let (r, seen, progress) = activate(Script::ok()).await;
    assert_eq!(r.unwrap(), GAME_TOKEN);
    assert_eq!(progress.last(), step::GAME_TOKEN);
    let seen = seen.lock().unwrap();
    let ownership_token = |req| OwnershipReq {
        request_id: Some(2),
        ownership_token: Some(OwnershipTokenReq { product_id: Some(UNO) }),
        ubi_ticket: Some(LAUNCHER_TICKET.into()),
        ubi_session_id: Some(SESSION_ID.into()),
        ..req
    };
    let init = OwnershipReq {
        request_id: Some(1),
        initialize: Some(InitializeReq { unknown2: Some(1), unknown3: Some(7), unknown5: Some(0) }),
        ..Default::default()
    };
    let denuvo = DenuvoReq {
        request_id: Some(1),
        game_token: Some(DenuvoGameTokenReq { ownership_token: Some(OWNERSHIP_TOKEN.into()), request_token: Some(REQUEST_TOKEN.to_vec()) }),
    };
    assert_eq!(
        seen.sent,
        [
            Sent::Version,
            Sent::Auth(Some(0)),
            Sent::Open(Some(1), OWNERSHIP_SERVICE.into()),
            Sent::Open(Some(2), DENUVO_SERVICE.into()),
            Sent::Ownership(init),
            Sent::Ownership(ownership_token(OwnershipReq::default())),
            Sent::Denuvo(denuvo),
        ]
    );
    // The denuvo request byte for byte: 1 {1: 1, 2 {1: <ownership token>, 2: <request token>}}.
    let (conn, raw) = seen.service_raw.last().unwrap();
    assert_eq!(*conn, DENUVO_CONN);
    let mut body = vec![0x0a, OWNERSHIP_TOKEN.len() as u8];
    body.extend_from_slice(OWNERSHIP_TOKEN.as_bytes());
    body.extend([0x12, REQUEST_TOKEN.len() as u8]);
    body.extend_from_slice(REQUEST_TOKEN);
    let mut req = vec![0x08, 0x01, 0x12, body.len() as u8];
    req.extend(body);
    let mut want = vec![0x0a, req.len() as u8];
    want.extend(req);
    assert_eq!(raw, &want);
}

#[tokio::test]
async fn reports_refusals_without_leaking_tokens() {
    let cases = [
        (Script { ownership_result: 4, ..Script::ok() }, "refused the ownership token (result = Some(4))", step::INIT, ErrorType::NoOwnership),
        (Script { refuse_game_token: true, ..Script::ok() }, "denuvo_service answered without a game token", step::OWNERSHIP_TOKEN, ErrorType::ActivationFailed),
        (Script { denuvo_open_success: 0, ..Script::ok() }, "refused to open denuvo_service", step::OPEN, ErrorType::InternalServerError),
    ];
    for (script, want, last, code) in cases {
        let (r, _, progress) = activate(script).await;
        let err = r.unwrap_err();
        let text = format!("{err} {err:?}");
        assert!(text.contains(want), "{text}");
        assert_eq!(progress.last(), last, "{text}");
        assert_eq!(activation_error(&err), uplay_aux::ActivationError::new(OperationResult::ConnectionError, Some(code)));
        for secret in [LAUNCHER_TICKET, SESSION_ID, "OWNERSHIP_TOKEN_SECRET", "DENUVO_REQUEST_TOKEN_SECRET", "DENUVO_GAME_TOKEN_SECRET"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

// ───────────────────────────── end to end: uplay_aux pipe → DmxDenuvoProvider → demux ─────────────────────────────

struct NoAuth;

#[async_trait]
impl AuthProvider for NoAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

async fn aux_call(io: &mut DuplexStream, req: uplay_aux::Req) -> uplay_aux::Rsp {
    write_frame(io, &req.encode_to_vec()).await.unwrap();
    let f = timeout(Duration::from_secs(10), read_frame(io)).await.expect("reply timed out").unwrap().expect("pipe closed");
    uplay_aux::Rsp::decode(f.as_slice()).unwrap()
}

fn token_req(id: u32) -> uplay_aux::Req {
    let t = GetCachedOrFreshTokenReq { request_token: REQUEST_TOKEN.to_vec(), secure_dlc_enabled: false };
    uplay_aux::Req { request_id: Some(id), init_req: None, activate_req: Some(ActivateReq { get_cached_or_fresh_token_req: Some(t), ..Default::default() }) }
}

#[tokio::test(flavor = "multi_thread")]
async fn uplay_aux_token_request_is_answered_from_demux() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s2 = seen.clone();
    let accepts = Arc::new(Mutex::new(0u32));
    let a2 = accepts.clone();
    tokio::spawn(async move {
        loop {
            let (sock, _) = listener.accept().await.unwrap();
            *a2.lock().unwrap() += 1;
            peer(sock, Script::ok(), s2.clone()).await;
        }
    });
    let provider = DmxDenuvoProvider::new(DmxClient::plaintext_for_tests("127.0.0.1", port));
    let state = Arc::new(
        AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), UNO).with_denuvo(Arc::new(provider)).with_session(session()),
    );
    let (mut dll, server) = tokio::io::duplex(1 << 16);
    tokio::spawn(uplay_aux::handle_uplay_aux(server, state));

    let init = aux_call(&mut dll, uplay_aux::Req { request_id: Some(1), init_req: Some(InitReq { uplay_id: UNO, dev_args: None }), activate_req: None }).await;
    assert_eq!(init.init_rsp.unwrap().result, uplay_aux::InitResult::Success as i32);

    let rsp = aux_call(&mut dll, token_req(2)).await;
    assert_eq!(rsp.request_id, Some(2));
    let t = rsp.activate_rsp.unwrap().get_cached_or_fresh_token_rsp.expect("GetCachedOrFreshTokenRsp");
    assert_eq!(t.result, OperationResult::Ok as i32);
    assert_eq!(t.error_code, None);
    assert_eq!(t.game_token.as_deref(), Some(GAME_TOKEN));
    assert_eq!(t.ownership_list, None);
    {
        let seen = seen.lock().unwrap();
        let denuvo = seen.sent.iter().find_map(|s| match s { Sent::Denuvo(d) => Some(d.clone()), _ => None }).expect("denuvo request");
        let g = denuvo.game_token.unwrap();
        assert_eq!((g.ownership_token.as_deref(), g.request_token.as_deref()), (Some(OWNERSHIP_TOKEN), Some(REQUEST_TOKEN)));
    }

    // Same request again: served from the cache, no second demux connection.
    let t = aux_call(&mut dll, token_req(3)).await.activate_rsp.unwrap().get_cached_or_fresh_token_rsp.unwrap();
    assert_eq!(t.game_token.as_deref(), Some(GAME_TOKEN));
    assert_eq!(*accepts.lock().unwrap(), 1);

    // Burn tickets were never captured: reported as a failed activation, without touching demux.
    let b = uplay_aux::Req {
        request_id: Some(4),
        init_req: None,
        activate_req: Some(ActivateReq { get_burn_ticket_req: Some(GetBurnTicketReq { request_token: REQUEST_TOKEN.to_vec() }), ..Default::default() }),
    };
    let b = aux_call(&mut dll, b).await.activate_rsp.unwrap().get_burn_ticket_rsp.unwrap();
    assert_eq!((b.result, b.error_code), (OperationResult::ConnectionError as i32, Some(ErrorType::ActivationFailed as u32)));
    assert_eq!(*accepts.lock().unwrap(), 1);
}

#[tokio::test]
async fn provider_without_a_session_reports_offline() {
    let provider = DmxDenuvoProvider::new(DmxClient::plaintext_for_tests("127.0.0.1", 1));
    let req = uplay_aux::TokenRequest { uplay_id: UNO, request_token: REQUEST_TOKEN.to_vec(), secure_dlc_enabled: false, session: None };
    use uplay_aux::DenuvoProvider;
    assert_eq!(provider.game_token(&req).await.unwrap_err(), uplay_aux::ActivationError::OFFLINE);
}

#[tokio::test]
async fn unreachable_demux_reports_no_online_connection() {
    // Bind then drop, so nothing listens on the port.
    let port = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let provider = DmxDenuvoProvider::new(DmxClient::plaintext_for_tests("127.0.0.1", port).with_timeout(Duration::from_secs(5)));
    let req = uplay_aux::TokenRequest { uplay_id: UNO, request_token: REQUEST_TOKEN.to_vec(), secure_dlc_enabled: false, session: Some(session()) };
    use uplay_aux::DenuvoProvider;
    let e = provider.game_token(&req).await.unwrap_err();
    assert_eq!(e, uplay_aux::ActivationError::new(OperationResult::ConnectionError, Some(ErrorType::NoOnlineConnection)));
}

// ───────────────────────────── a launch reusing the game-ticket connection ─────────────────────────────

/// A local demux that counts connections; `drop_after_ticket` closes each connection once it has sent the game ticket.
async fn counting_demux(drop_after_ticket: bool) -> (u16, Arc<Mutex<u32>>, Arc<Mutex<Seen>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepts, seen) = (Arc::new(Mutex::new(0u32)), Arc::new(Mutex::new(Seen::default())));
    let (a2, s2) = (accepts.clone(), seen.clone());
    tokio::spawn(async move {
        loop {
            let (sock, _) = listener.accept().await.unwrap();
            *a2.lock().unwrap() += 1;
            let s3 = s2.clone();
            if drop_after_ticket {
                // Serve until the game ticket has been answered, then hang up.
                tokio::spawn(async move {
                    let _ = timeout(Duration::from_millis(300), peer(sock, Script::ok(), s3)).await;
                });
            } else {
                tokio::spawn(peer(sock, Script::ok(), s3));
            }
        }
    });
    (port, accepts, seen)
}

fn token_request(session: AccountSession) -> uplay_aux::TokenRequest {
    uplay_aux::TokenRequest { uplay_id: UNO, request_token: REQUEST_TOKEN.to_vec(), secure_dlc_enabled: false, session: Some(session) }
}

#[tokio::test(flavor = "multi_thread")]
async fn denuvo_activation_reuses_the_game_ticket_connection() {
    use uplay_aux::DenuvoProvider;
    let (port, accepts, seen) = counting_demux(false).await;
    let demux = Arc::new(WarmDemux::new(DmxClient::plaintext_for_tests("127.0.0.1", port)));
    let ticket = demux.game_ticket(&session(), &SteamTickets::default(), UNO).await.unwrap();
    assert_eq!(ticket.as_str(), "GAME_TICKET");

    let provider = DmxDenuvoProvider::warm(demux.clone());
    for _ in 0..2 {
        let t = provider.game_token(&token_request(session())).await.unwrap();
        assert_eq!(t.game_token, GAME_TOKEN);
    }
    assert_eq!(*accepts.lock().unwrap(), 1, "one connection for the ticket and both activations");
    let seen = seen.lock().unwrap();
    let kinds: Vec<String> = seen
        .sent
        .iter()
        .map(|s| match s {
            Sent::Version => "version".into(),
            Sent::Auth(id) => format!("auth {id:?}"),
            Sent::Open(id, name) => format!("open {id:?} {name}"),
            Sent::Ownership(r) if r.initialize.is_some() => format!("init {:?}", r.request_id),
            Sent::Ownership(r) if r.game_ticket.is_some() => format!("ticket {:?}", r.request_id),
            Sent::Ownership(r) => format!("ownership token {:?}", r.request_id),
            Sent::Denuvo(r) => format!("denuvo {:?}", r.request_id),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "version",
            "auth Some(0)",
            "open Some(1) ownership_service",
            "init Some(1)",
            "ticket Some(2)",
            "ownership token Some(3)",
            "open Some(2) denuvo_service",
            "denuvo Some(1)",
            "ownership token Some(4)",
            "denuvo Some(2)",
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dead_or_foreign_warm_connection_falls_back_to_a_fresh_one() {
    use uplay_aux::DenuvoProvider;
    // The server hangs up after the ticket: activation notices and opens a new connection.
    let (port, accepts, _) = counting_demux(true).await;
    let demux = Arc::new(WarmDemux::new(DmxClient::plaintext_for_tests("127.0.0.1", port)));
    demux.game_ticket(&session(), &SteamTickets::default(), UNO).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let provider = DmxDenuvoProvider::warm(demux.clone());
    assert_eq!(provider.game_token(&token_request(session())).await.unwrap().game_token, GAME_TOKEN);
    assert_eq!(*accepts.lock().unwrap(), 2);

    // A connection signed in with another ticket is never used for this session.
    let (port, accepts, _) = counting_demux(false).await;
    let demux = Arc::new(WarmDemux::new(DmxClient::plaintext_for_tests("127.0.0.1", port)));
    demux.game_ticket(&session(), &SteamTickets::default(), UNO).await.unwrap();
    let other = AccountSession { ticket: "OTHER_TICKET".into(), ..session() };
    assert_eq!(DmxDenuvoProvider::warm(demux).game_token(&token_request(other)).await.unwrap().game_token, GAME_TOKEN);
    assert_eq!(*accepts.lock().unwrap(), 2, "a fresh connection for the other sign-in");
}

/// Demux whose first connection is dropped with a `ConnectionClosedPush` (`kick`); later ones behave.
async fn kicking_demux(kick: Kick) -> (u16, Arc<Mutex<u32>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(Mutex::new(0u32));
    let a2 = accepts.clone();
    tokio::spawn(async move {
        loop {
            let (sock, _) = listener.accept().await.unwrap();
            let n = {
                let mut a = a2.lock().unwrap();
                *a += 1;
                *a
            };
            let script = Script { kick: (n == 1).then_some(kick), ..Script::ok() };
            tokio::spawn(peer(sock, script, Arc::new(Mutex::new(Seen::default()))));
        }
    });
    (port, accepts)
}

/// Demux keeps one live connection per account: when another sign-in drops the parked connection, the Denuvo
/// activation moves to a fresh connection at once instead of waiting out `WARM_STEP_TIMEOUT` on a silent socket.
#[tokio::test(flavor = "multi_thread")]
async fn a_warm_connection_closed_by_demux_falls_back_without_waiting() {
    use uplay_aux::DenuvoProvider;
    for kick in [Kick::AfterTicket, Kick::OnDenuvo] {
        let (port, accepts) = kicking_demux(kick).await;
        let demux = Arc::new(WarmDemux::new(DmxClient::plaintext_for_tests("127.0.0.1", port)));
        demux.game_ticket(&session(), &SteamTickets::default(), UNO).await.unwrap();
        // Let the close push arrive while the connection is parked.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = std::time::Instant::now();
        let t = DmxDenuvoProvider::warm(demux).game_token(&token_request(session())).await.unwrap();
        assert_eq!(t.game_token, GAME_TOKEN);
        assert_eq!(*accepts.lock().unwrap(), 2, "a fresh connection");
        assert!(started.elapsed() < Duration::from_secs(2), "no step timeout: {:?}", started.elapsed());
    }
}
