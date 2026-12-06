//! Slice checks and decompression, and the CDN slice path rule (offline). With `DAISY_LIVE=1`, an ignored test fetches
//! UNO's manifest and first slice from the real CDN (read-only; nothing on disk is touched).

use std::io::Write;

use daisy_daemon::cdn::{self, CdnError, SliceSpec};
use daisy_daemon::manifest::{self, CompressionMethod};

fn sha1(b: &[u8]) -> [u8; 20] {
    sha1_smol::Sha1::from(b).digest().bytes()
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

#[test]
fn slice_paths_match_the_live_cdn() {
    // Confirmed against the live CDN for UNO (manifest version 3), December 2026.
    assert_eq!(
        manifest::slice_path(Some(3), &hex("37691B3C5E4F348977A774E00714C5A0008375B0")).unwrap(),
        "slices_v3/n/37691B3C5E4F348977A774E00714C5A0008375B0"
    );
    // The directory is "0123456789abcdefghijklmnopqrstuv"[first byte & 31], as seen for six slices.
    for (first, dir) in [(0x37u8, 'n'), (0x3b, 'r'), (0x29, '9'), (0x66, '6'), (0x5f, 'v'), (0x23, '3')] {
        let mut h = [0u8; 20];
        h[0] = first;
        let p = manifest::slice_path(Some(3), &h).unwrap();
        assert_eq!(p, format!("slices_v3/{dir}/{}", manifest::hex_upper(&h)));
    }
    assert!(manifest::slice_path(Some(3), &[1, 2, 3]).is_none());
    assert_eq!(manifest::manifest_path("ebf2f9215aebc10e0247a0bd1e12d00050dd1225", "manifest"), "manifests/EBF2F9215AEBC10E0247A0BD1E12D00050DD1225.manifest");
}

fn spec(data: &[u8], blob: &[u8], c: Option<CompressionMethod>) -> SliceSpec {
    SliceSpec { size: data.len() as u64, sha1: sha1(data), download_size: Some(blob.len() as u64), download_sha1: Some(sha1(blob)), compression: c }
}

fn payload() -> Vec<u8> {
    (0..5000u32).flat_map(|i| (i % 251).to_le_bytes()).collect()
}

#[test]
fn zstd_deflate_zlib_and_stored_slices_check_out() {
    let data = payload();
    let zstd = ruzstd::encoding::compress_to_vec(data.as_slice(), ruzstd::encoding::CompressionLevel::Fastest);
    assert_eq!(&zstd[..4], b"\x28\xb5\x2f\xfd", "a Zstd frame, like the CDN's");
    assert_eq!(cdn::check_slice(&spec(&data, &zstd, Some(CompressionMethod::Zstd)), &zstd).unwrap(), data);

    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(&data).unwrap();
    let zlib = z.finish().unwrap();
    assert_eq!(cdn::check_slice(&spec(&data, &zlib, Some(CompressionMethod::Deflate)), &zlib).unwrap(), data);

    let mut d = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    d.write_all(&data).unwrap();
    let raw = d.finish().unwrap();
    assert_eq!(cdn::check_slice(&spec(&data, &raw, Some(CompressionMethod::Deflate)), &raw).unwrap(), data);

    assert_eq!(cdn::check_slice(&spec(&data, &data, None), &data).unwrap(), data);
}

#[test]
fn every_check_rejects_a_bad_slice() {
    let data = payload();
    let blob = ruzstd::encoding::compress_to_vec(data.as_slice(), ruzstd::encoding::CompressionLevel::Fastest);
    let good = spec(&data, &blob, Some(CompressionMethod::Zstd));

    // Blob size, blob SHA1.
    assert!(matches!(cdn::check_slice(&good, &blob[..blob.len() - 1]), Err(CdnError::Integrity(_))));
    let mut flipped = blob.clone();
    *flipped.last_mut().unwrap() ^= 1;
    assert!(matches!(cdn::check_slice(&good, &flipped), Err(CdnError::Integrity(_))));
    // Without a downloadSha1 the blob still has to decompress to data with the right SHA1.
    // (The middle of the frame: the very last bits of a Zstd stream can be padding the decoder ignores.)
    let no_dl = SliceSpec { download_sha1: None, download_size: None, ..good.clone() };
    let mut mangled = blob.clone();
    let mid = mangled.len() / 2;
    mangled[mid..mid + 4].iter_mut().for_each(|b| *b ^= 0xA5);
    assert!(cdn::check_slice(&no_dl, &mangled).is_err());
    // Right blob, wrong expected data.
    let wrong = SliceSpec { sha1: [0; 20], ..good.clone() };
    assert!(matches!(cdn::check_slice(&wrong, &blob), Err(CdnError::Integrity(_))));
    // A blob that decompresses to more than the slice's size is cut off and refused, not buffered.
    let short = SliceSpec { size: 100, ..good.clone() };
    assert!(matches!(cdn::check_slice(&short, &blob), Err(CdnError::Integrity(_))));
    let long = SliceSpec { size: data.len() as u64 + 1, ..good.clone() };
    assert!(matches!(cdn::check_slice(&long, &blob), Err(CdnError::Integrity(_))));
    // Garbage, and Lzham.
    assert!(cdn::decompress(Some(CompressionMethod::Zstd), b"not zstd at all", 10).is_err());
    assert!(matches!(cdn::decompress(Some(CompressionMethod::Lzham), &blob, 10), Err(CdnError::Unsupported(_))));
}

#[test]
fn error_classes() {
    for s in [401, 403, 404, 410] {
        assert!(CdnError::Http { status: s }.url_rejected());
        assert!(CdnError::Http { status: s }.is_permanent());
    }
    assert!(!CdnError::Http { status: 500 }.url_rejected());
    assert!(!CdnError::Network("timeout".into()).is_permanent());
    assert!(CdnError::Unsupported("x".into()).is_permanent());
}

#[tokio::test]
async fn http_errors_and_size_limits() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let reply: Vec<u8> = if head.starts_with("GET /gone") {
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else if head.starts_with("GET /big") {
                    let mut r = b"HTTP/1.1 200 OK\r\nContent-Length: 2000\r\nConnection: close\r\n\r\n".to_vec();
                    r.extend(vec![0u8; 2000]);
                    r
                } else {
                    let mut r = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n".to_vec();
                    r.extend(b"hello");
                    r
                };
                let _ = sock.write_all(&reply).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    let c = cdn::CdnClient::new().with_retries(2, std::time::Duration::from_millis(5));
    assert_eq!(c.get(&[format!("{base}/ok?sig=1")], 100).await.unwrap(), b"hello");
    let err = c.get(&[format!("{base}/gone?sig=SECRET")], 100).await.unwrap_err();
    assert_eq!(err, CdnError::Http { status: 403 });
    assert!(!err.to_string().contains("SECRET"));
    assert_eq!(c.get(&[format!("{base}/big")], 100).await.unwrap_err(), CdnError::TooLarge { limit: 100 });
    assert_eq!(c.get(&[], 100).await.unwrap_err(), CdnError::NoMirrors);
    // Failover: a mirror that refuses, then one that answers.
    assert_eq!(c.get(&[format!("{base}/gone"), format!("{base}/ok")], 100).await.unwrap(), b"hello");
}

/// `DAISY_LIVE=1 cargo test -p daisy-daemon --test cdn -- --ignored live_`: UNO's manifest and first slice through
/// download_service and the CDN, with the default account. Read-only; UNO's files on disk are not touched.
#[tokio::test]
#[ignore = "needs the network and a signed-in account (DAISY_LIVE=1)"]
async fn live_uno_manifest_and_first_slice() {
    use daisy_daemon::download_service::{DownloadServiceClient, NetworkId, UrlSource};
    if std::env::var("DAISY_LIVE").as_deref() != Ok("1") {
        return;
    }
    let store = daisy_daemon::accounts::AccountStore::new(
        daisy_daemon::accounts::default_index_path().unwrap(),
        daisy_daemon::accounts::CredentialManager,
    );
    let acct = store.resolve(None).unwrap();
    let auth = daisy_daemon::auth::UbiServicesAuth::new(
        daisy_daemon::auth::UBISERVICES_URL.to_string(),
        daisy_daemon::auth::UBI_APP_ID_CONNECT.to_string(),
    );
    let session = daisy_daemon::commands::sign_in(&store, &auth, &acct).await.unwrap();
    let dmx = daisy_daemon::dmx::DmxClient::production();
    let mut s = dmx.session(&session).await.unwrap();
    let info = daisy_daemon::commands::select_download(s.owned_games().await.unwrap(), 3352, &acct.display_name).unwrap();
    let mut urls = DownloadServiceClient::new(dmx, session, info.product_id)
        .with_download_id(info.download_id)
        .with_session(s)
        .with_network_id(NetworkId::None);
    let mpath = manifest::manifest_path(&info.manifest_id, "manifest");
    let m = urls.urls(std::slice::from_ref(&mpath)).await.unwrap();
    let c = cdn::CdnClient::new();
    let (_, mf) = c.fetch_manifest(&m[0], &info.manifest_id).await.unwrap();
    let f = mf.manifest.files().find(|f| !f.is_dir && !f.slices.is_empty()).unwrap();
    let layout = manifest::slice_layout(f, mf.manifest.slice_size()).unwrap();
    let sl = &f.slice_list[0];
    let spec = SliceSpec {
        size: layout[0].len,
        sha1: layout[0].sha1,
        download_size: sl.download_size.map(u64::from),
        download_sha1: sl.download_sha1.as_deref().map(|h| h.try_into().unwrap()),
        compression: mf.manifest.compression().unwrap(),
    };
    let spath = manifest::slice_path(mf.manifest.version, sl.download_sha1.as_deref().unwrap()).unwrap();
    let su = urls.urls(std::slice::from_ref(&spath)).await.unwrap();
    let data = c.fetch_slice(&su[0], &spec).await.unwrap();
    assert_eq!(data.len() as u64, layout[0].len);
    println!("{}: manifest {} ok; {} slice 0 ({} bytes from {spath}) ok", info.product_id, mf.id, f.name, data.len());

    // The installer, for real, on the smallest file only (a partial install into a temporary directory: no state,
    // no registry).
    let (bytes, _) = c.fetch_manifest(&m[0], &info.manifest_id).await.unwrap();
    let target = daisy_daemon::install::InstallTarget::parse(bytes).unwrap();
    let small = target.manifest.manifest.files().filter(|f| !f.is_dir && f.size > 0).min_by_key(|f| f.size).unwrap().name.clone();
    let tmp = tempfile::tempdir().unwrap();
    let mut o = daisy_daemon::install::InstallOptions::new(3352, tmp.path());
    let only = small.clone();
    o.only = Some(std::sync::Arc::new(move |n: &str| n == only));
    let reg = daisy_daemon::launcher_registry::MemoryRegistry::default();
    let r = daisy_daemon::install::install(&o, &target, &mut urls, &c, &reg, &daisy_daemon::events::NullSink).await.unwrap();
    assert_eq!((r.files_total, r.partial), (1, true));
    let file = target.manifest.manifest.files().find(|f| f.name == small).unwrap();
    let on_disk = std::fs::read(manifest::install_path(tmp.path(), &small).unwrap()).unwrap();
    assert_eq!(on_disk.len() as u64, file.size);
    for r in manifest::slice_layout(file, target.manifest.manifest.slice_size()).unwrap() {
        assert_eq!(sha1(&on_disk[r.offset as usize..(r.offset + r.len) as usize]), r.sha1);
    }
    println!("partial install of {small}: {} bytes, {} slice(s) downloaded ({} bytes), hashes match", file.size, r.slices_downloaded, r.bytes_downloaded);
    urls.close().await;
}
