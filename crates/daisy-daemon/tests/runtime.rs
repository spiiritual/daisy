//! Zero-Connect `setup`: local harvest, CDN bootstrap from a synthetic NSIS installer served by a mock range fetcher,
//! integrity and signature checks, the never-clobbered backup, restore and status. Nothing here touches the real
//! registry (a `MemoryLauncherKey`), the network or a real Ubisoft Connect install (temp folders only).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use daisy_daemon::commands::find_game_launcher;
use daisy_daemon::launcher_registry::launcher_install_dir;
use daisy_daemon::runtime::{
    self, nsis, Backup, LegacyOrigin, MemoryLauncherKey, RangeFetcher, RuntimeError, RuntimeManifest, SetupEnv, SetupReport,
    SignatureCheck, Source, BACKUP_FILE, RUNTIME_FILES, RUNTIME_MANIFEST, UPC_EXE,
};
use flate2::write::DeflateEncoder;
use flate2::Compression;

const URL: &str = "https://cdn.test/UbisoftConnectInstaller.exe";
/// An `InstallDir` that names no real folder: tests must never read the machine's real Ubisoft Connect install.
const UC_DIR: &str = "C:/daisy-test-no-such-dir-7f3a91/Ubisoft Game Launcher/";

// A synthetic NSIS 3 (Unicode, non-solid zlib) installer, laid out like the official one.

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut e = DeflateEncoder::new(Vec::new(), Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

/// What a test runtime file holds: a fake PE (`MZ…`) or, for `version.txt`, a build number.
fn content(name: &str, flavour: &str) -> Vec<u8> {
    if name == "version.txt" {
        return b"13423".to_vec();
    }
    let mut v = b"MZ".to_vec();
    v.extend(format!("{flavour}:{name}:").into_bytes());
    v.extend((0..20_000u32).map(|i| (i % 97) as u8)); // compressible bulk
    v
}

struct Strings(Vec<u8>);

impl Strings {
    fn new() -> Self {
        Strings(vec![0, 0]) // index 0: ""
    }
    /// A string of literal text, with `$<var>` written as NS_VAR_CODE + its encoded number.
    fn add(&mut self, parts: &[Result<&str, u16>]) -> i32 {
        let at = (self.0.len() / 2) as i32;
        for p in parts {
            match p {
                Ok(text) => text.encode_utf16().for_each(|c| self.0.extend(c.to_le_bytes())),
                Err(var) => {
                    let enc = (var & 0x7F) | 0x80 | (((var >> 7) & 0x7F) << 8) | 0x8000;
                    self.0.extend(3u16.to_le_bytes());
                    self.0.extend(enc.to_le_bytes());
                }
            }
        }
        self.0.extend([0, 0]);
        at
    }
}

/// Files: (name, data, in the install root?). Also a plugin extraction and a `$_OUTDIR\data` subfolder, like the real
/// script. `compress = false` stores blocks raw (allowed by NSIS).
fn installer(files: &[(&str, Vec<u8>, bool)], compress: bool) -> Vec<u8> {
    let mut strings = Strings::new();
    let mut data = Vec::new();
    let mut put = |bytes: &[u8]| -> i32 {
        let off = data.len() as i32;
        if compress {
            let z = deflate(bytes);
            data.extend((z.len() as u32 | 0x8000_0000).to_le_bytes());
            data.extend(z);
        } else {
            data.extend((bytes.len() as u32).to_le_bytes());
            data.extend(bytes);
        }
        off
    };
    let mut entries: Vec<[i32; 7]> = Vec::new();
    // A plugin first: File "$PLUGINSDIR\System.dll" (no SetOutPath).
    let plugin = strings.add(&[Err(26), Ok("\\System.dll")]);
    entries.push([20, 0x0500_0091, plugin, put(b"MZplugin"), -1, -1, 0]);
    let root = strings.add(&[Err(21)]);
    entries.push([11, root, 1, 0, 0, 0, 0]); // SetOutPath $INSTDIR
    for (name, bytes, _) in files.iter().filter(|f| f.2) {
        let n = strings.add(&[Ok(name)]);
        entries.push([20, 0x0500_0090, n, put(bytes), 1, 2, 0]);
    }
    let sub = strings.add(&[Err(31), Ok("\\data")]);
    entries.push([11, sub, 1, 0, 0, 0, 0]); // SetOutPath $_OUTDIR\data
    for (name, bytes, _) in files.iter().filter(|f| !f.2) {
        let n = strings.add(&[Ok(name)]);
        entries.push([20, 0x0500_0090, n, put(bytes), 1, 2, 0]);
    }
    let back = strings.add(&[Err(31)]);
    entries.push([11, back, 1, 0, 0, 0, 0]);
    entries.push([1, 0, 0, 0, 0, 0, 0]); // Return

    // Header: flags, 8 blocks (offset, count), entries, strings.
    let entries_off = 4 + 64;
    let strings_off = entries_off + entries.len() * 28;
    let mut hdr = Vec::new();
    hdr.extend(0u32.to_le_bytes());
    let blocks = [(0, 0), (0, 0), (entries_off, entries.len()), (strings_off, 0), (0, 0), (0, 0), (0, 0), (0, 0)];
    for (o, n) in blocks {
        hdr.extend((o as u32).to_le_bytes());
        hdr.extend((n as u32).to_le_bytes());
    }
    for e in &entries {
        e.iter().for_each(|v| hdr.extend(v.to_le_bytes()));
    }
    hdr.extend(&strings.0);
    let zhdr = deflate(&hdr);

    let mut out = b"MZ".to_vec();
    out.resize(1024, 0x90); // the stub; firstheader is 512-aligned
    let total = 28 + 4 + zhdr.len() + data.len();
    out.extend(0u32.to_le_bytes());
    out.extend(nsis::SIGNATURE);
    out.extend((hdr.len() as u32).to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend((zhdr.len() as u32 | 0x8000_0000).to_le_bytes());
    out.extend(zhdr);
    out.extend(data);
    out
}

fn official_files(flavour: &str) -> Vec<(&'static str, Vec<u8>, bool)> {
    let mut v: Vec<_> = RUNTIME_FILES.iter().map(|f| (f.name, content(f.name, flavour), true)).collect();
    // Things that must never be staged, and a decoy version.txt outside the install root.
    v.push(("UplayWebCore.exe", b"MZwebcore".to_vec(), true));
    v.push(("libcef.dll", b"MZcef".to_vec(), true));
    v.push(("version.txt", b"99999".to_vec(), false));
    v
}

/// Serves `bytes` like an HTTP server answering range requests (clipped at the end of the file).
struct MockCdn {
    bytes: Mutex<Vec<u8>>,
    requests: Mutex<Vec<(u64, u64)>>,
}

impl MockCdn {
    fn new(bytes: Vec<u8>) -> Self {
        MockCdn { bytes: Mutex::new(bytes), requests: Mutex::new(Vec::new()) }
    }
    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl RangeFetcher for MockCdn {
    async fn fetch(&self, url: &str, offset: u64, len: u64) -> Result<Vec<u8>, RuntimeError> {
        assert_eq!(url, URL);
        self.requests.lock().unwrap().push((offset, len));
        let b = self.bytes.lock().unwrap();
        if offset >= b.len() as u64 {
            return Err(RuntimeError::Http { status: 416 });
        }
        let end = (offset + len).min(b.len() as u64);
        Ok(b[offset as usize..end as usize].to_vec())
    }
}

/// Signs every file with its expected signer, except `unsigned` (no valid signature) and `wrong` (someone else).
#[derive(Default)]
struct FakeSigs {
    unsigned: Option<&'static str>,
    wrong: Option<&'static str>,
}

impl SignatureCheck for FakeSigs {
    fn signer(&self, path: &Path) -> Result<String, String> {
        let file = path.file_name().unwrap().to_string_lossy().trim_end_matches(".part").to_string();
        assert!(path.exists(), "the signature is checked on the file on disk");
        if self.unsigned == Some(file.as_str()) {
            return Err("no valid Authenticode signature (WinVerifyTrust 0x800b0100)".into());
        }
        if self.wrong == Some(file.as_str()) {
            return Ok("Someone Else Ltd".into());
        }
        let rf = RUNTIME_FILES.iter().find(|f| f.name == file).expect("only runtime files are checked");
        Ok(rf.signer.expect("data files aren't checked").to_string())
    }
}

struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    runtime: PathBuf,
    backup: PathBuf,
    daemon: PathBuf,
}

fn world() -> World {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let daemon = root.join("target").join("daisy-daemon.exe");
    fs::create_dir_all(daemon.parent().unwrap()).unwrap();
    fs::write(&daemon, b"MZdaisy-daemon build 1").unwrap();
    World { runtime: root.join("daisy").join("runtime"), backup: root.join("daisy").join(BACKUP_FILE), daemon, root, _tmp: tmp }
}

/// A fake Ubisoft Connect folder with every runtime file (plus things that must not be copied).
fn fake_ubisoft_connect(w: &World) -> PathBuf {
    let dir = w.root.join("Ubisoft Game Launcher");
    fs::create_dir_all(&dir).unwrap();
    for f in RUNTIME_FILES {
        fs::write(dir.join(f.name), content(f.name, "local")).unwrap();
    }
    fs::write(dir.join("UplayWebCore.exe"), b"MZwebcore").unwrap();
    fs::write(dir.join("upc.exe"), b"MZgenuine upc").unwrap();
    dir
}

fn env<'a>(key: &'a MemoryLauncherKey, cdn: &'a MockCdn, sigs: &'a FakeSigs, w: &World) -> SetupEnv<'a> {
    SetupEnv { key, fetcher: cdn, signatures: sigs, daemon_exe: w.daemon.clone(), installer_url: URL.into(), legacy: LegacyOrigin::default() }
}

