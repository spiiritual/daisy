//! The direct-use subcommands minus the terminal and process plumbing in `main.rs`, so each is tested against fakes.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::account_choice::{AccountPrefs, OwnershipCache, Preference};
use crate::accounts::{AccountError, AccountStore, SecretStore, StoredAccount};
use crate::auth::{AccountSession, AuthError, DirectAuth, DirectLogin, LoginStep, SteamTickets};
use crate::cli::RunArgs;
use crate::dmx::{DmxError, GameTicketProvider};
use crate::launch_cache::SessionCache;
use crate::games::{self, InstallRegistry, InstalledGame};
use crate::weblogin::WebLoginCapture;

/// How many 2FA codes `login` asks for before giving up.
pub const TWO_FACTOR_ATTEMPTS: usize = 3;

/// Asks the person at the terminal (or the plugin on the other end of stdin).
pub trait Prompter {
    fn ask(&mut self, prompt: &str) -> io::Result<String>;
    /// Like [`Prompter::ask`], without echoing what's typed.
    fn ask_secret(&mut self, prompt: &str) -> io::Result<String>;
    /// Tell the person something (a refused code, say). Nothing by default.
    fn notice(&mut self, _message: &str) {}
}

#[derive(Debug)]
pub enum CommandError {
    Auth(AuthError),
    Account(AccountError),
    Io(io::Error),
    /// Missing input (empty email/password/code).
    Input(String),
    /// The stored sign-in was refused; the account needs `login` again.
    SignInExpired { account: String, cause: AuthError },
    GameNotInstalled(u32),
    NoExecutable { product_id: u32, install_dir: PathBuf },
    ExecutableMissing(PathBuf),
    /// Signed in, but Ubisoft gave no remember-me ticket, so there is nothing to keep for later launches.
    NoRememberMe { account: String },
    Verify(crate::verify::VerifyError),
    Dmx(crate::dmx::DmxError),
    /// The account doesn't own the product (or demux doesn't list it).
    NotOwned { product_id: u32, account: String },
    /// Owned, but demux gives no manifest to download (not a downloadable game, or locked).
    NotDownloadable { product_id: u32, reason: String },
    Install(crate::install::InstallError),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::Auth(e) => write!(f, "{e}"),
            CommandError::Account(e) => write!(f, "{e}"),
            CommandError::Io(e) => write!(f, "{e}"),
            CommandError::Input(e) => f.write_str(e),
            CommandError::Verify(e) => write!(f, "{e}"),
            CommandError::Dmx(e) => write!(f, "{e}"),
            CommandError::Install(e) => write!(f, "{e}"),
            CommandError::SignInExpired { account, cause } => {
                write!(f, "the saved sign-in for {account} was refused ({cause}); run `daisy-daemon login` again")
            }
            CommandError::GameNotInstalled(id) => {
                write!(f, "product {id} is not installed (see `daisy-daemon games`); pass --exe to start it anyway")
            }
            CommandError::NoExecutable { product_id, install_dir } => write!(
                f,
                "no game executable found for product {product_id} in {}; pass --exe <path>",
                install_dir.display()
            ),
            CommandError::ExecutableMissing(p) => write!(f, "{} does not exist", p.display()),
            CommandError::NoRememberMe { account } => write!(
                f,
                "signed in as {account}, but Ubisoft returned no remember-me ticket, so the account was not saved; \
                 tick \"Keep me signed in\" on the login page and try again, or use `daisy-daemon login --cli`"
            ),
            CommandError::NotOwned { product_id, account } => write!(f, "{account} does not own product {product_id}"),
            CommandError::NotDownloadable { product_id, reason } => write!(f, "product {product_id} cannot be downloaded: {reason}"),
        }
    }
}

impl std::error::Error for CommandError {}

macro_rules! from_errors {
    ($($t:ty => $v:ident),*) => {$(
        impl From<$t> for CommandError {
            fn from(e: $t) -> Self {
                CommandError::$v(e)
            }
        }
    )*};
}
from_errors!(AuthError => Auth, AccountError => Account, io::Error => Io, crate::install::InstallError => Install,
    crate::dmx::DmxError => Dmx);

impl CommandError {
    /// The `error.kind` of an `InstallFinished` / `UninstallFinished` event.
    pub fn event_kind(&self) -> crate::events::ErrorKind {
        use crate::events::ErrorKind as K;
        match self {
            CommandError::Auth(_) | CommandError::Account(_) | CommandError::SignInExpired { .. } | CommandError::NoRememberMe { .. } => K::Auth,
            CommandError::Dmx(_) => K::Network,
            CommandError::NotOwned { .. } => K::NotOwned,
            CommandError::NotDownloadable { .. } => K::Unsupported,
            CommandError::Install(e) => e.kind(),
            CommandError::GameNotInstalled(_) | CommandError::Input(_) => K::NotInstalled,
            CommandError::Io(_) | CommandError::NoExecutable { .. } | CommandError::ExecutableMissing(_) => K::Disk,
            CommandError::Verify(_) => K::Manifest,
        }
    }

    pub fn event_error(&self) -> crate::events::ErrorInfo {
        crate::events::ErrorInfo { kind: self.event_kind(), message: self.to_string() }
    }
}

