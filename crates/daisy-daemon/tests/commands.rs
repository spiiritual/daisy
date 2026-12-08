use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use daisy_daemon::account_choice::{AccountPrefs, OwnershipCache};
use daisy_daemon::accounts::{remember_me_key, AccountStore, MemorySecretStore, SecretStore};
use daisy_daemon::auth::{AccountSession, AuthError, DirectAuth, DirectLogin, LoginStep, SteamTickets, TwoFactorChallenge};
use daisy_daemon::cli::RunArgs;
use daisy_daemon::commands::{self, CommandError, Prompter};
use daisy_daemon::dmx::{DmxError, GameTicket, GameTicketProvider};
use daisy_daemon::games::InstallEntry;
use daisy_daemon::launch_cache::{SealedDir, Sealer, SessionCache};

/// Answers prompts from a script and records what was asked.
#[derive(Default)]
struct Script {
    answers: VecDeque<String>,
    asked: Vec<(String, bool)>,
    notices: Vec<String>,
}

impl Script {
    fn new(answers: &[&str]) -> Self {
        Self { answers: answers.iter().map(|s| s.to_string()).collect(), ..Default::default() }
    }
}

impl Prompter for Script {
    fn ask(&mut self, prompt: &str) -> std::io::Result<String> {
        self.asked.push((prompt.into(), false));
        Ok(self.answers.pop_front().expect("unexpected prompt"))
    }
    fn ask_secret(&mut self, prompt: &str) -> std::io::Result<String> {
        self.asked.push((prompt.into(), true));
        Ok(self.answers.pop_front().expect("unexpected prompt"))
    }
    fn notice(&mut self, message: &str) {
        self.notices.push(message.into());
    }
}

fn session(profile: &str, ticket: &str) -> AccountSession {
    AccountSession {
        profile_id: profile.into(),
        user_id: format!("user-{profile}"),
        username: "acct".into(),
        display_name: "Display".into(),
        email: "person@example.com".into(),
        ticket: ticket.into(),
        session_id: "sess".into(),
        ..Default::default()
    }
}

/// A scripted UbiServices: `two_fa` makes password sign-in ask for a code (only `"123456"` passes).
#[derive(Default)]
struct FakeDirect {
    two_fa: bool,
    refresh: Scripted,
    exchange: Scripted,
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl DirectAuth for FakeDirect {
    async fn login_password(&self, email: &str, password: &str) -> Result<LoginStep, AuthError> {
        self.calls.lock().unwrap().push(format!("password {email} {password}"));
        if self.two_fa {
            return Ok(LoginStep::TwoFactorRequired(TwoFactorChallenge::new("2FA")));
        }
        Ok(LoginStep::Done(login("prof-1", "T1", Some("RM1"))))
    }
    async fn submit_two_factor(&self, _c: &TwoFactorChallenge, code: &str) -> Result<DirectLogin, AuthError> {
        self.calls.lock().unwrap().push(format!("2fa {code}"));
        if code != "123456" {
            return Err(AuthError::HttpStatus(401, "Invalid 2FA code".into()));
        }
        Ok(login("prof-1", "T1", Some("RM1")))
    }
    async fn refresh_remember_me(&self, ticket: &str) -> Result<DirectLogin, AuthError> {
        self.calls.lock().unwrap().push(format!("refresh {ticket}"));
        scripted(&self.refresh, "refresh")
    }
    async fn exchange_ubi_ticket(&self, ticket: &str, remember_me: bool) -> Result<DirectLogin, AuthError> {
        self.calls.lock().unwrap().push(format!("exchange {ticket} {remember_me}"));
        scripted(&self.exchange, "exchange")
    }
}

type Scripted = Option<Result<DirectLogin, (u16, String)>>;

fn scripted(r: &Scripted, what: &str) -> Result<DirectLogin, AuthError> {
    r.clone().unwrap_or_else(|| panic!("no {what} scripted")).map_err(|(code, msg)| AuthError::HttpStatus(code, msg))
}

/// A sign-in for `profile` with launcher ticket `ticket` and optional remember-me ticket.
fn login(profile: &str, ticket: &str, rm: Option<&str>) -> DirectLogin {
    DirectLogin { session: session(profile, ticket), remember_me_ticket: rm.map(String::from) }
}


#[derive(Default)]
struct FakeTickets {
    fail: bool,
    /// Demux refuses to authenticate this UbiServices ticket.
    reject_ticket: Option<&'static str>,
    calls: Mutex<Vec<(String, u32, bool)>>,
}

#[async_trait]
impl GameTicketProvider for FakeTickets {
    async fn game_ticket(&self, s: &AccountSession, steam: &SteamTickets, product_id: u32) -> Result<GameTicket, DmxError> {
        let no_steam = steam.ticket.is_none() && steam.ticket_b64.is_none() && steam.session_ticket_hex.is_none();
        self.calls.lock().unwrap().push((s.ticket.clone(), product_id, no_steam));
        if self.reject_ticket == Some(s.ticket.as_str()) {
            return Err(DmxError::AuthRejected(Some(2)));
        }
        if self.fail {
            return Err(DmxError::TicketRefused { result: Some(3) });
        }
        Ok(GameTicket::new("GAME_TICKET"))
    }
}

fn store() -> (tempfile::TempDir, Arc<MemorySecretStore>, AccountStore<Arc<MemorySecretStore>>) {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = AccountStore::new(dir.path().join("accounts.json"), secrets.clone());
    (dir, secrets, store)
}

/// The remember-me ticket stored for `profile`.
fn remembered(secrets: &MemorySecretStore, profile: &str) -> Option<String> {
    secrets.get(&remember_me_key(profile)).unwrap()
}

#[tokio::test]
async fn login_prompts_and_stores() {
    let (_d, secrets, store) = store();
    let auth = FakeDirect::default();
    let mut p = Script::new(&["  person@example.com ", " pass word "]);
    let a = commands::login(&auth, &store, None, &mut p).await.unwrap();
    assert_eq!((a.profile_id.as_str(), a.default), ("prof-1", true));
    assert_eq!(p.asked, vec![("Ubisoft account email: ".to_string(), false), ("Password: ".to_string(), true)]);
    // Email trimmed, password exactly as typed.
    assert_eq!(*auth.calls.lock().unwrap(), ["password person@example.com  pass word "]);
    assert_eq!(remembered(&secrets, "prof-1").as_deref(), Some("RM1"));

    // --email skips that prompt.
    let mut p = Script::new(&["pw"]);
    commands::login(&auth, &store, Some("x@y.z".into()), &mut p).await.unwrap();
    assert_eq!(p.asked.len(), 1);
}

#[tokio::test]
async fn login_with_2fa_retries_a_wrong_code() {
    let (_d, _s, store) = store();
    let auth = FakeDirect { two_fa: true, ..Default::default() };
    let mut p = Script::new(&["e@x.y", "pw", "111111", "123456"]);
    let a = commands::login(&auth, &store, None, &mut p).await.unwrap();
    assert_eq!(a.profile_id, "prof-1");
    assert_eq!(p.asked.iter().filter(|(q, _)| q.contains("Two-factor")).count(), 2);
    assert_eq!(p.notices.len(), 1);

    // Three wrong codes and it gives up, storing nothing.
    let (_d, secrets, store) = self::store();
    let mut p = Script::new(&["e@x.y", "pw", "1", "2", "3"]);
    let err = commands::login(&auth, &store, None, &mut p).await.unwrap_err();
    assert!(matches!(err, CommandError::Auth(AuthError::HttpStatus(401, _))), "{err:?}");
    assert!(store.list().unwrap().is_empty() && secrets.keys().is_empty());
}

#[tokio::test]
async fn login_refuses_empty_input() {
    let (_d, _s, store) = store();
    let auth = FakeDirect::default();
    assert!(matches!(commands::login(&auth, &store, None, &mut Script::new(&[" "])).await, Err(CommandError::Input(_))));
    assert!(matches!(commands::login(&auth, &store, None, &mut Script::new(&["e@x.y", ""])).await, Err(CommandError::Input(_))));
    assert!(auth.calls.lock().unwrap().is_empty());
}

fn install_game(root: &Path) -> (PathBuf, Vec<InstallEntry>) {
    let dir = root.join("UNO");
    let exe = dir.join(r"Executables\Exe\UNO.exe");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"MZ").unwrap();
    fs::write(dir.join(r"Executables\Exe\crashUploader.exe"), b"MZ").unwrap();
    let reg = vec![InstallEntry { key: "3352".into(), install_dir: Some(format!("{}/", dir.to_string_lossy().replace('\\', "/"))) }];
    (exe, reg)
}

