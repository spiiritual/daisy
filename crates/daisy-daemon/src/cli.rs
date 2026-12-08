//! Command line as the Ubisoft launcher chain passes it (never fails: unknown flags go to `ignored`, because a
//! launcher update may add some at any time), or a direct-use subcommand.

use std::path::PathBuf;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Cli {
    /// `-upc_uplay_id <id>`
    pub uplay_id: Option<u32>,
    /// `-uplay_steam_mode`
    pub steam_mode: bool,
    /// `-upc_game_starter`
    pub game_starter: bool,
    /// `--bind-stub-pipes`: also accept-and-log on the launcher pipes daisy-daemon doesn't implement.
    pub bind_stub_pipes: bool,
    pub ignored: Vec<String>,
}

impl Cli {
    pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Self {
        let mut cli = Cli::default();
        let mut args = args.into_iter();
        while let Some(a) = args.next() {
            match a.as_str() {
                "-upc_uplay_id" => match args.next() {
                    Some(v) => match v.parse() {
                        Ok(id) => cli.uplay_id = Some(id),
                        Err(_) => cli.ignored.extend([a, v]),
                    },
                    None => cli.ignored.push(a),
                },
                "-uplay_steam_mode" => cli.steam_mode = true,
                "-upc_game_starter" => cli.game_starter = true,
                "--bind-stub-pipes" => cli.bind_stub_pipes = true,
                _ => cli.ignored.push(a),
            }
        }
        cli
    }
}

/// What daisy-daemon was asked to do: launcher flags (all starting with `-`) serve the pipes; a first argument naming
/// a subcommand runs it. See [`USAGE`] for each subcommand's arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Launcher mode: the flags as [`Cli::parse`] reads them.
    Serve(Cli),
    /// `login`: Ubisoft's web login page in a one-time WebView2 window; `--cli` (or `--basic`) prompts instead.
    Login { cli: bool, email: Option<String> },
    Accounts(AccountsCommand),
    Games { json: bool },
    /// `--install` names an install the registry doesn't list (an `install --dir` made without admin rights).
    Library { account: Option<String>, json: bool, installs: Vec<(u32, PathBuf)> },
    Friends { account: Option<String>, json: bool },
    Run(RunArgs),
    Verify { product_id: u32, dir: Option<PathBuf>, json: bool },
    Install(InstallArgs),
    Update(InstallArgs),
    Uninstall { product_id: u32, dir: Option<PathBuf>, json: bool },
    /// Replace Ubisoft Connect (see [`crate::runtime`]).
    Setup(SetupArgs),
    /// The dormant pipe listener (see [`crate::listen`]).
    Listen(ListenArgs),
    Help,
}

/// `listen [--watch-pid <pid>] [--steam-id <steamid64>]`, or one control request to a running listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenArgs {
    /// `steam_id`: the Steam account the listener runs for, which picks its own `accounts prefer` preferences.
    Serve { watch_pid: Option<u32>, steam_id: Option<String> },
    /// `--stop`: during a game, once it is over; `--now`: at once.
    Stop { now: bool },
    Status,
    Prewarm { product_id: u32, account: Option<String> },
}

fn listen_args(mut rest: impl Iterator<Item = String>) -> Result<ListenArgs, UsageError> {
    let (mut watch_pid, mut action, mut account): (Option<u32>, Option<ListenArgs>, Option<String>) = (None, None, None);
    let mut steam_id = None;
    let mut now = false;
    let once = |action: &Option<ListenArgs>| {
        if action.is_some() {
            Err(usage("listen: --stop, --status and --prewarm don't go together"))
        } else {
            Ok(())
        }
    };
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--watch-pid" => {
                let v = value("--watch-pid", &mut rest)?;
                watch_pid = Some(v.parse().ok().filter(|p| *p != 0).ok_or_else(|| usage(format!("--watch-pid: {v:?} is not a pid")))?);
            }
            "--stop" => {
                once(&action)?;
                action = Some(ListenArgs::Stop { now: false });
            }
            "--steam-id" => steam_id = Some(steam_id_arg(&mut rest)?),
            "--now" => now = true,
            "--status" => {
                once(&action)?;
                action = Some(ListenArgs::Status);
            }
            "--prewarm" => {
                once(&action)?;
                let p = value("--prewarm", &mut rest)?;
                action = Some(ListenArgs::Prewarm { product_id: product_id("listen --prewarm", &p)?, account: None });
            }
            "--account" => account = Some(value("--account", &mut rest)?),
            other => return Err(unexpected("listen", other)),
        }
    }
    if action.is_some() && steam_id.is_some() {
        return Err(usage("listen: --steam-id only applies when starting the listener"));
    }
    if now {
        return match action {
            Some(ListenArgs::Stop { .. }) if watch_pid.is_none() && account.is_none() => Ok(ListenArgs::Stop { now: true }),
            _ => Err(usage("listen: --now only applies to --stop")),
        };
    }
    match action {
        None if account.is_some() => Err(usage("listen: --account only applies to --prewarm")),
        None => Ok(ListenArgs::Serve { watch_pid, steam_id }),
        Some(_) if watch_pid.is_some() => Err(usage("listen: --watch-pid only applies when starting the listener")),
        Some(ListenArgs::Prewarm { product_id, .. }) => Ok(ListenArgs::Prewarm { product_id, account }),
        Some(_) if account.is_some() => Err(usage("listen: --account only applies to --prewarm")),
        Some(a) => Ok(a),
    }
}