fn required(value: String, what: &str) -> Result<String, CommandError> {
    let v = value.trim().to_owned();
    if v.is_empty() {
        Err(CommandError::Input(format!("no {what} given")))
    } else {
        Ok(v)
    }
}

/// `login`: email (unless given), password, and a 2FA code if the account asks for one; then store the account and
/// its remember-me ticket. The email and password are used for this one request and never stored or logged.
pub async fn login<S: SecretStore>(
    auth: &dyn DirectAuth,
    store: &AccountStore<S>,
    email: Option<String>,
    prompt: &mut dyn Prompter,
) -> Result<StoredAccount, CommandError> {
    let email = match email {
        Some(e) => required(e, "email")?,
        None => required(prompt.ask("Ubisoft account email: ")?, "email")?,
    };
    // Not trimmed: a password may start or end with spaces. Only the line ending is gone.
    let password = prompt.ask_secret("Password: ")?;
    if password.is_empty() {
        return Err(CommandError::Input("no password given".into()));
    }
    let login = match auth.login_password(&email, &password).await? {
        LoginStep::Done(login) => login,
        LoginStep::TwoFactorRequired(challenge) => {
            let mut attempt = 1;
            loop {
                let code = required(prompt.ask("Two-factor code: ")?, "2FA code")?;
                match auth.submit_two_factor(&challenge, &code).await {
                    Ok(login) => break login,
                    Err(AuthError::HttpStatus(status @ (400 | 401 | 403), msg)) if attempt < TWO_FACTOR_ATTEMPTS => {
                        tracing::warn!(status, "2FA code refused; asking again");
                        prompt.notice(&format!("That code was not accepted ({msg}); try again."));
                        attempt += 1;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
    };
    Ok(store.save_login(&login)?)
}

/// Finish a web login: a captured `rememberMeTicket` is refreshed (proving it works under our app id) and saved;
/// otherwise, or if that is refused, the session `ticket` is exchanged with `ubi_v1` for one, like `upc.exe` does.
/// Without a remember-me ticket nothing is saved ([`CommandError::NoRememberMe`]).
pub async fn complete_web_login<S: SecretStore>(
    auth: &dyn DirectAuth,
    store: &AccountStore<S>,
    capture: &WebLoginCapture,
) -> Result<StoredAccount, CommandError> {
    let mut refresh_error = None;
    if let Some(rm) = capture.remember_me_ticket.as_deref() {
        match auth.refresh_remember_me(rm).await {
            Ok(login) => {
                let remember_me_ticket = login.remember_me_ticket.or_else(|| Some(rm.to_owned()));
                return Ok(store.save_login(&DirectLogin { session: login.session, remember_me_ticket })?);
            }
            Err(e) if capture.ticket.is_some() => {
                tracing::warn!(error = %e, "the login page's remember-me ticket was refused; exchanging its session ticket instead");
                refresh_error = Some(e);
            }
            Err(e) => return Err(e.into()),
        }
    }
    let Some(ticket) = capture.ticket.as_deref() else {
        return Err(refresh_error.map_or_else(|| CommandError::Input("the login page gave no ticket".into()), CommandError::Auth));
    };
    let login = auth.exchange_ubi_ticket(ticket, true).await?;
    if login.remember_me_ticket.is_none() {
        tracing::warn!("ubi_v1 exchange returned no remember-me ticket; the account is not saved");
        return Err(CommandError::NoRememberMe { account: login.session.display_name });
    }
    Ok(store.save_login(&login)?)
}

/// Where `run` puts `savegames/` (`InitRsp.17`): `DAISY_LAUNCHER_DIR`; else the Ubisoft launcher's directory if it
/// already holds this profile's saves for this product; else Daisy's data directory (never next to a dev build).
pub fn run_launcher_dir(
    launcher_dir_env: Option<PathBuf>,
    ubisoft_launcher_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    profile_id: &str,
    product_id: u32,
) -> Option<PathBuf> {
    if launcher_dir_env.is_some() {
        return launcher_dir_env;
    }
    let has_saves = |dir: &PathBuf| {
        crate::proto::savegame_dir(dir, profile_id, product_id).is_some_and(|p| std::path::Path::new(&p).is_dir())
    };
    match ubisoft_launcher_dir.filter(has_saves) {
        Some(dir) => {
            tracing::info!(dir = %dir.display(), product_id, "run: using the Ubisoft launcher's existing savegames");
            Some(dir)
        }
        None => data_dir,
    }
}

/// `accounts list`: one line per account, `*` marking the default.
pub fn format_accounts(accounts: &[StoredAccount]) -> String {
    if accounts.is_empty() {
        return "No Ubisoft accounts stored. Run `daisy-daemon login` to add one.\n".into();
    }
    accounts
        .iter()
        .map(|a| {
            let mark = if a.default { '*' } else { ' ' };
            format!("{mark} {:<24} {:<24} {}\n", a.display_name, a.username, a.profile_id)
        })
        .collect()
}

/// `games`: product id, install dir, and the executable `run` would start.
pub fn format_games(list: &[InstalledGame]) -> String {
    if list.is_empty() {
        return "No installed Ubisoft games found.\n".into();
    }
    list.iter()
        .map(|g| {
            let exe = g.executable.as_ref().map_or_else(|| "<no executable found; use run --exe>".into(), |p| p.display().to_string());
            format!("{:>6}  {:<16} {}\n        exe: {exe}\n", g.product_id, g.name(), g.install_dir.display())
        })
        .collect()
}

/// `value` as one line of JSON with every non-ASCII character escaped (`®` → `®`), so the output survives any
/// code page a reader decodes stdout with.
pub fn ascii_json<T: serde::Serialize + ?Sized>(value: &T) -> String {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".into());
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for u in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    out
}

/// `games --json`: one object per installed game.
pub fn games_json(list: &[InstalledGame]) -> serde_json::Value {
    serde_json::Value::Array(
        list.iter()
            .map(|g| {
                serde_json::json!({
                    "product_id": g.product_id,
                    "name": g.name(),
                    "install_dir": g.install_dir.display().to_string(),
                    "exe": g.executable.as_ref().map(|p| p.display().to_string()),
                })
            })
            .collect(),
    )
}

/// `accounts --json`: the stored accounts (no secrets: the remember-me tickets stay in the credential store).
pub fn accounts_json(accounts: &[StoredAccount]) -> serde_json::Value {
    serde_json::to_value(accounts).unwrap_or_default()
}

/// An account whose owned games couldn't be read for `library`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LibraryFailure {
    pub profile_id: String,
    pub display_name: String,
    pub error: String,
}

/// What `library` found.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LibraryReport {
    pub games: Vec<crate::library::LibraryGame>,
    /// Accounts that were skipped (expired sign-in, demux down); their games are missing from `games`.
    pub errors: Vec<LibraryFailure>,
}

/// `library`: each stored account's (or just `--account`'s) playable owned games merged with the installed ones. A
/// failing account goes to `errors`; accounts are signed in one after another so rotated tickets are saved in turn.
/// What each account owns is also kept in `ownership` (which account `listen` signs a game in with).
pub async fn library<S: SecretStore>(
    store: &AccountStore<S>,
    auth: &dyn DirectAuth,
    owned_games: Option<&dyn crate::dmx::OwnedGamesProvider>,
    registry: &dyn InstallRegistry,
    account: Option<&str>,
    extra_installs: &[(u32, std::path::PathBuf)],
    ownership: Option<&OwnershipCache>,
) -> Result<LibraryReport, CommandError> {
    let mut installed = games::discover(registry)?;
    // `--install <id>=<dir>`: taken only if the folder holds that product's `uplay_install.state`.
    for (id, dir) in extra_installs {
        if installed.iter().any(|g| g.product_id == *id) {
            continue;
        }
        match crate::manifest::read_install_state(&dir.join(crate::manifest::INSTALL_STATE)) {
            Ok(s) if s.uplay_id.is_none_or(|u| u == *id) => {
                installed.push(games::InstalledGame { product_id: *id, install_dir: dir.clone(), executable: None });
            }
            Ok(s) => tracing::warn!(product_id = id, dir = %dir.display(), state_for = ?s.uplay_id, "library: --install folder belongs to another product"),
            Err(e) => tracing::warn!(product_id = id, dir = %dir.display(), error = %e, "library: --install folder has no install state"),
        }
    }
    let accounts = match account {
        Some(sel) => vec![store.resolve(Some(sel))?],
        None => store.list()?,
    };
    let mut owned = Vec::new();
    let mut errors = Vec::new();
    for acct in accounts {
        let fail = |error: String| LibraryFailure { profile_id: acct.profile_id.clone(), display_name: acct.display_name.clone(), error };
        let Some(provider) = owned_games else {
            errors.push(fail("demux is disabled (DAISY_DMX_ADDR=off)".into()));
            continue;
        };
        let session = match sign_in(store, auth, &acct).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(account = %acct.profile_id, error = %e, "library: cannot sign in; skipping the account");
                errors.push(fail(e.to_string()));
                continue;
            }
        };
        match provider.owned_games(&session).await {
            Ok(list) => {
                if let Some(Err(e)) = ownership.map(|c| c.record(&acct.profile_id, &list.owned_product_ids())) {
                    tracing::warn!(error = %e, "library: cannot update the account ownership cache");
                }
                owned.push((acct, list))
            }
            Err(e) => {
                tracing::warn!(account = %acct.profile_id, error = %e, "library: cannot read owned games; skipping the account");
                errors.push(fail(e.to_string()));
            }
        }
    }
    Ok(LibraryReport { games: crate::library::build(&owned, &installed), errors })
}

