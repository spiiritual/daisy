use std::fs;
use std::path::{Path, PathBuf};

use daisy_daemon::games::{self, discover, find, parse_installs, resolve_executable, InstallEntry};

fn touch(root: &Path, rel: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, b"MZ").unwrap();
}

fn entry(key: &str, dir: Option<&str>) -> InstallEntry {
    InstallEntry { key: key.into(), install_dir: dir.map(String::from) }
}

/// UNO's real layout (product 3352): the game under `Executables\Exe`, a second build in `ExePlus`, crash uploaders
/// beside both, and redistributable installers under `Support`.
fn uno_like(root: &Path) -> PathBuf {
    let dir = root.join("games").join("UNO");
    for f in [
        r"Executables\Exe\crashUploader.exe",
        r"Executables\Exe\UNO.exe",
        r"Executables\ExePlus\crashUploader.exe",
        r"Executables\ExePlus\UNO.exe",
        r"Support\redist\UbisoftConnectInstaller.exe",
        r"Support\redist\directX\DXSETUP.exe",
        r"Support\redist\vsredist\VC_redist.x64.exe",
        "uplay_install.manifest",
    ] {
        touch(&dir, f);
    }
    dir
}

#[test]
fn parses_registry_entries() {
    let entries = vec![
        entry("3352", Some("C:/Program Files (x86)/Ubisoft/Ubisoft Game Launcher/games/UNO/")),
        entry("1843", Some(r"D:\Games\Siege\")),
        entry("not-a-product", Some("C:/x/")),
        entry("4000", None),
        entry("4001", Some("")),
        entry("3352", Some("C:/duplicate/")),
    ];
    assert_eq!(
        parse_installs(&entries),
        vec![
            (1843, PathBuf::from(r"D:\Games\Siege")),
            (3352, PathBuf::from(r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\UNO")),
        ]
    );
    assert!(parse_installs(&[]).is_empty());
}

#[test]
fn finds_unos_executable_without_hardcoding_it() {
    let root = tempfile::tempdir().unwrap();
    let dir = uno_like(root.path());
    assert_eq!(resolve_executable(&dir), Some(dir.join(r"Executables\Exe\UNO.exe")));

    let launcher_style = format!("{}/", dir.to_string_lossy().replace('\\', "/"));
    let registry = vec![entry("3352", Some(&launcher_style))];
    let found = find(&registry, 3352).unwrap().expect("UNO is installed");
    assert_eq!(found.product_id, 3352);
    assert_eq!(found.install_dir, dir);
    assert_eq!(found.name(), "UNO");
    assert_eq!(found.executable, Some(dir.join(r"Executables\Exe\UNO.exe")));
    assert_eq!(find(&registry, 1843).unwrap(), None);
}

#[test]
fn root_layout_skips_helpers_and_prefers_the_install_name() {
    let root = tempfile::tempdir().unwrap();
    // Siege-like: the game at the root beside its BattlEye and Vulkan variants.
    let siege = root.path().join("Tom Clancy's Rainbow Six Siege");
    for f in ["RainbowSix_BE.exe", "RainbowSix_Vulkan.exe", "RainbowSix.exe", "BattlEye\\BEService_x64.exe"] {
        touch(&siege, f);
    }
    assert_eq!(resolve_executable(&siege), Some(siege.join("RainbowSix.exe")));

    // The install directory's name wins even over an alphabetically earlier exe, and across directories.
    let fc = root.path().join("Far Cry 5");
    for f in ["AAA_Tool.exe", r"bin\FarCry5.exe", r"bin\uninstall.exe"] {
        touch(&fc, f);
    }
    assert_eq!(resolve_executable(&fc), Some(fc.join(r"bin\FarCry5.exe")));

    // Nothing but helpers: no executable.
    let empty = root.path().join("Helpers");
    for f in ["crashUploader.exe", "UbisoftConnectInstaller.exe", "readme.txt"] {
        touch(&empty, f);
    }
    assert_eq!(resolve_executable(&empty), None);
    assert_eq!(resolve_executable(&root.path().join("missing")), None);
}

#[test]
fn discover_lists_every_install() {
    let root = tempfile::tempdir().unwrap();
    let uno = uno_like(root.path());
    let broken = root.path().join("games").join("Broken");
    fs::create_dir_all(&broken).unwrap();
    let registry = vec![
        entry("3352", Some(&uno.to_string_lossy())),
        entry("5000", Some(&broken.to_string_lossy())),
    ];
    let list = discover(&registry).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].executable, Some(uno.join(r"Executables\Exe\UNO.exe")));
    assert_eq!((list[1].product_id, list[1].executable.clone()), (5000, None));
}

/// Read-only smoke test of the real registry reader: it must not fail, whatever is (or isn't) installed.
#[cfg(windows)]
#[test]
fn windows_registry_reader_works_on_this_host() {
    use games::InstallRegistry;
    let entries = games::WindowsInstallRegistry.installs().expect("reading HKLM Installs");
    for e in parse_installs(&entries) {
        assert!(e.1.is_absolute(), "{e:?}");
    }
}

/// Read-only: the Ubisoft launcher's install directory, if this host has one, is an absolute path.
#[cfg(windows)]
#[test]
fn ubisoft_launcher_dir_reader_works_on_this_host() {
    if let Some(dir) = games::ubisoft_launcher_dir() {
        assert!(dir.is_absolute(), "{dir:?}");
    }
}