/// What `setup` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SetupAction {
    /// Stage the runtime and point `InstallDir` at it.
    #[default]
    Setup,
    /// `--status`: report only (read-only).
    Status,
    /// `--restore`: put the original `InstallDir` back.
    Restore,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SetupArgs {
    pub action: SetupAction,
    pub source: crate::runtime::Source,
    pub dir: Option<PathBuf>,
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountsCommand {
    /// `accounts [list] [--json]`
    List { json: bool },
    Default(String),
    Remove(String),
    /// `accounts prefer <product_id> <id_or_name> [--steam-id <steamid64>]`
    Prefer { product_id: u32, account: String, steam_id: Option<String> },
    /// `accounts prefer <product_id> --clear [--steam-id <steamid64>]`
    ClearPreference { product_id: u32, steam_id: Option<String> },
    /// `accounts prefer --list [--steam-id <steamid64>] [--json]`
    Preferences { steam_id: Option<String>, json: bool },
}

/// `--steam-id <steamid64>`, validated (see [`crate::account_choice::parse_steam_id`]).
fn steam_id_arg(rest: &mut impl Iterator<Item = String>) -> Result<String, UsageError> {
    let v = value("--steam-id", rest)?;
    crate::account_choice::parse_steam_id(&v).map_err(|e| usage(format!("--steam-id: {e}")))
}

/// `accounts prefer …` after the word `prefer`.
fn prefer_args(mut rest: impl Iterator<Item = String>, json: bool) -> Result<AccountsCommand, UsageError> {
    let (mut product, mut account, mut steam_id, mut clear, mut list) = (None, None, None, false, false);
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--steam-id" => steam_id = Some(steam_id_arg(&mut rest)?),
            "--clear" => clear = true,
            "--list" => list = true,
            p if product.is_none() && !list && !p.starts_with('-') => product = Some(product_id("accounts prefer", p)?),
            p if product.is_some() && account.is_none() && !p.starts_with('-') => account = Some(p.to_owned()),
            other => return Err(unexpected("accounts prefer", other)),
        }
    }
    if list {
        return match (product, account, clear) {
            (None, None, false) => Ok(AccountsCommand::Preferences { steam_id, json }),
            _ => Err(usage("accounts prefer --list takes only --steam-id and --json")),
        };
    }
    if json {
        return Err(usage("--json only applies to `accounts list` and `accounts prefer --list`"));
    }
    let product_id = need_product("accounts prefer", product)?;
    match (account, clear) {
        (Some(account), false) => Ok(AccountsCommand::Prefer { product_id, account, steam_id }),
        (None, true) => Ok(AccountsCommand::ClearPreference { product_id, steam_id }),
        (Some(_), true) => Err(usage("accounts prefer: an account or --clear, not both")),
        (None, false) => Err(usage("accounts prefer: which account? (or --clear)")),
    }
}

/// `run <product_id> [--account <id_or_name>] [--exe <path>] [--dir <install_dir>] [--bind-stub-pipes] [-- <game args>…]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunArgs {
    pub product_id: u32,
    pub account: Option<String>,
    pub exe: Option<PathBuf>,
    /// The game's install root (its saves, manifest…), when `--exe` is in a subfolder of it (`Executables\Exe`)
    /// or the registry doesn't list the game.
    pub dir: Option<PathBuf>,
    pub bind_stub_pipes: bool,
    /// Everything after `--`, passed to the game as is.
    pub game_args: Vec<String>,
}

/// `install` / `update` arguments.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InstallArgs {
    pub product_id: u32,
    pub dir: Option<PathBuf>,
    pub account: Option<String>,
    pub json: bool,
}

/// A subcommand's arguments didn't make sense; the message says why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError(pub String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

fn usage(msg: impl Into<String>) -> UsageError {
    UsageError(msg.into())
}

pub const USAGE: &str = "\
daisy-daemon — headless Ubisoft launcher stand-in