/// `setup` into `dir` with every file properly signed.
async fn setup_in(
    dir: &Path,
    src: Source,
    w: &World,
    key: &MemoryLauncherKey,
    cdn: &MockCdn,
) -> Result<SetupReport, RuntimeError> {
    runtime::setup(src, dir, &w.backup, &env(key, cdn, &FakeSigs::default(), w)).await
}

async fn setup(src: Source, w: &World, key: &MemoryLauncherKey, cdn: &MockCdn) -> Result<SetupReport, RuntimeError> {
    setup_in(&w.runtime, src, w, key, cdn).await
}

/// The official-looking installer, compressed.
fn cdn() -> MockCdn {
    MockCdn::new(installer(&official_files("cdn"), true))
}

/// `InstallDir` naming the (nonexistent) Ubisoft Connect folder.
fn uc_key() -> MemoryLauncherKey {
    MemoryLauncherKey::with(Some(UC_DIR))
}

fn key_for(dir: &Path) -> MemoryLauncherKey {
    MemoryLauncherKey::with(Some(&launcher_install_dir(dir)))
}

/// Writes `InstallDir` as something other than Daisy would.
fn overwrite(key: &MemoryLauncherKey, v: &str) {
    *key.value.lock().unwrap() = Some(v.to_string());
}

fn rt_value(w: &World) -> String {
    launcher_install_dir(&w.runtime)
}

fn backup_original(w: &World) -> Option<String> {
    Backup::load(&w.backup).unwrap().unwrap().original
}

fn no_part_files(dir: &Path) {
    for e in fs::read_dir(dir).unwrap() {
        let n = e.unwrap().file_name().to_string_lossy().to_string();
        assert!(!n.ends_with(".part"), "leftover {n}");
    }
}