fn refreshed(rm: Option<&str>) -> Scripted {
    Some(Ok(login("prof-1", "FRESH_TICKET", rm)))
}

fn uno() -> RunArgs {
    RunArgs { product_id: 3352, ..Default::default() }
}

#[tokio::test]
async fn prepare_run_refreshes_and_fetches_the_game_ticket() {
    let games = tempfile::tempdir().unwrap();
    let (exe, reg) = install_game(games.path());
    let (_d, secrets, store) = store();
    store.save_login(&login("prof-1", "OLD", Some("RM1"))).unwrap();

    let auth = FakeDirect { refresh: refreshed(Some("RM2")), ..Default::default() };
    let demux = FakeTickets::default();
    let args = RunArgs { product_id: 3352, game_args: vec!["-x".into()], ..Default::default() };
    let run = commands::prepare_run(&args, &store, &auth, Some(&demux), &reg).await.unwrap();

    assert_eq!(run.target.executable, exe);
    assert_eq!(run.target.working_dir, exe.parent().unwrap());
    assert_eq!(run.target.install_dir, games.path().join("UNO"));
    assert_eq!(run.target.game_args, ["-x"]);
    assert_eq!(run.target.product_id, 3352);
    assert_eq!(run.target.account.profile_id, "prof-1");
    assert_eq!(run.session.ticket, "FRESH_TICKET");
    assert_eq!(run.session.game_ticket.as_deref(), Some("GAME_TICKET"));
    assert_eq!(*auth.calls.lock().unwrap(), ["refresh RM1"]);
    // demux is asked with the fresh session, for this product, with no Steam proof.
    assert_eq!(*demux.calls.lock().unwrap(), [("FRESH_TICKET".to_string(), 3352, true)]);
    assert_eq!(remembered(&secrets, "prof-1").as_deref(), Some("RM2"), "rotated ticket kept");
}

#[tokio::test]
async fn prepare_run_without_demux_or_rotation() {
    let games = tempfile::tempdir().unwrap();
    let (_exe, reg) = install_game(games.path());
    let (_d, secrets, store) = store();
    store.save_login(&login("prof-1", "OLD", Some("RM1"))).unwrap();
    let auth = FakeDirect { refresh: refreshed(None), ..Default::default() };

    let run = commands::prepare_run(&uno(), &store, &auth, None, &reg).await.unwrap();
    assert_eq!(run.session.game_ticket, None);
    assert_eq!(remembered(&secrets, "prof-1").as_deref(), Some("RM1"));

    // A failing demux falls back to the launcher ticket rather than failing the launch.
    let demux = FakeTickets { fail: true, ..Default::default() };
    let run = commands::prepare_run(&uno(), &store, &auth, Some(&demux), &reg).await.unwrap();
    assert_eq!(run.session.game_ticket, None);
}

