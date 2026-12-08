//! The registry entries an install owns (HKLM, 32-bit view, as upc.exe writes them; see `docs/protocol.md`), behind
//! [`LauncherRegistry`] so tests never touch the real registry. Writing HKLM needs elevation: a refusal is a warning.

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
    fn edit<T>(&self, map: &Mutex<BTreeMap<u32, T>>, f: impl FnOnce(&mut BTreeMap<u32, T>)) -> io::Result<()> {
        if self.deny_writes {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        f(&mut map.lock().unwrap_or_else(|e| e.into_inner()));
        Ok(())
    }
}

impl LauncherRegistry for MemoryRegistry {
    fn write_install(&self, product_id: u32, record: &InstallRecord) -> io::Result<()> {
        self.edit(&self.installs, |m| {
            m.insert(product_id, record.clone());
        })
    }
    fn remove_install(&self, product_id: u32) -> io::Result<()> {
        self.edit(&self.installs, |m| {
            m.remove(&product_id);
        })
    }
    fn write_uninstall(&self, product_id: u32, entry: &UninstallEntry) -> io::Result<()> {
        self.edit(&self.uninstalls, |m| {
            m.insert(product_id, entry.clone());
        })
    }
    fn remove_uninstall(&self, product_id: u32) -> io::Result<()> {
        self.edit(&self.uninstalls, |m| {
            m.remove(&product_id);
        })
    }
}

/// `HKEY_LOCAL_MACHINE`, 32-bit view (`KEY_WOW64_32KEY`), like upc.exe.
#[cfg(windows)]
#[derive(Default, Clone, Copy)]
pub struct WindowsLauncherRegistry;

#[cfg(windows)]
pub(crate) mod win {
    use std::io;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
        HKEY, HKEY_LOCAL_MACHINE, KEY_CREATE_SUB_KEY, KEY_SET_VALUE, KEY_WOW64_32KEY, REG_DWORD,
        REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY,
    };

    pub(crate) fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// `rc` as a result; `ok_missing` also accepts `ERROR_FILE_NOT_FOUND`.
    fn check(rc: WIN32_ERROR, ok_missing: bool) -> io::Result<()> {
        match rc {
            ERROR_SUCCESS => Ok(()),
            ERROR_FILE_NOT_FOUND if ok_missing => Ok(()),
            _ => Err(io::Error::from_raw_os_error(rc as i32)),
        }
    }

    /// Whether this process could write values under `subkey` (32-bit view), without writing or creating anything:
    /// opens it (or, while it doesn't exist, the nearest existing parent) with write access.
    pub fn check_writable(subkey: &str) -> io::Result<()> {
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
                _ => return check(rc, false),
            }
        }
    }

    /// The string value `name` of `root\subkey` (`flags` added to `RRF_RT_REG_SZ`); `None` if the key or value
    /// doesn't exist.
    pub(crate) fn get_str(root: HKEY, subkey: &str, name: &str, flags: u32) -> io::Result<Option<String>> {
        let (key, value) = (wide(subkey), wide(name));
        let mut buf: Vec<u16> = vec![0; 520];
        loop {
            let mut bytes = (buf.len() * 2) as u32;
            // SAFETY: `buf` holds `bytes` bytes; RRF_RT_REG_SZ makes the result NUL-terminated.
            let rc = unsafe {
                RegGetValueW(
                    root,
                    key.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_REG_SZ | flags,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            match rc {
                ERROR_MORE_DATA => buf.resize((bytes as usize).div_ceil(2) + 1, 0),
                ERROR_FILE_NOT_FOUND => return Ok(None),
                ERROR_SUCCESS => {
                    let s = &buf[..(bytes as usize / 2).min(buf.len())];
                    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
                    return Ok(Some(String::from_utf16_lossy(&s[..end])));
                }
                _ => return Err(io::Error::from_raw_os_error(rc as i32)),
            }
        }
    }

    /// `subkey`'s string value `name` (HKLM, 32-bit view).
    pub fn read_str(subkey: &str, name: &str) -> io::Result<Option<String>> {
        get_str(HKEY_LOCAL_MACHINE, subkey, name, RRF_SUBKEY_WOW6432KEY)
    }

    pub struct Key(pub(crate) HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the handle came from RegCreateKeyExW/RegOpenKeyExW and is closed once.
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
        check(rc, false).map(|_| Key(hkey))
    }

    impl Key {
        pub fn set_str(&self, name: &str, value: &str) -> io::Result<()> {
            let (n, v) = (wide(name), wide(value));
            // SAFETY: `v` is NUL-terminated UTF-16; the size includes the terminator, in bytes.
            check(unsafe { RegSetValueExW(self.0, n.as_ptr(), 0, REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) }, false)
        }

        pub fn set_dword(&self, name: &str, value: u32) -> io::Result<()> {
            let n = wide(name);
            // SAFETY: 4 bytes of DWORD data.
            check(unsafe { RegSetValueExW(self.0, n.as_ptr(), 0, REG_DWORD, value.to_le_bytes().as_ptr(), 4) }, false)
        }

        /// Delete the value `name`; a missing one is fine.
        pub fn delete_value(&self, name: &str) -> io::Result<()> {
            let n = wide(name);
            // SAFETY: valid NUL-terminated value name on an open key.
            check(unsafe { RegDeleteValueW(self.0, n.as_ptr()) }, true)
        }
    }

    /// Delete `subkey` (which must have no subkeys); a missing key is fine.
    pub fn delete(subkey: &str) -> io::Result<()> {
        let path = wide(subkey);
        // SAFETY: valid NUL-terminated subkey.
        check(unsafe { RegDeleteKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), KEY_WOW64_32KEY, 0) }, true)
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
