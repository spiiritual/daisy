//! Launch caches on disk, sealed to the Windows user with DPAPI: the signed-in UbiServices session (so a relaunch
//! skips the remember-me refresh) and Denuvo game tokens (so `GetCachedOrFreshTokenReq` answers without demux).
//!
//! - Every file is sealed by a [`Sealer`] ([`Dpapi`] in production, fakes in tests) with its cache key as the DPAPI
//!   entropy, so a file only opens under the key it was written for. File names are SHA-256 hashes of the keys: no
//!   profile id, product id or token appears on disk in the clear.
//! - Reads are bounded; a file that is too big, doesn't open or doesn't parse is a miss and is deleted.
//! - Writes go to a `.part` file renamed into place, so a reader never sees half a file.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::auth::AccountSession;
use crate::uplay_aux::GameToken;

/// Largest cache file read back (sessions and tokens are a few KB).
const MAX_FILE: u64 = 1024 * 1024;
/// A cached session is reused only while it has at least this long left (so it can't expire mid-match).
pub const SESSION_MIN_REMAINING: Duration = Duration::from_secs(60 * 60);
/// A cached Denuvo token older than this is not offered (Denuvo can also ask for a fresh one at any time).
pub const TOKEN_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Seals and opens small secrets; `context` must be the same for both.
pub trait Sealer: Send + Sync {
    fn seal(&self, plain: &[u8], context: &[u8]) -> io::Result<Vec<u8>>;
    fn open(&self, sealed: &[u8], context: &[u8]) -> io::Result<Vec<u8>>;
}

/// Windows DPAPI under the current user (`CryptProtectData`, no UI), with `context` as the entropy.
#[cfg(windows)]
pub struct Dpapi;

#[cfg(windows)]
impl Dpapi {
    fn call(input: &[u8], context: &[u8], protect: bool) -> io::Result<Vec<u8>> {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        };
        let blob = |b: &[u8]| CRYPT_INTEGER_BLOB { cbData: b.len() as u32, pbData: b.as_ptr().cast_mut() };
        let len_ok = |b: &[u8]| u32::try_from(b.len()).is_ok();
        if !len_ok(input) || !len_ok(context) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "too large to seal"));
        }
        let (data, entropy) = (blob(input), blob(context));
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: both input blobs point at live slices DPAPI only reads; `out` receives a LocalAlloc'd buffer that is
        // copied and freed below. No prompt struct, description or reserved pointer is passed.
        let ok = unsafe {
            if protect {
                CryptProtectData(&data, std::ptr::null(), &entropy, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
            } else {
                CryptUnprotectData(&data, std::ptr::null_mut(), &entropy, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
            }
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: on success `out` holds `cbData` bytes at `pbData`, owned by us until LocalFree.
        let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec() };
        // SAFETY: frees the buffer DPAPI allocated for `out`; it is not used afterwards.
        unsafe { LocalFree(out.pbData.cast()) };
        Ok(bytes)
    }
}

#[cfg(windows)]
impl Sealer for Dpapi {
    fn seal(&self, plain: &[u8], context: &[u8]) -> io::Result<Vec<u8>> {
        Self::call(plain, context, true)
    }

    fn open(&self, sealed: &[u8], context: &[u8]) -> io::Result<Vec<u8>> {
        Self::call(sealed, context, false)
    }
}

/// Lowercase hex SHA-256 of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, data).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// A directory of sealed files, one per key.
pub struct SealedDir {
    dir: PathBuf,
    sealer: Arc<dyn Sealer>,
}

impl SealedDir {
    pub fn new(dir: impl Into<PathBuf>, sealer: Arc<dyn Sealer>) -> Self {
        Self { dir: dir.into(), sealer }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{}.bin", sha256_hex(key.as_bytes())))
    }

    /// The plaintext stored under `key`; a file that can't be read back is deleted.
    pub fn load(&self, key: &str) -> Option<Vec<u8>> {
        let path = self.path(key);
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > MAX_FILE {
            tracing::warn!(path = %path.display(), "launch cache: unexpected entry; ignoring it");
            return None;
        }
        let opened = fs::read(&path).and_then(|sealed| self.sealer.open(&sealed, key.as_bytes()));
        match opened {
            Ok(plain) => Some(plain),
            Err(e) => {
                tracing::warn!(error = %e, "launch cache: entry does not open; discarding it");
                let _ = fs::remove_file(&path);
                None
            }
        }
    }

    /// Seal `plain` under `key`, replacing what was there.
    /// The sealed directory `<dir>\<SHA-256 of name>` (same sealer).
    pub fn sub(&self, name: &str) -> SealedDir {
        SealedDir { dir: self.dir.join(sha256_hex(name.as_bytes())), sealer: self.sealer.clone() }
    }

