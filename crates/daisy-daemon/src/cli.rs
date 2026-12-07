//! Command line as the Ubisoft launcher chain passes it. Never fails: anything we don't know is
//! kept in `ignored` and logged, because a launcher update may add flags at any time.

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

/// What daisy-daemon was asked to do. Launched by the Ubisoft launcher chain (as `upc.exe`) the arguments are
/// launcher flags and it serves the pipes ([`Command::Serve`]); run by a user or a plugin, the first argument names a
/// subcommand. Launcher flags all start with `-`, so the two never collide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Launcher mode: the flags as [`Cli::parse`] reads them.
    Serve(Cli),
    /// `login`: sign in with a Ubisoft account and store it. By default through Ubisoft's own web login page in a
    /// one-time WebView2 window; `--cli` (or `--basic`) prompts for email, password and 2FA code instead (the password
    /// is never taken on the command line).
    Login { cli: bool, email: Option<String> },
    Accounts(AccountsCommand),
    /// `games [--json]`: list the installed Ubisoft games.
    Games { json: bool },
    /// `library [--account <id_or_name>] [--install <product_id>=<dir>]... [--json]`: the games the stored accounts
    /// own (playable base games only), merged with the installed ones. `--install` names an install the registry
    /// doesn't list (an `install --dir` made without admin rights).
    Library { account: Option<String>, json: bool, installs: Vec<(u32, std::path::PathBuf)> },
    /// `friends [--account <id_or_name>] [--json]`: one look at an account's friends and incoming friend requests
    /// (signs in; connects to demux's friends service showing the account as invisible).
    Friends { account: Option<String>, json: bool },
    Run(RunArgs),
    /// `verify <product_id> [--dir <path>] [--json]`: re-hash an installed game's files against its
    /// `uplay_install.manifest` (offline; nothing is changed).
    Verify { product_id: u32, dir: Option<std::path::PathBuf>, json: bool },
    /// `install <product_id> [--dir <path>] [--account <id_or_name>] [--json]`: download the product's latest manifest
    /// from the CDN (resuming / reusing what is on disk).
    Install(InstallArgs),
    /// `update <product_id> [--dir <path>] [--account <id_or_name>] [--json]`: bring an existing install to the latest
    /// manifest (only changed slices are downloaded); nothing to do when it already has it.
    Update(InstallArgs),
    /// `uninstall <product_id> [--dir <path>] [--json]`: delete exactly the files the install's manifest lists.
    Uninstall { product_id: u32, dir: Option<std::path::PathBuf>, json: bool },
    /// `setup [--source auto|cdn|local] [--dir <path>] [--status] [--restore] [--json]`: Zero-Connect mode (see
    /// [`crate::runtime`]).
    Setup(SetupArgs),
    /// `help`, `-h`, `--help`.
    Help,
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
    pub dir: Option<std::path::PathBuf>,
    pub json: bool,
}

fn setup_args(rest: impl Iterator<Item = String>) -> Result<SetupArgs, UsageError> {
    let mut rest = rest;
    let mut out = SetupArgs::default();
    let mut source_given = false;
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--json" => out.json = true,
            "--dir" => out.dir = Some(value("--dir", &mut rest)?.into()),
            "--source" => {
                out.source = value("--source", &mut rest)?.parse().map_err(|e| UsageError(format!("setup: {e}")))?;
                source_given = true;
            }
            "--status" | "--restore" => {
                if out.action != SetupAction::Setup {
                    return Err(UsageError("setup: --status and --restore don't go together".into()));
                }
                out.action = if a == "--status" { SetupAction::Status } else { SetupAction::Restore };
            }
            other => return Err(UsageError(format!("setup: unexpected argument {other:?}"))),
        }
    }
    if source_given && out.action != SetupAction::Setup {
        return Err(UsageError("setup: --source only applies when setting up".into()));
    }
    if out.dir.is_some() && out.action == SetupAction::Restore {
        return Err(UsageError("setup: --restore takes no --dir (the backup says what to restore)".into()));
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountsCommand {
    /// `accounts [list] [--json]`
    List { json: bool },
    Default(String),
    Remove(String),
}

/// `run <product_id> [--account <id_or_name>] [--exe <path>] [--bind-stub-pipes] [-- <game args>…]`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunArgs {
    pub product_id: u32,
    pub account: Option<String>,
    pub exe: Option<std::path::PathBuf>,
    pub bind_stub_pipes: bool,
    /// Everything after `--`, passed to the game as is.
    pub game_args: Vec<String>,
}

