//! UbiServices sign-in: from the Steam ticket `UbisoftGameLauncher.exe` hands over in `game_start`
//! ([`AuthProvider`]), or directly with a Ubisoft account for non-Steam games ([`DirectAuth`]).
//!
//! Captured from the real `upc.exe` (see `docs/protocol.md`): `POST /v3/profiles/sessions` on
//! `public-ubiservices.ubi.com` under Ubisoft Connect's own application id ([`UBI_APP_ID_CONNECT`], even when starting
//! Siege), with `Authorization: steam t=<base64 of the raw `22.2` sub-message>`, `Ubi-RequestedPlatformType: uplay`
//! and body `{"rememberMe":true}`.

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

/// Direct Ubisoft account sign-in for games not launched through Steam: the Steam sign-in's endpoint and body, with
/// `Authorization: Basic base64(<email>:<password>)` (password), `ubi_2fa_v1 t=<2FA ticket>` plus `Ubi-2FaCode`
/// (2FA answer), `rm_v1 t=<rememberMeTicket>` (refresh) or `ubi_v1 t=<ticket>` (Ubisoft's web login, the only one
/// captured from the real launcher). A password sign-in on an account with 2FA answers 200 with a
/// `twoFactorAuthenticationTicket` instead of a `ticket` ([`LoginStep::TwoFactorRequired`]).
#[async_trait]
pub trait DirectAuth: Send + Sync {
    async fn login_password(&self, email: &str, password: &str) -> Result<LoginStep, AuthError>;
    async fn submit_two_factor(&self, challenge: &TwoFactorChallenge, code: &str) -> Result<DirectLogin, AuthError>;
    async fn refresh_remember_me(&self, remember_me_ticket: &str) -> Result<DirectLogin, AuthError>;
    /// Turn a UbiServices ticket signed in elsewhere (Ubisoft's web login page) into a session under our application
    /// id: `Authorization: ubi_v1 t=<ticket>`, body `{"rememberMe":<remember_me>}`, exactly as the real `upc.exe` does
    /// after `UplayWebCore`'s login form (where it sends `false`).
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

impl LoginStep {
    /// The finished sign-in, or `AuthError::Http(asked_for_2fa)` if UbiServices wants a 2FA code (again).
    fn done(self, asked_for_2fa: &str) -> Result<DirectLogin, AuthError> {
        match self {
            LoginStep::Done(login) => Ok(login),
            LoginStep::TwoFactorRequired(_) => Err(AuthError::Http(asked_for_2fa.into())),
        }
    }
}

pub struct UbiServicesAuth {
    client: reqwest::Client,
    base_url: String,
    app_id: String,
}

/// A `/v3/profiles/sessions` answer: a session, or (direct sign-in) a 2FA challenge, so every field is optional.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionResponse {
    ticket: Option<String>,
    two_factor_authentication_ticket: Option<String>,
    remember_me_ticket: Option<String>,
    profile_id: Option<String>,
    user_id: Option<String>,
    name_on_platform: Option<String>,
    session_id: Option<String>,
    expiration: Option<String>,
    client_ip_country: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct UserResponse {
    username: Option<String>,
    name_on_platform: Option<String>,
    email: Option<String>,
    country: Option<String>,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: Option<String>,
}

fn short_message(body: &str) -> String {
    let msg = serde_json::from_str::<ErrorBody>(body).ok().and_then(|b| b.message).unwrap_or_default();
    msg.chars().take(200).collect()
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.is_empty())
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

