use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets, UbiServicesAuth};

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
        ticket: Some("CAIQSECRETB64+/==".into()),
        ticket_b64: Some("STEAMSECRET227".into()),
        session_ticket_hex: Some("cafeSECRET229".into()),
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
    // Exactly what the real launcher sent (captured with tools/sniffer/sniff_http.py).
    assert_eq!(login.headers["authorization"], "steam t=CAIQSECRETB64+/==");
    assert_eq!(login.headers["ubi-requestedplatformtype"], "uplay");
    assert_eq!(login.headers["user-agent"], daisy_daemon::auth::USER_AGENT);
    assert_eq!(login.headers["cache-control"], "private, no-cache, no-transform");
    assert_eq!(login.headers["pragma"], "no-cache, no-transform");
    assert!(login.headers["content-type"].starts_with("application/json"));
    assert_eq!(login.body, r#"{"rememberMe":true}"#);

    let me = &seen[1];
    assert_eq!(me.headers["authorization"], "Ubi_v1 t=UBI_TICKET_SECRET");
    assert_eq!(me.headers["ubi-sessionid"], "sess-1");
    assert_eq!(me.headers["ubi-appid"], APP_ID);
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
        assert!(!text.contains("SECRETB64"), "error leaks the ticket: {text}");
        assert_eq!(seen.lock().unwrap().len(), 1, "one attempt: there is only one ticket the launcher uses");
    }

    let none = SteamTickets { ticket: None, ..tickets() };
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
        game_ticket: Some("GAME_TICKET_SECRET".into()),
        game_app_id: Some("e3d5ea9e-50bd-43b7-88bf-39794f4e3d40".into()),
    };
    let s = format!("{session:?}");
    assert!(!s.contains("UBI_TICKET_SECRET"), "{s}");
    assert!(!s.contains("GAME_TICKET_SECRET"), "{s}");
    assert!(!s.contains("person@example.com"), "{s}");
    assert!(s.contains("prof-1"));

    let t = format!("{:?}", tickets());
    for secret in ["SECRETB64", "SECRET227", "SECRET229"] {
        assert!(!t.contains(secret), "{t}");
    }
}

#[test]
fn signs_in_as_ubisoft_connect() {
    // The real launcher signs in under its own app id even when starting Siege; Siege's id got 403.
    assert_eq!(daisy_daemon::auth::UBI_APP_ID_CONNECT, "f68a4bb5-608a-4ff2-8123-be8ef797e0a6");
    assert!(daisy_daemon::auth::USER_AGENT.starts_with("Massgate_"));
}

#[test]
fn steam_tickets_from_game_start_block() {
    use daisy_daemon::proto::SteamBlock;
    // `22.2` is sent as base64 of the whole serialized sub-message, not of its `5` bytes.
    let raw_22_2 = vec![0x08, 0x02, 0x10, 0x01, 0x18, 0x00, 0x20, 0x54, 0x2a, 0x02, 0xde, 0xad];
    let block = SteamBlock {
        steam_id: Some("7656".into()),
        auth_blob: Some(raw_22_2),
        app_id: Some(359550),
        session_ticket_hex: Some("abcd".into()),
        ticket_b64: Some(daisy_daemon::proto::SteamTicketB64 { id: Some(1), ticket: Some("B64TICKET".into()) }),
        ..Default::default()
    };
    let t = SteamTickets::from(&block);
    assert_eq!(t.steam_id, "7656");
    assert_eq!(t.app_id, 359550);
    assert_eq!(t.ticket.as_deref(), Some("CAIQARgAIFQqAt6t"));
    // 22.7.2 and 22.9 are kept for demux's ownership_service.
    assert_eq!(t.ticket_b64.as_deref(), Some("B64TICKET"));
    assert_eq!(t.session_ticket_hex.as_deref(), Some("abcd"));
    assert_eq!(SteamTickets::from(&SteamBlock { auth_blob: Some(vec![]), ..block }).ticket, None);
}

// ---- Direct (email/password, 2FA, remember-me) sign-in ----

use base64::Engine as _;
use daisy_daemon::auth::{DirectAuth, DirectLogin, LoginStep, TwoFactorChallenge};

