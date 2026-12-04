use std::path::PathBuf;
use std::process::ExitCode;
use upcswap::{install, process_running, restore, status, State};

const DEFAULT_DIR: &str = r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher";
const USAGE: &str = "usage: upcswap status|install <daisy-daemon.exe>|restore [--dir <launcher dir>]";

/// Running check that refuses (reports "running") when it can't tell, so a swap never proceeds blind.
fn upc_running() -> bool {
    process_running("upc.exe").unwrap_or_else(|e| {
        eprintln!("warning: could not check whether upc.exe is running ({e}); refusing to proceed");
        true
    })
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut dir = PathBuf::from(DEFAULT_DIR);
    if let Some(i) = args.iter().position(|a| a == "--dir") {
        if i + 1 >= args.len() {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
        dir = PathBuf::from(args.remove(i + 1));
        args.remove(i);
    }
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match argv.as_slice() {
        ["status"] => {
            match status(&dir) {
                State::Real => println!("real Ubisoft Connect is installed"),
                State::Lite => println!("daisy-daemon is installed (real launcher kept as upc.real.exe)"),
                State::Missing => println!("no upc.exe found in {}", dir.display()),
                State::Inconsistent(why) => println!("inconsistent: {why}"),
            }
            Ok(())
        }
        ["install", lite] => {
            install(&dir, &PathBuf::from(lite), upc_running()).map(|_| println!("daisy-daemon installed"))
        }
        ["restore"] => restore(&dir, upc_running()).map(|_| println!("real Ubisoft Connect restored")),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
