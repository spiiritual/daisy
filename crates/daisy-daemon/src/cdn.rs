//! The Ubisoft CDN: manifests and slice blobs with mirror failover, retries and integrity checks ([`check_slice`]:
//! blob size and SHA1, bounded decompression, slice SHA1). Every read is bounded. The URLs are signed (their query is
//! the token): they are never logged.

use std::fmt;
use std::io::Read;
use std::time::Duration;

use crate::manifest::{CompressionMethod, ManifestError, ManifestFile};

/// Largest slice (compressed or not) accepted. UNO's are 2 MiB; FastCDC configs top out well below this.
pub const MAX_SLICE_BYTES: u64 = 32 * 1024 * 1024;
/// Largest manifest container accepted (UNO's is 322 KB).
pub const MAX_MANIFEST_DOWNLOAD: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdnError {
    /// The server answered with this status (on every mirror).
    Http { status: u16 },
    /// Connect, TLS, timeout or a broken body.
    Network(String),
    TooLarge { limit: u64 },
    /// Size or SHA1 mismatch (after all retries).
    Integrity(String),
    Decompress(String),
    /// A compression method this build can't decode (Lzham, or an unknown one).
    Unsupported(String),
    NoMirrors,
}

impl CdnError {
    /// The signed URL is no good any more (expired, revoked or wrong): ask `download_service` again.
    pub fn url_rejected(&self) -> bool {
        matches!(self, CdnError::Http { status: 401 | 403 | 404 | 410 })
    }

    /// Retrying the same request can't help.
    pub fn is_permanent(&self) -> bool {
        matches!(self, CdnError::TooLarge { .. } | CdnError::Unsupported(_)) || self.url_rejected()
    }

    /// The network went away (no connection, a stall, a broken body) or the CDN had a passing server error: worth
    /// trying again after a pause.
    pub fn is_transient(&self) -> bool {
        matches!(self, CdnError::Network(_) | CdnError::Http { status: 408 | 429 | 500..=599 })
    }
}

impl fmt::Display for CdnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CdnError::Http { status } => write!(f, "CDN answered HTTP {status}"),
            CdnError::Network(e) => write!(f, "CDN request failed: {e}"),
            CdnError::TooLarge { limit } => write!(f, "CDN response larger than {limit} bytes"),
            CdnError::Integrity(e) => write!(f, "integrity check failed: {e}"),
            CdnError::Decompress(e) => write!(f, "cannot decompress slice: {e}"),
            CdnError::Unsupported(e) => write!(f, "unsupported: {e}"),
            CdnError::NoMirrors => write!(f, "no download URL"),
        }
    }
}

impl std::error::Error for CdnError {}

/// What a slice must be, from the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceSpec {
    /// Uncompressed size and SHA1 (`Slice.size`, `File.slices[i]`).
    pub size: u64,
    pub sha1: [u8; 20],
    /// The CDN blob's size and SHA1 (`Slice.downloadSize`, `Slice.downloadSha1`), when the manifest gives them.
    pub download_size: Option<u64>,
    pub download_sha1: Option<[u8; 20]>,
    pub compression: Option<CompressionMethod>,
}

pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    sha1_smol::Sha1::from(data).digest().bytes()
}

/// Read at most `limit` bytes of `r` into a Vec; more is [`CdnError::TooLarge`].
fn read_bounded(r: impl Read, limit: u64, what: &str) -> Result<Vec<u8>, CdnError> {
    let mut out = Vec::new();
    r.take(limit + 1).read_to_end(&mut out).map_err(|e| CdnError::Decompress(format!("{what}: {e}")))?;
    if out.len() as u64 > limit {
        return Err(CdnError::Integrity(format!("{what}: decompresses past the expected {limit} bytes")));
    }
    Ok(out)
}

