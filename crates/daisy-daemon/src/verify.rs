//! `verify`: check an installed game against its `uplay_install.manifest`, as the launcher's "Verify files" does.
//!
//! Every file the manifest lists is opened, its size compared, and each of its slices re-hashed (SHA1 of the
//! uncompressed bytes) against `File.slices[i]`. Nothing is written. Files the manifest doesn't list (saves, configs,
//! logs) are not looked at. Chunks that `uplay_install.state` says were never downloaded (an optional language, say)
//! are skipped.
//!
//! Files are hashed on several threads; the report lists problems in manifest order.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use crate::manifest::{
    read_install_state, safe_relative_path, slice_layout, DownloadInstallState, File, ManifestError,
    ManifestFile, INSTALL_MANIFEST, INSTALL_STATE,
};

/// Read buffer per hashing thread; slices are hashed incrementally through it.
const READ_BUF: usize = 1024 * 1024;

/// What is wrong with one manifest entry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Issue {
    /// Nothing at the path.
    Missing,
    /// A directory where a file should be, or the other way round.
    WrongType { expected: &'static str },
    SizeMismatch { expected: u64, actual: u64 },
    /// These slices (0-based) hash differently from the manifest.
    CorruptSlices { slices: Vec<usize>, total: usize },
    /// The file couldn't be read.
    Unreadable { error: String },
    /// The manifest's name for it isn't a safe relative path; it was not looked at.
    UnsafePath { error: String },
    /// The manifest's slices don't describe a file of its size; it was not hashed.
    BadLayout { error: String },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Problem {
    /// The manifest's name for the file (backslashes).
    pub path: String,
    pub chunk_id: u32,
    #[serde(flatten)]
    pub issue: Issue,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VerifyReport {
    pub product_id: Option<u32>,
    pub install_dir: String,
    pub manifest_id: String,
    pub game_version: Option<String>,
    /// `uplay_install.state`'s `manifest_sha1`, if there is a state file.
    pub state_manifest_sha1: Option<String>,
    /// `uplay_install.state`'s `uplay_id`.
    pub state_uplay_id: Option<u32>,
    /// Whether the state names this manifest (`None` without a state file).
    pub state_matches_manifest: Option<bool>,
    pub chunks_total: u64,
    /// Chunks skipped because the state marks them not downloaded.
    pub chunks_skipped: u64,
    pub files_total: u64,
    pub files_ok: u64,
    pub dirs_total: u64,
    pub dirs_ok: u64,
    pub slices_total: u64,
    pub slices_ok: u64,
    /// Bytes the checked files should take.
    pub bytes_expected: u64,
    /// Bytes actually read and hashed.
    pub bytes_hashed: u64,
    pub elapsed_ms: u64,
    pub threads: usize,
    pub ok: bool,
    pub problems: Vec<Problem>,
}

impl VerifyReport {
    pub fn is_clean(&self) -> bool {
        self.ok
    }
}

#[derive(Debug)]
pub enum VerifyError {
    /// No `uplay_install.manifest` in the directory.
    NoManifest(PathBuf),
    NotADirectory(PathBuf),
    Manifest { path: PathBuf, error: ManifestError },
    /// The state file exists but doesn't parse.
    State { path: PathBuf, error: ManifestError },
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyError::NoManifest(p) => write!(f, "no {INSTALL_MANIFEST} in {}", p.display()),
            VerifyError::NotADirectory(p) => write!(f, "{} is not a directory", p.display()),
            VerifyError::Manifest { path, error } => write!(f, "{}: {error}", path.display()),
            VerifyError::State { path, error } => write!(f, "{}: {error}", path.display()),
        }
    }
}

impl std::error::Error for VerifyError {}

/// Progress so far, for a status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_hashed: u64,
    pub bytes_total: u64,
}

