//! Authenticated JSON calls to Ubisoft's web services under a signed-in [`AccountSession`]: the chat channel service
//! ([`crate::chat`]) and the Ubisoft Connect GraphQL API ([`crate::club`]).
//!
//! Every request carries the launcher's headers (checked live): `Authorization: ubi_v1 t=<ticket>`, `Ubi-AppId`
//! (Ubisoft Connect's), `Ubi-SessionId`, `Ubi-ProfileId`, `Ubi-LocaleCode`. Errors never carry a URL, a header or a
//! ticket: only a status, an error code and Ubisoft's (short) message.

use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;

use crate::auth::{AccountSession, UBI_APP_ID_CONNECT, USER_AGENT};

/// How long one request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiError {
    /// No UbiServices session yet (or any more).
    NotSignedIn,
    /// Connect, TLS, timeout or a broken body.
    Network(String),
    /// The service answered with this status; the string is its short error message, if any.
    Status(u16, String),
    /// The answer wasn't the JSON expected.
    Decode(String),
    /// GraphQL answered with errors: the first one's `extensions.code` (`NOT_FOUND`, …) and message.
    GraphQl { code: Option<String>, message: String },
}

impl ApiError {
    /// A short, secret-free description for people (a toast or the panel's error line).
    pub fn user_message(&self) -> String {
        match self {
            ApiError::NotSignedIn => "Not signed in to Ubisoft".into(),
            ApiError::Network(_) => "Can't reach Ubisoft".into(),
            ApiError::Status(401 | 403, _) => "Ubisoft refused the request (signed out?)".into(),
            ApiError::Status(429, _) => "Ubisoft is busy; try again in a moment".into(),
            ApiError::Status(s, _) => format!("Ubisoft answered HTTP {s}"),
            ApiError::Decode(_) => "Ubisoft sent something unexpected".into(),
            ApiError::GraphQl { code: Some(c), .. } => format!("Ubisoft answered {c}"),
            ApiError::GraphQl { code: None, .. } => "Ubisoft answered with an error".into(),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::NotSignedIn => write!(f, "not signed in"),
            ApiError::Network(e) => write!(f, "request failed: {e}"),
            ApiError::Status(s, m) if m.is_empty() => write!(f, "HTTP {s}"),
            ApiError::Status(s, m) => write!(f, "HTTP {s}: {m}"),
            ApiError::Decode(e) => write!(f, "unexpected answer: {e}"),
            ApiError::GraphQl { code, message } => write!(f, "GraphQL error {}: {message}", code.as_deref().unwrap_or("-")),
        }
    }
}

impl std::error::Error for ApiError {}

impl From<reqwest::Error> for ApiError {
    fn from(e: reqwest::Error) -> Self {
        ApiError::Network(e.without_url().to_string())
    }
}

/// Ubisoft's error message out of an error body (`{"message": …}`, `{"errors":[{"message"}]}`), at most 200 chars.
fn short_message(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    let msg = v.get("message").and_then(Value::as_str).or_else(|| v.pointer("/errors/0/message").and_then(Value::as_str)).unwrap_or("");
    msg.chars().take(200).collect()
}

/// An HTTP client for Ubisoft's web services, shared by chat and the Club.
pub struct UbiApi {
    client: OnceLock<reqwest::Client>,
    app_id: String,
}

impl Default for UbiApi {
    fn default() -> Self {
        Self::new(UBI_APP_ID_CONNECT)
    }
}

impl UbiApi {
    /// Under the UbiServices application id `app_id` (Ubisoft Connect's in production).
    pub fn new(app_id: impl Into<String>) -> Self {
        Self { client: OnceLock::new(), app_id: app_id.into() }
    }

    /// Built on first use, so a session that never makes a call never sets up TLS.
    fn client(&self) -> &reqwest::Client {
        self.client.get_or_init(|| reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().expect("reqwest client with rustls"))
    }

    /// `method url` with the session's headers.
    pub fn request(&self, method: reqwest::Method, url: &str, s: &AccountSession) -> reqwest::RequestBuilder {
        self.client()
            .request(method, url)
            .header("User-Agent", USER_AGENT)
            .header("Ubi-AppId", &self.app_id)
            .header("Ubi-SessionId", &s.session_id)
            .header("Ubi-ProfileId", &s.profile_id)
            .header("Ubi-LocaleCode", "en-US")
            .header("Authorization", format!("ubi_v1 t={}", s.ticket))
            .header("Content-Type", "application/json")
    }