#[tokio::test]
async fn cdn_bootstrap_stages_only_the_runtime_files_and_switches_install_dir() {
    let (w, key, cdn) = (world(), uc_key(), cdn());
    let rep = setup(Source::Cdn, &w, &key, &cdn).await.unwrap();

    assert_eq!(rep.source, Some(Source::Cdn));
    assert_eq!(rep.version, "13423", "version.txt from the install root, not the decoy in data\\");
    assert_eq!(rep.staged.len(), RUNTIME_FILES.len());
    for f in RUNTIME_FILES {
        assert_eq!(fs::read(w.runtime.join(f.name)).unwrap(), content(f.name, "cdn"), "{}", f.name);
    }
    for absent in ["UplayWebCore.exe", "libcef.dll", "System.dll"] {
        assert!(!w.runtime.join(absent).exists(), "{absent} must not be staged");
    }
    assert_eq!(fs::read(w.runtime.join(UPC_EXE)).unwrap(), b"MZdaisy-daemon build 1");
    assert!(rep.upc_exe_updated);
    no_part_files(&w.runtime);

    // Manifest: sizes, SHA1s and signers.
    let m = RuntimeManifest::load(&w.runtime).unwrap();
    assert_eq!((m.source.as_str(), m.origin.as_str(), m.version.as_str()), ("cdn", URL, "13423"));
    let r264 = m.files.iter().find(|f| f.name == "uplay_r264.dll").unwrap();
    assert_eq!(r264.size, content("uplay_r264.dll", "cdn").len() as u64);
    assert_eq!(r264.sha1.len(), 40);
    assert_eq!(r264.signer.as_deref(), Some(runtime::UBISOFT_SIGNER));
    let steam = m.files.iter().find(|f| f.name == "steam_api.dll").unwrap();
    assert_eq!(steam.signer.as_deref(), Some(runtime::VALVE_SIGNER));

    // Registry + backup.
    assert_eq!(key.get().as_deref(), Some(rt_value(&w).as_str()));
    assert!(rep.registry_changed && rep.backup_created);
    let b = Backup::load(&w.backup).unwrap().unwrap();
    assert_eq!(b.original.as_deref(), Some(UC_DIR));
    assert_eq!(b.runtime_install_dir, rt_value(&w));
    assert_eq!(b.key, runtime::LAUNCHER_KEY_DISPLAY);

    // Launcher mode from the runtime finds the game starter next to upc.exe.
    assert_eq!(find_game_launcher(std::slice::from_ref(&w.runtime)), Some(w.runtime.join("UbisoftGameLauncher.exe")));
    assert!(runtime::is_runtime_dir(&w.runtime));

    // Range requests only: never the whole installer in one go beyond the 1 MiB probe.
    assert!(cdn.requests.lock().unwrap().iter().all(|&(_, len)| len <= runtime::INSTALLER_PROBE));
}

#[tokio::test]
async fn cdn_reads_stored_blocks_too() {
    let w = world();
    // The header is compressed; the file blocks are stored.
    let cdn = MockCdn::new(installer(&official_files("raw"), false));
    let rep = setup(Source::Cdn, &w, &MemoryLauncherKey::with(None), &cdn).await.unwrap();
    assert_eq!(fs::read(w.runtime.join("uplay_r2.dll")).unwrap(), content("uplay_r2.dll", "raw"));
    assert_eq!(rep.version, "13423");
}

#[tokio::test]
async fn cdn_corrupt_block_fails_integrity_and_changes_nothing() {
    let (w, key) = (world(), uc_key());
    let mut bytes = installer(&official_files("cdn"), true);
    // Find uplay_r264.dll's block through the index and mangle the middle of its deflate stream.
    let index = runtime::read_installer_index(&MockCdn::new(bytes.clone()), URL).await.unwrap();
    let e = index.files.iter().find(|e| e.name == "uplay_r264.dll").unwrap();
    let at = (index.data_start + e.offset as u64) as usize;
    let len = (u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) & 0x7FFF_FFFF) as usize;
    for b in &mut bytes[at + 4 + len / 3..at + 4 + len / 3 + 8] {
        *b ^= 0xA5;
    }
    let err = setup(Source::Cdn, &w, &key, &MockCdn::new(bytes)).await.unwrap_err();
    assert!(matches!(err, RuntimeError::Integrity { ref file, .. } if file == "uplay_r264.dll"), "{err:?}");
    assert_eq!(err.kind(), "integrity");
    assert_eq!(key.get().as_deref(), Some(UC_DIR), "registry untouched");
    assert_eq!(key.write_count(), 0);
    assert!(!w.backup.exists(), "no backup before the runtime is complete");
    assert!(!w.runtime.join("uplay_r264.dll").exists());
    assert!(!w.runtime.join(RUNTIME_MANIFEST).exists());
    no_part_files(&w.runtime);
}

#[tokio::test]
async fn cdn_truncated_installer_is_refused() {
    let (w, key) = (world(), uc_key());
    let mut bytes = installer(&official_files("cdn"), true);
    bytes.truncate(bytes.len() - 100); // the last file's block is cut short
    let err = setup(Source::Cdn, &w, &key, &MockCdn::new(bytes)).await.unwrap_err();
    assert!(matches!(err, RuntimeError::Integrity { .. } | RuntimeError::Installer(_)), "{err:?}");
    assert_eq!(key.write_count(), 0);
}

#[tokio::test]
async fn cdn_missing_runtime_file_and_non_nsis_are_reported() {
    let (w, key) = (world(), uc_key());
    let files: Vec<_> = official_files("cdn").into_iter().filter(|f| f.0 != "uplay_aux_r164.dll").collect();
    let err = setup(Source::Cdn, &w, &key, &MockCdn::new(installer(&files, true))).await.unwrap_err();
    assert!(matches!(&err, RuntimeError::Installer(m) if m.contains("uplay_aux_r164.dll")), "{err:?}");

    let err = setup(Source::Cdn, &w, &key, &MockCdn::new(vec![0x4D; 4096])).await.unwrap_err();
    assert_eq!(err.kind(), "installer_format", "{err}");
    assert_eq!(key.write_count(), 0);
}

