use std::io::Cursor;
use std::sync::{Arc, Mutex};

use image::{ImageFormat, Rgba, RgbaImage};
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use daisy_daemon::auth::{AccountSession, AuthError, AuthProvider, SteamTickets};
use daisy_daemon::avatars::CdnAvatarProvider;
use daisy_daemon::framing::{read_frame, write_frame};
use daisy_daemon::handler::{handle_ipc, AppState, AvatarProvider};
use daisy_daemon::proto::{AvatarReq, AvatarReqBody, IpcReq, IpcRsp};

/// Synthetic, not a real profile.
const PROFILE: &str = "00000000-1111-4222-8333-444444444444";

type Responder = Arc<dyn Fn(usize) -> (u16, &'static str, Vec<u8>) + Send + Sync>;

/// Minimal HTTP/1.1 mock: one request per connection; records each request path.
async fn mock(respond: Responder) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (seen, respond) = (seen2.clone(), respond.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let path = head.split(' ').nth(1).unwrap().to_string();
                let idx = {
                    let mut s = seen.lock().unwrap();
                    s.push(path);
                    s.len() - 1
                };
                let (status, ctype, body) = respond(idx);
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(head.as_bytes()).await.unwrap();
                sock.write_all(&body).await.unwrap();
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), seen)
}

fn encode(img: &RgbaImage, format: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    if format == ImageFormat::Jpeg {
        image::DynamicImage::ImageRgba8(img.clone()).into_rgb8().write_to(&mut out, format).unwrap();
    } else {
        img.write_to(&mut out, format).unwrap();
    }
    out.into_inner()
}

fn serve(status: u16, body: Vec<u8>) -> Responder {
    Arc::new(move |_| (status, "image/png", body.clone()))
}

/// A flat colour with every channel distinct, so a swapped channel order shows.
const R: u8 = 10;
const G: u8 = 20;
const B: u8 = 30;
const A: u8 = 200;

fn flat_png(side: u32) -> Vec<u8> {
    encode(&RgbaImage::from_pixel(side, side, Rgba([R, G, B, A])), ImageFormat::Png)
}

#[tokio::test]
async fn fetches_decodes_resizes_and_caches_avatar() {
    let (url, seen) = mock(serve(200, flat_png(32))).await;
    let cdn = CdnAvatarProvider::new(url);
    let px = cdn.get_avatar(PROFILE, 2).await.expect("avatar").pixels;
    assert_eq!(px.len(), 128 * 128 * 4);
    assert!(px.as_chunks::<4>().0.iter().all(|p| p == &[B, G, R, A]), "straight-alpha BGRA, got {:?}", &px[..4]);

    let again = cdn.get_avatar(PROFILE, 2).await.expect("cached avatar").pixels;
    assert_eq!(again, px);
    assert_eq!(*seen.lock().unwrap(), vec![format!("/{PROFILE}/default_256_256.png")], "second call is served from cache");

    assert_eq!(cdn.get_avatar(PROFILE, 1).await.unwrap().pixels.len(), 64 * 64 * 4);
    assert_eq!(cdn.get_avatar(PROFILE, 3).await.unwrap().pixels.len(), 256 * 256 * 4);
}

#[tokio::test]
async fn rows_run_top_to_bottom() {
    // 256×256 needs no resize for size 3: top half opaque red, bottom half half-transparent blue.
    let img = RgbaImage::from_fn(256, 256, |_, y| if y < 128 { Rgba([255, 0, 0, 255]) } else { Rgba([0, 0, 255, 128]) });
    let (url, _) = mock(serve(200, encode(&img, ImageFormat::Png))).await;
    let px = CdnAvatarProvider::new(url).get_avatar(PROFILE, 3).await.unwrap().pixels;
    assert_eq!(&px[..4], &[0, 0, 255, 255], "first pixel: top-left, red as BGRA");
    assert_eq!(&px[px.len() - 4..], &[255, 0, 0, 128], "last pixel: bottom-right, blue as BGRA, alpha not premultiplied");
}

#[tokio::test]
async fn decodes_jpeg() {
    let img = RgbaImage::from_pixel(16, 16, Rgba([128, 128, 128, 255]));
    let (url, _) = mock(Arc::new(move |_| (200, "image/jpeg", encode(&img, ImageFormat::Jpeg)))).await;
    let px = CdnAvatarProvider::new(url).get_avatar(PROFILE, 2).await.unwrap().pixels;
    assert_eq!(px.len(), 128 * 128 * 4);
    assert!(px.as_chunks::<4>().0.iter().all(|p| p[3] == 255 && p[..3].iter().all(|&c| c.abs_diff(128) <= 3)));
}

#[tokio::test]
async fn missing_or_undecodable_avatars_are_none_and_remembered() {
    for (status, body) in [(404, &b"not found"[..]), (200, b"definitely not a png")] {
        let (url, seen) = mock(serve(status, body.to_vec())).await;
        let cdn = CdnAvatarProvider::new(url);
        assert!(cdn.get_avatar(PROFILE, 2).await.is_none());
        assert!(cdn.get_avatar(PROFILE, 2).await.is_none());
        assert_eq!(seen.lock().unwrap().len(), 1, "HTTP {status}: not fetched again");
    }
}

