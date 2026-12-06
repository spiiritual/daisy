//! Install, update, repair and resume a game from its CDN manifest.
//!
//! 1. **Plan** (blocking, one pass over the disk). For each file of the selected chunks:
//!    - the file is already right (size matches, every slice hashes right) → nothing to do;
//!    - otherwise it is rebuilt in `uplay_download\<name>.part`, slice by slice, from the first source that has the
//!      slice's bytes (checked by SHA1 before use): the `.part` left by an interrupted run, the same range of the
//!      current file, any slice with that SHA1 in a file of the previously installed manifest (delta update), else the
//!      CDN.
//! 2. **Download** the missing slices: URLs from `download_service` in batches ([`URL_BATCH`]), up to
//!    `concurrency` blobs in flight, each checked by [`CdnClient::fetch_slice`] (blob size + `downloadSha1`, decompress,
//!    slice SHA1) and written into every `.part` that needs it. A URL the CDN refuses (expired) is asked for again.
//! 3. **Finalize**: each `.part` is flushed and renamed over its file, files the old manifest had but the new one
//!    hasn't are deleted, `uplay_install.manifest` (the CDN container as is) and `uplay_install.state` are written the way
//!    the launcher writes them, `uplay_download` goes, and the launcher's registry entries are written.
//!
//! Interrupted at any point, a run leaves the old files (or valid `.part`s) and a state whose `downloading_sha1` names
//! the target manifest; the next run picks up from there.
//!
//! Every name from the manifest goes through [`manifest::safe_relative_path`], and no path component below the install
//! directory may be a symlink or junction ([`guarded_path`]).
//!
//! Not done (yet): the manifest's `installRuns` (DirectX and other redistributables), `installRegistry` values,
//! firewall rules and shortcuts; the licences are not accepted on the user's behalf. The real launcher does those the
//! next time it sees the game.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use prost::Message;
use tokio::task::JoinSet;

use crate::cdn::{CdnClient, CdnError, SliceSpec};
use crate::download_service::{DownloadServiceError, UrlSource, URL_BATCH};
use crate::events::{ErrorKind, Event, EventSink, Phase};
use crate::launcher_registry::{InstallRecord, LauncherRegistry, UninstallEntry};
use crate::manifest::{
    self, state, ChunkType, CompressionMethod, DownloadInstallState, ManifestError, ManifestFile, INSTALL_MANIFEST,
    INSTALL_STATE,
};

/// Where `.part` files are built, inside the install directory (as the launcher does).
pub const DOWNLOAD_DIR: &str = "uplay_download";
pub const DEFAULT_CONCURRENCY: usize = 8;
/// `DownloadInstallState.version` as the launcher (build 13423) writes it.
pub const STATE_VERSION: u32 = 4;
const READ_BUF: usize = 1024 * 1024;
/// How often a `.part`'s URL may be asked for again after the CDN refused it.
const URL_RETRIES: u8 = 2;

// ───────────────────────────── errors ─────────────────────────────

#[derive(Debug)]
pub enum InstallError {
    /// A name or path that could escape the install directory.
    UnsafePath(String),
    Manifest(String),
    Unsupported(String),
    NotInstalled(PathBuf),
    Urls(DownloadServiceError),
    /// `file` is the manifest name the slice belongs to (never the URL).
    Cdn { file: String, error: CdnError },
    Io { path: PathBuf, error: io::Error },
    /// The directory's `uplay_install.state` belongs to another product: never install over (or uninstall) it.
    OtherProduct { dir: PathBuf, found: u32, wanted: u32 },
    /// A rebuilt file still misses slices when it should be complete (never renamed into place).
    Incomplete { file: String, missing: usize },
    /// Uninstall: listed files that could not be deleted (in use?). The manifest, state and registry entries are
    /// kept so `uninstall` can be run again.
    FilesLeft { failed: u64, first: String },
}