/// What `run` starts, found without any network traffic.
#[derive(Debug, Clone)]
pub struct RunTarget {
    pub account: StoredAccount,
    pub product_id: u32,
    pub executable: PathBuf,
    /// The directory the game starts in (the executable's).
    pub working_dir: PathBuf,
    /// The game's install directory (what the real launcher passes as `-upc_working_directory`); the executable's
    /// directory when the game isn't in the registry.
    pub install_dir: PathBuf,
    pub game_args: Vec<String>,
}

/// Everything `run` needs once the network part is done.
#[derive(Debug)]
pub struct PreparedRun {
    pub target: RunTarget,
    /// Signed in, with the game's demux ticket when it could be fetched.
    pub session: AccountSession,
}

/// The executable for `args`: `--exe` (absolute, or relative to the install dir) or the one discovery found.
pub fn resolve_run_executable(args: &RunArgs, game: Option<&InstalledGame>) -> Result<PathBuf, CommandError> {
    let exe = match (&args.exe, game) {
        (Some(p), _) if p.is_absolute() => p.clone(),
        (Some(p), Some(g)) => g.install_dir.join(p),
        (Some(_), None) | (None, None) => return Err(CommandError::GameNotInstalled(args.product_id)),
        (None, Some(g)) => g.executable.clone().ok_or_else(|| CommandError::NoExecutable {
            product_id: g.product_id,
            install_dir: g.install_dir.clone(),
        })?,
    };
    if !exe.is_file() {
        return Err(CommandError::ExecutableMissing(exe));
    }
    Ok(exe)
}

