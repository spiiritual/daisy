//! Install / update / resume / uninstall against a local HTTP "CDN" and a fake URL source (no network, no real
//! registry: [`MemoryRegistry`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use daisy_daemon::cdn::CdnClient;
use daisy_daemon::download_service::{DownloadServiceError, UrlSource};
use daisy_daemon::events::{ErrorKind, Event, NdjsonSink, EventSink, Phase, VecSink};
use daisy_daemon::install::{self, InstallError, InstallOptions, InstallTarget, DOWNLOAD_DIR};
use daisy_daemon::launcher_registry::{LauncherRegistry, MemoryRegistry};
use daisy_daemon::manifest::{self, state, Chunk, File, Manifest, Slice, INSTALL_MANIFEST, INSTALL_STATE};
use daisy_daemon::uninstall::{self, UninstallOptions};

const PID: u32 = 3352;
const SLICE: u32 = 64;

// ───────────────────────────── a local CDN ─────────────────────────────

#[derive(Default)]
struct CdnState {
    blobs: HashMap<String, Vec<u8>>,
    /// Serve a corrupted blob for this path this many more times.
    corrupt: HashMap<String, usize>,
    /// Refuse (403) URLs signed `sig=0`, as the CDN does an expired URL.
    reject_first_signature: bool,
    /// GETs per path.
    hits: HashMap<String, usize>,
}

impl CdnState {
    fn hits(&self, path: &str) -> usize {
        self.hits.get(path).copied().unwrap_or(0)
    }
    fn slice_hits(&self) -> usize {
        self.hits.iter().filter(|(p, _)| p.starts_with("slices_v3/")).map(|(_, n)| n).sum()
    }
}

struct Cdn {
    state: Arc<Mutex<CdnState>>,
    base: String,
}

impl Cdn {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let state = Arc::new(Mutex::new(CdnState::default()));
        let st = state.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let st = st.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head);
                    let target = head.split(' ').nth(1).unwrap_or("/").to_string();
                    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                    let (status, body) = {
                        let mut s = st.lock().unwrap();
                        if let Some(rest) = path.strip_prefix("/bad/") {
                            *s.hits.entry(format!("bad/{rest}")).or_default() += 1;
                            (500, Vec::new())
                        } else {
                            let path = path.trim_start_matches("/good/").to_string();
                            *s.hits.entry(path.clone()).or_default() += 1;
                            if s.reject_first_signature && query.contains("sig=0") {
                                (403, Vec::new())
                            } else {
                                match s.blobs.get(&path).cloned() {
                                    None => (404, Vec::new()),
                                    Some(mut b) => {
                                        if let Some(n) = s.corrupt.get_mut(&path).filter(|n| **n > 0) {
                                            *n -= 1;
                                            let last = b.len() - 1;
                                            b[last] ^= 0x55;
                                        }
                                        (200, b)
                                    }
                                }
                            }
                        }
                    };
                    let reply = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(reply.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        Self { state, base }
    }

    fn urls(&self) -> FakeUrls {
        FakeUrls {
            base: self.base.clone(),
            generation: HashMap::new(),
            calls: Vec::new(),
            invalidated: Vec::new(),
            bad_mirror_first: false,
            short_answers: false,
        }
    }
}

/// URLs on the local CDN, signed `sig=<generation>`; the generation goes up when the installer invalidates a path.
struct FakeUrls {
    base: String,
    generation: HashMap<String, u32>,
    calls: Vec<usize>,
    invalidated: Vec<String>,
    /// Put a mirror that always answers 500 first.
    bad_mirror_first: bool,
    /// Answer every batch with one URL list too few (a broken service).
    short_answers: bool,
}

#[async_trait]
impl UrlSource for FakeUrls {
    async fn urls(&mut self, paths: &[String]) -> Result<Vec<Vec<String>>, DownloadServiceError> {
        self.calls.push(paths.len());
        let n = if self.short_answers { paths.len().saturating_sub(1) } else { paths.len() };
        Ok(paths[..n]
            .iter()
            .map(|p| {
                let g = self.generation.get(p).copied().unwrap_or(0);
                let good = format!("{}/good/{p}?sig={g}", self.base);
                if self.bad_mirror_first {
                    vec![format!("{}/bad/{p}?sig={g}", self.base), good]
                } else {
                    vec![good]
                }
            })
            .collect())
    }

    fn invalidate(&mut self, paths: &[String]) {
        for p in paths {
            *self.generation.entry(p.clone()).or_default() += 1;
            self.invalidated.push(p.clone());
        }
    }
}

// ───────────────────────────── manifests ─────────────────────────────

