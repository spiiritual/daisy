//! Uninstall: delete exactly what the install's `uplay_install.manifest` lists, nothing else.
//!
//! - every listed file goes, after [`crate::install::guarded_path`]: an unsafe name, or a path through a symlink or
//!   junction, is skipped (and reported), so nothing outside the install directory is ever touched;
//! - directories go only once empty (deepest first): saves, configs and anything else the game wrote stay, and so
//!   does the install directory if anything is left in it;
//! - then `uplay_download`, `uplay_install.manifest` / `.state`, the `.url` shortcuts the state names (only those that
//!   launch this product), and the launcher's registry entries;
//! - unless a listed file could not be deleted (in use): then all of that stays and the result is
//!   [`InstallError::FilesLeft`], so `uninstall` can be run again once the game is closed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::events::{Event, EventSink, Phase};
use crate::install::{check_no_links, guarded_path, io_err, is_link, remove_file, InstallError, DOWNLOAD_DIR};
use crate::launcher_registry::LauncherRegistry;
use crate::manifest::{self, ManifestError, ManifestFile, INSTALL_MANIFEST, INSTALL_STATE};

/// Largest shortcut file read to check what it launches.
const MAX_SHORTCUT_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone)]
pub struct UninstallOptions {
    pub product_id: u32,
    pub install_dir: PathBuf,
    /// Where to look for the game's `.url` shortcuts.
    pub shortcut_dirs: Vec<PathBuf>,
}

impl UninstallOptions {
    pub fn new(product_id: u32, install_dir: impl Into<PathBuf>) -> Self {
        Self { product_id, install_dir: install_dir.into(), shortcut_dirs: default_shortcut_dirs() }
    }
}