const EMAIL: &str = "person@example.com";
const PASSWORD: &str = "hunter2:SECRET_PW";

/// A full session answer, with a `rememberMeTicket`.
fn direct_session_json(ticket: &str, remember_me: &str) -> String {
    format!(
        r#"{{"platformType":"uplay","ticket":"{ticket}","twoFactorAuthenticationTicket":null,"profileId":"prof-1",
        "userId":"user-1","nameOnPlatform":"DisplayName","expiration":"2026-12-04T03:00:00Z","clientIpCountry":"US",
        "sessionId":"sess-1","rememberMeTicket":"{remember_me}"}}"#
    )
}

const TWO_FA_JSON: &str = r#"{"platformType":"uplay","ticket":null,"twoFactorAuthenticationTicket":"TWOFA_TICKET_SECRET",
  "profileId":null,"userId":null,"sessionId":null,"rememberMeTicket":null}"#;

fn user_json() -> String {
    r#"{"userId":"user-1","username":"acct_name","email":"person@example.com","country":"CA"}"#.to_string()
}

/// The headers every session request must carry, whatever its Authorization scheme.
fn assert_launcher_headers(req: &Seen) {
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/v3/profiles/sessions");
    assert_eq!(req.headers["ubi-appid"], APP_ID);
    assert_eq!(req.headers["ubi-requestedplatformtype"], "uplay");
    assert_eq!(req.headers["user-agent"], daisy_daemon::auth::USER_AGENT);
    assert!(req.headers["content-type"].starts_with("application/json"));
    assert_eq!(req.body, r#"{"rememberMe":true}"#);
}

fn assert_no_secrets(text: &str) {
    for secret in [EMAIL, PASSWORD, "SECRET_PW", "TWOFA_TICKET_SECRET", "RM_SECRET", "RM_ROTATED_SECRET", "UBI_TICKET_SECRET"] {
        assert!(!text.contains(secret), "leaks {secret:?}: {text}");
    }
}

#[tokio::test]
async fn password_login_without_2fa() {
    let (base, seen) = mock(Arc::new(|req: &Seen, _| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v3/profiles/sessions") => (200, direct_session_json("UBI_TICKET_SECRET", "RM_SECRET")),
        ("GET", "/v3/users/user-1") => (200, user_json()),
        _ => (404, "{}".to_string()),
    }))
    .await;

    let step = UbiServicesAuth::new(base, APP_ID).login_password(EMAIL, PASSWORD).await.unwrap();
    assert_no_secrets(&format!("{step:?}"));
    let LoginStep::Done(login) = step else { panic!("expected a session, got {step:?}") };
    assert_eq!(login.remember_me_ticket.as_deref(), Some("RM_SECRET"));
    let s = &login.session;
    assert_eq!((s.profile_id.as_str(), s.user_id.as_str()), ("prof-1", "user-1"));
    assert_eq!((s.display_name.as_str(), s.username.as_str(), s.email.as_str()), ("DisplayName", "acct_name", EMAIL));
    assert_eq!((s.ticket.as_str(), s.session_id.as_str(), s.country.as_str()), ("UBI_TICKET_SECRET", "sess-1", "CA"));

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_launcher_headers(&seen[0]);
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{EMAIL}:{PASSWORD}"));
    assert_eq!(seen[0].headers["authorization"], format!("Basic {basic}"));
    assert!(!seen[0].headers.contains_key("ubi-2facode"));
    assert_eq!(seen[1].headers["authorization"], "Ubi_v1 t=UBI_TICKET_SECRET");
}

