use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use daisy_daemon::accounts::{remember_me_key, AccountStore, MemorySecretStore, SecretStore};
use daisy_daemon::auth::{AccountSession, AuthError, DirectAuth, DirectLogin, LoginStep, SteamTickets, TwoFactorChallenge};
use daisy_daemon::cli::RunArgs;
use daisy_daemon::commands::{self, CommandError, Prompter};
use daisy_daemon::dmx::{DmxError, GameTicket, GameTicketProvider};
use daisy_daemon::games::InstallEntry;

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
    refresh: Option<Result<DirectLogin, (u16, String)>>,
    exchange: Option<Result<DirectLogin, (u16, String)>>,
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl DirectAuth for FakeDirect {
    async fn login_password(&self, email: &str, password: &str) -> Result<LoginStep, AuthError> {
        self.calls.lock().unwrap().push(format!("password {email} {password}"));
        if self.two_fa {
            return Ok(LoginStep::TwoFactorRequired(TwoFactorChallenge::new("2FA")));
        }
        Ok(LoginStep::Done(DirectLogin { session: session("prof-1", "T1"), remember_me_ticket: Some("RM1".into()) }))
    }
    async fn submit_two_factor(&self, _c: &TwoFactorChallenge, code: &str) -> Result<DirectLogin, AuthError> {
        self.calls.lock().unwrap().push(format!("2fa {code}"));
        if code != "123456" {
            return Err(AuthError::HttpStatus(401, "Invalid 2FA code".into()));
        }
        Ok(DirectLogin { session: session("prof-1", "T1"), remember_me_ticket: Some("RM1".into()) })
    }
    async fn refresh_remember_me(&self, ticket: &str) -> Result<DirectLogin, AuthError> {
        self.calls.lock().unwrap().push(format!("refresh {ticket}"));
        match self.refresh.clone().expect("no refresh scripted") {
            Ok(l) => Ok(l),
            Err((code, msg)) => Err(AuthError::HttpStatus(code, msg)),
        }
    }
    async fn exchange_ubi_ticket(&self, ticket: &str, remember_me: bool) -> Result<DirectLogin, AuthError> {
        self.calls.lock().unwrap().push(format!("exchange {ticket} {remember_me}"));
        match self.exchange.clone().expect("no exchange scripted") {
            Ok(l) => Ok(l),
            Err((code, msg)) => Err(AuthError::HttpStatus(code, msg)),
        }
    }
}

struct FakeTickets {
    fail: bool,
    calls: Mutex<Vec<(String, u32, bool)>>,
}

