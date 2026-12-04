//! Reversible swap between the real Ubisoft Connect `upc.exe` and daisy-daemon.
//!
//! While daisy-daemon is installed the real launcher is kept, untouched, as `upc.real.exe`.

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

/// Every daisy-daemon build embeds this byte string; it is how a lite `upc.exe` is recognised.
pub const LITE_MARKER: &[u8] = b"UPC-LITE-MARKER-v1";
/// Recognition matches any marker version, so an older upcswap never mistakes a newer lite build for Ubisoft's.
const MARKER_PREFIX: &[u8] = b"UPC-LITE-MARKER-";

const UPC: &str = "upc.exe";
const REAL: &str = "upc.real.exe";
const TMP: &str = "upc.exe.tmp";
/// Where a stale real-launcher backup is set aside; it is never deleted.
const REAL_OLD: &str = "upc.real.old.exe";

#[derive(Debug, PartialEq, Eq)]
pub enum State {
    Real,
    Lite,
    Missing,
    Inconsistent(String),
}

#[derive(Debug)]
pub enum SwapError {
    LauncherRunning,
    NotLiteBinary,
    NothingToRestore,
    Io(io::Error),
}

impl fmt::Display for SwapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SwapError::LauncherRunning => write!(f, "Ubisoft Connect (upc.exe) is running; close it first"),
            SwapError::NotLiteBinary => write!(f, "that file is not a daisy-daemon build"),
            SwapError::NothingToRestore => write!(f, "the real launcher is already in place"),
            SwapError::Io(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                write!(f, "permission denied; run as administrator ({e})")
            }
            SwapError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SwapError {}

impl From<io::Error> for SwapError {
    fn from(e: io::Error) -> Self {
        SwapError::Io(e)
    }
}

fn has_marker(path: &Path) -> io::Result<bool> {
    Ok(fs::read(path)?.windows(MARKER_PREFIX.len()).any(|w| w == MARKER_PREFIX))
}

/// Report what is installed. A `upc.exe` that can't be read is reported as `Inconsistent`.
pub fn status(dir: &Path) -> State {
    inspect(dir).unwrap_or_else(|e| State::Inconsistent(format!("cannot read upc.exe: {e}")))
}

/// Like `status`, but a read failure is an error, so callers never act on a guess.
fn inspect(dir: &Path) -> io::Result<State> {
    let upc = dir.join(UPC);
    if !upc.exists() {
        return Ok(State::Missing);
    }
    Ok(match (has_marker(&upc)?, dir.join(REAL).exists()) {
        (true, true) => State::Lite,
        (false, false) => State::Real,
        (true, false) => State::Inconsistent(
            "daisy-daemon is installed but the real launcher backup (upc.real.exe) is missing".into(),
        ),
        (false, true) => State::Inconsistent(
            "upc.exe is a real launcher but an old upc.real.exe also exists (did Ubisoft update over daisy-daemon?)".into(),
        ),
    })
}

/// Move a stale real-launcher backup aside (replacing any older one) instead of deleting it.
fn set_aside_stale_backup(dir: &Path) -> io::Result<()> {
    fs::rename(dir.join(REAL), dir.join(REAL_OLD))
}

/// Copy `lite_exe` to a temp file, then swap it in, so a failed copy never leaves `upc.exe` missing.
fn place_lite(dir: &Path, lite_exe: &Path) -> io::Result<()> {
    let tmp = dir.join(TMP);
    fs::copy(lite_exe, &tmp)?;
    let upc = dir.join(UPC);
    if upc.exists() {
        fs::remove_file(&upc)?;
    }
    fs::rename(&tmp, &upc)
}

fn install_over_real(dir: &Path, lite_exe: &Path) -> Result<(), SwapError> {
    let upc = dir.join(UPC);
    let real = dir.join(REAL);
    fs::rename(&upc, &real)?;
    let tmp = dir.join(TMP);
    if let Err(e) = fs::copy(lite_exe, &tmp).and_then(|_| fs::rename(&tmp, &upc)) {
        let _ = fs::remove_file(&tmp);
        fs::rename(&real, &upc)?;
        return Err(e.into());
    }
    Ok(())
}

pub fn install(dir: &Path, lite_exe: &Path, upc_running: bool) -> Result<(), SwapError> {
    if upc_running {
        return Err(SwapError::LauncherRunning);
    }
    if !has_marker(lite_exe)? {
        return Err(SwapError::NotLiteBinary);
    }
    match inspect(dir)? {
        State::Missing => {
            Err(io::Error::new(io::ErrorKind::NotFound, "no upc.exe in launcher directory").into())
        }
        State::Real => install_over_real(dir, lite_exe),
        // Already lite: just refresh our copy; the real backup is never touched.
        State::Lite => Ok(place_lite(dir, lite_exe)?),
        // Newer real upc.exe (Ubisoft update) plus a stale backup: set the stale one aside, then install.
        State::Inconsistent(_) if dir.join(REAL).exists() => {
            set_aside_stale_backup(dir)?;
            install_over_real(dir, lite_exe)
        }
        State::Inconsistent(_) => Ok(place_lite(dir, lite_exe)?),
    }
}

pub fn restore(dir: &Path, upc_running: bool) -> Result<(), SwapError> {
    if upc_running {
        return Err(SwapError::LauncherRunning);
    }
    let upc = dir.join(UPC);
    let real = dir.join(REAL);
    match inspect(dir)? {
        State::Real => Err(SwapError::NothingToRestore),
        State::Missing if real.exists() => Ok(fs::rename(&real, &upc)?),
        State::Missing => Err(SwapError::NothingToRestore),
        State::Lite => {
            fs::remove_file(&upc)?;
            Ok(fs::rename(&real, &upc)?)
        }
        // Ubisoft put a newer real upc.exe in place: keep it, set the stale backup aside.
        State::Inconsistent(_) if real.exists() => Ok(set_aside_stale_backup(dir)?),
        State::Inconsistent(msg) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{msg}; reinstall Ubisoft Connect to repair"),
        )
        .into()),
    }
}

/// Whether any process with this image name (case-insensitive) is running.
/// Uses a Toolhelp snapshot, which lists names without opening any process.
pub fn process_running(image_name: &str) -> io::Result<bool> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            if String::from_utf16_lossy(&entry.szExeFile[..len]).eq_ignore_ascii_case(image_name) {
                found = true;
                break;
            }
            ok = Process32NextW(snap, &mut entry);
        }
        CloseHandle(snap);
        Ok(found)
    }
}
