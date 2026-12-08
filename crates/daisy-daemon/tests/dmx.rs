//! The demux client against a scripted local peer (no network).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite};
use daisy_daemon::auth::{AccountSession, SteamTickets};
use daisy_daemon::dmx::*;
use daisy_daemon::framing::{read_frame, write_frame};

const LAUNCHER_TICKET: &str = "LAUNCHER_TICKET_SECRET";
const SESSION_ID: &str = "11111111-2222-3333-4444-555555555555";
const GAME_TICKET: &str = "eyJlbmMiOiJBMTI4Q0JD.GAME_TICKET_SECRET.sig";
const STEAM_TICKET: &str = "STEAM_227_SECRET";
const STEAM_HEX: &str = "beefSTEAM229SECRET";
const STEAM_ID: &str = "76561190000000000";

fn session() -> AccountSession {
    AccountSession { ticket: LAUNCHER_TICKET.into(), session_id: SESSION_ID.into(), ..Default::default() }
}

fn steam() -> SteamTickets {
    SteamTickets {
        steam_id: STEAM_ID.into(),
        app_id: 359550,
        ticket: None,
        ticket_b64: Some(STEAM_TICKET.into()),
        session_ticket_hex: Some(STEAM_HEX.into()),
    }
}

#[derive(Clone, Copy)]
struct Script {
    auth_success: u32,
    open_success: u32,
    /// Answer the ticket request with this result and no ticket.
    refuse_ticket: Option<u32>,
    /// Close right after authentication.
    close_after_auth: bool,
    /// Never answer InitializeReq.
    stall_on_init: bool,
    /// Send a real owned-games list (product 1843 configured with this app id) instead of an opaque blob.
    owned_app_id: Option<&'static str>,
}

impl Script {
    fn ok() -> Self {
        Self { auth_success: 1, open_success: 1, refuse_ticket: None, close_after_auth: false, stall_on_init: false, owned_app_id: None }
    }
}

/// Everything the client sent, decoded.
#[derive(Default)]
struct Seen {
    raw: Vec<Vec<u8>>,
    ownership: Vec<OwnershipReq>,
    ownership_raw: Vec<Vec<u8>>,
}

impl Seen {
    /// `(request id, kind)` for every ownership request, in order.
    fn kinds(&self) -> Vec<(Option<u32>, &'static str)> {
        self.ownership
            .iter()
            .map(|o| {
                let kind = match (&o.initialize, &o.steam_ownership, &o.game_ticket) {
                    (Some(_), None, None) => "init",
                    (None, Some(_), None) => "steam",
                    (None, None, Some(_)) => "ticket",
                    _ => "mixed",
                };
                (o.request_id, kind)
            })
            .collect()
    }
}

const CONN: u32 = 2;

fn data_push(conn: u32, data: Vec<u8>) -> Downstream {
    Downstream { response: None, push: Some(Push { data: Some(DataMessage { connection_id: Some(conn), data: Some(data) }), client_version: None, connection_closed: None }) }
}

fn be32(m: &[u8]) -> Vec<u8> {
    let mut v = (m.len() as u32).to_be_bytes().to_vec();
    v.extend_from_slice(m);
    v
}

async fn send<S: AsyncWrite + Unpin, M: Message>(s: &mut S, m: &M) {
    write_frame(s, &m.encode_to_vec()).await.unwrap();
}

/// Appends a length-delimited field (`key` already encoded as one byte).
fn ld(key: u8, body: &[u8], out: &mut Vec<u8>) {
    out.push(key);
    prost::encoding::encode_varint(body.len() as u64, out);
    out.extend_from_slice(body);
}