    /// Delete the whole directory (a real directory only: a link is never followed); whether it was there.
    pub fn remove_all(&self) -> bool {
        match fs::symlink_metadata(&self.dir) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(&self.dir).is_ok(),
            _ => false,
        }
    }

    pub fn store(&self, key: &str, plain: &[u8]) -> io::Result<()> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let sealed = self.sealer.seal(plain, key.as_bytes())?;
        fs::create_dir_all(&self.dir)?;
        let path = self.path(key);
        let part = path.with_extension(format!("{}.{}.part", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        fs::write(&part, &sealed).and_then(|()| fs::rename(&part, &path)).inspect_err(|_| {
            let _ = fs::remove_file(&part);
        })
    }

    /// Delete the entry for `key`; whether there was one.
    pub fn remove(&self, key: &str) -> bool {
        fs::remove_file(self.path(key)).is_ok()
    }
}

/// `<data dir>\<name>` sealed with DPAPI (`None` without a data directory).
#[cfg(windows)]
pub fn default_dir(name: &str) -> Option<SealedDir> {
    crate::data_dir().map(|d| SealedDir::new(d.join(name), Arc::new(Dpapi)))
}

/// Unix seconds of a UbiServices timestamp (`2026-12-04T03:00:00.0000000Z`; UTC, fraction optional).
pub fn parse_utc(s: &str) -> Option<u64> {
    let s = s.trim().strip_suffix('Z').or_else(|| s.trim().strip_suffix("+00:00"))?;
    let (date, time) = s.split_once('T')?;
    let num = |t: &str| t.parse::<i64>().ok();
    let mut d = date.splitn(3, '-').map(num);
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    if !(1970..=9999).contains(&y) {
        return None;
    }
    let time = time.split('.').next()?;
    let mut t = time.splitn(3, ':').map(num);
    let (hh, mm, ss) = (t.next()??, t.next()??, t.next()??);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hh * 3600 + mm * 60 + ss).ok()
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The session fields worth keeping (not the per-launch game ticket).
#[derive(Serialize, Deserialize)]
struct StoredSession {
    profile_id: String,
    user_id: String,
    display_name: String,
    username: String,
    email: String,
    country: String,
    ticket: String,
    session_id: String,
    expiration: String,
}

/// Signed-in UbiServices sessions, one per profile.
pub struct SessionCache {
    dir: SealedDir,
}

impl SessionCache {
    pub fn new(dir: SealedDir) -> Self {
        Self { dir }
    }

    fn key(profile_id: &str) -> String {
        format!("session|{profile_id}")
    }

    /// `profile_id`'s cached session if it still has [`SESSION_MIN_REMAINING`] left at `now`.
    pub fn load(&self, profile_id: &str, now: SystemTime) -> Option<AccountSession> {
        let raw = self.dir.load(&Self::key(profile_id))?;
        let s: StoredSession = serde_json::from_slice(&raw).ok()?;
        let expires = parse_utc(&s.expiration)?;
        if s.profile_id != profile_id || expires < unix(now) + SESSION_MIN_REMAINING.as_secs() {
            return None;
        }
        Some(AccountSession {
            profile_id: s.profile_id,
            user_id: s.user_id,
            display_name: s.display_name,
            username: s.username,
            email: s.email,
            country: s.country,
            ticket: s.ticket,
            session_id: s.session_id,
            expiration: Some(s.expiration),
            game_ticket: None,
            game_app_id: None,
        })
    }

    /// Keep `s` for later launches (skipped without a readable expiration).
    pub fn save(&self, s: &AccountSession) {
        let Some(expiration) = s.expiration.clone().filter(|e| parse_utc(e).is_some()) else {
            tracing::debug!("session has no usable expiration; not cached");
            return;
        };
        let stored = StoredSession {
            profile_id: s.profile_id.clone(),
            user_id: s.user_id.clone(),
            display_name: s.display_name.clone(),
            username: s.username.clone(),
            email: s.email.clone(),
            country: s.country.clone(),
            ticket: s.ticket.clone(),
            session_id: s.session_id.clone(),
            expiration,
        };
        let json = serde_json::to_vec(&stored).unwrap_or_default();
        if let Err(e) = self.dir.store(&Self::key(&s.profile_id), &json) {
            tracing::warn!(error = %e, "cannot cache the session");
        }
    }

    pub fn clear(&self, profile_id: &str) -> bool {
        self.dir.remove(&Self::key(profile_id))
    }
}

/// One Denuvo game token per (profile, product), with the request it answered.
#[derive(Serialize, Deserialize)]
struct StoredToken {
    request_sha256: String,
    secure_dlc_enabled: bool,
    saved_at: u64,
    game_token: String,
    ownership_list: Option<String>,
}

