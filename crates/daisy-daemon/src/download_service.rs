//! `download_service` over demux: signed CDN URLs for manifests and slices.
//!
//! Captured from upc.exe build 13423 (`captures/dl.jsonl` L63–L70), all on one demux connection:
//!
//! 1. `ownership_service` `GetOwnershipToken` `28 {1: product}` → `27 {1: 1, 2: <ownership token>, 3: <expiry>}`;
//! 2. open `"download_service"`;
//! 3. `Upstream {1: Req {1: 1, 2: InitializeReq {5: <ownership token>, 6: <network id, a UUID>}}}` →
//!    `Downstream {1: Rsp {1: 1, 2: InitializeRsp {1: 1}}}`;
//! 4. `Req {1: 2, 3: UrlReq {1: [{1: product, 2: ["manifests/<ID>.manifest"]}]}}` →
//!    `Rsp {1: 2, 3: UrlRsp {1: [{2: [{1: ["http://uplaypc-s-ubisoft.cdn.ubi.com/uplaypc/downloads/<product>/manifests/<ID>.manifest?<signed query>"]}]}], 2: 3600}}`.
//!
//! `UrlRsp.url_responses` has one entry per `UrlReq.Request` (product), `download_urls` one per relative path (in
//! order), and `urls` one per mirror. `result` is proto3 and left out when it is `Success` (0). URLs stay valid for
//! `ttl_seconds`; the ownership token for about 15 minutes, so the connection is re-initialized with a fresh token
//! before it runs out.

use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use prost::Message;

use crate::auth::AccountSession;
use crate::dmx::{step, DmxClient, DmxError, DmxSession, OwnershipToken, DOWNLOAD_SERVICE};

/// Relative paths per `UrlReq`. 20 worked live every time; one request for ~70 got no answer within 15 s (December
/// 2026), so batches stay small.
pub const URL_BATCH: usize = 20;
/// Re-initialize when the ownership token has less than this left.
pub const TOKEN_MARGIN: Duration = Duration::from_secs(120);
/// Treat cached URLs as expired this long before their TTL ends.
pub const URL_MARGIN: Duration = Duration::from_secs(300);

// ───────────────────────────── mg.protocol.download_service (proto3) ─────────────────────────────

#[derive(Clone, PartialEq, Message)]
pub struct DsUpstream {
    #[prost(message, optional, tag = "1")]
    pub request: Option<DsReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct DsDownstream {
    #[prost(message, optional, tag = "1")]
    pub response: Option<DsRsp>,
}

#[derive(Clone, PartialEq, Message)]
pub struct DsReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub initialize_req: Option<DsInitializeReq>,
    #[prost(message, optional, tag = "3")]
    pub url_req: Option<UrlReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct DsRsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub initialize_rsp: Option<DsInitializeRsp>,
    #[prost(message, optional, tag = "3")]
    pub url_rsp: Option<UrlRsp>,
}

/// Only fields 5 and 6 are sent by the real launcher (`product_id`/`branch_id`/`expiration`/`signature` are the
/// older SignOwnership-based variant).
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct DsInitializeReq {
    #[prost(uint32, optional, tag = "1")]
    pub product_id: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub branch_id: Option<u32>,
    #[prost(uint64, optional, tag = "3")]
    pub expiration: Option<u64>,
    #[prost(string, optional, tag = "4")]
    pub signature: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub ownership_token: Option<String>,
    #[prost(string, optional, tag = "6")]
    pub network_id: Option<String>,
}

