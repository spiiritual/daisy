//! Zero-Connect mode (`daisy-daemon setup`): a minimal Ubisoft runtime folder, by default
//! `%ProgramFiles%\Daisy\runtime\` (admin-only; see [`machine_root`]), that holds `upc.exe` (= daisy-daemon) and only
//! the genuine, signed Ubisoft runtime files games load ([`RUNTIME_FILES`]). It never holds UplayWebCore, libcef/Chromium, the services or the installer.
//! The launcher's `InstallDir` is then switched to that folder, so games load the UPC API from it and start our
//! `upc.exe`.
//!
//! Where the files come from ([`Source`]):
//! - `local`: copied (read-only) from an existing Ubisoft Connect install;
//! - `cdn`: fetched from Ubisoft's own public CDN, straight out of the official `UbisoftConnectInstaller.exe`
//!   ([`INSTALLER_URL`]), file by file with HTTP range requests (about 9 MB of compressed data instead of the
//!   263 MB installer). Daisy never ships or mirrors Ubisoft binaries itself. That installer is a non-solid NSIS
//!   archive (see [`nsis`] and `docs/protocol.md`).
//!
//! Every file is checked before it goes into place:
//! - executables and DLLs need a valid Authenticode signature from their expected signer ([`SignatureCheck`]);
//! - a local copy must match its source's size and SHA1;
//! - a CDN file must inflate to exactly its stream's end.
//!
//! What was staged (sizes and SHA1s) goes into [`RUNTIME_MANIFEST`]; `setup --status` re-hashes the files against it.
//!
//! The registry switch can be undone completely. Before `InstallDir` is first changed, its original value (or the
//! fact that there was none) goes into `%ProgramFiles%\Daisy\runtime-backup.json`, which later runs never overwrite.
//! `setup --restore` puts the original value back and only then deletes the backup.
//!
//! `upc_r2_loader64.dll` (which games ship) reads only `HKEY_LOCAL_MACHINE\SOFTWARE\Ubisoft\Launcher\InstallDir` in
//! the 32-bit view (`KEY_READ | KEY_WOW64_32KEY`, i.e. `WOW6432Node`). There is no per-user (HKCU) fallback, so
//! switching it needs an elevated process ([`RuntimeError::NeedsElevation`]). `setup` checks that first, before
//! downloading or writing anything. It also refuses a `--dir` that is (or is inside) the Ubisoft Connect folder or that
//! holds somebody else's `upc.exe` ([`RuntimeError::WouldClobber`]).
//!
//! The registry, the HTTP fetcher and the signature check are traits, so tests never touch the real registry, the
//! network or the real Ubisoft Connect install.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::install::is_link;
use crate::launcher_registry::launcher_install_dir;

/// The official Ubisoft Connect installer on Ubisoft's public CDN (the source for `--source cdn`).
pub const INSTALLER_URL: &str = "https://static3.cdn.ubi.com/orbit/launcher_installer/UbisoftConnectInstaller.exe";
/// The launcher key games read (`HKLM`, 32-bit view), for messages.
pub const LAUNCHER_KEY_DISPLAY: &str = r"HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher";
/// The key as opened with `KEY_WOW64_32KEY`.
pub const LAUNCHER_SUBKEY: &str = r"SOFTWARE\Ubisoft\Launcher";
pub const INSTALL_DIR_VALUE: &str = "InstallDir";
/// Daisy's machine-wide folder under `%ProgramFiles%` (see [`machine_root`]).
pub const MACHINE_DIR_NAME: &str = "Daisy";
/// The runtime folder, under [`machine_root`].
pub const RUNTIME_DIR_NAME: &str = "runtime";
/// The backup of the original `InstallDir`, under [`machine_root`] next to the runtime.
pub const BACKUP_FILE: &str = "runtime-backup.json";

/// Where the runtime and its backup live: `%ProgramFiles%\Daisy` (64-bit Program Files, `ProgramW6432`, even from a
/// 32-bit build). `HKLM\…\InstallDir` is machine-wide and elevated games (anti-cheat included) load DLLs from it, so
/// the folder must not be writable without elevation: Program Files' inherited ACL (Administrators/SYSTEM/
/// TrustedInstaller write, Users read + execute) gives exactly that, with no ACL code of ours. Keeping the backup there
/// too means an unelevated program can't plant the value `--restore` writes back, and `--status`/`--restore` find it
/// from any token (elevated or not, any admin account). `DAISY_RUNTIME_ROOT` overrides it (development).
/// `var` reads an environment variable.
pub fn machine_root(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    var("DAISY_RUNTIME_ROOT")
        .map(PathBuf::from)
        .or_else(|| var("ProgramW6432").or_else(|| var("ProgramFiles")).map(|p| PathBuf::from(p).join(MACHINE_DIR_NAME)))
}
/// What `setup` staged, inside the runtime folder.
pub const RUNTIME_MANIFEST: &str = "daisy-runtime.json";
pub const UPC_EXE: &str = "upc.exe";

pub const UBISOFT_SIGNER: &str = "UBISOFT ENTERTAINMENT INC.";
pub const VALVE_SIGNER: &str = "Valve Corp.";

/// Largest runtime file accepted (the biggest, `uplay_r164.dll`, is 2.3 MB).
pub const MAX_RUNTIME_FILE: u64 = 64 * 1024 * 1024;
/// Largest NSIS header accepted (the installer's is 1.5 MB inflated).
pub const MAX_NSIS_HEADER: u64 = 32 * 1024 * 1024;

/// One file of the minimal runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeFile {
    pub name: &'static str,
    /// The Authenticode signer it must carry; `None` for data files (`version.txt`).
    pub signer: Option<&'static str>,
    /// Why it is needed (for `--status` and the docs).
    pub role: &'static str,
}

const fn ubi(name: &'static str, role: &'static str) -> RuntimeFile {
    RuntimeFile { name, signer: Some(UBISOFT_SIGNER), role }
}

/// The minimal runtime, from the loaders and the PE import tables (December 2026, launcher 13423). The `uplay_*`,
/// `ubiorbitapi_*` and `uplay_aux_*` DLLs import only system DLLs (`KERNEL32`, `USER32`, `ADVAPI32`, `SHELL32`).
/// `UbisoftGameLauncher*.exe` also import `discord-rpc.*.dll` and `steam_api*.dll`, so they are here too. There is no
/// MSVC runtime or OpenSSL among the imports (everything is statically linked). Left out on purpose: `upc.exe` (ours
/// replaces it), `UplayWebCore.exe`, `libcef.dll` and the rest of Chromium, `UplayService.exe`,
/// `UpcElevationService.exe`, `UplayCrashReporter.exe`, `overlay*.dll` (Ubisoft's in-game overlay; Daisy has its own),
/// the GL/Vulkan DLLs and the installer/uninstaller.
pub const RUNTIME_FILES: &[RuntimeFile] = &[
    ubi("uplay_r264.dll", "UPC API r2, 64-bit (upc_r2_loader64.dll loads <InstallDir>\\uplay_r264.dll)"),
    ubi("uplay_r2.dll", "UPC API r2, 32-bit (upc_r2_loader.dll)"),
    ubi("uplay_r164.dll", "Uplay API r1, 64-bit (uplay_r1_loader64.dll)"),
    ubi("uplay_r1.dll", "Uplay API r1, 32-bit (uplay_r1_loader.dll)"),
    ubi("uplay_aux_r164.dll", "Denuvo activation helper, 64-bit (uplay_aux_ipc_pipe_)"),
    ubi("uplay_aux_r1.dll", "Denuvo activation helper, 32-bit"),
    ubi("ubiorbitapi_r264.dll", "Orbit API (cloud saves) for older titles, 64-bit"),
    ubi("ubiorbitapi_r2.dll", "Orbit API (cloud saves) for older titles, 32-bit"),
    ubi("UbisoftGameLauncher.exe", "game starter upc.exe hands games to (game_start pipe)"),
    ubi("UbisoftGameLauncher64.exe", "64-bit game starter"),
    ubi("discord-rpc.x86.dll", "imported by UbisoftGameLauncher.exe"),
    ubi("discord-rpc.x64.dll", "imported by UbisoftGameLauncher64.exe"),
    RuntimeFile { name: "steam_api.dll", signer: Some(VALVE_SIGNER), role: "imported by UbisoftGameLauncher.exe" },
    RuntimeFile { name: "steam_api64.dll", signer: Some(VALVE_SIGNER), role: "imported by UbisoftGameLauncher64.exe" },
    RuntimeFile { name: "version.txt", signer: None, role: "launcher build number (e.g. 13423)" },
];