/// Deterministic, poorly compressible bytes.
fn data(seed: u32, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

fn sha1(b: &[u8]) -> [u8; 20] {
    sha1_smol::Sha1::from(b).digest().bytes()
}

fn zstd(b: &[u8]) -> Vec<u8> {
    ruzstd::encoding::compress_to_vec(b, ruzstd::encoding::CompressionLevel::Fastest)
}

/// A v3, Zstd manifest of `files` (`(name, bytes)`; a name ending in `\` is a directory) with `SLICE`-byte slices,
/// whose blobs are put on `cdn`.
fn target(files: &[(&str, Vec<u8>)], cdn: &Cdn) -> InstallTarget {
    let mut st = cdn.state.lock().unwrap();
    let files = files
        .iter()
        .map(|(name, bytes)| {
            if name.ends_with('\\') {
                return File { name: name.to_string(), is_dir: true, ..Default::default() };
            }
            let mut slices = Vec::new();
            let mut slice_list = Vec::new();
            for chunk in bytes.chunks(SLICE as usize) {
                let blob = zstd(chunk);
                let dsha = sha1(&blob);
                st.blobs.insert(manifest::slice_path(Some(3), &dsha).unwrap(), blob.clone());
                slices.push(sha1(chunk).to_vec());
                slice_list.push(Slice { size: chunk.len() as u32, download_size: Some(blob.len() as u32), download_sha1: Some(dsha.to_vec()), file_offset: None });
            }
            File { name: name.to_string(), size: bytes.len() as u64, is_dir: false, slices, version: None, slice_list }
        })
        .collect();
    let m = Manifest {
        chunks: vec![Chunk { id: 0, r#type: 0, files, tags: Some("main".into()), ..Default::default() }],
        slice_size_deprecated: Some(SLICE),
        is_compressed: Some(true),
        compression_method: Some(3),
        version: Some(3),
        game_version: Some("1.0".into()),
        languages: vec![manifest::Language { code: Some("en-US".into()), uplay_ids: vec![] }],
        ..Default::default()
    };
    InstallTarget::parse(manifest::encode_container(&m, &[7u8; 256])).unwrap()
}

fn opts(dir: &Path) -> InstallOptions {
    let mut o = InstallOptions::new(PID, dir);
    o.game_name = Some("UNO".into());
    o.uninstall_command = Some(format!("\"daisy-daemon.exe\" uninstall {PID}"));
    o.concurrency = 4;
    o
}

fn cdn_client() -> CdnClient {
    CdnClient::new().with_retries(3, Duration::from_millis(10))
}

async fn run(
    o: &InstallOptions,
    t: &InstallTarget,
    urls: &mut FakeUrls,
    reg: &MemoryRegistry,
) -> (Result<install::InstallReport, InstallError>, Vec<Event>) {
    let sink = VecSink::default();
    let r = install::install(o, t, urls, &cdn_client(), reg, &sink).await;
    (r, sink.events())
}

fn read_state(dir: &Path) -> state::DownloadInstallState {
    manifest::read_install_state(&dir.join(INSTALL_STATE)).unwrap()
}

fn game_v1() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("Game.exe", data(1, 300)),
        ("Data\\level1.pak", data(2, 200)),
        ("Data\\level2.pak", data(3, 130)),
        ("Data\\empty.txt", Vec::new()),
        ("Logs\\", Vec::new()),
        ("readme.txt", data(4, 64)),
    ]
}

fn assert_files(dir: &Path, files: &[(&str, Vec<u8>)]) {
    for (name, bytes) in files {
        let p = dir.join(name.replace('\\', std::path::MAIN_SEPARATOR_STR));
        if name.ends_with('\\') {
            assert!(p.is_dir(), "{name}");
        } else {
            assert_eq!(&std::fs::read(&p).unwrap_or_else(|e| panic!("{name}: {e}")), bytes, "{name}");
        }
    }
}

// ───────────────────────────── install ─────────────────────────────

#[tokio::test]
async fn fresh_install_writes_files_state_manifest_and_registry() {
    let cdn = Cdn::start().await;
    let files = game_v1();
    let t = target(&files, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("UNO");
    let reg = MemoryRegistry::default();
    let mut urls = cdn.urls();
    let (r, events) = run(&opts(&dir), &t, &mut urls, &reg).await;
    let r = r.unwrap();

    assert_files(&dir, &files);
    assert_eq!(r.files_total, 5);
    assert_eq!(r.slices_downloaded, 5 + 4 + 3 + 1, "every slice once");
    assert_eq!(r.slices_copied + r.slices_resumed + r.files_unchanged, 0);
    assert_eq!(cdn.state.lock().unwrap().slice_hits(), 13);
    // URL batches of at most 20.
    assert!(urls.calls.iter().all(|&n| n <= 20), "{:?}", urls.calls);
    assert!(!dir.join(DOWNLOAD_DIR).exists());

    // uplay_install.manifest is the CDN container byte for byte; the state is what the launcher writes.
    assert_eq!(std::fs::read(dir.join(INSTALL_MANIFEST)).unwrap(), t.bytes);
    let s = read_state(&dir);
    assert_eq!(s.manifest_sha1.as_deref(), Some(t.manifest.id.as_str()));
    assert_eq!(s.downloading_sha1, None);
    assert_eq!(s.version, Some(4));
    assert_eq!(s.uplay_id, Some(PID));
    assert_eq!(s.selected_language.as_deref(), Some("en-US"));
    assert_eq!(s.installed_languages, vec!["en-US".to_string()]);
    assert_eq!(s.languages, vec!["en-US".to_string()]);
    assert_eq!(s.game_name.as_deref(), Some("UNO"));
    assert_eq!(s.game_version.as_deref(), Some("1.0"));
    assert_eq!(s.chunks.len(), 1);
    assert!(s.chunks[0].is_required && s.chunks[0].is_downloaded);
    assert_eq!(s.chunks[0].tags.as_deref(), Some("main"));
    assert!(s.install_date.unwrap() > 130_000_000_000_000_000, "a FILETIME after 2012");

    let installs = reg.installs.lock().unwrap();
    assert_eq!(installs[&PID].install_dir, dir);
    assert_eq!(installs[&PID].language, "en-US");
    let apps = reg.uninstalls.lock().unwrap();
    assert_eq!(apps[&PID].display_name, "UNO");
    assert!(apps[&PID].uninstall_string.ends_with("uninstall 3352"));

    // Events: started, phases in order, progress up to everything, done.
    let phases: Vec<Phase> = events.iter().filter_map(|e| if let Event::Phase { phase, .. } = e { Some(*phase) } else { None }).collect();
    assert_eq!(phases, vec![Phase::Planning, Phase::Downloading, Phase::Finalizing, Phase::PostInstall, Phase::Done]);
    let started = events.iter().find_map(|e| if let Event::InstallStarted { download_total, files_total, update, .. } = e { Some((*download_total, *files_total, *update)) } else { None });
    let (download_total, files_total, update) = started.unwrap();
    assert_eq!((files_total, update), (5, false));
    let last = events.iter().rev().find_map(|e| if let Event::Progress { downloaded, files_done, written, bytes_total, .. } = e { Some((*downloaded, *files_done, *written, *bytes_total)) } else { None });
    assert_eq!(last, Some((download_total, 5, 694, 694)));
}

#[tokio::test]
async fn reinstalling_a_complete_install_downloads_nothing() {
    let cdn = Cdn::start().await;
    let files = game_v1();
    let t = target(&files, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    let reg = MemoryRegistry::default();
    run(&opts(tmp.path()), &t, &mut cdn.urls(), &reg).await.0.unwrap();
    let before = cdn.state.lock().unwrap().slice_hits();
    let (r, events) = run(&opts(tmp.path()), &t, &mut cdn.urls(), &reg).await;
    let r = r.unwrap();
    assert_eq!((r.files_unchanged, r.slices_downloaded), (5, 0));
    assert_eq!(cdn.state.lock().unwrap().slice_hits(), before);
    assert!(events.iter().any(|e| matches!(e, Event::InstallStarted { update: true, download_total: 0, .. })));
    assert_files(tmp.path(), &files);
}

#[tokio::test]
async fn resume_keeps_valid_slices_of_an_interrupted_part() {
    let cdn = Cdn::start().await;
    let files = game_v1();
    let t = target(&files, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    // An earlier run got Game.exe's slices 0 and 2 right; slice 1 is garbage; the rest never came.
    let exe = &files[0].1;
    let mut part = vec![0u8; exe.len()];
    part[..64].copy_from_slice(&exe[..64]);
    part[64..128].fill(0xEE);
    part[128..192].copy_from_slice(&exe[128..192]);
    let part_path = tmp.path().join(DOWNLOAD_DIR).join("Game.exe.part");
    std::fs::create_dir_all(part_path.parent().unwrap()).unwrap();
    std::fs::write(&part_path, &part).unwrap();
    let reg = MemoryRegistry::default();
    let (r, _) = run(&opts(tmp.path()), &t, &mut cdn.urls(), &reg).await;
    let r = r.unwrap();
    assert_eq!(r.slices_resumed, 2);
    assert_eq!(r.slices_downloaded, 13 - 2);
    assert_files(tmp.path(), &files);
    assert!(!part_path.exists());
}

#[tokio::test]
async fn interrupted_install_is_marked_downloading_and_resumes() {
    let cdn = Cdn::start().await;
    let files = game_v1();
    let t = target(&files, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    let reg = MemoryRegistry::default();
    // Every request for level2.pak's first slice fails its checks: the run stops there.
    let level2 = &t.manifest.manifest.chunks[0].files[2];
    let bad = manifest::slice_path(Some(3), level2.slice_list[0].download_sha1.as_deref().unwrap()).unwrap();
    cdn.state.lock().unwrap().corrupt.insert(bad.clone(), 100);
    let (r, events) = run(&opts(tmp.path()), &t, &mut cdn.urls(), &reg).await;
    let err = r.unwrap_err();
    assert!(matches!(err, InstallError::Cdn { .. }), "{err:?}");
    assert_eq!(err.kind(), ErrorKind::Integrity);
    assert!(events.iter().any(|e| matches!(e, Event::FileFailed { path, .. } if path == "Data\\level2.pak")));
    let s = read_state(tmp.path());
    assert_eq!(s.downloading_sha1.as_deref(), Some(t.manifest.id.as_str()), "marked in progress");
    assert_eq!(s.manifest_sha1, None);
    assert!(!tmp.path().join(INSTALL_MANIFEST).exists());
    assert!(reg.installs.lock().unwrap().is_empty());

    // The next run downloads only what's missing.
    cdn.state.lock().unwrap().corrupt.clear();
    let hits_before = cdn.state.lock().unwrap().slice_hits();
    let (r, _) = run(&opts(tmp.path()), &t, &mut cdn.urls(), &reg).await;
    let r = r.unwrap();
    let new_hits = cdn.state.lock().unwrap().slice_hits() - hits_before;
    assert_eq!(new_hits as u64, r.slices_downloaded);
    assert!(r.slices_downloaded < 13, "resumed: {r:?}");
    // Files are renamed into place only at the end, so the interrupted run left every slice in a `.part`.
    assert_eq!(r.files_unchanged, 0);
    assert_eq!(r.slices_downloaded + r.slices_resumed + r.slices_copied, 13);
    assert!(r.slices_resumed > 0);
    assert_files(tmp.path(), &files);
    assert_eq!(read_state(tmp.path()).downloading_sha1, None);
}

#[tokio::test]
async fn delta_update_downloads_only_changed_slices() {
    let cdn = Cdn::start().await;
    let v1 = game_v1();
    let t1 = target(&v1, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    let reg = MemoryRegistry::default();
    run(&opts(tmp.path()), &t1, &mut cdn.urls(), &reg).await.0.unwrap();
    std::fs::write(tmp.path().join("Logs").join("user.log"), b"kept").unwrap();

    // v2: Game.exe's second slice changes; level1.pak moves to Data\Maps\; level2.pak goes; new.dat is new.
    let mut exe = v1[0].1.clone();
    exe[70] ^= 1;
    let v2 = vec![
        ("Game.exe", exe),
        ("Data\\Maps\\level1.pak", v1[1].1.clone()),
        ("Data\\empty.txt", Vec::new()),
        ("readme.txt", v1[5].1.clone()),
        ("new.dat", data(9, 100)),
    ];
    let t2 = target(&v2, &cdn);
    let before = cdn.state.lock().unwrap().slice_hits();
    let (r, events) = run(&opts(tmp.path()), &t2, &mut cdn.urls(), &reg).await;
    let r = r.unwrap();
    assert_eq!(r.slices_downloaded, 1 + 2, "Game.exe's changed slice and new.dat's two");
    assert_eq!(cdn.state.lock().unwrap().slice_hits() - before, 3);
    assert_eq!(r.slices_copied, 4 + 4, "Game.exe's other four slices, and the moved level1.pak");
    assert_eq!(r.files_unchanged, 2, "empty.txt and readme.txt");
    assert_eq!(r.obsolete_removed, 2, "level1.pak at its old place and level2.pak");
    assert_files(tmp.path(), &v2);
    assert!(!tmp.path().join("Data").join("level2.pak").exists());
    assert!(!tmp.path().join("Data").join("level1.pak").exists());
    assert_eq!(std::fs::read(tmp.path().join("Logs").join("user.log")).unwrap(), b"kept");
    let s = read_state(tmp.path());
    assert_eq!(s.manifest_sha1.as_deref(), Some(t2.manifest.id.as_str()));
    assert_eq!(std::fs::read(tmp.path().join(INSTALL_MANIFEST)).unwrap(), t2.bytes);
    assert!(events.iter().any(|e| matches!(e, Event::InstallStarted { update: true, .. })));
}

#[tokio::test]
async fn corrupt_slice_is_fetched_again() {
    let cdn = Cdn::start().await;
    let files = game_v1();
    let t = target(&files, &cdn);
    let f = &t.manifest.manifest.chunks[0].files[0];
    let path = manifest::slice_path(Some(3), f.slice_list[3].download_sha1.as_deref().unwrap()).unwrap();
    cdn.state.lock().unwrap().corrupt.insert(path.clone(), 2);
    let tmp = tempfile::tempdir().unwrap();
    let (r, _) = run(&opts(tmp.path()), &t, &mut cdn.urls(), &MemoryRegistry::default()).await;
    r.unwrap();
    assert_eq!(cdn.state.lock().unwrap().hits(&path), 3, "two bad blobs, then a good one");
    assert_files(tmp.path(), &files);
}

#[tokio::test]
async fn an_expired_url_is_asked_for_again() {
    let cdn = Cdn::start().await;
    cdn.state.lock().unwrap().reject_first_signature = true;
    let files = game_v1();
    let t = target(&files, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    let mut urls = cdn.urls();
    let (r, _) = run(&opts(tmp.path()), &t, &mut urls, &MemoryRegistry::default()).await;
    r.unwrap();
    assert_eq!(urls.invalidated.len(), 13, "every first URL refused, each asked for again once");
    assert_files(tmp.path(), &files);
}

#[tokio::test]
async fn a_failing_mirror_falls_over_to_the_next() {
    let cdn = Cdn::start().await;
    let files = game_v1();
    let t = target(&files, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    let mut urls = cdn.urls();
    urls.bad_mirror_first = true;
    let (r, _) = run(&opts(tmp.path()), &t, &mut urls, &MemoryRegistry::default()).await;
    assert_eq!(r.unwrap().slices_downloaded, 13);
    assert_files(tmp.path(), &files);
    assert!(cdn.state.lock().unwrap().hits.keys().any(|k| k.starts_with("bad/")));
}

#[tokio::test]
async fn a_partial_install_leaves_state_and_registry_alone() {
    let cdn = Cdn::start().await;
    let files = game_v1();
    let t = target(&files, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    let reg = MemoryRegistry::default();
    let mut o = opts(tmp.path());
    o.only = Some(Arc::new(|name: &str| name == "readme.txt"));
    let (r, _) = run(&o, &t, &mut cdn.urls(), &reg).await;
    let r = r.unwrap();
    assert!(r.partial);
    assert_eq!((r.files_total, r.slices_downloaded), (1, 1));
    assert_eq!(std::fs::read(tmp.path().join("readme.txt")).unwrap(), files[5].1);
    assert!(!tmp.path().join("Game.exe").exists());
    assert!(!tmp.path().join(INSTALL_STATE).exists() && !tmp.path().join(INSTALL_MANIFEST).exists());
    assert!(reg.installs.lock().unwrap().is_empty() && reg.uninstalls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn registry_refusal_is_a_warning_not_a_failure() {
    let cdn = Cdn::start().await;
    let files = game_v1();
    let t = target(&files, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    let reg = MemoryRegistry { deny_writes: true, ..Default::default() };
    let (r, events) = run(&opts(tmp.path()), &t, &mut cdn.urls(), &reg).await;
    let r = r.unwrap();
    assert_eq!(r.warnings.len(), 2, "{:?}", r.warnings);
    assert_eq!(events.iter().filter(|e| matches!(e, Event::Warning { .. })).count(), 2);
    assert_files(tmp.path(), &files);
}

#[tokio::test]
async fn a_short_url_answer_fails_instead_of_installing_zeroes() {
    let cdn = Cdn::start().await;
    let files = game_v1();
    let t = target(&files, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    let reg = MemoryRegistry::default();
    let mut urls = cdn.urls();
    urls.short_answers = true;
    let (r, _) = run(&opts(tmp.path()), &t, &mut urls, &reg).await;
    let err = r.unwrap_err();
    assert!(matches!(err, InstallError::Urls(DownloadServiceError::Protocol(_))), "{err:?}");
    assert!(!tmp.path().join("Game.exe").exists(), "no half-written file renamed into place");
    assert!(!tmp.path().join(INSTALL_MANIFEST).exists());
    assert!(reg.installs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn install_refuses_a_directory_holding_another_product() {
    let cdn = Cdn::start().await;
    let files = game_v1();
    let t = target(&files, &cdn);
    let tmp = tempfile::tempdir().unwrap();
    let reg = MemoryRegistry::default();
    run(&opts(tmp.path()), &t, &mut cdn.urls(), &reg).await.0.unwrap();
    let state_before = std::fs::read(tmp.path().join(INSTALL_STATE)).unwrap();

    // Another game whose manifest has none of these files: installing it here would delete all of them as obsolete.
    let other = target(&[("Other.exe", data(77, 100))], &cdn);
    let mut o = opts(tmp.path());
    o.product_id = 4000;
    let (r, _) = run(&o, &other, &mut cdn.urls(), &reg).await;
    let err = r.unwrap_err();
    assert!(matches!(err, InstallError::OtherProduct { found: PID, wanted: 4000, .. }), "{err:?}");
    assert_eq!(err.kind(), ErrorKind::WrongProduct);
    assert_files(tmp.path(), &files);
    assert!(!tmp.path().join("Other.exe").exists());
    assert_eq!(std::fs::read(tmp.path().join(INSTALL_STATE)).unwrap(), state_before, "state untouched");
    assert!(!reg.installs.lock().unwrap().contains_key(&4000));
}

// ───────────────────────────── refusing unsafe paths ─────────────────────────────

#[tokio::test]
async fn path_traversal_is_refused_before_anything_is_written() {
    let cdn = Cdn::start().await;
    for evil in ["..\\evil.txt", "Data\\..\\..\\evil.txt", "C:\\evil.txt", "\\evil.txt", "\\\\server\\share\\evil.txt", "CON", "a\\b:stream"] {
        let t = target(&[("ok.txt", data(1, 10)), (evil, data(2, 10))], &cdn);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("game");
        let reg = MemoryRegistry::default();
        let (r, _) = run(&opts(&dir), &t, &mut cdn.urls(), &reg).await;
        let err = r.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnsafePath, "{evil}: {err:?}");
        assert!(!tmp.path().join("evil.txt").exists(), "{evil}");
        assert!(!dir.join("ok.txt").exists() && !dir.join(INSTALL_STATE).exists(), "{evil}: nothing written");
        assert!(reg.installs.lock().unwrap().is_empty());
    }
}

/// `mklink /J link target` (a junction needs no privilege, unlike a symlink).
#[cfg(windows)]
fn junction(link: &Path, target: &Path) {
    let ok = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "mklink /J failed");
}

#[cfg(windows)]
#[tokio::test]
async fn install_never_writes_through_a_junction() {
    let cdn = Cdn::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let dir = tmp.path().join("game");
    std::fs::create_dir_all(&dir).unwrap();
    junction(&dir.join("Data"), &outside);
    let t = target(&[("Data\\payload.dll", data(1, 100))], &cdn);
    let (r, _) = run(&opts(&dir), &t, &mut cdn.urls(), &MemoryRegistry::default()).await;
    assert_eq!(r.unwrap_err().kind(), ErrorKind::UnsafePath);
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "nothing written outside");

    // uplay_download as a junction is refused too.
    let dir2 = tmp.path().join("game2");
    std::fs::create_dir_all(&dir2).unwrap();
    junction(&dir2.join(DOWNLOAD_DIR), &outside);
    let t = target(&[("a.bin", data(1, 100))], &cdn);
    let (r, _) = run(&opts(&dir2), &t, &mut cdn.urls(), &MemoryRegistry::default()).await;
    assert_eq!(r.unwrap_err().kind(), ErrorKind::UnsafePath);
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

// ───────────────────────────── uninstall ─────────────────────────────

async fn installed(cdn: &Cdn, dir: &Path, reg: &MemoryRegistry) -> InstallTarget {
    let t = target(&game_v1(), cdn);
    run(&opts(dir), &t, &mut cdn.urls(), reg).await.0.unwrap();
    t
}

fn uninstall_opts(dir: &Path, shortcuts: Vec<PathBuf>) -> UninstallOptions {
    UninstallOptions { product_id: PID, install_dir: dir.to_path_buf(), shortcut_dirs: shortcuts }
}

#[tokio::test]
async fn uninstall_removes_exactly_the_manifest_files() {
    let cdn = Cdn::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("UNO");
    let reg = MemoryRegistry::default();
    installed(&cdn, &dir, &reg).await;
    // The game's saves, and a file next to the install's own.
    std::fs::create_dir_all(dir.join("Saves")).unwrap();
    std::fs::write(dir.join("Saves").join("slot1.sav"), b"progress").unwrap();
    std::fs::write(dir.join("Data").join("user.cfg"), b"cfg").unwrap();
    // Shortcuts the state names: one launches this game, one (same name pattern) launches another.
    let mut s = read_state(&dir);
    s.shortcuts = vec![state::Shortcut { name: "UNO".into() }, state::Shortcut { name: "Other".into() }, state::Shortcut { name: "..\\x".into() }];
    std::fs::write(dir.join(INSTALL_STATE), s.encode_to_vec()).unwrap();
    let desktop = tmp.path().join("Desktop");
    std::fs::create_dir_all(&desktop).unwrap();
    std::fs::write(desktop.join("UNO.url"), "[InternetShortcut]\r\nURL=uplay://launch/3352/0\r\n").unwrap();
    std::fs::write(desktop.join("Other.url"), "[InternetShortcut]\r\nURL=uplay://launch/9999/0\r\n").unwrap();

    let sink = VecSink::default();
    let r = uninstall::uninstall(&uninstall_opts(&dir, vec![desktop.clone()]), &reg, &sink).unwrap();
    assert_eq!(r.removed_files, 5);
    assert_eq!(r.kept_files, 2);
    assert_eq!(r.removed_shortcuts, 1);
    assert!(!r.removed_install_dir);
    assert_eq!(r.warnings.len(), 1, "the unsafe shortcut name: {:?}", r.warnings);
    for gone in ["Game.exe", "readme.txt", "Logs", INSTALL_MANIFEST, INSTALL_STATE] {
        assert!(!dir.join(gone).exists(), "{gone}");
    }
    assert!(!dir.join("Data").join("level1.pak").exists());
    assert_eq!(std::fs::read(dir.join("Saves").join("slot1.sav")).unwrap(), b"progress");
    assert_eq!(std::fs::read(dir.join("Data").join("user.cfg")).unwrap(), b"cfg");
    assert!(!desktop.join("UNO.url").exists());
    assert!(desktop.join("Other.url").exists(), "a shortcut to another game stays");
    assert!(reg.installs.lock().unwrap().is_empty() && reg.uninstalls.lock().unwrap().is_empty());
    assert!(sink.events().iter().any(|e| matches!(e, Event::Phase { phase: Phase::Done, .. })));
}

#[tokio::test]
async fn uninstall_of_an_untouched_install_removes_the_directory() {
    let cdn = Cdn::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("UNO");
    let reg = MemoryRegistry::default();
    installed(&cdn, &dir, &reg).await;
    let r = uninstall::uninstall(&uninstall_opts(&dir, vec![]), &reg, &VecSink::default()).unwrap();
    assert_eq!((r.removed_files, r.kept_files), (5, 0));
    assert!(r.removed_install_dir);
    assert!(!dir.exists());
    assert!(tmp.path().exists());
}

#[tokio::test]
async fn uninstall_without_a_manifest_is_not_installed() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("keep.txt"), b"x").unwrap();
    let err = uninstall::uninstall(&uninstall_opts(tmp.path(), vec![]), &MemoryRegistry::default(), &VecSink::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotInstalled);
    assert!(tmp.path().join("keep.txt").exists());
}

#[tokio::test]
async fn uninstall_refuses_another_products_directory() {
    let cdn = Cdn::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let reg = MemoryRegistry::default();
    installed(&cdn, tmp.path(), &reg).await;
    let o = UninstallOptions { product_id: 4000, ..uninstall_opts(tmp.path(), vec![]) };
    let err = uninstall::uninstall(&o, &reg, &VecSink::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::WrongProduct);
    assert!(tmp.path().join("Game.exe").exists());
}

/// A file the game still has open (no `FILE_SHARE_DELETE`) can't be deleted: uninstall keeps everything that says
/// the game is installed, and succeeds once the file is closed.
#[cfg(windows)]
#[tokio::test]
async fn uninstall_with_a_file_in_use_can_be_run_again() {
    use std::os::windows::fs::OpenOptionsExt;
    let cdn = Cdn::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("UNO");
    let reg = MemoryRegistry::default();
    installed(&cdn, &dir, &reg).await;
    let locked = std::fs::OpenOptions::new().read(true).share_mode(0).open(dir.join("Game.exe")).unwrap();

    let sink = VecSink::default();
    let err = uninstall::uninstall(&uninstall_opts(&dir, vec![]), &reg, &sink).unwrap_err();
    assert!(matches!(&err, InstallError::FilesLeft { failed: 1, first } if first == "Game.exe"), "{err:?}");
    assert_eq!(err.kind(), ErrorKind::Disk);
    assert!(dir.join(INSTALL_MANIFEST).exists() && dir.join(INSTALL_STATE).exists(), "still known as installed");
    assert!(reg.installs.lock().unwrap().contains_key(&PID) && reg.uninstalls.lock().unwrap().contains_key(&PID));
    assert!(!dir.join("readme.txt").exists(), "the other files went");
    assert!(sink.events().iter().any(|e| matches!(e, Event::Warning { message, .. } if message.contains("Game.exe"))));

    drop(locked);
    let r = uninstall::uninstall(&uninstall_opts(&dir, vec![]), &reg, &VecSink::default()).unwrap();
    assert_eq!(r.removed_files, 1);
    assert!(r.removed_install_dir);
    assert!(reg.installs.lock().unwrap().is_empty() && reg.uninstalls.lock().unwrap().is_empty());
}

#[test]
fn install_dir_resolution_finds_daisys_own_installs_without_the_registry() {
    use daisy_daemon::commands::resolve_install_dir;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("games");
    let none: Vec<daisy_daemon::games::InstallEntry> = Vec::new();
    let own = root.join(PID.to_string());
    // Nothing installed: `update` / `uninstall` find nothing, a fresh `install` goes to daisy's directory.
    assert_eq!(resolve_install_dir(PID, None, &none, Some(&root), false).unwrap(), None);
    assert_eq!(resolve_install_dir(PID, None, &none, Some(&root), true).unwrap(), Some(own.clone()));
    // An install there (no registry entry: made without admin rights) is found.
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join(INSTALL_STATE), b"").unwrap();
    assert_eq!(resolve_install_dir(PID, None, &none, Some(&root), false).unwrap(), Some(own));
    // --dir wins; no daisy directory known at all.
    assert_eq!(resolve_install_dir(PID, Some("D:\\x".into()), &none, Some(&root), false).unwrap(), Some(PathBuf::from("D:\\x")));
    assert_eq!(resolve_install_dir(PID, None, &none, None, true).unwrap(), None);
}

#[tokio::test]
async fn uninstall_skips_unsafe_names_in_a_tampered_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("game");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(tmp.path().join("victim.txt"), b"precious").unwrap();
    std::fs::write(dir.join("game.bin"), b"g").unwrap();
    let file = |name: &str| File { name: name.into(), size: 1, ..Default::default() };
    let m = Manifest {
        chunks: vec![Chunk { files: vec![file("..\\victim.txt"), file("game.bin"), file("C:\\Windows\\win.ini")], ..Default::default() }],
        ..Default::default()
    };
    std::fs::write(dir.join(INSTALL_MANIFEST), manifest::encode_container(&m, b"sig")).unwrap();
    let r = uninstall::uninstall(&uninstall_opts(&dir, vec![]), &MemoryRegistry::default(), &VecSink::default()).unwrap();
    assert_eq!(r.removed_files, 1);
    assert_eq!(r.warnings.len(), 2, "{:?}", r.warnings);
    assert_eq!(std::fs::read(tmp.path().join("victim.txt")).unwrap(), b"precious");
}

#[cfg(windows)]
#[tokio::test]
async fn uninstall_never_follows_a_junction() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("victim.txt"), b"precious").unwrap();
    let dir = tmp.path().join("game");
    std::fs::create_dir_all(&dir).unwrap();
    junction(&dir.join("Data"), &outside);
    std::fs::write(dir.join("game.bin"), b"g").unwrap();
    let file = |name: &str| File { name: name.into(), size: 1, ..Default::default() };
    let m = Manifest { chunks: vec![Chunk { files: vec![file("Data\\victim.txt"), file("game.bin")], ..Default::default() }], ..Default::default() };
    std::fs::write(dir.join(INSTALL_MANIFEST), manifest::encode_container(&m, b"sig")).unwrap();
    let r = uninstall::uninstall(&uninstall_opts(&dir, vec![]), &MemoryRegistry::default(), &VecSink::default()).unwrap();
    assert_eq!(r.removed_files, 1);
    assert_eq!(std::fs::read(outside.join("victim.txt")).unwrap(), b"precious");
    assert!(dir.join("Data").exists(), "the junction itself is left too");
}

// ───────────────────────────── the pieces ─────────────────────────────

#[test]
fn chunk_selection_by_language() {
    let chunk = |t: i32, lang: Option<&str>| Chunk { r#type: t, language: lang.map(String::from), ..Default::default() };
    assert!(install::chunk_selected(&chunk(0, None), "en-US"));
    assert!(install::chunk_selected(&chunk(0, Some("en-US")), "en-US"));
    assert!(!install::chunk_selected(&chunk(0, Some("fr-FR")), "en-US"));
    assert!(install::chunk_selected(&chunk(1, Some("en-us")), "en-US"));
    assert!(!install::chunk_selected(&chunk(1, None), "en-US"), "optional content isn't installed by default");
}

#[test]
fn ndjson_events_are_one_ascii_object_per_line() {
    let sink = NdjsonSink::new(Vec::<u8>::new());
    sink.emit(Event::Phase { product_id: PID, phase: Phase::Downloading });
    sink.emit(Event::InstallFinished {
        product_id: PID,
        ok: false,
        manifest: None,
        install_dir: Some("C:\\Jeux\\Été".into()),
        up_to_date: false,
        downloaded: 0,
        error: Some(daisy_daemon::events::ErrorInfo { kind: ErrorKind::NotOwned, message: "nope".into() }),
    });
    sink.emit(Event::UninstallFinished { product_id: PID, ok: true, removed_files: 3, kept_files: 1, error: None });
    let out = String::from_utf8(sink.0.into_inner().unwrap()).unwrap();
    assert!(out.is_ascii());
    let lines: Vec<serde_json::Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], serde_json::json!({"type": "Phase", "product_id": 3352, "phase": "downloading"}));
    assert_eq!(lines[1]["type"], "InstallFinished");
    assert_eq!(lines[1]["install_dir"], "C:\\Jeux\\Été");
    assert_eq!(lines[1]["error"]["kind"], "NotOwned");
    assert!(lines[1].get("manifest").is_none() && lines[1].get("up_to_date").is_none());
    assert_eq!(lines[2], serde_json::json!({"type": "UninstallFinished", "product_id": 3352, "ok": true, "removed_files": 3, "kept_files": 1}));
}

#[test]
fn launcher_install_dir_form() {
    use daisy_daemon::launcher_registry::launcher_install_dir;
    assert_eq!(launcher_install_dir(Path::new(r"C:\Games\UNO")), "C:/Games/UNO/");
    assert_eq!(launcher_install_dir(Path::new(r"C:\Games\UNO\")), "C:/Games/UNO/");
}

#[test]
fn memory_registry_round_trip() {
    use daisy_daemon::launcher_registry::InstallRecord;
    let reg = MemoryRegistry::default();
    reg.write_install(1, &InstallRecord { install_dir: "D:\\g".into(), language: "en-US".into() }).unwrap();
    assert_eq!(reg.installs.lock().unwrap().len(), 1);
    reg.remove_install(1).unwrap();
    reg.remove_install(1).unwrap();
    assert!(reg.installs.lock().unwrap().is_empty());
}