/// Denuvo game tokens (`%LOCALAPPDATA%\daisy\activations\<profile hash>\`), keyed by profile, product, the SHA-256
/// of Denuvo's request token and the secure-DLC flag.
pub struct TokenCache {
    dir: SealedDir,
}

impl TokenCache {
    pub fn new(dir: SealedDir) -> Self {
        Self { dir }
    }

    fn key(profile_id: &str, product_id: u32) -> String {
        format!("denuvo|{profile_id}|{product_id}")
    }

    /// The token stored for exactly this request, if younger than [`TOKEN_MAX_AGE`] at `now`.
    pub fn load(&self, profile_id: &str, product_id: u32, request_token: &[u8], secure_dlc: bool, now: SystemTime) -> Option<GameToken> {
        let raw = self.dir.sub(profile_id).load(&Self::key(profile_id, product_id))?;
        let t: StoredToken = serde_json::from_slice(&raw).ok()?;
        // Saved "in the future" means the clock moved: not trusted.
        let now = unix(now);
        let fresh = t.saved_at <= now && now - t.saved_at < TOKEN_MAX_AGE.as_secs();
        if !fresh || t.secure_dlc_enabled != secure_dlc || t.request_sha256 != sha256_hex(request_token) {
            return None;
        }
        let b64 = base64::engine::general_purpose::STANDARD;
        Some(GameToken {
            game_token: b64.decode(t.game_token).ok()?,
            ownership_list: match t.ownership_list {
                Some(l) => Some(b64.decode(l).ok()?),
                None => None,
            },
        })
    }

    pub fn store(&self, profile_id: &str, product_id: u32, request_token: &[u8], secure_dlc: bool, token: &GameToken, now: SystemTime) {
        let b64 = base64::engine::general_purpose::STANDARD;
        let stored = StoredToken {
            request_sha256: sha256_hex(request_token),
            secure_dlc_enabled: secure_dlc,
            saved_at: unix(now),
            game_token: b64.encode(&token.game_token),
            ownership_list: token.ownership_list.as_ref().map(|l| b64.encode(l)),
        };
        let json = serde_json::to_vec(&stored).unwrap_or_default();
        if let Err(e) = self.dir.sub(profile_id).store(&Self::key(profile_id, product_id), &json) {
            tracing::warn!(error = %e, "cannot cache the Denuvo token");
        }
    }

    /// Forget the token for (profile, product); whether there was one.
    pub fn remove(&self, profile_id: &str, product_id: u32) -> bool {
        self.dir.sub(profile_id).remove(&Self::key(profile_id, product_id))
    }

