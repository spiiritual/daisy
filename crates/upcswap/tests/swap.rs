use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use upcswap::{install, restore, status, State, SwapError, LITE_MARKER};

struct Fixture {
    dir: TempDir,
    lite: PathBuf,
}

fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("upc.exe"), b"REAL").unwrap();
    let lite = dir.path().join("lite-build.exe");
    let mut bytes = b"xx".to_vec();
    bytes.extend_from_slice(LITE_MARKER);
    fs::write(&lite, bytes).unwrap();
    Fixture { dir, lite }
}

fn read(dir: &Path, name: &str) -> Vec<u8> {
    fs::read(dir.join(name)).unwrap()
}

#[test]
fn install_then_restore_roundtrip() {
    let f = fixture();
    let d = f.dir.path();
    install(d, &f.lite, false).unwrap();
    assert_eq!(status(d), State::Lite);
    assert_eq!(read(d, "upc.real.exe"), b"REAL");
    restore(d, false).unwrap();
    assert_eq!(status(d), State::Real);
    assert_eq!(read(d, "upc.exe"), b"REAL");
    assert!(!d.join("upc.real.exe").exists());
}

#[test]
fn install_twice_keeps_real() {
    let f = fixture();
    let d = f.dir.path();
    install(d, &f.lite, false).unwrap();
    install(d, &f.lite, false).unwrap();
    assert_eq!(read(d, "upc.real.exe"), b"REAL");
    assert_eq!(status(d), State::Lite);
}

#[test]
fn refuses_while_running() {
    let f = fixture();
    let d = f.dir.path();
    assert!(matches!(install(d, &f.lite, true), Err(SwapError::LauncherRunning)));
    assert_eq!(read(d, "upc.exe"), b"REAL");
    assert!(!d.join("upc.real.exe").exists());
    install(d, &f.lite, false).unwrap();
    assert!(matches!(restore(d, true), Err(SwapError::LauncherRunning)));
    assert_eq!(status(d), State::Lite);
}

#[test]
fn rejects_non_lite_binary() {
    let f = fixture();
    let d = f.dir.path();
    let bogus = d.join("bogus.exe");
    fs::write(&bogus, b"not ours").unwrap();
    assert!(matches!(install(d, &bogus, false), Err(SwapError::NotLiteBinary)));
    assert_eq!(read(d, "upc.exe"), b"REAL");
}

#[test]
fn restore_after_updater_overwrite() {
    let f = fixture();
    let d = f.dir.path();
    install(d, &f.lite, false).unwrap();
    fs::write(d.join("upc.exe"), b"REAL2").unwrap();
    assert!(matches!(status(d), State::Inconsistent(_)));
    restore(d, false).unwrap();
    assert_eq!(read(d, "upc.exe"), b"REAL2");
    assert!(!d.join("upc.real.exe").exists());
    // The older real launcher is set aside, never deleted.
    assert_eq!(read(d, "upc.real.old.exe"), b"REAL");
}

#[test]
fn restore_when_real_is_noop_error() {
    let f = fixture();
    let d = f.dir.path();
    assert!(matches!(restore(d, false), Err(SwapError::NothingToRestore)));
    assert_eq!(read(d, "upc.exe"), b"REAL");
}

#[test]
fn restore_refuses_when_upc_unreadable() {
    use std::os::windows::fs::OpenOptionsExt;
    let f = fixture();
    let d = f.dir.path();
    install(d, &f.lite, false).unwrap();
    // Hold upc.exe open with no sharing, so reading it fails (AV scanner / indexer style).
    let _lock = fs::OpenOptions::new().read(true).share_mode(0).open(d.join("upc.exe")).unwrap();
    assert!(matches!(restore(d, false), Err(SwapError::Io(_))));
    assert!(install(d, &f.lite, false).is_err());
    assert_eq!(read(d, "upc.real.exe"), b"REAL");
}

#[test]
fn future_marker_version_counts_as_lite() {
    let f = fixture();
    let d = f.dir.path();
    install(d, &f.lite, false).unwrap();
    fs::write(d.join("upc.exe"), b"xxUPC-LITE-MARKER-v2").unwrap();
    assert_eq!(status(d), State::Lite);
    restore(d, false).unwrap();
    assert_eq!(read(d, "upc.exe"), b"REAL");
}

#[test]
fn detects_running_process_by_name() {
    let me = std::env::current_exe().unwrap();
    let name = me.file_name().unwrap().to_str().unwrap().to_ascii_uppercase();
    assert!(upcswap::process_running(&name).unwrap());
    assert!(!upcswap::process_running("no-such-process-upclite.exe").unwrap());
}