impl InstallError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            InstallError::UnsafePath(_) => ErrorKind::UnsafePath,
            InstallError::Manifest(_) => ErrorKind::Manifest,
            InstallError::Unsupported(_) => ErrorKind::Unsupported,
            InstallError::NotInstalled(_) => ErrorKind::NotInstalled,
            InstallError::Urls(DownloadServiceError::NotOwned { .. }) => ErrorKind::NotOwned,
            InstallError::Urls(_) => ErrorKind::Network,
            InstallError::Cdn { error: CdnError::Integrity(_) | CdnError::Decompress(_), .. } => ErrorKind::Integrity,
            InstallError::Cdn { error: CdnError::Unsupported(_), .. } => ErrorKind::Unsupported,
            InstallError::Cdn { .. } => ErrorKind::Network,
            InstallError::Io { .. } | InstallError::FilesLeft { .. } => ErrorKind::Disk,
            InstallError::OtherProduct { .. } => ErrorKind::WrongProduct,
            InstallError::Incomplete { .. } => ErrorKind::Integrity,
        }
    }
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InstallError::UnsafePath(e) => write!(f, "refusing unsafe path: {e}"),
            InstallError::Manifest(e) => write!(f, "bad manifest: {e}"),
            InstallError::Unsupported(e) => write!(f, "unsupported: {e}"),
            InstallError::NotInstalled(d) => write!(f, "no {INSTALL_MANIFEST} in {}: not installed there", d.display()),
            InstallError::Urls(e) => write!(f, "{e}"),
            InstallError::Cdn { file, error } => write!(f, "{file}: {error}"),
            InstallError::Io { path, error } => write!(f, "{}: {error}", path.display()),
            InstallError::OtherProduct { dir, found, wanted } => {
                write!(f, "{} holds product {found}, not {wanted}; choose another directory", dir.display())
            }
            InstallError::Incomplete { file, missing } => write!(f, "{file}: {missing} slice(s) still missing; not installed"),
            InstallError::FilesLeft { failed, first } => write!(
                f,
                "{failed} file(s) could not be deleted (first: {first}); close the game and run uninstall again"
            ),
        }
    }
}

impl std::error::Error for InstallError {}

pub(crate) fn io_err(path: &Path, error: io::Error) -> InstallError {
    InstallError::Io { path: path.to_path_buf(), error }
}

fn unsafe_name(e: ManifestError) -> InstallError {
    InstallError::UnsafePath(e.to_string())
}

// ───────────────────────────── path guard ─────────────────────────────

/// A symlink, junction or other reparse point.
pub fn is_link(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    false
}

/// Fail if any existing component of `root\rel` below `root` is a symlink or junction (so nothing written or deleted
/// through it can land outside `root`). `rel` must be relative (as [`manifest::safe_relative_path`] makes them).
pub fn check_no_links(root: &Path, rel: &Path) -> Result<(), InstallError> {
    let mut p = root.to_path_buf();
    for c in rel.components() {
        p.push(c);
        match fs::symlink_metadata(&p) {
            Ok(m) if is_link(&m) => {
                return Err(InstallError::UnsafePath(format!("{} is a symlink or junction", p.display())));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_err(&p, e)),
        }
    }
    Ok(())
}

/// `root` joined with manifest file `name`: [`manifest::safe_relative_path`] plus [`check_no_links`].
pub fn guarded_path(root: &Path, name: &str) -> Result<PathBuf, InstallError> {
    let rel = manifest::safe_relative_path(name).map_err(unsafe_name)?;
    check_no_links(root, &rel)?;
    Ok(root.join(rel))
}

/// `uplay_download\<name>.part`, relative to the install directory.
fn part_rel(name: &str) -> Result<PathBuf, InstallError> {
    let rel = manifest::safe_relative_path(name).map_err(unsafe_name)?;
    let mut s = rel.into_os_string();
    s.push(".part");
    Ok(Path::new(DOWNLOAD_DIR).join(s))
}

/// Remove a file, clearing the read-only attribute if that is what stops it.
pub(crate) fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let mut perms = fs::metadata(path)?.permissions();
            if !perms.readonly() {
                return Err(e);
            }
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            fs::set_permissions(path, perms)?;
            fs::remove_file(path)
        }
        r => r,
    }
}

/// Rename `from` over `to`, clearing a read-only `to` if that is what stops it.
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && to.is_file() => {
            remove_file(to)?;
            fs::rename(from, to)
        }
        r => r,
    }
}

/// Write `bytes` to `path` via a temporary file and a rename, so readers see the old or the new file, never half.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".daisy-tmp");
    let tmp = PathBuf::from(tmp);
    let write = || -> io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        replace_file(&tmp, path)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&tmp);
        io_err(path, e)
    })
}

// ───────────────────────────── hashing and copying ranges ─────────────────────────────

fn sha1(data: &[u8]) -> [u8; 20] {
    sha1_smol::Sha1::from(data).digest().bytes()
}