#[derive(Default)]
pub struct VerifyOptions<'a> {
    pub product_id: Option<u32>,
    /// Hashing threads; 0 picks from the CPU count (at most 8).
    pub threads: usize,
    /// Called from worker threads after each file.
    pub progress: Option<&'a (dyn Fn(Progress) + Sync)>,
}

/// Verify the install in `install_dir` against its own `uplay_install.manifest` (and `uplay_install.state`, if any).
pub fn verify_install(install_dir: &Path, opts: &VerifyOptions<'_>) -> Result<VerifyReport, VerifyError> {
    if !install_dir.is_dir() {
        return Err(VerifyError::NotADirectory(install_dir.to_path_buf()));
    }
    let manifest_path = install_dir.join(INSTALL_MANIFEST);
    if !manifest_path.is_file() {
        return Err(VerifyError::NoManifest(install_dir.to_path_buf()));
    }
    let manifest =
        ManifestFile::read(&manifest_path).map_err(|error| VerifyError::Manifest { path: manifest_path.clone(), error })?;
    let state_path = install_dir.join(INSTALL_STATE);
    let state = if state_path.is_file() {
        Some(read_install_state(&state_path).map_err(|error| VerifyError::State { path: state_path, error })?)
    } else {
        None
    };
    Ok(verify_against(install_dir, &manifest, state.as_ref(), opts))
}

/// One file to look at, with its place in the manifest.
struct Job<'m> {
    order: usize,
    chunk_id: u32,
    file: &'m File,
}

enum Outcome {
    FileOk { slices: u64, bytes: u64 },
    DirOk,
    Bad { problem: Problem, slices_ok: u64, bytes: u64 },
}

/// Verify `install_dir` against an already parsed manifest and state.
pub fn verify_against(
    install_dir: &Path,
    manifest: &ManifestFile,
    state: Option<&DownloadInstallState>,
    opts: &VerifyOptions<'_>,
) -> VerifyReport {
    let started = Instant::now();
    let m = &manifest.manifest;
    let slice_size = m.slice_size();

    let mut jobs = Vec::new();
    let mut chunks_skipped = 0u64;
    for chunk in &m.chunks {
        if state.and_then(|s| s.chunk_downloaded(chunk.id)) == Some(false) {
            chunks_skipped += 1;
            continue;
        }
        for file in &chunk.files {
            jobs.push(Job { order: jobs.len(), chunk_id: chunk.id, file });
        }
    }
    let files_total = jobs.iter().filter(|j| !j.file.is_dir).count() as u64;
    let dirs_total = jobs.len() as u64 - files_total;
    // Sizes come from the manifest: saturate rather than overflow on hostile values.
    let bytes_expected = jobs.iter().filter(|j| !j.file.is_dir).map(|j| j.file.size).fold(0u64, u64::saturating_add);
    let slices_total =
        jobs.iter().filter(|j| !j.file.is_dir).map(|j| j.file.slices.len() as u64).fold(0u64, u64::saturating_add);
    // Biggest files first, so one huge archive doesn't start last and leave the other threads idle.
    jobs.sort_by(|a, b| b.file.size.cmp(&a.file.size).then(a.order.cmp(&b.order)));

    let threads = match opts.threads {
        0 => std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8),
        n => n,
    }
    .min(jobs.len().max(1));

    let next = AtomicUsize::new(0);
    let files_done = AtomicU64::new(0);
    let bytes_done = AtomicU64::new(0);
    let results: Mutex<Vec<(usize, Outcome)>> = Mutex::new(Vec::with_capacity(jobs.len()));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut buf = Vec::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(i) else { break };
                    let outcome = check_one(install_dir, job, slice_size, &mut buf, &bytes_done);
                    if !job.file.is_dir {
                        let done = files_done.fetch_add(1, Ordering::Relaxed) + 1;
                        if let Some(cb) = opts.progress {
                            cb(Progress {
                                files_done: done,
                                files_total,
                                bytes_hashed: bytes_done.load(Ordering::Relaxed),
                                bytes_total: bytes_expected,
                            });
                        }
                    }
                    results.lock().unwrap_or_else(|e| e.into_inner()).push((job.order, outcome));
                }
            });
        }
    });

    let mut results = results.into_inner().unwrap_or_else(|e| e.into_inner());
    results.sort_by_key(|(order, _)| *order);
    let (mut files_ok, mut dirs_ok, mut slices_ok, mut bytes_hashed) = (0u64, 0u64, 0u64, 0u64);
    let mut problems = Vec::new();
    for (_, outcome) in results {
        match outcome {
            Outcome::FileOk { slices, bytes } => {
                files_ok += 1;
                slices_ok += slices;
                bytes_hashed = bytes_hashed.saturating_add(bytes);
            }
            Outcome::DirOk => dirs_ok += 1,
            Outcome::Bad { problem, slices_ok: s, bytes } => {
                slices_ok += s;
                bytes_hashed = bytes_hashed.saturating_add(bytes);
                problems.push(problem);
            }
        }
    }

    let state_manifest_sha1 = state.and_then(|s| s.manifest_sha1.clone());
    VerifyReport {
        product_id: opts.product_id,
        install_dir: install_dir.display().to_string(),
        manifest_id: manifest.id.clone(),
        game_version: m.game_version.clone(),
        state_matches_manifest: state.map(|_| state_manifest_sha1.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(&manifest.id))),
        state_manifest_sha1,
        state_uplay_id: state.and_then(|s| s.uplay_id),
        chunks_total: m.chunks.len() as u64,
        chunks_skipped,
        files_total,
        files_ok,
        dirs_total,
        dirs_ok,
        slices_total,
        slices_ok,
        bytes_expected,
        bytes_hashed,
        elapsed_ms: started.elapsed().as_millis() as u64,
        threads,
        ok: problems.is_empty(),
        problems,
    }
}

