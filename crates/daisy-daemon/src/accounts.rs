//! Stored Ubisoft accounts for direct (non-Steam) launches.
//!
//! Two halves, so nothing secret ever touches a plain file:
//!
//! - a non-secret index, `%LOCALAPPDATA%\daisy\accounts.json`: profile id, user id, username, display name and
//!   which account is the default — never an email, password or ticket;
//! - each account's `rememberMeTicket` in a [`SecretStore`]: Windows Credential Manager in production
//!   ([`CredentialManager`]), an in-memory map in tests ([`MemorySecretStore`]).

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::auth::DirectLogin;

/// Where secrets for an account live in the [`SecretStore`]: `daisy/ubisoft/remember-me/<profile id>`.
pub fn remember_me_key(profile_id: &str) -> String {
    format!("daisy/ubisoft/remember-me/{profile_id}")
}

/// Somewhere to keep secrets by name. Implementations must never log the values.
pub trait SecretStore: Send + Sync {
    fn get(&self, key: &str) -> io::Result<Option<String>>;
    fn set(&self, key: &str, secret: &str) -> io::Result<()>;
    /// Removing a key that isn't there is not an error.
    fn delete(&self, key: &str) -> io::Result<()>;
}

/// Secrets in memory only (tests, and anywhere nothing should persist).
#[derive(Default)]
pub struct MemorySecretStore {
    map: Mutex<HashMap<String, String>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// The keys currently held (for tests).
    pub fn keys(&self) -> Vec<String> {
        let mut k: Vec<String> = self.map.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect();
        k.sort();
        k
    }
}

impl SecretStore for MemorySecretStore {
    fn get(&self, key: &str) -> io::Result<Option<String>> {
        Ok(self.map.lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned())
    }
    fn set(&self, key: &str, secret: &str) -> io::Result<()> {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).insert(key.to_owned(), secret.to_owned());
        Ok(())
    }
    fn delete(&self, key: &str) -> io::Result<()> {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
        Ok(())
    }
}

impl<T: SecretStore + ?Sized> SecretStore for &T {
    fn get(&self, key: &str) -> io::Result<Option<String>> {
        (**self).get(key)
    }
    fn set(&self, key: &str, secret: &str) -> io::Result<()> {
        (**self).set(key, secret)
    }
    fn delete(&self, key: &str) -> io::Result<()> {
        (**self).delete(key)
    }
}

impl<T: SecretStore + ?Sized> SecretStore for std::sync::Arc<T> {
    fn get(&self, key: &str) -> io::Result<Option<String>> {
        (**self).get(key)
    }
    fn set(&self, key: &str, secret: &str) -> io::Result<()> {
        (**self).set(key, secret)
    }
    fn delete(&self, key: &str) -> io::Result<()> {
        (**self).delete(key)
    }
}

/// Credential Manager caps one generic credential's blob at this many bytes (`CRED_MAX_CREDENTIAL_BLOB_SIZE`).
pub const CRED_BLOB_MAX: usize = 2560;

/// Split `secret` into credential blobs: the first starts with the number of parts (one byte), the rest are
/// continuation chunks. A secret too long for 255 parts is refused.
pub fn split_secret(secret: &str) -> io::Result<Vec<Vec<u8>>> {
    let bytes = secret.as_bytes();
    let first = bytes.len().min(CRED_BLOB_MAX - 1);
    let rest = &bytes[first..];
    let parts = 1 + rest.len().div_ceil(CRED_BLOB_MAX);
    let count = u8::try_from(parts).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "secret too long"))?;
    let mut out = Vec::with_capacity(parts);
    let mut head = Vec::with_capacity(1 + first);
    head.push(count);
    head.extend_from_slice(&bytes[..first]);
    out.push(head);
    out.extend(rest.chunks(CRED_BLOB_MAX).map(<[u8]>::to_vec));
    Ok(out)
}

/// How many blobs a secret whose first blob is `head` spans (see [`split_secret`]).
pub fn secret_parts(head: &[u8]) -> io::Result<usize> {
    match head.first() {
        Some(&n) if n >= 1 => Ok(n as usize),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "stored secret has no part count")),
    }
}