    /// `POST /v3/profiles/sessions` with the launcher's headers, the given `Authorization`, (for a 2FA answer)
    /// `Ubi-2FaCode`, and body `{"rememberMe":<remember_me>}`. Neither header value ever reaches an error or a log.
    async fn post_session(&self, authorization: String, two_factor_code: Option<&str>, remember_me: bool) -> Result<SessionResponse, AuthError> {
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
        let rsp = req.body(format!(r#"{{"rememberMe":{remember_me}}}"#)).send().await?;
        let status = rsp.status();
        let body = rsp.text().await?;
        if !status.is_success() {
            return Err(AuthError::HttpStatus(status.as_u16(), short_message(&body)));
        }
        serde_json::from_str(&body).map_err(|e| AuthError::Http(format!("bad session response: {e}")))
    }

    /// An authenticated `GET` on `path` (`Ubi_v1` ticket and session id).
    fn get(&self, path: &str, session_id: &str, ticket: &str) -> reqwest::RequestBuilder {
        self.client
            .get(format!("{}{path}", self.base_url))
            .header("User-Agent", USER_AGENT)
            .header("Ubi-AppId", &self.app_id)
            .header("Ubi-SessionId", session_id)
            .header("Authorization", format!("Ubi_v1 t={ticket}"))
    }

    /// The [`AccountSession`] for a created session, with the user's email, username and country filled in when they
    /// can be fetched (best effort: the sign-in still succeeds without them).
    async fn account_session(&self, s: SessionResponse) -> Result<AccountSession, AuthError> {
        let (Some(ticket), Some(profile_id), Some(user_id)) = (non_empty(s.ticket), non_empty(s.profile_id), non_empty(s.user_id))
        else {
            return Err(AuthError::Http("bad session response: no ticket/profileId/userId".into()));
        };
        let session_id = s.session_id.unwrap_or_default();
        let user = async {
            let rsp = self.get(&format!("/v3/users/{user_id}"), &session_id, &ticket).send().await?;
            if !rsp.status().is_success() {
                return Err(AuthError::HttpStatus(rsp.status().as_u16(), String::new()));
            }
            Ok::<UserResponse, AuthError>(rsp.json().await?)
        };
        let user = user.await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "UbiServices user lookup failed; using session fields only");
            UserResponse::default()
        });
        let display_name = non_empty(s.name_on_platform).or(user.name_on_platform).unwrap_or_default();
        Ok(AccountSession {
            username: non_empty(user.username).unwrap_or_else(|| display_name.clone()),
            email: user.email.unwrap_or_default(),
            country: non_empty(user.country).or(s.client_ip_country).unwrap_or_default(),
            display_name,
            profile_id,
            user_id,
            ticket,
            session_id,
            expiration: s.expiration,
            game_ticket: None,
            game_app_id: None,
        })
    }

    /// Post a direct (non-Steam) session request and turn the answer into the next [`LoginStep`].
    async fn direct_session(&self, authorization: String, two_factor_code: Option<&str>, remember_me: bool) -> Result<LoginStep, AuthError> {
        let mut r = self.post_session(authorization, two_factor_code, remember_me).await?;
        if r.ticket.as_deref().is_none_or(str::is_empty) {
            return match non_empty(r.two_factor_authentication_ticket) {
                Some(ticket) => Ok(LoginStep::TwoFactorRequired(TwoFactorChallenge { ticket })),
                None => Err(AuthError::Http("bad session response: neither a ticket nor a 2FA challenge".into())),
            };
        }
        let remember_me_ticket = non_empty(r.remember_me_ticket.take());
        Ok(LoginStep::Done(DirectLogin { session: self.account_session(r).await?, remember_me_ticket }))
    }
}

#[async_trait]
impl crate::profiles::ProfileLookup for UbiServicesAuth {
    async fn find_by_name(&self, session: &AccountSession, name: &str) -> Result<Option<crate::profiles::ProfileMatch>, AuthError> {
        let rsp = self
            .get("/v3/profiles", &session.session_id, &session.ticket)
            .query(&[("nameOnPlatform", name.trim()), ("platformType", "uplay")])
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
        let s = self.post_session(format!("steam t={ticket}"), None, true).await?;
        let session = self.account_session(s).await?;
        tracing::info!("UbiServices Steam login succeeded");
        Ok(session)
    }
}

#[async_trait]
impl DirectAuth for UbiServicesAuth {
    async fn login_password(&self, email: &str, password: &str) -> Result<LoginStep, AuthError> {
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{email}:{password}"));
        let step = self.direct_session(format!("Basic {basic}"), None, true).await?;
        match &step {
            LoginStep::Done(_) => tracing::info!("UbiServices password login succeeded"),
            LoginStep::TwoFactorRequired(_) => tracing::info!("UbiServices password login needs a 2FA code"),
        }
        Ok(step)
    }

    async fn submit_two_factor(&self, challenge: &TwoFactorChallenge, code: &str) -> Result<DirectLogin, AuthError> {
        let step = self.direct_session(format!("ubi_2fa_v1 t={}", challenge.ticket), Some(code.trim()), true).await?;
        let login = step.done("2FA code not accepted: asked for another one")?;
        tracing::info!("UbiServices 2FA login succeeded");
        Ok(login)
    }

    async fn refresh_remember_me(&self, remember_me_ticket: &str) -> Result<DirectLogin, AuthError> {
        let step = self.direct_session(format!("rm_v1 t={remember_me_ticket}"), None, true).await?;
        // Ubisoft wants a fresh interactive sign-in; there's nothing to answer the challenge with here.
        let login = step.done("remember-me refresh asked for 2FA; sign in again")?;
        tracing::info!("UbiServices session refreshed from the remember-me ticket");
        Ok(login)
    }

    async fn exchange_ubi_ticket(&self, ticket: &str, remember_me: bool) -> Result<DirectLogin, AuthError> {
        let step = self.direct_session(format!("ubi_v1 t={ticket}"), None, remember_me).await?;
        let login = step.done("ticket exchange asked for 2FA; sign in again")?;
        tracing::info!(remember_me, got_remember_me_ticket = login.remember_me_ticket.is_some(), "UbiServices ticket exchange succeeded");
        Ok(login)
    }
}
