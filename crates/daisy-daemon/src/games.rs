//! Ubisoft games already installed on this machine.
//!
//! The launcher records each install under `HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher\Installs\<product id>`, with
//! an `InstallDir` value (forward slashes, trailing slash: `C:/Program Files (x86)/Ubisoft/Ubisoft Game
//! Launcher/games/UNO/`). Reading the registry sits behind [`InstallRegistry`] so the parsing and executable
//! resolution are tested without the host's registry.
//!
//! Which executable to start comes from the product's configuration (demux `ownership_service`), not from the install:
//! `uplay_install.manifest` is the download manifest (compressed chunk/file lists, no launch entry). Until the
//! configuration is fetched, [`resolve_executable`] picks the game's exe from the usual layouts, and `run --exe`
//! overrides it.

use std::io;
use std::path::{Path, PathBuf};

/// The registry key holding one subkey per installed product.
pub const INSTALLS_KEY: &str = r"SOFTWARE\WOW6432Node\Ubisoft\Launcher\Installs";

/// One subkey of [`INSTALLS_KEY`], as read: the subkey name and its `InstallDir` value, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallEntry {
    pub key: String,
    pub install_dir: Option<String>,
}

/// Where installs are listed: the Windows registry in production, a fixed list in tests.
pub trait InstallRegistry {
    fn installs(&self) -> io::Result<Vec<InstallEntry>>;
}