/// Sign `account` in from its stored remember-me ticket, keeping a rotated ticket. A refused ticket is
/// [`CommandError::SignInExpired`] (the account needs `login` again).
pub async fn sign_in<S: SecretStore>(
    store: &AccountStore<S>,
    auth: &dyn DirectAuth,
    account: &StoredAccount,
) -> Result<AccountSession, CommandError> {
    let remember_me = store.remember_me(account)?;
    let login = match auth.refresh_remember_me(&remember_me).await {
        Ok(l) => l,
        Err(cause @ AuthError::HttpStatus(400 | 401 | 403, _)) => {
            return Err(CommandError::SignInExpired { account: account.display_name.clone(), cause })
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(t) = login.remember_me_ticket.as_deref().filter(|t| *t != remember_me) {
        if let Err(e) = store.update_remember_me(account, t) {
            tracing::warn!(error = %e, "could not save the rotated remember-me ticket; the old one stays");
        }
    }
    if login.session.profile_id != account.profile_id {
        tracing::warn!(stored = %account.profile_id, got = %login.session.profile_id, "refresh signed in a different profile than stored");
    }
    Ok(login.session)
}

/// `run`'s local part: the game, its executable and the account, from the registry and the account index only.
/// `--dir` names the install root instead of the registry (a relative `--exe` is then under it, and without `--exe`
/// the executable is looked for there), so a game whose exe is in a subfolder (`Executables\Exe`) or that the
/// registry doesn't list still gets its real root as `-upc_working_directory`.
pub fn resolve_run<S: SecretStore>(args: &RunArgs, store: &AccountStore<S>, registry: &dyn InstallRegistry) -> Result<RunTarget, CommandError> {
    let game = match &args.dir {
        Some(dir) => {
            if !dir.is_dir() {
                return Err(CommandError::Input(format!("--dir {}: no such directory", dir.display())));
            }
            Some(InstalledGame { product_id: args.product_id, install_dir: dir.clone(), executable: games::resolve_executable(dir) })
        }
        None => games::find(registry, args.product_id)?,
    };
    let executable = resolve_run_executable(args, game.as_ref())?;
    let account = store.resolve(args.account.as_deref())?;
    let working_dir = executable.parent().map(PathBuf::from).unwrap_or_default();
    let install_dir = game.map(|g| g.install_dir).unwrap_or_else(|| working_dir.clone());
    Ok(RunTarget { account, product_id: args.product_id, executable, working_dir, install_dir, game_args: args.game_args.clone() })
}

/// The per-account files besides the index that `accounts remove` cleans up.
#[derive(Default, Clone, Copy)]
pub struct AccountCaches<'a> {
    pub sessions: Option<&'a SessionCache>,
    pub tokens: Option<&'a crate::launch_cache::TokenCache>,
    pub prefs: Option<&'a AccountPrefs>,
    pub ownership: Option<&'a OwnershipCache>,
}

/// `accounts remove`: forget the account and its remember-me ticket, plus its cached session, Denuvo tokens, the
/// game preferences naming it and what it was known to own. The account is gone even if a cache can't be cleaned
/// (logged).
pub fn remove_account<S: SecretStore>(store: &AccountStore<S>, selector: &str, caches: AccountCaches<'_>) -> Result<StoredAccount, CommandError> {
    let account = store.remove(selector)?;
    let id = &account.profile_id;
    let session = caches.sessions.is_some_and(|c| c.clear(id));
    let activations = caches.tokens.is_some_and(|c| c.remove_profile(id));
    let preferences = caches.prefs.map_or(0, |p| {
        p.prune_profile(id).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "accounts remove: cannot update the game preferences");
            0
        })
    });
    let ownership = caches.ownership.is_some_and(|o| {
        o.prune_profile(id).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "accounts remove: cannot update the ownership cache");
            false
        })
    });
    tracing::info!(session, activations, preferences, ownership, "accounts remove: cleared the account's caches");
    Ok(account)
}