// ---------------------------------------------------------------------------------------------------------------
// Errors

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    /// Writing `HKLM` (or the admin-only runtime folder) was refused: run from an elevated terminal. `action` says
    /// what, e.g. `writing HKLM\…\InstallDir`.
    NeedsElevation { action: String },
    /// `--dir` names the Ubisoft Connect folder (or one inside it), or a folder holding some other `upc.exe`.
    WouldClobber(String),
    Io { path: PathBuf, error: String },
    Registry(String),
    Network(String),
    Http { status: u16 },
    /// The installer isn't laid out as expected (format change, or not NSIS).
    Installer(String),
    Integrity { file: String, problem: String },
    Signature { file: String, problem: String },
    /// `--source local`, but there is no usable Ubisoft Connect install.
    NoLocalLauncher(String),
    /// `--restore` with no backup.
    NoBackup(PathBuf),
    /// `InstallDir` was changed by something else since `setup`: not restoring over it.
    Changed { current: String, runtime: String, backup: PathBuf },
    BadBackup { path: PathBuf, error: String },
    UnsafePath(String),
    /// daisy-daemon can't find its own executable to copy as `upc.exe`.
    NoDaemonExe(String),
}

impl RuntimeError {
    /// A stable kind for `--json`.
    pub fn kind(&self) -> &'static str {
        match self {
            RuntimeError::NeedsElevation { .. } => "needs_elevation",
            RuntimeError::WouldClobber(_) => "would_clobber",
            RuntimeError::Io { .. } => "disk",
            RuntimeError::Registry(_) => "registry",
            RuntimeError::Network(_) | RuntimeError::Http { .. } => "network",
            RuntimeError::Installer(_) => "installer_format",
            RuntimeError::Integrity { .. } => "integrity",
            RuntimeError::Signature { .. } => "signature",
            RuntimeError::NoLocalLauncher(_) => "no_local_launcher",
            RuntimeError::NoBackup(_) => "no_backup",
            RuntimeError::Changed { .. } => "changed_elsewhere",
            RuntimeError::BadBackup { .. } => "bad_backup",
            RuntimeError::UnsafePath(_) => "unsafe_path",
            RuntimeError::NoDaemonExe(_) => "no_daemon_exe",
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuntimeError::NeedsElevation { action } => write!(
                f,
                "{action} needs administrator rights (games' upc_r2_loader64.dll reads only HKEY_LOCAL_MACHINE, with \
                 no per-user fallback, and the runtime lives in an admin-only folder so no unelevated program can swap \
                 the DLLs that elevated games load). Open a terminal with \"Run as administrator\" and run the same \
                 command again"
            ),
            RuntimeError::WouldClobber(e) => write!(f, "refusing to set up the runtime there: {e}"),
            RuntimeError::Io { path, error } => write!(f, "{}: {error}", path.display()),
            RuntimeError::Registry(e) => write!(f, "registry: {e}"),
            RuntimeError::Network(e) => write!(f, "download failed: {e}"),
            RuntimeError::Http { status } => write!(f, "Ubisoft's CDN answered HTTP {status}"),
            RuntimeError::Installer(e) => write!(f, "unexpected Ubisoft Connect installer layout: {e}"),
            RuntimeError::Integrity { file, problem } => write!(f, "{file}: integrity check failed: {problem}"),
            RuntimeError::Signature { file, problem } => write!(f, "{file}: {problem}"),
            RuntimeError::NoLocalLauncher(e) => write!(f, "no usable Ubisoft Connect install: {e} (try --source cdn)"),
            RuntimeError::NoBackup(p) => {
                write!(f, "nothing to restore: there is no backup at {} (setup never changed InstallDir)", p.display())
            }
            RuntimeError::Changed { current, runtime, backup } => write!(
                f,
                "InstallDir is now {current:?}, neither the runtime folder ({runtime:?}) nor the original value: \
                 something else changed it since setup, so it is left alone. If {current:?} is right, delete {}",
                backup.display()
            ),
            RuntimeError::BadBackup { path, error } => write!(f, "cannot read the backup {}: {error}", path.display()),
            RuntimeError::UnsafePath(e) => write!(f, "refusing: {e}"),
            RuntimeError::NoDaemonExe(e) => write!(f, "cannot locate daisy-daemon's own executable: {e}"),
        }
    }
}

impl std::error::Error for RuntimeError {}

fn io_err(path: &Path, e: io::Error) -> RuntimeError {
    RuntimeError::Io { path: path.to_path_buf(), error: e.to_string() }
}