#[tokio::test]
async fn unsigned_or_wrongly_signed_files_are_refused() {
    for sigs in [FakeSigs { unsigned: Some("uplay_r2.dll"), wrong: None }, FakeSigs { unsigned: None, wrong: Some("steam_api.dll") }] {
        let (w, key, cdn) = (world(), uc_key(), cdn());
        let err = runtime::setup(Source::Cdn, &w.runtime, &w.backup, &env(&key, &cdn, &sigs, &w)).await.unwrap_err();
        let bad = sigs.unsigned.or(sigs.wrong).unwrap();
        assert!(matches!(&err, RuntimeError::Signature { file, .. } if file == bad), "{err:?}");
        assert_eq!(err.kind(), "signature");
        assert!(!w.runtime.join(bad).exists(), "{bad} must not be put in place");
        no_part_files(&w.runtime);
        assert_eq!(key.write_count(), 0);
        assert!(!w.backup.exists());
    }
}

#[tokio::test]
async fn local_harvest_copies_read_only_and_verifies() {
    let w = world();
    let uc = fake_ubisoft_connect(&w);
    let before: Vec<_> = fs::read_dir(&uc).unwrap().map(|e| e.unwrap().path()).collect();
    let mtimes: Vec<_> = before.iter().map(|p| fs::metadata(p).unwrap().modified().unwrap()).collect();
    let cdn = MockCdn::new(Vec::new());

    // auto: Ubisoft Connect is there, so local.
    let rep = setup(Source::Auto, &w, &key_for(&uc), &cdn).await.unwrap();
    assert_eq!(rep.source, Some(Source::Local));
    assert_eq!(rep.origin.as_deref(), Some(uc.display().to_string().as_str()));
    assert_eq!(cdn.request_count(), 0, "no network for a local harvest");
    for f in RUNTIME_FILES {
        assert_eq!(fs::read(w.runtime.join(f.name)).unwrap(), content(f.name, "local"));
    }
    assert!(!w.runtime.join("UplayWebCore.exe").exists());
    assert_eq!(fs::read(w.runtime.join(UPC_EXE)).unwrap(), b"MZdaisy-daemon build 1", "ours, not the genuine upc.exe");
    assert_eq!(RuntimeManifest::load(&w.runtime).unwrap().source, "local");

    // The Ubisoft Connect folder is untouched.
    let after: Vec<_> = fs::read_dir(&uc).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(before, after);
    for (p, t) in before.iter().zip(mtimes) {
        assert_eq!(fs::metadata(p).unwrap().modified().unwrap(), t, "{}", p.display());
    }
    assert_eq!(fs::read(uc.join("upc.exe")).unwrap(), b"MZgenuine upc");
    assert_eq!(backup_original(&w), Some(launcher_install_dir(&uc)));
}

#[tokio::test]
async fn local_without_ubisoft_connect_is_an_error_and_auto_falls_back_to_cdn() {
    let (w, cdn) = (world(), cdn());
    let uc = fake_ubisoft_connect(&w);
    fs::remove_file(uc.join("UbisoftGameLauncher.exe")).unwrap();
    let key = key_for(&uc);

    let err = setup(Source::Local, &w, &key, &cdn).await.unwrap_err();
    assert_eq!(err.kind(), "no_local_launcher");
    assert!(err.to_string().contains("--source cdn"));
    assert_eq!(key.write_count(), 0);

    let rep = setup(Source::Auto, &w, &key, &cdn).await.unwrap();
    assert_eq!(rep.source, Some(Source::Cdn));
    assert!(cdn.request_count() > 0);

    // No InstallDir at all (Ubisoft Connect never installed): auto = cdn, and the backup records "no value".
    let w2 = world();
    let rep = setup(Source::Auto, &w2, &MemoryLauncherKey::with(None), &cdn).await.unwrap();
    assert_eq!(rep.source, Some(Source::Cdn));
    assert_eq!(backup_original(&w2), None);
}

#[tokio::test]
async fn rerunning_setup_never_overwrites_the_backup() {
    let (w, key, cdn) = (world(), uc_key(), cdn());
    setup(Source::Cdn, &w, &key, &cdn).await.unwrap();
    let first = fs::read(&w.backup).unwrap();
    let requests = cdn.request_count();

    // Again: already pointing at the runtime, runtime complete, backup kept byte for byte, nothing downloaded.
    let rep = setup(Source::Auto, &w, &key, &cdn).await.unwrap();
    assert!(!rep.registry_changed && !rep.backup_created && rep.source.is_none() && rep.staged.is_empty());
    assert_eq!(rep.original_install_dir.as_deref(), Some(UC_DIR));
    assert_eq!(cdn.request_count(), requests);
    assert_eq!(fs::read(&w.backup).unwrap(), first);

    // Something else (a Ubisoft Connect reinstall) rewrote InstallDir: setup switches it back, keeps the backup, warns.
    overwrite(&key, "D:/Other/");
    let rep = setup(Source::Cdn, &w, &key, &cdn).await.unwrap();
    assert!(rep.registry_changed && !rep.backup_created);
    assert_eq!(rep.warnings.len(), 1, "{:?}", rep.warnings);
    assert_eq!(fs::read(&w.backup).unwrap(), first, "never overwritten");
    assert_eq!(key.get().as_deref(), Some(rt_value(&w).as_str()));
}