    /// Forget every token of `profile_id` (its account was removed); whether there were any.
    pub fn remove_profile(&self, profile_id: &str) -> bool {
        self.dir.sub(profile_id).remove_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reversible but key-bound: XOR with the context, prefixed by its hash so a wrong context fails.
    struct Fake;
    impl Sealer for Fake {
        fn seal(&self, plain: &[u8], ctx: &[u8]) -> io::Result<Vec<u8>> {
            let mut out = sha256_hex(ctx).into_bytes();
            out.extend(plain.iter().enumerate().map(|(i, b)| b ^ ctx[i % ctx.len()]));
            Ok(out)
        }
        fn open(&self, sealed: &[u8], ctx: &[u8]) -> io::Result<Vec<u8>> {
            let tag = sha256_hex(ctx).into_bytes();
            let body = sealed.strip_prefix(tag.as_slice()).ok_or_else(|| io::Error::other("wrong context"))?;
            Ok(body.iter().enumerate().map(|(i, b)| b ^ ctx[i % ctx.len()]).collect())
        }
    }

    fn dir(tmp: &tempfile::TempDir) -> SealedDir {
        SealedDir::new(tmp.path().join("c"), Arc::new(Fake))
    }

    fn session(expiration: &str) -> AccountSession {
        AccountSession {
            profile_id: "prof-1".into(),
            ticket: "SECRET_TICKET".into(),
            session_id: "SID".into(),
            email: "me@example.com".into(),
            expiration: Some(expiration.into()),
            game_ticket: Some("GAME".into()),
            ..Default::default()
        }
    }

    #[test]
    fn parses_ubiservices_timestamps() {
        assert_eq!(parse_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc("2026-12-04T03:00:00.0000000Z"), Some(1_796_353_200));
        assert_eq!(parse_utc("2000-02-29T12:34:56+00:00"), Some(951_827_696));
        let huge = format!("{}-01-01T00:00:00Z", i64::MAX);
        for bad in ["", "2026-12-04", "2026-13-01T00:00:00Z", "2026-12-04T03:00:00", "x-y-zTa:b:cZ", "1969-12-31T23:59:59Z", "10000-01-01T00:00:00Z", "-5-01-01T00:00:00Z", &huge] {
            assert_eq!(parse_utc(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn sessions_round_trip_until_five_minutes_before_expiry() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = SessionCache::new(dir(&tmp));
        cache.save(&session("2026-12-04T03:00:00.0000000Z"));
        let at = |secs: u64| UNIX_EPOCH + Duration::from_secs(secs);
        let got = cache.load("prof-1", at(1_796_353_200 - 2 * 3600)).expect("two hours left");
        assert_eq!((got.ticket.as_str(), got.session_id.as_str(), got.email.as_str()), ("SECRET_TICKET", "SID", "me@example.com"));
        assert_eq!(got.game_ticket, None, "the game ticket is per launch, never cached");
        assert!(cache.load("prof-1", at(1_796_353_200 - 3599)).is_none(), "under an hour left");
        assert!(cache.load("prof-2", at(0)).is_none(), "another profile");
        // Nothing readable on disk: names are hashes, contents sealed.
        for e in fs::read_dir(tmp.path().join("c")).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            assert!(!name.contains("prof"), "{name}");
            let raw = fs::read(e.path()).unwrap();
            assert!(!raw.windows(13).any(|w| w == b"SECRET_TICKET"));
        }
        assert!(cache.clear("prof-1"));
        assert!(cache.load("prof-1", at(0)).is_none());
        // No usable expiration: not cached.
        cache.save(&session("soon"));
        assert!(cache.load("prof-1", at(0)).is_none());
    }

    #[test]
    fn tokens_match_the_exact_request_and_can_be_invalidated() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = TokenCache::new(dir(&tmp));
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let token = GameToken { game_token: b"GT".to_vec(), ownership_list: Some(b"OL".to_vec()) };
        cache.store("prof-1", 3352, b"REQ", false, &token, now);
        assert_eq!(cache.load("prof-1", 3352, b"REQ", false, now), Some(token.clone()));
        assert_eq!(cache.load("prof-1", 3352, b"OTHER", false, now), None, "another request token");
        assert_eq!(cache.load("prof-1", 3352, b"REQ", true, now), None, "secure DLC differs");
        assert_eq!(cache.load("prof-2", 3352, b"REQ", false, now), None, "another profile");
        assert_eq!(cache.load("prof-1", 1, b"REQ", false, now), None, "another product");
        assert_eq!(cache.load("prof-1", 3352, b"REQ", false, now + TOKEN_MAX_AGE), None, "too old");
        assert_eq!(cache.load("prof-1", 3352, b"REQ", false, now - Duration::from_secs(60)), None, "saved in the future");
        assert!(cache.remove("prof-1", 3352));
        assert_eq!(cache.load("prof-1", 3352, b"REQ", false, now), None);
        assert!(!cache.remove("prof-1", 3352));

        // Removing an account drops all of its tokens, and only its.
        cache.store("prof-1", 1, b"REQ", false, &token, now);
        cache.store("prof-1", 2, b"REQ", false, &token, now);
        cache.store("prof-2", 1, b"REQ", false, &token, now);
        assert!(cache.remove_profile("prof-1"));
        assert_eq!((cache.load("prof-1", 1, b"REQ", false, now), cache.load("prof-1", 2, b"REQ", false, now)), (None, None));
        assert!(cache.load("prof-2", 1, b"REQ", false, now).is_some());
        assert!(!cache.remove_profile("prof-1"));
    }

    #[test]
    fn a_file_moved_to_another_key_or_corrupted_is_discarded() {
        let tmp = tempfile::tempdir().unwrap();
        let d = dir(&tmp);
        d.store("a", b"secret").unwrap();
        assert_eq!(d.load("a").as_deref(), Some(&b"secret"[..]));
        // Sealed under "a": copied to "b"'s file it doesn't open, and is deleted.
        fs::copy(d.path("a"), d.path("b")).unwrap();
        assert_eq!(d.load("b"), None);
        assert!(!d.path("b").exists());
        fs::write(d.path("a"), b"garbage").unwrap();
        assert_eq!(d.load("a"), None);
        assert!(!d.path("a").exists());
        // Oversized files are ignored, not read.
        fs::write(d.path("big"), vec![0u8; MAX_FILE as usize + 1]).unwrap();
        assert_eq!(d.load("big"), None);
        // No leftover `.part` files.
        d.store("c", b"x").unwrap();
        assert!(fs::read_dir(d.dir()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".part")));
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_round_trips_and_binds_the_context() {
        let sealed = Dpapi.seal(b"secret", b"ctx-1").unwrap();
        assert!(!sealed.windows(6).any(|w| w == b"secret"));
        assert_eq!(Dpapi.open(&sealed, b"ctx-1").unwrap(), b"secret");
        assert!(Dpapi.open(&sealed, b"ctx-2").is_err(), "other entropy");
    }
}
