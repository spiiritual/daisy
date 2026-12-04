//! UbiServices sign-in from the Steam tickets `UbisoftGameLauncher.exe` hands over in `game_start`.
//!
//! Confirmed from the real launcher's own log: Steam-ticket login is `POST /v3/profiles/sessions`
//! on `public-ubiservices.ubi.com` (a 401 there means `AccountsNotLinked`). The `Ubi-AppId` must be
//! the **game's** UbiServices application id ([`ubi_app_id_for_product`]), not Ubisoft Connect's:
//! the Steam ticket is minted for the game's Steam app, and UbiServices validates it against the
//! Steam app its application id maps to (the launcher's id gets `401 Steam ticket is invalid`).
//! We send `steam t=<ticket>` and try the handshake's tickets in turn (`22.9`, then `22.7`, then
//! `22.2`) while the server answers 401; see `docs/protocol.md`.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use crate::proto::{redact, SteamBlock};

pub const UBISERVICES_URL: &str = "https://public-ubiservices.ubi.com";
/// Ubisoft Connect PC's UbiServices application id (the launcher reports metrics under it).
pub const UBI_APP_ID_CONNECT: &str = "f68a4bb5-608a-4ff2-8123-be8ef797e0a6";
/// Rainbow Six Siege's UbiServices application id (the real launcher hands it to the game in `InitRsp.22.1`).
pub const UBI_APP_ID_SIEGE: &str = "e3d5ea9e-50bd-43b7-88bf-39794f4e3d40";

/// The UbiServices application id to sign in under for `product_id`; Ubisoft Connect's for unknown products.
pub fn ubi_app_id_for_product(product_id: u32) -> &'static str {
    match product_id {
        crate::proto::SIEGE_PRODUCT_ID => UBI_APP_ID_SIEGE,
        _ => UBI_APP_ID_CONNECT,
    }
}

/// The Steam tickets from the `game_start` handshake (`22.2`, `22.7`, `22.9`).
#[derive(Clone, Default)]
pub struct SteamTickets {
    pub steam_id: String,
    pub app_id: u32,
    /// `22.2.5`, hex-encoded.
    pub auth_ticket_22_2: Option<String>,
    /// `22.7.2`, base64 as sent.
    pub b64_ticket_22_7: Option<String>,
    /// `22.9`, hex as sent.
    pub session_ticket_22_9: Option<String>,
}

impl fmt::Debug for SteamTickets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = |o: &Option<String>| o.as_deref().map(redact);
        f.debug_struct("SteamTickets")
            .field("steam_id", &self.steam_id)
            .field("app_id", &self.app_id)
            .field("auth_ticket_22_2", &r(&self.auth_ticket_22_2))
            .field("b64_ticket_22_7", &r(&self.b64_ticket_22_7))
            .field("session_ticket_22_9", &r(&self.session_ticket_22_9))
            .finish()
    }
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl From<&SteamBlock> for SteamTickets {
    fn from(b: &SteamBlock) -> Self {
        let nonempty = |s: Option<String>| s.filter(|s| !s.is_empty());
        Self {
            steam_id: b.steam_id.clone().or_else(|| b.steam_id_2.clone()).unwrap_or_default(),
            app_id: b.app_id.unwrap_or(0),
            auth_ticket_22_2: nonempty(b.auth_blob.as_ref().and_then(|a| a.data.as_deref()).map(to_hex)),
            b64_ticket_22_7: nonempty(b.ticket_b64.as_ref().and_then(|t| t.ticket.clone())),
            session_ticket_22_9: nonempty(b.session_ticket_hex.clone()),
        }
    }
}

impl SteamTickets {
    /// Tickets to try, most likely first, labelled for logs.
    fn candidates(&self) -> Vec<(&'static str, &str)> {
        [
            ("22.9 session ticket", &self.session_ticket_22_9),
            ("22.7 base64 ticket", &self.b64_ticket_22_7),
            ("22.2 auth blob", &self.auth_ticket_22_2),
        ]
        .into_iter()
        .filter_map(|(name, t)| t.as_deref().map(|t| (name, t)))
        .collect()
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

    /// Production UbiServices under `product_id`'s application id.
    pub fn production(product_id: u32) -> Self {
        Self::new(UBISERVICES_URL, ubi_app_id_for_product(product_id))
    }

    async fn create_session(&self, ticket: &str) -> Result<SessionResponse, AuthError> {
        let rsp = self
            .client
            .post(format!("{}/v3/profiles/sessions", self.base_url))
            .header("Ubi-AppId", &self.app_id)
            .header("Ubi-RequestedPlatformType", "uplay")
            .header("Authorization", format!("steam t={ticket}"))
            .json(&serde_json::json!({}))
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
        let candidates = steam.candidates();
        if candidates.is_empty() {
            return Err(AuthError::MissingTicket);
        }
        let mut last = None;
        let mut session = None;
        for (name, ticket) in candidates {
            match self.create_session(ticket).await {
                Ok(s) => {
                    tracing::info!(ticket = name, "UbiServices Steam login succeeded");
                    session = Some(s);
                    break;
                }
                Err(AuthError::HttpStatus(401, msg)) => {
                    tracing::warn!(ticket = name, %msg, "UbiServices rejected Steam ticket (401); trying next");
                    last = Some(AuthError::HttpStatus(401, msg));
                }
                Err(e) => return Err(e),
            }
        }
        let Some(s) = session else {
            return Err(last.unwrap_or(AuthError::MissingTicket));
        };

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
        })
    }
}