/// `accounts prefer <product_id> <account>`: sign `product_id` in with `selector`'s account (for `steam_id` only, if
/// given). The account must be stored; the preference keeps its profile id.
pub fn prefer_account<S: SecretStore>(
    store: &AccountStore<S>,
    prefs: &AccountPrefs,
    product_id: u32,
    selector: &str,
    steam_id: Option<&str>,
) -> Result<StoredAccount, CommandError> {
    let account = store.resolve(Some(selector))?;
    prefs.set(product_id, steam_id, &account.profile_id)?;
    Ok(account)
}

/// `accounts prefer --list [--steam-id <id>] --json`: the preferences (those that apply to `steam_id`: its own and
/// the ones for every Steam account), each with its account's names when it is still stored.
pub fn prefs_json(prefs: &[Preference], accounts: &[StoredAccount], steam_id: Option<&str>) -> serde_json::Value {
    let applies = |p: &&Preference| steam_id.is_none() || p.steam_id.is_none() || p.steam_id.as_deref() == steam_id;
    serde_json::Value::Array(
        prefs
            .iter()
            .filter(applies)
            .map(|p| {
                let a = accounts.iter().find(|a| a.profile_id == p.profile_id);
                serde_json::json!({
                    "product_id": p.product_id,
                    "steam_id": p.steam_id,
                    "profile_id": p.profile_id,
                    "display_name": a.map(|a| a.display_name.as_str()),
                    "username": a.map(|a| a.username.as_str()),
                    "stored": a.is_some(),
                })
            })
            .collect(),
    )
}

/// `accounts prefer --list`: one line per preference.
pub fn format_prefs(prefs: &[Preference], accounts: &[StoredAccount], steam_id: Option<&str>) -> String {
    let rows = prefs_json(prefs, accounts, steam_id);
    let rows = rows.as_array().map(Vec::as_slice).unwrap_or_default();
    if rows.is_empty() {
        return "No game account preferences. Set one with `daisy-daemon accounts prefer <product_id> <account>`.\n".into();
    }
    rows.iter()
        .map(|r| {
            let steam = r["steam_id"].as_str().map_or_else(|| "any Steam account".to_string(), |s| format!("Steam {s}"));
            let name = r["display_name"].as_str().unwrap_or("(account no longer stored)");
            format!("{:>6}  {:<26} {:<24} {}\n", r["product_id"], steam, name, r["profile_id"].as_str().unwrap_or_default())
        })
        .collect()
}

/// Where `run`'s session came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSource {
    /// The session cached by an earlier launch (no UbiServices round trip).
    Cache,
    /// A remember-me refresh.
    Refresh,
}

/// [`sign_in`], keeping the session in `cache` for the next launch.
async fn refresh_and_cache<S: SecretStore>(
    store: &AccountStore<S>,
    auth: &dyn DirectAuth,
    account: &StoredAccount,
    cache: Option<&SessionCache>,
) -> Result<AccountSession, CommandError> {
    let session = sign_in(store, auth, account).await?;
    if let Some(c) = cache {
        c.save(&session);
    }
    Ok(session)
}

/// `run`'s network part: `account`'s cached session while it has [`crate::launch_cache::SESSION_MIN_REMAINING`] left,
/// else a remember-me refresh (cached for next time); then the game's demux ticket. A cached session that demux
/// refuses is dropped and replaced by a refreshed one. Without a ticket the game gets the launcher's.
pub async fn authenticate_run<S: SecretStore>(
    store: &AccountStore<S>,
    auth: &dyn DirectAuth,
    account: &StoredAccount,
    product_id: u32,
    game_tickets: Option<&dyn GameTicketProvider>,
    cache: Option<&SessionCache>,
) -> Result<(AccountSession, SessionSource), CommandError> {
    let (session, source, ticket_error) = authenticate_for_ticket(store, auth, account, product_id, game_tickets, cache).await?;
    if let Some(e) = ticket_error {
        tracing::error!(error = %e, "demux game ticket failed; the game gets the launcher ticket");
    }
    Ok((session, source))
}

/// [`authenticate_run`], handing back why there is no game ticket (if demux was asked and gave none) instead of
/// logging it.
pub async fn authenticate_for_ticket<S: SecretStore>(
    store: &AccountStore<S>,
    auth: &dyn DirectAuth,
    account: &StoredAccount,
    product_id: u32,
    game_tickets: Option<&dyn GameTicketProvider>,
    cache: Option<&SessionCache>,
) -> Result<(AccountSession, SessionSource, Option<DmxError>), CommandError> {
    let cached = cache.and_then(|c| c.load(&account.profile_id, SystemTime::now()));
    let (mut session, mut source) = match cached {
        Some(s) => (s, SessionSource::Cache),
        None => (refresh_and_cache(store, auth, account, cache).await?, SessionSource::Refresh),
    };
    let Some(p) = game_tickets else { return Ok((session, source, None)) };
    // No Steam proof on a direct launch: demux skips that step.
    let steam = SteamTickets::default();
    let ticket = match p.game_ticket(&session, &steam, product_id).await {
        Err(DmxError::AuthRejected(r)) if source == SessionSource::Cache => {
            tracing::warn!(result = ?r, "demux refused the cached session; signing in again");
            if let Some(c) = cache {
                c.clear(&account.profile_id);
            }
            session = refresh_and_cache(store, auth, account, cache).await?;
            source = SessionSource::Refresh;
            p.game_ticket(&session, &steam, product_id).await
        }
        r => r,
    };
    match ticket {
        Ok(t) => {
            crate::handler::set_game_ticket(&mut session, t);
            Ok((session, source, None))
        }
        Err(e) => Ok((session, source, Some(e))),
    }
}

