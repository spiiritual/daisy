//! `uplay_aux_ipc_pipe_` (`uplay_aux_r1(64).dll`, Denuvo activation) end to end over in-memory streams.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::handler::{AppState, StubAvatarProvider};
use daisy_daemon::uplay_aux::*;
use prost::Message;
use tokio::io::DuplexStream;
use tokio::time::timeout;

const UNO: u32 = 3352;
const WAIT: Duration = Duration::from_secs(5);

struct NoAuth;

#[async_trait]
impl AuthProvider for NoAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

/// Stands in for demux `denuvo_service`: records each request, hands out numbered tokens.
#[derive(Default)]
struct FakeDenuvo {
    fail: Option<ActivationError>,
    token_calls: Mutex<Vec<TokenRequest>>,
    burn_calls: Mutex<Vec<TokenRequest>>,
}

#[async_trait]
impl DenuvoProvider for FakeDenuvo {
    async fn game_token(&self, req: &TokenRequest) -> Result<GameToken, ActivationError> {
        let mut calls = self.token_calls.lock().unwrap();
        calls.push(req.clone());
        match self.fail {
            Some(e) => Err(e),
            None => Ok(GameToken { game_token: format!("TOKEN{}", calls.len()).into_bytes(), ownership_list: Some(b"OWN".to_vec()) }),
        }
    }

    async fn burn_ticket(&self, req: &TokenRequest) -> Result<BurnTicket, ActivationError> {
        self.burn_calls.lock().unwrap().push(req.clone());
        match self.fail {
            Some(e) => Err(e),
            None => Ok(BurnTicket { burn_ticket: b"BURN".to_vec(), grace_period_sec: Some(3600) }),
        }
    }
}

fn session() -> AccountSession {
    AccountSession { profile_id: "prof-1".into(), ticket: "UBI_TICKET".into(), ..Default::default() }
}

fn state(denuvo: Option<Arc<FakeDenuvo>>) -> Arc<AppState> {
    let s = AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), UNO).with_init_timeout(Duration::from_millis(20));
    let s = match denuvo {
        Some(d) => s.with_denuvo(d).with_session(session()),
        None => s,
    };
    Arc::new(s)
}

/// A fake `uplay_aux_r164.dll`.
struct Dll {
    io: DuplexStream,
}