/// The user's and the public desktop, and the Start menu (and its `Ubisoft` folder).
pub fn default_shortcut_dirs() -> Vec<PathBuf> {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let mut dirs = Vec::new();
    if let Some(p) = env("USERPROFILE") {
        dirs.push(p.join("Desktop"));
    }
    if let Some(p) = env("PUBLIC") {
        dirs.push(p.join("Desktop"));
    }
    if let Some(p) = env("APPDATA") {
        let programs = p.join(r"Microsoft\Windows\Start Menu\Programs");
        dirs.push(programs.join("Ubisoft"));
        dirs.push(programs);
    }
    dirs
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct UninstallReport {
    pub removed_files: u64,
    pub removed_dirs: u64,
    /// Files left in the install directory: ones the manifest doesn't list (saves, configs, logs), or that were
    /// skipped (see `warnings`).
    pub kept_files: u64,
    pub removed_shortcuts: u64,
    /// The install directory itself was removed (it ended up empty).
    pub removed_install_dir: bool,
    pub warnings: Vec<String>,
}

/// Files under `dir` (not following links; a link counts as one entry).
fn count_files(dir: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    rd.flatten()
        .map(|e| match fs::symlink_metadata(e.path()) {
            Ok(m) if m.is_dir() && !is_link(&m) => count_files(&e.path()),
            Ok(_) => 1,
            Err(_) => 0,
        })
        .sum()
}

/// Remove `path` if it is a regular file (not a link); `Ok(false)` if there was nothing to remove.
fn remove_plain_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && !is_link(&m) => remove_file(path).map(|_| true),
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether the `.url` file at `path` launches `product_id` (`uplay://launch/<id>/…`).
fn shortcut_launches(path: &Path, product_id: u32) -> bool {
    let Ok(m) = fs::symlink_metadata(path) else { return false };
    if !m.is_file() || is_link(&m) || m.len() > MAX_SHORTCUT_BYTES {
        return false;
    }
    let Ok(bytes) = fs::read(path) else { return false };
    let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
    text.contains(&format!("uplay://launch/{product_id}/"))
}

fn remove_shortcuts(opts: &UninstallOptions, state: Option<&manifest::DownloadInstallState>, report: &mut UninstallReport) {
    let Some(state) = state else { return };
    let mut names: Vec<&str> = state.shortcuts.iter().map(|s| s.name.as_str()).collect();
    names.extend(state.shortcut_name.as_deref());
    names.sort_unstable();
    names.dedup();
    for name in names {
        // A single safe file name, nothing that could point elsewhere.
        let single = manifest::safe_relative_path(name).is_ok_and(|p| p.components().count() == 1);
        if !single {
            report.warnings.push(format!("skipped shortcut with an unsafe name {name:?}"));
            continue;
        }
        for dir in &opts.shortcut_dirs {
            let path = dir.join(format!("{name}.url"));
            if shortcut_launches(&path, opts.product_id) {
                match remove_file(&path) {
                    Ok(()) => report.removed_shortcuts += 1,
                    Err(e) => report.warnings.push(format!("could not delete shortcut {}: {e}", path.display())),
                }
            }
        }
    }
}

/// Uninstall the product installed in `opts.install_dir`.
pub fn uninstall(opts: &UninstallOptions, registry: &dyn LauncherRegistry, events: &dyn EventSink) -> Result<UninstallReport, InstallError> {
    let pid = opts.product_id;
    let root = &opts.install_dir;
    check_no_links(root, Path::new(INSTALL_MANIFEST))?;
    let mf = match ManifestFile::read(&root.join(INSTALL_MANIFEST)) {
        Ok(m) => m,
        Err(ManifestError::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Err(InstallError::NotInstalled(root.clone())),
        Err(e) => return Err(InstallError::Manifest(e.to_string())),
    };
    let state = manifest::read_install_state(&root.join(INSTALL_STATE)).ok();
    if let Some(found) = state.as_ref().and_then(|s| s.uplay_id).filter(|&id| id != pid) {
        return Err(InstallError::OtherProduct { dir: root.clone(), found, wanted: pid });
    }
    events.emit(Event::Phase { product_id: pid, phase: Phase::Uninstalling });
    let mut report = UninstallReport::default();

    // Files, and every directory that holds one (relative, so depth is the component count).
    let mut dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut failed: Vec<String> = Vec::new();
    for f in mf.manifest.files() {
        let rel = match manifest::safe_relative_path(&f.name) {
            Ok(r) => r,
            Err(e) => {
                report.warnings.push(format!("skipped: {e}"));
                continue;
            }
        };
        let mut parent = if f.is_dir { Some(rel.as_path()) } else { rel.parent() };
        while let Some(p) = parent.filter(|p| !p.as_os_str().is_empty()) {
            dirs.insert(p.to_path_buf());
            parent = p.parent();
        }
        if f.is_dir {
            continue;
        }
        let path = match guarded_path(root, &f.name) {
            Ok(p) => p,
            Err(e) => {
                report.warnings.push(format!("skipped {}: {e}", f.name));
                continue;
            }
        };
        match remove_plain_file(&path) {
            Ok(true) => report.removed_files += 1,
            Ok(false) => {}
            Err(e) => {
                report.warnings.push(format!("could not delete {}: {e}", f.name));
                failed.push(f.name.clone());
            }
        }
    }
    // Some files are still there (in use?): keep the manifest, state, registry entries and shortcuts, so the install
    // stays known and `uninstall` can simply be run again.
    if let Some(first) = failed.first() {
        for w in &report.warnings {
            events.emit(Event::Warning { product_id: pid, message: w.clone() });
        }
        return Err(InstallError::FilesLeft { failed: failed.len() as u64, first: first.clone() });
    }
    let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for rel in dirs {
        if check_no_links(root, &rel).is_err() {
            continue;
        }
        let path = root.join(&rel);
        // Only empty directories go; anything the game or the user put there keeps its directory.
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) && fs::remove_dir(&path).is_ok() {
            report.removed_dirs += 1;
        }
    }

    let download_dir = root.join(DOWNLOAD_DIR);
    match fs::symlink_metadata(&download_dir) {
        Ok(m) if is_link(&m) => report.warnings.push(format!("{} is a link; left alone", download_dir.display())),
        Ok(m) if m.is_dir() => {
            if let Err(e) = fs::remove_dir_all(&download_dir) {
                report.warnings.push(format!("could not remove {}: {e}", download_dir.display()));
            }
        }
        _ => {}
    }
    remove_shortcuts(opts, state.as_ref(), &mut report);
    for name in [INSTALL_STATE, INSTALL_MANIFEST] {
        let p = root.join(name);
        remove_plain_file(&p).map_err(|e| io_err(&p, e))?;
    }

    report.kept_files = count_files(root);
    if report.kept_files == 0 && fs::remove_dir(root).is_ok() {
        report.removed_install_dir = true;
    }
    if let Err(e) = registry.remove_install(pid) {
        report.warnings.push(format!("could not remove the launcher's Installs\\{pid} key: {e}"));
    }
    if let Err(e) = registry.remove_uninstall(pid) {
        report.warnings.push(format!("could not remove the \"Uplay Install {pid}\" Apps entry: {e}"));
    }
    for w in &report.warnings {
        events.emit(Event::Warning { product_id: pid, message: w.clone() });
    }
    events.emit(Event::Phase { product_id: pid, phase: Phase::Done });
    Ok(report)
}