#[tokio::test]
async fn password_login_with_2fa_challenge() {
    let (base, seen) = mock(Arc::new(|req: &Seen, _| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v3/profiles/sessions") if req.headers["authorization"].starts_with("Basic ") => (200, TWO_FA_JSON.to_string()),
        ("POST", "/v3/profiles/sessions") if req.headers.get("ubi-2facode").map(String::as_str) == Some("123456") => {
            (200, direct_session_json("UBI_TICKET_SECRET", "RM_SECRET"))
        }
        ("POST", "/v3/profiles/sessions") => (401, r#"{"message":"Invalid 2FA code"}"#.to_string()),
        ("GET", "/v3/users/user-1") => (200, user_json()),
        _ => (404, "{}".to_string()),
    }))
    .await;
    let auth = UbiServicesAuth::new(base, APP_ID);

    let step = auth.login_password(EMAIL, PASSWORD).await.unwrap();
    assert_no_secrets(&format!("{step:?}"));
    let LoginStep::TwoFactorRequired(challenge) = step else { panic!("expected a 2FA challenge, got {step:?}") };

    // A wrong code is an HTTP error the caller can retry on, and says nothing secret.
    let err = auth.submit_two_factor(&challenge, "000000").await.unwrap_err();
    assert!(matches!(err, AuthError::HttpStatus(401, ref m) if m == "Invalid 2FA code"), "{err:?}");
    assert_no_secrets(&format!("{err} {err:?}"));

    let login = auth.submit_two_factor(&challenge, " 123456\n").await.unwrap();
    assert_eq!(login.session.profile_id, "prof-1");
    assert_eq!(login.remember_me_ticket.as_deref(), Some("RM_SECRET"));

    let seen = seen.lock().unwrap().clone();
    let answer = &seen[2];
    assert_launcher_headers(answer);
    assert_eq!(answer.headers["authorization"], "ubi_2fa_v1 t=TWOFA_TICKET_SECRET");
    assert_eq!(answer.headers["ubi-2facode"], "123456", "the code is sent trimmed");
}

#[tokio::test]
async fn refresh_from_remember_me_ticket() {
    let (base, seen) = mock(Arc::new(|req: &Seen, _| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v3/profiles/sessions") => (200, direct_session_json("UBI_TICKET_SECRET", "RM_ROTATED_SECRET")),
        ("GET", "/v3/users/user-1") => (200, user_json()),
        _ => (404, "{}".to_string()),
    }))
    .await;
    let login = UbiServicesAuth::new(base, APP_ID).refresh_remember_me("RM_SECRET").await.unwrap();
    assert_eq!(login.session.ticket, "UBI_TICKET_SECRET");
    assert_eq!(login.remember_me_ticket.as_deref(), Some("RM_ROTATED_SECRET"));
    assert_no_secrets(&format!("{login:?}"));
    let seen = seen.lock().unwrap().clone();
    assert_launcher_headers(&seen[0]);
    assert_eq!(seen[0].headers["authorization"], "rm_v1 t=RM_SECRET");
}

