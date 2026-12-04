//! Minimal demux (`dmx.upc.ubisoft.com:443`) client: just enough to get the game ticket for `InitRsp.8`.
//!
//! Captured from the real `upc.exe` (see `docs/protocol.md`). Every message is a u32-BE length-prefixed protobuf
//! over TLS, in both directions:
//!
//! 1. push `2 {4 {1: 13423}}` (client version);
//! 2. request `1 {1: 0, 2 {1 {3: <UbiServices ticket>}, 2: "uplay_pc", 4: 0}}` → response `1 {1: 0, 2 {1: 1}}`;
//! 3. request `1 {1: 1, 3 {2: "ownership_service"}}` → response `1 {1: 1, 3 {1: <connection id>, 2: 1}}`;
//! 4. service data `2 {1 {1: <connection id>, 2: <payload>}}`, where the payload is itself u32-BE framed protobuf.
//!    On `ownership_service` the request `1 {1: <req id>, 14 {1: product, 2: 0, 3: product}, 30: <UbiServices
//!    ticket>, 31: <UbiServices session id>}` is answered by `1 {1: <req id>, 13 {1: 1, 2: <game ticket>}}`.
//!
//! The real launcher sends an `InitializeReq` (`1 {1: <id>, 2 {2: 1, 3: 7, 5: 0}}`, answered with the whole owned-games
//! list) before the ticket request. We skip it and only send it, then retry once, if the ticket request is refused.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::auth::AccountSession;
use crate::framing::{read_frame, write_frame};
use crate::proto::redact;
use crate::MAX_FRAME_LEN;

pub const DMX_HOST: &str = "dmx.upc.ubisoft.com";
pub const DMX_PORT: u16 = 443;
/// The launcher build the real client reports (Ubisoft Connect 175.2, build 13423).
pub const CLIENT_VERSION: u32 = 13423;
pub const CLIENT_ID: &str = "uplay_pc";
pub const OWNERSHIP_SERVICE: &str = "ownership_service";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

// ───────────────────────────── outer demux messages ─────────────────────────────
// Optional scalars so explicit zeros (`1: 0`, `4: 0`) are written exactly as the real client writes them.