/// A fixed list of installs.
impl InstallRegistry for Vec<InstallEntry> {
    fn installs(&self) -> io::Result<Vec<InstallEntry>> {
        Ok(self.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledGame {
    pub product_id: u32,
    pub install_dir: PathBuf,
    /// What [`resolve_executable`] found; `None` if nothing looked like the game.
    pub executable: Option<PathBuf>,
}

impl InstalledGame {
    /// The install directory's own name (`UNO`): the best name we have without the product configuration.
    pub fn name(&self) -> String {
        self.install_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// `InstallDir` as a native path: backslashes, no trailing separator. `None` for an empty value.
pub fn normalize_install_dir(raw: &str) -> Option<PathBuf> {
    let s = raw.trim().replace('/', "\\");
    let s = s.trim_end_matches('\\');
    if s.is_empty() {
        return None;
    }
    // Keep a drive root's separator (`C:\`), which `C:` alone would not mean.
    let s = if s.ends_with(':') { format!("{s}\\") } else { s.to_owned() };
    Some(PathBuf::from(s))
}

/// `(product id, install dir)` for every usable entry, sorted by product id. Subkeys that aren't a product id, and
/// entries with no `InstallDir`, are skipped (and logged).
pub fn parse_installs(entries: &[InstallEntry]) -> Vec<(u32, PathBuf)> {
    let mut out: Vec<(u32, PathBuf)> = entries
        .iter()
        .filter_map(|e| {
            let Ok(id) = e.key.trim().parse::<u32>() else {
                tracing::debug!(key = %e.key, "Installs subkey is not a product id; skipped");
                return None;
            };
            match e.install_dir.as_deref().and_then(normalize_install_dir) {
                Some(dir) => Some((id, dir)),
                None => {
                    tracing::debug!(product_id = id, "install has no InstallDir; skipped");
                    None
                }
            }
        })
        .collect();
    out.sort_by_key(|(id, _)| *id);
    out.dedup_by_key(|(id, _)| *id);
    out
}

/// Directories (relative to the install dir) that hold a game's main executable, most specific first.
const EXE_DIRS: &[&str] = &["Executables\\Exe", "Executables", "", "bin", "bin\\x64", "Bin64", "x64"];

/// Executables that are never the game itself (substring match on the lower-cased file stem).
const NOT_THE_GAME: &[&str] = &[
    "crash", "uploader", "reporter", "bugsplat", "setup", "install", "uninst", "unins0", "redist", "vcredist",
    "dxsetup", "easyanticheat", "battleye", "_be", "ubisoftconnect", "uplay", "upc", "webcore", "updater", "patcher",
];

fn is_candidate(path: &Path) -> bool {
    let is_exe = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    is_exe && !stem.is_empty() && !NOT_THE_GAME.iter().any(|bad| stem.contains(bad))
}

/// Letters and digits only, lower case: `"Far Cry 5"` and `farcry5.exe` compare equal.
fn squash(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

/// The executable that starts the game in `install_dir`. Looks in [`EXE_DIRS`] in order; an exe named like the
/// install directory (`UNO\…\UNO.exe`) wins over the rest, otherwise the first candidate (by name) in the first
/// directory that has one. Helpers (crash reporters, installers, anti-cheat bootstrappers) never count.
pub fn resolve_executable(install_dir: &Path) -> Option<PathBuf> {
    let want = install_dir.file_name().map(|n| squash(&n.to_string_lossy())).unwrap_or_default();
    let mut first: Option<PathBuf> = None;
    for dir in EXE_DIRS {
        let dir = if dir.is_empty() { install_dir.to_path_buf() } else { install_dir.join(dir) };
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut exes: Vec<PathBuf> = rd
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .filter(|p| is_candidate(p))
            .collect();
        exes.sort();
        if !want.is_empty() {
            if let Some(hit) = exes.iter().find(|p| p.file_stem().is_some_and(|s| squash(&s.to_string_lossy()) == want)) {
                return Some(hit.clone());
            }
        }
        if first.is_none() {
            first = exes.into_iter().next();
        }
    }
    first
}

/// Every installed game `registry` lists, with its executable resolved.
pub fn discover(registry: &dyn InstallRegistry) -> io::Result<Vec<InstalledGame>> {
    Ok(parse_installs(&registry.installs()?)
        .into_iter()
        .map(|(product_id, install_dir)| {
            let executable = resolve_executable(&install_dir);
            InstalledGame { product_id, install_dir, executable }
        })
        .collect())
}

/// The installed game with `product_id`, if any.
pub fn find(registry: &dyn InstallRegistry, product_id: u32) -> io::Result<Option<InstalledGame>> {
    Ok(discover(registry)?.into_iter().find(|g| g.product_id == product_id))
}

/// The Ubisoft launcher's own key: its `InstallDir` is where `UbisoftGameLauncher.exe` lives.
pub const LAUNCHER_KEY: &str = r"SOFTWARE\WOW6432Node\Ubisoft\Launcher";

/// The Ubisoft launcher's install directory (`InstallDir` under [`LAUNCHER_KEY`]), if it is installed.
#[cfg(windows)]
pub fn ubisoft_launcher_dir() -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let key: Vec<u16> = LAUNCHER_KEY.encode_utf16().chain([0]).collect();
    let value: Vec<u16> = "InstallDir".encode_utf16().chain([0]).collect();
    let mut buf: Vec<u16> = vec![0; 520];
    loop {
        let mut bytes = (buf.len() * 2) as u32;
        // SAFETY: `buf` holds `bytes` bytes; RRF_RT_REG_SZ makes the result NUL-terminated.
        let rc = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if rc == ERROR_MORE_DATA {
            buf.resize((bytes as usize).div_ceil(2) + 1, 0);
            continue;
        }
        if rc != ERROR_SUCCESS {
            return None;
        }
        let s = &buf[..(bytes as usize / 2).min(buf.len())];
        let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
        return normalize_install_dir(&String::from_utf16_lossy(&s[..end]));
    }
}

/// [`INSTALLS_KEY`] under `HKEY_LOCAL_MACHINE`, read-only.
#[cfg(windows)]
#[derive(Default, Clone, Copy)]
pub struct WindowsInstallRegistry;

#[cfg(windows)]
impl InstallRegistry for WindowsInstallRegistry {
    fn installs(&self) -> io::Result<Vec<InstallEntry>> {
        use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ,
        };

        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain([0]).collect()
        }

        struct Key(HKEY);
        impl Drop for Key {
            fn drop(&mut self) {
                // SAFETY: the handle came from RegOpenKeyExW and is closed once.
                unsafe { RegCloseKey(self.0) };
            }
        }

        let path = wide(INSTALLS_KEY);
        let mut hkey: HKEY = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated subkey and out-pointer.
        let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(Vec::new()); // No Ubisoft launcher has ever installed anything here.
        }
        if rc != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        let key = Key(hkey);

        let mut out = Vec::new();
        for index in 0u32.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            // SAFETY: `name` holds `len` u16s; the optional out-parameters are null.
            let rc = unsafe {
                RegEnumKeyExW(
                    key.0,
                    index,
                    name.as_mut_ptr(),
                    &mut len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc == ERROR_NO_MORE_ITEMS {
                break;
            }
            if rc != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
            let sub = String::from_utf16_lossy(&name[..len as usize]);
            let sub_w = wide(&sub);
            let value = wide("InstallDir");
            let mut install_dir = None;
            let mut buf: Vec<u16> = vec![0; 520];
            loop {
                let mut bytes = (buf.len() * 2) as u32;
                // SAFETY: `buf` holds `bytes` bytes; RRF_RT_REG_SZ makes the result NUL-terminated.
                let rc = unsafe {
                    RegGetValueW(
                        key.0,
                        sub_w.as_ptr(),
                        value.as_ptr(),
                        RRF_RT_REG_SZ,
                        std::ptr::null_mut(),
                        buf.as_mut_ptr().cast(),
                        &mut bytes,
                    )
                };
                if rc == ERROR_MORE_DATA {
                    buf.resize((bytes as usize).div_ceil(2) + 1, 0);
                    continue;
                }
                if rc == ERROR_SUCCESS {
                    let chars = (bytes as usize / 2).min(buf.len());
                    let s = &buf[..chars];
                    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
                    install_dir = Some(String::from_utf16_lossy(&s[..end]));
                }
                break;
            }
            out.push(InstallEntry { key: sub, install_dir });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_launcher_install_dirs() {
        assert_eq!(
            normalize_install_dir("C:/Program Files (x86)/Ubisoft/Ubisoft Game Launcher/games/UNO/"),
            Some(PathBuf::from(r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\UNO"))
        );
        assert_eq!(normalize_install_dir(r"D:\Games\Siege\\"), Some(PathBuf::from(r"D:\Games\Siege")));
        assert_eq!(normalize_install_dir("E:/"), Some(PathBuf::from(r"E:\")));
        assert_eq!(normalize_install_dir("  "), None);
    }

    #[test]
    fn skips_helpers() {
        for bad in ["crashUploader.exe", "UbisoftConnectInstaller.exe", "DXSETUP.exe", "VC_redist.x64.exe", "RainbowSix_BE.exe", "unins000.exe", "UnityCrashHandler64.exe"] {
            assert!(!is_candidate(Path::new(bad)), "{bad}");
        }
        for good in ["UNO.exe", "RainbowSix.exe", "FarCry5.EXE"] {
            assert!(is_candidate(Path::new(good)), "{good}");
        }
        assert!(!is_candidate(Path::new("UNO.dll")));
    }
}