As upc.exe (launched by the Ubisoft launcher chain):
  daisy-daemon [-upc_uplay_id <id>] [-uplay_steam_mode] [-upc_game_starter] [--bind-stub-pipes] …

Direct use:
  daisy-daemon login                            sign in on Ubisoft's login page (one-time window) and store the account
  daisy-daemon login --cli [--email <email>]    sign in at the prompt instead (password and 2FA code are asked for)
  daisy-daemon accounts [list] [--json]         list stored accounts (* = default)
  daisy-daemon accounts default <id_or_name>    make an account the default
  daisy-daemon accounts remove <id_or_name>     forget an account and its saved sign-in (and its game preferences)
  daisy-daemon accounts prefer <product_id> <id_or_name> [--steam-id <steamid64>]
                                                sign this game in with that account (when a game connects to the
                                                listener); --steam-id: only for that Steam account
  daisy-daemon accounts prefer <product_id> --clear [--steam-id <steamid64>]
                                                forget that preference
  daisy-daemon accounts prefer --list [--steam-id <steamid64>] [--json]
                                                list the preferences (with --steam-id: that Steam account's and the
                                                ones for every Steam account)
  daisy-daemon games [--json]                   list installed Ubisoft games
  daisy-daemon library [--account <id_or_name>] [--install <product_id>=<dir>]... [--json]
                                                list the games the stored accounts own (signs in; asks demux),
                                                merged with the installed ones (and the --install folders);
                                                flags installs that aren't on the latest build
  daisy-daemon friends [--account <id_or_name>] [--json]
                                                list an account's friends and friend requests (signs in; asks
                                                demux, appearing invisible)
  daisy-daemon run <product_id> [--account <id_or_name>] [--exe <path>] [--dir <install_dir>] [--bind-stub-pipes]
                   [-- <game args>…]
                                                start an installed game signed in with a stored account; --dir: the
                                                game's install root (default: the registry's, else --exe's folder)
  daisy-daemon verify <product_id> [--dir <path>] [--json]
                                                check an installed game's files against its uplay_install.manifest
                                                (offline, read-only); exit 0 = OK, 3 = problems found, 1 = error
  daisy-daemon install <product_id> [--dir <path>] [--account <id_or_name>] [--json]
                                                download and install an owned game (default directory:
                                                %LOCALAPPDATA%\\daisy\\games\\<product_id>); resumes, reuses what is on disk
  daisy-daemon update <product_id> [--dir <path>] [--account <id_or_name>] [--json]
                                                update an installed game to its latest version (changed slices only)
  daisy-daemon uninstall <product_id> [--dir <path>] [--json]
                                                delete the files the game's manifest lists (saves and other files stay)
  --json on install/update/uninstall prints one event per line (NDJSON) for the Millennium plugin

Dormant listener (games started from Steam or a shortcut skip UbisoftGameLauncher/upc):
  daisy-daemon listen [--watch-pid <pid>] [--steam-id <steamid64>]
                                                hold the launcher pipes, idle (no network, no timers, no disk, no
                                                daisy-app) until a game connects; then sign in and serve it, and go
                                                back to idle once it has exited. One per Windows session (exits 0 if
                                                one is already running). --watch-pid: stop when that process exits
                                                (after the current game, if one is running). The account: the
                                                game's `accounts prefer` (--steam-id's own first), else the default
                                                if it owns the game, else another stored account that owns it; an
                                                account demux gives no game ticket hands over to the next
  daisy-daemon listen --stop [--now]            stop the running listener (exit 0 even if none is running); during a
                                                game it stops once the game is over, unless --now
  daisy-daemon listen --status                  print dormant | active <product_id> | paused <pid> | not running
  daisy-daemon listen --prewarm <product_id> [--account <id_or_name>]
                                                sign in now, ahead of the game; back to idle if no game connects
                                                within 20 s
  `run` pauses a running listener (it gets the pipes back when every `run` process has exited)

Replace Ubisoft Connect (no Ubisoft Connect needed to play):
  daisy-daemon setup [--source auto|cdn|local] [--dir <path>] [--json]
                                                put the minimal signed Ubisoft runtime + daisy-daemon (as upc.exe)
                                                in %ProgramFiles%\\Daisy\\runtime (admin-only) and point the launcher's
                                                InstallDir there (needs an administrator terminal: games read HKLM
                                                only). local = copy from Ubisoft Connect, cdn = from Ubisoft's official
                                                installer on its CDN, auto (default) = local if present, else cdn.
                                                The original InstallDir is saved once to
                                                %ProgramFiles%\\Daisy\\runtime-backup.json
  daisy-daemon setup --status [--dir <path>] [--json]
                                                show the runtime's files, InstallDir and the backup (read-only)
  daisy-daemon setup --restore [--json]         put the original InstallDir back (administrator terminal)