#[tokio::test]
async fn direct_login_errors_carry_no_secrets() {
    let (base, _) = mock(Arc::new(|_: &Seen, _| (401, r#"{"message":"Invalid credentials"}"#.to_string()))).await;
    let auth = UbiServicesAuth::new(base, APP_ID);
    let err = auth.login_password(EMAIL, PASSWORD).await.unwrap_err();
    assert!(matches!(err, AuthError::HttpStatus(401, _)));
    assert_no_secrets(&format!("{err} {err:?}"));
    let err = auth.refresh_remember_me("RM_SECRET").await.unwrap_err();
    assert_no_secrets(&format!("{err} {err:?}"));

    // 200 with neither a ticket nor a challenge, and a refresh that asks for 2FA, are errors too.
    let (base, _) = mock(Arc::new(|_: &Seen, _| (200, r#"{"ticket":null}"#.to_string()))).await;
    assert!(UbiServicesAuth::new(base, APP_ID).login_password(EMAIL, PASSWORD).await.is_err());
    let (base, _) = mock(Arc::new(|_: &Seen, _| (200, TWO_FA_JSON.to_string()))).await;
    let err = UbiServicesAuth::new(base, APP_ID).refresh_remember_me("RM_SECRET").await.unwrap_err();
    assert_no_secrets(&format!("{err} {err:?}"));
}

#[test]
fn direct_types_redact_in_debug() {
    let login = DirectLogin {
        session: AccountSession { email: EMAIL.into(), ticket: "UBI_TICKET_SECRET".into(), ..Default::default() },
        remember_me_ticket: Some("RM_SECRET".into()),
    };
    assert_no_secrets(&format!("{login:?}"));
    assert_no_secrets(&format!("{:?}", TwoFactorChallenge::new("TWOFA_TICKET_SECRET")));
}

/// The response shape captured from the real `upc.exe` after a web login (`captures/direct-login.jsonl`), values made up.
const CAPTURED_UBI_V1_RESPONSE: &str = r#"{"maskedPhone":"******1234","platformType":"uplay","ticket":"UBI_TICKET_SECRET",
  "twoFactorAuthenticationTicket":null,"profileId":"prof-1","userId":"user-1","nameOnPlatform":"DisplayName",
  "environment":"Prod","expiration":"2026-12-04T03:00:00.0000000Z","spaceId":"e17be87d-2996-4f3b-97c4-19bb2dae2933",
  "clientIp":"203.0.113.7","clientIpCountry":"US","serverTime":"2026-12-04T00:00:00.0000000Z","sessionId":"sess-1",
  "sessionKey":"KEY","rememberMeTicket":null,"codeGenerationPreference":["SmsAuthenticator"],
  "codeCommunicationPreference":"Email"}"#;

#[tokio::test]
async fn exchange_ubi_ticket_matches_the_capture() {
    let (base, seen) = mock(Arc::new(|req: &Seen, _| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v3/profiles/sessions") if req.body.contains("true") => (200, direct_session_json("UBI_TICKET_SECRET", "RM_SECRET")),
        ("POST", "/v3/profiles/sessions") => (200, CAPTURED_UBI_V1_RESPONSE.to_string()),
        ("GET", "/v3/users/user-1") => (200, user_json()),
        _ => (404, "{}".to_string()),
    }))
    .await;
    let auth = UbiServicesAuth::new(base, APP_ID);

    // Exactly what upc.exe sent: ubi_v1 scheme, {"rememberMe":false}, and Ubisoft answered with no remember-me ticket.
    let login = auth.exchange_ubi_ticket("WEB_TICKET_SECRET", false).await.unwrap();
    assert_eq!(login.remember_me_ticket, None);
    assert_eq!((login.session.profile_id.as_str(), login.session.ticket.as_str()), ("prof-1", "UBI_TICKET_SECRET"));
    assert_eq!((login.session.display_name.as_str(), login.session.username.as_str()), ("DisplayName", "acct_name"));
    assert!(!format!("{login:?}").contains("WEB_TICKET_SECRET"));

    let login = auth.exchange_ubi_ticket("WEB_TICKET_SECRET", true).await.unwrap();
    assert_eq!(login.remember_me_ticket.as_deref(), Some("RM_SECRET"));

    let seen = seen.lock().unwrap().clone();
    let first = &seen[0];
    assert_eq!(first.method, "POST");
    assert_eq!(first.path, "/v3/profiles/sessions");
    assert_eq!(first.headers["authorization"], "ubi_v1 t=WEB_TICKET_SECRET");
    assert_eq!(first.headers["ubi-appid"], APP_ID);
    assert_eq!(first.headers["ubi-requestedplatformtype"], "uplay");
    assert_eq!(first.headers["user-agent"], "Massgate_175.2.0.13423");
    assert_eq!(first.headers["cache-control"], "private, no-cache, no-transform");
    assert_eq!(first.headers["pragma"], "no-cache, no-transform");
    assert!(first.headers["content-type"].starts_with("application/json"));
    assert_eq!(first.body, r#"{"rememberMe":false}"#, "20 bytes, as captured");
    assert_eq!(first.body.len(), 20);
    let second = seen.iter().filter(|r| r.method == "POST").nth(1).unwrap();
    assert_eq!(second.body, r#"{"rememberMe":true}"#);
    assert_eq!(second.headers["authorization"], "ubi_v1 t=WEB_TICKET_SECRET");
}

#[tokio::test]
async fn exchange_ubi_ticket_errors_carry_no_secrets() {
    let (base, _) = mock(Arc::new(|_: &Seen, _| (401, r#"{"message":"Ticket is invalid"}"#.to_string()))).await;
    let err = UbiServicesAuth::new(base, APP_ID).exchange_ubi_ticket("WEB_TICKET_SECRET", true).await.unwrap_err();
    assert!(matches!(err, AuthError::HttpStatus(401, ref m) if m == "Ticket is invalid"), "{err:?}");
    assert!(!format!("{err} {err:?}").contains("WEB_TICKET_SECRET"));
}