#[derive(Clone, PartialEq, Message)]
pub struct Upstream {
    #[prost(message, optional, tag = "1")]
    pub request: Option<Req>,
    #[prost(message, optional, tag = "2")]
    pub push: Option<Push>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Downstream {
    #[prost(message, optional, tag = "1")]
    pub response: Option<Rsp>,
    #[prost(message, optional, tag = "2")]
    pub push: Option<Push>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Req {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub authenticate: Option<AuthenticateReq>,
    #[prost(message, optional, tag = "3")]
    pub open_connection: Option<OpenConnectionReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Rsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub authenticate: Option<AuthenticateRsp>,
    #[prost(message, optional, tag = "3")]
    pub open_connection: Option<OpenConnectionRsp>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct AuthenticateReq {
    #[prost(message, optional, tag = "1")]
    pub token: Option<Token>,
    #[prost(string, optional, tag = "2")]
    pub client_id: Option<String>,
    #[prost(uint32, optional, tag = "4")]
    pub unknown4: Option<u32>,
}

impl fmt::Debug for AuthenticateReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthenticateReq").field("client_id", &self.client_id).finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct Token {
    /// `3`: the UbiServices (launcher) ticket.
    #[prost(string, optional, tag = "3")]
    pub ubi_ticket: Option<String>,
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthenticateRsp {
    #[prost(uint32, optional, tag = "1")]
    pub success: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OpenConnectionReq {
    #[prost(string, optional, tag = "2")]
    pub service_name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OpenConnectionRsp {
    #[prost(uint32, optional, tag = "1")]
    pub connection_id: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub success: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Push {
    #[prost(message, optional, tag = "1")]
    pub data: Option<DataMessage>,
    #[prost(message, optional, tag = "4")]
    pub client_version: Option<ClientVersion>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct DataMessage {
    #[prost(uint32, optional, tag = "1")]
    pub connection_id: Option<u32>,
    /// u32-BE framed service protobuf.
    #[prost(bytes = "vec", optional, tag = "2")]
    pub data: Option<Vec<u8>>,
}

impl fmt::Debug for DataMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataMessage")
            .field("connection_id", &self.connection_id)
            .field("len", &self.data.as_ref().map(Vec::len))
            .finish()
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct ClientVersion {
    #[prost(uint32, optional, tag = "1")]
    pub version: Option<u32>,
}

// ───────────────────────────── ownership_service messages ─────────────────────────────

#[derive(Clone, PartialEq, Message)]
pub struct OwnershipUpstream {
    #[prost(message, optional, tag = "1")]
    pub request: Option<OwnershipReq>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OwnershipDownstream {
    #[prost(message, optional, tag = "1")]
    pub response: Option<OwnershipRsp>,
}

#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct OwnershipReq {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "2")]
    pub initialize: Option<InitializeReq>,
    #[prost(message, optional, tag = "14")]
    pub game_ticket: Option<GameTicketReq>,
    /// `30`: the UbiServices (launcher) ticket.
    #[prost(string, optional, tag = "30")]
    pub ubi_ticket: Option<String>,
    /// `31`: the UbiServices session id.
    #[prost(string, optional, tag = "31")]
    pub ubi_session_id: Option<String>,
}

impl fmt::Debug for OwnershipReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnershipReq")
            .field("request_id", &self.request_id)
            .field("initialize", &self.initialize)
            .field("game_ticket", &self.game_ticket)
            .finish_non_exhaustive()
    }
}

/// `2 {2: 1, 3: 7, 5: 0}` as the real launcher sends it (meaning of the fields unknown).
#[derive(Clone, PartialEq, Message)]
pub struct InitializeReq {
    #[prost(uint32, optional, tag = "2")]
    pub unknown2: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    pub unknown3: Option<u32>,
    #[prost(uint32, optional, tag = "5")]
    pub unknown5: Option<u32>,
}

/// `14 {1: product, 2: 0, 3: product}`.
#[derive(Clone, PartialEq, Message)]
pub struct GameTicketReq {
    #[prost(uint32, optional, tag = "1")]
    pub product_id: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub unknown2: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    pub product_id_2: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct OwnershipRsp {
    #[prost(uint32, optional, tag = "1")]
    pub request_id: Option<u32>,
    #[prost(message, optional, tag = "13")]
    pub game_ticket: Option<GameTicketRsp>,
}

/// `13 {1: result (1 = ok), 2: game ticket}`.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct GameTicketRsp {
    #[prost(uint32, optional, tag = "1")]
    pub result: Option<u32>,
    #[prost(string, optional, tag = "2")]
    pub ticket: Option<String>,
}

impl fmt::Debug for GameTicketRsp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GameTicketRsp")
            .field("result", &self.result)
            .field("ticket_len", &self.ticket.as_ref().map(String::len))
            .finish()
    }
}

// ───────────────────────────── client ─────────────────────────────

/// The game's own UbiServices ticket (`InitRsp.8`). Never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct GameTicket(String);

impl GameTicket {
    pub fn new(ticket: impl Into<String>) -> Self {
        Self(ticket.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Debug for GameTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GameTicket({})", redact(&self.0))
    }
}

#[derive(Debug)]
pub enum DmxError {
    /// Connect, TLS or socket failure (no secrets in the message).
    Io(String),
    /// The server closed the connection before answering.
    Closed,
    Timeout,
    /// Authentication answered without `success: 1`.
    AuthRejected(Option<u32>),
    /// `ownership_service` could not be opened.
    OpenRejected(Option<u32>),
    /// The ticket request was answered without `result: 1` and a ticket (after one Initialize + retry).
    TicketRefused { result: Option<u32> },
    /// A frame that doesn't decode as the expected message.
    Protocol(String),
}

impl fmt::Display for DmxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DmxError::Io(e) => write!(f, "demux connection failed: {e}"),
            DmxError::Closed => write!(f, "demux closed the connection"),
            DmxError::Timeout => write!(f, "demux timed out"),
            DmxError::AuthRejected(s) => write!(f, "demux rejected authentication (success = {s:?})"),
            DmxError::OpenRejected(s) => write!(f, "demux refused to open {OWNERSHIP_SERVICE} (success = {s:?})"),
            DmxError::TicketRefused { result } => write!(f, "{OWNERSHIP_SERVICE} refused the game ticket (result = {result:?})"),
            DmxError::Protocol(e) => write!(f, "demux protocol error: {e}"),
        }
    }
}

impl std::error::Error for DmxError {}

impl From<std::io::Error> for DmxError {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind::*;
        if matches!(e.kind(), UnexpectedEof | BrokenPipe | ConnectionReset | ConnectionAborted) {
            DmxError::Closed
        } else {
            DmxError::Io(e.to_string())
        }
    }
}