#[tokio::test]
async fn prepare_run_picks_the_named_account() {
    let games = tempfile::tempdir().unwrap();
    let (_exe, reg) = install_game(games.path());
    let (_d, _s, store) = store();
    store.save_login(&login("prof-1", "A", Some("RM_A"))).unwrap();
    let mut second = login("prof-2", "B", Some("RM_B"));
    second.session.display_name = "Second".into();
    store.save_login(&second).unwrap();

    let auth = FakeDirect { refresh: refreshed(None), ..Default::default() };
    let args = RunArgs { product_id: 3352, account: Some("second".into()), ..Default::default() };
    let run = commands::prepare_run(&args, &store, &auth, None, &reg).await.unwrap();
    assert_eq!(run.target.account.profile_id, "prof-2");
    assert_eq!(*auth.calls.lock().unwrap(), ["refresh RM_B"]);
}

#[tokio::test]
async fn prepare_run_errors_before_and_after_the_network() {
    let games = tempfile::tempdir().unwrap();
    let (exe, reg) = install_game(games.path());
    let (_d, _s, store) = store();
    let auth = FakeDirect { refresh: Some(Err((401, "expired".into()))), ..Default::default() };

    // Not installed, and no --exe: fails before any account or network work.
    let err = commands::prepare_run(&RunArgs { product_id: 9999, ..Default::default() }, &store, &auth, None, &reg).await.unwrap_err();
    assert!(matches!(err, CommandError::GameNotInstalled(9999)), "{err:?}");
    // A missing --exe target.
    let args = RunArgs { product_id: 3352, exe: Some("nope.exe".into()), ..Default::default() };
    assert!(matches!(commands::prepare_run(&args, &store, &auth, None, &reg).await, Err(CommandError::ExecutableMissing(_))));
    // No account stored.
    let args = uno();
    assert!(matches!(commands::prepare_run(&args, &store, &auth, None, &reg).await, Err(CommandError::Account(_))));
    assert!(auth.calls.lock().unwrap().is_empty());

    // The stored sign-in was refused.
    store.save_login(&login("prof-1", "A", Some("RM_A"))).unwrap();
    let err = commands::prepare_run(&args, &store, &auth, None, &reg).await.unwrap_err();
    assert!(matches!(err, CommandError::SignInExpired { .. }), "{err:?}");
    assert!(err.to_string().contains("login"), "{err}");

    // --exe works relative to the install dir, and absolute for a game the registry doesn't know.
    let ok = FakeDirect { refresh: refreshed(None), ..Default::default() };
    let args = RunArgs { product_id: 3352, exe: Some(r"Executables\Exe\UNO.exe".into()), ..Default::default() };
    assert_eq!(commands::prepare_run(&args, &store, &ok, None, &reg).await.unwrap().target.executable, exe);
    let args = RunArgs { product_id: 9999, exe: Some(exe.clone()), ..Default::default() };
    assert_eq!(commands::prepare_run(&args, &store, &ok, None, &reg).await.unwrap().target.executable, exe);
}

/// Seals by prefixing the context (tests only care about the cache logic, not DPAPI).
struct TestSealer;

impl Sealer for TestSealer {
    fn seal(&self, plain: &[u8], context: &[u8]) -> std::io::Result<Vec<u8>> {
        Ok([context, b"|", plain].concat())
    }
    fn open(&self, sealed: &[u8], context: &[u8]) -> std::io::Result<Vec<u8>> {
        let rest = sealed.strip_prefix(context).and_then(|r| r.strip_prefix(b"|")).ok_or_else(|| std::io::Error::other("wrong key"))?;
        Ok(rest.to_vec())
    }
}

