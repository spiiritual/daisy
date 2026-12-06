//! `download_service` against a scripted local demux (no network): ownership token → InitializeReq → UrlReqs,
//! batching, the URL cache, re-initializing before the token runs out, reconnecting, and "not owned".

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite};

use daisy_daemon::auth::AccountSession;
use daisy_daemon::commands::{self, CommandError};
use daisy_daemon::dmx::*;
use daisy_daemon::download_service::*;
use daisy_daemon::framing::{read_frame, write_frame};

const PID: u32 = 3352;
const MANIFEST: &str = "EBF2F9215AEBC10E0247A0BD1E12D00050DD1225";
const USER_ID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

fn account() -> AccountSession {
    AccountSession { ticket: "UBI_TICKET_SECRET".into(), session_id: "s-1".into(), user_id: USER_ID.into(), profile_id: "p-1".into(), ..Default::default() }
}

#[derive(Clone, Copy)]
struct Script {
    /// Seconds the ownership tokens are valid for.
    token_ttl: u64,
    not_owned: bool,
    /// Drop the connection after answering this many UrlReqs.
    close_after_urls: Option<usize>,
    /// Never answer a UrlReq (the connection stays open).
    stall_urls: bool,
}

impl Script {
    fn ok() -> Self {
        Self { token_ttl: 900, not_owned: false, close_after_urls: None, stall_urls: false }
    }
}

#[derive(Default)]
struct Seen {
    connections: usize,
    tokens: Vec<String>,
    inits: Vec<DsInitializeReq>,
    /// `(request id, paths)` per UrlReq.
    url_reqs: Vec<(u32, Vec<String>)>,
    init_ids: Vec<u32>,
    /// Product ids of the `GetOwnershipToken` requests and of the `UrlReq`s.
    token_products: Vec<Option<u32>>,
    url_products: Vec<Option<u32>>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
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

fn owned_games() -> OwnedGames {
    OwnedGames {
        games: vec![
            OwnedGame {
                product_id: Some(PID),
                download_id: Some(PID),
                latest_manifest: Some(MANIFEST.as_bytes().to_vec()),
                owned: Some(1),
                configuration: Some(b"root:\n  name: UNO\n".to_vec()),
                ..Default::default()
            },
            OwnedGame { product_id: Some(4000), owned: None, latest_manifest: Some(MANIFEST.as_bytes().to_vec()), ..Default::default() },
            OwnedGame { product_id: Some(4001), owned: Some(1), latest_manifest: Some(MANIFEST.as_bytes().to_vec()), locked_by_subscription: Some(1), ..Default::default() },
            OwnedGame { product_id: Some(4002), owned: Some(1), ..Default::default() },
        ],
    }
}

/// Plays dmx.upc.ubisoft.com: `ownership_service` (initialize + GetOwnershipToken) and `download_service`.
async fn peer<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, script: Script, seen: Arc<Mutex<Seen>>) {
    let mut services: HashMap<u32, String> = HashMap::new();
    let mut next_conn = 2;
    let mut urls_answered = 0;
    while let Ok(Some(frame)) = read_frame(&mut s).await {
        let up = Upstream::decode(frame.as_slice()).unwrap();
        if let Some(req) = up.request {
            let id = req.request_id;
            if req.authenticate.is_some() {
                let a = AuthenticateRsp { success: Some(1) };
                send(&mut s, &Downstream { response: Some(Rsp { request_id: id, authenticate: Some(a), open_connection: None }), push: None }).await;
            } else if let Some(o) = req.open_connection {
                services.insert(next_conn, o.service_name.unwrap());
                let o = OpenConnectionRsp { connection_id: Some(next_conn), success: Some(1) };
                next_conn += 2;
                send(&mut s, &Downstream { response: Some(Rsp { request_id: id, authenticate: None, open_connection: Some(o) }), push: None }).await;
            }
            continue;
        }
        let Some(Push { data: Some(d), .. }) = up.push else { continue };
        let conn = d.connection_id.unwrap();
        let data = d.data.unwrap();
        let inner = &data[4..];
        match services[&conn].as_str() {
            "ownership_service" => {
                let req = OwnershipUpstream::decode(inner).unwrap().request.unwrap();
                let rid = req.request_id;
                let rsp = if req.initialize.is_some() {
                    let init = InitializeRsp { result: Some(1), owned_games: Some(owned_games().encode_to_vec()) };
                    OwnershipRsp { request_id: rid, initialize: Some(init), ..Default::default() }
                } else if let Some(t) = &req.ownership_token {
                    let token = {
                        let mut g = seen.lock().unwrap();
                        g.token_products.push(t.product_id);
                        let t = format!("OWNERSHIP_TOKEN_SECRET_{}", g.tokens.len());
                        g.tokens.push(t.clone());
                        t
                    };
                    let t = OwnershipTokenRsp { result: Some(1), token: Some(token), expiration: Some(now() + script.token_ttl) };
                    OwnershipRsp { request_id: rid, ownership_token: Some(t), ..Default::default() }
                } else {
                    panic!("unexpected ownership request {req:?}");
                };
                send(&mut s, &data_push(conn, be32(&OwnershipDownstream { response: Some(rsp) }.encode_to_vec()))).await;
            }
            "download_service" => {
                let req = DsUpstream::decode(inner).unwrap().request.unwrap();
                let rid = req.request_id.unwrap();
                let mut answered_urls = false;
                let rsp = if let Some(init) = req.initialize_req {
                    let mut g = seen.lock().unwrap();
                    g.inits.push(init);
                    g.init_ids.push(rid);
                    DsRsp { request_id: Some(rid), initialize_rsp: Some(DsInitializeRsp { ok: Some(true) }), url_rsp: None }
                } else {
                    let u = req.url_req.unwrap();
                    assert_eq!(u.url_requests.len(), 1);
                    let r = &u.url_requests[0];
                    {
                        let mut g = seen.lock().unwrap();
                        g.url_products.push(r.product_id);
                        g.url_reqs.push((rid, r.relative_file_path.clone()));
                    }
                    if script.stall_urls {
                        continue;
                    }
                    answered_urls = true;
                    let url_rsp = if script.not_owned {
                        UrlRsp { url_responses: vec![UrlResponse { result: Some(1), download_urls: vec![] }], ttl_seconds: Some(3600) }
                    } else {
                        let id = r.product_id.unwrap();
                        let download_urls = r
                            .relative_file_path
                            .iter()
                            .map(|p| DownloadUrls { urls: vec![format!("http://cdn.test/uplaypc/downloads/{id}/{p}?sig=URL_SECRET")] })
                            .collect();
                        // Success is proto3's default: left out, as the real server does.
                        UrlRsp { url_responses: vec![UrlResponse { result: None, download_urls }], ttl_seconds: Some(3600) }
                    };
                    DsRsp { request_id: Some(rid), initialize_rsp: None, url_rsp: Some(url_rsp) }
                };
                // Something unrelated first, then the answer.
                send(&mut s, &data_push(conn, be32(&DsDownstream { response: Some(DsRsp { request_id: Some(999), ..Default::default() }) }.encode_to_vec()))).await;
                send(&mut s, &data_push(conn, be32(&DsDownstream { response: Some(rsp) }.encode_to_vec()))).await;
                if answered_urls {
                    urls_answered += 1;
                    if script.close_after_urls == Some(urls_answered) {
                        return;
                    }
                }
            }
            other => panic!("unexpected service {other}"),
        }
    }
}