/// `install` / `update` arguments.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InstallArgs {
    pub product_id: u32,
    pub dir: Option<std::path::PathBuf>,
    pub account: Option<String>,
    pub json: bool,
}

/// `<cmd> <product_id> [--dir <path>] [--json]`, plus `--account <id_or_name>` when `account` is allowed.
fn product_args(cmd: &str, rest: impl Iterator<Item = String>, allow_account: bool) -> Result<InstallArgs, UsageError> {
    let mut rest = rest;
    let (mut product, mut out) = (None, InstallArgs::default());
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--json" => out.json = true,
            "--dir" => out.dir = Some(value("--dir", &mut rest)?.into()),
            "--account" if allow_account => out.account = Some(value("--account", &mut rest)?),
            p if product.is_none() && !p.starts_with('-') => {
                product = Some(p.parse::<u32>().map_err(|_| UsageError(format!("{cmd}: {p:?} is not a product id")))?)
            }
            other => return Err(UsageError(format!("{cmd}: unexpected argument {other:?}"))),
        }
    }
    out.product_id = product.ok_or_else(|| UsageError(format!("{cmd}: which product id?")))?;
    Ok(out)
}

/// A subcommand's arguments didn't make sense; the message says why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError(pub String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for UsageError {}

pub const USAGE: &str = "\
daisy-daemon — headless Ubisoft launcher stand-in

As upc.exe (launched by the Ubisoft launcher chain):
  daisy-daemon [-upc_uplay_id <id>] [-uplay_steam_mode] [-upc_game_starter] [--bind-stub-pipes] …

Direct use:
  daisy-daemon login                            sign in on Ubisoft's login page (one-time window) and store the account
  daisy-daemon login --cli [--email <email>]    sign in at the prompt instead (password and 2FA code are asked for)
  daisy-daemon accounts [list] [--json]         list stored accounts (* = default)
  daisy-daemon accounts default <id_or_name>    make an account the default
  daisy-daemon accounts remove <id_or_name>     forget an account and its saved sign-in
  daisy-daemon games [--json]                   list installed Ubisoft games
  daisy-daemon library [--account <id_or_name>] [--install <product_id>=<dir>]... [--json]
                                                list the games the stored accounts own (signs in; asks demux),
                                                merged with the installed ones (and the --install folders);
                                                flags installs that aren't on the latest build
  daisy-daemon friends [--account <id_or_name>] [--json]
                                                list an account's friends and friend requests (signs in; asks
                                                demux, appearing invisible)
  daisy-daemon run <product_id> [--account <id_or_name>] [--exe <path>] [--bind-stub-pipes] [-- <game args>…]
                                                start an installed game signed in with a stored account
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