/// SHA1 of `len` bytes at `offset`; `None` if the file is shorter.
fn hash_range(f: &mut fs::File, offset: u64, len: u64, buf: &mut Vec<u8>) -> io::Result<Option<[u8; 20]>> {
    f.seek(SeekFrom::Start(offset))?;
    let mut h = sha1_smol::Sha1::new();
    buf.resize(READ_BUF, 0);
    let mut left = len;
    while left > 0 {
        let n = left.min(READ_BUF as u64) as usize;
        match f.read_exact(&mut buf[..n]) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        h.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(Some(h.digest().bytes()))
}

/// `len` bytes at `offset` of `path` if they hash to `sha1`.
fn read_verified(path: &Path, offset: u64, len: u64, want: &[u8; 20]) -> Option<Vec<u8>> {
    let mut f = fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start(offset)).ok()?;
    let mut data = vec![0u8; usize::try_from(len).ok()?];
    f.read_exact(&mut data).ok()?;
    (sha1(&data) == *want).then_some(data)
}

fn write_at(path: &Path, offset: u64, data: &[u8]) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    f.write_all(data)
}

// ───────────────────────────── inputs and outputs ─────────────────────────────

/// The manifest to install: the container as downloaded (written as `uplay_install.manifest`) and parsed.
#[derive(Debug, Clone)]
pub struct InstallTarget {
    pub bytes: Vec<u8>,
    pub manifest: ManifestFile,
}

impl InstallTarget {
    pub fn parse(bytes: Vec<u8>) -> Result<Self, InstallError> {
        let manifest = ManifestFile::parse(&bytes).map_err(|e| InstallError::Manifest(e.to_string()))?;
        Ok(Self { bytes, manifest })
    }
}

/// Only files whose manifest name this accepts are installed (a partial install).
pub type FileFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct InstallOptions {
    pub product_id: u32,
    pub install_dir: PathBuf,
    /// `en-US`: picks the language chunks and goes into the state and registry.
    pub language: String,
    /// For the state (`game_name`) and the "Apps" entry.
    pub game_name: Option<String>,
    pub concurrency: usize,
    /// `UninstallString` for the "Apps" entry; `None` writes no entry.
    pub uninstall_command: Option<String>,
    /// A partial install: only these files, and no state, manifest, obsolete-file or registry changes.
    pub only: Option<FileFilter>,
    pub progress_every: Duration,
}

