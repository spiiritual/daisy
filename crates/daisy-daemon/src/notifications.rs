//! The UbiServices notification websocket: live pushes such as `upc_channel_message_created` (a chat message).
//!
//! Checked live: `wss://public-ws-ubiservices.ubi.com/v2/websocket?SpaceIds=<comma list>&NotificationTypes=<comma
//! list>` with the session in headers (`Authorization: Ubi_v1 t=<ticket>`, `Ubi-AppId`, `Ubi-SessionId`) answers
//! `101`; the same in query parameters is `403`, and `/v1/websocket` is `404`. Every push is one text frame:
//! `{"notificationType", "spaceId", "sourceApplicationId", "content": {…}, "datePosted", "acceptedAt", "sentAt"}`.
//! We only ever read (and answer pings): nothing is sent.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::auth::{AccountSession, UBI_APP_ID_CONNECT, USER_AGENT};
use crate::ubiapi::ApiError;

pub const NOTIFICATIONS_HOST: &str = "public-ws-ubiservices.ubi.com";
pub const NOTIFICATIONS_PATH: &str = "/v2/websocket";

/// How long connecting (TCP, TLS and the upgrade) may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Silence after which we ping; a connection that stays silent as long again after the ping is treated as dead.
const IDLE_PING: Duration = Duration::from_secs(120);

/// One push.
#[derive(Clone, Debug, PartialEq)]
pub struct Notification {
    pub kind: String,
    pub space_id: Option<String>,
    pub content: Value,
}

/// A push out of one text frame; `None` if it isn't one.
pub fn parse_notification(text: &str) -> Option<Notification> {
    let v: Value = serde_json::from_str(text).ok()?;
    let kind = v.get("notificationType")?.as_str()?.to_string();
    Some(Notification {
        kind,
        space_id: v.get("spaceId").and_then(Value::as_str).map(String::from),
        content: v.get("content").cloned().unwrap_or(Value::Null),
    })
}

/// An open subscription.
#[async_trait]
pub trait NotificationStream: Send {
    /// The next push; `None` once the connection is gone (closed, broken or silent too long).
    async fn next(&mut self) -> Option<Notification>;
}

/// Opens subscriptions (the websocket in production; a channel in tests).
#[async_trait]
pub trait NotificationConnector: Send + Sync {
    async fn connect(&self, s: &AccountSession, space_ids: &[&str], types: &[&str]) -> Result<Box<dyn NotificationStream>, ApiError>;
}

/// The production websocket.
pub struct UbiNotifications {
    host: String,
    app_id: String,
    tls: tokio_rustls::TlsConnector,
}

impl Default for UbiNotifications {
    fn default() -> Self {
        Self::new(NOTIFICATIONS_HOST)
    }
}

impl UbiNotifications {
    pub fn new(host: impl Into<String>) -> Self {
        use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
        let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        // ring, as for demux and reqwest (see `DmxClient::tls`).
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self { host: host.into(), app_id: UBI_APP_ID_CONNECT.into(), tls: tokio_rustls::TlsConnector::from(Arc::new(config)) }
    }

    async fn open(&self, s: &AccountSession, space_ids: &[&str], types: &[&str]) -> Result<WsStream, ApiError> {
        let url = format!("wss://{}{NOTIFICATIONS_PATH}?SpaceIds={}&NotificationTypes={}", self.host, space_ids.join(","), types.join(","));
        let mut req = url.as_str().into_client_request().map_err(|e| ApiError::Network(format!("bad request: {e}")))?;
        let h = req.headers_mut();
        let header = |v: String| v.parse().map_err(|_| ApiError::Network("bad header value".into()));
        h.insert("Authorization", header(format!("Ubi_v1 t={}", s.ticket))?);
        h.insert("Ubi-AppId", header(self.app_id.clone())?);
        h.insert("Ubi-SessionId", header(s.session_id.clone())?);
        h.insert("User-Agent", header(USER_AGENT.into())?);
        let tcp = TcpStream::connect((self.host.as_str(), 443)).await.map_err(|e| ApiError::Network(e.kind().to_string()))?;
        tcp.set_nodelay(true).ok();
        let name = tokio_rustls::rustls::pki_types::ServerName::try_from(self.host.clone()).map_err(|e| ApiError::Network(format!("bad server name: {e}")))?;
        let tls = self.tls.connect(name, tcp).await.map_err(|e| ApiError::Network(format!("TLS: {}", e.kind())))?;
        match tokio_tungstenite::client_async(req, tls).await {
            Ok((ws, _)) => Ok(ws),
            // The handshake's error response: its status only (the request, with the ticket, is never shown).
            Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(ApiError::Status(r.status().as_u16(), String::new())),
            Err(e) => Err(ApiError::Network(format!("websocket: {}", ws_error_kind(&e)))),
        }
    }
}