/// Undo [`split_secret`].
pub fn join_secret(parts: &[Vec<u8>]) -> io::Result<String> {
    let head = parts.first().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no stored secret parts"))?;
    if secret_parts(head)? != parts.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "stored secret is missing parts"));
    }
    let mut bytes = head[1..].to_vec();
    for p in &parts[1..] {
        bytes.extend_from_slice(p);
    }
    String::from_utf8(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "stored secret is not UTF-8"))
}

/// Windows Credential Manager (generic credentials, persisted for this user on this machine). Secrets longer than
/// one credential allows are spread over `<key>`, `<key>#1`, `<key>#2`, … (see [`split_secret`]).
#[cfg(windows)]
#[derive(Default, Clone, Copy)]
pub struct CredentialManager;

#[cfg(windows)]
mod credman {
    use std::io;

    use windows_sys::Win32::Foundation::{GetLastError, ERROR_NOT_FOUND, FILETIME};
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    pub fn part_name(key: &str, i: usize) -> String {
        if i == 0 {
            key.to_owned()
        } else {
            format!("{key}#{i}")
        }
    }

    pub fn read(target: &str) -> io::Result<Option<Vec<u8>>> {
        let name = wide(target);
        let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated name and out-pointer; on success the buffer is ours until CredFree.
        let ok = unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) };
        if ok == 0 {
            // SAFETY: reads the calling thread's last-error value set by CredReadW.
            let err = unsafe { GetLastError() };
            return if err == ERROR_NOT_FOUND { Ok(None) } else { Err(io::Error::from_raw_os_error(err as i32)) };
        }
        // SAFETY: CredReadW succeeded, so `cred` points at a valid CREDENTIALW whose blob is `CredentialBlobSize` bytes.
        let blob = unsafe {
            let c = &*cred;
            let b = if c.CredentialBlob.is_null() || c.CredentialBlobSize == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
            };
            CredFree(cred as *const _);
            b
        };
        Ok(Some(blob))
    }

    pub fn write(target: &str, user: &str, blob: &[u8]) -> io::Result<()> {
        let mut name = wide(target);
        let mut user = wide(user);
        let cred = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: name.as_mut_ptr(),
            Comment: std::ptr::null_mut(),
            LastWritten: FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 },
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_ptr() as *mut u8,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user.as_mut_ptr(),
        };
        // SAFETY: every pointer in `cred` is valid for the call; CredWriteW copies what it keeps.
        if unsafe { CredWriteW(&cred, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn delete(target: &str) -> io::Result<()> {
        let name = wide(target);
        // SAFETY: valid NUL-terminated name.
        if unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            // SAFETY: reads the calling thread's last-error value set by CredDeleteW.
            let err = unsafe { GetLastError() };
            if err != ERROR_NOT_FOUND {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
impl SecretStore for CredentialManager {
    fn get(&self, key: &str) -> io::Result<Option<String>> {
        let Some(head) = credman::read(key)? else { return Ok(None) };
        let n = secret_parts(&head)?;
        let mut parts = vec![head];
        for i in 1..n {
            let part = credman::read(&credman::part_name(key, i))?
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "stored secret is missing parts"))?;
            parts.push(part);
        }
        join_secret(&parts).map(Some)
    }

    fn set(&self, key: &str, secret: &str) -> io::Result<()> {
        let parts = split_secret(secret)?;
        // Continuation parts first, so a reader never sees a head whose parts aren't written yet.
        for (i, p) in parts.iter().enumerate().skip(1) {
            credman::write(&credman::part_name(key, i), "daisy", p)?;
        }
        let old = credman::read(key)?.and_then(|h| secret_parts(&h).ok()).unwrap_or(1);
        credman::write(key, "daisy", &parts[0])?;
        for i in parts.len()..old {
            credman::delete(&credman::part_name(key, i))?;
        }
        Ok(())
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        let n = credman::read(key)?.and_then(|h| secret_parts(&h).ok()).unwrap_or(1);
        credman::delete(key)?;
        for i in 1..n {
            credman::delete(&credman::part_name(key, i))?;
        }
        Ok(())
    }
}

/// One stored account, as `accounts.json` records it. Nothing here is secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAccount {
    pub profile_id: String,
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    #[serde(default)]
    pub default: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AccountIndex {
    #[serde(default = "index_version")]
    version: u32,
    #[serde(default)]
    accounts: Vec<StoredAccount>,
}

fn index_version() -> u32 {
    1
}

#[derive(Debug)]
pub enum AccountError {
    NoAccounts,
    /// Several accounts are stored and none is the default: name one.
    NoDefault,
    NotFound(String),
    /// The selector matched more than one account (how many).
    Ambiguous(String, usize),
    /// The account is in the index but its remember-me ticket is gone from the secret store.
    MissingSecret(String),
    /// The sign-in gave no remember-me ticket, so the account couldn't be refreshed later.
    NoRememberMeTicket,
    Io(io::Error),
    Corrupt(String),
}

impl fmt::Display for AccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AccountError::NoAccounts => write!(f, "no Ubisoft accounts stored; run `daisy-daemon login` first"),
            AccountError::NoDefault => {
                write!(f, "several accounts are stored and none is the default; pick one with --account or `accounts default`")
            }
            AccountError::NotFound(s) => write!(f, "no stored account matches {s:?}"),
            AccountError::Ambiguous(s, n) => write!(f, "{n} stored accounts match {s:?}; use the profile id"),
            AccountError::MissingSecret(p) => {
                write!(f, "account {p} has no saved sign-in in Credential Manager; run `daisy-daemon login` again")
            }
            AccountError::NoRememberMeTicket => write!(f, "UbiServices sent no remember-me ticket; the account cannot be saved"),
            AccountError::Io(e) => write!(f, "account store: {e}"),
            AccountError::Corrupt(e) => write!(f, "account index is unreadable: {e}"),
        }
    }
}