impl InstallOptions {
    pub fn new(product_id: u32, install_dir: impl Into<PathBuf>) -> Self {
        Self {
            product_id,
            install_dir: install_dir.into(),
            language: "en-US".into(),
            game_name: None,
            concurrency: DEFAULT_CONCURRENCY,
            uninstall_command: None,
            only: None,
            progress_every: Duration::from_millis(250),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct InstallReport {
    pub manifest_id: String,
    pub files_total: u64,
    /// Files that were already right.
    pub files_unchanged: u64,
    /// Slices found valid in a `.part` from an earlier, interrupted run.
    pub slices_resumed: u64,
    /// Slices taken from files already on disk (this or the previous version).
    pub slices_copied: u64,
    pub slices_downloaded: u64,
    pub bytes_downloaded: u64,
    /// Files of the previous manifest that the new one doesn't have, deleted.
    pub obsolete_removed: u64,
    pub warnings: Vec<String>,
    pub partial: bool,
}

// ───────────────────────────── chunks and state ─────────────────────────────

/// Whether a chunk is installed for `language`: required chunks in no or this language, optional chunks only in
/// this language.
pub fn chunk_selected(chunk: &manifest::Chunk, language: &str) -> bool {
    let lang_ok = chunk.language.as_deref().is_none_or(|l| l.is_empty() || l.eq_ignore_ascii_case(language));
    let required = chunk.r#type == ChunkType::Required as i32;
    lang_ok && (required || chunk.language.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(language)))
}

/// Now as a Windows FILETIME (100 ns since 1601), what `install_date` holds.
pub fn filetime_now() -> u64 {
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (unix.as_secs() + 11_644_473_600) * 10_000_000 + u64::from(unix.subsec_nanos() / 100)
}

fn text_files(list: &Option<manifest::TextFileList>) -> Option<state::TextFileList> {
    list.as_ref().map(|l| state::TextFileList {
        root_path: l.root_path.clone(),
        files: l.files.iter().map(|f| state::TextFileEntry { file_name: f.file_name.clone(), locale: f.locale.clone() }).collect(),
    })
}

/// `uplay_install.state` after installing `mf`, keeping what the old state had that daisy doesn't manage (licences,
/// installers, shortcuts, registry entries, the original install date).
pub fn installed_state(old: Option<&DownloadInstallState>, mf: &ManifestFile, opts: &InstallOptions) -> DownloadInstallState {
    let m = &mf.manifest;
    let mut s = old.cloned().unwrap_or_default();
    s.manifest_sha1 = Some(mf.id.clone());
    s.downloading_sha1 = None;
    s.version = Some(STATE_VERSION);
    s.selected_language = Some(opts.language.clone());
    s.chunks = m
        .chunks
        .iter()
        .map(|c| state::Chunk {
            chunk_id: c.id,
            is_required: c.r#type == ChunkType::Required as i32,
            is_downloaded: chunk_selected(c, &opts.language),
            language: c.language.clone(),
            uplay_id: c.uplay_id,
            tags: c.tags.clone(),
            uplay_ids: c.uplay_ids.clone(),
        })
        .collect();
    let langs: Vec<String> = m.languages.iter().filter_map(|l| l.code.clone()).collect();
    if !langs.is_empty() {
        s.languages = langs;
    }
    if !s.installed_languages.iter().any(|l| l.eq_ignore_ascii_case(&opts.language)) {
        s.installed_languages.push(opts.language.clone());
    }
    s.downloading_languages.clear();
    if opts.game_name.is_some() {
        s.game_name = opts.game_name.clone();
    }
    s.readme_files = text_files(&m.readme_files).or(s.readme_files);
    s.manual_files = text_files(&m.manual_files).or(s.manual_files);
    s.game_version = m.game_version.clone().or(s.game_version);
    s.uplay_id = Some(opts.product_id);
    s.patch_required = Some(false);
    s.install_date = s.install_date.or_else(|| Some(filetime_now()));
    s
}

// ───────────────────────────── plan ─────────────────────────────

/// One file being rebuilt in `uplay_download`.
#[derive(Debug, Clone)]
struct Rebuild {
    name: String,
    rel: PathBuf,
    part: PathBuf,
    dest: PathBuf,
    /// Slices still to download.
    pending: usize,
}

/// One CDN blob, written to every (file, offset) that has that slice.
#[derive(Debug, Clone)]
struct Download {
    cdn_path: String,
    spec: SliceSpec,
    writes: Vec<(usize, u64)>,
}

#[derive(Debug, Default)]
struct Plan {
    rebuilds: Vec<Rebuild>,
    downloads: Vec<Download>,
    dirs: Vec<PathBuf>,
    files_total: u64,
    files_unchanged: u64,
    bytes_total: u64,
    download_total: u64,
    slices_resumed: u64,
    slices_copied: u64,
}

struct LocalSlice {
    path: PathBuf,
    offset: u64,
    len: u64,
}

/// Slices of the previously installed files that are on disk, by SHA1 (not yet checked: [`read_verified`] does that).
fn local_index(root: &Path, old: Option<&ManifestFile>) -> HashMap<[u8; 20], Vec<LocalSlice>> {
    let mut index: HashMap<[u8; 20], Vec<LocalSlice>> = HashMap::new();
    let Some(old) = old else { return index };
    let slice_size = old.manifest.slice_size();
    for f in old.manifest.files().filter(|f| !f.is_dir) {
        let Ok(path) = guarded_path(root, &f.name) else { continue };
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() == f.size) {
            continue;
        }
        let Ok(layout) = manifest::slice_layout(f, slice_size) else { continue };
        for r in layout {
            index.entry(r.sha1).or_default().push(LocalSlice { path: path.clone(), offset: r.offset, len: r.len });
        }
    }
    index
}

fn make_plan(
    root: &Path,
    mf: &ManifestFile,
    old: Option<&ManifestFile>,
    opts_language: &str,
    only: Option<&FileFilter>,
) -> Result<Plan, InstallError> {
    let m = &mf.manifest;
    let compression = match m.compression() {
        Ok(Some(CompressionMethod::Lzham)) => return Err(InstallError::Unsupported("Lzham-compressed slices".into())),
        Ok(c) => c,
        Err(raw) => return Err(InstallError::Unsupported(format!("compression method {raw}"))),
    };
    let slice_size = m.slice_size();
    let index = local_index(root, old);
    let mut plan = Plan::default();
    let mut by_blob: HashMap<String, usize> = HashMap::new();
    let mut buf = Vec::new();

    let selected = m.chunks.iter().filter(|c| chunk_selected(c, opts_language)).flat_map(|c| c.files.iter());
    for file in selected {
        if only.is_some_and(|f| !f(&file.name)) {
            continue;
        }
        let dest = guarded_path(root, &file.name)?;
        if file.is_dir {
            plan.dirs.push(dest);
            continue;
        }
        let layout = manifest::slice_layout(file, slice_size).map_err(|e| InstallError::Manifest(format!("{}: {e}", file.name)))?;
        plan.files_total += 1;
        plan.bytes_total = plan.bytes_total.saturating_add(file.size);

        // Which slices the current file already has right, in place.
        let mut in_place = vec![false; layout.len()];
        let dest_meta = fs::symlink_metadata(&dest).ok();
        if dest_meta.as_ref().is_some_and(|d| d.is_dir()) {
            return Err(InstallError::UnsafePath(format!("{} is a directory; the manifest has a file there", dest.display())));
        }
        if dest_meta.as_ref().is_some_and(|d| d.is_file() && d.len() == file.size) {
            let mut f = fs::File::open(&dest).map_err(|e| io_err(&dest, e))?;
            for (i, r) in layout.iter().enumerate() {
                in_place[i] = hash_range(&mut f, r.offset, r.len, &mut buf).map_err(|e| io_err(&dest, e))? == Some(r.sha1);
            }
            if in_place.iter().all(|&ok| ok) {
                plan.files_unchanged += 1;
                continue;
            }
        }

        let rel = manifest::safe_relative_path(&file.name).map_err(unsafe_name)?;
        let part_rel = part_rel(&file.name)?;
        check_no_links(root, &part_rel)?;
        let part = root.join(&part_rel);
        if let Some(parent) = part.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
        }
        let existed = part.is_file();
        let mut pf = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&part).map_err(|e| io_err(&part, e))?;
        if pf.metadata().map_err(|e| io_err(&part, e))?.len() != file.size {
            pf.set_len(file.size).map_err(|e| io_err(&part, e))?;
        }
        let idx = plan.rebuilds.len();
        let mut pending = 0;
        for (i, r) in layout.iter().enumerate() {
            if existed && hash_range(&mut pf, r.offset, r.len, &mut buf).map_err(|e| io_err(&part, e))? == Some(r.sha1) {
                plan.slices_resumed += 1;
                continue;
            }
            let local = if in_place[i] {
                read_verified(&dest, r.offset, r.len, &r.sha1)
            } else {
                index.get(&r.sha1).and_then(|cands| cands.iter().filter(|c| c.len == r.len).find_map(|c| read_verified(&c.path, c.offset, c.len, &r.sha1)))
            };
            if let Some(data) = local {
                pf.seek(SeekFrom::Start(r.offset)).and_then(|_| pf.write_all(&data)).map_err(|e| io_err(&part, e))?;
                plan.slices_copied += 1;
                continue;
            }
            let entry = file.slice_list.get(i);
            let download_sha1: Option<[u8; 20]> = entry.and_then(|s| s.download_sha1.as_deref()).and_then(|h| h.try_into().ok());
            let spec = SliceSpec {
                size: r.len,
                sha1: r.sha1,
                download_size: entry.and_then(|s| s.download_size).map(u64::from),
                download_sha1,
                compression,
            };
            // Old manifests without `downloadSha1` name blobs by the slice SHA1 (unconfirmed).
            let cdn_path = manifest::slice_path(m.version, &download_sha1.unwrap_or(r.sha1))
                .ok_or_else(|| InstallError::Manifest(format!("{}: slice {i} has no usable hash", file.name)))?;
            let d = *by_blob.entry(cdn_path.clone()).or_insert_with(|| {
                plan.download_total = plan.download_total.saturating_add(spec.download_size.unwrap_or(spec.size));
                plan.downloads.push(Download { cdn_path, spec, writes: Vec::new() });
                plan.downloads.len() - 1
            });
            plan.downloads[d].writes.push((idx, r.offset));
            pending += 1;
        }
        plan.rebuilds.push(Rebuild { name: file.name.clone(), rel, part, dest, pending });
    }
    Ok(plan)
}