#[tokio::test]
async fn server_errors_are_retried_later() {
    let png = flat_png(8);
    let (url, seen) = mock(Arc::new(move |i| if i == 0 { (503, "text/plain", Vec::new()) } else { (200, "image/png", png.clone()) })).await;
    let cdn = CdnAvatarProvider::new(url);
    assert!(cdn.get_avatar(PROFILE, 2).await.is_none());
    assert_eq!(cdn.get_avatar(PROFILE, 2).await.unwrap().pixels.len(), 128 * 128 * 4);
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn unreachable_cdn_is_none() {
    // Bind then drop a listener: nothing accepts on that port.
    let addr = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    assert!(CdnAvatarProvider::new(format!("http://{addr}")).get_avatar(PROFILE, 2).await.is_none());
}

#[tokio::test]
async fn rejects_bad_profile_ids_and_sizes_without_fetching() {
    let (url, seen) = mock(serve(200, flat_png(8))).await;
    let cdn = CdnAvatarProvider::new(url);
    for bad in ["", "../../etc", "a/b", "x?y=1", "a b", "%2e%2e"] {
        assert!(cdn.get_avatar(bad, 2).await.is_none(), "{bad:?}");
    }
    for size in [0, 4, 99] {
        assert!(cdn.get_avatar(PROFILE, size).await.is_none());
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn concurrent_requests_share_one_download() {
    let (url, seen) = mock(serve(200, flat_png(8))).await;
    let cdn = CdnAvatarProvider::new(url);
    let (a, b) = tokio::join!(cdn.get_avatar(PROFILE, 2), cdn.get_avatar(PROFILE, 2));
    assert!(a.is_some() && b.is_some());
    assert_eq!(seen.lock().unwrap().len(), 1);
}

struct NoAuth;

#[async_trait::async_trait]
impl AuthProvider for NoAuth {
    async fn login_steam(&self, _: &SteamTickets) -> Result<AccountSession, AuthError> {
        Err(AuthError::MissingTicket)
    }
}

#[tokio::test]
async fn avatar_req_over_uplay_ipc_returns_bgra_pixels() {
    let (url, _) = mock(serve(200, flat_png(8))).await;
    let state = Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(CdnAvatarProvider::new(url)), 1843));
    let (mut client, server) = tokio::io::duplex(1 << 20);
    tokio::spawn(handle_ipc(server, state));
    let req = IpcReq {
        avatar: Some(AvatarReq { body: Some(AvatarReqBody { req_id: 327680, profile_id: PROFILE.into(), size: 2 }) }),
        ..Default::default()
    };
    write_frame(&mut client, &req.encode_to_vec()).await.unwrap();
    let frame = read_frame(&mut client).await.unwrap().unwrap();
    let body = IpcRsp::decode(frame.as_slice()).unwrap().avatar.unwrap().body.unwrap();
    assert_eq!((body.req_id, body.result, body.pixels.len()), (327680, 1, 65536));
    assert_eq!(&body.pixels[..4], &[B, G, R, A]);
}

/// Downloads are kept on disk: a later launch (a new provider) serves them without the network while they are fresh,
/// refreshes them once stale, and falls back to the stale copy when the refresh fails.
#[tokio::test]
async fn avatars_are_kept_on_disk_across_launches() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let (url, seen) = mock(serve(200, flat_png(256))).await;
    let p = CdnAvatarProvider::new(&url).with_disk_cache(dir.path(), Duration::from_secs(3600));
    assert_eq!(p.get_avatar(PROFILE, 2).await.unwrap().pixels.len(), 128 * 128 * 4);
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(dir.path().join(format!("{PROFILE}.256.png")).is_file());
    assert!(std::fs::read_dir(dir.path()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".part")));

    // Next launch: from disk, at any size, with no request at all (the CDN is unreachable).
    let offline = CdnAvatarProvider::new("http://127.0.0.1:1").with_disk_cache(dir.path(), Duration::from_secs(3600));
    let px = offline.get_avatar(PROFILE, 1).await.expect("from disk").pixels;
    assert_eq!(px.len(), 64 * 64 * 4);
    assert_eq!(&px[..4], &[B, G, R, A]);

    // Stale (zero TTL): refreshed from the CDN...
    let p = CdnAvatarProvider::new(&url).with_disk_cache(dir.path(), Duration::ZERO);
    assert!(p.get_avatar(PROFILE, 3).await.is_some());
    assert_eq!(seen.lock().unwrap().len(), 2);
    // ...or, when the CDN is down, the stale copy is still better than nothing.
    let down = CdnAvatarProvider::new("http://127.0.0.1:1").with_disk_cache(dir.path(), Duration::ZERO);
    assert!(down.get_avatar(PROFILE, 2).await.is_some());

    // A corrupt file is replaced by a fresh download.
    std::fs::write(dir.path().join(format!("{PROFILE}.256.png")), b"not an image").unwrap();
    let p = CdnAvatarProvider::new(&url).with_disk_cache(dir.path(), Duration::from_secs(3600));
    assert!(p.get_avatar(PROFILE, 2).await.is_some());
    assert_eq!(seen.lock().unwrap().len(), 3);
}
