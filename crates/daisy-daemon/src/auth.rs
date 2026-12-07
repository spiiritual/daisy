//! UbiServices sign-in: from the Steam ticket `UbisoftGameLauncher.exe` hands over in `game_start`
//! ([`AuthProvider`]), or directly with a Ubisoft account for non-Steam games ([`DirectAuth`]).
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
    /// The game's UbiServices app id from demux's owned-games list (`InitRsp.22`), once fetched.
    pub game_app_id: Option<String>,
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
            .field("game_app_id", &self.game_app_id)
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

/// Direct Ubisoft account sign-in (email/password, 2FA, remember-me refresh), for games not launched through Steam.
///
/// Same endpoint as the Steam sign-in (`POST /v3/profiles/sessions`, body `{"rememberMe":true}`), different
/// `Authorization` scheme:
///
/// - password: `Basic base64(<email>:<password>)`;
/// - 2FA answer: `ubi_2fa_v1 t=<twoFactorAuthenticationTicket>` plus `Ubi-2FaCode: <code>`;
/// - refresh: `rm_v1 t=<rememberMeTicket>`;
/// - a ticket from Ubisoft's web login: `ubi_v1 t=<ticket>` (the only one of these captured from the real launcher).
///
/// A password sign-in on an account with 2FA answers 200 with no `ticket` and a `twoFactorAuthenticationTicket`
/// instead ([`LoginStep::TwoFactorRequired`]). Only `ubi_v1` is captured from the real launcher (`upc.exe` after
/// `UplayWebCore`'s web login form); the others are the schemes UbiServices clients use in the wild.
#[async_trait]
pub trait DirectAuth: Send + Sync {
    async fn login_password(&self, email: &str, password: &str) -> Result<LoginStep, AuthError>;
    async fn submit_two_factor(&self, challenge: &TwoFactorChallenge, code: &str) -> Result<DirectLogin, AuthError>;
    async fn refresh_remember_me(&self, remember_me_ticket: &str) -> Result<DirectLogin, AuthError>;
    /// Turn a UbiServices ticket signed in elsewhere (Ubisoft's web login page) into a session under our application
    /// id: `Authorization: ubi_v1 t=<ticket>`, body `{"rememberMe":<remember_me>}`. This is exactly what the real
    /// `upc.exe` sends after `UplayWebCore`'s login form (captured, see `docs/protocol.md`; it sends `false`).
    async fn exchange_ubi_ticket(&self, ticket: &str, remember_me: bool) -> Result<DirectLogin, AuthError>;
}

/// A finished direct sign-in: the session plus the long-lived ticket that refreshes it without the password.
#[derive(Clone)]
pub struct DirectLogin {
    pub session: AccountSession,
    /// `rememberMeTicket`; `None` if UbiServices didn't send one (the account then can't be refreshed later).
    pub remember_me_ticket: Option<String>,
}

impl fmt::Debug for DirectLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectLogin")
            .field("session", &self.session)
            .field("remember_me_ticket", &self.remember_me_ticket.as_deref().map(redact))
            .finish()
    }
}

/// Opaque proof that the password was right; answer it with the user's 2FA code.
#[derive(Clone)]
pub struct TwoFactorChallenge {
    ticket: String,
}

impl TwoFactorChallenge {
    /// For fakes in tests: a challenge carrying `ticket`.
    pub fn new(ticket: impl Into<String>) -> Self {
        Self { ticket: ticket.into() }
    }
}

impl fmt::Debug for TwoFactorChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoFactorChallenge").field("ticket", &redact(&self.ticket)).finish()
    }
}

