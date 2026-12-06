//! Signing in through Ubisoft's own web login page, the way Ubisoft Connect does it.
//!
//! Captured from the real launcher (`docs/protocol.md`): `upc.exe` never sees the password, 2FA code or CAPTCHA.
//! `UplayWebCore` shows Ubisoft's web login form, and `upc.exe` only exchanges the UbiServices ticket it hands over
//! (`Authorization: ubi_v1 t=<ticket>`). `daisy-daemon login` does the same with a one-time WebView2 window
//! (`webview_login.rs`): it watches the page's own `POST /v3/profiles/sessions` answers and keeps the `ticket` and
//! `rememberMeTicket` from the one that signs in. This module is everything about that which doesn't need a window.

use std::fmt;

use serde::Deserialize;

use crate::proto::redact;

/// Ubisoft's account login page (verified live: email/password, 2FA and "Keep me signed in" all work in the window,
/// and the page's session answer carries a `rememberMeTicket`). Override with `DAISY_LOGIN_URL`.
pub const DEFAULT_LOGIN_URL: &str = "https://www.ubisoft.com/en-us/account/login";

/// Run in the page once it reaches `/ready`, as a fallback when no session answer was seen: the web app keeps its
/// sign-in in `localStorage`. The result comes back JSON-encoded (see [`capture_from_script_result`]).
pub const LOGIN_DATA_SCRIPT: &str =
    "(() => { try { return window.localStorage.getItem('PRODloginData'); } catch (e) { return null; } })()";

/// The login page to open: `DAISY_LOGIN_URL` if set, else [`DEFAULT_LOGIN_URL`].
pub fn login_url() -> String {
    crate::env_var("LOGIN_URL").filter(|u| !u.trim().is_empty()).unwrap_or_else(|| DEFAULT_LOGIN_URL.into())
}

/// What the web login gave us. At least one ticket is always present.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct WebLoginCapture {
    /// A UbiServices session ticket, to exchange with `ubi_v1` ([`crate::auth::DirectAuth::exchange_ubi_ticket`]).
    pub ticket: Option<String>,
    /// Present when the person ticked "Keep me signed in".
    pub remember_me_ticket: Option<String>,
    pub profile_id: Option<String>,
}

impl fmt::Debug for WebLoginCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebLoginCapture")
            .field("ticket", &self.ticket.as_deref().map(redact))
            .field("remember_me_ticket", &self.remember_me_ticket.as_deref().map(redact))
            .field("profile_id", &self.profile_id)
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionFields {
    #[serde(default)]
    ticket: Option<String>,
    #[serde(default)]
    remember_me_ticket: Option<String>,
    #[serde(default)]
    profile_id: Option<String>,
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// The sign-in in a `/v3/profiles/sessions` answer body (or the web app's stored login data, which has the same
/// field names). `None` unless it carries a ticket: a 2FA challenge (`ticket: null`) isn't a sign-in yet.
pub fn capture_from_session_json(body: &str) -> Option<WebLoginCapture> {
    let f: SessionFields = serde_json::from_str(body).ok()?;
    let capture = WebLoginCapture {
        ticket: non_empty(f.ticket),
        remember_me_ticket: non_empty(f.remember_me_ticket),
        profile_id: non_empty(f.profile_id),
    };
    (capture.ticket.is_some() || capture.remember_me_ticket.is_some()).then_some(capture)
}

/// The result of running [`LOGIN_DATA_SCRIPT`]: WebView2 hands back the script's value JSON-encoded, so a stored
/// string arrives as a JSON string literal holding JSON (`"{\"ticket\":…}"`), and nothing stored as `null`.
pub fn capture_from_script_result(result_json: &str) -> Option<WebLoginCapture> {
    let inner: Option<String> = serde_json::from_str(result_json).ok()?;
    capture_from_session_json(&inner?)
}

/// `(scheme, host, path)` of an absolute URL, lower-casing scheme and host; the path has no query or fragment.
fn split_url(url: &str) -> Option<(String, String, &str)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    // Drop any user info and port.
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default();
    Some((scheme.to_ascii_lowercase(), host.to_ascii_lowercase(), path))
}

