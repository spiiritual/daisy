use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use upc_lite::auth::{AccountSession, AuthError, AuthProvider, SteamTickets, UbiServicesAuth};

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

type Responder = Arc<dyn Fn(&Seen, usize) -> (u16, String) + Send + Sync>;

/// Minimal HTTP/1.1 mock: one request per connection, records every request.
async fn mock(respond: Responder) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let seen = seen2.clone();
            let respond = respond.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let head_end = loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let mut lines = head.split("\r\n");
                let mut first = lines.next().unwrap().split(' ');
                let method = first.next().unwrap().to_string();
                let path = first.next().unwrap().to_string();
                let headers: HashMap<String, String> = lines
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                    .collect();
                let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                while buf.len() < head_end + len {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
                let req = Seen { method, path, headers, body };
                let idx = {
                    let mut s = seen.lock().unwrap();
                    s.push(req.clone());
                    s.len() - 1
                };
                let (status, body) = respond(&req, idx);
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), seen)
}

const APP_ID: &str = "00000000-aaaa-bbbb-cccc-000000000000";

fn tickets() -> SteamTickets {
    SteamTickets {
        steam_id: "76561190000000000".into(),
        app_id: 359550,
        auth_ticket_22_2: Some("AUTHBLOBHEX0123".into()),
        b64_ticket_22_7: Some("B64TICKETSECRET==".into()),
        session_ticket_22_9: Some("SESSIONHEXSECRET".into()),
    }
}

const SESSION_JSON: &str = r#"{
  "platformType": "uplay",
  "ticket": "UBI_TICKET_SECRET",
  "profileId": "prof-1",
  "userId": "user-1",
  "nameOnPlatform": "DisplayName",
  "environment": "Prod",
  "expiration": "2026-12-04T03:00:00.0000000Z",
  "spaceId": "space",
  "clientIpCountry": "US",
  "sessionId": "sess-1",
  "sessionKey": "key"
}"#;

#[tokio::test]
async fn login_steam_parses_session_and_headers() {
    let (base, seen) = mock(Arc::new(|req: &Seen, _| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v3/profiles/sessions") => (200, SESSION_JSON.to_string()),
        ("GET", "/v3/users/user-1") => (
            200,
            r#"{"userId":"user-1","username":"acct_name","email":"person@example.com","country":"CA"}"#.to_string(),
        ),
        _ => (404, "{}".to_string()),
    }))
    .await;

    let auth = UbiServicesAuth::new(base, APP_ID);
    let s = auth.login_steam(&tickets()).await.unwrap();

    assert_eq!(s.profile_id, "prof-1");
    assert_eq!(s.user_id, "user-1");
    assert_eq!(s.display_name, "DisplayName");
    assert_eq!(s.username, "acct_name");
    assert_eq!(s.email, "person@example.com");
    assert_eq!(s.country, "CA");
    assert_eq!(s.ticket, "UBI_TICKET_SECRET");
    assert_eq!(s.session_id, "sess-1");
    assert_eq!(s.expiration.as_deref(), Some("2026-12-04T03:00:00.0000000Z"));

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    let login = &seen[0];
    assert_eq!(login.method, "POST");
    assert_eq!(login.path, "/v3/profiles/sessions");
    assert_eq!(login.headers["ubi-appid"], APP_ID);
    assert_eq!(login.headers["authorization"], "steam t=SESSIONHEXSECRET");
    assert_eq!(login.headers["ubi-requestedplatformtype"], "uplay");
    assert!(login.headers["content-type"].starts_with("application/json"));
    let body: serde_json::Value = serde_json::from_str(&login.body).unwrap();
    assert!(body.is_object());

    let me = &seen[1];
    assert_eq!(me.headers["authorization"], "Ubi_v1 t=UBI_TICKET_SECRET");
    assert_eq!(me.headers["ubi-sessionid"], "sess-1");
    assert_eq!(me.headers["ubi-appid"], APP_ID);
}