#[derive(Debug)]
// Returned once per sign-in and matched at once: boxing the session would buy nothing.
#[allow(clippy::large_enum_variant)]
pub enum LoginStep {
    Done(DirectLogin),
    TwoFactorRequired(TwoFactorChallenge),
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

/// A direct sign-in answer: either a session or a 2FA challenge, so every field is optional.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DirectSessionResponse {
    #[serde(default)]
    ticket: Option<String>,
    #[serde(default)]
    two_factor_authentication_ticket: Option<String>,
    #[serde(default)]
    remember_me_ticket: Option<String>,
    #[serde(default)]
    profile_id: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    name_on_platform: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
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
        let body = self.post_session(format!("steam t={ticket}"), None, true).await?;
        serde_json::from_str(&body).map_err(|e| AuthError::Http(format!("bad session response: {e}")))
    }

    /// `POST /v3/profiles/sessions` with the launcher's headers, the given `Authorization`, (for a 2FA answer)
    /// `Ubi-2FaCode`, and body `{"rememberMe":<remember_me>}`; the raw success body. Neither header value ever
    /// reaches an error or a log.
    async fn post_session(&self, authorization: String, two_factor_code: Option<&str>, remember_me: bool) -> Result<String, AuthError> {
        let mut req = self
            .client
            .post(format!("{}/v3/profiles/sessions", self.base_url))
            .header("User-Agent", USER_AGENT)
            .header("Ubi-AppId", &self.app_id)
            .header("Ubi-RequestedPlatformType", "uplay")
            .header("Content-Type", "application/json")
            .header("Cache-Control", "private, no-cache, no-transform")
            .header("Pragma", "no-cache, no-transform")
            .header("Authorization", authorization);
        if let Some(code) = two_factor_code {
            req = req.header("Ubi-2FaCode", code);
        }
        let body = if remember_me { r#"{"rememberMe":true}"# } else { r#"{"rememberMe":false}"# };
        let rsp = req.body(body).send().await?;
        let status = rsp.status();
        let body = rsp.text().await?;
        if !status.is_success() {
            return Err(AuthError::HttpStatus(status.as_u16(), short_message(&body)));
        }
        Ok(body)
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

    /// The [`AccountSession`] for a created session, with the user details filled in when they can be fetched.
    async fn account_session(&self, s: SessionResponse) -> AccountSession {
        let user = match self.user_details(&s).await {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(error = %e, "UbiServices user lookup failed; using session fields only");
                UserResponse::default()
            }
        };
        let display_name =
            if s.name_on_platform.is_empty() { user.name_on_platform.clone().unwrap_or_default() } else { s.name_on_platform.clone() };
        AccountSession {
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
            game_app_id: None,
        }
    }

    /// Post a direct (non-Steam) session request and turn the answer into the next [`LoginStep`].
    async fn direct_session(&self, authorization: String, two_factor_code: Option<&str>) -> Result<LoginStep, AuthError> {
        self.direct_session_with(authorization, two_factor_code, true).await
    }

    async fn direct_session_with(
        &self,
        authorization: String,
        two_factor_code: Option<&str>,
        remember_me: bool,
    ) -> Result<LoginStep, AuthError> {
        let body = self.post_session(authorization, two_factor_code, remember_me).await?;
        let r: DirectSessionResponse =
            serde_json::from_str(&body).map_err(|e| AuthError::Http(format!("bad session response: {e}")))?;
        let remember_me_ticket = r.remember_me_ticket.filter(|t| !t.is_empty());
        match r.ticket.filter(|t| !t.is_empty()) {
            Some(ticket) => {
                let (Some(profile_id), Some(user_id)) =
                    (r.profile_id.filter(|p| !p.is_empty()), r.user_id.filter(|u| !u.is_empty()))
                else {
                    return Err(AuthError::Http("bad session response: no profileId/userId".into()));
                };
                let s = SessionResponse {
                    ticket,
                    profile_id,
                    user_id,
                    name_on_platform: r.name_on_platform.unwrap_or_default(),
                    session_id: r.session_id.unwrap_or_default(),
                    expiration: r.expiration,
                    client_ip_country: r.client_ip_country,
                };
                Ok(LoginStep::Done(DirectLogin { session: self.account_session(s).await, remember_me_ticket }))
            }
            None => match r.two_factor_authentication_ticket.filter(|t| !t.is_empty()) {
                Some(t) => Ok(LoginStep::TwoFactorRequired(TwoFactorChallenge { ticket: t })),
                None => Err(AuthError::Http("bad session response: neither a ticket nor a 2FA challenge".into())),
            },
        }
    }
}

