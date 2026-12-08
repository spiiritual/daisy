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
        FakeUrls { base: self.base.clone(), ..Default::default() }
    }
}

/// URLs on the local CDN, signed `sig=<generation>`; the generation goes up when the installer invalidates a path.
#[derive(Default)]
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
            let (mut slices, mut slice_list) = (Vec::new(), Vec::new());
            for chunk in bytes.chunks(SLICE as usize) {
                let blob = ruzstd::encoding::compress_to_vec(chunk, ruzstd::encoding::CompressionLevel::Fastest);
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

async fn run(
    o: &InstallOptions,
    t: &InstallTarget,
    urls: &mut FakeUrls,
    reg: &MemoryRegistry,
) -> (Result<install::InstallReport, InstallError>, Vec<Event>) {
    let sink = VecSink::default();
    let cdn = CdnClient::new().with_retries(3, Duration::from_millis(10));
    let r = install::install(o, t, urls, &cdn, reg, &sink).await;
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

/// A local CDN serving [`game_v1`], a temp install directory and an in-memory registry.
struct Fx {
    cdn: Cdn,
    files: Vec<(&'static str, Vec<u8>)>,
    t: InstallTarget,
    tmp: tempfile::TempDir,
    reg: MemoryRegistry,
}

impl Fx {
    async fn new() -> Self {
        let cdn = Cdn::start().await;
        let files = game_v1();
        let t = target(&files, &cdn);
        Fx { cdn, files, t, tmp: tempfile::tempdir().unwrap(), reg: MemoryRegistry::default() }
    }

    fn dir(&self) -> &Path {
        self.tmp.path()
    }

    /// Install [`game_v1`] with the default options and fresh URLs.
    async fn install(&self) -> (Result<install::InstallReport, InstallError>, Vec<Event>) {
        run(&opts(self.dir()), &self.t, &mut self.cdn.urls(), &self.reg).await
    }

    fn slice_hits(&self) -> usize {
        self.cdn.state.lock().unwrap().slice_hits()
    }

    /// The CDN path of `file`'s `slice`.
    fn slice_path(&self, file: usize, slice: usize) -> String {
        let f = &self.t.manifest.manifest.chunks[0].files[file];
        manifest::slice_path(Some(3), f.slice_list[slice].download_sha1.as_deref().unwrap()).unwrap()
    }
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

fn registry_empty(reg: &MemoryRegistry) -> bool {
    reg.installs.lock().unwrap().is_empty() && reg.uninstalls.lock().unwrap().is_empty()
}

#[tokio::test]
async fn fresh_install_writes_files_state_manifest_and_registry() {
    let fx = Fx::new().await;
    let dir = fx.dir().join("UNO");
    let mut urls = fx.cdn.urls();
    let (r, events) = run(&opts(&dir), &fx.t, &mut urls, &fx.reg).await;
    let r = r.unwrap();

    assert_files(&dir, &fx.files);
    assert_eq!(r.files_total, 5);
    assert_eq!(r.slices_downloaded, 5 + 4 + 3 + 1, "every slice once");
    assert_eq!(r.slices_copied + r.slices_resumed + r.files_unchanged, 0);
    assert_eq!(fx.slice_hits(), 13);
    // URL batches of at most 20.
    assert!(urls.calls.iter().all(|&n| n <= 20), "{:?}", urls.calls);
    assert!(!dir.join(DOWNLOAD_DIR).exists());

    // uplay_install.manifest is the CDN container byte for byte; the state is what the launcher writes.
    assert_eq!(std::fs::read(dir.join(INSTALL_MANIFEST)).unwrap(), fx.t.bytes);
    let s = read_state(&dir);
    assert_eq!(s.manifest_sha1.as_deref(), Some(fx.t.manifest.id.as_str()));
    assert_eq!(s.downloading_sha1, None);
    assert_eq!((s.version, s.uplay_id), (Some(4), Some(PID)));
    assert_eq!(s.selected_language.as_deref(), Some("en-US"));
    assert_eq!(s.installed_languages, vec!["en-US".to_string()]);
    assert_eq!(s.languages, vec!["en-US".to_string()]);
    assert_eq!((s.game_name.as_deref(), s.game_version.as_deref()), (Some("UNO"), Some("1.0")));
    assert_eq!(s.chunks.len(), 1);
    assert!(s.chunks[0].is_required && s.chunks[0].is_downloaded);
    assert_eq!(s.chunks[0].tags.as_deref(), Some("main"));
    assert!(s.install_date.unwrap() > 130_000_000_000_000_000, "a FILETIME after 2012");

    let installs = fx.reg.installs.lock().unwrap();
    assert_eq!(installs[&PID].install_dir, dir);
    assert_eq!(installs[&PID].language, "en-US");
    let apps = fx.reg.uninstalls.lock().unwrap();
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
    let fx = Fx::new().await;
    fx.install().await.0.unwrap();
    let before = fx.slice_hits();
    let (r, events) = fx.install().await;
    let r = r.unwrap();
    assert_eq!((r.files_unchanged, r.slices_downloaded), (5, 0));
    assert_eq!(fx.slice_hits(), before);
    assert!(events.iter().any(|e| matches!(e, Event::InstallStarted { update: true, download_total: 0, .. })));
    assert_files(fx.dir(), &fx.files);
}

#[tokio::test]
async fn resume_keeps_valid_slices_of_an_interrupted_part() {
    let fx = Fx::new().await;
    // An earlier run got Game.exe's slices 0 and 2 right; slice 1 is garbage; the rest never came.
    let exe = &fx.files[0].1;
    let mut part = vec![0u8; exe.len()];
    part[..64].copy_from_slice(&exe[..64]);
    part[64..128].fill(0xEE);
    part[128..192].copy_from_slice(&exe[128..192]);
    let part_path = fx.dir().join(DOWNLOAD_DIR).join("Game.exe.part");
    std::fs::create_dir_all(part_path.parent().unwrap()).unwrap();
    std::fs::write(&part_path, &part).unwrap();
    let r = fx.install().await.0.unwrap();
    assert_eq!(r.slices_resumed, 2);
    assert_eq!(r.slices_downloaded, 13 - 2);
    assert_files(fx.dir(), &fx.files);
    assert!(!part_path.exists());
}

#[tokio::test]
async fn interrupted_install_is_marked_downloading_and_resumes() {
    let fx = Fx::new().await;
    // Every request for level2.pak's first slice fails its checks: the run stops there.
    fx.cdn.state.lock().unwrap().corrupt.insert(fx.slice_path(2, 0), 100);
    let (r, events) = fx.install().await;
    let err = r.unwrap_err();
    assert!(matches!(err, InstallError::Cdn { .. }), "{err:?}");
    assert_eq!(err.kind(), ErrorKind::Integrity);
    assert!(events.iter().any(|e| matches!(e, Event::FileFailed { path, .. } if path == "Data\\level2.pak")));
    let s = read_state(fx.dir());
    assert_eq!(s.downloading_sha1.as_deref(), Some(fx.t.manifest.id.as_str()), "marked in progress");
    assert_eq!(s.manifest_sha1, None);
    assert!(!fx.dir().join(INSTALL_MANIFEST).exists());
    assert!(fx.reg.installs.lock().unwrap().is_empty());

    // The next run downloads only what's missing.
    fx.cdn.state.lock().unwrap().corrupt.clear();
    let hits_before = fx.slice_hits();
    let r = fx.install().await.0.unwrap();
    assert_eq!((fx.slice_hits() - hits_before) as u64, r.slices_downloaded);
    assert!(r.slices_downloaded < 13, "resumed: {r:?}");
    // Files are renamed into place only at the end, so the interrupted run left every slice in a `.part`.
    assert_eq!(r.files_unchanged, 0);
    assert_eq!(r.slices_downloaded + r.slices_resumed + r.slices_copied, 13);
    assert!(r.slices_resumed > 0);
    assert_files(fx.dir(), &fx.files);
    assert_eq!(read_state(fx.dir()).downloading_sha1, None);
}

#[tokio::test]
async fn delta_update_downloads_only_changed_slices() {
    let fx = Fx::new().await;
    fx.install().await.0.unwrap();
    std::fs::write(fx.dir().join("Logs").join("user.log"), b"kept").unwrap();

    // v2: Game.exe's second slice changes; level1.pak moves to Data\Maps\; level2.pak goes; new.dat is new.
    let v1 = &fx.files;
    let mut exe = v1[0].1.clone();
    exe[70] ^= 1;
    let v2 = vec![
        ("Game.exe", exe),
        ("Data\\Maps\\level1.pak", v1[1].1.clone()),
        ("Data\\empty.txt", Vec::new()),
        ("readme.txt", v1[5].1.clone()),
        ("new.dat", data(9, 100)),
    ];
    let t2 = target(&v2, &fx.cdn);
    let before = fx.slice_hits();
    let (r, events) = run(&opts(fx.dir()), &t2, &mut fx.cdn.urls(), &fx.reg).await;
    let r = r.unwrap();
    assert_eq!(r.slices_downloaded, 1 + 2, "Game.exe's changed slice and new.dat's two");
    assert_eq!(fx.slice_hits() - before, 3);
    assert_eq!(r.slices_copied, 4 + 4, "Game.exe's other four slices, and the moved level1.pak");
    assert_eq!(r.files_unchanged, 2, "empty.txt and readme.txt");
    assert_eq!(r.obsolete_removed, 2, "level1.pak at its old place and level2.pak");
    assert_files(fx.dir(), &v2);
    assert!(!fx.dir().join("Data").join("level2.pak").exists());
    assert!(!fx.dir().join("Data").join("level1.pak").exists());
    assert_eq!(std::fs::read(fx.dir().join("Logs").join("user.log")).unwrap(), b"kept");
    assert_eq!(read_state(fx.dir()).manifest_sha1.as_deref(), Some(t2.manifest.id.as_str()));
    assert_eq!(std::fs::read(fx.dir().join(INSTALL_MANIFEST)).unwrap(), t2.bytes);
    assert!(events.iter().any(|e| matches!(e, Event::InstallStarted { update: true, .. })));
}

#[tokio::test]
async fn corrupt_slice_is_fetched_again() {
    let fx = Fx::new().await;
    let path = fx.slice_path(0, 3);
    fx.cdn.state.lock().unwrap().corrupt.insert(path.clone(), 2);
    fx.install().await.0.unwrap();
    assert_eq!(fx.cdn.state.lock().unwrap().hits(&path), 3, "two bad blobs, then a good one");
    assert_files(fx.dir(), &fx.files);
}

#[tokio::test]
async fn an_expired_url_is_asked_for_again() {
    let fx = Fx::new().await;
    fx.cdn.state.lock().unwrap().reject_first_signature = true;
    let mut urls = fx.cdn.urls();
    run(&opts(fx.dir()), &fx.t, &mut urls, &fx.reg).await.0.unwrap();
    assert_eq!(urls.invalidated.len(), 13, "every first URL refused, each asked for again once");
    assert_files(fx.dir(), &fx.files);
}

#[tokio::test]
async fn a_failing_mirror_falls_over_to_the_next() {
    let fx = Fx::new().await;
    let mut urls = FakeUrls { bad_mirror_first: true, ..fx.cdn.urls() };
    let (r, _) = run(&opts(fx.dir()), &fx.t, &mut urls, &fx.reg).await;
    assert_eq!(r.unwrap().slices_downloaded, 13);
    assert_files(fx.dir(), &fx.files);
    assert!(fx.cdn.state.lock().unwrap().hits.keys().any(|k| k.starts_with("bad/")));
}

#[tokio::test]
async fn a_partial_install_leaves_state_and_registry_alone() {
    let fx = Fx::new().await;
    let mut o = opts(fx.dir());
    o.only = Some(Arc::new(|name: &str| name == "readme.txt"));
    let r = run(&o, &fx.t, &mut fx.cdn.urls(), &fx.reg).await.0.unwrap();
    assert!(r.partial);
    assert_eq!((r.files_total, r.slices_downloaded), (1, 1));
    assert_eq!(std::fs::read(fx.dir().join("readme.txt")).unwrap(), fx.files[5].1);
    assert!(!fx.dir().join("Game.exe").exists());
    assert!(!fx.dir().join(INSTALL_STATE).exists() && !fx.dir().join(INSTALL_MANIFEST).exists());
    assert!(registry_empty(&fx.reg));
}

#[tokio::test]
async fn registry_refusal_is_a_warning_not_a_failure() {
    let fx = Fx { reg: MemoryRegistry { deny_writes: true, ..Default::default() }, ..Fx::new().await };
    let (r, events) = fx.install().await;
    let r = r.unwrap();
    assert_eq!(r.warnings.len(), 2, "{:?}", r.warnings);
    assert_eq!(events.iter().filter(|e| matches!(e, Event::Warning { .. })).count(), 2);
    assert_files(fx.dir(), &fx.files);
}

#[tokio::test]
async fn a_short_url_answer_fails_instead_of_installing_zeroes() {
    let fx = Fx::new().await;
    let mut urls = FakeUrls { short_answers: true, ..fx.cdn.urls() };
    let err = run(&opts(fx.dir()), &fx.t, &mut urls, &fx.reg).await.0.unwrap_err();
    assert!(matches!(err, InstallError::Urls(DownloadServiceError::Protocol(_))), "{err:?}");
    assert!(!fx.dir().join("Game.exe").exists(), "no half-written file renamed into place");
    assert!(!fx.dir().join(INSTALL_MANIFEST).exists());
    assert!(fx.reg.installs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn install_refuses_a_directory_holding_another_product() {
    let fx = Fx::new().await;
    fx.install().await.0.unwrap();
    let state_before = std::fs::read(fx.dir().join(INSTALL_STATE)).unwrap();

    // Another game whose manifest has none of these files: installing it here would delete all of them as obsolete.
    let other = target(&[("Other.exe", data(77, 100))], &fx.cdn);
    let mut o = opts(fx.dir());
    o.product_id = 4000;
    let err = run(&o, &other, &mut fx.cdn.urls(), &fx.reg).await.0.unwrap_err();
    assert!(matches!(err, InstallError::OtherProduct { found: PID, wanted: 4000, .. }), "{err:?}");
    assert_eq!(err.kind(), ErrorKind::WrongProduct);
    assert_files(fx.dir(), &fx.files);
    assert!(!fx.dir().join("Other.exe").exists());
    assert_eq!(std::fs::read(fx.dir().join(INSTALL_STATE)).unwrap(), state_before, "state untouched");
    assert!(!fx.reg.installs.lock().unwrap().contains_key(&4000));
}

#[tokio::test]
async fn path_traversal_is_refused_before_anything_is_written() {
    let cdn = Cdn::start().await;
    for evil in ["..\\evil.txt", "Data\\..\\..\\evil.txt", "C:\\evil.txt", "\\evil.txt", "\\\\server\\share\\evil.txt", "CON", "a\\b:stream"] {
        let t = target(&[("ok.txt", data(1, 10)), (evil, data(2, 10))], &cdn);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("game");
        let reg = MemoryRegistry::default();
        let err = run(&opts(&dir), &t, &mut cdn.urls(), &reg).await.0.unwrap_err();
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
    // A junction inside the game, then `uplay_download` as a junction.
    for (game, link, file) in [("game", "Data", "Data\\payload.dll"), ("game2", DOWNLOAD_DIR, "a.bin")] {
        let dir = tmp.path().join(game);
        std::fs::create_dir_all(&dir).unwrap();
        junction(&dir.join(link), &outside);
        let t = target(&[(file, data(1, 100))], &cdn);
        let (r, _) = run(&opts(&dir), &t, &mut cdn.urls(), &MemoryRegistry::default()).await;
        assert_eq!(r.unwrap_err().kind(), ErrorKind::UnsafePath, "{link}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "nothing written outside");
    }
}

fn uninstall_in(dir: &Path, reg: &MemoryRegistry) -> Result<uninstall::UninstallReport, InstallError> {
    uninstall::uninstall(&uninstall_opts(dir, vec![]), reg, &VecSink::default())
}

fn uninstall_opts(dir: &Path, shortcuts: Vec<PathBuf>) -> UninstallOptions {
    UninstallOptions { product_id: PID, install_dir: dir.to_path_buf(), shortcut_dirs: shortcuts }
}

/// [`game_v1`] installed into `<tmp>\UNO`.
async fn installed() -> (Fx, PathBuf) {
    let fx = Fx::new().await;
    let dir = fx.dir().join("UNO");
    run(&opts(&dir), &fx.t, &mut fx.cdn.urls(), &fx.reg).await.0.unwrap();
    (fx, dir)
}

/// A manifest listing `names` (1-byte files), written into `dir`.
fn write_manifest(dir: &Path, names: &[&str]) {
    let files = names.iter().map(|n| File { name: n.to_string(), size: 1, ..Default::default() }).collect();
    let m = Manifest { chunks: vec![Chunk { files, ..Default::default() }], ..Default::default() };
    std::fs::write(dir.join(INSTALL_MANIFEST), manifest::encode_container(&m, b"sig")).unwrap();
}

#[tokio::test]
async fn uninstall_removes_exactly_the_manifest_files() {
    let (fx, dir) = installed().await;
    // The game's saves, and a file next to the install's own.
    std::fs::create_dir_all(dir.join("Saves")).unwrap();
    std::fs::write(dir.join("Saves").join("slot1.sav"), b"progress").unwrap();
    std::fs::write(dir.join("Data").join("user.cfg"), b"cfg").unwrap();
    // Shortcuts the state names: one launches this game, one (same name pattern) launches another.
    let mut s = read_state(&dir);
    s.shortcuts = ["UNO", "Other", "..\\x"].map(|n| state::Shortcut { name: n.into() }).to_vec();
    std::fs::write(dir.join(INSTALL_STATE), s.encode_to_vec()).unwrap();
    let desktop = fx.dir().join("Desktop");
    std::fs::create_dir_all(&desktop).unwrap();
    std::fs::write(desktop.join("UNO.url"), "[InternetShortcut]\r\nURL=uplay://launch/3352/0\r\n").unwrap();
    std::fs::write(desktop.join("Other.url"), "[InternetShortcut]\r\nURL=uplay://launch/9999/0\r\n").unwrap();

    let sink = VecSink::default();
    let r = uninstall::uninstall(&uninstall_opts(&dir, vec![desktop.clone()]), &fx.reg, &sink).unwrap();
    assert_eq!((r.removed_files, r.kept_files, r.removed_shortcuts), (5, 2, 1));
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
    assert!(registry_empty(&fx.reg));
    assert!(sink.events().iter().any(|e| matches!(e, Event::Phase { phase: Phase::Done, .. })));
}

#[tokio::test]
async fn uninstall_of_an_untouched_install_removes_the_directory() {
    let (fx, dir) = installed().await;
    let r = uninstall_in(&dir, &fx.reg).unwrap();
    assert_eq!((r.removed_files, r.kept_files), (5, 0));
    assert!(r.removed_install_dir);
    assert!(!dir.exists());
    assert!(fx.dir().exists());
}

#[tokio::test]
async fn uninstall_without_a_manifest_is_not_installed() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("keep.txt"), b"x").unwrap();
    assert_eq!(uninstall_in(tmp.path(), &MemoryRegistry::default()).unwrap_err().kind(), ErrorKind::NotInstalled);
    assert!(tmp.path().join("keep.txt").exists());
}

#[tokio::test]
async fn uninstall_refuses_another_products_directory() {
    let (fx, dir) = installed().await;
    let o = UninstallOptions { product_id: 4000, ..uninstall_opts(&dir, vec![]) };
    let err = uninstall::uninstall(&o, &fx.reg, &VecSink::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::WrongProduct);
    assert!(dir.join("Game.exe").exists());
}

/// A file the game still has open (no `FILE_SHARE_DELETE`) can't be deleted: uninstall keeps everything that says
/// the game is installed, and succeeds once the file is closed.
#[cfg(windows)]
#[tokio::test]
async fn uninstall_with_a_file_in_use_can_be_run_again() {
    use std::os::windows::fs::OpenOptionsExt;
    let (fx, dir) = installed().await;
    let locked = std::fs::OpenOptions::new().read(true).share_mode(0).open(dir.join("Game.exe")).unwrap();

    let sink = VecSink::default();
    let err = uninstall::uninstall(&uninstall_opts(&dir, vec![]), &fx.reg, &sink).unwrap_err();
    assert!(matches!(&err, InstallError::FilesLeft { failed: 1, first } if first == "Game.exe"), "{err:?}");
    assert_eq!(err.kind(), ErrorKind::Disk);
    assert!(dir.join(INSTALL_MANIFEST).exists() && dir.join(INSTALL_STATE).exists(), "still known as installed");
    assert!(fx.reg.installs.lock().unwrap().contains_key(&PID) && fx.reg.uninstalls.lock().unwrap().contains_key(&PID));
    assert!(!dir.join("readme.txt").exists(), "the other files went");
    assert!(sink.events().iter().any(|e| matches!(e, Event::Warning { message, .. } if message.contains("Game.exe"))));

    drop(locked);
    let r = uninstall_in(&dir, &fx.reg).unwrap();
    assert_eq!(r.removed_files, 1);
    assert!(r.removed_install_dir);
    assert!(registry_empty(&fx.reg));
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
    write_manifest(&dir, &["..\\victim.txt", "game.bin", "C:\\Windows\\win.ini"]);
    let r = uninstall_in(&dir, &MemoryRegistry::default()).unwrap();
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
    write_manifest(&dir, &["Data\\victim.txt", "game.bin"]);
    let r = uninstall_in(&dir, &MemoryRegistry::default()).unwrap();
    assert_eq!(r.removed_files, 1);
    assert_eq!(std::fs::read(outside.join("victim.txt")).unwrap(), b"precious");
    assert!(dir.join("Data").exists(), "the junction itself is left too");
}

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