/// Where `InitRsp.8` comes from: the demux server in production, a fake in tests.
#[async_trait]
pub trait GameTicketProvider: Send + Sync {
    async fn game_ticket(&self, session: &AccountSession, product_id: u32) -> Result<GameTicket, DmxError>;
}

struct Session<'a, S> {
    stream: &'a mut S,
    /// Service bytes received on the ownership connection that don't yet make a whole frame.
    inbox: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<'_, S> {
    async fn send<M: Message>(&mut self, m: &M) -> Result<(), DmxError> {
        Ok(write_frame(self.stream, &m.encode_to_vec()).await?)
    }

    async fn next(&mut self) -> Result<Downstream, DmxError> {
        let frame = read_frame(self.stream).await?.ok_or(DmxError::Closed)?;
        Downstream::decode(frame.as_slice()).map_err(|e| DmxError::Protocol(format!("bad demux frame: {e}")))
    }

    /// The response to request `id`, skipping pushes and other responses.
    async fn response(&mut self, id: u32) -> Result<Rsp, DmxError> {
        loop {
            match self.next().await? {
                Downstream { response: Some(r), .. } if r.request_id.unwrap_or(0) == id => return Ok(r),
                other => tracing::debug!(?other, "demux: skipping unrelated message"),
            }
        }
    }

    async fn service_send(&mut self, conn: u32, req: OwnershipReq) -> Result<(), DmxError> {
        let inner = OwnershipUpstream { request: Some(req) }.encode_to_vec();
        let mut data = Vec::with_capacity(4 + inner.len());
        data.extend_from_slice(&(inner.len() as u32).to_be_bytes());
        data.extend_from_slice(&inner);
        let push = Push { data: Some(DataMessage { connection_id: Some(conn), data: Some(data) }), client_version: None };
        self.send(&Upstream { request: None, push: Some(push) }).await
    }

    fn take_service_frame(&mut self) -> Result<Option<Vec<u8>>, DmxError> {
        if self.inbox.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_be_bytes(self.inbox[..4].try_into().unwrap()) as usize;
        if n > MAX_FRAME_LEN {
            return Err(DmxError::Protocol(format!("service frame length {n} exceeds limit")));
        }
        if self.inbox.len() < 4 + n {
            return Ok(None);
        }
        let frame = self.inbox[4..4 + n].to_vec();
        self.inbox.drain(..4 + n);
        Ok(Some(frame))
    }

    /// The `ownership_service` response to `req_id` on connection `conn`, skipping everything else.
    async fn service_response(&mut self, conn: u32, req_id: u32) -> Result<OwnershipRsp, DmxError> {
        loop {
            while let Some(frame) = self.take_service_frame()? {
                match OwnershipDownstream::decode(frame.as_slice()) {
                    Ok(OwnershipDownstream { response: Some(r) }) if r.request_id.unwrap_or(0) == req_id => return Ok(r),
                    Ok(_) => tracing::debug!(len = frame.len(), "demux: skipping unrelated ownership message"),
                    Err(e) => tracing::debug!(error = %e, len = frame.len(), "demux: undecodable ownership message"),
                }
            }
            match self.next().await? {
                Downstream { push: Some(Push { data: Some(d), .. }), .. } if d.connection_id == Some(conn) => {
                    self.inbox.extend_from_slice(d.data.as_deref().unwrap_or_default());
                }
                other => tracing::debug!(?other, "demux: skipping unrelated message"),
            }
        }
    }

    async fn request_ticket(&mut self, conn: u32, req_id: u32, s: &AccountSession, product_id: u32) -> Result<GameTicketRsp, DmxError> {
        let req = OwnershipReq {
            request_id: Some(req_id),
            game_ticket: Some(GameTicketReq { product_id: Some(product_id), unknown2: Some(0), product_id_2: Some(product_id) }),
            ubi_ticket: Some(s.ticket.clone()),
            ubi_session_id: Some(s.session_id.clone()),
            ..Default::default()
        };
        self.service_send(conn, req).await?;
        let rsp = self.service_response(conn, req_id).await?;
        Ok(rsp.game_ticket.unwrap_or_default())
    }
}

fn ok_ticket(r: &GameTicketRsp) -> Option<GameTicket> {
    match (r.result, r.ticket.as_deref()) {
        (Some(1), Some(t)) if !t.is_empty() => Some(GameTicket(t.to_owned())),
        _ => None,
    }
}