fn check_one(install_dir: &Path, job: &Job<'_>, slice_size: u32, buf: &mut Vec<u8>, bytes_done: &AtomicU64) -> Outcome {
    let f = job.file;
    let bad = |issue, slices_ok, bytes| Outcome::Bad {
        problem: Problem { path: f.name.clone(), chunk_id: job.chunk_id, issue },
        slices_ok,
        bytes,
    };
    let rel = match safe_relative_path(&f.name) {
        Ok(p) => p,
        Err(e) => return bad(Issue::UnsafePath { error: e.to_string() }, 0, 0),
    };
    let path = install_dir.join(rel);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return bad(Issue::Missing, 0, 0),
        Err(e) => return bad(Issue::Unreadable { error: e.to_string() }, 0, 0),
    };
    if f.is_dir {
        return if meta.is_dir() { Outcome::DirOk } else { bad(Issue::WrongType { expected: "directory" }, 0, 0) };
    }
    if !meta.is_file() {
        return bad(Issue::WrongType { expected: "file" }, 0, 0);
    }
    if meta.len() != f.size {
        return bad(Issue::SizeMismatch { expected: f.size, actual: meta.len() }, 0, 0);
    }
    let layout = match slice_layout(f, slice_size) {
        Ok(l) => l,
        Err(e) => return bad(Issue::BadLayout { error: e.to_string() }, 0, 0),
    };
    let mut file = match fs::File::open(&path) {
        Ok(h) => h,
        Err(e) => return bad(Issue::Unreadable { error: e.to_string() }, 0, 0),
    };
    // `slice_layout` guarantees the slices tile the file in order, so the file is read front to back, through a
    // fixed-size buffer whatever size a (hostile) manifest claims a slice has.
    buf.resize(READ_BUF, 0);
    let (mut ok, mut bytes, mut corrupt) = (0u64, 0u64, Vec::new());
    for (i, s) in layout.iter().enumerate() {
        let mut hasher = sha1_smol::Sha1::new();
        let mut left = s.len;
        while left > 0 {
            let n = left.min(READ_BUF as u64) as usize;
            if let Err(e) = file.read_exact(&mut buf[..n]) {
                return bad(Issue::Unreadable { error: format!("slice {i}: {e}") }, ok, bytes);
            }
            hasher.update(&buf[..n]);
            left -= n as u64;
            bytes += n as u64;
            bytes_done.fetch_add(n as u64, Ordering::Relaxed);
        }
        if hasher.digest().bytes() == s.sha1 {
            ok += 1;
        } else {
            corrupt.push(i);
        }
    }
    if corrupt.is_empty() {
        Outcome::FileOk { slices: ok, bytes }
    } else {
        bad(Issue::CorruptSlices { slices: corrupt, total: layout.len() }, ok, bytes)
    }
}

