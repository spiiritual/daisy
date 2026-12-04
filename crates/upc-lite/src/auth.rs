//! UbiServices sign-in from the Steam ticket `UbisoftGameLauncher.exe` hands over in `game_start`.
//!
//! Captured from the real `upc.exe` with `tools/sniffer/sniff_http.py` (see `docs/protocol.md`):
//! `POST /v3/profiles/sessions` on `public-ubiservices.ubi.com` under Ubisoft Connect's own application id
//! ([`UBI_APP_ID_CONNECT`], even when starting Siege), with `Authorization: steam t=<base64 of the raw `22.2`
//! sub-message>`, `Ubi-RequestedPlatformType: uplay` and body `{"rememberMe":true}`.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use serde::Deserialize;

use crate::proto::{redact, SteamBlock};

pub const UBISERVICES_URL: &str = "https://public-ubiservices.ubi.com";
/// Ubisoft Connect PC's UbiServices application id: the real launcher signs in under it for Steam games too.
pub const UBI_APP_ID_CONNECT: &str = "f68a4bb5-608a-4ff2-8123-be8ef797e0a6";
/// Rainbow Six Siege's UbiServices application id (the real launcher hands it to the game in `InitRsp.22.1`).
/// Signing in with it directly is refused (`403 The operation is not allowed`).
pub const UBI_APP_ID_SIEGE: &str = "e3d5ea9e-50bd-43b7-88bf-39794f4e3d40";
/// The game's UbiServices application id for `product_id`, if known (`InitRsp.22.1`).
pub fn game_app_id(product_id: u32) -> Option<&'static str> {
    (product_id == crate::proto::SIEGE_PRODUCT_ID).then_some(UBI_APP_ID_SIEGE)
}

/// The real launcher's `User-Agent` (Ubisoft Connect 175.2, build 13423).
pub const USER_AGENT: &str = "Massgate_175.2.0.13423";

/// The Steam ticket from the `game_start` handshake.
#[derive(Clone, Default)]
pub struct SteamTickets {
    pub steam_id: String,
    pub app_id: u32,
    /// Base64 of the raw serialized `22.2` sub-message — the `t=` value the launcher sends.
    pub ticket: Option<String>,
    /// `22.7.2`: the 128-char base64 Steam ticket, sent to demux `ownership_service` (`19.1`).
    pub ticket_b64: Option<String>,
    /// `22.9`: the hex Steam session ticket, sent to demux `ownership_service` (`19.3.2`).
    pub session_ticket_hex: Option<String>,
}

impl fmt::Debug for SteamTickets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SteamTickets")
            .field("steam_id", &self.steam_id)
            .field("app_id", &self.app_id)
            .field("ticket", &self.ticket.as_deref().map(redact))
            .field("ticket_b64", &self.ticket_b64.as_deref().map(redact))
            .field("session_ticket_hex", &self.session_ticket_hex.as_deref().map(redact))
            .finish()
    }
}

impl From<&SteamBlock> for SteamTickets {
    fn from(b: &SteamBlock) -> Self {
        Self {
            steam_id: b.steam_id.clone().or_else(|| b.steam_id_2.clone()).unwrap_or_default(),
            app_id: b.app_id.unwrap_or(0),
            ticket: b
                .auth_blob
                .as_deref()
                .filter(|raw| !raw.is_empty())
                .map(|raw| base64::engine::general_purpose::STANDARD.encode(raw)),
            ticket_b64: b.ticket_b64.as_ref().and_then(|t| t.ticket.clone()).filter(|t| !t.is_empty()),
            session_ticket_hex: b.session_ticket_hex.clone().filter(|t| !t.is_empty()),
        }
    }
}

/// A signed-in UbiServices session: what the game gets in `InitRsp`.
#[derive(Clone, Default)]
pub struct AccountSession {
    pub profile_id: String,
    pub user_id: String,
    pub display_name: String,
    pub username: String,
    pub email: String,
    pub country: String,
    pub ticket: String,
    pub session_id: String,
    pub expiration: Option<String>,
    /// The game's own ticket from demux (`InitRsp.8`), once fetched; `ticket` is the launcher's.
    pub game_ticket: Option<String>,
}

impl fmt::Debug for AccountSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountSession")
            .field("profile_id", &self.profile_id)
            .field("user_id", &self.user_id)
            .field("display_name", &self.display_name)
            .field("username", &self.username)
            .field("email", &redact(&self.email))
            .field("country", &self.country)
            .field("ticket", &redact(&self.ticket))
            .field("session_id", &redact(&self.session_id))
            .field("expiration", &self.expiration)
            .field("game_ticket", &self.game_ticket.as_deref().map(redact))
            .finish()
    }
}

