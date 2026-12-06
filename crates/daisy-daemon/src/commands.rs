//! The direct-use subcommands (`login`, `accounts`, `games`, `library`, `run`), minus the terminal and process
//! plumbing that `main.rs` does, so each is tested against fakes: a mocked [`DirectAuth`], an in-memory secret store,
//! a fixed install list, a fake owned-games provider.

use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::accounts::{AccountError, AccountStore, SecretStore, StoredAccount};
use crate::auth::{AccountSession, AuthError, DirectAuth, DirectLogin, LoginStep, SteamTickets};
use crate::cli::RunArgs;
use crate::dmx::GameTicketProvider;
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
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::Auth(e) => write!(f, "{e}"),
            CommandError::Account(e) => write!(f, "{e}"),
            CommandError::Io(e) => write!(f, "{e}"),
            CommandError::Input(e) => write!(f, "{e}"),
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
            CommandError::Verify(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CommandError {}

impl From<AuthError> for CommandError {
    fn from(e: AuthError) -> Self {
        CommandError::Auth(e)
    }
}
impl From<AccountError> for CommandError {
    fn from(e: AccountError) -> Self {
        CommandError::Account(e)
    }
}
impl From<io::Error> for CommandError {
    fn from(e: io::Error) -> Self {
        CommandError::Io(e)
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

/// Finish a web login (`login` without `--cli`): turn what the login page handed over into a stored account.
///
/// - A captured `rememberMeTicket` is tried first: refreshing with it under our application id both proves it works
///   for later launches and gives the account details; it is then saved (or the rotated one the refresh returns).
/// - Otherwise (or if that refresh is refused) the session `ticket` is exchanged with `ubi_v1`, asking for a
///   remember-me ticket, exactly like `upc.exe` after `UplayWebCore`'s form.
/// - If neither yields a remember-me ticket the account isn't saved ([`CommandError::NoRememberMe`]): it couldn't be
///   signed in again later without the password.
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

/// Where `run` puts `savegames/` (`InitRsp.17` is `<dir>/savegames/<profile>/<product>/`):
///
/// 1. `DAISY_LAUNCHER_DIR`, if set;
/// 2. else the Ubisoft launcher's install directory, if it already holds this profile's saves for this product (someone
///    switching from Ubisoft Connect keeps their progress);
/// 3. else Daisy's data directory (`%LOCALAPPDATA%\daisy`) — never next to the daisy-daemon binary, which for a dev
///    build is `target\`.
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

/// `library`: sign in each stored account (or just `--account`), read what it owns from demux, keep the playable
/// games ([`crate::library`]) and merge them with the installed ones. An account that fails is reported in `errors`
/// and the others still count; installed games are always listed. Accounts are read one after another, so a rotated
/// remember-me ticket is saved before the next sign-in.
pub async fn library<S: SecretStore>(
    store: &AccountStore<S>,
    auth: &dyn DirectAuth,
    owned_games: Option<&dyn crate::dmx::OwnedGamesProvider>,
    registry: &dyn InstallRegistry,
    account: Option<&str>,
) -> Result<LibraryReport, CommandError> {
    let installed = games::discover(registry)?;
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
            Ok(list) => owned.push((acct, list)),
            Err(e) => {
                tracing::warn!(account = %acct.profile_id, error = %e, "library: cannot read owned games; skipping the account");
                errors.push(fail(e.to_string()));
            }
        }
    }
    Ok(LibraryReport { games: crate::library::build(&owned, &installed), errors })
}

/// Everything `run` needs once the network part is done.
#[derive(Debug)]
pub struct PreparedRun {
    pub account: StoredAccount,
    /// Signed in, with the game's demux ticket when it could be fetched.
    pub session: AccountSession,
    pub product_id: u32,
    pub executable: PathBuf,
    /// The directory the game starts in (the executable's).
    pub working_dir: PathBuf,
    /// The game's install directory (what the real launcher passes as `-upc_working_directory`); the executable's
    /// directory when the game isn't in the registry.
    pub install_dir: PathBuf,
    pub game_args: Vec<String>,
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

/// `run`, up to the point of starting anything: find the game, refresh the chosen account's session from its
/// remember-me ticket (keeping a rotated ticket), and fetch the game's demux ticket if a provider is given.
pub async fn prepare_run<S: SecretStore>(
    args: &RunArgs,
    store: &AccountStore<S>,
    auth: &dyn DirectAuth,
    game_tickets: Option<&dyn GameTicketProvider>,
    registry: &dyn InstallRegistry,
) -> Result<PreparedRun, CommandError> {
    // Local checks first, so a typo fails before any network traffic.
    let game = games::find(registry, args.product_id)?;
    let executable = resolve_run_executable(args, game.as_ref())?;
    let account = store.resolve(args.account.as_deref())?;
    let mut session = sign_in(store, auth, &account).await?;

    if let Some(p) = game_tickets {
        // No Steam proof on a direct launch: demux skips that step.
        match p.game_ticket(&session, &SteamTickets::default(), args.product_id).await {
            Ok(t) => {
                tracing::info!(game_ticket_len = t.len(), app_id = ?t.app_id(), "got the game ticket from demux");
                session.game_app_id = t.app_id().map(String::from);
                session.game_ticket = Some(t.into_string());
            }
            Err(e) => tracing::error!(error = %e, "demux game ticket failed; the game gets the launcher ticket"),
        }
    }

    let working_dir = executable.parent().map(PathBuf::from).unwrap_or_default();
    let install_dir = game.map(|g| g.install_dir).unwrap_or_else(|| working_dir.clone());
    Ok(PreparedRun {
        account,
        session,
        product_id: args.product_id,
        executable,
        working_dir,
        install_dir,
        game_args: args.game_args.clone(),
    })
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

/// The Ubisoft launcher's game starter. The real `upc.exe` never starts a game's exe itself: it starts this with the
/// game's details, and it does the `game_start` handshake and starts the game (see `docs/protocol.md`).
pub const GAME_LAUNCHER_EXE: &str = "UbisoftGameLauncher.exe";

/// The first of `dirs` that holds [`GAME_LAUNCHER_EXE`].
pub fn find_game_launcher(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(GAME_LAUNCHER_EXE)).find(|p| p.is_file())
}

fn b64(s: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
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

/// `UbisoftGameLauncher.exe`'s arguments, exactly as the real `upc.exe` passes them:
/// `[-gamelauncher_wait_handle <h>] -upc_uplay_id <id> -upc_game_version 1 -upc_exe_path <b64>
/// -upc_working_directory <b64> -upc_arguments <b64>`, each path/string as standard base64 of its UTF-8 text
/// (`-upc_arguments` is an empty string when there are no arguments). The game starter reads the wait handle only
/// when it is present.
pub fn game_launcher_args(
    product_id: u32,
    exe: &std::path::Path,
    working_dir: &std::path::Path,
    game_args: &[String],
    wait_handle: Option<u64>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(12);
    if let Some(h) = wait_handle {
        out.extend(["-gamelauncher_wait_handle".to_string(), h.to_string()]);
    }
    out.extend([
        "-upc_uplay_id".to_string(),
        product_id.to_string(),
        "-upc_game_version".to_string(),
        "1".to_string(),
        "-upc_exe_path".to_string(),
        b64(&exe.to_string_lossy()),
        "-upc_working_directory".to_string(),
        b64(&working_dir.to_string_lossy()),
        "-upc_arguments".to_string(),
        b64(&join_game_args(game_args)),
    ]);
    out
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
pub fn plan_launch(run: &PreparedRun, game_launcher: Option<&std::path::Path>, wait_handle: Option<u64>) -> LaunchPlan {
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
