//! The registry entries an install owns, behind [`LauncherRegistry`] so tests never touch the real registry.
//!
//! As the real (32-bit) upc.exe writes them, under `HKEY_LOCAL_MACHINE` in the 32-bit view (`WOW6432Node`):
//! - `SOFTWARE\Ubisoft\Launcher\Installs\<id>` {`InstallDir` = `C:/…/games/UNO/` (forward slashes, trailing slash),
//!   `Language` = `en-US`}: how the launcher (and `daisy-daemon games`) find the install;
//! - `SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Uplay Install <id>` {`DisplayName`, `DisplayIcon`,
//!   `InstallLocation` (same form as `InstallDir`), `UninstallString` (`"…\upc.exe" uplay://uninstall/<id>`),
//!   `NoModify` = 1, `NoRepair` = 1, `Publisher` = `Ubisoft`, `HelpLink`, `URLInfoAbout`, `DisplayVersion` = ``}: the
//!   "Apps" entry (as read from UNO's, December 2026). daisy points `UninstallString` at `daisy-daemon uninstall <id>`.
//!
//! Writing `HKEY_LOCAL_MACHINE` needs an elevated process; a refusal is reported as a warning, never fatal.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const INSTALLS_SUBKEY: &str = r"SOFTWARE\Ubisoft\Launcher\Installs";
pub const UNINSTALL_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallRecord {
    pub install_dir: PathBuf,
    pub language: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallEntry {
    pub display_name: String,
    pub install_location: PathBuf,
    pub uninstall_string: String,
    pub display_icon: Option<String>,
    pub display_version: String,
}

/// `InstallDir` as the launcher writes it: forward slashes and a trailing slash.
pub fn launcher_install_dir(dir: &Path) -> String {
    let s = dir.display().to_string().replace('\\', "/");
    if s.ends_with('/') {
        s
    } else {
        format!("{s}/")
    }
}

pub trait LauncherRegistry: Send + Sync {
    fn write_install(&self, product_id: u32, record: &InstallRecord) -> io::Result<()>;
    fn remove_install(&self, product_id: u32) -> io::Result<()>;
    fn write_uninstall(&self, product_id: u32, entry: &UninstallEntry) -> io::Result<()>;
    fn remove_uninstall(&self, product_id: u32) -> io::Result<()>;
}

/// In memory (tests, and dry runs).
#[derive(Default)]
pub struct MemoryRegistry {
    pub installs: Mutex<BTreeMap<u32, InstallRecord>>,
    pub uninstalls: Mutex<BTreeMap<u32, UninstallEntry>>,
    /// Make every write fail (as an unelevated process's would).
    pub deny_writes: bool,
}

impl MemoryRegistry {
    fn check(&self) -> io::Result<()> {
        if self.deny_writes {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Ok(())
    }
}

impl LauncherRegistry for MemoryRegistry {
    fn write_install(&self, product_id: u32, record: &InstallRecord) -> io::Result<()> {
        self.check()?;
        self.installs.lock().unwrap_or_else(|e| e.into_inner()).insert(product_id, record.clone());
        Ok(())
    }
    fn remove_install(&self, product_id: u32) -> io::Result<()> {
        self.check()?;
        self.installs.lock().unwrap_or_else(|e| e.into_inner()).remove(&product_id);
        Ok(())
    }
    fn write_uninstall(&self, product_id: u32, entry: &UninstallEntry) -> io::Result<()> {
        self.check()?;
        self.uninstalls.lock().unwrap_or_else(|e| e.into_inner()).insert(product_id, entry.clone());
        Ok(())
    }
    fn remove_uninstall(&self, product_id: u32) -> io::Result<()> {
        self.check()?;
        self.uninstalls.lock().unwrap_or_else(|e| e.into_inner()).remove(&product_id);
        Ok(())
    }
}

/// `HKEY_LOCAL_MACHINE`, 32-bit view (`KEY_WOW64_32KEY`), like upc.exe.
#[cfg(windows)]
#[derive(Default, Clone, Copy)]
pub struct WindowsLauncherRegistry;

#[cfg(windows)]
pub(crate) mod win {
    use std::io;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyExW, RegDeleteValueW, RegGetValueW, RegSetValueExW, HKEY,
        HKEY_LOCAL_MACHINE, KEY_SET_VALUE, KEY_WOW64_32KEY, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
        RRF_SUBKEY_WOW6432KEY,
    };

    /// Whether this process could write values under `subkey` (32-bit view), without writing or creating anything:
    /// opens it (or, while it doesn't exist, the nearest existing parent, where it would be created) with write access.
    /// `PermissionDenied` for an unelevated process.
    pub fn check_writable(subkey: &str) -> io::Result<()> {
        use windows_sys::Win32::System::Registry::{RegOpenKeyExW, KEY_CREATE_SUB_KEY};
        let mut path = subkey.to_owned();
        loop {
            let p = wide(&path);
            let mut hkey: HKEY = std::ptr::null_mut();
            // SAFETY: valid NUL-terminated subkey and out-pointer.
            let rc = unsafe {
                RegOpenKeyExW(HKEY_LOCAL_MACHINE, p.as_ptr(), 0, KEY_SET_VALUE | KEY_CREATE_SUB_KEY | KEY_WOW64_32KEY, &mut hkey)
            };
            if rc == ERROR_SUCCESS {
                drop(Key(hkey));
                return Ok(());
            }
            match path.rsplit_once('\\') {
                Some((parent, _)) if rc == ERROR_FILE_NOT_FOUND => path = parent.to_owned(),
                _ => return Err(io::Error::from_raw_os_error(rc as i32)),
            }
        }
    }

    /// `subkey`'s string value `name` (32-bit view); `None` if the key or the value doesn't exist.
    pub fn read_str(subkey: &str, name: &str) -> io::Result<Option<String>> {
        let key = wide(subkey);
        let value = wide(name);
        let mut buf: Vec<u16> = vec![0; 520];
        loop {
            let mut bytes = (buf.len() * 2) as u32;
            // SAFETY: `buf` holds `bytes` bytes; RRF_RT_REG_SZ makes the result NUL-terminated.
            let rc = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    key.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_REG_SZ | RRF_SUBKEY_WOW6432KEY,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            if rc == ERROR_MORE_DATA {
                buf.resize((bytes as usize).div_ceil(2) + 1, 0);
                continue;
            }
            if rc == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if rc != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
            let s = &buf[..(bytes as usize / 2).min(buf.len())];
            let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
            return Ok(Some(String::from_utf16_lossy(&s[..end])));
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    pub struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the handle came from RegCreateKeyExW and is closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }

    pub fn create(subkey: &str) -> io::Result<Key> {
        let path = wide(subkey);
        let mut hkey: HKEY = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated subkey; optional parameters null; out-pointer valid.
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                path.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_WOW64_32KEY,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        Ok(Key(hkey))
    }

    impl Key {
        pub fn set_str(&self, name: &str, value: &str) -> io::Result<()> {
            let n = wide(name);
            let v = wide(value);
            // SAFETY: `v` is NUL-terminated UTF-16; the size includes the terminator, in bytes.
            let rc = unsafe { RegSetValueExW(self.0, n.as_ptr(), 0, REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) };
            if rc != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
            Ok(())
        }

        pub fn set_dword(&self, name: &str, value: u32) -> io::Result<()> {
            let n = wide(name);
            let bytes = value.to_le_bytes();
            // SAFETY: 4 bytes of DWORD data.
            let rc = unsafe { RegSetValueExW(self.0, n.as_ptr(), 0, REG_DWORD, bytes.as_ptr(), 4) };
            if rc != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
            Ok(())
        }

        /// Delete the value `name`; a missing one is fine.
        pub fn delete_value(&self, name: &str) -> io::Result<()> {
            let n = wide(name);
            // SAFETY: valid NUL-terminated value name on an open key.
            let rc = unsafe { RegDeleteValueW(self.0, n.as_ptr()) };
            if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
            Ok(())
        }
    }

    /// Delete `subkey` (which must have no subkeys); a missing key is fine.
    pub fn delete(subkey: &str) -> io::Result<()> {
        let path = wide(subkey);
        // SAFETY: valid NUL-terminated subkey.
        let rc = unsafe { RegDeleteKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), KEY_WOW64_32KEY, 0) };
        if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        Ok(())
    }
}