/// Human-readable report for the terminal.
pub fn format_report(r: &VerifyReport) -> String {
    let mut s = String::new();
    let gib = |b: u64| b as f64 / (1024.0 * 1024.0 * 1024.0);
    let secs = r.elapsed_ms as f64 / 1000.0;
    if let Some(id) = r.product_id {
        s.push_str(&format!("Product:   {id}\n"));
    }
    s.push_str(&format!("Install:   {}\n", r.install_dir));
    s.push_str(&format!(
        "Manifest:  {}{}\n",
        r.manifest_id,
        r.game_version.as_deref().map(|v| format!(" (game version {v})")).unwrap_or_default()
    ));
    match (&r.state_manifest_sha1, r.state_matches_manifest) {
        (_, None) => s.push_str("State:     no uplay_install.state\n"),
        (_, Some(true)) => s.push_str("State:     uplay_install.state names this manifest\n"),
        (Some(other), Some(false)) => s.push_str(&format!("State:     uplay_install.state names a different manifest ({other})\n")),
        (None, Some(false)) => s.push_str("State:     uplay_install.state names no manifest\n"),
    }
    s.push_str(&format!(
        "Checked:   {}/{} files, {}/{} dirs, {}/{} slices OK; {:.2} GiB hashed in {secs:.1} s ({:.0} MiB/s, {} threads)\n",
        r.files_ok,
        r.files_total,
        r.dirs_ok,
        r.dirs_total,
        r.slices_ok,
        r.slices_total,
        gib(r.bytes_hashed),
        if secs > 0.0 { r.bytes_hashed as f64 / (1024.0 * 1024.0) / secs } else { 0.0 },
        r.threads,
    ));
    if r.chunks_skipped > 0 {
        s.push_str(&format!("Skipped:   {} of {} chunks (not downloaded per the state)\n", r.chunks_skipped, r.chunks_total));
    }
    if r.problems.is_empty() {
        s.push_str("Result:    OK — every file matches the manifest\n");
        return s;
    }
    s.push_str(&format!("Result:    {} problem(s)\n", r.problems.len()));
    for p in &r.problems {
        let what = match &p.issue {
            Issue::Missing => "missing".to_string(),
            Issue::WrongType { expected } => format!("not a {expected}"),
            Issue::SizeMismatch { expected, actual } => format!("size {actual}, expected {expected}"),
            Issue::CorruptSlices { slices, total } => {
                let list: Vec<String> = slices.iter().take(10).map(|i| i.to_string()).collect();
                let more = if slices.len() > 10 { format!(" (+{} more)", slices.len() - 10) } else { String::new() };
                format!("{} of {total} slices corrupt: {}{more}", slices.len(), list.join(", "))
            }
            Issue::Unreadable { error } => format!("unreadable: {error}"),
            Issue::UnsafePath { error } => format!("skipped: {error}"),
            Issue::BadLayout { error } => format!("skipped (manifest layout): {error}"),
        };
        s.push_str(&format!("  {}  — {what}\n", p.path));
    }
    s
}