fn registry_err(action: &'static str, e: io::Error) -> RuntimeError {
    if e.kind() == io::ErrorKind::PermissionDenied {
        RuntimeError::NeedsElevation { action: format!("{action} {LAUNCHER_KEY_DISPLAY}\\{INSTALL_DIR_VALUE}") }
    } else {
        RuntimeError::Registry(format!("{action} {LAUNCHER_KEY_DISPLAY}\\{INSTALL_DIR_VALUE}: {e}"))
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Traits: registry, HTTP, signatures

/// `HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher\InstallDir`.
pub trait LauncherKey: Send + Sync {
    /// `None`: no such value (or key).
    fn read_install_dir(&self) -> io::Result<Option<String>>;
    fn write_install_dir(&self, value: &str) -> io::Result<()>;
    /// Remove the value (restoring "there was none"); a missing value is fine.
    fn delete_install_dir(&self) -> io::Result<()>;
    /// Whether this process may write the value (without writing anything): `PermissionDenied` when it isn't
    /// elevated. `setup` asks before downloading anything.
    fn check_write_access(&self) -> io::Result<()>;
}

/// In memory, for tests.
#[derive(Default)]
pub struct MemoryLauncherKey {
    pub value: Mutex<Option<String>>,
    /// Refuse writes, as `HKLM` does for an unelevated process.
    pub deny_writes: bool,
    /// How many writes/deletes went through.
    pub writes: Mutex<u32>,
}

impl MemoryLauncherKey {
    pub fn with(value: Option<&str>) -> Self {
        MemoryLauncherKey { value: Mutex::new(value.map(str::to_owned)), ..Default::default() }
    }

    pub fn get(&self) -> Option<String> {
        self.value.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn write_count(&self) -> u32 {
        *self.writes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, v: Option<String>) -> io::Result<()> {
        if self.deny_writes {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        *self.value.lock().unwrap_or_else(|e| e.into_inner()) = v;
        *self.writes.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        Ok(())
    }
}

impl LauncherKey for MemoryLauncherKey {
    fn read_install_dir(&self) -> io::Result<Option<String>> {
        Ok(self.get())
    }
    fn write_install_dir(&self, value: &str) -> io::Result<()> {
        self.set(Some(value.to_owned()))
    }
    fn delete_install_dir(&self) -> io::Result<()> {
        self.set(None)
    }
    fn check_write_access(&self) -> io::Result<()> {
        if self.deny_writes {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Ok(())
    }
}

/// The real key (32-bit view, as games' loaders read it).
#[cfg(windows)]
#[derive(Default, Clone, Copy)]
pub struct WindowsLauncherKey;

#[cfg(windows)]
impl LauncherKey for WindowsLauncherKey {
    fn read_install_dir(&self) -> io::Result<Option<String>> {
        crate::launcher_registry::win::read_str(LAUNCHER_SUBKEY, INSTALL_DIR_VALUE)
    }
    fn write_install_dir(&self, value: &str) -> io::Result<()> {
        crate::launcher_registry::win::create(LAUNCHER_SUBKEY)?.set_str(INSTALL_DIR_VALUE, value)
    }
    fn delete_install_dir(&self) -> io::Result<()> {
        crate::launcher_registry::win::create(LAUNCHER_SUBKEY)?.delete_value(INSTALL_DIR_VALUE)
    }
    fn check_write_access(&self) -> io::Result<()> {
        crate::launcher_registry::win::check_writable(LAUNCHER_SUBKEY)
    }
}

/// `len` bytes of `url` from `offset` (an HTTP range request). Fewer only when the file ends sooner (as HTTP clips a
/// range at the end of the file); callers that need an exact length check it.
#[async_trait::async_trait]
pub trait RangeFetcher: Send + Sync {
    async fn fetch(&self, url: &str, offset: u64, len: u64) -> Result<Vec<u8>, RuntimeError>;
}

/// HTTPS range requests. A server that ignores `Range` (answers 200) is refused rather than read to the end. HTTPS
/// only, redirects included: a redirect to `http://` fails instead of downgrading.
pub struct HttpRangeFetcher {
    /// No fallback to a default client if building fails: that one would allow plain HTTP.
    http: Result<reqwest::Client, String>,
}

impl HttpRangeFetcher {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .https_only(true)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .user_agent(concat!("daisy-daemon/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("cannot set up HTTPS: {e}"));
        HttpRangeFetcher { http }
    }

    async fn fetch_once(&self, url: &str, offset: u64, len: u64) -> Result<Vec<u8>, RuntimeError> {
        let http = self.http.as_ref().map_err(|e| RuntimeError::Network(e.clone()))?;
        let net = |e: reqwest::Error| {
            // The URL is never part of the message.
            let kind = if e.is_timeout() {
                "timeout"
            } else if e.is_connect() {
                "connect"
            } else if e.is_redirect() || e.is_builder() {
                "refused redirect or non-HTTPS URL"
            } else {
                "request"
            };
            RuntimeError::Network(kind.into())
        };
        let mut rsp = http
            .get(url)
            .header(reqwest::header::RANGE, format!("bytes={offset}-{}", offset + len - 1))
            .send()
            .await
            .map_err(net)?;
        let status = rsp.status().as_u16();
        if status != 206 {
            return Err(RuntimeError::Http { status });
        }
        // `Content-Range: bytes <first>-<last>/<total>`: the range actually served.
        let served = rsp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("bytes "))
            .and_then(|v| v.split_once('/'))
            .and_then(|(r, total)| {
                let (a, b) = r.split_once('-')?;
                Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?, total.parse::<u64>().ok()))
            });
        let want = match served {
            Some((a, b, total)) if a == offset && b >= a && b - a < len && (b - a + 1 == len || total == Some(b + 1)) => b - a + 1,
            _ => return Err(RuntimeError::Network("the CDN served a different range than asked for".into())),
        };
        let mut out = Vec::with_capacity(want as usize);
        while let Some(chunk) = rsp.chunk().await.map_err(net)? {
            if (out.len() + chunk.len()) as u64 > want {
                return Err(RuntimeError::Network(format!("range answer longer than the {want} bytes announced")));
            }
            out.extend_from_slice(&chunk);
        }
        if out.len() as u64 != want {
            return Err(RuntimeError::Network(format!("range answer has {} of {want} bytes", out.len())));
        }
        Ok(out)
    }
}

impl Default for HttpRangeFetcher {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl RangeFetcher for HttpRangeFetcher {
    async fn fetch(&self, url: &str, offset: u64, len: u64) -> Result<Vec<u8>, RuntimeError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut last = None;
        for attempt in 0..3u64 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
            }
            match self.fetch_once(url, offset, len).await {
                Ok(b) => return Ok(b),
                // 4xx won't get better.
                Err(e @ RuntimeError::Http { status: 400..=499 }) => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| RuntimeError::Network("no attempt made".into())))
    }
}

/// Who signed a file (Authenticode), if the signature is valid.
pub trait SignatureCheck: Send + Sync {
    /// The leaf certificate's simple display name (e.g. `UBISOFT ENTERTAINMENT INC.`), or why there is none.
    fn signer(&self, path: &Path) -> Result<String, String>;
}

/// `WinVerifyTrust` (no UI, no network revocation fetches), then the signer's name.
#[cfg(windows)]
#[derive(Default, Clone, Copy)]
pub struct Authenticode;

#[cfg(windows)]
impl SignatureCheck for Authenticode {
    fn signer(&self, path: &Path) -> Result<String, String> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Security::Cryptography::{CertGetNameStringW, CERT_NAME_SIMPLE_DISPLAY_TYPE};
        use windows_sys::Win32::Security::WinTrust::{
            WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2,
            WINTRUST_DATA, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOKE_NONE,
            WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
        };

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut file = WINTRUST_FILE_INFO {
            cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: wide.as_ptr(),
            hFile: std::ptr::null_mut(),
            pgKnownSubject: std::ptr::null_mut(),
        };
        // SAFETY: WINTRUST_DATA is plain data; all-zero is a valid starting point (every pointer null).
        let mut data: WINTRUST_DATA = unsafe { std::mem::zeroed() };
        data.cbStruct = std::mem::size_of::<WINTRUST_DATA>() as u32;
        data.dwUIChoice = WTD_UI_NONE;
        data.fdwRevocationChecks = WTD_REVOKE_NONE;
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.Anonymous.pFile = &mut file;
        data.dwStateAction = WTD_STATEACTION_VERIFY;
        data.dwProvFlags = WTD_CACHE_ONLY_URL_RETRIEVAL;
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let pdata: *mut WINTRUST_DATA = &mut data;
        // SAFETY: `data` and `file` (and the path they point at) outlive both calls; the state is closed below.
        let rc = unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, pdata.cast()) };
        let result = if rc != 0 {
            Err(format!("no valid Authenticode signature (WinVerifyTrust 0x{:08x})", rc as u32))
        } else {
            // SAFETY: the state data is live until WTD_STATEACTION_CLOSE; every pointer is checked before use.
            unsafe {
                let prov = WTHelperProvDataFromStateData((*pdata).hWVTStateData);
                let sgnr = if prov.is_null() { std::ptr::null_mut() } else { WTHelperGetProvSignerFromChain(prov, 0, 0, 0) };
                if sgnr.is_null() || (*sgnr).csCertChain == 0 || (*sgnr).pasCertChain.is_null() {
                    Err("signature has no signer certificate".to_string())
                } else {
                    let cert = (*(*sgnr).pasCertChain).pCert;
                    let n = CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, std::ptr::null(), std::ptr::null_mut(), 0);
                    let mut buf = vec![0u16; n.max(1) as usize];
                    let n = CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, std::ptr::null(), buf.as_mut_ptr(), buf.len() as u32);
                    Ok(String::from_utf16_lossy(&buf[..(n as usize).saturating_sub(1)]))
                }
            }
        };
        // SAFETY: `pdata` still points at `data` (only ever accessed through it since); this closes the state opened
        // above.
        unsafe {
            (*pdata).dwStateAction = WTD_STATEACTION_CLOSE;
            WinVerifyTrust(std::ptr::null_mut(), &mut action, pdata.cast())
        };
        result
    }
}

// ---------------------------------------------------------------------------------------------------------------
// NSIS

/// Just enough NSIS 3 to find files in the official installer: Unicode strings, a zlib-compressed (raw deflate),
/// non-solid archive. See `docs/protocol.md`.
pub mod nsis {
    /// The `firstheader` signature after the 4-byte flags.
    pub const SIGNATURE: &[u8; 16] = b"\xEF\xBE\xAD\xDENullsoftInst";
    /// `EW_EXTRACTFILE`: `[overwrite flags, name, data offset, filetime lo, filetime hi, allow-ignore]`.
    pub const EW_EXTRACTFILE: i32 = 20;
    /// `EW_CREATEDIR`: `[path, 1 = SetOutPath]`.
    pub const EW_CREATEDIR: i32 = 11;
    /// NSIS variables `SetOutPath` uses for the install root: `$INSTDIR` (21), `$OUTDIR` (22), `$_OUTDIR` (31).
    pub const ROOT_VARS: [u16; 3] = [21, 22, 31];