/// Run the demux exchange on an already-connected (TLS) stream and return the game ticket for `product_id`.
pub async fn fetch_game_ticket<S>(stream: &mut S, session: &AccountSession, product_id: u32) -> Result<GameTicket, DmxError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut s = Session { stream, inbox: Vec::new() };
    s.send(&Upstream {
        request: None,
        push: Some(Push { data: None, client_version: Some(ClientVersion { version: Some(CLIENT_VERSION) }) }),
    })
    .await?;

    let auth = AuthenticateReq {
        token: Some(Token { ubi_ticket: Some(session.ticket.clone()) }),
        client_id: Some(CLIENT_ID.into()),
        unknown4: Some(0),
    };
    s.send(&Upstream { request: Some(Req { request_id: Some(0), authenticate: Some(auth), open_connection: None }), push: None })
        .await?;
    let success = s.response(0).await?.authenticate.and_then(|a| a.success);
    if success != Some(1) {
        return Err(DmxError::AuthRejected(success));
    }
    tracing::debug!("demux: authenticated");

    let open = OpenConnectionReq { service_name: Some(OWNERSHIP_SERVICE.into()) };
    s.send(&Upstream { request: Some(Req { request_id: Some(1), authenticate: None, open_connection: Some(open) }), push: None })
        .await?;
    let open = s.response(1).await?.open_connection.unwrap_or_default();
    let conn = match (open.success, open.connection_id) {
        (Some(1), Some(c)) => c,
        _ => return Err(DmxError::OpenRejected(open.success)),
    };
    tracing::debug!(conn, "demux: {OWNERSHIP_SERVICE} open");

    let first = s.request_ticket(conn, 1, session, product_id).await?;
    if let Some(t) = ok_ticket(&first) {
        return Ok(t);
    }
    tracing::warn!(result = ?first.result, has_ticket = first.ticket.is_some(),
        "demux: game ticket refused; sending InitializeReq like the real launcher and retrying once");
    let init = OwnershipReq {
        request_id: Some(2),
        initialize: Some(InitializeReq { unknown2: Some(1), unknown3: Some(7), unknown5: Some(0) }),
        ..Default::default()
    };
    s.service_send(conn, init).await?;
    s.service_response(conn, 2).await?;
    let second = s.request_ticket(conn, 3, session, product_id).await?;
    ok_ticket(&second).ok_or(DmxError::TicketRefused { result: second.result })
}

/// The production provider: a fresh TLS connection to demux per sign-in, closed as soon as the ticket arrives.
pub struct DmxClient {
    host: String,
    port: u16,
    tls: Option<tokio_rustls::TlsConnector>,
    timeout: Duration,
}

impl DmxClient {
    /// `dmx.upc.ubisoft.com:443` over TLS (webpki roots).
    pub fn production() -> Self {
        Self::tls(DMX_HOST, DMX_PORT)
    }

    /// TLS to `host:port`, verified against the webpki roots with `host` as the server name.
    pub fn tls(host: impl Into<String>, port: u16) -> Self {
        use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
        let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        // ring, like reqwest here: aws-lc-rs (rustls' post-quantum default) would add a C/cmake build dependency.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self { host: host.into(), port, tls: Some(tokio_rustls::TlsConnector::from(Arc::new(config))), timeout: DEFAULT_TIMEOUT }
    }

    /// Plain TCP, for tests against a local mock only.
    #[doc(hidden)]
    pub fn plaintext_for_tests(host: impl Into<String>, port: u16) -> Self {
        Self { host: host.into(), port, tls: None, timeout: DEFAULT_TIMEOUT }
    }

    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    async fn run(&self, session: &AccountSession, product_id: u32) -> Result<GameTicket, DmxError> {
        let tcp = TcpStream::connect((self.host.as_str(), self.port)).await?;
        tcp.set_nodelay(true).ok();
        match &self.tls {
            Some(tls) => {
                let name = tokio_rustls::rustls::pki_types::ServerName::try_from(self.host.clone())
                    .map_err(|e| DmxError::Io(format!("bad server name: {e}")))?;
                let mut stream = tls.connect(name, tcp).await?;
                let r = fetch_game_ticket(&mut stream, session, product_id).await;
                stream.shutdown().await.ok();
                r
            }
            None => {
                let mut stream = tcp;
                let r = fetch_game_ticket(&mut stream, session, product_id).await;
                stream.shutdown().await.ok();
                r
            }
        }
    }
}

#[async_trait]
impl GameTicketProvider for DmxClient {
    async fn game_ticket(&self, session: &AccountSession, product_id: u32) -> Result<GameTicket, DmxError> {
        tokio::time::timeout(self.timeout, self.run(session, product_id)).await.map_err(|_| DmxError::Timeout)?
    }
}