#[tokio::test]
async fn restore_puts_the_original_back_and_removes_the_backup() {
    let (w, key, cdn) = (world(), uc_key(), cdn());
    setup(Source::Cdn, &w, &key, &cdn).await.unwrap();

    let rep = runtime::restore(&w.backup, None, &key).unwrap();
    assert_eq!(rep.install_dir.as_deref(), Some(UC_DIR));
    assert!(rep.registry_changed);
    assert_eq!(key.get().as_deref(), Some(UC_DIR));
    assert!(!w.backup.exists());
    assert!(w.runtime.join("uplay_r264.dll").exists(), "the runtime folder is left alone");

    // Nothing left to restore.
    assert_eq!(runtime::restore(&w.backup, None, &key).unwrap_err().kind(), "no_backup");

    // Setup again after a restore: a fresh backup of the (restored) original.
    setup(Source::Auto, &w, &key, &cdn).await.unwrap();
    assert_eq!(backup_original(&w).as_deref(), Some(UC_DIR));
}

#[tokio::test]
async fn restore_of_no_original_value_deletes_it() {
    let (w, key) = (world(), MemoryLauncherKey::with(None));
    setup(Source::Cdn, &w, &key, &cdn()).await.unwrap();
    assert!(key.get().is_some());
    assert_eq!(runtime::restore(&w.backup, None, &key).unwrap().install_dir, None);
    assert_eq!(key.get(), None);
}

#[tokio::test]
async fn restore_refuses_when_something_else_changed_install_dir() {
    let (w, key) = (world(), uc_key());
    setup(Source::Cdn, &w, &key, &cdn()).await.unwrap();
    overwrite(&key, "E:/Ubisoft/");
    let writes = key.write_count();
    let err = runtime::restore(&w.backup, None, &key).unwrap_err();
    assert_eq!(err.kind(), "changed_elsewhere");
    assert!(err.to_string().contains("E:/Ubisoft/"));
    assert_eq!(key.get().as_deref(), Some("E:/Ubisoft/"));
    assert_eq!(key.write_count(), writes);
    assert!(w.backup.exists(), "backup kept");

    // Already back at the original (e.g. Ubisoft Connect reinstalled to the same place): just drop the backup.
    overwrite(&key, UC_DIR);
    assert!(!runtime::restore(&w.backup, None, &key).unwrap().registry_changed);
    assert!(!w.backup.exists());
}

/// An older Daisy's per-user setup: a runtime in `<root>\LocalAppData\daisy\runtime` that `InstallDir` names, and
/// (if `original`) that setup's backup of the Ubisoft Connect folder it replaced.
struct Legacy {
    runtime: PathBuf,
    backup: PathBuf,
}

fn legacy_setup(w: &World, original: Option<&str>) -> Legacy {
    let data = w.root.join("LocalAppData").join("daisy");
    let runtime = data.join("runtime");
    fs::create_dir_all(&runtime).unwrap();
    fs::write(runtime.join(RUNTIME_MANIFEST), "{}").unwrap();
    let backup = data.join(BACKUP_FILE);
    if let Some(o) = original {
        let b = Backup {
            format: 1,
            key: runtime::LAUNCHER_KEY_DISPLAY.into(),
            value: "InstallDir".into(),
            original: Some(o.into()),
            runtime_install_dir: launcher_install_dir(&runtime),
            created_unix: 1,
        };
        assert!(b.create(&backup).unwrap());
    }
    Legacy { runtime, backup }
}

fn legacy_env<'a>(key: &'a MemoryLauncherKey, cdn: &'a MockCdn, sigs: &'a FakeSigs, w: &World, legacy: LegacyOrigin) -> SetupEnv<'a> {
    SetupEnv { legacy, ..env(key, cdn, sigs, w) }
}