impl Dll {
    fn connect(st: &Arc<AppState>) -> Self {
        let (client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(handle_uplay_aux(server, st.clone()));
        Self { io: client }
    }

    async fn call(&mut self, req: Req) -> Rsp {
        write_frame(&mut self.io, &req.encode_to_vec()).await.unwrap();
        let f = timeout(WAIT, read_frame(&mut self.io)).await.expect("reply timed out").unwrap().expect("pipe closed");
        Rsp::decode(f.as_slice()).unwrap()
    }

    async fn init(&mut self) -> InitRsp {
        let rsp = self.call(Req { request_id: Some(1), init_req: Some(InitReq { uplay_id: UNO, dev_args: None }), activate_req: None }).await;
        assert_eq!(rsp.request_id, Some(1));
        rsp.init_rsp.expect("InitRsp")
    }

    async fn activate(&mut self, id: u32, a: ActivateReq) -> ActivateRsp {
        let rsp = self.call(Req { request_id: Some(id), init_req: None, activate_req: Some(a) }).await;
        assert_eq!(rsp.request_id, Some(id), "the reply echoes the request id");
        assert!(rsp.init_rsp.is_none());
        rsp.activate_rsp.expect("ActivateRsp")
    }

    async fn token(&mut self, id: u32, request_token: &[u8]) -> GetCachedOrFreshTokenRsp {
        let t = GetCachedOrFreshTokenReq { request_token: request_token.to_vec(), secure_dlc_enabled: true };
        let a = self.activate(id, ActivateReq { get_cached_or_fresh_token_req: Some(t), ..Default::default() }).await;
        assert!(a.get_burn_ticket_rsp.is_none());
        a.get_cached_or_fresh_token_rsp.expect("GetCachedOrFreshTokenRsp")
    }
}

#[tokio::test]
async fn unos_init_request_gets_success_with_the_daemon_pid() {
    let st = state(None);
    let mut dll = Dll::connect(&st);
    // The exact bytes UNO.exe sent: Req { requestId: 1, initReq { uplayId: 3352 } }.
    write_frame(&mut dll.io, &[0x08, 0x01, 0x12, 0x03, 0x08, 0x98, 0x1a]).await.unwrap();
    let f = timeout(WAIT, read_frame(&mut dll.io)).await.unwrap().unwrap().unwrap();
    let rsp = Rsp::decode(f.as_slice()).unwrap();
    assert_eq!(rsp, Rsp::init(Some(1), InitRsp::success(std::process::id())));
    let init = rsp.init_rsp.unwrap();
    assert_eq!(init.result, InitResult::Success as i32);
    assert!(init.addons_to_validate.is_empty());
}

#[tokio::test]
async fn without_a_provider_activation_reports_offline_at_once() {
    let st = state(None);
    let mut dll = Dll::connect(&st);
    dll.init().await;
    let t = timeout(Duration::from_secs(1), dll.token(2, b"REQ")).await.expect("no wait for a sign-in");
    assert_eq!(t.result, OperationResult::ConnectionError as i32);
    assert_eq!(t.error_code, Some(ErrorType::NoOnlineConnection as u32));
    assert_eq!((t.game_token, t.ownership_list), (None, None));

    let b = GetBurnTicketReq { request_token: b"REQ".to_vec() };
    let a = dll.activate(3, ActivateReq { get_burn_ticket_req: Some(b), ..Default::default() }).await;
    let b = a.get_burn_ticket_rsp.expect("GetBurnTicketRsp");
    assert_eq!(b.result, OperationResult::ConnectionError as i32);
    assert_eq!((b.burn_ticket, b.grace_period_sec), (None, None));
}

#[tokio::test]
async fn game_token_is_cached_until_invalidated() {
    let d = Arc::new(FakeDenuvo::default());
    let st = state(Some(d.clone()));
    let mut dll = Dll::connect(&st);
    dll.init().await;

    let t = dll.token(2, b"REQ-A").await;
    assert_eq!(t.result, OperationResult::Ok as i32);
    assert_eq!(t.error_code, None);
    assert_eq!(t.game_token.as_deref(), Some(&b"TOKEN1"[..]));
    assert_eq!(t.ownership_list.as_deref(), Some(&b"OWN"[..]));
    {
        let calls = d.token_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!((calls[0].uplay_id, calls[0].request_token.as_slice(), calls[0].secure_dlc_enabled), (UNO, &b"REQ-A"[..], true));
        assert_eq!(calls[0].session.as_ref().map(|s| s.ticket.as_str()), Some("UBI_TICKET"), "the provider gets the session");
    }

    // Same profile, product and secure-DLC flag: the cached token, no new activation (a second connection shares the
    // cache). Denuvo's request token carries a fresh nonce every time, so a different one still gets it.
    let mut dll2 = Dll::connect(&st);
    dll2.init().await;
    assert_eq!(dll2.token(2, b"REQ-A").await.game_token.as_deref(), Some(&b"TOKEN1"[..]));
    assert_eq!(dll.token(3, b"REQ-B").await.game_token.as_deref(), Some(&b"TOKEN1"[..]));
    assert_eq!(d.token_calls.lock().unwrap().len(), 1);

    // Invalidate (the game rejected it): acknowledged with an empty ActivateRsp; the next request activates again.
    let a = dll.activate(4, ActivateReq { invalidate_cached_token_req: Some(InvalidateCachedTokenReq {}), ..Default::default() }).await;
    assert_eq!(a, ActivateRsp::default());
    assert_eq!(dll.token(5, b"REQ-C").await.game_token.as_deref(), Some(&b"TOKEN2"[..]));
    let calls = d.token_calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].request_token.as_slice(), b"REQ-C", "demux gets the new request token");
}

#[tokio::test]
async fn failures_are_not_cached_and_carry_the_error_code() {
    let d = Arc::new(FakeDenuvo {
        fail: Some(ActivationError::new(OperationResult::InvalidArgument, Some(ErrorType::ActivationLimitExceeded))),
        ..Default::default()
    });
    let st = state(Some(d.clone()));
    let mut dll = Dll::connect(&st);
    dll.init().await;
    for id in [2, 3] {
        let t = dll.token(id, b"REQ").await;
        assert_eq!(t.result, OperationResult::InvalidArgument as i32);
        assert_eq!(t.error_code, Some(ErrorType::ActivationLimitExceeded as u32));
        assert_eq!(t.game_token, None);
    }
    assert_eq!(d.token_calls.lock().unwrap().len(), 2, "a failure is retried, not cached");
}

#[tokio::test]
async fn burn_ticket_comes_from_the_provider() {
    let d = Arc::new(FakeDenuvo::default());
    let st = state(Some(d.clone()));
    let mut dll = Dll::connect(&st);
    dll.init().await;
    let a = dll.activate(2, ActivateReq { get_burn_ticket_req: Some(GetBurnTicketReq { request_token: b"BREQ".to_vec() }), ..Default::default() }).await;
    assert!(a.get_cached_or_fresh_token_rsp.is_none());
    let b = a.get_burn_ticket_rsp.unwrap();
    assert_eq!(b.result, OperationResult::Ok as i32);
    assert_eq!(b.burn_ticket.as_deref(), Some(&b"BURN"[..]));
    assert_eq!(b.grace_period_sec, Some(3600));
    let calls = d.burn_calls.lock().unwrap();
    assert_eq!((calls.len(), calls[0].uplay_id, calls[0].request_token.as_slice()), (1, UNO, &b"BREQ"[..]));
}