#[tokio::test]
async fn login_steam_falls_back_to_next_ticket_on_401() {
    let (base, seen) = mock(Arc::new(|req: &Seen, _| {
        if req.path == "/v3/profiles/sessions" {
            if req.headers["authorization"] == "steam t=B64TICKETSECRET==" {
                (200, SESSION_JSON.to_string())
            } else {
                (401, r#"{"errorCode":1,"message":"Invalid ticket"}"#.to_string())
            }
        } else {
            (404, "{}".to_string())
        }
    }))
    .await;

    let s = UbiServicesAuth::new(base, APP_ID).login_steam(&tickets()).await.unwrap();
    assert_eq!(s.ticket, "UBI_TICKET_SECRET");
    // User lookup failed (404): fall back to the session's own fields.
    assert_eq!(s.username, "DisplayName");
    assert_eq!(s.email, "");
    assert_eq!(s.country, "US");

    let seen = seen.lock().unwrap().clone();
    let auths: Vec<_> = seen.iter().filter(|r| r.path == "/v3/profiles/sessions").map(|r| r.headers["authorization"].clone()).collect();
    assert_eq!(auths, vec!["steam t=SESSIONHEXSECRET", "steam t=B64TICKETSECRET=="]);
}

#[tokio::test]
async fn login_steam_surfaces_http_error() {
    for status in [401u16, 500] {
        let (base, seen) = mock(Arc::new(move |_: &Seen, _| (status, r#"{"message":"nope"}"#.to_string()))).await;
        let err = UbiServicesAuth::new(base, APP_ID).login_steam(&tickets()).await.unwrap_err();
        match &err {
            AuthError::HttpStatus(code, _) => assert_eq!(*code, status),
            other => panic!("expected HttpStatus, got {other:?}"),
        }
        let text = format!("{err} {err:?}");
        for secret in ["SESSIONHEXSECRET", "B64TICKETSECRET", "AUTHBLOBHEX0123"] {
            assert!(!text.contains(secret), "error leaks a ticket: {text}");
        }
        // 500 is not a ticket problem: no retry with other tickets.
        let n = seen.lock().unwrap().len();
        if status == 500 {
            assert_eq!(n, 1);
        } else {
            assert_eq!(n, 3, "401 tries every available ticket");
        }
    }

    let none = SteamTickets { auth_ticket_22_2: None, b64_ticket_22_7: None, session_ticket_22_9: None, ..tickets() };
    let err = UbiServicesAuth::new("http://127.0.0.1:9", APP_ID).login_steam(&none).await.unwrap_err();
    assert!(matches!(err, AuthError::MissingTicket));
}

#[test]
fn redacts_tokens_in_debug() {
    let session = AccountSession {
        profile_id: "prof-1".into(),
        user_id: "user-1".into(),
        display_name: "DisplayName".into(),
        username: "acct".into(),
        email: "person@example.com".into(),
        country: "US".into(),
        ticket: "UBI_TICKET_SECRET".into(),
        session_id: "sess-1".into(),
        expiration: None,
    };
    let s = format!("{session:?}");
    assert!(!s.contains("UBI_TICKET_SECRET"), "{s}");
    assert!(!s.contains("person@example.com"), "{s}");
    assert!(s.contains("prof-1"));

    let t = format!("{:?}", tickets());
    for secret in ["SESSIONHEXSECRET", "B64TICKETSECRET", "AUTHBLOBHEX0123"] {
        assert!(!t.contains(secret), "{t}");
    }
}

#[test]
fn ubi_app_id_is_the_games_not_the_launchers() {
    use upc_lite::auth::{ubi_app_id_for_product, UBI_APP_ID_CONNECT, UBI_APP_ID_SIEGE};
    // The Steam ticket is minted for the game's Steam app (359550), so UbiServices must be
    // asked under the game's application id; Ubisoft Connect's id gets "Steam ticket is invalid".
    assert_eq!(UBI_APP_ID_SIEGE, "e3d5ea9e-50bd-43b7-88bf-39794f4e3d40");
    assert_eq!(ubi_app_id_for_product(upc_lite::proto::SIEGE_PRODUCT_ID), UBI_APP_ID_SIEGE);
    assert_eq!(ubi_app_id_for_product(1), UBI_APP_ID_CONNECT);
}

#[test]
fn steam_tickets_from_game_start_block() {
    use upc_lite::proto::{SteamAuthBlob, SteamBlock, SteamTicketB64};
    let block = SteamBlock {
        steam_id: Some("7656".into()),
        auth_blob: Some(SteamAuthBlob { data: Some(vec![0xde, 0xad]), ..Default::default() }),
        app_id: Some(359550),
        ticket_b64: Some(SteamTicketB64 { id: Some(1), ticket: Some("QUJD".into()) }),
        session_ticket_hex: Some("abcd".into()),
        ..Default::default()
    };
    let t = SteamTickets::from(&block);
    assert_eq!(t.steam_id, "7656");
    assert_eq!(t.app_id, 359550);
    assert_eq!(t.auth_ticket_22_2.as_deref(), Some("dead"));
    assert_eq!(t.b64_ticket_22_7.as_deref(), Some("QUJD"));
    assert_eq!(t.session_ticket_22_9.as_deref(), Some("abcd"));
}