";

/// Remove every `flag` from `args`; whether there was one.
fn take_flag(args: &mut Vec<String>, flag: &str) -> bool {
    let before = args.len();
    args.retain(|a| a != flag);
    args.len() != before
}

fn value(flag: &str, args: &mut impl Iterator<Item = String>) -> Result<String, UsageError> {
    args.next().filter(|v| !v.is_empty()).ok_or_else(|| usage(format!("{flag} needs a value")))
}

fn unexpected(cmd: &str, arg: &str) -> UsageError {
    usage(format!("{cmd}: unexpected argument {arg:?}"))
}

fn product_id(cmd: &str, p: &str) -> Result<u32, UsageError> {
    p.parse().map_err(|_| usage(format!("{cmd}: {p:?} is not a product id")))
}

fn need_product(cmd: &str, product: Option<u32>) -> Result<u32, UsageError> {
    product.ok_or_else(|| usage(format!("{cmd}: which product id?")))
}

/// `<cmd> <product_id> [--dir <path>] [--json]`, plus `--account <id_or_name>` when `allow_account`.
fn product_args(cmd: &str, mut rest: impl Iterator<Item = String>, allow_account: bool) -> Result<InstallArgs, UsageError> {
    let (mut product, mut out) = (None, InstallArgs::default());
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--json" => out.json = true,
            "--dir" => out.dir = Some(value("--dir", &mut rest)?.into()),
            "--account" if allow_account => out.account = Some(value("--account", &mut rest)?),
            p if product.is_none() && !p.starts_with('-') => product = Some(product_id(cmd, p)?),
            other => return Err(unexpected(cmd, other)),
        }
    }
    out.product_id = need_product(cmd, product)?;
    Ok(out)
}

fn setup_args(mut rest: impl Iterator<Item = String>) -> Result<SetupArgs, UsageError> {
    let mut out = SetupArgs::default();
    let mut source_given = false;
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--json" => out.json = true,
            "--dir" => out.dir = Some(value("--dir", &mut rest)?.into()),
            "--source" => {
                out.source = value("--source", &mut rest)?.parse().map_err(|e| usage(format!("setup: {e}")))?;
                source_given = true;
            }
            "--status" | "--restore" if out.action != SetupAction::Setup => {
                return Err(usage("setup: --status and --restore don't go together"))
            }
            "--status" => out.action = SetupAction::Status,
            "--restore" => out.action = SetupAction::Restore,
            other => return Err(unexpected("setup", other)),
        }
    }
    if source_given && out.action != SetupAction::Setup {
        return Err(usage("setup: --source only applies when setting up"));
    }
    if out.dir.is_some() && out.action == SetupAction::Restore {
        return Err(usage("setup: --restore takes no --dir (the backup says what to restore)"));
    }
    Ok(out)
}

/// `--install <product_id>=<dir>`.
fn install_arg(v: String) -> Result<(u32, PathBuf), UsageError> {
    v.split_once('=')
        .and_then(|(id, dir)| Some((id.parse::<u32>().ok()?, dir)))
        .filter(|(_, dir)| !dir.is_empty())
        .map(|(id, dir)| (id, PathBuf::from(dir)))
        .ok_or_else(|| usage(format!("--install: expected <product_id>=<dir>, got {v:?}")))
}