/// The account [`authenticate_candidates`] signed in.
#[derive(Debug)]
pub struct ChosenSession {
    pub account: StoredAccount,
    pub session: AccountSession,
    pub source: SessionSource,
}

/// Sign in for `product_id` with the first of `candidates` (best first, see [`crate::account_choice::candidates`])
/// that gets a game ticket from demux. An account demux says gets none ([`DmxError::is_not_owned`]), or whose saved
/// sign-in is gone or refused, hands over to the next one. If no account gets a ticket, the first one that signed in is
/// used (the game then gets the launcher ticket, as with one account). Other failures (demux down, a timeout) end
/// the search: every account would hit them.
pub async fn authenticate_candidates<S: SecretStore>(
    store: &AccountStore<S>,
    auth: &dyn DirectAuth,
    candidates: &[StoredAccount],
    product_id: u32,
    game_tickets: Option<&dyn GameTicketProvider>,
    cache: Option<&SessionCache>,
) -> Result<ChosenSession, CommandError> {
    let mut signed_in: Option<ChosenSession> = None;
    let mut last_error = None;
    for (i, account) in candidates.iter().enumerate() {
        let more = i + 1 < candidates.len();
        match authenticate_for_ticket(store, auth, account, product_id, game_tickets, cache).await {
            Ok((session, source, None)) => return Ok(ChosenSession { account: account.clone(), session, source }),
            Ok((session, source, Some(e))) => {
                let chosen = ChosenSession { account: account.clone(), session, source };
                if !e.is_not_owned() {
                    tracing::error!(error = %e, "demux game ticket failed; the game gets the launcher ticket");
                    return Ok(chosen);
                }
                if more {
                    tracing::warn!(account = %account.profile_id, product_id, error = %e, "no game ticket for this account; trying the next stored account");
                    signed_in.get_or_insert(chosen);
                    continue;
                }
                tracing::error!(product_id, error = %e, "no stored account gets a game ticket; the game gets the launcher ticket");
                return Ok(signed_in.unwrap_or(chosen));
            }
            Err(e) if more && account_unusable(&e) => {
                tracing::warn!(account = %account.profile_id, error = %e, "cannot sign this account in; trying the next stored account");
                last_error = Some(e);
            }
            Err(e) => return signed_in.ok_or(e),
        }
    }
    signed_in.ok_or_else(|| last_error.unwrap_or(CommandError::Account(AccountError::NoAccounts)))
}

/// A sign-in failure that is this account's alone (its saved sign-in is gone or refused), not the network's.
fn account_unusable(e: &CommandError) -> bool {
    matches!(e, CommandError::SignInExpired { .. } | CommandError::Account(AccountError::MissingSecret(_)))
}

/// `run`, up to the point of starting anything: [`resolve_run`], then [`authenticate_run`] without a session cache.
pub async fn prepare_run<S: SecretStore>(
    args: &RunArgs,
    store: &AccountStore<S>,
    auth: &dyn DirectAuth,
    game_tickets: Option<&dyn GameTicketProvider>,
    registry: &dyn InstallRegistry,
) -> Result<PreparedRun, CommandError> {
    // Local checks first, so a typo fails before any network traffic.
    let target = resolve_run(args, store, registry)?;
    let (session, _) = authenticate_run(store, auth, &target.account, target.product_id, game_tickets, None).await?;
    Ok(PreparedRun { target, session })
}

/// `verify <product_id> [--dir <path>]`: the install directory (`--dir`, else the one the launcher registered for the
/// product), checked against its `uplay_install.manifest`.
pub fn verify(
    product_id: u32,
    dir: Option<PathBuf>,
    registry: &dyn InstallRegistry,
    opts: &crate::verify::VerifyOptions<'_>,
) -> Result<crate::verify::VerifyReport, CommandError> {
    let dir = match dir {
        Some(d) => d,
        None => {
            games::find(registry, product_id)?
                .ok_or_else(|| {
                    CommandError::Input(format!(
                        "product {product_id} is not installed (see `daisy-daemon games`); pass --dir <path> to verify a directory"
                    ))
                })?
                .install_dir
        }
    };
    let opts = crate::verify::VerifyOptions { product_id: Some(product_id), threads: opts.threads, progress: opts.progress };
    crate::verify::verify_install(&dir, &opts).map_err(CommandError::Verify)
}

// ───────────────────────────── install / update / uninstall ─────────────────────────────

/// What demux says about a product to download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadInfo {
    pub product_id: u32,
    /// The id `download_service` and the CDN paths use (`OwnedGame.download_id`).
    pub download_id: u32,
    /// The latest manifest's id.
    pub manifest_id: String,
    pub name: Option<String>,
}