#[async_trait]
impl GameTicketProvider for FakeTickets {
    async fn game_ticket(&self, s: &AccountSession, steam: &SteamTickets, product_id: u32) -> Result<GameTicket, DmxError> {
        let no_steam = steam.ticket.is_none() && steam.ticket_b64.is_none() && steam.session_ticket_hex.is_none();
        self.calls.lock().unwrap().push((s.ticket.clone(), product_id, no_steam));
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
    assert_eq!(secrets.get(&remember_me_key("prof-1")).unwrap().as_deref(), Some("RM1"));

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

fn refreshed(rm: Option<&str>) -> Option<Result<DirectLogin, (u16, String)>> {
    Some(Ok(DirectLogin { session: session("prof-1", "FRESH_TICKET"), remember_me_ticket: rm.map(String::from) }))
}

#[tokio::test]
async fn prepare_run_refreshes_and_fetches_the_game_ticket() {
    let games = tempfile::tempdir().unwrap();
    let (exe, reg) = install_game(games.path());
    let (_d, secrets, store) = store();
    store.save_login(&DirectLogin { session: session("prof-1", "OLD"), remember_me_ticket: Some("RM1".into()) }).unwrap();

    let auth = FakeDirect { refresh: refreshed(Some("RM2")), ..Default::default() };
    let tickets = FakeTickets { fail: false, calls: Mutex::new(Vec::new()) };
    let args = RunArgs { product_id: 3352, game_args: vec!["-x".into()], ..Default::default() };
    let run = commands::prepare_run(&args, &store, &auth, Some(&tickets), &reg).await.unwrap();

    assert_eq!(run.executable, exe);
    assert_eq!(run.working_dir, exe.parent().unwrap());
    assert_eq!(run.game_args, ["-x"]);
    assert_eq!(run.product_id, 3352);
    assert_eq!(run.account.profile_id, "prof-1");
    assert_eq!(run.session.ticket, "FRESH_TICKET");
    assert_eq!(run.session.game_ticket.as_deref(), Some("GAME_TICKET"));
    assert_eq!(*auth.calls.lock().unwrap(), ["refresh RM1"]);
    // demux is asked with the fresh session, for this product, with no Steam proof.
    assert_eq!(*tickets.calls.lock().unwrap(), [("FRESH_TICKET".to_string(), 3352, true)]);
    assert_eq!(secrets.get(&remember_me_key("prof-1")).unwrap().as_deref(), Some("RM2"), "rotated ticket kept");
}

#[tokio::test]
async fn prepare_run_without_demux_or_rotation() {
    let games = tempfile::tempdir().unwrap();
    let (_exe, reg) = install_game(games.path());
    let (_d, secrets, store) = store();
    store.save_login(&DirectLogin { session: session("prof-1", "OLD"), remember_me_ticket: Some("RM1".into()) }).unwrap();
    let auth = FakeDirect { refresh: refreshed(None), ..Default::default() };

    let run = commands::prepare_run(&RunArgs { product_id: 3352, ..Default::default() }, &store, &auth, None, &reg).await.unwrap();
    assert_eq!(run.session.game_ticket, None);
    assert_eq!(secrets.get(&remember_me_key("prof-1")).unwrap().as_deref(), Some("RM1"));

    // A failing demux falls back to the launcher ticket rather than failing the launch.
    let tickets = FakeTickets { fail: true, calls: Mutex::new(Vec::new()) };
    let run = commands::prepare_run(&RunArgs { product_id: 3352, ..Default::default() }, &store, &auth, Some(&tickets), &reg)
        .await
        .unwrap();
    assert_eq!(run.session.game_ticket, None);
}

#[tokio::test]
async fn prepare_run_picks_the_named_account() {
    let games = tempfile::tempdir().unwrap();
    let (_exe, reg) = install_game(games.path());
    let (_d, _s, store) = store();
    store.save_login(&DirectLogin { session: session("prof-1", "A"), remember_me_ticket: Some("RM_A".into()) }).unwrap();
    let mut second = session("prof-2", "B");
    second.display_name = "Second".into();
    store.save_login(&DirectLogin { session: second, remember_me_ticket: Some("RM_B".into()) }).unwrap();

    let auth = FakeDirect { refresh: refreshed(None), ..Default::default() };
    let args = RunArgs { product_id: 3352, account: Some("second".into()), ..Default::default() };
    let run = commands::prepare_run(&args, &store, &auth, None, &reg).await.unwrap();
    assert_eq!(run.account.profile_id, "prof-2");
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
    let args = RunArgs { product_id: 3352, ..Default::default() };
    assert!(matches!(commands::prepare_run(&args, &store, &auth, None, &reg).await, Err(CommandError::Account(_))));
    assert!(auth.calls.lock().unwrap().is_empty());

    // The stored sign-in was refused.
    store.save_login(&DirectLogin { session: session("prof-1", "A"), remember_me_ticket: Some("RM_A".into()) }).unwrap();
    let err = commands::prepare_run(&args, &store, &auth, None, &reg).await.unwrap_err();
    assert!(matches!(err, CommandError::SignInExpired { .. }), "{err:?}");
    assert!(err.to_string().contains("login"), "{err}");

    // --exe works relative to the install dir, and absolute for a game the registry doesn't know.
    let ok = FakeDirect { refresh: refreshed(None), ..Default::default() };
    let args = RunArgs { product_id: 3352, exe: Some(r"Executables\Exe\UNO.exe".into()), ..Default::default() };
    assert_eq!(commands::prepare_run(&args, &store, &ok, None, &reg).await.unwrap().executable, exe);
    let args = RunArgs { product_id: 9999, exe: Some(exe.clone()), ..Default::default() };
    assert_eq!(commands::prepare_run(&args, &store, &ok, None, &reg).await.unwrap().executable, exe);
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

fn signed_in(rm: Option<&str>) -> Option<Result<DirectLogin, (u16, String)>> {
    Some(Ok(DirectLogin { session: session("prof-1", "CONNECT_TICKET"), remember_me_ticket: rm.map(String::from) }))
}

#[tokio::test]
async fn web_login_with_only_a_ticket_exchanges_it() {
    let (_d, secrets, store) = store();
    let auth = FakeDirect { exchange: signed_in(Some("RM_FROM_EXCHANGE")), ..Default::default() };
    let a = commands::complete_web_login(&auth, &store, &capture(Some("WEB_TICKET"), None)).await.unwrap();
    assert_eq!((a.profile_id.as_str(), a.default), ("prof-1", true));
    assert_eq!(*auth.calls.lock().unwrap(), ["exchange WEB_TICKET true"], "ubi_v1 exchange, asking for a remember-me ticket");
    assert_eq!(secrets.get(&remember_me_key("prof-1")).unwrap().as_deref(), Some("RM_FROM_EXCHANGE"));
}

#[tokio::test]
async fn web_login_with_a_remember_me_ticket_saves_it() {
    let (_d, secrets, store) = store();
    // The refresh proves the ticket works under our app id; it may rotate it.
    let auth = FakeDirect { refresh: signed_in(None), ..Default::default() };
    commands::complete_web_login(&auth, &store, &capture(Some("WEB_TICKET"), Some("RM_FROM_PAGE"))).await.unwrap();
    assert_eq!(*auth.calls.lock().unwrap(), ["refresh RM_FROM_PAGE"], "no exchange needed");
    assert_eq!(secrets.get(&remember_me_key("prof-1")).unwrap().as_deref(), Some("RM_FROM_PAGE"));

    let (_d, secrets, store) = self::store();
    let auth = FakeDirect { refresh: signed_in(Some("RM_ROTATED")), ..Default::default() };
    commands::complete_web_login(&auth, &store, &capture(None, Some("RM_FROM_PAGE"))).await.unwrap();
    assert_eq!(secrets.get(&remember_me_key("prof-1")).unwrap().as_deref(), Some("RM_ROTATED"));
}

#[tokio::test]
async fn web_login_falls_back_to_the_exchange_when_the_page_ticket_is_refused() {
    let (_d, secrets, store) = store();
    let auth = FakeDirect { refresh: Some(Err((401, "wrong app".into()))), exchange: signed_in(Some("RM_X")), ..Default::default() };
    commands::complete_web_login(&auth, &store, &capture(Some("WEB_TICKET"), Some("RM_FROM_PAGE"))).await.unwrap();
    assert_eq!(*auth.calls.lock().unwrap(), ["refresh RM_FROM_PAGE", "exchange WEB_TICKET true"]);
    assert_eq!(secrets.get(&remember_me_key("prof-1")).unwrap().as_deref(), Some("RM_X"));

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

fn prepared(exe: &Path, install: &Path, args: &[&str]) -> commands::PreparedRun {
    commands::PreparedRun {
        account: daisy_daemon::accounts::StoredAccount {
            profile_id: "p".into(),
            user_id: "u".into(),
            username: "n".into(),
            display_name: "N".into(),
            default: true,
        },
        session: session("p", "T"),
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

#[tokio::test]
async fn prepare_run_records_the_install_dir() {
    let games = tempfile::tempdir().unwrap();
    let (exe, reg) = install_game(games.path());
    let (_d, _s, store) = store();
    store.save_login(&DirectLogin { session: session("prof-1", "OLD"), remember_me_ticket: Some("RM1".into()) }).unwrap();
    let auth = FakeDirect { refresh: refreshed(None), ..Default::default() };
    let run = commands::prepare_run(&RunArgs { product_id: 3352, ..Default::default() }, &store, &auth, None, &reg).await.unwrap();
    assert_eq!(run.install_dir, games.path().join("UNO"));
    assert_eq!(run.working_dir, exe.parent().unwrap());
}