    /// `firstheader`: where it is and what it says.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FirstHeader {
        pub offset: u64,
        pub flags: u32,
        /// Inflated header size.
        pub header_len: u32,
        /// Bytes from `offset` to the end of the data (excluding a trailing CRC).
        pub total_len: u32,
    }

    /// Where `firstheader` is in `buf` (it is 512-byte aligned).
    pub fn find_first_header(buf: &[u8]) -> Option<FirstHeader> {
        (0..buf.len().saturating_sub(28)).step_by(512).find_map(|o| {
            if &buf[o + 4..o + 20] != SIGNATURE {
                return None;
            }
            let u = |i: usize| u32::from_le_bytes(buf[o + i..o + i + 4].try_into().unwrap_or_default());
            Some(FirstHeader { offset: o as u64, flags: u(0), header_len: u(20), total_len: u(24) })
        })
    }

    /// A block length word: (compressed, size).
    pub fn block_len(word: u32) -> (bool, u32) {
        (word & 0x8000_0000 != 0, word & 0x7FFF_FFFF)
    }

    /// A file entry found in the installation root.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Entry {
        pub name: String,
        /// Offset from the start of the data block.
        pub offset: u32,
    }

    /// One Unicode NSIS string: literal text, and `$(<var>)` for a variable (other codes become `<?>`).
    pub fn string(hdr: &[u8], strings_off: usize, index: i32) -> Option<String> {
        if index < 0 {
            return None;
        }
        let mut i = strings_off.checked_add(index as usize * 2)?;
        let mut out = String::new();
        loop {
            let c = u16::from_le_bytes(hdr.get(i..i + 2)?.try_into().ok()?);
            i += 2;
            match c {
                0 => return Some(out),
                1..=4 => {
                    let a = u16::from_le_bytes(hdr.get(i..i + 2)?.try_into().ok()?);
                    i += 2;
                    if c == 3 {
                        let var = (a & 0x7F) | (((a >> 8) & 0x7F) << 7);
                        out.push_str(&format!("$({var})"));
                    } else {
                        out.push_str("<?>");
                    }
                }
                _ => out.push(char::from_u32(c as u32).unwrap_or('\u{FFFD}')),
            }
            if out.len() > 4096 {
                return None;
            }
        }
    }

    fn is_root(path: &str) -> bool {
        ROOT_VARS.iter().any(|v| path == format!("$({v})"))
    }

    /// The files extracted straight into the installation root (`SetOutPath $INSTDIR`), in entry order.
    pub fn root_files(hdr: &[u8]) -> Result<Vec<Entry>, String> {
        let u = |i: usize| -> Result<u32, String> {
            hdr.get(i..i + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap_or_default())).ok_or("header too short".to_string())
        };
        // flags, then 8 blocks of (offset, count): pages, sections, entries, strings, langtables, ctlcolors, bgfont, data.
        let (entries_off, entries_num, strings_off) = (u(4 + 16)? as usize, u(4 + 16 + 4)? as usize, u(4 + 24)? as usize);
        if entries_off.checked_add(entries_num.checked_mul(28).ok_or("too many entries")?).is_none_or(|end| end > hdr.len())
            || strings_off >= hdr.len()
        {
            return Err("entry or string table out of range".into());
        }
        let mut out = Vec::new();
        let mut at_root = false;
        for k in 0..entries_num {
            let e = entries_off + 28 * k;
            let p = |j: usize| -> Result<i32, String> { Ok(u(e + 4 * j)? as i32) };
            match p(0)? {
                EW_CREATEDIR if p(2)? != 0 => at_root = string(hdr, strings_off, p(1)?).is_some_and(|s| is_root(&s)),
                EW_EXTRACTFILE if at_root => {
                    if let Some(name) = string(hdr, strings_off, p(2)?) {
                        if !name.contains(['\\', '/', '$', '<']) && p(3)? >= 0 {
                            out.push(Entry { name, offset: p(3)? as u32 });
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }
}

/// Raw deflate `input` to exactly its end: the stream must finish, use all of `input`, and inflate to at most `limit`.
pub fn inflate_exact(input: &[u8], limit: u64) -> Result<Vec<u8>, String> {
    use flate2::{Decompress, FlushDecompress, Status};
    let mut d = Decompress::new(false);
    let mut out: Vec<u8> = Vec::with_capacity((input.len() * 2).min(limit as usize).max(1024));
    loop {
        if out.len() == out.capacity() {
            if out.len() as u64 >= limit {
                return Err(format!("inflates to more than {limit} bytes"));
            }
            let more = out.capacity().max(64 * 1024).min(limit as usize - out.len());
            out.reserve_exact(more);
        }
        let (in_before, out_before) = (d.total_in(), out.len());
        let status =
            d.decompress_vec(&input[d.total_in() as usize..], &mut out, FlushDecompress::None).map_err(|e| e.to_string())?;
        match status {
            Status::StreamEnd => break,
            _ if d.total_in() == in_before && out.len() == out_before && out.len() < out.capacity() => {
                return Err("compressed stream is truncated".into());
            }
            _ => {}
        }
    }
    if d.total_in() as usize != input.len() {
        return Err(format!("{} bytes after the end of the compressed stream", input.len() - d.total_in() as usize));
    }
    Ok(out)
}

/// The official installer's directory, from its first megabyte or so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerIndex {
    /// File offset of the data block.
    pub data_start: u64,
    pub total_len: u64,
    pub files: Vec<nsis::Entry>,
}

/// How much of the installer is read first to find `firstheader` (the official one has it at 243 712).
pub const INSTALLER_PROBE: u64 = 1024 * 1024;

/// Read the installer's header (range requests) and list the files it puts in the installation root.
pub async fn read_installer_index(fetcher: &dyn RangeFetcher, url: &str) -> Result<InstallerIndex, RuntimeError> {
    let head = fetcher.fetch(url, 0, INSTALLER_PROBE).await?;
    let fh = nsis::find_first_header(&head).ok_or_else(|| RuntimeError::Installer("no NSIS header in the first MiB".into()))?;
    if fh.flags & 1 != 0 {
        return Err(RuntimeError::Installer("installer is an uninstaller".into()));
    }
    let word_at = fh.offset + 28;
    let word = fetch_u32(&head, fetcher, url, word_at).await?;
    let (compressed, size) = nsis::block_len(word);
    if size as u64 > MAX_NSIS_HEADER {
        return Err(RuntimeError::Installer(format!("header block of {size} bytes")));
    }
    let start = word_at + 4;
    let raw = if start + size as u64 <= head.len() as u64 {
        head[start as usize..(start + size as u64) as usize].to_vec()
    } else {
        fetcher.fetch(url, start, size as u64).await?
    };
    if raw.len() != size as usize {
        return Err(RuntimeError::Installer(format!("header block cut short ({} of {size} bytes)", raw.len())));
    }
    let hdr = if compressed {
        inflate_exact(&raw, MAX_NSIS_HEADER).map_err(|e| {
            RuntimeError::Installer(format!("header is not raw deflate (solid or LZMA/bzip2 installers aren't supported): {e}"))
        })?
    } else {
        raw
    };
    if hdr.len() != fh.header_len as usize {
        return Err(RuntimeError::Installer(format!("header is {} bytes, firstheader says {}", hdr.len(), fh.header_len)));
    }
    let files = nsis::root_files(&hdr).map_err(RuntimeError::Installer)?;
    Ok(InstallerIndex { data_start: start + size as u64, total_len: fh.offset + fh.total_len as u64, files })
}

async fn fetch_u32(head: &[u8], fetcher: &dyn RangeFetcher, url: &str, at: u64) -> Result<u32, RuntimeError> {
    let bytes = match head.get(at as usize..at as usize + 4) {
        Some(b) => b.to_vec(),
        None => fetcher.fetch(url, at, 4).await?,
    };
    Ok(u32::from_le_bytes(bytes.try_into().map_err(|_| RuntimeError::Installer("short read".into()))?))
}

/// One file's bytes out of the installer (two range requests: its length word, then its block).
pub async fn fetch_installer_file(
    fetcher: &dyn RangeFetcher,
    url: &str,
    index: &InstallerIndex,
    name: &str,
) -> Result<Vec<u8>, RuntimeError> {
    let mut found = index.files.iter().filter(|e| e.name.eq_ignore_ascii_case(name));
    let entry = found.next().ok_or_else(|| RuntimeError::Installer(format!("{name} is not in the installer")))?;
    if found.any(|e| e.offset != entry.offset) {
        return Err(RuntimeError::Installer(format!("{name} is in the installer more than once, with different data")));
    }
    let at = index.data_start + entry.offset as u64;
    let word = fetch_u32(&[], fetcher, url, at).await?;
    let (compressed, size) = nsis::block_len(word);
    if size as u64 > MAX_RUNTIME_FILE || at + 4 + size as u64 > index.total_len {
        return Err(RuntimeError::Installer(format!("{name}: block of {size} bytes at {at} is out of range")));
    }
    let raw = fetcher.fetch(url, at + 4, size as u64).await?;
    if raw.len() != size as usize {
        return Err(RuntimeError::Integrity { file: name.into(), problem: format!("{} of {size} bytes", raw.len()) });
    }
    if !compressed {
        return Ok(raw);
    }
    inflate_exact(&raw, MAX_RUNTIME_FILE).map_err(|problem| RuntimeError::Integrity { file: name.into(), problem })
}

// ---------------------------------------------------------------------------------------------------------------
// Backup, manifest, status

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backup {
    pub format: u32,
    /// `HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher`.
    pub key: String,
    pub value: String,
    /// The value before Daisy changed it; `None`: there was none (restore deletes it).
    pub original: Option<String>,
    /// What setup wrote.
    pub runtime_install_dir: String,
    pub created_unix: u64,
}

impl Backup {
    pub fn load(path: &Path) -> Result<Option<Backup>, RuntimeError> {
        match fs::read(path) {
            Ok(b) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(|e| RuntimeError::BadBackup { path: path.to_path_buf(), error: e.to_string() }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err(path, e)),
        }
    }

    /// Write `self` to `path` unless a backup is already there (`Ok(false)`): an existing backup is never replaced.
    pub fn create(&self, path: &Path) -> Result<bool, RuntimeError> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
        }
        let mut f = match fs::OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(io_err(path, e)),
        };
        let json = serde_json::to_vec_pretty(self).map_err(|e| RuntimeError::BadBackup { path: path.into(), error: e.to_string() })?;
        let r = f.write_all(&json).and_then(|_| f.sync_all());
        if let Err(e) = r {
            drop(f);
            let _ = fs::remove_file(path); // A half-written backup would be worse than none.
            return Err(io_err(path, e));
        }
        Ok(true)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedFile {
    pub name: String,
    pub size: u64,
    pub sha1: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signer: Option<String>,
}

/// [`RUNTIME_MANIFEST`]: what `setup` put in the runtime folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeManifest {
    pub format: u32,
    /// `local` or `cdn`.
    pub source: String,
    /// Where from: the Ubisoft Connect folder, or [`INSTALLER_URL`].
    pub origin: String,
    /// `version.txt`.
    pub version: String,
    pub files: Vec<StagedFile>,
    pub created_unix: u64,
}