/// Find `product_id` in `owned` and check it can be downloaded.
pub fn select_download(owned: &crate::dmx::OwnedGames, product_id: u32, account: &str) -> Result<DownloadInfo, CommandError> {
    let game = owned
        .games
        .iter()
        .find(|g| g.product_id == Some(product_id) && g.owned == Some(1))
        .ok_or_else(|| CommandError::NotOwned { product_id, account: account.to_string() })?;
    if game.locked_by_subscription.unwrap_or(0) != 0 {
        return Err(CommandError::NotDownloadable { product_id, reason: "locked by an expired subscription".into() });
    }
    let manifest_id = game
        .latest_manifest_id()
        .ok_or_else(|| CommandError::NotDownloadable { product_id, reason: "demux lists no manifest for it".into() })?;
    let name = game
        .configuration
        .as_deref()
        .and_then(|c| crate::library::ProductConfig::from_bytes(c).localized("root.name"))
        .filter(|n| !n.trim().is_empty());
    Ok(DownloadInfo { product_id, download_id: game.download_product_id().unwrap_or(product_id), manifest_id, name })
}

/// The manifest an install directory holds completely: `uplay_install.state`'s `manifest_sha1`, unless a download
/// (`downloading_sha1`) is still in progress there.
pub fn installed_manifest_id(dir: &std::path::Path) -> Option<String> {
    let s = crate::manifest::read_install_state(&dir.join(crate::manifest::INSTALL_STATE)).ok()?;
    if s.downloading_sha1.as_deref().is_some_and(|d| !d.is_empty()) {
        return None;
    }
    s.manifest_sha1.filter(|m| !m.is_empty()).map(|m| m.to_ascii_uppercase())
}

/// Where `install` / `update` / `uninstall` work: `--dir`; else the launcher's registered directory; else
/// `daisy_root\<product_id>` if it holds an install (non-admin installs aren't registered) or the install is `fresh`.
pub fn resolve_install_dir(
    product_id: u32,
    dir: Option<PathBuf>,
    installs: &dyn InstallRegistry,
    daisy_root: Option<&std::path::Path>,
    fresh: bool,
) -> Result<Option<PathBuf>, CommandError> {
    if let Some(d) = dir {
        return Ok(Some(d));
    }
    if let Some(g) = games::find(installs, product_id)? {
        return Ok(Some(g.install_dir));
    }
    let own = daisy_root.map(|r| r.join(product_id.to_string()));
    Ok(own.filter(|d| fresh || d.join(crate::manifest::INSTALL_STATE).is_file()))
}

fn not_installed(product_id: u32) -> CommandError {
    CommandError::Input(format!("product {product_id} is not installed (see `daisy-daemon games`); pass --dir <path>"))
}

/// How `install` / `update` ended.
#[derive(Debug)]
pub enum InstallOutcome {
    /// `update`: the install already has the latest manifest.
    UpToDate { manifest_id: String, install_dir: PathBuf },
    Installed { report: crate::install::InstallReport, install_dir: PathBuf },
}

/// Everything `install` / `update` talk to.
pub struct InstallEnv<'a, S: SecretStore> {
    pub store: &'a AccountStore<S>,
    pub auth: &'a dyn DirectAuth,
    pub dmx: crate::dmx::DmxClient,
    pub cdn: crate::cdn::CdnClient,
    pub installs: &'a dyn InstallRegistry,
    pub launcher: &'a dyn crate::launcher_registry::LauncherRegistry,
    /// Where fresh installs go without `--dir` (`<data dir>\games`).
    pub default_root: Option<PathBuf>,
    /// `UninstallString` for the "Apps" entry.
    pub uninstall_command: Option<String>,
    pub events: &'a dyn crate::events::EventSink,
}

/// `install` / `update`: sign in, check ownership and find the latest manifest on demux, fetch it from the CDN and
/// install it. `update` needs an existing install and stops early when it is current; `install` over one repairs it.
pub async fn install_game<S: SecretStore>(
    args: &crate::cli::InstallArgs,
    update: bool,
    env: &InstallEnv<'_, S>,
) -> Result<InstallOutcome, CommandError> {
    use crate::events::{Event, Phase};
    let pid = args.product_id;
    let install_dir =
        resolve_install_dir(pid, args.dir.clone(), env.installs, env.default_root.as_deref(), !update)?.ok_or_else(|| not_installed(pid))?;
    let current = installed_manifest_id(&install_dir);
    if update && current.is_none() && !install_dir.join(crate::manifest::INSTALL_STATE).is_file() {
        return Err(CommandError::Install(crate::install::InstallError::NotInstalled(install_dir)));
    }

    env.events.emit(Event::Phase { product_id: pid, phase: Phase::Ownership });
    let account = env.store.resolve(args.account.as_deref())?;
    let session = sign_in(env.store, env.auth, &account).await?;
    let mut dmx = env.dmx.session(&session).await?;
    let info = match dmx.owned_games().await {
        Ok(owned) => select_download(owned, pid, &account.display_name),
        Err(e) => Err(e.into()),
    };
    let info = match info {
        Ok(i) if !(update && current.as_deref() == Some(i.manifest_id.as_str())) => i,
        r => {
            dmx.close().await;
            return r.map(|i| InstallOutcome::UpToDate { manifest_id: i.manifest_id, install_dir });
        }
    };

    env.events.emit(Event::Phase { product_id: pid, phase: Phase::Manifest });
    let mut urls = crate::download_service::DownloadServiceClient::new(env.dmx.clone(), session, pid)
        .with_download_id(info.download_id)
        .with_session(dmx);
    let result = async {
        use crate::download_service::UrlSource;
        let manifest_path = crate::manifest::manifest_path(&info.manifest_id, "manifest");
        let mirrors = urls.urls(std::slice::from_ref(&manifest_path)).await.map_err(crate::install::InstallError::Urls)?;
        let (bytes, manifest) = env
            .cdn
            .fetch_manifest(&mirrors[0], &info.manifest_id)
            .await
            .map_err(|error| crate::install::InstallError::Cdn { file: manifest_path.clone(), error })?;
        let target = crate::install::InstallTarget { bytes, manifest };
        let mut opts = crate::install::InstallOptions::new(pid, install_dir.clone());
        opts.game_name = info.name.clone();
        opts.uninstall_command = env.uninstall_command.clone();
        crate::install::install(&opts, &target, &mut urls, &env.cdn, env.launcher, env.events).await
    }
    .await;
    urls.close().await;
    Ok(InstallOutcome::Installed { report: result?, install_dir })
}