/// A demux on a local port, one `peer` per connection (the first `first` script, later ones `Script::ok()`).
async fn demux(first: Script) -> (DmxClient, Arc<Mutex<Seen>>) {
    demux_with_timeout(first, Duration::from_secs(5)).await
}

async fn demux_with_timeout(first: Script, timeout: Duration) -> (DmxClient, Arc<Mutex<Seen>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s2 = seen.clone();
    tokio::spawn(async move {
        let mut script = first;
        while let Ok((sock, _)) = listener.accept().await {
            s2.lock().unwrap().connections += 1;
            tokio::spawn(peer(sock, script, s2.clone()));
            script = Script::ok();
        }
    });
    (DmxClient::plaintext_for_tests("127.0.0.1", port).with_timeout(timeout), seen)
}

fn paths(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("slices_v3/{}/{:040X}", (b'a' + (i % 20) as u8) as char, i)).collect()
}

#[tokio::test]
async fn initializes_with_the_ownership_token_and_batches_url_requests() {
    let (dmx, seen) = demux(Script::ok()).await;
    let mut c = DownloadServiceClient::new(dmx, account(), PID);
    let want = paths(45);
    let urls = c.urls(&want).await.unwrap();
    assert_eq!(urls.len(), 45);
    for (p, u) in want.iter().zip(&urls) {
        assert_eq!(u, &vec![format!("http://cdn.test/uplaypc/downloads/{PID}/{p}?sig=URL_SECRET")]);
    }
    {
        let g = seen.lock().unwrap();
        assert_eq!(g.connections, 1);
        assert_eq!(g.inits.len(), 1);
        assert_eq!(g.inits[0].ownership_token.as_deref(), Some(g.tokens[0].as_str()));
        assert_eq!(g.inits[0].network_id.as_deref(), Some(USER_ID));
        assert_eq!((g.inits[0].product_id, g.inits[0].signature.as_deref()), (None, None), "only fields 5 and 6, like upc.exe");
        // Request ids count from 1 on the connection: the InitializeReq, then the UrlReqs.
        assert_eq!(g.init_ids, vec![1]);
        let sizes: Vec<(u32, usize)> = g.url_reqs.iter().map(|(id, p)| (*id, p.len())).collect();
        assert_eq!(sizes, vec![(2, 20), (3, 20), (4, 5)], "batches of {URL_BATCH}");
    }

    // Cached: asking again sends nothing; an invalidated path is asked for alone.
    c.urls(&want[..10]).await.unwrap();
    assert_eq!(seen.lock().unwrap().url_reqs.len(), 3);
    c.invalidate(&want[3..4]);
    c.urls(&want[..10]).await.unwrap();
    {
        let g = seen.lock().unwrap();
        assert_eq!(g.url_reqs.len(), 4);
        assert_eq!(g.url_reqs[3].1, vec![want[3].clone()]);
    }
    // Duplicates in one call are asked for once.
    let dup = vec!["manifests/A.manifest".to_string(), "manifests/A.manifest".to_string()];
    let urls = c.urls(&dup).await.unwrap();
    assert_eq!(urls[0], urls[1]);
    assert_eq!(seen.lock().unwrap().url_reqs[4].1.len(), 1);
    c.close().await;
}