impl fmt::Debug for DsInitializeReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DsInitializeReq")
            .field("ownership_token_len", &self.ownership_token.as_ref().map(String::len))
            .field("has_network_id", &self.network_id.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct DsInitializeRsp {
    #[prost(bool, optional, tag = "1")]
    pub ok: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub struct UrlReq {
    #[prost(message, repeated, tag = "1")]
    pub url_requests: Vec<UrlRequest>,
}

#[derive(Clone, PartialEq, Message)]
pub struct UrlRequest {
    #[prost(uint32, optional, tag = "1")]
    pub product_id: Option<u32>,
    #[prost(string, repeated, tag = "2")]
    pub relative_file_path: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct UrlRsp {
    #[prost(message, repeated, tag = "1")]
    pub url_responses: Vec<UrlResponse>,
    #[prost(uint32, optional, tag = "2")]
    pub ttl_seconds: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct UrlResponse {
    /// 0 success (left out on the wire), 1 not owned.
    #[prost(int32, optional, tag = "1")]
    pub result: Option<i32>,
    #[prost(message, repeated, tag = "2")]
    pub download_urls: Vec<DownloadUrls>,
}

impl fmt::Debug for UrlResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UrlResponse").field("result", &self.result).field("paths", &self.download_urls.len()).finish()
    }
}

/// The mirrors for one path. Signed URLs: never logged.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct DownloadUrls {
    #[prost(string, repeated, tag = "1")]
    pub urls: Vec<String>,
}

impl fmt::Debug for DownloadUrls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownloadUrls").field("mirrors", &self.urls.len()).finish()
    }
}

// ───────────────────────────── errors ─────────────────────────────

#[derive(Debug)]
pub enum DownloadServiceError {
    Dmx(DmxError),
    /// `InitializeRsp.ok` wasn't true.
    InitRefused,
    /// `UrlResponse.result` = 1: the account doesn't own the product.
    NotOwned { product_id: u32 },
    /// The answer doesn't line up with the request.
    Protocol(String),
}

impl fmt::Display for DownloadServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DownloadServiceError::Dmx(e) => write!(f, "{e}"),
            DownloadServiceError::InitRefused => write!(f, "{DOWNLOAD_SERVICE} refused to initialize"),
            DownloadServiceError::NotOwned { product_id } => write!(f, "{DOWNLOAD_SERVICE}: product {product_id} is not owned"),
            DownloadServiceError::Protocol(e) => write!(f, "{DOWNLOAD_SERVICE} protocol error: {e}"),
        }
    }
}

impl std::error::Error for DownloadServiceError {}

impl From<DmxError> for DownloadServiceError {
    fn from(e: DmxError) -> Self {
        DownloadServiceError::Dmx(e)
    }
}

// ───────────────────────────── the abstraction the installer uses ─────────────────────────────

/// Where download URLs come from: `download_service` in production, a fixed mapping in tests.
#[async_trait]
pub trait UrlSource: Send {
    /// Mirrors for each of `paths` (relative to the product's CDN root), in order.
    async fn urls(&mut self, paths: &[String]) -> Result<Vec<Vec<String>>, DownloadServiceError>;
    /// Forget cached URLs for `paths` (the CDN refused them: expired or revoked).
    fn invalidate(&mut self, _paths: &[String]) {}
}

/// Turn a `UrlRsp` for one `UrlRequest` of `n` paths into mirrors per path. Accepts both layouts seen in schema
/// readings: one `UrlResponse` with `n` `DownloadUrls` (captured for n = 1), or `n` `UrlResponse`s with one each.
pub fn split_url_rsp(rsp: &UrlRsp, product_id: u32, n: usize) -> Result<Vec<Vec<String>>, DownloadServiceError> {
    if rsp.url_responses.iter().any(|r| r.result == Some(1)) {
        return Err(DownloadServiceError::NotOwned { product_id });
    }
    let per_path: Vec<&DownloadUrls> = match rsp.url_responses.as_slice() {
        [one] if one.download_urls.len() == n => one.download_urls.iter().collect(),
        many if many.len() == n && many.iter().all(|r| r.download_urls.len() == 1) => {
            many.iter().map(|r| &r.download_urls[0]).collect()
        }
        other => {
            return Err(DownloadServiceError::Protocol(format!(
                "asked for {n} paths, got {} responses with {:?} url lists",
                other.len(),
                other.iter().map(|r| r.download_urls.len()).collect::<Vec<_>>()
            )))
        }
    };
    let out: Vec<Vec<String>> = per_path.into_iter().map(|d| d.urls.clone()).collect();
    if let Some(i) = out.iter().position(Vec::is_empty) {
        return Err(DownloadServiceError::Protocol(format!("no URL for path #{i}")));
    }
    Ok(out)
}