impl RuntimeManifest {
    pub fn load(dir: &Path) -> Option<RuntimeManifest> {
        serde_json::from_slice(&fs::read(dir.join(RUNTIME_MANIFEST)).ok()?).ok()
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sha1_hex(data: &[u8]) -> String {
    hex(&sha1_smol::Sha1::from(data).digest().bytes())
}

fn file_sha1(path: &Path) -> io::Result<(u64, String)> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut h = sha1_smol::Sha1::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut n = 0u64;
    loop {
        let r = f.read(&mut buf)?;
        if r == 0 {
            break;
        }
        h.update(&buf[..r]);
        n += r as u64;
    }
    Ok((n, hex(&h.digest().bytes())))
}

/// Same directory? (Case-insensitive, `/` = `\`, trailing separators ignored.)
pub fn same_dir(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    norm(a) == norm(b)
}

/// What `--status` reports about one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileStatus {
    pub name: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub runtime_dir: PathBuf,
    /// Every file present and matching the manifest, and `upc.exe` there.
    pub runtime_ready: bool,
    pub source: Option<String>,
    pub version: Option<String>,
    pub files: Vec<FileStatus>,
    pub registry_key: String,
    /// `InstallDir` now (`None`: no value).
    pub install_dir: Option<String>,
    /// Games load the runtime: `InstallDir` points at it.
    pub active: bool,
    pub backup_path: PathBuf,
    pub backup_present: bool,
    /// The value `--restore` would put back (`None` inside a present backup: delete the value).
    pub backup_original: Option<String>,
}

/// Check every file against the manifest (size and SHA1), plus `upc.exe`'s presence.
pub fn check_runtime(dir: &Path) -> (Option<RuntimeManifest>, Vec<FileStatus>) {
    let manifest = RuntimeManifest::load(dir);
    let mut out = Vec::new();
    for rf in RUNTIME_FILES {
        let path = dir.join(rf.name);
        let want = manifest.as_ref().and_then(|m| m.files.iter().find(|f| f.name.eq_ignore_ascii_case(rf.name)));
        let problem = match (file_sha1(&path), want) {
            (Err(e), _) if e.kind() == io::ErrorKind::NotFound => Some("missing".to_string()),
            (Err(e), _) => Some(e.to_string()),
            (Ok(_), None) => Some("not in daisy-runtime.json".to_string()),
            (Ok((size, _)), Some(w)) if size != w.size => Some(format!("size {size}, expected {}", w.size)),
            (Ok((_, sha1)), Some(w)) if sha1 != w.sha1 => Some("SHA1 differs from daisy-runtime.json".to_string()),
            (Ok(_), Some(_)) => None,
        };
        out.push(FileStatus { name: rf.name.into(), ok: problem.is_none(), problem });
    }
    let upc = dir.join(UPC_EXE);
    out.push(FileStatus {
        name: UPC_EXE.into(),
        ok: upc.is_file(),
        problem: (!upc.is_file()).then(|| "missing (daisy-daemon is copied here as upc.exe)".to_string()),
    });
    (manifest, out)
}

pub fn status(runtime_dir: &Path, backup_path: &Path, key: &dyn LauncherKey) -> Result<Status, RuntimeError> {
    let (manifest, files) = check_runtime(runtime_dir);
    let install_dir = key.read_install_dir().map_err(|e| registry_err("reading", e))?;
    let backup = Backup::load(backup_path)?;
    let runtime_value = launcher_install_dir(runtime_dir);
    Ok(Status {
        runtime_dir: runtime_dir.to_path_buf(),
        runtime_ready: manifest.is_some() && files.iter().all(|f| f.ok),
        source: manifest.as_ref().map(|m| m.source.clone()),
        version: manifest.as_ref().map(|m| m.version.clone()),
        files,
        registry_key: format!("{LAUNCHER_KEY_DISPLAY}\\{INSTALL_DIR_VALUE}"),
        active: install_dir.as_deref().is_some_and(|v| same_dir(v, &runtime_value)),
        install_dir,
        backup_path: backup_path.to_path_buf(),
        backup_present: backup.is_some(),
        backup_original: backup.and_then(|b| b.original),
    })
}

/// Whether `dir` is a Daisy runtime folder (it has [`RUNTIME_MANIFEST`]).
pub fn is_runtime_dir(dir: &Path) -> bool {
    dir.join(RUNTIME_MANIFEST).is_file()
}

/// The Ubisoft Connect folder: what `InstallDir` named before Daisy switched it (from the backup), else `InstallDir`
/// now unless that is a Daisy runtime. For finding existing saves, and the files `--source local` copies.
pub fn original_launcher_dir(current: Option<&str>, backup: Option<&Backup>) -> Option<PathBuf> {
    if let Some(b) = backup {
        return b.original.as_deref().and_then(crate::games::normalize_install_dir);
    }
    current.and_then(crate::games::normalize_install_dir).filter(|d| !is_runtime_dir(d))
}