/// A zlib stream (`78 01/5E/9C/DA`, or any CMF/FLG pair with deflate and a valid check) rather than raw deflate.
fn is_zlib(b: &[u8]) -> bool {
    b.len() >= 2 && b[0] & 0x0F == 8 && b[0] >> 4 <= 7 && (u16::from(b[0]) << 8 | u16::from(b[1])) % 31 == 0
}

/// Decompress a slice blob to exactly `size` bytes.
pub fn decompress(method: Option<CompressionMethod>, blob: &[u8], size: u64) -> Result<Vec<u8>, CdnError> {
    let out = match method {
        None => blob.to_vec(),
        Some(CompressionMethod::Zstd) => {
            let dec = ruzstd::decoding::StreamingDecoder::new(blob).map_err(|e| CdnError::Decompress(format!("zstd: {e}")))?;
            read_bounded(dec, size, "zstd")?
        }
        Some(CompressionMethod::Deflate) if is_zlib(blob) => read_bounded(flate2::read::ZlibDecoder::new(blob), size, "zlib")?,
        Some(CompressionMethod::Deflate) => read_bounded(flate2::read::DeflateDecoder::new(blob), size, "deflate")?,
        Some(CompressionMethod::Lzham) => return Err(CdnError::Unsupported("Lzham-compressed slices".into())),
    };
    if out.len() as u64 != size {
        return Err(CdnError::Integrity(format!("slice is {} bytes, expected {size}", out.len())));
    }
    Ok(out)
}

/// Check a downloaded blob against `spec` and turn it into the slice's bytes.
pub fn check_slice(spec: &SliceSpec, blob: &[u8]) -> Result<Vec<u8>, CdnError> {
    if let Some(n) = spec.download_size {
        if blob.len() as u64 != n {
            return Err(CdnError::Integrity(format!("blob is {} bytes, manifest says {n}", blob.len())));
        }
    }
    if let Some(want) = spec.download_sha1 {
        if sha1(blob) != want {
            return Err(CdnError::Integrity("blob SHA1 differs from downloadSha1".into()));
        }
    }
    let data = decompress(spec.compression, blob, spec.size)?;
    if sha1(&data) != spec.sha1 {
        return Err(CdnError::Integrity("slice SHA1 differs from the manifest".into()));
    }
    Ok(data)
}

/// How long a CDN request may go without any progress (no response headers, or no body bytes) before it is given up:
/// a slow but moving download is never cut off, a stalled one is retried.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// An HTTP client for the CDN.
#[derive(Clone)]
pub struct CdnClient {
    http: reqwest::Client,
    /// Rounds over all mirrors.
    pub attempts: u32,
    pub backoff: Duration,
    /// See [`DEFAULT_IDLE_TIMEOUT`].
    pub idle_timeout: Duration,
}

impl CdnClient {
    pub fn new() -> Self {
        // No total timeout: a big slice on a slow line may take minutes. Stalls are caught by `idle_timeout`.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent(concat!("daisy-daemon/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client builds");
        Self { http, attempts: 3, backoff: Duration::from_millis(500), idle_timeout: DEFAULT_IDLE_TIMEOUT }
    }

    pub fn with_retries(mut self, attempts: u32, backoff: Duration) -> Self {
        self.attempts = attempts.max(1);
        self.backoff = backoff;
        self
    }

    pub fn with_idle_timeout(mut self, idle: Duration) -> Self {
        self.idle_timeout = idle;
        self
    }