#[tokio::test]
async fn network_id_can_be_left_out() {
    let (dmx, seen) = demux(Script::ok()).await;
    let mut c = DownloadServiceClient::new(dmx, account(), PID).with_network_id(NetworkId::None);
    c.urls(&paths(1)).await.unwrap();
    assert_eq!(seen.lock().unwrap().inits[0].network_id, None);
}

#[tokio::test]
async fn reinitializes_with_a_fresh_token_before_it_expires() {
    // Tokens valid for 60 s: less than the 120 s margin, so every call refreshes first.
    let (dmx, seen) = demux(Script { token_ttl: 60, ..Script::ok() }).await;
    let mut c = DownloadServiceClient::new(dmx, account(), PID);
    c.urls(&paths(2)).await.unwrap();
    c.urls(&paths(3)[2..]).await.unwrap();
    let g = seen.lock().unwrap();
    assert_eq!(g.connections, 1, "same connection");
    assert_eq!(g.tokens.len(), 2);
    assert_eq!(g.inits.len(), 2);
    assert_eq!(g.inits[1].ownership_token.as_deref(), Some(g.tokens[1].as_str()));
}

#[tokio::test]
async fn reconnects_once_when_demux_drops_the_connection() {
    let (dmx, seen) = demux(Script { close_after_urls: Some(1), ..Script::ok() }).await;
    let mut c = DownloadServiceClient::new(dmx, account(), PID);
    c.urls(&paths(1)).await.unwrap();
    let more = paths(4);
    let urls = c.urls(&more[1..]).await.unwrap();
    assert_eq!(urls.len(), 3);
    let g = seen.lock().unwrap();
    assert_eq!(g.connections, 2);
    assert_eq!(g.inits.len(), 2);
}

#[tokio::test]
async fn reconnects_once_when_demux_stops_answering() {
    let (dmx, seen) = demux_with_timeout(Script { stall_urls: true, ..Script::ok() }, Duration::from_millis(500)).await;
    let mut c = DownloadServiceClient::new(dmx, account(), PID);
    let urls = c.urls(&paths(2)).await.unwrap();
    assert_eq!(urls.len(), 2);
    let g = seen.lock().unwrap();
    assert_eq!(g.connections, 2, "the stalled connection was replaced");
    assert_eq!(g.url_reqs.len(), 2, "the batch was asked for again");
}

#[tokio::test]
async fn ownership_token_names_the_product_and_url_requests_the_download_id() {
    let (dmx, seen) = demux(Script::ok()).await;
    let mut c = DownloadServiceClient::new(dmx, account(), PID).with_download_id(9999);
    let urls = c.urls(&paths(1)).await.unwrap();
    assert!(urls[0][0].starts_with("http://cdn.test/uplaypc/downloads/9999/"));
    let g = seen.lock().unwrap();
    assert_eq!(g.token_products, vec![Some(PID)]);
    assert_eq!(g.url_products, vec![Some(9999)]);
}

#[tokio::test]
async fn not_owned_is_reported() {
    let (dmx, _) = demux(Script { not_owned: true, ..Script::ok() }).await;
    let mut c = DownloadServiceClient::new(dmx, account(), PID);
    let err = c.urls(&paths(1)).await.unwrap_err();
    assert!(matches!(err, DownloadServiceError::NotOwned { product_id: PID }), "{err:?}");
}