#[tokio::test]
async fn migrating_from_a_legacy_per_user_runtime_records_ubisoft_connect_never_the_old_runtime() {
    let (w, cdn, sigs) = (world(), cdn(), FakeSigs::default());
    let uc = fake_ubisoft_connect(&w);
    // The older setup's backup, written the way it wrote paths (backslashes).
    let uc_original = format!(r"{}\", uc.display());
    let old = legacy_setup(&w, Some(&uc_original));
    let key = key_for(&old.runtime);
    let legacy = LegacyOrigin { user_backup: Some(old.backup.clone()), standard_dir: None };

    let rep = runtime::setup(Source::Auto, &w.runtime, &w.backup, &legacy_env(&key, &cdn, &sigs, &w, legacy.clone())).await.unwrap();
    // The machine backup records the Ubisoft Connect folder the old setup replaced, not the old runtime.
    assert_eq!(backup_original(&w).as_deref(), Some(uc_original.as_str()));
    assert_eq!(rep.original_install_dir.as_deref(), Some(uc_original.as_str()));
    assert!(rep.backup_created && rep.registry_changed);
    assert!(rep.warnings.iter().any(|m| m.contains("older Daisy runtime")), "{:?}", rep.warnings);
    // `auto` found the real Ubisoft Connect folder through it, and copied the runtime from there.
    assert_eq!(rep.source, Some(Source::Local));
    assert_eq!(cdn.request_count(), 0);
    assert_eq!(key.get(), Some(rt_value(&w)));
    assert!(old.backup.exists(), "the old backup is left as it was");

    // Restore: back to the real Ubisoft Connect folder, not the old runtime.
    let r = runtime::restore(&w.backup, legacy.user_backup.as_deref(), &key).unwrap();
    assert_eq!(key.get().as_deref(), Some(uc_original.as_str()));
    assert!(r.registry_changed && !w.backup.exists());
    assert_eq!(r.backup_removed, w.backup);
}

#[tokio::test]
async fn a_legacy_runtime_without_its_backup_falls_back_to_the_standard_folder_then_to_nothing() {
    let (w, cdn, sigs) = (world(), cdn(), FakeSigs::default());
    let old = legacy_setup(&w, None);
    let standard = w.root.join("Program Files (x86)").join(runtime::STANDARD_LAUNCHER_SUBDIR);

    // No standard folder either: nothing is recorded (restore removes InstallDir), with a warning.
    let key = key_for(&old.runtime);
    let legacy = LegacyOrigin { user_backup: Some(old.backup.clone()), standard_dir: Some(standard.clone()) };
    let rep = runtime::setup(Source::Cdn, &w.runtime, &w.backup, &legacy_env(&key, &cdn, &sigs, &w, legacy.clone())).await.unwrap();
    assert_eq!(backup_original(&w), None, "never the old runtime");
    assert!(rep.warnings.iter().any(|m| m.contains("no Ubisoft Connect folder")), "{:?}", rep.warnings);
    runtime::restore(&w.backup, None, &key).unwrap();
    assert_eq!(key.get(), None);

    // Ubisoft Connect in its standard folder: that is recorded.
    fs::create_dir_all(&standard).unwrap();
    let key = key_for(&old.runtime);
    runtime::setup(Source::Cdn, &w.runtime, &w.backup, &legacy_env(&key, &cdn, &sigs, &w, legacy)).await.unwrap();
    assert_eq!(backup_original(&w), Some(launcher_install_dir(&standard)));
    runtime::restore(&w.backup, None, &key).unwrap();
    assert_eq!(key.get(), Some(launcher_install_dir(&standard)));

    // An old backup whose original is itself a Daisy runtime is no better than none.
    let w2 = world();
    let old2 = legacy_setup(&w2, Some(&launcher_install_dir(&old.runtime)));
    let key = key_for(&old2.runtime);
    let legacy = LegacyOrigin { user_backup: Some(old2.backup.clone()), standard_dir: Some(standard.clone()) };
    runtime::setup(Source::Cdn, &w2.runtime, &w2.backup, &legacy_env(&key, &cdn, &sigs, &w2, legacy)).await.unwrap();
    assert_eq!(backup_original(&w2), Some(launcher_install_dir(&standard)));

    // A real Ubisoft Connect InstallDir is still recorded as is, whatever the old setup left behind.
    let w3 = world();
    let key = uc_key();
    let legacy = LegacyOrigin { user_backup: Some(old2.backup.clone()), standard_dir: Some(standard) };
    runtime::setup(Source::Cdn, &w3.runtime, &w3.backup, &legacy_env(&key, &cdn, &sigs, &w3, legacy)).await.unwrap();
    assert_eq!(backup_original(&w3).as_deref(), Some(UC_DIR));
}

#[tokio::test]
async fn restore_without_a_machine_backup_uses_the_legacy_per_user_one() {
    let w = world();
    let uc_original = r"C:\daisy-test-no-such-dir-7f3a91\Ubisoft Game Launcher\";
    let old = legacy_setup(&w, Some(uc_original));
    let key = key_for(&old.runtime);

    // InstallDir still names the old runtime and only the old setup's backup exists: that one is restored.
    let r = runtime::restore(&w.backup, Some(&old.backup), &key).unwrap();
    assert_eq!(key.get().as_deref(), Some(uc_original));
    assert_eq!((r.install_dir.as_deref(), r.registry_changed), (Some(uc_original), true));
    assert_eq!(r.backup_removed, old.backup);
    assert!(!old.backup.exists());

    // InstallDir not a Daisy runtime (Ubisoft Connect already back): the old backup isn't touched.
    let w2 = world();
    let old = legacy_setup(&w2, Some(uc_original));
    assert_eq!(runtime::restore(&w.backup, Some(&old.backup), &uc_key()).unwrap_err().kind(), "no_backup");
    assert!(old.backup.exists());
    // Neither backup: nothing to restore.
    assert_eq!(runtime::restore(&w.backup, None, &key_for(&old.runtime)).unwrap_err().kind(), "no_backup");
}

#[tokio::test]
async fn unelevated_setup_fails_fast_before_downloading_or_writing_anything() {
    let (w, cdn) = (world(), cdn());
    let key = MemoryLauncherKey { deny_writes: true, ..uc_key() };
    let err = setup(Source::Cdn, &w, &key, &cdn).await.unwrap_err();
    assert_eq!(err, RuntimeError::NeedsElevation { action: format!(r"writing {}\InstallDir", runtime::LAUNCHER_KEY_DISPLAY) });
    assert_eq!(err.kind(), "needs_elevation");
    let msg = err.to_string();
    assert!(msg.contains("administrator") && msg.contains("HKEY_LOCAL_MACHINE") && msg.contains("InstallDir"), "{msg}");
    assert_eq!(key.get().as_deref(), Some(UC_DIR));
    assert_eq!(cdn.request_count(), 0, "nothing downloaded");
    assert!(!w.runtime.exists(), "runtime folder not even created");
    assert!(!w.backup.exists(), "no backup");

    let rep = setup(Source::Auto, &w, &uc_key(), &cdn).await.unwrap();
    assert!(rep.registry_changed && rep.backup_created);
    assert_eq!(backup_original(&w).as_deref(), Some(UC_DIR));

    // Restore without elevation: same kind of error, nothing changed, backup kept.
    let unelevated = MemoryLauncherKey { deny_writes: true, ..MemoryLauncherKey::with(Some(&rt_value(&w))) };
    let err = runtime::restore(&w.backup, None, &unelevated).unwrap_err();
    assert_eq!(err, RuntimeError::NeedsElevation { action: format!(r"restoring {}\InstallDir", runtime::LAUNCHER_KEY_DISPLAY) });
    assert!(err.to_string().contains("administrator"));
    assert_eq!(unelevated.get(), Some(rt_value(&w)));
    assert!(w.backup.exists());
}

#[tokio::test]
async fn status_reports_files_registry_and_backup_and_serializes() {
    let (w, key, cdn) = (world(), uc_key(), cdn());
    let status = || runtime::status(&w.runtime, &w.backup, &key, Some(&w.daemon)).unwrap();
    let st = status();
    assert!(!st.runtime_ready && !st.active && !st.backup_present && !st.upc_outdated);
    assert_eq!(st.install_dir.as_deref(), Some(UC_DIR));
    assert!(st.files.iter().all(|f| !f.ok));

    setup(Source::Cdn, &w, &key, &cdn).await.unwrap();
    let st = status();
    assert!(st.runtime_ready && st.active && st.backup_present, "{st:?}");
    assert!(!st.upc_outdated, "upc.exe is this daisy-daemon.exe");
    assert_eq!(st.backup_original.as_deref(), Some(UC_DIR));

    // An update replaced daisy-daemon.exe (same size, other bytes): the runtime's upc.exe is outdated until setup.
    let original = fs::read(&w.daemon).unwrap();
    let mut newer = original.clone();
    *newer.last_mut().unwrap() ^= 0xff;
    fs::write(&w.daemon, &newer).unwrap();
    assert!(status().upc_outdated);
    // Not checked without a daemon path, nor while the runtime isn't active.
    assert!(!runtime::status(&w.runtime, &w.backup, &key, None).unwrap().upc_outdated);
    let inactive = uc_key();
    assert!(!runtime::status(&w.runtime, &w.backup, &inactive, Some(&w.daemon)).unwrap().upc_outdated);
    fs::write(&w.daemon, &original).unwrap();
    assert!(!status().upc_outdated);
    assert_eq!((st.source.as_deref(), st.version.as_deref()), (Some("cdn"), Some("13423")));
    assert_eq!(st.files.len(), RUNTIME_FILES.len() + 1, "every runtime file plus upc.exe");

    // --json shape.
    let v = serde_json::to_value(&st).unwrap();
    for k in ["runtime_dir", "runtime_ready", "files", "registry_key", "install_dir", "active", "backup_path", "backup_present", "backup_original", "upc_outdated"] {
        assert!(v.get(k).is_some(), "{k} missing from {v}");
    }
    assert_eq!(v["registry_key"], r"HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher\InstallDir");

    // A tampered file shows up.
    fs::OpenOptions::new().append(true).open(w.runtime.join("uplay_r264.dll")).unwrap().write_all(b"x").unwrap();
    fs::remove_file(w.runtime.join("version.txt")).unwrap();
    let st = status();
    assert!(!st.runtime_ready);
    let bad: Vec<_> = st.files.iter().filter(|f| !f.ok).map(|f| (f.name.as_str(), f.problem.clone().unwrap())).collect();
    assert_eq!(bad.len(), 2, "{bad:?}");
    assert!(bad[0].0 == "uplay_r264.dll" && bad[0].1.starts_with("size"));
    assert_eq!(bad[1], ("version.txt", "missing".to_string()));

    // …and `auto` restages a broken runtime.
    assert_eq!(setup(Source::Auto, &w, &key, &cdn).await.unwrap().source, Some(Source::Cdn));
    assert!(status().runtime_ready);

    // Status never writes the registry.
    let writes = key.write_count();
    status();
    assert_eq!(key.write_count(), writes);
}

#[tokio::test]
async fn setup_run_from_the_runtimes_own_upc_exe_and_updates_an_old_copy() {
    let (w, key, cdn) = (world(), uc_key(), cdn());
    setup(Source::Cdn, &w, &key, &cdn).await.unwrap();

    // Run from runtime\upc.exe itself: no self-copy.
    let sigs = FakeSigs::default();
    let mut e = env(&key, &cdn, &sigs, &w);
    e.daemon_exe = w.runtime.join(UPC_EXE);
    assert!(!runtime::setup(Source::Auto, &w.runtime, &w.backup, &e).await.unwrap().upc_exe_updated);

    // A newer daisy-daemon build replaces the old upc.exe.
    fs::write(&w.daemon, b"MZdaisy-daemon build 2").unwrap();
    assert!(setup(Source::Auto, &w, &key, &cdn).await.unwrap().upc_exe_updated);
    assert_eq!(fs::read(w.runtime.join(UPC_EXE)).unwrap(), b"MZdaisy-daemon build 2");
}

/// Snapshot of every file in `dir` (name → bytes).
fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().unwrap().is_file())
        .map(|e| (e.file_name().to_string_lossy().to_string(), fs::read(e.path()).unwrap()))
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn dir_inside_ubisoft_connect_is_refused_and_its_upc_exe_untouched() {
    let (w, cdn) = (world(), cdn());
    let uc = fake_ubisoft_connect(&w);
    let before = snapshot(&uc);

    // InstallDir names Ubisoft Connect (first run), or the backup does (after a setup): the folder itself, any
    // spelling, or a folder inside it.
    let fresh = key_for(&uc);
    let targets = [
        uc.clone(),
        uc.join("runtime"),
        PathBuf::from(launcher_install_dir(&uc).to_uppercase()),
        uc.join("data").join("..").join("runtime2"),
    ];
    for dir in &targets {
        let err = setup_in(dir, Source::Auto, &w, &fresh, &cdn).await.unwrap_err();
        assert_eq!(err.kind(), "would_clobber", "{}: {err}", dir.display());
        assert!(err.to_string().contains("Ubisoft Connect"), "{err}");
    }
    assert_eq!(snapshot(&uc), before, "Ubisoft Connect untouched, upc.exe included");
    assert!(!uc.join("runtime").exists() && !uc.join("runtime2").exists());
    assert_eq!(fresh.write_count(), 0);
    assert_eq!(cdn.request_count(), 0);
    assert!(!w.backup.exists());

    // After a normal setup (InstallDir now the runtime, Ubisoft Connect only in the backup): still refused.
    setup(Source::Auto, &w, &fresh, &cdn).await.unwrap();
    let before = snapshot(&uc);
    assert_eq!(setup_in(&uc, Source::Cdn, &w, &fresh, &cdn).await.unwrap_err().kind(), "would_clobber");
    assert_eq!(snapshot(&uc), before);
    assert_eq!(fs::read(uc.join("upc.exe")).unwrap(), b"MZgenuine upc");
}