/// Where launcher mode (`upc.exe` launched by a game) keeps `savegames/`:
/// - `launcher_dir_env` (`DAISY_LAUNCHER_DIR`) if set;
/// - running from a runtime folder (`exe_dir` has [`RUNTIME_MANIFEST`]): the original Ubisoft Connect folder if it
///   has a `savegames` folder (existing progress carries on), else Daisy's per-user data directory
///   (`%LOCALAPPDATA%\daisy`), so the admin-only runtime folder is never written by games and `run` and launcher mode
///   agree;
/// - otherwise (swapped in at the real `upc.exe` path by `upcswap`), next to the executable, like the real one.
pub fn launcher_mode_save_root(
    launcher_dir_env: Option<PathBuf>,
    exe_dir: Option<PathBuf>,
    original_launcher: Option<PathBuf>,
    data_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    if launcher_dir_env.is_some() {
        return launcher_dir_env;
    }
    if !exe_dir.as_deref().is_some_and(is_runtime_dir) {
        return exe_dir;
    }
    match original_launcher.filter(|d| d.join("savegames").is_dir()) {
        Some(d) => Some(d),
        None => data_dir.or(exe_dir),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Setup / restore

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    #[default]
    Auto,
    Cdn,
    Local,
}

impl std::str::FromStr for Source {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Source::Auto),
            "cdn" => Ok(Source::Cdn),
            "local" => Ok(Source::Local),
            other => Err(format!("unknown source {other:?} (auto, cdn or local)")),
        }
    }
}

pub struct SetupEnv<'a> {
    pub key: &'a dyn LauncherKey,
    pub fetcher: &'a dyn RangeFetcher,
    pub signatures: &'a dyn SignatureCheck,
    /// The executable copied as `upc.exe` (daisy-daemon itself).
    pub daemon_exe: PathBuf,
    pub installer_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetupReport {
    pub runtime_dir: PathBuf,
    /// The source used (`local` or `cdn`); `None` when the runtime was already complete and left as is.
    pub source: Option<Source>,
    pub origin: Option<String>,
    pub version: String,
    /// Files (re)written this run.
    pub staged: Vec<String>,
    pub upc_exe_updated: bool,
    pub backup_path: PathBuf,
    /// A new backup was written (`false`: one was there already and was kept as is, or none was needed).
    pub backup_created: bool,
    pub original_install_dir: Option<String>,
    pub install_dir: String,
    /// `InstallDir` was written this run (`false`: it already pointed at the runtime).
    pub registry_changed: bool,
    pub warnings: Vec<String>,
}

/// Refuse a runtime folder that is a symlink or junction (files written into it could land anywhere).
fn check_dir(dir: &Path) -> Result<(), RuntimeError> {
    match fs::symlink_metadata(dir) {
        Ok(m) if is_link(&m) => Err(RuntimeError::UnsafePath(format!("{} is a symlink or junction", dir.display()))),
        Ok(m) if !m.is_dir() => Err(RuntimeError::UnsafePath(format!("{} is not a folder", dir.display()))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_err(dir, e)),
    }
}

/// `child` is `parent` or inside it: by the paths as written (case-insensitive, `/` = `\`), and by the real paths
/// (through `..`, short names and links) of `parent` and of `child`'s nearest existing ancestor.
pub fn is_within(child: &Path, parent: &Path) -> bool {
    fn norm(p: &Path) -> String {
        let s = p.to_string_lossy().replace('/', "\\");
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
        s.trim_end_matches('\\').to_lowercase()
    }
    let inside = |c: &Path, p: &Path| {
        let (c, p) = (norm(c), norm(p));
        c == p || c.starts_with(&format!("{p}\\"))
    };
    if inside(child, parent) {
        return true;
    }
    let Ok(real_parent) = fs::canonicalize(parent) else { return false };
    let mut existing = child.to_path_buf();
    let mut tail = Vec::new();
    loop {
        if let Ok(mut real) = fs::canonicalize(&existing) {
            real.extend(tail.iter().rev());
            return inside(&real, &real_parent);
        }
        match (existing.file_name().map(|f| f.to_owned()), existing.parent().map(Path::to_path_buf)) {
            (Some(name), Some(up)) => {
                tail.push(name);
                existing = up;
            }
            _ => return false,
        }
    }
}

/// Refuse a folder that already holds a `upc.exe` that isn't ours: not a Daisy runtime (no [`RUNTIME_MANIFEST`]) and
/// not byte-for-byte this daisy-daemon. That would be Ubisoft Connect's (or another launcher's) `upc.exe`.
fn check_foreign_upc(dir: &Path, daemon_exe: &Path) -> Result<(), RuntimeError> {
    let upc = dir.join(UPC_EXE);
    if fs::symlink_metadata(&upc).is_err() || is_runtime_dir(dir) {
        return Ok(());
    }
    let (_, ours) = file_sha1(daemon_exe).map_err(|e| RuntimeError::NoDaemonExe(format!("{}: {e}", daemon_exe.display())))?;
    match file_sha1(&upc) {
        Ok((_, theirs)) if theirs == ours => Ok(()),
        _ => Err(RuntimeError::WouldClobber(format!(
            "{} already holds a upc.exe that isn't Daisy's (no {RUNTIME_MANIFEST}): is it Ubisoft Connect's? Pick an \
             empty folder",
            dir.display()
        ))),
    }
}

/// A warning when `dir` is inside one of `user_dirs` (`%USERPROFILE%`, `%LOCALAPPDATA%`, …): a non-admin could swap
/// DLLs there that elevated games then load.
pub fn user_writable_warning(dir: &Path, user_dirs: &[PathBuf]) -> Option<String> {
    user_dirs.iter().find(|u| is_within(dir, u)).map(|u| {
        format!(
            "{} is inside {}, which programs running without administrator rights can write: they could swap the DLLs \
             that elevated games load from it. Prefer the default ({}\\{RUNTIME_DIR_NAME} under Program Files)",
            dir.display(),
            u.display(),
            MACHINE_DIR_NAME
        )
    })
}

/// Write `data` to `dir\name` through `name.part`, after `verify` accepted the part file.
fn put_file(dir: &Path, name: &str, data: &[u8], verify: impl FnOnce(&Path) -> Result<(), RuntimeError>) -> Result<(), RuntimeError> {
    let part = dir.join(format!("{name}.part"));
    let fin = dir.join(name);
    for p in [&part, &fin] {
        if let Ok(m) = fs::symlink_metadata(p) {
            if is_link(&m) {
                return Err(RuntimeError::UnsafePath(format!("{} is a symlink or junction", p.display())));
            }
        }
    }
    fs::write(&part, data).map_err(|e| io_err(&part, e))?;
    if let Err(e) = verify(&part) {
        let _ = fs::remove_file(&part);
        return Err(e);
    }
    fs::rename(&part, &fin).map_err(|e| {
        let _ = fs::remove_file(&part);
        io_err(&fin, e)
    })
}

fn check_signer(sig: &dyn SignatureCheck, rf: &RuntimeFile, path: &Path) -> Result<Option<String>, RuntimeError> {
    let Some(want) = rf.signer else { return Ok(None) };
    match sig.signer(path) {
        Ok(got) if got == want => Ok(Some(got)),
        Ok(got) => Err(RuntimeError::Signature { file: rf.name.into(), problem: format!("signed by {got:?}, expected {want:?}") }),
        Err(problem) => Err(RuntimeError::Signature { file: rf.name.into(), problem }),
    }
}

fn parse_version(file: &str, data: &[u8]) -> Result<String, RuntimeError> {
    let v = String::from_utf8_lossy(data).trim().to_string();
    if v.is_empty() || v.len() > 32 || !v.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return Err(RuntimeError::Integrity { file: file.into(), problem: format!("unexpected version {v:?}") });
    }
    Ok(v)
}

/// Whether `dir` holds every runtime file (for `--source auto`).
pub fn has_runtime_files(dir: &Path) -> bool {
    RUNTIME_FILES.iter().all(|f| dir.join(f.name).is_file())
}