impl Command {
    pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Self, UsageError> {
        let args: Vec<String> = args.into_iter().collect();
        let Some(first) = args.first() else { return Ok(Command::Serve(Cli::default())) };
        let mut rest = args[1..].iter().cloned();
        match first.as_str() {
            "help" | "-h" | "--help" | "/?" => Ok(Command::Help),
            "login" => {
                let (mut email, mut cli) = (None, false);
                while let Some(a) = rest.next() {
                    match a.as_str() {
                        "--cli" | "--basic" => cli = true,
                        "--email" => email = Some(value("--email", &mut rest)?),
                        "--password" => return Err(usage("passwords are never taken on the command line; you'll be prompted")),
                        other => return Err(unexpected("login", other)),
                    }
                }
                if email.is_some() && !cli {
                    return Err(usage("--email only applies to `login --cli`"));
                }
                Ok(Command::Login { cli, email })
            }
            "accounts" => {
                let mut args: Vec<String> = rest.collect();
                let json = take_flag(&mut args, "--json");
                let mut rest = args.into_iter();
                let cmd = match rest.next().as_deref() {
                    None | Some("list") => AccountsCommand::List { json },
                    Some("default") => AccountsCommand::Default(value("accounts default", &mut rest)?),
                    Some("remove") => AccountsCommand::Remove(value("accounts remove", &mut rest)?),
                    Some("prefer") => return prefer_args(rest, json).map(Command::Accounts),
                    Some(other) => return Err(usage(format!("accounts: unknown action {other:?}"))),
                };
                if json && !matches!(cmd, AccountsCommand::List { .. }) {
                    return Err(usage("--json only applies to `accounts list`"));
                }
                match rest.next() {
                    Some(extra) => Err(unexpected("accounts", &extra)),
                    None => Ok(Command::Accounts(cmd)),
                }
            }
            cmd @ ("games" | "library" | "friends") => {
                let (mut account, mut json, mut installs) = (None, false, Vec::new());
                while let Some(a) = rest.next() {
                    match a.as_str() {
                        "--json" => json = true,
                        "--account" if cmd != "games" => account = Some(value("--account", &mut rest)?),
                        "--install" if cmd == "library" => installs.push(install_arg(value("--install", &mut rest)?)?),
                        other => return Err(unexpected(cmd, other)),
                    }
                }
                Ok(match cmd {
                    "games" => Command::Games { json },
                    "library" => Command::Library { account, json, installs },
                    _ => Command::Friends { account, json },
                })
            }
            "run" => {
                let (mut product, mut run) = (None, RunArgs::default());
                while let Some(a) = rest.next() {
                    match a.as_str() {
                        "--account" => run.account = Some(value("--account", &mut rest)?),
                        "--exe" => run.exe = Some(value("--exe", &mut rest)?.into()),
                        "--dir" => run.dir = Some(value("--dir", &mut rest)?.into()),
                        "--bind-stub-pipes" => run.bind_stub_pipes = true,
                        "--" => run.game_args = rest.by_ref().collect(),
                        p if product.is_none() && !p.starts_with('-') => product = Some(product_id("run", p)?),
                        other => return Err(unexpected("run", other)),
                    }
                }
                run.product_id = need_product("run", product)?;
                Ok(Command::Run(run))
            }
            cmd @ ("verify" | "uninstall") => {
                let a = product_args(cmd, rest, false)?;
                let (product_id, dir, json) = (a.product_id, a.dir, a.json);
                Ok(if cmd == "verify" { Command::Verify { product_id, dir, json } } else { Command::Uninstall { product_id, dir, json } })
            }
            "install" => Ok(Command::Install(product_args("install", rest, true)?)),
            "update" => Ok(Command::Update(product_args("update", rest, true)?)),
            "setup" => Ok(Command::Setup(setup_args(rest)?)),
            "listen" => Ok(Command::Listen(listen_args(rest)?)),
            _ if launcher_args(&args) => Ok(Command::Serve(Cli::parse(args))),
            other => Err(usage(format!("unknown command {other:?} (launcher mode needs a -upc_… or -uplay_… flag)"))),
        }
    }
}

