//! Ubisoft profile pictures for the overlay.
//!
//! Avatars come from Ubisoft's public avatar CDN (`<cdn>/<profile id>/default_146_146.png`, no authentication) and
//! are cached on disk under `%LOCALAPPDATA%\daisy\avatars\` (or `DAISY_DATA_DIR\avatars\`) as `<profile id>.img`.
//!
//! - **Off the UI thread:** [`spawn_worker`] runs every load on its own thread and tokio runtime and reports each
//!   ready file back over a channel. The UI only ever hands GPUI a file path; GPUI's `img()` reads and decodes it on
//!   its background executor.
//! - **Safe inputs:** a profile id is checked with [`valid_profile_id`] before it goes into a URL or a file name.
//!   Downloads are HTTPS-only, never follow redirects, are capped at [`MAX_BYTES`], and must start with a PNG or
//!   JPEG signature ([`sniff`]).
//! - **Cache rules:** a cached file is fresh for [`TTL`] (7 days, by its modification time). A stale copy is still
//!   shown when a refresh fails, and that profile isn't tried again for [`RETRY_BACKOFF`] (10 minutes). Concurrent
//!   loads of one profile share a single download. Resolved paths stay in memory, so reopening the overlay makes no
//!   network calls.
//! - **Atomic writes:** each file is written to a `.part` file and renamed into place, so a reader never sees half
//!   an image.
//! - **Testable:** the network sits behind [`Fetcher`]. Tests use fakes and a temp directory, and never touch the
//!   real network or AppData.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

/// Ubisoft's public avatar CDN.
pub const AVATAR_CDN_URL: &str = "https://ubisoft-avatars.akamaized.net";
/// Largest avatar accepted (real ones are a few KB to tens of KB).
pub const MAX_BYTES: usize = 1024 * 1024;
/// How long a cached avatar counts as fresh.
pub const TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// After a failed refresh, how long to wait before trying that profile again.
pub const RETRY_BACKOFF: Duration = Duration::from_secs(10 * 60);
/// Cache file extension. The content is a PNG or JPEG, which GPUI recognises from its bytes.
const EXT: &str = "img";

/// A Ubisoft profile id that is safe in a URL path and a file name: 1–64 ASCII letters, digits and `-`, not
/// starting with `-`. Real ids are UUIDs.
pub fn valid_profile_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && !id.starts_with('-') && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The image formats an avatar may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageKind {
    Png,
    Jpeg,
}

/// Recognise a PNG or JPEG by its leading bytes.
pub fn sniff(bytes: &[u8]) -> Option<ImageKind> {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF];
    if bytes.starts_with(PNG) {
        Some(ImageKind::Png)
    } else if bytes.starts_with(JPEG) {
        Some(ImageKind::Jpeg)
    } else {
        None
    }
}

/// `<base>/<profile id>/default_146_146.png`, or `None` for an invalid id.
pub fn avatar_url(base: &str, profile_id: &str) -> Option<String> {
    valid_profile_id(profile_id).then(|| format!("{}/{profile_id}/default_146_146.png", base.trim_end_matches('/')))
}

/// `DAISY_DATA_DIR\avatars`, else `%LOCALAPPDATA%\daisy\avatars` (the same base as the settings file).
pub fn default_cache_dir() -> Option<PathBuf> {
    cache_dir_from(std::env::var_os("DAISY_DATA_DIR"), std::env::var_os("LOCALAPPDATA"))
}

/// [`default_cache_dir`] with the environment passed in (testable without touching the real one).
pub fn cache_dir_from(data_dir: Option<OsString>, local_app_data: Option<OsString>) -> Option<PathBuf> {
    let base = data_dir
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| local_app_data.filter(|d| !d.is_empty()).map(|d| PathBuf::from(d).join("daisy")))?;
    Some(base.join("avatars"))
}

// ----- fetching -----

/// Why a download produced no avatar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError {
    /// The CDN has no usable picture: 404 and other client errors, redirects, oversized or non-image bodies.
    /// Not retried this run until [`TTL`] passes.
    Missing(String),
    /// Network trouble, 5xx or 429: retried after [`RETRY_BACKOFF`].
    Transient(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Missing(e) => write!(f, "no avatar: {e}"),
            FetchError::Transient(e) => write!(f, "avatar download failed: {e}"),
        }
    }
}