fn ws_error_kind(e: &tokio_tungstenite::tungstenite::Error) -> &'static str {
    use tokio_tungstenite::tungstenite::Error as E;
    match e {
        E::ConnectionClosed | E::AlreadyClosed => "closed",
        E::Io(_) => "io",
        E::Tls(_) => "tls",
        E::Capacity(_) => "too large",
        E::Protocol(_) => "protocol",
        E::Http(_) | E::HttpFormat(_) => "http",
        _ => "other",
    }
}

type WsStream = tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;

#[async_trait]
impl NotificationConnector for UbiNotifications {
    async fn connect(&self, s: &AccountSession, space_ids: &[&str], types: &[&str]) -> Result<Box<dyn NotificationStream>, ApiError> {
        let ws = tokio::time::timeout(CONNECT_TIMEOUT, self.open(s, space_ids, types))
            .await
            .map_err(|_| ApiError::Network("websocket connect timed out".into()))??;
        Ok(Box::new(Socket { ws, pinged: false }))
    }
}

struct Socket {
    ws: WsStream,
    /// A ping went out after [`IDLE_PING`] of silence and nothing has come since.
    pinged: bool,
}

#[async_trait]
impl NotificationStream for Socket {
    async fn next(&mut self) -> Option<Notification> {
        loop {
            let frame = match tokio::time::timeout(IDLE_PING, self.ws.next()).await {
                Err(_) if self.pinged => {
                    tracing::info!("notifications: no answer to our ping; reconnecting");
                    return None;
                }
                Err(_) => {
                    self.pinged = true;
                    if self.ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                        return None;
                    }
                    continue;
                }
                Ok(None) => return None,
                Ok(Some(Err(e))) => {
                    tracing::info!(error = ws_error_kind(&e), "notifications: connection lost");
                    return None;
                }
                Ok(Some(Ok(m))) => m,
            };
            self.pinged = false;
            match frame {
                Message::Text(t) => match parse_notification(t.as_str()) {
                    Some(n) => return Some(n),
                    None => tracing::debug!(len = t.len(), "notifications: a text frame that isn't a notification"),
                },
                Message::Close(c) => {
                    tracing::info!(code = ?c.as_ref().map(|c| u16::from(c.code)), "notifications: closed by the server");
                    return None;
                }
                // Pongs to the server's pings are queued by tungstenite and flushed on the next read.
                Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            }
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        // No close handshake: dropping the TLS stream closes the TCP connection, which the server treats the same.
        tracing::debug!("notifications: connection dropped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_logged_document_format() {
        let t = r#"{"content":{"message":{"id":"m","channelId":"c","authorId":"a","type":"TEXT_MESSAGE","textMessage":"gg","createTime":"2026-12-08T10:00:00.000Z"},"clientTraceId":"x"},
            "notificationType":"upc_channel_message_created","spaceId":"c0539e9c-90ab-4af8-a2d6-ef7b3883f430","sourceApplicationId":"s","acceptedAt":1,"datePosted":2,"sentAt":null}"#;
        let n = parse_notification(t).unwrap();
        assert_eq!(n.kind, "upc_channel_message_created");
        assert_eq!(n.space_id.as_deref(), Some("c0539e9c-90ab-4af8-a2d6-ef7b3883f430"));
        assert_eq!(n.content["message"]["textMessage"], "gg");
        assert_eq!(parse_notification("{}"), None);
        assert_eq!(parse_notification("not json"), None);
    }
}