#[derive(Debug)]
pub enum AuthError {
    /// The handshake carried no Steam ticket at all.
    MissingTicket,
    /// UbiServices answered with this status; the string is its (short) error message, never our request.
    HttpStatus(u16, String),
    /// Transport or decode failure (URL stripped).
    Http(String),
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthError::MissingTicket => write!(f, "no Steam ticket in the game_start handshake"),
            AuthError::HttpStatus(code, msg) => write!(f, "UbiServices login failed: HTTP {code}: {msg}"),
            AuthError::Http(e) => write!(f, "UbiServices request failed: {e}"),
        }
    }
}

impl std::error::Error for AuthError {}

impl From<reqwest::Error> for AuthError {
    fn from(e: reqwest::Error) -> Self {
        AuthError::Http(e.without_url().to_string())
    }
}

#[async_trait]
pub trait AuthProvider: Send + Sync {
    async fn login_steam(&self, steam: &SteamTickets) -> Result<AccountSession, AuthError>;
}

pub struct UbiServicesAuth {
    client: reqwest::Client,
    base_url: String,
    app_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionResponse {
    ticket: String,
    profile_id: String,
    user_id: String,
    #[serde(default)]
    name_on_platform: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    expiration: Option<String>,
    #[serde(default)]
    client_ip_country: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct UserResponse {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    name_on_platform: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    country: Option<String>,
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    message: Option<String>,
}

fn short_message(body: &str) -> String {
    let msg = serde_json::from_str::<ErrorBody>(body).ok().and_then(|b| b.message).unwrap_or_default();
    msg.chars().take(200).collect()
}

impl UbiServicesAuth {
    pub fn new(base_url: impl Into<String>, app_id: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("reqwest client with rustls");
        Self { client, base_url: base_url.into().trim_end_matches('/').to_string(), app_id: app_id.into() }
    }

    /// Production UbiServices under Ubisoft Connect's application id, as the real launcher does.
    pub fn production() -> Self {
        Self::new(UBISERVICES_URL, UBI_APP_ID_CONNECT)
    }

    async fn create_session(&self, ticket: &str) -> Result<SessionResponse, AuthError> {
        let rsp = self
            .client
            .post(format!("{}/v3/profiles/sessions", self.base_url))
            .header("User-Agent", USER_AGENT)
            .header("Ubi-AppId", &self.app_id)
            .header("Ubi-RequestedPlatformType", "uplay")
            .header("Content-Type", "application/json")
            .header("Cache-Control", "private, no-cache, no-transform")
            .header("Pragma", "no-cache, no-transform")
            .header("Authorization", format!("steam t={ticket}"))
            .body(r#"{"rememberMe":true}"#)
            .send()
            .await?;
        let status = rsp.status();
        let body = rsp.text().await?;
        if !status.is_success() {
            return Err(AuthError::HttpStatus(status.as_u16(), short_message(&body)));
        }
        serde_json::from_str(&body).map_err(|e| AuthError::Http(format!("bad session response: {e}")))
    }

    /// Email, username and country; best effort — login still succeeds without them.
    async fn user_details(&self, s: &SessionResponse) -> Result<UserResponse, AuthError> {
        let rsp = self
            .client
            .get(format!("{}/v3/users/{}", self.base_url, s.user_id))
            .header("User-Agent", USER_AGENT)
            .header("Ubi-AppId", &self.app_id)
            .header("Ubi-SessionId", &s.session_id)
            .header("Authorization", format!("Ubi_v1 t={}", s.ticket))
            .send()
            .await?;
        let status = rsp.status();
        if !status.is_success() {
            return Err(AuthError::HttpStatus(status.as_u16(), String::new()));
        }
        Ok(rsp.json().await?)
    }
}

#[async_trait]
impl AuthProvider for UbiServicesAuth {
    async fn login_steam(&self, steam: &SteamTickets) -> Result<AccountSession, AuthError> {
        let ticket = steam.ticket.as_deref().ok_or(AuthError::MissingTicket)?;
        let s = self.create_session(ticket).await?;
        tracing::info!("UbiServices Steam login succeeded");

        let user = match self.user_details(&s).await {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(error = %e, "UbiServices user lookup failed; using session fields only");
                UserResponse::default()
            }
        };
        let display_name =
            if s.name_on_platform.is_empty() { user.name_on_platform.clone().unwrap_or_default() } else { s.name_on_platform.clone() };
        Ok(AccountSession {
            username: user.username.filter(|u| !u.is_empty()).unwrap_or_else(|| display_name.clone()),
            email: user.email.unwrap_or_default(),
            country: user.country.filter(|c| !c.is_empty()).or(s.client_ip_country).unwrap_or_default(),
            display_name,
            profile_id: s.profile_id,
            user_id: s.user_id,
            ticket: s.ticket,
            session_id: s.session_id,
            expiration: s.expiration,
            game_ticket: None,
        })
    }
}