pub type FetchFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, FetchError>> + Send + 'a>>;

/// Downloads one avatar URL.
pub trait Fetcher: Send + Sync + 'static {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a>;
}

/// The real fetcher: HTTPS only, no redirects, short timeouts, and the body capped at [`MAX_BYTES`] while it streams.
pub struct HttpFetcher {
    client: reqwest::Client,
}

impl HttpFetcher {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .user_agent(concat!("daisy-app/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { client })
    }

    async fn get(&self, url: &str) -> Result<Vec<u8>, FetchError> {
        let transient = |e: reqwest::Error| FetchError::Transient(e.without_url().to_string());
        let mut rsp = self.client.get(url).send().await.map_err(transient)?;
        let status = rsp.status();
        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(FetchError::Transient(format!("HTTP {status}")));
        }
        if !status.is_success() {
            // Includes 3xx: redirects are never followed.
            return Err(FetchError::Missing(format!("HTTP {status}")));
        }
        if rsp.content_length().is_some_and(|n| n > MAX_BYTES as u64) {
            return Err(FetchError::Missing(format!("larger than {MAX_BYTES} bytes")));
        }
        let mut body = Vec::new();
        while let Some(chunk) = rsp.chunk().await.map_err(transient)? {
            if body.len() + chunk.len() > MAX_BYTES {
                return Err(FetchError::Missing(format!("larger than {MAX_BYTES} bytes")));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

impl Fetcher for HttpFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(self.get(url))
    }
}

/// Never reaches the network. `--preview` uses it, so only avatars already on disk show up.
pub struct OfflineFetcher;

impl Fetcher for OfflineFetcher {
    fn fetch<'a>(&'a self, _url: &'a str) -> FetchFuture<'a> {
        Box::pin(async { Err(FetchError::Transient("offline".into())) })
    }
}

// ----- disk cache -----

/// `<dir>\<profile id>.img` files; a file's modification time is when it was downloaded.
#[derive(Clone, Debug)]
pub struct DiskCache {
    dir: PathBuf,
}

impl DiskCache {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where `profile_id`'s avatar lives; `None` for an invalid id.
    pub fn path(&self, profile_id: &str) -> Option<PathBuf> {
        valid_profile_id(profile_id).then(|| self.dir.join(format!("{profile_id}.{EXT}")))
    }

    /// The cached file and when it was written, if there is one.
    pub fn lookup(&self, profile_id: &str) -> Option<(PathBuf, SystemTime)> {
        let path = self.path(profile_id)?;
        let meta = fs::metadata(&path).ok().filter(|m| m.is_file() && m.len() > 0)?;
        Some((path, meta.modified().ok()?))
    }

    /// Write `bytes` atomically: to `<id>.<pid>.part`, then renamed over `<id>.img`.
    pub fn store(&self, profile_id: &str, bytes: &[u8]) -> io::Result<PathBuf> {
        let path = self.path(profile_id).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid profile id"))?;
        fs::create_dir_all(&self.dir)?;
        let part = self.dir.join(format!("{profile_id}.{}.part", std::process::id()));
        let written = (|| {
            let mut f = fs::File::create(&part)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&part, &path)
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        Ok(path)
    }
}

// ----- the service -----

/// Timings, overridable in tests.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub ttl: Duration,
    pub backoff: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self { ttl: TTL, backoff: RETRY_BACKOFF }
    }
}

/// What we know about one profile's avatar.
#[derive(Default)]
struct Slot {
    /// The best file we have (fresh or stale).
    path: Option<PathBuf>,
    /// When that file was written: it is fresh while younger than the TTL.
    written: Option<SystemTime>,
    /// No network attempt before this.
    retry_at: Option<Instant>,
    /// Held for the whole of a load, so concurrent loads of this profile wait for the first one's result rather
    /// than starting their own downloads.
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl Slot {
    fn fresh(&self, now: SystemTime, ttl: Duration) -> bool {
        self.path.is_some() && self.written.is_some_and(|w| now.duration_since(w).map_or(true, |age| age < ttl))
    }
}

struct Inner {
    cache: DiskCache,
    fetcher: Box<dyn Fetcher>,
    base_url: String,
    policy: Policy,
    slots: Mutex<HashMap<String, Slot>>,
}

/// The avatar cache. Cheap to clone (shared state).
#[derive(Clone)]
pub struct Avatars {
    inner: Arc<Inner>,
}

impl Avatars {
    pub fn new(cache: DiskCache, fetcher: impl Fetcher, base_url: impl Into<String>, policy: Policy) -> Self {
        Self {
            inner: Arc::new(Inner {
                cache,
                fetcher: Box::new(fetcher),
                base_url: base_url.into(),
                policy,
                slots: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// What's already resolved in memory (no disk or network access).
    pub fn cached(&self, profile_id: &str) -> Option<PathBuf> {
        self.inner.slots.lock().unwrap().get(profile_id).and_then(|s| s.path.clone())
    }

    fn with_slot<R>(&self, profile_id: &str, f: impl FnOnce(&mut Slot) -> R) -> R {
        f(self.inner.slots.lock().unwrap().entry(profile_id.to_string()).or_default())
    }

    /// The avatar file for `profile_id`, downloading it if needed. Order: memory (fresh), then disk (fresh), then
    /// the network (unless backing off). If the download fails, any stale copy is returned. `None` if there is no
    /// picture at all.
    pub async fn load(&self, profile_id: &str) -> Option<PathBuf> {
        if !valid_profile_id(profile_id) {
            tracing::debug!(len = profile_id.len(), "avatar: invalid profile id");
            return None;
        }
        let Policy { ttl, backoff } = self.inner.policy;
        let lock = self.with_slot(profile_id, |s| s.lock.clone());
        let _guard = lock.lock().await;

        // 1. Memory.
        let now = SystemTime::now();
        if let Some(path) = self.with_slot(profile_id, |s| s.fresh(now, ttl).then(|| s.path.clone()).flatten()) {
            return Some(path);
        }
        // 2. Disk.
        if let Some((path, written)) = self.inner.cache.lookup(profile_id) {
            let fresh = self.with_slot(profile_id, |s| {
                s.path = Some(path.clone());
                s.written = Some(written);
                s.fresh(now, ttl)
            });
            if fresh {
                return Some(path);
            }
        }
        // 3. Backing off after a failure: whatever we have.
        let (stale, retry_at) = self.with_slot(profile_id, |s| (s.path.clone(), s.retry_at));
        if retry_at.is_some_and(|t| Instant::now() < t) {
            return stale;
        }
        // 4. Network.
        let url = avatar_url(&self.inner.base_url, profile_id)?;
        let result = self.inner.fetcher.fetch(&url).await.and_then(|bytes| match sniff(&bytes) {
            _ if bytes.len() > MAX_BYTES => Err(FetchError::Missing(format!("larger than {MAX_BYTES} bytes"))),
            Some(_) => Ok(bytes),
            None => Err(FetchError::Missing("not a PNG or JPEG".into())),
        });
        let stored = result.and_then(|bytes| {
            self.inner.cache.store(profile_id, &bytes).map_err(|e| FetchError::Transient(format!("cannot cache: {e}")))
        });
        match stored {
            Ok(path) => {
                tracing::debug!(profile = %profile_id, "avatar downloaded");
                self.with_slot(profile_id, |s| {
                    s.path = Some(path.clone());
                    s.written = Some(SystemTime::now());
                    s.retry_at = None;
                });
                Some(path)
            }
            Err(e) => {
                let wait = match e {
                    FetchError::Missing(_) => ttl,
                    FetchError::Transient(_) => backoff,
                };
                tracing::debug!(profile = %profile_id, error = %e, stale = stale.is_some(), "avatar not refreshed");
                self.with_slot(profile_id, |s| s.retry_at = Instant::now().checked_add(wait));
                stale
            }
        }
    }
}

/// Run `avatars` on a background thread with its own tokio runtime. Send it profile ids; it sends back
/// `(profile id, file)` for each one that has a picture (fresh, or stale when offline). Loads run concurrently, and
/// repeated ids are cheap (served from memory).
pub fn spawn_worker(avatars: Avatars, ready: UnboundedSender<(String, PathBuf)>) -> io::Result<UnboundedSender<String>> {
    let (tx, mut rx) = unbounded_channel::<String>();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    std::thread::Builder::new().name("daisy-avatars".into()).spawn(move || {
        runtime.block_on(async move {
            while let Some(id) = rx.recv().await {
                let avatars = avatars.clone();
                let ready = ready.clone();
                tokio::spawn(async move {
                    if let Some(path) = avatars.load(&id).await {
                        let _ = ready.send((id, path));
                    }
                });
            }
        });
        tracing::debug!("avatar worker exiting");
    })?;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n-test-png-body-";
    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F'];
    const ID: &str = "0f0e0d0c-0000-4000-8000-0123456789ab";

    /// A fake CDN: answers every URL with `reply`, after `delay`, and counts the calls and the URLs it saw.
    struct Fake {
        reply: Result<Vec<u8>, FetchError>,
        delay: Duration,
        calls: Arc<AtomicUsize>,
        urls: Arc<Mutex<Vec<String>>>,
    }

    impl Fetcher for Fake {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.urls.lock().unwrap().push(url.to_string());
            Box::pin(async move {
                tokio::time::sleep(self.delay).await;
                self.reply.clone()
            })
        }
    }

    struct Rig {
        _tmp: tempfile::TempDir,
        cache: DiskCache,
        avatars: Avatars,
        calls: Arc<AtomicUsize>,
        urls: Arc<Mutex<Vec<String>>>,
    }

    fn rig(reply: Result<Vec<u8>, FetchError>, delay: Duration, policy: Policy) -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(tmp.path().join("avatars"));
        let calls = Arc::new(AtomicUsize::new(0));
        let urls = Arc::new(Mutex::new(Vec::new()));
        let fake = Fake { reply, delay, calls: calls.clone(), urls: urls.clone() };
        let avatars = Avatars::new(cache.clone(), fake, "https://cdn.test/", policy);
        Rig { _tmp: tmp, cache, avatars, calls, urls }
    }

    fn calls(r: &Rig) -> usize {
        r.calls.load(Ordering::SeqCst)
    }

    /// Pretend the cached file was downloaded `age` ago.
    fn age(path: &Path, age: Duration) {
        let f = fs::File::options().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
    }

    fn part_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "part")).collect()
    }