    async fn get_one(&self, url: &str, limit: u64) -> Result<Vec<u8>, CdnError> {
        // reqwest errors can carry the URL (and its signed query): keep only what kind of failure it was.
        let quiet = |e: reqwest::Error| {
            let kind = if e.is_timeout() { "timeout" } else if e.is_connect() { "connect" } else if e.is_body() { "body" } else { "request" };
            CdnError::Network(kind.into())
        };
        let idle = self.idle_timeout;
        let stalled = |_| CdnError::Network("stalled".into());
        let mut rsp = tokio::time::timeout(idle, self.http.get(url).send()).await.map_err(stalled)?.map_err(quiet)?;
        let status = rsp.status();
        if !status.is_success() {
            return Err(CdnError::Http { status: status.as_u16() });
        }
        if rsp.content_length().is_some_and(|n| n > limit) {
            return Err(CdnError::TooLarge { limit });
        }
        let mut out = Vec::with_capacity(rsp.content_length().unwrap_or(0).min(limit) as usize);
        while let Some(chunk) = tokio::time::timeout(idle, rsp.chunk()).await.map_err(stalled)?.map_err(quiet)? {
            if (out.len() + chunk.len()) as u64 > limit {
                return Err(CdnError::TooLarge { limit });
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// GET the first mirror that answers, `attempts` rounds over `urls` with exponential backoff. A body over
    /// `limit` bytes is refused. Every mirror rejecting the URL (401/403/404/410) ends it at once.
    pub async fn get(&self, urls: &[String], limit: u64) -> Result<Vec<u8>, CdnError> {
        if urls.is_empty() {
            return Err(CdnError::NoMirrors);
        }
        let mut last = CdnError::NoMirrors;
        for attempt in 0..self.attempts {
            if attempt > 0 {
                tokio::time::sleep(self.backoff * 2u32.pow(attempt - 1)).await;
            }
            let mut all_rejected = true;
            for url in urls {
                match self.get_one(url, limit).await {
                    Ok(b) => return Ok(b),
                    Err(e @ CdnError::TooLarge { .. }) => return Err(e),
                    Err(e) => {
                        all_rejected &= e.url_rejected();
                        tracing::debug!(error = %e, attempt, "cdn: mirror failed");
                        last = e;
                    }
                }
            }
            if all_rejected {
                return Err(last);
            }
        }
        Err(last)
    }

    /// Download and check one slice ([`check_slice`]); a blob that fails the checks is fetched again, up to
    /// `attempts` times in all.
    pub async fn fetch_slice(&self, urls: &[String], spec: &SliceSpec) -> Result<Vec<u8>, CdnError> {
        let limit = spec.download_size.unwrap_or(MAX_SLICE_BYTES).min(MAX_SLICE_BYTES);
        if spec.size > MAX_SLICE_BYTES {
            return Err(CdnError::TooLarge { limit: MAX_SLICE_BYTES });
        }
        let mut last = CdnError::NoMirrors;
        for attempt in 0..self.attempts {
            let (blob, spec) = (self.get(urls, limit).await?, spec.clone());
            // Hashing and decompressing are CPU work: off the async threads.
            let checked = tokio::task::spawn_blocking(move || check_slice(&spec, &blob))
                .await
                .map_err(|e| CdnError::Decompress(format!("worker: {e}")))?;
            match checked {
                Ok(data) => return Ok(data),
                Err(e @ (CdnError::Integrity(_) | CdnError::Decompress(_))) => {
                    tracing::warn!(error = %e, attempt, "cdn: slice failed its checks; fetching again");
                    last = e;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last)
    }

    /// Download the manifest `manifest_id` and check it is that manifest (SHA1 of its compressed payload).
    pub async fn fetch_manifest(&self, urls: &[String], manifest_id: &str) -> Result<(Vec<u8>, ManifestFile), CdnError> {
        let bytes = self.get(urls, MAX_MANIFEST_DOWNLOAD).await?;
        let parsed = ManifestFile::parse(&bytes).map_err(|e: ManifestError| CdnError::Integrity(format!("manifest: {e}")))?;
        if !parsed.id.eq_ignore_ascii_case(manifest_id) {
            return Err(CdnError::Integrity(format!("manifest id is {}, expected {manifest_id}", parsed.id)));
        }
        Ok((bytes, parsed))
    }
}

impl Default for CdnClient {
    fn default() -> Self {
        Self::new()
    }
}