#[tokio::test]
async fn reuses_a_session_that_read_the_owned_games() {
    let (dmx, seen) = demux(Script::ok()).await;
    let mut session = dmx.session(&account()).await.unwrap();
    let info = commands::select_download(session.owned_games().await.unwrap(), PID, "Bob").unwrap();
    assert_eq!(info, commands::DownloadInfo { product_id: PID, download_id: PID, manifest_id: MANIFEST.into(), name: Some("UNO".into()) });
    let mut c = DownloadServiceClient::new(dmx, account(), info.product_id).with_download_id(info.download_id).with_session(session);
    c.urls(&[daisy_daemon::manifest::manifest_path(&info.manifest_id, "manifest")]).await.unwrap();
    let g = seen.lock().unwrap();
    assert_eq!(g.connections, 1, "one demux connection for ownership and downloads");
    assert_eq!(g.url_reqs[0].1, vec![format!("manifests/{MANIFEST}.manifest")]);
}

#[test]
fn select_download_checks_ownership_and_manifest() {
    let owned = owned_games();
    assert!(matches!(commands::select_download(&owned, 4000, "Bob"), Err(CommandError::NotOwned { product_id: 4000, .. })));
    assert!(matches!(commands::select_download(&owned, 5555, "Bob"), Err(CommandError::NotOwned { .. })));
    assert!(matches!(commands::select_download(&owned, 4001, "Bob"), Err(CommandError::NotDownloadable { .. })));
    assert!(matches!(commands::select_download(&owned, 4002, "Bob"), Err(CommandError::NotDownloadable { .. })));
    assert_eq!(commands::select_download(&owned, PID, "Bob").unwrap().manifest_id, MANIFEST);
}

#[test]
fn split_url_rsp_accepts_both_layouts() {
    let urls = |u: &str| DownloadUrls { urls: vec![u.into()] };
    let one = UrlRsp { url_responses: vec![UrlResponse { result: None, download_urls: vec![urls("a"), urls("b")] }], ttl_seconds: Some(3600) };
    assert_eq!(split_url_rsp(&one, PID, 2).unwrap(), vec![vec!["a".to_string()], vec!["b".to_string()]]);
    let many = UrlRsp {
        url_responses: vec![UrlResponse { result: Some(0), download_urls: vec![urls("a")] }, UrlResponse { result: None, download_urls: vec![urls("b")] }],
        ttl_seconds: None,
    };
    assert_eq!(split_url_rsp(&many, PID, 2).unwrap(), vec![vec!["a".to_string()], vec!["b".to_string()]]);
    assert!(matches!(split_url_rsp(&one, PID, 3), Err(DownloadServiceError::Protocol(_))));
    let empty = UrlRsp { url_responses: vec![UrlResponse { result: None, download_urls: vec![DownloadUrls { urls: vec![] }] }], ttl_seconds: None };
    assert!(matches!(split_url_rsp(&empty, PID, 1), Err(DownloadServiceError::Protocol(_))));
}

#[test]
fn wire_layout_matches_the_capture() {
    // L67: Upstream {1: Req {1: 1, 2: InitializeReq {5: token, 6: network id}}}.
    let init = DsUpstream {
        request: Some(DsReq {
            request_id: Some(1),
            initialize_req: Some(DsInitializeReq { ownership_token: Some("T".into()), network_id: Some("N".into()), ..Default::default() }),
            url_req: None,
        }),
    };
    assert_eq!(init.encode_to_vec(), vec![0x0a, 0x0a, 0x08, 0x01, 0x12, 0x06, 0x2a, 0x01, b'T', 0x32, 0x01, b'N']);
    // L69: Upstream {1: Req {1: 2, 3: UrlReq {1: [{1: 3352, 2: [path]}]}}}.
    let url = DsUpstream {
        request: Some(DsReq {
            request_id: Some(2),
            initialize_req: None,
            url_req: Some(UrlReq { url_requests: vec![UrlRequest { product_id: Some(3352), relative_file_path: vec!["m".into()] }] }),
        }),
    };
    assert_eq!(url.encode_to_vec(), vec![0x0a, 0x0c, 0x08, 0x02, 0x1a, 0x08, 0x0a, 0x06, 0x08, 0x98, 0x1a, 0x12, 0x01, b'm']);
}

#[test]
fn debug_output_never_shows_tokens_or_urls() {
    let init = DsInitializeReq { ownership_token: Some("OWNERSHIP_TOKEN_SECRET".into()), network_id: Some(USER_ID.into()), ..Default::default() };
    let rsp = UrlRsp {
        url_responses: vec![UrlResponse { result: None, download_urls: vec![DownloadUrls { urls: vec!["http://x/y?sig=URL_SECRET".into()] }] }],
        ttl_seconds: Some(3600),
    };
    let text = format!("{init:?} {rsp:?} {:?}", rsp.url_responses[0].download_urls[0]);
    for secret in ["OWNERSHIP_TOKEN_SECRET", "URL_SECRET", USER_ID] {
        assert!(!text.contains(secret), "{text}");
    }
}