/// Arguments the Ubisoft launcher chain passed (launcher mode): any `-upc_…` / `-uplay_…` flag, known or one a
/// launcher update added, or nothing but `--bind-stub-pipes`. Anything else (a mistyped subcommand, `--version`) is
/// a usage error rather than holding the launcher pipes for minutes.
fn launcher_args(args: &[String]) -> bool {
    let launcher_flag = |a: &String| {
        let a = a.to_ascii_lowercase();
        a.starts_with("-upc_") || a.starts_with("-uplay_")
    };
    args.iter().any(launcher_flag) || args.iter().all(|a| a == "--bind-stub-pipes")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, UsageError> {
        Command::parse(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn launcher_flags_still_serve() {
        let c = parse(&["-upc_uplay_id", "1843", "-uplay_steam_mode", "-upc_game_starter", "--bind-stub-pipes", "-x"]).unwrap();
        let Command::Serve(cli) = c else { panic!("{c:?}") };
        assert_eq!(cli.uplay_id, Some(1843));
        assert!(cli.steam_mode && cli.game_starter && cli.bind_stub_pipes);
        assert_eq!(cli.ignored, vec!["-x".to_string()]);
        assert_eq!(parse(&[]).unwrap(), Command::Serve(Cli::default()));
        // Anything with a launcher flag keeps the never-fail launcher behaviour, unknown words and flags included.
        assert!(matches!(parse(&["whatever", "-upc_uplay_id", "3352"]).unwrap(), Command::Serve(c) if c.uplay_id == Some(3352)));
        assert!(matches!(parse(&["-uplay_new_flag_from_an_update", "x"]).unwrap(), Command::Serve(c) if c.ignored.len() == 2));
        assert!(matches!(parse(&["-UPC_GAME_STARTER"]).unwrap(), Command::Serve(_)));
        assert!(matches!(parse(&["--bind-stub-pipes"]).unwrap(), Command::Serve(c) if c.bind_stub_pipes));
    }

    #[test]
    fn a_mistyped_command_is_a_usage_error_not_launcher_mode() {
        for args in [&["lisen"][..], &["--version"], &["-v"], &["lisen", "--stop"], &["--bind-stub-pipes", "lisen"], &["upc_uplay_id"]] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        let e = parse(&["lisen"]).unwrap_err();
        assert!(e.0.contains("\"lisen\""), "{e}");
    }

    #[test]
    fn subcommands() {
        assert_eq!(parse(&["login"]).unwrap(), Command::Login { cli: false, email: None });
        assert_eq!(parse(&["login", "--cli"]).unwrap(), Command::Login { cli: true, email: None });
        assert_eq!(parse(&["login", "--basic"]).unwrap(), Command::Login { cli: true, email: None });
        assert_eq!(
            parse(&["login", "--cli", "--email", "a@b.c"]).unwrap(),
            Command::Login { cli: true, email: Some("a@b.c".into()) }
        );
        assert!(parse(&["login", "--email", "a@b.c"]).is_err(), "the web login asks for the email itself");
        assert!(parse(&["login", "--password", "hunter2"]).is_err());
        assert_eq!(parse(&["accounts"]).unwrap(), Command::Accounts(AccountsCommand::List { json: false }));
        assert_eq!(parse(&["accounts", "list"]).unwrap(), Command::Accounts(AccountsCommand::List { json: false }));
        assert_eq!(parse(&["accounts", "--json"]).unwrap(), Command::Accounts(AccountsCommand::List { json: true }));
        assert_eq!(parse(&["accounts", "list", "--json"]).unwrap(), Command::Accounts(AccountsCommand::List { json: true }));
        assert!(parse(&["accounts", "remove", "Bob", "--json"]).is_err());
        assert_eq!(parse(&["accounts", "default", "Bob"]).unwrap(), Command::Accounts(AccountsCommand::Default("Bob".into())));
        assert_eq!(parse(&["accounts", "remove", "p-1"]).unwrap(), Command::Accounts(AccountsCommand::Remove("p-1".into())));
        assert!(parse(&["accounts", "remove"]).is_err());
        assert!(parse(&["accounts", "frobnicate"]).is_err());
        assert_eq!(parse(&["games"]).unwrap(), Command::Games { json: false });
        assert_eq!(parse(&["games", "--json"]).unwrap(), Command::Games { json: true });
        assert!(parse(&["games", "--xml"]).is_err());
        assert_eq!(parse(&["library"]).unwrap(), Command::Library { account: None, json: false, installs: vec![] });
        assert_eq!(
            parse(&["library", "--json", "--account", "Bob"]).unwrap(),
            Command::Library { account: Some("Bob".into()), json: true, installs: vec![] }
        );
        assert_eq!(
            parse(&["library", "--install", r"720=D:\Games\AC Unity", "--install", r"3352=C:\a=b"]).unwrap(),
            Command::Library {
                account: None,
                json: false,
                installs: vec![(720, r"D:\Games\AC Unity".into()), (3352, r"C:\a=b".into())]
            }
        );
        for bad in ["720", r"x=D:\a", "720=", r"=D:\a", r"-1=D:\a"] {
            assert!(parse(&["library", "--install", bad]).is_err(), "{bad}");
        }
        assert!(parse(&["library", "--install"]).is_err());
        assert!(parse(&["friends", "--install", r"720=D:\a"]).is_err());
        assert!(parse(&["library", "--account"]).is_err());
        assert!(parse(&["library", "3352"]).is_err());
        assert_eq!(parse(&["friends"]).unwrap(), Command::Friends { account: None, json: false });
        assert_eq!(
            parse(&["friends", "--account", "Bob", "--json"]).unwrap(),
            Command::Friends { account: Some("Bob".into()), json: true }
        );
        assert!(parse(&["friends", "--online"]).is_err());
        assert_eq!(parse(&["--help"]).unwrap(), Command::Help);
    }

    #[test]
    fn run_args() {
        assert_eq!(parse(&["run", "3352"]).unwrap(), Command::Run(RunArgs { product_id: 3352, ..Default::default() }));
        let c = parse(&["run", "--account", "Bob", "3352", "--exe", r"D:\x\UNO.exe", "--bind-stub-pipes", "--", "-a", "--b"]).unwrap();
        assert_eq!(
            c,
            Command::Run(RunArgs {
                product_id: 3352,
                account: Some("Bob".into()),
                exe: Some(r"D:\x\UNO.exe".into()),
                dir: None,
                bind_stub_pipes: true,
                game_args: vec!["-a".into(), "--b".into()],
            })
        );
        assert_eq!(
            parse(&["run", "3352", "--exe", r"D:\G\Executables\Exe\G.exe", "--dir", r"D:\G"]).unwrap(),
            Command::Run(RunArgs {
                product_id: 3352,
                exe: Some(r"D:\G\Executables\Exe\G.exe".into()),
                dir: Some(r"D:\G".into()),
                ..Default::default()
            })
        );
        assert!(parse(&["run", "3352", "--dir"]).is_err());
        assert!(parse(&["run"]).is_err());
        assert!(parse(&["run", "uno"]).is_err());
        assert!(parse(&["run", "3352", "--account"]).is_err());
        assert!(parse(&["run", "3352", "4000"]).is_err());
    }

    #[test]
    fn verify_args() {
        assert_eq!(parse(&["verify", "3352"]).unwrap(), Command::Verify { product_id: 3352, dir: None, json: false });
        assert_eq!(
            parse(&["verify", "--json", "3352", "--dir", r"D:\Games\UNO"]).unwrap(),
            Command::Verify { product_id: 3352, dir: Some(r"D:\Games\UNO".into()), json: true }
        );
        assert!(parse(&["verify"]).is_err());
        assert!(parse(&["verify", "uno"]).is_err());
        assert!(parse(&["verify", "3352", "--dir"]).is_err());
        assert!(parse(&["verify", "3352", "4000"]).is_err());
        assert!(parse(&["verify", "3352", "--repair"]).is_err());
    }

    #[test]
    fn install_update_uninstall_args() {
        let base = InstallArgs { product_id: 3352, ..Default::default() };
        assert_eq!(parse(&["install", "3352"]).unwrap(), Command::Install(base.clone()));
        assert_eq!(
            parse(&["install", "--json", "3352", "--dir", r"D:\Games\UNO", "--account", "Bob"]).unwrap(),
            Command::Install(InstallArgs {
                product_id: 3352,
                dir: Some(r"D:\Games\UNO".into()),
                account: Some("Bob".into()),
                json: true
            })
        );
        assert_eq!(parse(&["update", "3352", "--json"]).unwrap(), Command::Update(InstallArgs { json: true, ..base }));
        assert_eq!(
            parse(&["uninstall", "3352", "--dir", r"D:\Games\UNO", "--json"]).unwrap(),
            Command::Uninstall { product_id: 3352, dir: Some(r"D:\Games\UNO".into()), json: true }
        );
        for bad in [
            &["install"][..],
            &["install", "uno"],
            &["install", "3352", "--dir"],
            &["install", "3352", "--account"],
            &["install", "3352", "4000"],
            &["update"],
            &["update", "3352", "--force"],
            &["uninstall", "3352", "--account", "Bob"],
            &["uninstall"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn listen_args() {
        assert_eq!(parse(&["listen"]).unwrap(), Command::Listen(ListenArgs::Serve { watch_pid: None, steam_id: None }));
        assert_eq!(
            parse(&["listen", "--watch-pid", "4242"]).unwrap(),
            Command::Listen(ListenArgs::Serve { watch_pid: Some(4242), steam_id: None })
        );
        assert_eq!(
            parse(&["listen", "--steam-id", "76561198000000001", "--watch-pid", "4242"]).unwrap(),
            Command::Listen(ListenArgs::Serve { watch_pid: Some(4242), steam_id: Some("76561198000000001".into()) })
        );
        assert_eq!(parse(&["listen", "--stop"]).unwrap(), Command::Listen(ListenArgs::Stop { now: false }));
        assert_eq!(parse(&["listen", "--stop", "--now"]).unwrap(), Command::Listen(ListenArgs::Stop { now: true }));
        assert_eq!(parse(&["listen", "--now", "--stop"]).unwrap(), Command::Listen(ListenArgs::Stop { now: true }));
        assert_eq!(parse(&["listen", "--status"]).unwrap(), Command::Listen(ListenArgs::Status));
        assert_eq!(
            parse(&["listen", "--prewarm", "1843"]).unwrap(),
            Command::Listen(ListenArgs::Prewarm { product_id: 1843, account: None })
        );
        assert_eq!(
            parse(&["listen", "--account", "Bob", "--prewarm", "1843"]).unwrap(),
            Command::Listen(ListenArgs::Prewarm { product_id: 1843, account: Some("Bob".into()) })
        );
        for bad in [
            &["listen", "--watch-pid"][..],
            &["listen", "--watch-pid", "x"],
            &["listen", "--watch-pid", "0"],
            &["listen", "--stop", "--status"],
            &["listen", "--now"],
            &["listen", "--status", "--now"],
            &["listen", "--prewarm", "1843", "--now"],
            &["listen", "--stop", "--watch-pid", "4"],
            &["listen", "--account", "Bob"],
            &["listen", "--stop", "--account", "Bob"],
            &["listen", "--prewarm"],
            &["listen", "--prewarm", "siege"],
            &["listen", "1843"],
            &["listen", "--steam-id"],
            &["listen", "--steam-id", "STEAM_0:1:1"],
            &["listen", "--steam-id", "7656119800000000x"],
            &["listen", "--steam-id", "0"],
            &["listen", "--steam-id", "123456789012345678901"],
            &["listen", "--status", "--steam-id", "76561198000000001"],
            &["listen", "--prewarm", "1843", "--steam-id", "76561198000000001"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn accounts_prefer_args() {
        let steam = Some("76561198000000001".to_string());
        assert_eq!(
            parse(&["accounts", "prefer", "1843", "p-alt"]).unwrap(),
            Command::Accounts(AccountsCommand::Prefer { product_id: 1843, account: "p-alt".into(), steam_id: None })
        );
        assert_eq!(
            parse(&["accounts", "prefer", "1843", "Alt Name", "--steam-id", "76561198000000001"]).unwrap(),
            Command::Accounts(AccountsCommand::Prefer { product_id: 1843, account: "Alt Name".into(), steam_id: steam.clone() })
        );
        assert_eq!(
            parse(&["accounts", "prefer", "--steam-id", "076561198000000001", "1843", "--clear"]).unwrap(),
            Command::Accounts(AccountsCommand::ClearPreference { product_id: 1843, steam_id: steam.clone() }),
            "leading zeros dropped"
        );
        assert_eq!(
            parse(&["accounts", "prefer", "1843", "--clear"]).unwrap(),
            Command::Accounts(AccountsCommand::ClearPreference { product_id: 1843, steam_id: None })
        );
        assert_eq!(
            parse(&["accounts", "prefer", "--list", "--json"]).unwrap(),
            Command::Accounts(AccountsCommand::Preferences { steam_id: None, json: true })
        );
        assert_eq!(
            parse(&["accounts", "--json", "prefer", "--list", "--steam-id", "76561198000000001"]).unwrap(),
            Command::Accounts(AccountsCommand::Preferences { steam_id: steam, json: true })
        );
        for bad in [
            &["accounts", "prefer"][..],
            &["accounts", "prefer", "1843"],
            &["accounts", "prefer", "siege", "p-alt"],
            &["accounts", "prefer", "1843", "p-alt", "extra"],
            &["accounts", "prefer", "1843", "p-alt", "--clear"],
            &["accounts", "prefer", "1843", "p-alt", "--json"],
            &["accounts", "prefer", "1843", "--list"],
            &["accounts", "prefer", "--list", "--clear"],
            &["accounts", "prefer", "1843", "p-alt", "--steam-id"],
            &["accounts", "prefer", "1843", "p-alt", "--steam-id", "abc"],
            &["accounts", "prefer", "1843", "--clear", "--steam-id", "-5"],
            &["accounts", "prefer", "--list", "--steam-id", "0"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn setup_args() {
        use crate::runtime::Source;
        assert_eq!(parse(&["setup"]).unwrap(), Command::Setup(SetupArgs::default()));
        assert_eq!(
            parse(&["setup", "--source", "cdn", "--dir", r"D:\rt", "--json"]).unwrap(),
            Command::Setup(SetupArgs { action: SetupAction::Setup, source: Source::Cdn, dir: Some(r"D:\rt".into()), json: true })
        );
        assert_eq!(
            parse(&["setup", "--source", "local"]).unwrap(),
            Command::Setup(SetupArgs { source: Source::Local, ..Default::default() })
        );
        assert_eq!(
            parse(&["setup", "--status", "--json"]).unwrap(),
            Command::Setup(SetupArgs { action: SetupAction::Status, json: true, ..Default::default() })
        );
        assert_eq!(
            parse(&["setup", "--status", "--dir", r"D:\rt"]).unwrap(),
            Command::Setup(SetupArgs { action: SetupAction::Status, dir: Some(r"D:\rt".into()), ..Default::default() })
        );
        assert_eq!(
            parse(&["setup", "--restore"]).unwrap(),
            Command::Setup(SetupArgs { action: SetupAction::Restore, ..Default::default() })
        );
        for bad in [
            &["setup", "--source"][..],
            &["setup", "--source", "web"],
            &["setup", "--status", "--restore"],
            &["setup", "--restore", "--source", "cdn"],
            &["setup", "--restore", "--dir", r"D:\rt"],
            &["setup", "--dir"],
            &["setup", "3352"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