/// Copy the runtime files out of a Ubisoft Connect folder (read-only there): size + SHA1 against the source, then
/// the signature.
fn stage_local(src: &Path, dir: &Path, sig: &dyn SignatureCheck) -> Result<(Vec<StagedFile>, String), RuntimeError> {
    let mut staged = Vec::new();
    let mut version = String::new();
    for rf in RUNTIME_FILES {
        let from = src.join(rf.name);
        let meta = fs::symlink_metadata(&from).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => RuntimeError::NoLocalLauncher(format!("{} is missing", from.display())),
            _ => io_err(&from, e),
        })?;
        if is_link(&meta) || !meta.is_file() {
            return Err(RuntimeError::UnsafePath(format!("{} is not a regular file", from.display())));
        }
        if meta.len() > MAX_RUNTIME_FILE {
            return Err(RuntimeError::Integrity { file: rf.name.into(), problem: format!("{} bytes", meta.len()) });
        }
        let data = fs::read(&from).map_err(|e| io_err(&from, e))?;
        let (src_size, sha1) = (data.len() as u64, sha1_hex(&data));
        if src_size != meta.len() {
            return Err(RuntimeError::Integrity { file: rf.name.into(), problem: "source changed while copying".into() });
        }
        if rf.name.eq_ignore_ascii_case("version.txt") {
            version = parse_version(rf.name, &data)?;
        }
        let mut signer = None;
        put_file(dir, rf.name, &data, |part| {
            let (size, got) = file_sha1(part).map_err(|e| io_err(part, e))?;
            if size != src_size || got != sha1 {
                return Err(RuntimeError::Integrity { file: rf.name.into(), problem: "copy differs from the source".into() });
            }
            signer = check_signer(sig, rf, part)?;
            Ok(())
        })?;
        staged.push(StagedFile { name: rf.name.into(), size: src_size, sha1, signer });
    }
    Ok((staged, version))
}

/// Fetch the runtime files out of the official installer on Ubisoft's CDN.
async fn stage_cdn(env: &SetupEnv<'_>, dir: &Path) -> Result<(Vec<StagedFile>, String), RuntimeError> {
    let index = read_installer_index(env.fetcher, &env.installer_url).await?;
    tracing::info!(files = index.files.len(), "setup: read the Ubisoft Connect installer's file list");
    let mut staged = Vec::new();
    let mut version = String::new();
    for rf in RUNTIME_FILES {
        let data = fetch_installer_file(env.fetcher, &env.installer_url, &index, rf.name).await?;
        if rf.name.eq_ignore_ascii_case("version.txt") {
            version = parse_version(rf.name, &data)?;
        } else if !data.starts_with(b"MZ") {
            return Err(RuntimeError::Integrity { file: rf.name.into(), problem: "not a Windows executable".into() });
        }
        let sha1 = sha1_hex(&data);
        let mut signer = None;
        put_file(dir, rf.name, &data, |part| {
            signer = check_signer(env.signatures, rf, part)?;
            Ok(())
        })?;
        tracing::info!(file = rf.name, bytes = data.len(), "setup: staged from the CDN");
        staged.push(StagedFile { name: rf.name.into(), size: data.len() as u64, sha1, signer });
    }
    Ok((staged, version))
}

/// Copy daisy-daemon in as `upc.exe` unless it is already that file. `Ok(true)`: it was (re)written.
fn put_upc(daemon_exe: &Path, dir: &Path) -> Result<bool, RuntimeError> {
    let target = dir.join(UPC_EXE);
    let canon = |p: &Path| fs::canonicalize(p).ok();
    if canon(daemon_exe).is_some_and(|a| canon(&target).is_some_and(|b| a == b)) {
        return Ok(false); // Running from the runtime folder itself.
    }
    let (_, want) = file_sha1(daemon_exe).map_err(|e| RuntimeError::NoDaemonExe(format!("{}: {e}", daemon_exe.display())))?;
    if file_sha1(&target).is_ok_and(|(_, got)| got == want) {
        return Ok(false);
    }
    let data = fs::read(daemon_exe).map_err(|e| io_err(daemon_exe, e))?;
    put_file(dir, UPC_EXE, &data, |_| Ok(())).map_err(|e| match e {
        RuntimeError::Io { path, error } => RuntimeError::Io {
            path,
            error: format!("{error} (is a game or daisy-daemon running from the runtime folder? close it and retry)"),
        },
        other => other,
    })?;
    Ok(true)
}