/// `uninstall <product_id> [--dir <path>]`.
pub fn uninstall_game(
    product_id: u32,
    dir: Option<PathBuf>,
    installs: &dyn InstallRegistry,
    daisy_root: Option<&std::path::Path>,
    launcher: &dyn crate::launcher_registry::LauncherRegistry,
    events: &dyn crate::events::EventSink,
) -> Result<crate::uninstall::UninstallReport, CommandError> {
    let dir = resolve_install_dir(product_id, dir, installs, daisy_root, false)?.ok_or_else(|| not_installed(product_id))?;
    let opts = crate::uninstall::UninstallOptions::new(product_id, dir);
    Ok(crate::uninstall::uninstall(&opts, launcher, events)?)
}

/// The Ubisoft launcher's game starter: `upc.exe` starts this, which does the `game_start` handshake and starts the game.
pub const GAME_LAUNCHER_EXE: &str = "UbisoftGameLauncher.exe";

/// The first of `dirs` that holds [`GAME_LAUNCHER_EXE`].
pub fn find_game_launcher(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(GAME_LAUNCHER_EXE)).find(|p| p.is_file())
}

/// Game arguments as one command-line string (what `-upc_arguments` carries, before base64): space-separated, with
/// arguments that are empty or contain whitespace or quotes double-quoted (inner quotes backslash-escaped).
pub fn join_game_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if !a.is_empty() && !a.contains(|c: char| c.is_whitespace() || c == '"') {
                a.clone()
            } else {
                format!("\"{}\"", a.replace('"', "\\\""))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `UbisoftGameLauncher.exe`'s arguments exactly as `upc.exe` passes them: `[-gamelauncher_wait_handle <h>]
/// -upc_uplay_id <id> -upc_game_version 1 -upc_exe_path <b64> -upc_working_directory <b64> -upc_arguments <b64>`
/// (standard base64 of the UTF-8 text; empty arguments encode to an empty string).
pub fn game_launcher_args(
    product_id: u32,
    exe: &std::path::Path,
    working_dir: &std::path::Path,
    game_args: &[String],
    wait_handle: Option<u64>,
) -> Vec<String> {
    use base64::Engine;
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let wait = wait_handle.map(|h| ["-gamelauncher_wait_handle".to_string(), h.to_string()]);
    let rest = [
        "-upc_uplay_id".to_string(),
        product_id.to_string(),
        "-upc_game_version".into(),
        "1".into(),
        "-upc_exe_path".into(),
        b64(&exe.to_string_lossy()),
        "-upc_working_directory".into(),
        b64(&working_dir.to_string_lossy()),
        "-upc_arguments".into(),
        b64(&join_game_args(game_args)),
    ];
    wait.into_iter().flatten().chain(rest).collect()
}

/// What `run` starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub current_dir: PathBuf,
    /// Through `UbisoftGameLauncher.exe` (`true`), or the game's exe directly (fallback).
    pub via_game_launcher: bool,
}

/// Start through `game_launcher` when there is one, like the real launcher; otherwise the game's exe directly.
pub fn plan_launch(run: &RunTarget, game_launcher: Option<&std::path::Path>, wait_handle: Option<u64>) -> LaunchPlan {
    match game_launcher {
        Some(launcher) => LaunchPlan {
            program: launcher.to_path_buf(),
            args: game_launcher_args(run.product_id, &run.executable, &run.install_dir, &run.game_args, wait_handle),
            current_dir: launcher.parent().map(PathBuf::from).unwrap_or_else(|| run.working_dir.clone()),
            via_game_launcher: true,
        },
        None => LaunchPlan {
            program: run.executable.clone(),
            args: run.game_args.clone(),
            current_dir: run.working_dir.clone(),
            via_game_launcher: false,
        },
    }
}