// ───────────────────────────── download ─────────────────────────────

enum TaskError {
    Cdn(CdnError),
    Io(PathBuf, io::Error),
}

struct Counters {
    started: Instant,
    downloaded: u64,
    written: u64,
    files_done: u64,
    last_emit: Option<Instant>,
}

#[allow(clippy::too_many_arguments)]
async fn run_downloads(
    product_id: u32,
    plan: &mut Plan,
    urls: &mut dyn UrlSource,
    cdn: &CdnClient,
    concurrency: usize,
    progress_every: Duration,
    events: &dyn EventSink,
    report: &mut InstallReport,
) -> Result<(), InstallError> {
    let parts: Arc<Vec<PathBuf>> = Arc::new(plan.rebuilds.iter().map(|r| r.part.clone()).collect());
    let mut queue: VecDeque<usize> = (0..plan.downloads.len()).collect();
    let mut ready: VecDeque<(usize, Vec<String>)> = VecDeque::new();
    let mut retries = vec![0u8; plan.downloads.len()];
    let mut set: JoinSet<(usize, Result<u64, TaskError>)> = JoinSet::new();
    let concurrency = concurrency.max(1);
    let bytes_done_before = plan.bytes_total.saturating_sub(plan.downloads.iter().map(|d| d.spec.size * d.writes.len() as u64).sum());
    let mut c = Counters {
        started: Instant::now(),
        downloaded: 0,
        written: bytes_done_before,
        files_done: plan.files_unchanged + plan.rebuilds.iter().filter(|r| r.pending == 0).count() as u64,
        last_emit: None,
    };
    let emit = |c: &mut Counters, plan: &Plan, force: bool| {
        let now = Instant::now();
        if !force && c.last_emit.is_some_and(|t| now.duration_since(t) < progress_every) {
            return;
        }
        c.last_emit = Some(now);
        let secs = now.duration_since(c.started).as_secs_f64();
        events.emit(Event::Progress {
            product_id,
            downloaded: c.downloaded,
            download_total: plan.download_total,
            written: c.written,
            bytes_total: plan.bytes_total,
            files_done: c.files_done,
            files_total: plan.files_total,
            bps: if secs > 0.0 { (c.downloaded as f64 / secs) as u64 } else { 0 },
        });
    };
    emit(&mut c, plan, true);

    loop {
        // Ask for the next batch of URLs only when the ones in hand are used up.
        if ready.is_empty() && !queue.is_empty() && set.len() < concurrency {
            let batch: Vec<usize> = queue.drain(..queue.len().min(URL_BATCH)).collect();
            let paths: Vec<String> = batch.iter().map(|&i| plan.downloads[i].cdn_path.clone()).collect();
            let mirrors = match urls.urls(&paths).await {
                Ok(m) => m,
                Err(e) => {
                    set.abort_all();
                    return Err(InstallError::Urls(e));
                }
            };
            // `zip` would silently drop the paths without an answer, leaving their slices unwritten.
            if mirrors.len() != batch.len() {
                set.abort_all();
                return Err(InstallError::Urls(DownloadServiceError::Protocol(format!(
                    "asked for {} URLs, got {}",
                    batch.len(),
                    mirrors.len()
                ))));
            }
            ready.extend(batch.into_iter().zip(mirrors));
        }
        while set.len() < concurrency {
            let Some((i, mirrors)) = ready.pop_front() else { break };
            let d = &plan.downloads[i];
            let (spec, writes, cdn, parts) = (d.spec.clone(), d.writes.clone(), cdn.clone(), parts.clone());
            set.spawn(async move {
                let data = match cdn.fetch_slice(&mirrors, &spec).await {
                    Ok(d) => d,
                    Err(e) => return (i, Err(TaskError::Cdn(e))),
                };
                let written = tokio::task::spawn_blocking(move || {
                    for (p, off) in &writes {
                        write_at(&parts[*p], *off, &data).map_err(|e| TaskError::Io(parts[*p].clone(), e))?;
                    }
                    Ok(data.len() as u64 * writes.len() as u64)
                })
                .await
                .unwrap_or_else(|e| Err(TaskError::Io(PathBuf::new(), io::Error::other(e.to_string()))));
                (i, written)
            });
        }
        let Some(joined) = set.join_next().await else {
            if queue.is_empty() && ready.is_empty() {
                break;
            }
            continue;
        };
        let (i, result) = joined.map_err(|e| InstallError::Io { path: PathBuf::new(), error: io::Error::other(e.to_string()) })?;
        match result {
            Ok(written) => {
                let d = &plan.downloads[i];
                c.downloaded += d.spec.download_size.unwrap_or(d.spec.size);
                c.written += written;
                report.slices_downloaded += 1;
                report.bytes_downloaded += d.spec.download_size.unwrap_or(d.spec.size);
                for &(r, _) in &d.writes {
                    let rb = &mut plan.rebuilds[r];
                    rb.pending -= 1;
                    if rb.pending == 0 {
                        c.files_done += 1;
                    }
                }
                emit(&mut c, plan, false);
            }
            Err(TaskError::Cdn(e)) if e.url_rejected() && retries[i] < URL_RETRIES => {
                retries[i] += 1;
                tracing::info!(attempt = retries[i], "cdn refused a signed URL; asking download_service again");
                urls.invalidate(std::slice::from_ref(&plan.downloads[i].cdn_path));
                queue.push_front(i);
            }
            Err(e) => {
                set.abort_all();
                let file = plan.downloads[i].writes.first().map(|&(r, _)| plan.rebuilds[r].name.clone()).unwrap_or_default();
                let err = match e {
                    TaskError::Cdn(error) => InstallError::Cdn { file: file.clone(), error },
                    TaskError::Io(path, error) => InstallError::Io { path, error },
                };
                events.emit(Event::FileFailed { product_id, path: file, error: err.to_string() });
                return Err(err);
            }
        }
    }
    emit(&mut c, plan, true);
    Ok(())
}