#[async_trait]
impl crate::profiles::ProfileLookup for UbiServicesAuth {
    async fn find_by_name(&self, session: &AccountSession, name: &str) -> Result<Option<crate::profiles::ProfileMatch>, AuthError> {
        let rsp = self
            .client
            .get(format!("{}/v3/profiles", self.base_url))
            .query(&[("nameOnPlatform", name.trim()), ("platformType", "uplay")])
            .header("User-Agent", USER_AGENT)
            .header("Ubi-AppId", &self.app_id)
            .header("Ubi-SessionId", &session.session_id)
            .header("Authorization", format!("Ubi_v1 t={}", session.ticket))
            .send()
            .await?;
        let status = rsp.status();
        let body = rsp.text().await?;
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(AuthError::HttpStatus(status.as_u16(), short_message(&body)));
        }
        Ok(crate::profiles::parse_profiles(&body, name))
    }
}

#[async_trait]
impl AuthProvider for UbiServicesAuth {
    async fn login_steam(&self, steam: &SteamTickets) -> Result<AccountSession, AuthError> {
        let ticket = steam.ticket.as_deref().ok_or(AuthError::MissingTicket)?;
        let s = self.create_session(ticket).await?;
        tracing::info!("UbiServices Steam login succeeded");
        Ok(self.account_session(s).await)
    }
}

#[async_trait]
impl DirectAuth for UbiServicesAuth {
    async fn login_password(&self, email: &str, password: &str) -> Result<LoginStep, AuthError> {
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{email}:{password}"));
        let step = self.direct_session(format!("Basic {basic}"), None).await?;
        match &step {
            LoginStep::Done(_) => tracing::info!("UbiServices password login succeeded"),
            LoginStep::TwoFactorRequired(_) => tracing::info!("UbiServices password login needs a 2FA code"),
        }
        Ok(step)
    }

    async fn submit_two_factor(&self, challenge: &TwoFactorChallenge, code: &str) -> Result<DirectLogin, AuthError> {
        let code = code.trim();
        match self.direct_session(format!("ubi_2fa_v1 t={}", challenge.ticket), Some(code)).await? {
            LoginStep::Done(login) => {
                tracing::info!("UbiServices 2FA login succeeded");
                Ok(login)
            }
            LoginStep::TwoFactorRequired(_) => Err(AuthError::Http("2FA code not accepted: asked for another one".into())),
        }
    }

    async fn refresh_remember_me(&self, remember_me_ticket: &str) -> Result<DirectLogin, AuthError> {
        match self.direct_session(format!("rm_v1 t={remember_me_ticket}"), None).await? {
            LoginStep::Done(login) => {
                tracing::info!("UbiServices session refreshed from the remember-me ticket");
                Ok(login)
            }
            // Ubisoft wants a fresh interactive sign-in; there's nothing to answer the challenge with here.
            LoginStep::TwoFactorRequired(_) => Err(AuthError::Http("remember-me refresh asked for 2FA; sign in again".into())),
        }
    }

    async fn exchange_ubi_ticket(&self, ticket: &str, remember_me: bool) -> Result<DirectLogin, AuthError> {
        match self.direct_session_with(format!("ubi_v1 t={ticket}"), None, remember_me).await? {
            LoginStep::Done(login) => {
                tracing::info!(remember_me, got_remember_me_ticket = login.remember_me_ticket.is_some(), "UbiServices ticket exchange succeeded");
                Ok(login)
            }
            LoginStep::TwoFactorRequired(_) => Err(AuthError::Http("ticket exchange asked for 2FA; sign in again".into())),
        }
    }
}
