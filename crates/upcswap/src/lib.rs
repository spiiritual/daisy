//! Reversible swap between the real Ubisoft Connect `upc.exe` and upc-lite.
//!
//! While upc-lite is installed the real launcher is kept, untouched, as `upc.real.exe`.

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

/// Every upc-lite build embeds this byte string; it is how a lite `upc.exe` is recognised.
pub const LITE_MARKER: &[u8] = b"UPC-LITE-MARKER-v1";

const UPC: &str = "upc.exe";
const REAL: &str = "upc.real.exe";
const TMP: &str = "upc.exe.tmp";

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
            SwapError::NotLiteBinary => write!(f, "that file is not an upc-lite build"),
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

fn has_marker(path: &Path) -> bool {
    fs::read(path)
        .map(|b| b.windows(LITE_MARKER.len()).any(|w| w == LITE_MARKER))
        .unwrap_or(false)
}

pub fn status(dir: &Path) -> State {
    let upc = dir.join(UPC);
    if !upc.exists() {
        return State::Missing;
    }
    match (has_marker(&upc), dir.join(REAL).exists()) {
        (true, true) => State::Lite,
        (false, false) => State::Real,
        (true, false) => State::Inconsistent(
            "upc-lite is installed but the real launcher backup (upc.real.exe) is missing".into(),
        ),
        (false, true) => State::Inconsistent(
            "upc.exe is a real launcher but an old upc.real.exe also exists (did Ubisoft update over upc-lite?)".into(),
        ),
    }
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
    if !has_marker(lite_exe) {
        return Err(SwapError::NotLiteBinary);
    }
    match status(dir) {
        State::Missing => {
            Err(io::Error::new(io::ErrorKind::NotFound, "no upc.exe in launcher directory").into())
        }
        State::Real => install_over_real(dir, lite_exe),
        // Already lite: just refresh our copy; the real backup is never touched.
        State::Lite => Ok(place_lite(dir, lite_exe)?),
        // Newer real upc.exe (Ubisoft update) plus a stale backup: drop the stale one, then install.
        State::Inconsistent(_) if dir.join(REAL).exists() => {
            fs::remove_file(dir.join(REAL))?;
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
    match status(dir) {
        State::Real => Err(SwapError::NothingToRestore),
        State::Missing if real.exists() => Ok(fs::rename(&real, &upc)?),
        State::Missing => Err(SwapError::NothingToRestore),
        State::Lite => {
            fs::remove_file(&upc)?;
            Ok(fs::rename(&real, &upc)?)
        }
        // Ubisoft put a newer real upc.exe in place: keep it, drop the stale backup.
        State::Inconsistent(_) if real.exists() => Ok(fs::remove_file(&real)?),
        State::Inconsistent(msg) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{msg}; reinstall Ubisoft Connect to repair"),
        )
        .into()),
    }
}