#[cfg(windows)]
impl LauncherRegistry for WindowsLauncherRegistry {
    fn write_install(&self, product_id: u32, record: &InstallRecord) -> io::Result<()> {
        let key = win::create(&format!(r"{INSTALLS_SUBKEY}\{product_id}"))?;
        key.set_str("InstallDir", &launcher_install_dir(&record.install_dir))?;
        key.set_str("Language", &record.language)
    }

    fn remove_install(&self, product_id: u32) -> io::Result<()> {
        win::delete(&format!(r"{INSTALLS_SUBKEY}\{product_id}"))
    }

    fn write_uninstall(&self, product_id: u32, e: &UninstallEntry) -> io::Result<()> {
        let key = win::create(&format!(r"{UNINSTALL_SUBKEY}\Uplay Install {product_id}"))?;
        key.set_str("DisplayName", &e.display_name)?;
        if let Some(icon) = &e.display_icon {
            key.set_str("DisplayIcon", icon)?;
        }
        key.set_str("InstallLocation", &launcher_install_dir(&e.install_location))?;
        key.set_str("UninstallString", &e.uninstall_string)?;
        key.set_str("Publisher", "Ubisoft")?;
        key.set_str("HelpLink", "http://www.ubisoft.com/")?;
        key.set_str("URLInfoAbout", "http://www.ubisoft.com/")?;
        key.set_str("DisplayVersion", &e.display_version)?;
        key.set_dword("NoModify", 1)?;
        key.set_dword("NoRepair", 1)
    }

    fn remove_uninstall(&self, product_id: u32) -> io::Result<()> {
        win::delete(&format!(r"{UNINSTALL_SUBKEY}\Uplay Install {product_id}"))
    }
}