    /// Send `rb` and parse a successful answer as JSON (an empty body is `null`).
    pub async fn send_json(&self, rb: reqwest::RequestBuilder) -> Result<Value, ApiError> {
        let rsp = rb.send().await?;
        let status = rsp.status();
        let body = rsp.text().await?;
        if !status.is_success() {
            return Err(ApiError::Status(status.as_u16(), short_message(&body)));
        }
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&body).map_err(|e| ApiError::Decode(e.to_string()))
    }

    /// Run GraphQL `query` (operation `operation`) at `url`; its `data`, or the first error.
    pub async fn graphql(&self, url: &str, s: &AccountSession, operation: &str, query: &str, variables: Value) -> Result<Value, ApiError> {
        let body = serde_json::json!({ "operationName": operation, "query": query, "variables": variables });
        let rb = self.request(reqwest::Method::POST, url, s).body(body.to_string());
        let started = std::time::Instant::now();
        let r = self.send_json(rb).await.and_then(graphql_data);
        match &r {
            Ok(_) => tracing::debug!(operation, ms = started.elapsed().as_millis() as u64, "GraphQL ok"),
            Err(e) => tracing::warn!(operation, error = %e, "GraphQL failed"),
        }
        r
    }
}

/// The `data` of a GraphQL answer; its first error if it has any (validation errors come as HTTP 400, resolver errors
/// such as `NOT_FOUND` as HTTP 200 with `errors`).
pub fn graphql_data(v: Value) -> Result<Value, ApiError> {
    if let Some(e) = v.get("errors").and_then(Value::as_array).and_then(|a| a.first()) {
        let code = e.pointer("/extensions/code").and_then(Value::as_str).map(String::from);
        let message: String = e.get("message").and_then(Value::as_str).unwrap_or("").chars().take(200).collect();
        return Err(ApiError::GraphQl { code, message });
    }
    match v.get("data") {
        Some(d) if !d.is_null() => Ok(d.clone()),
        _ => Err(ApiError::Decode("GraphQL answer without data".into())),
    }
}

/// A random RFC 4122 version 4 UUID (for `x-client-trace-id`).
pub fn uuid_v4() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    // The system RNG only fails if the OS has none; a zero id is still a well-formed trace id.
    let _ = ring::rand::SystemRandom::new().fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn graphql_errors_and_data() {
        assert_eq!(graphql_data(json!({"data": {"viewer": {"level": 36}}})).unwrap(), json!({"viewer": {"level": 36}}));
        let nf = json!({"errors": [{"message": "Game not found", "extensions": {"code": "NOT_FOUND"}}], "data": {"game": null}});
        assert_eq!(graphql_data(nf).unwrap_err(), ApiError::GraphQl { code: Some("NOT_FOUND".into()), message: "Game not found".into() });
        assert!(matches!(graphql_data(json!({"data": null})), Err(ApiError::Decode(_))));
        assert_eq!(ApiError::GraphQl { code: Some("NOT_FOUND".into()), message: "x".into() }.user_message(), "Ubisoft answered NOT_FOUND");
    }

    #[test]
    fn error_messages_are_short_and_secret_free() {
        assert_eq!(short_message(r#"{"message":"Ticket expired","httpCode":401}"#), "Ticket expired");
        assert_eq!(short_message(r#"{"errors":[{"message":"bad"}]}"#), "bad");
        assert_eq!(short_message("<html>"), "");
        assert_eq!(short_message(&format!(r#"{{"message":"{}"}}"#, "x".repeat(500))).len(), 200);
        assert_eq!(ApiError::Status(401, "Ticket expired".into()).user_message(), "Ubisoft refused the request (signed out?)");
    }

    #[test]
    fn trace_ids_are_v4_uuids() {
        let (a, b) = (uuid_v4(), uuid_v4());
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        assert!(matches!(&a[19..20], "8" | "9" | "a" | "b"));
        assert_eq!(a.matches('-').count(), 4);
    }
}