#[tokio::test]
async fn dir_with_someone_elses_upc_exe_is_refused() {
    let (w, cdn) = (world(), cdn());
    let key = MemoryLauncherKey::with(None); // InstallDir names nothing: only the upc.exe check can catch this
    let other = w.root.join("SomeLauncher");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("upc.exe"), b"MZsomebody else's upc").unwrap();

    let err = setup_in(&other, Source::Cdn, &w, &key, &cdn).await.unwrap_err();
    assert_eq!(err.kind(), "would_clobber");
    assert!(err.to_string().contains("upc.exe"), "{err}");
    assert_eq!(fs::read(other.join("upc.exe")).unwrap(), b"MZsomebody else's upc");
    assert_eq!(fs::read_dir(&other).unwrap().count(), 1, "nothing staged next to it");
    assert_eq!((key.write_count(), cdn.request_count()), (0, 0));

    // A copy of this very daisy-daemon (e.g. a half-finished earlier setup) is fine to set up over.
    let ours = w.root.join("ours");
    fs::create_dir_all(&ours).unwrap();
    fs::copy(&w.daemon, ours.join("upc.exe")).unwrap();
    setup_in(&ours, Source::Cdn, &w, &key, &cdn).await.unwrap();
    // And a Daisy runtime (has daisy-runtime.json) with an older daisy-daemon build is updated.
    fs::write(&w.daemon, b"MZdaisy-daemon build 2").unwrap();
    assert!(setup_in(&ours, Source::Auto, &w, &key, &cdn).await.unwrap().upc_exe_updated);
}