/// What to put in `InitializeReq.network_id`: the real launcher sends a UUID (redacted in the capture).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkId {
    None,
    UserId,
    ProfileId,
    SessionId,
}

impl NetworkId {
    pub fn value(self, account: &AccountSession) -> Option<String> {
        let v = match self {
            NetworkId::None => return None,
            NetworkId::UserId => &account.user_id,
            NetworkId::ProfileId => &account.profile_id,
            NetworkId::SessionId => &account.session_id,
        };
        (!v.is_empty()).then(|| v.clone())
    }
}

/// The real `download_service` client, on its own demux session.
pub struct DownloadServiceClient {
    dmx: DmxClient,
    account: AccountSession,
    /// What the ownership token is asked for (`GetOwnershipToken`): the owned product.
    product_id: u32,
    /// What `UrlReq` names (`OwnedGame.download_id`; the CDN paths use it too).
    download_id: u32,
    network_id: NetworkId,
    live: Option<Live>,
    /// A session already signed in to demux, used for the first connection instead of a new one.
    spare: Option<DmxSession>,
    cache: HashMap<String, (Vec<String>, Instant)>,
}

struct Live {
    session: DmxSession,
    conn: u32,
    next_req: u32,
    /// When the ownership token runs out (unix seconds).
    token_expiry: Option<u64>,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `download_service` traffic on an open session: initialize, then `UrlReq`s.
pub struct DownloadServiceConn<'a> {
    pub session: &'a mut DmxSession,
    pub conn: u32,
    pub next_req: &'a mut u32,
}

impl DownloadServiceConn<'_> {
    async fn call(&mut self, req: DsReq) -> Result<DsRsp, DownloadServiceError> {
        let id = *self.next_req;
        *self.next_req += 1;
        let up = DsUpstream { request: Some(DsReq { request_id: Some(id), ..req }) };
        self.session.send_service(self.conn, &up).await?;
        Ok(self
            .session
            .recv_service(self.conn, |f| match DsDownstream::decode(f) {
                Ok(DsDownstream { response: Some(r) }) if r.request_id.unwrap_or(0) == id => Some(r),
                _ => None,
            })
            .await?)
    }

    /// `InitializeReq {5: token, 6: network id}` → `InitializeRsp {1: ok}`.
    pub async fn initialize(&mut self, token: &OwnershipToken, network_id: Option<String>) -> Result<(), DownloadServiceError> {
        let init = DsInitializeReq { ownership_token: Some(token.token.clone()), network_id, ..Default::default() };
        let rsp = self.call(DsReq { initialize_req: Some(init), ..Default::default() }).await?;
        if rsp.initialize_rsp.and_then(|r| r.ok) != Some(true) {
            return Err(DownloadServiceError::InitRefused);
        }
        let ms = self.session.step_done(step::DOWNLOAD_INIT);
        tracing::info!(ms, "demux: {}", step::DOWNLOAD_INIT);
        Ok(())
    }

    /// One `UrlReq` for `paths` of `product_id`: the mirrors per path and the TTL.
    pub async fn url_req(&mut self, product_id: u32, paths: &[String]) -> Result<(Vec<Vec<String>>, Option<u32>), DownloadServiceError> {
        let req = UrlReq { url_requests: vec![UrlRequest { product_id: Some(product_id), relative_file_path: paths.to_vec() }] };
        let rsp = self.call(DsReq { url_req: Some(req), ..Default::default() }).await?;
        let rsp = rsp.url_rsp.ok_or_else(|| DownloadServiceError::Protocol("response without UrlRsp".into()))?;
        let urls = split_url_rsp(&rsp, product_id, paths.len())?;
        tracing::debug!(paths = paths.len(), ttl = ?rsp.ttl_seconds, "demux: {}", step::DOWNLOAD_URLS);
        Ok((urls, rsp.ttl_seconds))
    }
}

impl DownloadServiceClient {
    pub fn new(dmx: DmxClient, account: AccountSession, product_id: u32) -> Self {
        Self {
            dmx,
            account,
            product_id,
            download_id: product_id,
            network_id: NetworkId::UserId,
            live: None,
            spare: None,
            cache: HashMap::new(),
        }
    }