/// `setup`: stage the runtime (unless it is already complete), back up `InstallDir` (once), point it at the runtime.
pub async fn setup(source: Source, runtime_dir: &Path, backup_path: &Path, env: &SetupEnv<'_>) -> Result<SetupReport, RuntimeError> {
    let mut warnings = Vec::new();
    check_dir(runtime_dir)?;
    let current = env.key.read_install_dir().map_err(|e| registry_err("reading", e))?;
    let backup = Backup::load(backup_path)?;
    let runtime_value = launcher_install_dir(runtime_dir);
    let original_dir = original_launcher_dir(current.as_deref(), backup.as_ref());

    // Never into Ubisoft Connect's own folder (or one inside it), never over somebody else's upc.exe.
    if let Some(ubi) = original_dir.as_deref().filter(|u| is_within(runtime_dir, u)) {
        return Err(RuntimeError::WouldClobber(format!(
            "{} is the Ubisoft Connect folder ({}) or inside it; leave --dir out or pick a folder of its own",
            runtime_dir.display(),
            ubi.display()
        )));
    }
    check_foreign_upc(runtime_dir, &env.daemon_exe)?;

    // Fail fast: no elevation, nothing downloaded or written.
    env.key.check_write_access().map_err(|e| registry_err("writing", e))?;
    fs::create_dir_all(runtime_dir).map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => RuntimeError::NeedsElevation { action: format!("creating {}", runtime_dir.display()) },
        _ => io_err(runtime_dir, e),
    })?;
    check_dir(runtime_dir)?;

    // Stage. An explicit --source always restages; `auto` keeps a runtime that is already complete.
    let (_, files) = check_runtime(runtime_dir);
    let existing = RuntimeManifest::load(runtime_dir);
    let complete = existing.is_some() && files.iter().filter(|f| f.name != UPC_EXE).all(|f| f.ok);
    let (used, origin, version, staged) = if source == Source::Auto && complete {
        let m = existing.expect("checked above");
        (None, Some(m.origin), m.version, Vec::new())
    } else {
        let local = original_dir.as_deref().filter(|d| has_runtime_files(d));
        let used = match (source, local) {
            (Source::Local, None) => {
                return Err(RuntimeError::NoLocalLauncher(match &original_dir {
                    Some(d) => format!("{} does not hold all the runtime files", d.display()),
                    None => format!("{LAUNCHER_KEY_DISPLAY}\\{INSTALL_DIR_VALUE} names no Ubisoft Connect folder"),
                }))
            }
            (Source::Local, Some(_)) | (Source::Auto, Some(_)) => Source::Local,
            _ => Source::Cdn,
        };
        let (files, version, origin) = match used {
            Source::Local => {
                let src = local.expect("local source checked");
                let (f, v) = stage_local(src, runtime_dir, env.signatures)?;
                (f, v, src.display().to_string())
            }
            _ => {
                let (f, v) = stage_cdn(env, runtime_dir).await?;
                (f, v, env.installer_url.clone())
            }
        };
        let names = files.iter().map(|f| f.name.clone()).collect();
        let manifest = RuntimeManifest {
            format: 1,
            source: if used == Source::Local { "local".into() } else { "cdn".into() },
            origin: origin.clone(),
            version: version.clone(),
            files,
            created_unix: now_unix(),
        };
        let json = serde_json::to_vec_pretty(&manifest).map_err(|e| RuntimeError::Registry(e.to_string()))?;
        put_file(runtime_dir, RUNTIME_MANIFEST, &json, |_| Ok(()))?;
        (Some(used), Some(origin), version, names)
    };
    let upc_exe_updated = put_upc(&env.daemon_exe, runtime_dir)?;

    // Back up, once. An existing backup is kept as is, even if InstallDir has changed since.
    let already = current.as_deref().is_some_and(|c| same_dir(c, &runtime_value));
    let mut backup_created = false;
    let original_install_dir = match &backup {
        Some(b) => {
            if !already && current != b.original {
                warnings.push(format!(
                    "InstallDir is {current:?} but the backup (kept, never overwritten) holds {:?}: --restore will put back the backup's value",
                    b.original
                ));
            }
            b.original.clone()
        }
        None if already => {
            warnings.push(format!(
                "InstallDir already points at the runtime and there is no backup at {}: --restore will have nothing to put back",
                backup_path.display()
            ));
            None
        }
        None => {
            let b = Backup {
                format: 1,
                key: LAUNCHER_KEY_DISPLAY.into(),
                value: INSTALL_DIR_VALUE.into(),
                original: current.clone(),
                runtime_install_dir: runtime_value.clone(),
                created_unix: now_unix(),
            };
            backup_created = b.create(backup_path)?;
            // Lost a race with another setup: use what is on disk.
            if backup_created { current.clone() } else { Backup::load(backup_path)?.and_then(|b| b.original) }
        }
    };

    if !already {
        env.key.write_install_dir(&runtime_value).map_err(|e| registry_err("writing", e))?;
        tracing::info!(runtime = %runtime_dir.display(), "setup: InstallDir now points at the Daisy runtime");
    }
    Ok(SetupReport {
        runtime_dir: runtime_dir.to_path_buf(),
        source: used,
        origin,
        version,
        staged,
        upc_exe_updated,
        backup_path: backup_path.to_path_buf(),
        backup_created,
        original_install_dir,
        install_dir: runtime_value,
        registry_changed: !already,
        warnings,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestoreReport {
    /// What `InstallDir` is now (`None`: the value was removed, as it was before setup).
    pub install_dir: Option<String>,
    pub registry_changed: bool,
    pub backup_removed: PathBuf,
}

/// `setup --restore`: put back the original `InstallDir`, then delete the backup. The runtime folder is left alone.
pub fn restore(backup_path: &Path, key: &dyn LauncherKey) -> Result<RestoreReport, RuntimeError> {
    let backup = Backup::load(backup_path)?.ok_or_else(|| RuntimeError::NoBackup(backup_path.to_path_buf()))?;
    let current = key.read_install_dir().map_err(|e| registry_err("reading", e))?;
    let is_original = match (&current, &backup.original) {
        (Some(c), Some(o)) => c == o || same_dir(c, o),
        (None, None) => true,
        _ => false,
    };
    let is_runtime = current.as_deref().is_some_and(|c| same_dir(c, &backup.runtime_install_dir));
    if !is_original && !is_runtime {
        return Err(RuntimeError::Changed {
            current: current.unwrap_or_default(),
            runtime: backup.runtime_install_dir,
            backup: backup_path.to_path_buf(),
        });
    }
    if !is_original {
        match &backup.original {
            Some(o) => key.write_install_dir(o),
            None => key.delete_install_dir(),
        }
        .map_err(|e| registry_err("restoring", e))?;
    }
    fs::remove_file(backup_path).map_err(|e| io_err(backup_path, e))?;
    tracing::info!("setup --restore: InstallDir restored");
    Ok(RestoreReport { install_dir: backup.original, registry_changed: !is_original, backup_removed: backup_path.to_path_buf() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_parses() {
        assert_eq!("auto".parse::<Source>(), Ok(Source::Auto));
        assert_eq!("cdn".parse::<Source>(), Ok(Source::Cdn));
        assert_eq!("local".parse::<Source>(), Ok(Source::Local));
        assert!("web".parse::<Source>().is_err());
    }

    #[test]
    fn machine_root_is_64_bit_program_files_unless_overridden() {
        use std::ffi::OsString;
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(v))
        };
        let both = env(&[("ProgramW6432", r"C:\Program Files"), ("ProgramFiles", r"C:\Program Files (x86)")]);
        assert_eq!(machine_root(both), Some(PathBuf::from(r"C:\Program Files\Daisy")));
        assert_eq!(machine_root(env(&[("ProgramFiles", r"D:\PF")])), Some(PathBuf::from(r"D:\PF\Daisy")));
        assert_eq!(
            machine_root(env(&[("DAISY_RUNTIME_ROOT", r"E:\dev"), ("ProgramW6432", r"C:\Program Files")])),
            Some(PathBuf::from(r"E:\dev"))
        );
        assert_eq!(machine_root(env(&[])), None);
    }

    #[test]
    fn is_within_by_name_and_by_real_path() {
        let ubi = Path::new(r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher");
        assert!(is_within(ubi, ubi));
        assert!(is_within(Path::new("c:/program files (x86)/ubisoft/ubisoft game launcher/"), ubi));
        assert!(is_within(Path::new(r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\runtime"), ubi));
        assert!(!is_within(Path::new(r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher2"), ubi));
        assert!(!is_within(Path::new(r"C:\Program Files\Daisy\runtime"), ubi));
        // `..` resolved through the real path.
        let t = tempfile::tempdir().unwrap();
        let uc = t.path().join("uc");
        fs::create_dir_all(uc.join("sub")).unwrap();
        assert!(is_within(&uc.join("sub").join("..").join("new"), &uc));
        assert!(!is_within(&t.path().join("other"), &uc));
    }

    #[test]
    fn user_writable_dirs_are_flagged() {
        let users = [PathBuf::from(r"C:\Users\someone")];
        assert!(user_writable_warning(Path::new(r"C:\Users\someone\AppData\Local\daisy\runtime"), &users).is_some());
        assert!(user_writable_warning(Path::new(r"C:\Program Files\Daisy\runtime"), &users).is_none());
    }

    #[test]
    fn same_dir_ignores_case_slashes_and_trailing_separator() {
        assert!(same_dir("C:/Users/a/AppData/Local/daisy/runtime/", r"c:\users\A\AppData\Local\daisy\runtime"));
        assert!(!same_dir("C:/x/runtime2/", r"C:\x\runtime"));
    }

    #[test]
    fn runtime_list_has_no_chromium_or_services() {
        for f in RUNTIME_FILES {
            let n = f.name.to_lowercase();
            for bad in ["webcore", "libcef", "chrome", "qt", "service", "upc.exe", "overlay", "crash", "install"] {
                assert!(!n.contains(bad), "{n} must not be in the runtime");
            }
        }
    }

    #[test]
    fn nsis_strings_decode_variables() {
        // "$INSTDIR" as NS_VAR_CODE (3) + encoded 21 (0x8095), then "\data".
        let mut hdr = vec![0u8; 2];
        for c in [3u16, 0x8095] {
            hdr.extend_from_slice(&c.to_le_bytes());
        }
        for c in "\\data".encode_utf16() {
            hdr.extend_from_slice(&c.to_le_bytes());
        }
        hdr.extend_from_slice(&[0, 0]);
        assert_eq!(nsis::string(&hdr, 0, 1).as_deref(), Some("$(21)\\data"));
        assert_eq!(nsis::string(&hdr, 0, 0).as_deref(), Some(""));
        assert_eq!(nsis::string(&hdr, 0, -1), None);
    }

    #[test]
    fn inflate_exact_rejects_truncation_and_trailing_bytes() {
        use flate2::{write::DeflateEncoder, Compression};
        let data: Vec<u8> = (0..100_000u32).flat_map(|i| (i % 251).to_le_bytes()).collect();
        let mut e = DeflateEncoder::new(Vec::new(), Compression::default());
        e.write_all(&data).unwrap();
        let z = e.finish().unwrap();
        assert_eq!(inflate_exact(&z, 1 << 30).unwrap(), data);
        assert!(inflate_exact(&z[..z.len() / 2], 1 << 30).is_err());
        let mut extra = z.clone();
        extra.push(0);
        assert!(inflate_exact(&extra, 1 << 30).is_err());
        assert!(inflate_exact(&z, 1000).is_err(), "bounded");
    }

    #[test]
    fn save_root_in_runtime_prefers_existing_ubisoft_saves_then_data_dir() {
        let t = tempfile::tempdir().unwrap();
        let runtime = t.path().join("daisy").join("runtime");
        let data = t.path().join("daisy");
        let ubi = t.path().join("Ubisoft Game Launcher");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join(RUNTIME_MANIFEST), "{}").unwrap();
        // Not in a runtime: next to the exe, as before.
        let other = t.path().join("elsewhere");
        assert_eq!(launcher_mode_save_root(None, Some(other.clone()), Some(ubi.clone()), Some(data.clone())), Some(other));
        // In the runtime, no Ubisoft saves: the data dir.
        assert_eq!(launcher_mode_save_root(None, Some(runtime.clone()), Some(ubi.clone()), Some(data.clone())), Some(data.clone()));
        // In the runtime, Ubisoft saves exist: keep using them.
        fs::create_dir_all(ubi.join("savegames")).unwrap();
        assert_eq!(launcher_mode_save_root(None, Some(runtime.clone()), Some(ubi.clone()), Some(data)), Some(ubi));
        // DAISY_LAUNCHER_DIR wins.
        let env = t.path().join("env");
        assert_eq!(launcher_mode_save_root(Some(env.clone()), Some(runtime.clone()), None, None), Some(env));
    }
}