/// `1 {1: rid, 2 {1: 1, 2: <owned games>}}`, with a ≈140 KB owned-games blob like the real one; or, with `app_id`, a
/// decodable list in which product 1843's configuration names that app id.
fn initialize_reply(rid: Option<u32>, app_id: Option<&str>) -> Vec<u8> {
    let owned = match app_id {
        None => vec![0x5a; 140_000],
        Some(id) => {
            let game = |product: u32, config: String| OwnedGame {
                product_id: Some(product),
                configuration: Some(config.into_bytes()),
                uuid30: Some(b"11111111-2222-4333-8444-555555555555".to_vec()),
                ..Default::default()
            };
            let games = (5000..5300).map(|p| game(p, format!("root:
  name: l1
  app_id: 99999999-8888-4777-8666-{p:012}
")));
            let games = games.chain([game(1843, format!("version: 2.0
root:
  name: l1
  app_id: {id}
"))]).collect();
            OwnedGames { games }.encode_to_vec()
        }
    };
    let mut init = vec![0x08, 0x01];
    ld(0x12, &owned, &mut init);
    let mut rsp = vec![0x08];
    prost::encoding::encode_varint(u64::from(rid.unwrap_or(0)), &mut rsp);
    ld(0x12, &init, &mut rsp);
    let mut out = Vec::new();
    ld(0x0a, &rsp, &mut out);
    out
}

/// Plays dmx.upc.ubisoft.com.
async fn peer<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, script: Script, seen: Arc<Mutex<Seen>>) {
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
            let initialized = seen.lock().unwrap().ownership.iter().any(|o| o.initialize.is_some());
            {
                let mut g = seen.lock().unwrap();
                g.ownership.push(req.clone());
                g.ownership_raw.push(inner);
            }
            let rid = req.request_id;
            let reply = if req.initialize.is_some() {
                if script.stall_on_init {
                    continue;
                }
                initialize_reply(rid, script.owned_app_id)
            } else if req.steam_ownership.is_some() {
                let r = OwnershipRsp { request_id: rid, steam_ownership: Some(ResultRsp { result: Some(1) }), ..Default::default() };
                OwnershipDownstream { response: Some(r) }.encode_to_vec()
            } else {
                // Like the real server (we think): no ticket before Initialize.
                assert!(initialized, "ticket requested before InitializeReq");
                let r = match script.refuse_ticket {
                    Some(code) => GameTicketRsp { result: Some(code), ticket: None },
                    None => GameTicketRsp { result: Some(1), ticket: Some(GAME_TICKET.into()) },
                };
                OwnershipDownstream { response: Some(OwnershipRsp { request_id: rid, game_ticket: Some(r), ..Default::default() }) }.encode_to_vec()
            };
            // An unrelated ownership message first, then the reply split across pushes.
            let mut bytes = be32(&OwnershipDownstream { response: Some(OwnershipRsp { request_id: Some(500), ..Default::default() }) }.encode_to_vec());
            bytes.extend(be32(&reply));
            for chunk in bytes.chunks(bytes.len() / 3 + 1) {
                send(&mut s, &data_push(CONN, chunk.to_vec())).await;
            }
        }
    }
}

async fn run_with(script: Script, steam: SteamTickets) -> (Result<GameTicket, DmxError>, Arc<Mutex<Seen>>, Progress) {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let seen = Arc::new(Mutex::new(Seen::default()));
    let p = tokio::spawn(peer(server, script, seen.clone()));
    let progress = Progress::new();
    let r = tokio::time::timeout(Duration::from_secs(10), fetch_game_ticket(&mut client, &session(), &steam, 1843, &progress))
        .await
        .expect("no hang");
    drop(client);
    p.await.unwrap();
    (r, seen, progress)
}

async fn run(script: Script) -> (Result<GameTicket, DmxError>, Arc<Mutex<Seen>>, Progress) {
    run_with(script, steam()).await
}

#[tokio::test]
async fn fetches_the_game_ticket_like_the_launcher() {
    let (r, seen, progress) = run(Script::ok()).await;
    assert_eq!(r.unwrap().as_str(), GAME_TICKET);
    assert_eq!(progress.last(), step::TICKET);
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
    assert!(seen.raw[1].ends_with(b"\x12\x08uplay_pc\x20\x00"));
    // 3. Open ownership_service: 1 {1: 1, 3 {2: "ownership_service"}}.
    assert_eq!(seen.raw[2], b"\x0a\x17\x08\x01\x1a\x13\x12\x11ownership_service");

    // 4. Ownership, in the real launcher's order and with its request ids.
    assert_eq!(seen.kinds(), [(Some(1), "init"), (Some(2), "steam"), (Some(3), "ticket")]);
    // InitializeReq exactly as captured: 1 {1: 1, 2 {2: 1, 3: 7, 5: 0}}.
    assert_eq!(seen.ownership_raw[0], [0x0a, 0x0a, 0x08, 0x01, 0x12, 0x06, 0x10, 0x01, 0x18, 0x07, 0x28, 0x00]);
    // Steam proof: 19 {1: 22.7 ticket, 2: 0, 3 {1: 359550, 2: 22.9 hex, 3: SteamID}}, 30, 31.
    let st = &seen.ownership[1];
    let proof = st.steam_ownership.clone().unwrap();
    assert_eq!((proof.steam_ticket.as_deref(), proof.unknown2), (Some(STEAM_TICKET), Some(0)));
    let p = proof.steam.unwrap();
    assert_eq!((p.app_id, p.session_ticket_hex.as_deref(), p.steam_id.as_deref()), (Some(359550), Some(STEAM_HEX), Some(STEAM_ID)));
    assert_eq!((st.ubi_ticket.as_deref(), st.ubi_session_id.as_deref()), (Some(LAUNCHER_TICKET), Some(SESSION_ID)));
    assert!(seen.ownership_raw[1].windows(2).any(|w| w == [0x9a, 0x01]), "field 19, length-delimited");
    // Ticket: 1 {1: 3, 14 {1: 1843, 2: 0, 3: 1843}, 30: ticket, 31: session id}.
    let t = &seen.ownership[2];
    assert_eq!(t.game_ticket.clone().unwrap(), GameTicketReq { product_id: Some(1843), unknown2: Some(0), product_id_2: Some(1843) });
    assert_eq!((t.ubi_ticket.as_deref(), t.ubi_session_id.as_deref()), (Some(LAUNCHER_TICKET), Some(SESSION_ID)));
    assert!(seen.ownership_raw[2].windows(10).any(|w| w == [0x72, 0x08, 0x08, 0xb3, 0x0e, 0x10, 0x00, 0x18, 0xb3, 0x0e]));
}

#[tokio::test]
async fn the_game_ticket_carries_the_app_id_from_the_owned_games_list() {
    const SIEGE_APP: &str = "e3d5ea9e-50bd-43b7-88bf-39794f4e3d40";
    let (r, _, _) = run(Script { owned_app_id: Some(SIEGE_APP), ..Script::ok() }).await;
    let t = r.unwrap();
    assert_eq!((t.as_str(), t.app_id()), (GAME_TICKET, Some(SIEGE_APP)));
    // An owned-games list we can't read costs the app id, never the ticket.
    let (r, _, _) = run(Script::ok()).await;
    assert_eq!(r.unwrap().app_id(), None);
}

#[tokio::test]
async fn skips_the_steam_step_without_a_steam_proof() {
    for steam in [SteamTickets::default(), SteamTickets { session_ticket_hex: None, ..steam() }] {
        let (r, seen, _) = run_with(Script::ok(), steam).await;
        assert_eq!(r.unwrap().as_str(), GAME_TICKET);
        assert_eq!(seen.lock().unwrap().kinds(), [(Some(1), "init"), (Some(3), "ticket")]);
    }
}

#[tokio::test]
async fn reports_failures_without_leaking_tickets() {
    let cases = [
        (Script { refuse_ticket: Some(4), ..Script::ok() }, "result = Some(4)", step::STEAM),
        (Script { auth_success: 0, ..Script::ok() }, "rejected authentication", step::NONE),
        (Script { open_success: 0, ..Script::ok() }, "refused to open ownership_service", step::AUTH),
        (Script { close_after_auth: true, ..Script::ok() }, "closed", step::AUTH),
    ];
    for (script, want, last) in cases {
        let (r, _, progress) = run(script).await;
        let err = r.unwrap_err();
        let text = format!("{err} {err:?}");
        assert!(text.contains(want), "{text}");
        assert_eq!(progress.last(), last, "{text}");
        for secret in [LAUNCHER_TICKET, SESSION_ID, "GAME_TICKET_SECRET", STEAM_TICKET, STEAM_HEX] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

#[test]
fn debug_output_redacts_tickets() {
    let proof = SteamOwnershipReq {
        steam_ticket: Some(STEAM_TICKET.into()),
        unknown2: Some(0),
        steam: Some(SteamSessionProof { app_id: Some(359550), session_ticket_hex: Some(STEAM_HEX.into()), steam_id: Some(STEAM_ID.into()) }),
    };
    let req = OwnershipReq {
        ubi_ticket: Some(LAUNCHER_TICKET.into()),
        ubi_session_id: Some(SESSION_ID.into()),
        steam_ownership: Some(proof),
        ..Default::default()
    };
    let rsp = GameTicketRsp { result: Some(1), ticket: Some(GAME_TICKET.into()) };
    let auth = AuthenticateReq { token: Some(Token { ubi_ticket: Some(LAUNCHER_TICKET.into()) }), client_id: None, unknown4: None };
    let text = format!("{req:?} {rsp:?} {auth:?}");
    for secret in [LAUNCHER_TICKET, SESSION_ID, "GAME_TICKET_SECRET", STEAM_TICKET, STEAM_HEX, STEAM_ID] {
        assert!(!text.contains(secret), "{text}");
    }
}

#[tokio::test]
async fn client_over_tcp_and_timeouts_name_the_last_step() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s2 = seen.clone();
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        peer(sock, Script::ok(), s2.clone()).await;
        // A server that authenticates and opens, then never answers InitializeReq.
        let (sock, _) = listener.accept().await.unwrap();
        peer(sock, Script { stall_on_init: true, ..Script::ok() }, s2).await;
        // One that never says anything.
        let (_sock, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let client = DmxClient::plaintext_for_tests("127.0.0.1", port);
    let t = client.game_ticket(&session(), &steam(), 1843).await.unwrap();
    assert_eq!(t.len(), GAME_TICKET.len());
    assert!(!format!("{t:?}").contains("GAME_TICKET_SECRET"));

    let slow = DmxClient::plaintext_for_tests("127.0.0.1", port).with_timeout(Duration::from_millis(300));
    let err = slow.game_ticket(&session(), &steam(), 1843).await.unwrap_err();
    assert!(matches!(err, DmxError::TimedOut(step::OPEN)), "{err:?}");
    assert_eq!(err.to_string(), "demux timed out; last completed step: opened ownership_service");

    let err = slow.game_ticket(&session(), &steam(), 1843).await.unwrap_err();
    assert!(matches!(err, DmxError::TimedOut(step::TCP)), "{err:?}");
}
