//! Friends' avatars for `AvatarReq` (`10`): fetched from Ubisoft's public avatar CDN, decoded, resized,
//! and handed back as the raw pixels `AvatarRsp.2` carries (straight-alpha BGRA, rows top to bottom).

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use image::imageops::FilterType;
use image::{ImageReader, Limits};
use tokio::sync::OnceCell;

use crate::handler::{AvatarData, AvatarProvider};

/// Ubisoft's public avatar CDN; `<base>/<profile id>/default_256_256.png` needs no authentication.
pub const AVATAR_CDN_URL: &str = "https://ubisoft-avatars.akamaized.net";

/// Largest image download accepted (real avatars are tens of KB).
const MAX_DOWNLOAD: usize = 2 * 1024 * 1024;
/// Largest decoded image accepted, per side.
const MAX_SIDE: u32 = 2048;

/// Side in pixels for an `AvatarReq.3` size enum: 1 = 64, 2 = 128 (the only one Siege was seen to
/// ask for: 65,536 bytes), 3 = 256. Anything else is unknown.
pub fn avatar_side(size: u32) -> Option<u32> {
    match size {
        1 => Some(64),
        2 => Some(128),
        3 => Some(256),
        _ => None,
    }
}

/// Ubisoft profile ids are UUIDs; accept only ASCII alphanumerics and `-` so the id is safe in a URL path.
pub fn valid_profile_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Why one fetch produced no avatar.
#[derive(Debug)]
enum FetchError {
    /// Won't change on retry (404, undecodable image): remembered for the session.
    Permanent(String),
    /// Network trouble or a server error: the next request tries again.
    Transient(String),
}

/// Per `(profile id, side)`: the avatar, or `None` if it permanently doesn't exist. A `OnceCell`
/// shares one download between concurrent requests for the same avatar.
type Slot = Arc<OnceCell<Option<Arc<Vec<u8>>>>>;

pub struct CdnAvatarProvider {
    client: reqwest::Client,
    base_url: String,
    cache: Mutex<HashMap<(String, u32), Slot>>,
}

impl CdnAvatarProvider {
    /// `base_url` without a trailing slash, e.g. [`AVATAR_CDN_URL`] or a local mock server.
    pub fn new(base_url: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_default();
        Self { client, base_url: base_url.into().trim_end_matches('/').to_string(), cache: Mutex::new(HashMap::new()) }
    }

    async fn fetch(&self, profile_id: &str, side: u32) -> Result<Vec<u8>, FetchError> {
        let url = format!("{}/{profile_id}/default_256_256.png", self.base_url);
        let mut rsp = self.client.get(&url).send().await.map_err(|e| FetchError::Transient(e.without_url().to_string()))?;
        let status = rsp.status();
        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(FetchError::Transient(format!("HTTP {status}")));
        }
        if !status.is_success() {
            return Err(FetchError::Permanent(format!("HTTP {status}")));
        }
        let mut body = Vec::new();
        while let Some(chunk) = rsp.chunk().await.map_err(|e| FetchError::Transient(e.without_url().to_string()))? {
            if body.len() + chunk.len() > MAX_DOWNLOAD {
                return Err(FetchError::Permanent(format!("image larger than {MAX_DOWNLOAD} bytes")));
            }
            body.extend_from_slice(&chunk);
        }
        tokio::task::spawn_blocking(move || to_bgra(&body, side))
            .await
            .map_err(|e| FetchError::Transient(e.to_string()))?
            .map_err(FetchError::Permanent)
    }
}

/// Decode a PNG/JPEG, resize it to `side`×`side`, and lay it out as straight-alpha BGRA.
pub fn to_bgra(encoded: &[u8], side: u32) -> Result<Vec<u8>, String> {
    let mut reader = ImageReader::new(Cursor::new(encoded)).with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    reader.limits(limits);
    let img = reader.decode().map_err(|e| e.to_string())?.into_rgba8();
    let img = if img.dimensions() == (side, side) {
        img
    } else {
        image::imageops::resize(&img, side, side, FilterType::Triangle)
    };
    let mut px = img.into_raw();
    for p in px.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    Ok(px)
}

#[async_trait]
impl AvatarProvider for CdnAvatarProvider {
    async fn get_avatar(&self, profile_id: &str, size: u32) -> Option<AvatarData> {
        let Some(side) = avatar_side(size) else {
            tracing::warn!(size, "AvatarReq: unknown size enum");
            return None;
        };
        if !valid_profile_id(profile_id) {
            tracing::warn!(len = profile_id.len(), "AvatarReq: malformed profile id");
            return None;
        }
        let slot: Slot = self.cache.lock().unwrap().entry((profile_id.to_string(), side)).or_default().clone();
        let cached = slot
            .get_or_try_init(|| async {
                match self.fetch(profile_id, side).await {
                    Ok(px) => Ok(Some(Arc::new(px))),
                    Err(FetchError::Permanent(e)) => {
                        tracing::info!(profile = %profile_id, error = %e, "no avatar");
                        Ok(None)
                    }
                    Err(FetchError::Transient(e)) => {
                        tracing::warn!(profile = %profile_id, error = %e, "avatar download failed");
                        Err(())
                    }
                }
            })
            .await
            .ok()?;
        cached.as_ref().map(|px| AvatarData { pixels: px.as_ref().clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_ids() {
        assert_eq!((avatar_side(1), avatar_side(2), avatar_side(3), avatar_side(0)), (Some(64), Some(128), Some(256), None));
        assert!(valid_profile_id("0f0e0d0c-0000-4000-8000-0123456789ab"));
        for bad in ["", "../x", "a/b", "a?b", "a b", "é", "%2e%2e", &"a".repeat(65)] {
            assert!(!valid_profile_id(bad), "{bad:?}");
        }
    }
}