// ───────────────────────────── finalize ─────────────────────────────

/// Normalized manifest name for set membership (`\`, case-insensitive, no trailing separator).
pub(crate) fn name_key(name: &str) -> String {
    name.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

fn finalize_files(root: &Path, plan: &Plan) -> Result<(), InstallError> {
    // Every slice of every rebuilt file must have arrived: a `.part` is zero-filled where nothing was written.
    if let Some(r) = plan.rebuilds.iter().find(|r| r.pending != 0) {
        return Err(InstallError::Incomplete { file: r.name.clone(), missing: r.pending });
    }
    for dir in &plan.dirs {
        fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
    }
    for r in &plan.rebuilds {
        OpenOptions::new().write(true).open(&r.part).and_then(|f| f.sync_all()).map_err(|e| io_err(&r.part, e))?;
        // The tree may have changed since planning: check again right before writing through it.
        check_no_links(root, &r.rel)?;
        if let Some(parent) = r.dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
        }
        replace_file(&r.part, &r.dest).map_err(|e| io_err(&r.dest, e))?;
    }
    Ok(())
}

/// Delete the files `old` lists that `new` doesn't (case-insensitively); returns how many, and warnings.
fn remove_obsolete(root: &Path, old: &ManifestFile, new: &ManifestFile) -> (u64, Vec<String>) {
    let keep: HashSet<String> = new.manifest.files().map(|f| name_key(&f.name)).collect();
    let (mut removed, mut warnings) = (0, Vec::new());
    for f in old.manifest.files().filter(|f| !f.is_dir && !keep.contains(&name_key(&f.name))) {
        match guarded_path(root, &f.name) {
            Ok(p) => match fs::symlink_metadata(&p) {
                Ok(m) if m.is_file() => match remove_file(&p) {
                    Ok(()) => removed += 1,
                    Err(e) => warnings.push(format!("could not delete obsolete {}: {e}", f.name)),
                },
                _ => {}
            },
            Err(e) => warnings.push(format!("left obsolete {}: {e}", f.name)),
        }
    }
    (removed, warnings)
}