impl std::error::Error for AccountError {}

impl From<io::Error> for AccountError {
    fn from(e: io::Error) -> Self {
        AccountError::Io(e)
    }
}

/// `%LOCALAPPDATA%\daisy\accounts.json` (or `$DAISY_DATA_DIR\accounts.json`).
pub fn default_index_path() -> Option<PathBuf> {
    crate::data_dir().map(|d| d.join("accounts.json"))
}

/// The account index on disk plus the secret store holding each account's remember-me ticket.
pub struct AccountStore<S: SecretStore> {
    path: PathBuf,
    secrets: S,
}

impl<S: SecretStore> AccountStore<S> {
    pub fn new(path: impl Into<PathBuf>, secrets: S) -> Self {
        Self { path: path.into(), secrets }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> Result<AccountIndex, AccountError> {
        match std::fs::read(&self.path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| AccountError::Corrupt(e.to_string())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(AccountIndex { version: index_version(), accounts: Vec::new() }),
            Err(e) => Err(e.into()),
        }
    }

    /// Write the index atomically (temp file + rename), so a crash never leaves half a file.
    fn save(&self, index: &AccountIndex) -> Result<(), AccountError> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_vec_pretty(index).map_err(|e| AccountError::Corrupt(e.to_string()))?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<StoredAccount>, AccountError> {
        Ok(self.load()?.accounts)
    }

    /// Store (or update) the account a sign-in produced, and its remember-me ticket. The first account stored
    /// becomes the default.
    pub fn save_login(&self, login: &DirectLogin) -> Result<StoredAccount, AccountError> {
        let ticket = login.remember_me_ticket.as_deref().filter(|t| !t.is_empty()).ok_or(AccountError::NoRememberMeTicket)?;
        let s = &login.session;
        let mut index = self.load()?;
        // Secret first: an index entry without its secret is worse than a stray secret.
        self.secrets.set(&remember_me_key(&s.profile_id), ticket)?;
        let entry = match index.accounts.iter_mut().find(|a| a.profile_id == s.profile_id) {
            Some(a) => {
                a.user_id = s.user_id.clone();
                a.username = s.username.clone();
                a.display_name = s.display_name.clone();
                a.clone()
            }
            None => {
                let a = StoredAccount {
                    profile_id: s.profile_id.clone(),
                    user_id: s.user_id.clone(),
                    username: s.username.clone(),
                    display_name: s.display_name.clone(),
                    default: !index.accounts.iter().any(|a| a.default),
                };
                index.accounts.push(a.clone());
                a
            }
        };
        self.save(&index)?;
        Ok(entry)
    }

    /// The account `selector` names (profile id, user id, username or display name; names ignore case), or the
    /// default — or the only stored account — when `selector` is `None`.
    pub fn resolve(&self, selector: Option<&str>) -> Result<StoredAccount, AccountError> {
        let accounts = self.list()?;
        resolve_in(&accounts, selector).cloned()
    }

    pub fn set_default(&self, selector: &str) -> Result<StoredAccount, AccountError> {
        let mut index = self.load()?;
        let id = resolve_in(&index.accounts, Some(selector))?.profile_id.clone();
        for a in &mut index.accounts {
            a.default = a.profile_id == id;
        }
        self.save(&index)?;
        Ok(index.accounts.into_iter().find(|a| a.profile_id == id).expect("just resolved"))
    }

    /// Forget an account and delete its remember-me ticket. If it was the default, the first remaining account
    /// becomes the default.
    pub fn remove(&self, selector: &str) -> Result<StoredAccount, AccountError> {
        let mut index = self.load()?;
        let id = resolve_in(&index.accounts, Some(selector))?.profile_id.clone();
        self.secrets.delete(&remember_me_key(&id))?;
        let pos = index.accounts.iter().position(|a| a.profile_id == id).expect("just resolved");
        let removed = index.accounts.remove(pos);
        if removed.default {
            if let Some(first) = index.accounts.first_mut() {
                first.default = true;
            }
        }
        self.save(&index)?;
        Ok(removed)
    }

    pub fn remember_me(&self, account: &StoredAccount) -> Result<String, AccountError> {
        self.secrets
            .get(&remember_me_key(&account.profile_id))?
            .filter(|t| !t.is_empty())
            .ok_or_else(|| AccountError::MissingSecret(account.profile_id.clone()))
    }

    /// Keep a rotated remember-me ticket (refreshes may hand out a new one).
    pub fn update_remember_me(&self, account: &StoredAccount, ticket: &str) -> Result<(), AccountError> {
        if ticket.is_empty() {
            return Ok(());
        }
        Ok(self.secrets.set(&remember_me_key(&account.profile_id), ticket)?)
    }
}

fn resolve_in<'a>(accounts: &'a [StoredAccount], selector: Option<&str>) -> Result<&'a StoredAccount, AccountError> {
    if accounts.is_empty() {
        return Err(AccountError::NoAccounts);
    }
    let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) else {
        if let Some(a) = accounts.iter().find(|a| a.default) {
            return Ok(a);
        }
        return if accounts.len() == 1 { Ok(&accounts[0]) } else { Err(AccountError::NoDefault) };
    };
    // Exact ids win over names, so an id is never ambiguous with someone's display name.
    if let Some(a) = accounts.iter().find(|a| a.profile_id == sel || a.user_id == sel) {
        return Ok(a);
    }
    let matches: Vec<&StoredAccount> = accounts
        .iter()
        .filter(|a| a.username.eq_ignore_ascii_case(sel) || a.display_name.eq_ignore_ascii_case(sel))
        .collect();
    match matches.as_slice() {
        [] => Err(AccountError::NotFound(sel.to_owned())),
        [a] => Ok(a),
        many => Err(AccountError::Ambiguous(sel.to_owned(), many.len())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_secret_is_one_part() {
        let parts = split_secret("abc").unwrap();
        assert_eq!(parts, vec![vec![1, b'a', b'b', b'c']]);
        assert_eq!(join_secret(&parts).unwrap(), "abc");
    }

    #[test]
    fn long_secret_spans_parts_within_the_blob_limit() {
        for len in [0, CRED_BLOB_MAX - 1, CRED_BLOB_MAX, 3 * CRED_BLOB_MAX + 7, 9000] {
            let s: String = (0..len).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
            let parts = split_secret(&s).unwrap();
            assert!(parts.iter().all(|p| p.len() <= CRED_BLOB_MAX), "len {len}");
            assert_eq!(secret_parts(&parts[0]).unwrap(), parts.len());
            assert_eq!(join_secret(&parts).unwrap(), s, "len {len}");
        }
        assert!(join_secret(&split_secret(&"x".repeat(6000)).unwrap()[..1]).is_err(), "a missing part is detected");
        assert!(split_secret(&"x".repeat(256 * CRED_BLOB_MAX)).is_err());
    }
}