fn is_ubisoft_host(host: &str) -> bool {
    ["ubi.com", "ubisoft.com"].iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Whether a response is a sign-in answer worth reading: an https `POST …/v3/profiles/sessions` on a Ubisoft host,
/// answered with 200.
pub fn is_session_response(uri: &str, method: &str, status: i32) -> bool {
    if status != 200 || !method.eq_ignore_ascii_case("POST") {
        return false;
    }
    match split_url(uri) {
        Some((scheme, host, path)) => {
            scheme == "https" && is_ubisoft_host(&host) && path.trim_end_matches('/').eq_ignore_ascii_case("/v3/profiles/sessions")
        }
        None => false,
    }
}

/// Whether the page has reached the post-login page (`https://connect.ubisoft.com/ready…`).
pub fn is_login_finished_url(url: &str) -> bool {
    match split_url(url) {
        Some((scheme, host, path)) => scheme == "https" && host == "connect.ubisoft.com" && path.to_ascii_lowercase().starts_with("/ready"),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_url_is_ubisofts_account_login() {
        assert_eq!(DEFAULT_LOGIN_URL, "https://www.ubisoft.com/en-us/account/login");
    }

    #[test]
    fn url_matching() {
        assert!(is_session_response("https://public-ubiservices.ubi.com/v3/profiles/sessions", "POST", 200));
        assert!(is_session_response("https://public-ubiservices.ubi.com/v3/profiles/sessions/?x=1", "post", 200));
        assert!(!is_session_response("https://public-ubiservices.ubi.com/v3/profiles/sessions", "GET", 200));
        assert!(!is_session_response("https://public-ubiservices.ubi.com/v3/profiles/sessions", "POST", 401));
        assert!(!is_session_response("https://public-ubiservices.ubi.com/v3/profiles/me", "POST", 200));
        assert!(!is_session_response("http://public-ubiservices.ubi.com/v3/profiles/sessions", "POST", 200), "https only");
        assert!(!is_session_response("https://evil.example/v3/profiles/sessions", "POST", 200), "Ubisoft hosts only");
        assert!(!is_session_response("https://ubi.com.evil.example/v3/profiles/sessions", "POST", 200));
        assert!(!is_session_response("https://x@evil.example/v3/profiles/sessions", "POST", 200));
        assert!(is_login_finished_url("https://connect.ubisoft.com/ready"));
        assert!(is_login_finished_url("https://connect.ubisoft.com/ready?foo=bar"));
        assert!(!is_login_finished_url("https://connect.ubisoft.com/login?nextUrl=https%3A%2F%2Fconnect.ubisoft.com%2Fready"));
        assert!(!is_login_finished_url("https://evil.example/ready"));
        assert!(!is_login_finished_url("not a url"));
    }

    #[test]
    fn captures_only_a_real_sign_in() {
        let c = capture_from_session_json(r#"{"ticket":"T","rememberMeTicket":"RM","profileId":"p","x":[1]}"#).unwrap();
        assert_eq!(c, WebLoginCapture { ticket: Some("T".into()), remember_me_ticket: Some("RM".into()), profile_id: Some("p".into()) });
        let c = capture_from_session_json(r#"{"ticket":"T","rememberMeTicket":null}"#).unwrap();
        assert_eq!((c.ticket.as_deref(), c.remember_me_ticket), (Some("T"), None));
        // A 2FA challenge, an empty ticket, or something that isn't JSON: no sign-in yet.
        assert_eq!(capture_from_session_json(r#"{"ticket":null,"twoFactorAuthenticationTicket":"2FA"}"#), None);
        assert_eq!(capture_from_session_json(r#"{"ticket":"  "}"#), None);
        assert_eq!(capture_from_session_json("<html>"), None);
    }

    #[test]
    fn script_results_are_double_encoded() {
        let stored = r#"{"ticket":"T","rememberMeTicket":"RM","sessionId":"s"}"#;
        let result = serde_json::to_string(stored).unwrap();
        assert_eq!(capture_from_script_result(&result).unwrap().remember_me_ticket.as_deref(), Some("RM"));
        assert_eq!(capture_from_script_result("null"), None);
        assert_eq!(capture_from_script_result(r#""not json""#), None);
        assert_eq!(capture_from_script_result("garbage"), None);
    }

    #[test]
    fn debug_redacts() {
        let c = WebLoginCapture { ticket: Some("TICKET_SECRET".into()), remember_me_ticket: Some("RM_SECRET".into()), profile_id: None };
        let s = format!("{c:?}");
        assert!(!s.contains("TICKET_SECRET") && !s.contains("RM_SECRET"), "{s}");
    }
}