#[tokio::test]
async fn installer_index_lists_only_root_files() {
    let index = runtime::read_installer_index(&cdn(), URL).await.unwrap();
    let names: Vec<_> = index.files.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"uplay_r264.dll") && names.contains(&"UplayWebCore.exe"));
    assert_eq!(names.iter().filter(|n| **n == "version.txt").count(), 1, "the data\\ decoy is not a root file");
    assert!(!names.iter().any(|n| n.contains("System.dll")), "plugins aren't root files");
}

#[test]
fn save_roots_for_run_prefer_the_original_ubisoft_folder() {
    let t = tempfile::tempdir().unwrap();
    let uc = t.path().join("Ubisoft Game Launcher");
    let rt = t.path().join("runtime");
    fs::create_dir_all(&rt).unwrap();
    fs::write(rt.join(RUNTIME_MANIFEST), "{}").unwrap();
    let rt_value = launcher_install_dir(&rt);
    let backup = Backup {
        format: 1,
        key: runtime::LAUNCHER_KEY_DISPLAY.into(),
        value: "InstallDir".into(),
        original: Some(launcher_install_dir(&uc)),
        runtime_install_dir: rt_value.clone(),
        created_unix: 0,
    };
    // After setup: the backup's original, not InstallDir (the runtime).
    assert_eq!(runtime::original_launcher_dir(Some(&rt_value), Some(&backup)), Some(uc.clone()));
    // No backup, InstallDir is a runtime: no Ubisoft Connect folder.
    assert_eq!(runtime::original_launcher_dir(Some(&rt_value), None), None);
    // No backup, InstallDir is Ubisoft Connect: that.
    assert_eq!(runtime::original_launcher_dir(Some(&launcher_install_dir(&uc)), None), Some(uc));
}

/// Live, read-only, run by hand: `DAISY_TEST_LIVE_CDN=1 cargo test -p daisy-daemon --test runtime -- --ignored live_`.
/// Reads the official installer's index (~1 MiB) and pulls `version.txt` and `uplay_r264.dll` (~0.9 MB) out of it
/// into a temp folder, then checks the DLL's Authenticode signer. Touches no registry and no install.
#[cfg(windows)]
#[tokio::test]
#[ignore]
async fn live_cdn_installer_index_and_signed_dll() {
    if std::env::var_os("DAISY_TEST_LIVE_CDN").is_none() {
        return;
    }
    let fetcher = runtime::HttpRangeFetcher::new();
    let index = runtime::read_installer_index(&fetcher, runtime::INSTALLER_URL).await.unwrap();
    for f in RUNTIME_FILES {
        assert!(index.files.iter().any(|e| e.name.eq_ignore_ascii_case(f.name)), "{} not in the official installer", f.name);
    }
    let version = runtime::fetch_installer_file(&fetcher, runtime::INSTALLER_URL, &index, "version.txt").await.unwrap();
    let version = String::from_utf8(version).unwrap();
    assert!(version.trim().chars().all(|c| c.is_ascii_digit()), "{version:?}");
    let dll = runtime::fetch_installer_file(&fetcher, runtime::INSTALLER_URL, &index, "uplay_r264.dll").await.unwrap();
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("uplay_r264.dll");
    fs::write(&p, &dll).unwrap();
    assert_eq!(runtime::Authenticode.signer(&p).unwrap(), runtime::UBISOFT_SIGNER);
    for name in ["overlay64.dll", "overlay.dll"] {
        let bytes = runtime::fetch_installer_file(&fetcher, runtime::INSTALLER_URL, &index, name).await.unwrap();
        let p = t.path().join(name);
        fs::write(&p, &bytes).unwrap();
        assert_eq!(runtime::Authenticode.signer(&p).unwrap(), runtime::UBISOFT_SIGNER, "{name}");
        println!("live: {name} {} bytes, signed by Ubisoft", bytes.len());
    }
    println!("live: launcher build {}, {} root files, uplay_r264.dll {} bytes", version.trim(), index.files.len(), dll.len());
}

/// The real Authenticode check rejects an unsigned file (a temp file; nothing else is read).
#[cfg(windows)]
#[test]
fn authenticode_rejects_an_unsigned_file() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("fake.dll");
    fs::write(&p, content("fake.dll", "unsigned")).unwrap();
    let e = runtime::Authenticode.signer(&p).unwrap_err();
    assert!(e.contains("WinVerifyTrust"), "{e}");
}