    /// The download id for `UrlReq` when it differs from the product id (`OwnedGame.download_id`).
    pub fn with_download_id(mut self, download_id: u32) -> Self {
        self.download_id = download_id;
        self
    }

    /// Use `session` (say, the one that read the owned games) for the first connection. Later reconnects open new
    /// sessions from the client.
    pub fn with_session(mut self, session: DmxSession) -> Self {
        self.spare = Some(session);
        self
    }

    pub fn with_network_id(mut self, n: NetworkId) -> Self {
        self.network_id = n;
        self
    }

    /// Connect, get an ownership token, open and initialize `download_service`.
    async fn connect(&mut self) -> Result<(), DownloadServiceError> {
        let mut session = match self.spare.take() {
            Some(s) => s,
            None => self.dmx.session(&self.account).await?,
        };
        let token = session.ownership_token(self.product_id).await?;
        let conn = session.open(DOWNLOAD_SERVICE).await?;
        let mut next_req = 1;
        DownloadServiceConn { session: &mut session, conn, next_req: &mut next_req }
            .initialize(&token, self.network_id.value(&self.account))
            .await?;
        self.live = Some(Live { session, conn, next_req, token_expiry: token.expiration });
        Ok(())
    }

    /// A fresh ownership token and `InitializeReq` on the open connection, when the current token nears expiry.
    async fn refresh_if_needed(&mut self) -> Result<(), DownloadServiceError> {
        let Some(live) = self.live.as_mut() else { return self.connect().await };
        let expiring = live.token_expiry.is_some_and(|e| e <= unix_now() + TOKEN_MARGIN.as_secs());
        if !expiring {
            return Ok(());
        }
        tracing::info!("download_service: ownership token expiring; re-initializing");
        let token = live.session.ownership_token(self.product_id).await?;
        DownloadServiceConn { session: &mut live.session, conn: live.conn, next_req: &mut live.next_req }
            .initialize(&token, self.network_id.value(&self.account))
            .await?;
        live.token_expiry = token.expiration;
        Ok(())
    }

    async fn fetch(&mut self, paths: &[String]) -> Result<(Vec<Vec<String>>, Option<u32>), DownloadServiceError> {
        self.refresh_if_needed().await?;
        let live = self.live.as_mut().expect("connected");
        DownloadServiceConn { session: &mut live.session, conn: live.conn, next_req: &mut live.next_req }
            .url_req(self.download_id, paths)
            .await
    }

    /// Close the demux connection.
    pub async fn close(mut self) {
        if let Some(live) = self.live.take() {
            live.session.close().await;
        }
        if let Some(s) = self.spare.take() {
            s.close().await;
        }
    }
}

#[async_trait]
impl UrlSource for DownloadServiceClient {
    async fn urls(&mut self, paths: &[String]) -> Result<Vec<Vec<String>>, DownloadServiceError> {
        let now = Instant::now();
        let missing: Vec<String> = paths
            .iter()
            .filter(|p| !self.cache.get(*p).is_some_and(|(_, until)| *until > now))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        for batch in missing.chunks(URL_BATCH) {
            let (urls, ttl) = match self.fetch(batch).await {
                Ok(r) => r,
                // A dropped or stalled connection: reconnect once and retry the batch.
                Err(DownloadServiceError::Dmx(DmxError::Closed | DmxError::Io(_) | DmxError::TimedOut(_))) => {
                    tracing::warn!("download_service: connection lost or not answering; reconnecting");
                    self.live = None;
                    self.fetch(batch).await?
                }
                Err(e) => return Err(e),
            };
            let ttl = Duration::from_secs(u64::from(ttl.unwrap_or(600)));
            let until = Instant::now() + ttl.saturating_sub(URL_MARGIN).max(Duration::from_secs(30));
            for (p, u) in batch.iter().zip(urls) {
                self.cache.insert(p.clone(), (u, until));
            }
        }
        paths
            .iter()
            .map(|p| self.cache.get(p).map(|(u, _)| u.clone()).ok_or_else(|| DownloadServiceError::Protocol(format!("no URL for {p}"))))
            .collect()
    }

    fn invalidate(&mut self, paths: &[String]) {
        for p in paths {
            self.cache.remove(p);
        }
    }
}