/// A session that is valid for another `hours`.
fn expiring_in_hours(mut s: AccountSession, hours: u64) -> AccountSession {
    let at = std::time::SystemTime::now() + std::time::Duration::from_secs(hours * 3600);
    let secs = at.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    // Days to a civil date, inverse of the parser under test.
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    s.expiration = Some(format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.0000000Z", rem / 3600, rem / 60 % 60, rem % 60));
    s
}

#[tokio::test]
async fn run_reuses_a_cached_session_and_refreshes_when_demux_refuses_it() {
    use commands::SessionSource;
    let (_d, _s, store) = store();
    store.save_login(&login("prof-1", "OLD", Some("RM1"))).unwrap();
    let account = store.resolve(None).unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    let cache = SessionCache::new(SealedDir::new(cache_dir.path(), Arc::new(TestSealer)));
    let mut fresh = login("prof-1", "FRESH_TICKET", Some("RM1"));
    fresh.session = expiring_in_hours(fresh.session, 2);
    let auth = FakeDirect { refresh: Some(Ok(fresh)), ..Default::default() };

    // Nothing cached: a refresh, kept for next time.
    let demux = FakeTickets::default();
    let (s, source) = commands::authenticate_run(&store, &auth, &account, 3352, Some(&demux), Some(&cache)).await.unwrap();
    assert_eq!((source, s.ticket.as_str(), s.game_ticket.as_deref()), (SessionSource::Refresh, "FRESH_TICKET", Some("GAME_TICKET")));
    assert_eq!(auth.calls.lock().unwrap().len(), 1);

    // Next launch: the cached session, no UbiServices call at all.
    let (s, source) = commands::authenticate_run(&store, &auth, &account, 3352, Some(&demux), Some(&cache)).await.unwrap();
    assert_eq!((source, s.ticket.as_str(), s.game_ticket.as_deref()), (SessionSource::Cache, "FRESH_TICKET", Some("GAME_TICKET")));
    assert_eq!(auth.calls.lock().unwrap().len(), 1, "no refresh");

    // Demux refuses the cached ticket: dropped, signed in again, ticket fetched with the new session.
    let mut newer = login("prof-1", "NEWER_TICKET", Some("RM1"));
    newer.session = expiring_in_hours(newer.session, 2);
    let auth = FakeDirect { refresh: Some(Ok(newer)), ..Default::default() };
    let demux = FakeTickets { reject_ticket: Some("FRESH_TICKET"), ..Default::default() };
    let (s, source) = commands::authenticate_run(&store, &auth, &account, 3352, Some(&demux), Some(&cache)).await.unwrap();
    assert_eq!((source, s.ticket.as_str(), s.game_ticket.as_deref()), (SessionSource::Refresh, "NEWER_TICKET", Some("GAME_TICKET")));
    let tickets: Vec<String> = demux.calls.lock().unwrap().iter().map(|c| c.0.clone()).collect();
    assert_eq!(tickets, ["FRESH_TICKET", "NEWER_TICKET"]);
    assert_eq!(cache.load("prof-1", std::time::SystemTime::now()).unwrap().ticket, "NEWER_TICKET", "the new session replaced it");

    // Under an hour left (it could expire mid-match): not reused.
    let mut short = login("prof-1", "SHORT", Some("RM1"));
    short.session = expiring_in_hours(short.session, 0);
    cache.save(&short.session);
    let auth = FakeDirect { refresh: refreshed(Some("RM1")), ..Default::default() };
    let (_, source) = commands::authenticate_run(&store, &auth, &account, 3352, None, Some(&cache)).await.unwrap();
    assert_eq!(source, SessionSource::Refresh);

    // A session without a usable expiration is never cached: every launch refreshes.
    let (_d, _s, store) = self::store();
    store.save_login(&login("prof-9", "X", Some("RM9"))).unwrap();
    let account = store.resolve(None).unwrap();
    let auth = FakeDirect { refresh: Some(Ok(login("prof-9", "NO_EXPIRY", None))), ..Default::default() };
    for _ in 0..2 {
        let (_, source) = commands::authenticate_run(&store, &auth, &account, 3352, None, Some(&cache)).await.unwrap();
        assert_eq!(source, SessionSource::Refresh);
    }
}

#[test]
fn removing_an_account_clears_its_launch_caches() {
    use daisy_daemon::launch_cache::TokenCache;
    use daisy_daemon::uplay_aux::GameToken;
    let (_d, secrets, store) = store();
    store.save_login(&login("prof-1", "A", Some("RM_A"))).unwrap();
    store.save_login(&login("prof-2", "B", Some("RM_B"))).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sessions = SessionCache::new(SealedDir::new(dir.path().join("sessions"), Arc::new(TestSealer)));
    let tokens = TokenCache::new(SealedDir::new(dir.path().join("activations"), Arc::new(TestSealer)));
    let now = std::time::SystemTime::now();
    let token = GameToken { game_token: b"GT".to_vec(), ownership_list: None };
    let prefs = AccountPrefs::in_dir(dir.path());
    let ownership = OwnershipCache::in_dir(dir.path());
    for p in ["prof-1", "prof-2"] {
        sessions.save(&expiring_in_hours(session(p, "T"), 2));
        tokens.store(p, 3352, false, &token, now);
        ownership.record(p, &[1843, 3352]).unwrap();
    }
    prefs.set(1843, None, "prof-1").unwrap();
    prefs.set(1843, Some("76561198000000001"), "prof-1").unwrap();
    prefs.set(3352, None, "prof-2").unwrap();
    let caches = commands::AccountCaches { sessions: Some(&sessions), tokens: Some(&tokens), prefs: Some(&prefs), ownership: Some(&ownership) };

    let removed = commands::remove_account(&store, "prof-1", caches).unwrap();
    assert_eq!(removed.profile_id, "prof-1");
    assert_eq!(remembered(&secrets, "prof-1"), None);
    assert!(sessions.load("prof-1", now).is_none(), "cached session gone");
    assert!(tokens.load("prof-1", 3352, false, now).is_none(), "Denuvo tokens gone");
    assert_eq!(prefs.preferred(1843, Some("76561198000000001")).unwrap(), Vec::<String>::new(), "its game preferences gone");
    assert_eq!(ownership.load().owns("prof-1", 1843), None, "what it owned is forgotten");
    // The other account keeps its caches and preferences.
    assert!(sessions.load("prof-2", now).is_some());
    assert!(tokens.load("prof-2", 3352, false, now).is_some());
    assert_eq!(prefs.preferred(3352, None).unwrap(), ["prof-2"]);
    assert_eq!(ownership.load().owns("prof-2", 1843), Some(true));
    // An unknown account changes nothing.
    assert!(commands::remove_account(&store, "nobody", caches).is_err());
    assert!(sessions.load("prof-2", now).is_some());
    assert_eq!(prefs.list().unwrap().len(), 1);
}

#[test]
fn preferring_an_account_needs_it_stored_and_lists_as_json() {
    let (_d, _s, store) = store();
    let mut alt = login("prof-2", "B", Some("RM_B"));
    alt.session.display_name = "Alt".into();
    store.save_login(&login("prof-1", "A", Some("RM_A"))).unwrap();
    store.save_login(&alt).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let prefs = AccountPrefs::in_dir(dir.path());

    // By profile id or by name; the profile id is what is kept.
    let a = commands::prefer_account(&store, &prefs, 1843, "Alt", Some("76561198000000001")).unwrap();
    assert_eq!(a.profile_id, "prof-2");
    commands::prefer_account(&store, &prefs, 1843, "prof-1", None).unwrap();
    let err = commands::prefer_account(&store, &prefs, 1843, "nobody", None).unwrap_err();
    assert!(matches!(err, CommandError::Account(_)), "{err:?}");
    assert_eq!(prefs.list().unwrap().len(), 2, "an unknown account saves nothing");

    let all = commands::prefs_json(&prefs.list().unwrap(), &store.list().unwrap(), None);
    assert_eq!(
        all,
        serde_json::json!([
            { "product_id": 1843, "steam_id": null, "profile_id": "prof-1", "display_name": "Display", "username": "acct", "stored": true },
            { "product_id": 1843, "steam_id": "76561198000000001", "profile_id": "prof-2", "display_name": "Alt", "username": "acct", "stored": true },
        ])
    );
    // For one Steam account: its own and the ones for every Steam account, not another Steam account's.
    let other = commands::prefs_json(&prefs.list().unwrap(), &store.list().unwrap(), Some("76561198000000002"));
    assert_eq!(other.as_array().unwrap().len(), 1);
    assert!(commands::format_prefs(&prefs.list().unwrap(), &store.list().unwrap(), None).contains("Steam 76561198000000001"));
}

/// UbiServices with one stored remember-me ticket per account: `RM_<profile>` refreshes to `TICKET_<profile>`.
#[derive(Default)]
struct PerAccountAuth {
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl DirectAuth for PerAccountAuth {
    async fn login_password(&self, _e: &str, _p: &str) -> Result<LoginStep, AuthError> {
        unreachable!()
    }
    async fn submit_two_factor(&self, _c: &TwoFactorChallenge, _code: &str) -> Result<DirectLogin, AuthError> {
        unreachable!()
    }
    async fn refresh_remember_me(&self, ticket: &str) -> Result<DirectLogin, AuthError> {
        self.calls.lock().unwrap().push(ticket.to_string());
        match ticket.strip_prefix("RM_") {
            Some("expired") => Err(AuthError::HttpStatus(401, "expired".into())),
            Some(p) => Ok(login(p, &format!("TICKET_{p}"), Some(ticket))),
            None => Err(AuthError::HttpStatus(500, "?".into())),
        }
    }
    async fn exchange_ubi_ticket(&self, _t: &str, _rm: bool) -> Result<DirectLogin, AuthError> {
        unreachable!()
    }
}

/// Demux that gives a game ticket only to the profiles in `owners`; others get `refusal`.
struct OwnerTickets {
    owners: &'static [&'static str],
    refusal: fn(u32) -> DmxError,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl GameTicketProvider for OwnerTickets {
    async fn game_ticket(&self, s: &AccountSession, _steam: &SteamTickets, product_id: u32) -> Result<GameTicket, DmxError> {
        self.asked.lock().unwrap().push(s.profile_id.clone());
        if self.owners.contains(&s.profile_id.as_str()) {
            Ok(GameTicket::new(format!("GAME_{}", s.profile_id)))
        } else {
            Err((self.refusal)(product_id))
        }
    }
}

fn not_owned(product_id: u32) -> DmxError {
    DmxError::NotOwned { product_id, result: Some(2) }
}

fn two_accounts() -> (tempfile::TempDir, AccountStore<Arc<MemorySecretStore>>, Vec<daisy_daemon::accounts::StoredAccount>) {
    let (d, _s, store) = store();
    for p in ["main", "alt", "third"] {
        store.save_login(&login(p, "X", Some(&format!("RM_{p}")))).unwrap();
    }
    let accounts = store.list().unwrap();
    (d, store, accounts)
}

#[tokio::test]
async fn a_game_the_first_account_doesnt_own_is_signed_in_with_the_next() {
    let (_d, store, accounts) = two_accounts();
    let auth = PerAccountAuth::default();
    // main (the default, first) doesn't own Siege; alt does.
    let demux = OwnerTickets { owners: &["alt"], refusal: not_owned, asked: Mutex::default() };
    let chosen = commands::authenticate_candidates(&store, &auth, &accounts, 1843, Some(&demux), None).await.unwrap();
    assert_eq!(chosen.account.profile_id, "alt");
    assert_eq!((chosen.session.profile_id.as_str(), chosen.session.game_ticket.as_deref()), ("alt", Some("GAME_alt")));
    assert_eq!(*demux.asked.lock().unwrap(), ["main", "alt"], "stops at the first owner; third never signed in");
    assert_eq!(*auth.calls.lock().unwrap(), ["RM_main", "RM_alt"]);

    // A plain refused ticket (no owned-products list to tell) also moves on.
    let demux = OwnerTickets { owners: &["third"], refusal: |_| DmxError::TicketRefused { result: Some(3) }, asked: Mutex::default() };
    let chosen = commands::authenticate_candidates(&store, &auth, &accounts, 1843, Some(&demux), None).await.unwrap();
    assert_eq!(chosen.account.profile_id, "third");

    // Nobody owns it: the first account that signed in, without a game ticket (the launcher ticket, as before).
    let demux = OwnerTickets { owners: &[], refusal: not_owned, asked: Mutex::default() };
    let chosen = commands::authenticate_candidates(&store, &auth, &accounts, 1843, Some(&demux), None).await.unwrap();
    assert_eq!((chosen.account.profile_id.as_str(), chosen.session.game_ticket.as_deref()), ("main", None));
    assert_eq!(demux.asked.lock().unwrap().len(), 3);

    // Demux unreachable: every account would hit it, so the first account is used as is.
    let demux = OwnerTickets { owners: &["alt"], refusal: |_| DmxError::TimedOut("tcp connected"), asked: Mutex::default() };
    let chosen = commands::authenticate_candidates(&store, &auth, &accounts, 1843, Some(&demux), None).await.unwrap();
    assert_eq!((chosen.account.profile_id.as_str(), demux.asked.lock().unwrap().len()), ("main", 1));

    // Demux off: the first account, nothing asked.
    let chosen = commands::authenticate_candidates(&store, &auth, &accounts, 1843, None, None).await.unwrap();
    assert_eq!(chosen.account.profile_id, "main");
}

#[tokio::test]
async fn an_account_whose_sign_in_is_gone_hands_over_to_the_next() {
    let (_d, secrets, store) = store();
    store.save_login(&login("main", "X", Some("RM_expired"))).unwrap();
    store.save_login(&login("alt", "X", Some("RM_alt"))).unwrap();
    store.save_login(&login("gone", "X", Some("RM_gone"))).unwrap();
    secrets.delete(&remember_me_key("gone")).unwrap();
    let all = store.list().unwrap();
    let auth = PerAccountAuth::default();
    let demux = OwnerTickets { owners: &["main", "alt", "gone"], refusal: not_owned, asked: Mutex::default() };

    // main's saved sign-in is refused, gone's is missing: alt signs in.
    let order = [all[2].clone(), all[0].clone(), all[1].clone()];
    let chosen = commands::authenticate_candidates(&store, &auth, &order, 1843, Some(&demux), None).await.unwrap();
    assert_eq!(chosen.account.profile_id, "alt");
    // The last one failing is the error.
    let err = commands::authenticate_candidates(&store, &auth, &order[..2], 1843, Some(&demux), None).await.unwrap_err();
    assert!(matches!(err, CommandError::SignInExpired { .. }), "{err:?}");
    assert!(commands::authenticate_candidates(&store, &auth, &[], 1843, Some(&demux), None).await.is_err());
}

#[tokio::test]
async fn resolve_run_needs_no_network() {
    let games = tempfile::tempdir().unwrap();
    let (exe, reg) = install_game(games.path());
    let (_d, _s, store) = store();
    store.save_login(&login("prof-1", "OLD", Some("RM1"))).unwrap();
    let t = commands::resolve_run(&RunArgs { product_id: 3352, ..Default::default() }, &store, &reg).unwrap();
    assert_eq!((t.executable, t.account.profile_id.as_str(), t.install_dir), (exe, "prof-1", games.path().join("UNO")));
}

#[test]
fn run_dir_names_the_install_root_for_an_exe_in_a_subfolder() {
    let games = tempfile::tempdir().unwrap();
    let (exe, reg) = install_game(games.path());
    let root = games.path().join("UNO");
    let (_d, _s, store) = store();
    store.save_login(&login("prof-1", "OLD", Some("RM1"))).unwrap();
    let none: Vec<InstallEntry> = Vec::new();

    // A game the registry doesn't list, started by its absolute --exe: without --dir the root is the exe's folder…
    let args = RunArgs { product_id: 9999, exe: Some(exe.clone()), ..Default::default() };
    assert_eq!(commands::resolve_run(&args, &store, &none).unwrap().install_dir, exe.parent().unwrap());
    // …with --dir it is the real root, and the game still starts in the exe's folder.
    let args = RunArgs { dir: Some(root.clone()), ..args };
    let t = commands::resolve_run(&args, &store, &none).unwrap();
    assert_eq!((t.install_dir.as_path(), t.executable.as_path(), t.working_dir.as_path()), (root.as_path(), exe.as_path(), exe.parent().unwrap()));
    // A relative --exe is under --dir; no --exe: the executable is found there.
    let args = RunArgs { product_id: 9999, exe: Some(r"Executables\Exe\UNO.exe".into()), dir: Some(root.clone()), ..Default::default() };
    assert_eq!(commands::resolve_run(&args, &store, &none).unwrap().executable, exe);
    let args = RunArgs { product_id: 9999, dir: Some(root.clone()), ..Default::default() };
    let t = commands::resolve_run(&args, &store, &none).unwrap();
    assert_eq!((t.executable, t.install_dir), (exe.clone(), root.clone()));
    // --dir wins over the registry's folder.
    let elsewhere = games.path().join("Copy");
    fs::create_dir_all(&elsewhere).unwrap();
    let args = RunArgs { product_id: 3352, exe: Some(exe.clone()), dir: Some(elsewhere.clone()), ..Default::default() };
    assert_eq!(commands::resolve_run(&args, &store, &reg).unwrap().install_dir, elsewhere);
    // A --dir that doesn't exist is an input error.
    let args = RunArgs { product_id: 3352, dir: Some(games.path().join("missing")), ..Default::default() };
    assert!(matches!(commands::resolve_run(&args, &store, &reg), Err(CommandError::Input(_))));
}

#[test]
fn listings() {
    use daisy_daemon::accounts::StoredAccount;
    use daisy_daemon::games::InstalledGame;
    let accounts = vec![
        StoredAccount { profile_id: "p1".into(), user_id: "u1".into(), username: "a".into(), display_name: "A".into(), default: true },
        StoredAccount { profile_id: "p2".into(), user_id: "u2".into(), username: "b".into(), display_name: "B".into(), default: false },
    ];
    let text = commands::format_accounts(&accounts);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("* A") && lines[0].ends_with("p1"), "{text}");
    assert!(lines[1].starts_with("  B"), "{text}");
    assert!(commands::format_accounts(&[]).contains("login"));

    let games = vec![InstalledGame { product_id: 3352, install_dir: r"C:\g\UNO".into(), executable: Some(r"C:\g\UNO\UNO.exe".into()) }];
    let text = commands::format_games(&games);
    assert!(text.contains("3352") && text.contains("UNO") && text.contains(r"C:\g\UNO\UNO.exe"), "{text}");
    let missing = vec![InstalledGame { product_id: 1, install_dir: r"C:\g\X".into(), executable: None }];
    assert!(commands::format_games(&missing).contains("--exe"));
}

// ---- Web login completion ----

use daisy_daemon::weblogin::WebLoginCapture;

fn capture(ticket: Option<&str>, rm: Option<&str>) -> WebLoginCapture {
    WebLoginCapture { ticket: ticket.map(String::from), remember_me_ticket: rm.map(String::from), profile_id: Some("prof-1".into()) }
}

fn signed_in(rm: Option<&str>) -> Scripted {
    Some(Ok(login("prof-1", "CONNECT_TICKET", rm)))
}

#[tokio::test]
async fn web_login_with_only_a_ticket_exchanges_it() {
    let (_d, secrets, store) = store();
    let auth = FakeDirect { exchange: signed_in(Some("RM_FROM_EXCHANGE")), ..Default::default() };
    let a = commands::complete_web_login(&auth, &store, &capture(Some("WEB_TICKET"), None)).await.unwrap();
    assert_eq!((a.profile_id.as_str(), a.default), ("prof-1", true));
    assert_eq!(*auth.calls.lock().unwrap(), ["exchange WEB_TICKET true"], "ubi_v1 exchange, asking for a remember-me ticket");
    assert_eq!(remembered(&secrets, "prof-1").as_deref(), Some("RM_FROM_EXCHANGE"));
}

#[tokio::test]
async fn web_login_with_a_remember_me_ticket_saves_it() {
    let (_d, secrets, store) = store();
    // The refresh proves the ticket works under our app id; it may rotate it.
    let auth = FakeDirect { refresh: signed_in(None), ..Default::default() };
    commands::complete_web_login(&auth, &store, &capture(Some("WEB_TICKET"), Some("RM_FROM_PAGE"))).await.unwrap();
    assert_eq!(*auth.calls.lock().unwrap(), ["refresh RM_FROM_PAGE"], "no exchange needed");
    assert_eq!(remembered(&secrets, "prof-1").as_deref(), Some("RM_FROM_PAGE"));

    let (_d, secrets, store) = self::store();
    let auth = FakeDirect { refresh: signed_in(Some("RM_ROTATED")), ..Default::default() };
    commands::complete_web_login(&auth, &store, &capture(None, Some("RM_FROM_PAGE"))).await.unwrap();
    assert_eq!(remembered(&secrets, "prof-1").as_deref(), Some("RM_ROTATED"));
}

#[tokio::test]
async fn web_login_falls_back_to_the_exchange_when_the_page_ticket_is_refused() {
    let (_d, secrets, store) = store();
    let auth = FakeDirect { refresh: Some(Err((401, "wrong app".into()))), exchange: signed_in(Some("RM_X")), ..Default::default() };
    commands::complete_web_login(&auth, &store, &capture(Some("WEB_TICKET"), Some("RM_FROM_PAGE"))).await.unwrap();
    assert_eq!(*auth.calls.lock().unwrap(), ["refresh RM_FROM_PAGE", "exchange WEB_TICKET true"]);
    assert_eq!(remembered(&secrets, "prof-1").as_deref(), Some("RM_X"));

    // With no ticket to fall back on, the refusal is the answer.
    let (_d, _s, store) = self::store();
    let auth = FakeDirect { refresh: Some(Err((401, "expired".into()))), ..Default::default() };
    let err = commands::complete_web_login(&auth, &store, &capture(None, Some("RM_FROM_PAGE"))).await.unwrap_err();
    assert!(matches!(err, CommandError::Auth(AuthError::HttpStatus(401, _))), "{err:?}");
}

#[tokio::test]
async fn web_login_without_any_remember_me_ticket_saves_nothing() {
    // What the capture shows Ubisoft answering upc.exe: "rememberMeTicket": null.
    let (_d, secrets, store) = store();
    let auth = FakeDirect { exchange: signed_in(None), ..Default::default() };
    let err = commands::complete_web_login(&auth, &store, &capture(Some("WEB_TICKET"), None)).await.unwrap_err();
    assert!(matches!(err, CommandError::NoRememberMe { ref account } if account == "Display"), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("Keep me signed in") && text.contains("--cli"), "{text}");
    assert!(!text.contains("WEB_TICKET"));
    assert!(store.list().unwrap().is_empty() && secrets.keys().is_empty());

    // A refused exchange is an error too.
    let auth = FakeDirect { exchange: Some(Err((401, "Ticket is invalid".into()))), ..Default::default() };
    assert!(commands::complete_web_login(&auth, &store, &capture(Some("WEB_TICKET"), None)).await.is_err());
}

const PROFILE: &str = "1946d051-30a5-4323-821f-72c3e3b3e528";

#[test]
fn run_saves_go_to_the_data_dir_unless_overridden() {
    let data = PathBuf::from(r"C:\Users\me\AppData\Local\daisy");
    assert_eq!(commands::run_launcher_dir(None, None, Some(data.clone()), PROFILE, 3352), Some(data.clone()));
    let explicit = PathBuf::from(r"D:\Launcher");
    assert_eq!(commands::run_launcher_dir(Some(explicit.clone()), None, Some(data), PROFILE, 3352), Some(explicit));
    assert_eq!(commands::run_launcher_dir(None, None, None, PROFILE, 3352), None);
}

#[test]
fn run_saves_reuse_the_ubisoft_launchers_existing_savegames() {
    let ubisoft = tempfile::tempdir().unwrap();
    let ubi = ubisoft.path().to_path_buf();
    let data = PathBuf::from(r"C:\Users\me\AppData\Local\daisy");
    // No saves for this profile + product under the Ubisoft launcher: Daisy's own directory.
    assert_eq!(commands::run_launcher_dir(None, Some(ubi.clone()), Some(data.clone()), PROFILE, 3352), Some(data.clone()));
    // Saves for another product, or another profile, don't count.
    std::fs::create_dir_all(ubi.join("savegames").join(PROFILE).join("1843")).unwrap();
    std::fs::create_dir_all(ubi.join("savegames").join("0000aaaa-0000-0000-0000-000000000000").join("3352")).unwrap();
    assert_eq!(commands::run_launcher_dir(None, Some(ubi.clone()), Some(data.clone()), PROFILE, 3352), Some(data.clone()));
    // Existing UNO saves for this profile: the Ubisoft launcher's directory, so InitRsp.17 points at them.
    std::fs::create_dir_all(ubi.join("savegames").join(PROFILE).join("3352")).unwrap();
    assert_eq!(commands::run_launcher_dir(None, Some(ubi.clone()), Some(data.clone()), PROFILE, 3352), Some(ubi.clone()));
    // DAISY_LAUNCHER_DIR still wins.
    let explicit = PathBuf::from(r"D:\Launcher");
    assert_eq!(commands::run_launcher_dir(Some(explicit.clone()), Some(ubi.clone()), Some(data), PROFILE, 3352), Some(explicit));
    // A profile id that isn't usable in a path never matches.
    assert_eq!(commands::run_launcher_dir(None, Some(ubi), None, "../x", 3352), None);
}

// ---- Starting the game through UbisoftGameLauncher.exe ----

const UNO_EXE: &str = r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\UNO\Executables\Exe\UNO.exe";
const UNO_DIR: &str = r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\UNO";
const UNO_EXE_B64: &str =
    "QzpcUHJvZ3JhbSBGaWxlcyAoeDg2KVxVYmlzb2Z0XFViaXNvZnQgR2FtZSBMYXVuY2hlclxnYW1lc1xVTk9cRXhlY3V0YWJsZXNcRXhlXFVOTy5leGU=";
const UNO_DIR_B64: &str = "QzpcUHJvZ3JhbSBGaWxlcyAoeDg2KVxVYmlzb2Z0XFViaXNvZnQgR2FtZSBMYXVuY2hlclxnYW1lc1xVTk8=";

#[test]
fn game_launcher_args_match_the_real_launcher() {
    use std::path::Path;
    // Exactly the captured command line for UNO (3352), with no game arguments.
    let args = commands::game_launcher_args(3352, Path::new(UNO_EXE), Path::new(UNO_DIR), &[], Some(1234));
    assert_eq!(
        args,
        [
            "-gamelauncher_wait_handle", "1234",
            "-upc_uplay_id", "3352",
            "-upc_game_version", "1",
            "-upc_exe_path", UNO_EXE_B64,
            "-upc_working_directory", UNO_DIR_B64,
            "-upc_arguments", "",
        ]
    );
    // The wait handle is optional for the game starter.
    let args = commands::game_launcher_args(3352, Path::new(UNO_EXE), Path::new(UNO_DIR), &[], None);
    assert_eq!(args[0], "-upc_uplay_id");
    assert_eq!(args.len(), 10);
}

#[test]
fn game_arguments_are_joined_then_encoded() {
    use base64::Engine as _;
    let args: Vec<String> = ["-a", "two words", ""].iter().map(|s| s.to_string()).collect();
    assert_eq!(commands::join_game_args(&args), r#"-a "two words" """#);
    let out = commands::game_launcher_args(1, std::path::Path::new("x.exe"), std::path::Path::new("."), &args, None);
    assert_eq!(out.last().unwrap(), "LWEgInR3byB3b3JkcyIgIiI=");
    let decoded = base64::engine::general_purpose::STANDARD.decode(out.last().unwrap()).unwrap();
    assert_eq!(String::from_utf8(decoded).unwrap(), r#"-a "two words" """#);
    assert_eq!(commands::join_game_args(&[]), "");
    assert_eq!(commands::join_game_args(&[r#"say "hi""#.to_string()]), r#""say \"hi\"""#);
}

fn prepared(exe: &Path, install: &Path, args: &[&str]) -> commands::RunTarget {
    commands::RunTarget {
        account: daisy_daemon::accounts::StoredAccount {
            profile_id: "p".into(),
            user_id: "u".into(),
            username: "n".into(),
            display_name: "N".into(),
            default: true,
        },
        product_id: 3352,
        executable: exe.to_path_buf(),
        working_dir: exe.parent().unwrap().to_path_buf(),
        install_dir: install.to_path_buf(),
        game_args: args.iter().map(|s| s.to_string()).collect(),
    }
}

#[test]
fn launch_plan_prefers_the_game_launcher() {
    let run = prepared(Path::new(UNO_EXE), Path::new(UNO_DIR), &[]);
    let launcher = PathBuf::from(r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\UbisoftGameLauncher.exe");
    let plan = commands::plan_launch(&run, Some(&launcher), Some(7));
    assert!(plan.via_game_launcher);
    assert_eq!(plan.program, launcher);
    assert_eq!(plan.current_dir, PathBuf::from(r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher"));
    assert_eq!(plan.args, commands::game_launcher_args(3352, Path::new(UNO_EXE), Path::new(UNO_DIR), &[], Some(7)));
    assert!(plan.args.contains(&UNO_DIR_B64.to_string()), "working directory = the install dir, not the exe's dir");

    // Without one: the exe directly, with its own arguments.
    let run = prepared(Path::new(UNO_EXE), Path::new(UNO_DIR), &["-x"]);
    let plan = commands::plan_launch(&run, None, Some(7));
    assert!(!plan.via_game_launcher);
    assert_eq!((plan.program.as_path(), plan.args.as_slice()), (Path::new(UNO_EXE), &["-x".to_string()][..]));
    assert_eq!(plan.current_dir, Path::new(UNO_EXE).parent().unwrap());
}

#[test]
fn finds_the_game_launcher_in_the_first_dir_that_has_it() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let dirs = [a.path().to_path_buf(), b.path().to_path_buf()];
    assert_eq!(commands::find_game_launcher(&dirs), None);
    fs::write(b.path().join(commands::GAME_LAUNCHER_EXE), b"MZ").unwrap();
    assert_eq!(commands::find_game_launcher(&dirs), Some(b.path().join("UbisoftGameLauncher.exe")));
    fs::write(a.path().join(commands::GAME_LAUNCHER_EXE), b"MZ").unwrap();
    assert_eq!(commands::find_game_launcher(&dirs), Some(a.path().join("UbisoftGameLauncher.exe")));
}