fn remove_download_dir(root: &Path) -> Result<(), String> {
    let dir = root.join(DOWNLOAD_DIR);
    match fs::symlink_metadata(&dir) {
        Ok(m) if is_link(&m) => Err(format!("{} is a link; left alone", dir.display())),
        Ok(m) if m.is_dir() => fs::remove_dir_all(&dir).map_err(|e| format!("could not remove {}: {e}", dir.display())),
        _ => Ok(()),
    }
}

// ───────────────────────────── install ─────────────────────────────

fn read_old(root: &Path) -> Result<(Option<ManifestFile>, Option<DownloadInstallState>), InstallError> {
    for name in [INSTALL_MANIFEST, INSTALL_STATE, DOWNLOAD_DIR] {
        check_no_links(root, Path::new(name))?;
    }
    let old_manifest = match ManifestFile::read(&root.join(INSTALL_MANIFEST)) {
        Ok(m) => Some(m),
        Err(ManifestError::Io(e)) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            tracing::warn!(error = %e, "the installed manifest doesn't parse; installing without it");
            None
        }
    };
    let old_state = manifest::read_install_state(&root.join(INSTALL_STATE)).ok();
    Ok((old_manifest, old_state))
}

/// Install `target` into `opts.install_dir` (fresh, update, repair or resume: the plan works out which).
pub async fn install(
    opts: &InstallOptions,
    target: &InstallTarget,
    urls: &mut dyn UrlSource,
    cdn: &CdnClient,
    registry: &dyn LauncherRegistry,
    events: &dyn EventSink,
) -> Result<InstallReport, InstallError> {
    let pid = opts.product_id;
    let root = opts.install_dir.clone();
    let mf = &target.manifest;
    let partial = opts.only.is_some();
    mf.check_paths().map_err(unsafe_name)?;
    fs::create_dir_all(&root).map_err(|e| io_err(&root, e))?;
    let (old_manifest, old_state) = read_old(&root)?;
    // Another game's install: its old manifest would drive `remove_obsolete` through its files. Refuse outright.
    if let Some(found) = old_state.as_ref().and_then(|s| s.uplay_id).filter(|&id| id != pid) {
        return Err(InstallError::OtherProduct { dir: root, found, wanted: pid });
    }
    let mut report = InstallReport { manifest_id: mf.id.clone(), partial, ..Default::default() };

    // Mark the download in progress (what the launcher does), so an interrupted run is recognisable.
    if !partial {
        let mut s = old_state.clone().unwrap_or_default();
        s.downloading_sha1 = Some(mf.id.clone());
        s.version = Some(STATE_VERSION);
        s.uplay_id = Some(pid);
        write_atomic(&root.join(INSTALL_STATE), &s.encode_to_vec())?;
    }

    events.emit(Event::Phase { product_id: pid, phase: Phase::Planning });
    let mut plan = {
        let (root, mf2, old, lang, only) = (root.clone(), mf.clone(), old_manifest.clone(), opts.language.clone(), opts.only.clone());
        tokio::task::spawn_blocking(move || make_plan(&root, &mf2, old.as_ref(), &lang, only.as_ref()))
            .await
            .map_err(|e| InstallError::Io { path: PathBuf::new(), error: io::Error::other(e.to_string()) })??
    };
    report.files_total = plan.files_total;
    report.files_unchanged = plan.files_unchanged;
    report.slices_resumed = plan.slices_resumed;
    report.slices_copied = plan.slices_copied;
    events.emit(Event::InstallStarted {
        product_id: pid,
        manifest: mf.id.clone(),
        install_dir: root.display().to_string(),
        bytes_total: plan.bytes_total,
        download_total: plan.download_total,
        files_total: plan.files_total,
        update: old_manifest.is_some() || old_state.as_ref().is_some_and(|s| s.manifest_sha1.is_some()),
    });

    if !plan.downloads.is_empty() {
        events.emit(Event::Phase { product_id: pid, phase: Phase::Downloading });
        run_downloads(pid, &mut plan, urls, cdn, opts.concurrency, opts.progress_every, events, &mut report).await?;
    }

    events.emit(Event::Phase { product_id: pid, phase: Phase::Finalizing });
    finalize_files(&root, &plan)?;
    if !partial {
        if let Some(old) = &old_manifest {
            let (n, w) = remove_obsolete(&root, old, mf);
            report.obsolete_removed = n;
            report.warnings.extend(w);
        }
        write_atomic(&root.join(INSTALL_MANIFEST), &target.bytes)?;
        let state = installed_state(old_state.as_ref(), mf, opts);
        write_atomic(&root.join(INSTALL_STATE), &state.encode_to_vec())?;
    }
    if let Err(w) = remove_download_dir(&root) {
        report.warnings.push(w);
    }

    if !partial {
        events.emit(Event::Phase { product_id: pid, phase: Phase::PostInstall });
        let record = InstallRecord { install_dir: root.clone(), language: opts.language.clone() };
        if let Err(e) = registry.write_install(pid, &record) {
            report.warnings.push(format!("could not register the install with the launcher (Installs\\{pid}): {e}"));
        }
        if let Some(cmd) = &opts.uninstall_command {
            let entry = UninstallEntry {
                display_name: opts.game_name.clone().unwrap_or_else(|| format!("Ubisoft product {pid}")),
                install_location: root.clone(),
                uninstall_string: cmd.clone(),
                display_icon: None,
                display_version: mf.manifest.game_version.clone().unwrap_or_default(),
            };
            if let Err(e) = registry.write_uninstall(pid, &entry) {
                report.warnings.push(format!("could not add the \"Apps\" entry (Uplay Install {pid}): {e}"));
            }
        }
        let m = &mf.manifest;
        if !m.install_runs.is_empty() || !m.install_registry.is_empty() || !m.install_firewall_rules.is_empty() {
            report.warnings.push(format!(
                "not run: {} installer(s), {} registry value(s), {} firewall rule(s) from the manifest (the Ubisoft launcher does them on its next start)",
                m.install_runs.len(),
                m.install_registry.len(),
                m.install_firewall_rules.len()
            ));
        }
    }
    for w in &report.warnings {
        events.emit(Event::Warning { product_id: pid, message: w.clone() });
    }
    events.emit(Event::Phase { product_id: pid, phase: Phase::Done });
    Ok(report)
}