Zero-Connect mode (no Ubisoft Connect needed to play):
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
    args.next().filter(|v| !v.is_empty()).ok_or_else(|| UsageError(format!("{flag} needs a value")))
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
                        "--password" => {
                            return Err(UsageError("passwords are never taken on the command line; you'll be prompted".into()))
                        }
                        other => return Err(UsageError(format!("login: unexpected argument {other:?}"))),
                    }
                }
                if email.is_some() && !cli {
                    return Err(UsageError("--email only applies to `login --cli`".into()));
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
                    Some(other) => return Err(UsageError(format!("accounts: unknown action {other:?}"))),
                };
                if json && !matches!(cmd, AccountsCommand::List { .. }) {
                    return Err(UsageError("--json only applies to `accounts list`".into()));
                }
                match rest.next() {
                    Some(extra) => Err(UsageError(format!("accounts: unexpected argument {extra:?}"))),
                    None => Ok(Command::Accounts(cmd)),
                }
            }
            "games" => {
                let mut json = false;
                for a in rest {
                    match a.as_str() {
                        "--json" => json = true,
                        other => return Err(UsageError(format!("games: unexpected argument {other:?}"))),
                    }
                }
                Ok(Command::Games { json })
            }
            cmd @ ("library" | "friends") => {
                let (mut account, mut json, mut installs) = (None, false, Vec::new());
                while let Some(a) = rest.next() {
                    match a.as_str() {
                        "--json" => json = true,
                        "--account" => account = Some(value("--account", &mut rest)?),
                        "--install" if cmd == "library" => {
                            let v = value("--install", &mut rest)?;
                            let install = v
                                .split_once('=')
                                .and_then(|(id, dir)| Some((id.parse::<u32>().ok()?, dir)))
                                .filter(|(_, dir)| !dir.is_empty())
                                .map(|(id, dir)| (id, std::path::PathBuf::from(dir)));
                            installs.push(install.ok_or_else(|| {
                                UsageError(format!("--install: expected <product_id>=<dir>, got {v:?}"))
                            })?);
                        }
                        other => return Err(UsageError(format!("{cmd}: unexpected argument {other:?}"))),
                    }
                }
                Ok(if cmd == "library" {
                    Command::Library { account, json, installs }
                } else {
                    Command::Friends { account, json }
                })
            }
            "run" => {
                let mut run = RunArgs::default();
                let mut product = None;
                while let Some(a) = rest.next() {
                    match a.as_str() {
                        "--account" => run.account = Some(value("--account", &mut rest)?),
                        "--exe" => run.exe = Some(value("--exe", &mut rest)?.into()),
                        "--bind-stub-pipes" => run.bind_stub_pipes = true,
                        "--" => {
                            run.game_args = rest.by_ref().collect();
                        }
                        p if product.is_none() && !p.starts_with('-') => {
                            product = Some(p.parse::<u32>().map_err(|_| UsageError(format!("run: {p:?} is not a product id")))?)
                        }
                        other => return Err(UsageError(format!("run: unexpected argument {other:?}"))),
                    }
                }
                run.product_id = product.ok_or_else(|| UsageError("run: which product id?".into()))?;
                Ok(Command::Run(run))
            }
            "verify" => {
                let (mut product, mut dir, mut json) = (None, None, false);
                while let Some(a) = rest.next() {
                    match a.as_str() {
                        "--json" => json = true,
                        "--dir" => dir = Some(value("--dir", &mut rest)?.into()),
                        p if product.is_none() && !p.starts_with('-') => {
                            product =
                                Some(p.parse::<u32>().map_err(|_| UsageError(format!("verify: {p:?} is not a product id")))?)
                        }
                        other => return Err(UsageError(format!("verify: unexpected argument {other:?}"))),
                    }
                }
                let product_id = product.ok_or_else(|| UsageError("verify: which product id?".into()))?;
                Ok(Command::Verify { product_id, dir, json })
            }
            "install" => Ok(Command::Install(product_args("install", rest, true)?)),
            "update" => Ok(Command::Update(product_args("update", rest, true)?)),
            "uninstall" => {
                let a = product_args("uninstall", rest, false)?;
                Ok(Command::Uninstall { product_id: a.product_id, dir: a.dir, json: a.json })
            }
            "setup" => Ok(Command::Setup(setup_args(rest)?)),
            _ => Ok(Command::Serve(Cli::parse(args))),
        }
    }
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
        // Anything that isn't a subcommand keeps the never-fail launcher behaviour.
        assert!(matches!(parse(&["whatever", "-upc_uplay_id", "3352"]).unwrap(), Command::Serve(c) if c.uplay_id == Some(3352)));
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
                bind_stub_pipes: true,
                game_args: vec!["-a".into(), "--b".into()],
            })
        );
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