    #[test]
    fn profile_ids_are_validated_before_any_url_or_path() {
        for ok in [ID, "a", "ABC-123", &"a".repeat(64)] {
            assert!(valid_profile_id(ok), "{ok:?}");
        }
        for bad in ["", "-abc", "../x", "..", "a/b", "a\\b", "a?b", "a b", "a.b", "é", "%2e%2e", "a:b", &"a".repeat(65)] {
            assert!(!valid_profile_id(bad), "{bad:?}");
            assert_eq!(avatar_url(AVATAR_CDN_URL, bad), None);
            assert_eq!(DiskCache::new("x").path(bad), None);
        }
        assert_eq!(
            avatar_url("https://ubisoft-avatars.akamaized.net/", ID).as_deref(),
            Some("https://ubisoft-avatars.akamaized.net/0f0e0d0c-0000-4000-8000-0123456789ab/default_146_146.png")
        );
        assert_eq!(DiskCache::new("c:\\cache").path("abc"), Some(PathBuf::from("c:\\cache\\abc.img")));
    }

    #[test]
    fn magic_bytes_accept_only_png_and_jpeg() {
        assert_eq!(sniff(PNG), Some(ImageKind::Png));
        assert_eq!(sniff(JPEG), Some(ImageKind::Jpeg));
        for bad in [&b""[..], b"\x89PNG", b"GIF89a....", b"<html>nope</html>", b"RIFF\0\0\0\0WEBP", &[0xFF, 0xD8]] {
            assert_eq!(sniff(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn cache_dir_prefers_daisy_data_dir_then_local_app_data() {
        let d = |s: &str| Some(OsString::from(s));
        assert_eq!(cache_dir_from(d("D:\\data"), d("C:\\L")), Some(PathBuf::from("D:\\data\\avatars")));
        assert_eq!(cache_dir_from(d(""), d("C:\\L")), Some(PathBuf::from("C:\\L\\daisy\\avatars")));
        assert_eq!(cache_dir_from(None, d("C:\\L")), Some(PathBuf::from("C:\\L\\daisy\\avatars")));
        assert_eq!(cache_dir_from(None, None), None);
    }

    #[test]
    fn store_is_atomic_and_replaces_the_old_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(tmp.path().join("nested").join("avatars"));
        let p = cache.store("abc", PNG).unwrap();
        assert_eq!(p, cache.path("abc").unwrap());
        assert_eq!(fs::read(&p).unwrap(), PNG);
        let p2 = cache.store("abc", JPEG).unwrap();
        assert_eq!((p2, fs::read(&p).unwrap()), (p.clone(), JPEG.to_vec()));
        assert!(part_files(cache.dir()).is_empty(), "no .part left behind");
        assert!(cache.lookup("abc").is_some());
        assert!(cache.lookup("missing").is_none());
        assert!(cache.store("../evil", PNG).is_err());

        // A failed write (the target is a directory, so the rename fails) leaves neither a .part nor a file.
        fs::create_dir_all(cache.dir().join("dir.img")).unwrap();
        assert!(cache.store("dir", PNG).is_err());
        assert!(part_files(cache.dir()).is_empty());
        assert!(cache.lookup("dir").is_none());
    }

    #[tokio::test]
    async fn downloads_once_then_serves_from_memory_and_disk() {
        let r = rig(Ok(PNG.to_vec()), Duration::ZERO, Policy::default());
        let p = r.avatars.load(ID).await.unwrap();
        assert_eq!(fs::read(&p).unwrap(), PNG);
        assert_eq!(r.urls.lock().unwrap().as_slice(), [format!("https://cdn.test/{ID}/default_146_146.png")]);
        assert_eq!(r.avatars.cached(ID), Some(p.clone()));
        // Reopening the overlay: memory hit, no network.
        for _ in 0..3 {
            assert_eq!(r.avatars.load(ID).await, Some(p.clone()));
        }
        assert_eq!(calls(&r), 1);

        // A fresh run with the same cache directory: served from disk, still no network.
        let fresh_run = Avatars::new(r.cache.clone(), OfflineFetcher, "https://cdn.test", Policy::default());
        assert_eq!(fresh_run.cached(ID), None);
        assert_eq!(fresh_run.load(ID).await, Some(p));
    }

    #[tokio::test]
    async fn a_file_younger_than_seven_days_is_a_cache_hit() {
        let r = rig(Ok(JPEG.to_vec()), Duration::ZERO, Policy::default());
        let p = r.cache.store(ID, PNG).unwrap();
        age(&p, Duration::from_secs(6 * 24 * 3600));
        assert_eq!(r.avatars.load(ID).await, Some(p.clone()));
        assert_eq!((calls(&r), fs::read(&p).unwrap()), (0, PNG.to_vec()));
    }

    #[tokio::test]
    async fn an_expired_file_is_refreshed_atomically() {
        let r = rig(Ok(JPEG.to_vec()), Duration::ZERO, Policy::default());
        let p = r.cache.store(ID, PNG).unwrap();
        age(&p, Duration::from_secs(8 * 24 * 3600));
        assert_eq!(r.avatars.load(ID).await, Some(p.clone()));
        assert_eq!((calls(&r), fs::read(&p).unwrap()), (1, JPEG.to_vec()));
        assert!(part_files(r.cache.dir()).is_empty());
    }

    #[tokio::test]
    async fn offline_serves_the_stale_copy_and_backs_off() {
        let r = rig(Err(FetchError::Transient("offline".into())), Duration::ZERO, Policy::default());
        let p = r.cache.store(ID, PNG).unwrap();
        age(&p, Duration::from_secs(30 * 24 * 3600));
        assert_eq!(r.avatars.load(ID).await, Some(p.clone()), "stale copy while offline");
        assert_eq!(fs::read(&p).unwrap(), PNG, "the stale copy is kept");
        // Within the 10-minute backoff: no new attempt.
        assert_eq!(r.avatars.load(ID).await, Some(p.clone()));
        assert_eq!(calls(&r), 1);

        // No backoff: every load retries.
        let r = rig(Err(FetchError::Transient("offline".into())), Duration::ZERO, Policy { ttl: TTL, backoff: Duration::ZERO });
        let p = r.cache.store(ID, PNG).unwrap();
        age(&p, Duration::from_secs(30 * 24 * 3600));
        r.avatars.load(ID).await;
        r.avatars.load(ID).await;
        assert_eq!(calls(&r), 2);
    }

    #[tokio::test]
    async fn nothing_cached_and_offline_means_no_avatar() {
        let r = rig(Err(FetchError::Transient("offline".into())), Duration::ZERO, Policy::default());
        assert_eq!(r.avatars.load(ID).await, None);
        assert_eq!(r.avatars.load(ID).await, None);
        assert_eq!(calls(&r), 1, "backing off");
    }

    #[tokio::test]
    async fn non_images_and_missing_avatars_are_rejected_and_not_cached() {
        for reply in [Ok(b"<html>captive portal</html>".to_vec()), Ok(vec![0; 16]), Err(FetchError::Missing("HTTP 404".into()))] {
            let r = rig(reply.clone(), Duration::ZERO, Policy { ttl: TTL, backoff: Duration::ZERO });
            assert_eq!(r.avatars.load(ID).await, None, "{reply:?}");
            assert!(r.cache.lookup(ID).is_none(), "{reply:?}");
            // Missing / invalid: not retried for the TTL even though the transient backoff is zero.
            assert_eq!(r.avatars.load(ID).await, None);
            assert_eq!(calls(&r), 1, "{reply:?}");
        }
        let mut huge = PNG.to_vec();
        huge.resize(MAX_BYTES + 1, 0);
        let r = rig(Ok(huge), Duration::ZERO, Policy::default());
        assert_eq!(r.avatars.load(ID).await, None);
        assert!(r.cache.lookup(ID).is_none());
    }

    #[tokio::test]
    async fn invalid_ids_never_reach_the_network_or_disk() {
        let r = rig(Ok(PNG.to_vec()), Duration::ZERO, Policy::default());
        for bad in ["../../evil", "-x", "a/b", ""] {
            assert_eq!(r.avatars.load(bad).await, None);
        }
        assert_eq!(calls(&r), 0);
        assert!(!r.cache.dir().exists());
    }

    #[tokio::test]
    async fn concurrent_loads_of_one_profile_share_one_download() {
        let r = rig(Ok(PNG.to_vec()), Duration::from_millis(50), Policy::default());
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let a = r.avatars.clone();
                tokio::spawn(async move { a.load(ID).await })
            })
            .collect();
        let mut got = Vec::new();
        for t in tasks {
            got.push(t.await.unwrap());
        }
        assert!(got.iter().all(|p| p.as_deref() == r.cache.path(ID).as_deref()), "{got:?}");
        assert_eq!(calls(&r), 1);

        // Different profiles don't wait on each other's slot.
        let (a, b) = tokio::join!(r.avatars.load("p1"), r.avatars.load("p2"));
        assert!(a.is_some() && b.is_some());
        assert_eq!(calls(&r), 3);
    }

    #[test]
    fn the_worker_reports_ready_files_off_the_calling_thread() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = DiskCache::new(tmp.path());
        let have = cache.store("have", PNG).unwrap();
        let avatars = Avatars::new(cache, OfflineFetcher, AVATAR_CDN_URL, Policy::default());
        let (ready_tx, mut ready_rx) = unbounded_channel();
        let tx = spawn_worker(avatars, ready_tx).unwrap();
        for id in ["missing", "have", "../bad"] {
            tx.send(id.to_string()).unwrap();
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let first = rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), ready_rx.recv()).await.unwrap() });
        assert_eq!(first, Some(("have".to_string(), have)));
        // Only ids with a picture are reported.
        let more = rt.block_on(async { tokio::time::timeout(Duration::from_millis(200), ready_rx.recv()).await });
        assert!(more.is_err(), "{more:?}");
    }

    #[test]
    fn the_http_fetcher_builds_https_only() {
        assert!(HttpFetcher::new().is_ok());
    }
}