#[tokio::test]
async fn unknown_requests_are_skipped_without_dropping_the_connection() {
    let st = state(None);
    let mut dll = Dll::connect(&st);
    write_frame(&mut dll.io, &[0xff, 0xff, 0xff]).await.unwrap(); // not protobuf
    write_frame(&mut dll.io, &Req { request_id: Some(9), init_req: None, activate_req: None }.encode_to_vec()).await.unwrap(); // empty
    assert_eq!(dll.init().await.result, InitResult::Success as i32);
}

#[tokio::test]
async fn aux_connection_counts_as_a_game_connection() {
    let st = state(None);
    assert!(!st.game_served());
    let mut dll = Dll::connect(&st);
    dll.init().await;
    assert!(st.game_served());
    assert!(st.game_idle_since().is_none(), "open");
    drop(dll);
    for _ in 0..100 {
        if st.game_idle_since().is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("closing the aux connection did not mark the game idle");
}

/// Seals by prefixing the context (the cache logic is under test here, not DPAPI).
struct TestSealer;

impl daisy_daemon::launch_cache::Sealer for TestSealer {
    fn seal(&self, plain: &[u8], context: &[u8]) -> std::io::Result<Vec<u8>> {
        Ok([context, b"|", plain].concat())
    }
    fn open(&self, sealed: &[u8], context: &[u8]) -> std::io::Result<Vec<u8>> {
        let rest = sealed.strip_prefix(context).and_then(|r| r.strip_prefix(b"|")).ok_or_else(|| std::io::Error::other("wrong key"))?;
        Ok(rest.to_vec())
    }
}

/// Game tokens survive a relaunch on disk (keyed by profile, product and secure DLC, not by the per-launch request
/// token): the next launch answers before its sign-in has finished, without demux;
/// `InvalidateCachedTokenReq` clears the disk copy too, so the following request goes to demux again.
#[tokio::test]
async fn game_tokens_are_kept_on_disk_across_launches_until_invalidated() {
    use daisy_daemon::launch_cache::{SealedDir, TokenCache};
    let dir = tempfile::tempdir().unwrap();
    let cache = || Arc::new(TokenCache::new(SealedDir::new(dir.path(), Arc::new(TestSealer))));

    // First launch: demux answers and the token is stored.
    let denuvo = Arc::new(FakeDenuvo::default());
    let st = Arc::new(
        AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), UNO).with_denuvo(denuvo.clone()).with_token_cache(cache()).with_session(session()),
    );
    let mut dll = Dll::connect(&st);
    dll.init().await;
    assert_eq!(dll.token(2, b"REQ").await.game_token.as_deref(), Some(&b"TOKEN1"[..]));
    assert_eq!(denuvo.token_calls.lock().unwrap().len(), 1);

    // Second launch (a new state): the sign-in is still running, the token comes from disk without asking demux.
    let denuvo = Arc::new(FakeDenuvo::default());
    let st = Arc::new(
        AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), UNO)
            .with_init_timeout(Duration::from_secs(60))
            .with_denuvo(denuvo.clone())
            .with_token_cache(cache())
            .expect_session("prof-1"),
    );
    let mut dll = Dll::connect(&st);
    dll.init().await;
    // The game's request token has a new nonce: the stored token is still the one for this profile and product.
    let t = dll.token(2, b"REQ-NEXT-LAUNCH").await;
    assert_eq!((t.game_token.as_deref(), t.ownership_list.as_deref()), (Some(&b"TOKEN1"[..]), Some(&b"OWN"[..])));
    assert!(denuvo.token_calls.lock().unwrap().is_empty(), "no demux, no wait for the sign-in");

    // Invalidated: memory and disk dropped; the next request (once signed in) goes to demux and is stored again.
    let a = dll.activate(3, ActivateReq { invalidate_cached_token_req: Some(InvalidateCachedTokenReq {}), ..Default::default() }).await;
    assert_eq!(a, ActivateRsp::default());
    assert!(cache().load("prof-1", UNO, true, std::time::SystemTime::now()).is_none(), "disk copy removed");
    st.set_session(session());
    assert_eq!(dll.token(4, b"REQ").await.game_token.as_deref(), Some(&b"TOKEN1"[..]));
    assert_eq!(denuvo.token_calls.lock().unwrap().len(), 1, "fresh from demux");
    assert!(cache().load("prof-1", UNO, true, std::time::SystemTime::now()).is_some(), "and stored again");

    // Until invalidated again, every request reuses it.
    assert_eq!(dll.token(5, b"OTHER").await.game_token.as_deref(), Some(&b"TOKEN1"[..]));
    assert_eq!(denuvo.token_calls.lock().unwrap().len(), 1);
    // Secure DLC is part of the key.
    assert!(cache().load("prof-1", UNO, false, std::time::SystemTime::now()).is_none());
}
