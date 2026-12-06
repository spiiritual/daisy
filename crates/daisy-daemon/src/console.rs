//! Terminal plumbing for the direct-use subcommands. Release builds are windowless (`windows_subsystem =
//! "windows"`, so a Steam launch never flashes a console), which leaves `login`, `accounts` and `games` with nowhere
//! to print: [`ensure_console`] attaches one. [`StdioPrompter`] reads answers from stdin, hiding typed secrets when
//! stdin is a console.

use std::io::{self, BufRead, Write};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::{
    AllocConsole, AttachConsole, GetConsoleMode, GetStdHandle, SetConsoleMode, ATTACH_PARENT_PROCESS, CONSOLE_MODE,
    ENABLE_ECHO_INPUT, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

use crate::commands::Prompter;

fn std_handle(which: u32) -> Option<HANDLE> {
    // SAFETY: GetStdHandle only reads the process's standard handle table.
    let h = unsafe { GetStdHandle(which) };
    (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(h)
}

/// Make sure stdout goes somewhere. Redirected output (a plugin's pipes) and a debug build's own console are left
/// alone. Otherwise attach to the parent's console (`games`, `accounts`), or — when `interactive`, since a shell that
/// doesn't wait for a GUI program would read the same keystrokes — open a console of our own (`login`).
pub fn ensure_console(interactive: bool) {
    if std_handle(STD_OUTPUT_HANDLE).is_some() {
        return;
    }
    // SAFETY: plain console API calls without pointers.
    unsafe {
        if interactive || AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            AllocConsole();
        }
    }
}

/// Prompts on stderr (so stdout stays clean for a plugin parsing it), answers from stdin.
pub struct StdioPrompter;

impl StdioPrompter {
    fn read_line() -> io::Result<String> {
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stdin closed"));
        }
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    }

    fn prompt(text: &str) -> io::Result<()> {
        let mut e = io::stderr().lock();
        e.write_all(text.as_bytes())?;
        e.flush()
    }
}

impl Prompter for StdioPrompter {
    fn ask(&mut self, prompt: &str) -> io::Result<String> {
        Self::prompt(prompt)?;
        Self::read_line()
    }

    fn ask_secret(&mut self, prompt: &str) -> io::Result<String> {
        Self::prompt(prompt)?;
        let Some(h) = std_handle(STD_INPUT_HANDLE) else { return Self::read_line() };
        let mut mode: CONSOLE_MODE = 0;
        // SAFETY: valid handle and out-pointer; fails (returns 0) when stdin is a pipe or file, not a console.
        if unsafe { GetConsoleMode(h, &mut mode) } == 0 {
            return Self::read_line();
        }
        // SAFETY: same console handle; echo is restored below whatever the read returns.
        unsafe { SetConsoleMode(h, mode & !ENABLE_ECHO_INPUT) };
        let line = Self::read_line();
        // SAFETY: restores the mode read above.
        unsafe { SetConsoleMode(h, mode) };
        // The Enter key wasn't echoed either.
        let _ = Self::prompt("\n");
        line
    }

    fn notice(&mut self, message: &str) {
        let _ = Self::prompt(&format!("{message}\n"));
    }
}
