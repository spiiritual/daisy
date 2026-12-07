//! Finding a Ubisoft player by name, for "Add friend": UbiServices `GET /v3/profiles?nameOnPlatform=<name>&platformType=uplay`
//! (`Authorization: Ubi_v1 t=<ticket>`, `Ubi-SessionId`, `Ubi-AppId`), answered with
//! `{"profiles": [{"profileId", "userId", "platformType", "idOnPlatform", "nameOnPlatform"}, …]}`.
//!
//! Behind [`ProfileLookup`] so the control pipe's `AddFriend` can be tested without the network; production is
//! [`crate::auth::UbiServicesAuth`].

use async_trait::async_trait;
use serde::Deserialize;

use crate::auth::{AccountSession, AuthError};

/// A player found by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileMatch {
    pub profile_id: String,
    pub name_on_platform: String,
}

#[async_trait]
pub trait ProfileLookup: Send + Sync {
    /// The Ubisoft (`uplay`) profile called `name`, signed in as `session`; `Ok(None)` if there is none.
    async fn find_by_name(&self, session: &AccountSession, name: &str) -> Result<Option<ProfileMatch>, AuthError>;
}

#[derive(Deserialize)]
struct ProfilesBody {
    #[serde(default)]
    profiles: Vec<ProfileEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProfileEntry {
    #[serde(default)]
    profile_id: String,
    #[serde(default)]
    platform_type: String,
    #[serde(default)]
    name_on_platform: String,
}

/// The `uplay` profile in a `/v3/profiles` answer, preferring an exact (case-insensitive) name match. `None` if the
/// body holds no usable `uplay` profile or isn't the expected JSON.
pub fn parse_profiles(body: &str, name: &str) -> Option<ProfileMatch> {
    let b: ProfilesBody = serde_json::from_str(body).ok()?;
    let uplay = || b.profiles.iter().filter(|p| !p.profile_id.is_empty() && (p.platform_type.is_empty() || p.platform_type == "uplay"));
    let p = uplay().find(|p| p.name_on_platform.eq_ignore_ascii_case(name.trim())).or_else(|| uplay().next())?;
    Some(ProfileMatch { profile_id: p.profile_id.clone(), name_on_platform: p.name_on_platform.clone() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_uplay_profile_with_the_name() {
        let body = r#"{"profiles":[
            {"profileId":"psn-1","userId":"u","platformType":"psn","idOnPlatform":"x","nameOnPlatform":"Kestrel_9"},
            {"profileId":"p-2","userId":"u2","platformType":"uplay","idOnPlatform":"p-2","nameOnPlatform":"kestrel_9x"},
            {"profileId":"p-1","userId":"u1","platformType":"uplay","idOnPlatform":"p-1","nameOnPlatform":"Kestrel_9"}]}"#;
        assert_eq!(parse_profiles(body, " kestrel_9 "), Some(ProfileMatch { profile_id: "p-1".into(), name_on_platform: "Kestrel_9".into() }));
        // No exact match: the first uplay one.
        assert_eq!(parse_profiles(body, "other").unwrap().profile_id, "p-2");
    }

    #[test]
    fn nothing_usable_is_none() {
        assert_eq!(parse_profiles(r#"{"profiles":[]}"#, "x"), None);
        assert_eq!(parse_profiles(r#"{}"#, "x"), None);
        assert_eq!(parse_profiles("not json", "x"), None);
        assert_eq!(parse_profiles(r#"{"profiles":[{"profileId":"a","platformType":"psn","nameOnPlatform":"x"}]}"#, "x"), None);
    }
}
