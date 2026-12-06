//! Structured progress for `install` / `update` / `uninstall`: one JSON object per line on stdout with `--json`
//! (what the Millennium plugin reads), a status line on stderr otherwise.
//!
//! ```text
//! {"type":"InstallStarted","product_id":3352,"manifest":"EBF2…","install_dir":"…","bytes_total":…,"download_total":…,"files_total":3126,"update":false}
//! {"type":"Phase","product_id":3352,"phase":"downloading"}
//! {"type":"Progress","product_id":3352,"downloaded":…,"download_total":…,"written":…,"bytes_total":…,"files_done":10,"files_total":3126,"bps":…}
//! {"type":"InstallFinished","product_id":3352,"ok":true,"manifest":"EBF2…",…}
//! {"type":"InstallFinished","product_id":3352,"ok":false,"error":{"kind":"Network","message":"…"}}
//! {"type":"UninstallFinished","product_id":3352,"ok":true,"removed_files":3126,"kept_files":2}
//! ```

use std::io::Write;
use std::sync::Mutex;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Ownership,
    Manifest,
    Planning,
    Downloading,
    Finalizing,
    PostInstall,
    Uninstalling,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ErrorKind {
    NotOwned,
    NotInstalled,
    Auth,
    Network,
    Disk,
    Integrity,
    Manifest,
    UnsafePath,
    Unsupported,
    /// The directory holds another product's install.
    WrongProduct,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorInfo {
    pub kind: ErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum Event {
    InstallStarted {
        product_id: u32,
        manifest: String,
        install_dir: String,
        bytes_total: u64,
        /// Bytes still to fetch from the CDN (after reusing what is on disk).
        download_total: u64,
        files_total: u64,
        /// An existing install is being updated or repaired.
        update: bool,
    },
    Phase {
        product_id: u32,
        phase: Phase,
    },
    Progress {
        product_id: u32,
        downloaded: u64,
        download_total: u64,
        written: u64,
        bytes_total: u64,
        files_done: u64,
        files_total: u64,
        /// Download speed over the whole run so far, bytes per second.
        bps: u64,
    },
    FileFailed {
        product_id: u32,
        path: String,
        error: String,
    },
    Warning {
        product_id: u32,
        message: String,
    },
    InstallFinished {
        product_id: u32,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        manifest: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        install_dir: Option<String>,
        /// Nothing to do: the install already has the latest manifest.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        up_to_date: bool,
        downloaded: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<ErrorInfo>,
    },
    UninstallFinished {
        product_id: u32,
        ok: bool,
        removed_files: u64,
        /// Files in the install directory the manifest doesn't list (saves, configs): left alone.
        kept_files: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<ErrorInfo>,
    },
}

/// Where events go.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: Event);
}

/// Drops everything.
pub struct NullSink;

impl EventSink for NullSink {
    fn emit(&self, _: Event) {}
}

/// Keeps everything (tests).
#[derive(Default)]
pub struct VecSink(pub Mutex<Vec<Event>>);

impl VecSink {
    pub fn events(&self) -> Vec<Event> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl EventSink for VecSink {
    fn emit(&self, event: Event) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(event);
    }
}

/// One ASCII-only JSON object per line (newline-delimited JSON), flushed per event.
pub struct NdjsonSink<W: Write + Send>(pub Mutex<W>);

impl<W: Write + Send> NdjsonSink<W> {
    pub fn new(w: W) -> Self {
        Self(Mutex::new(w))
    }
}

impl<W: Write + Send> EventSink for NdjsonSink<W> {
    fn emit(&self, event: Event) {
        let line = crate::commands::ascii_json(&event);
        let mut w = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(w, "{line}");
        let _ = w.flush();
    }
}

/// A human status line on stderr (`\r`-updated progress, one line per phase / warning).
pub struct TextSink;

impl EventSink for TextSink {
    fn emit(&self, event: Event) {
        let mib = |b: u64| b as f64 / (1024.0 * 1024.0);
        match event {
            Event::InstallStarted { manifest, install_dir, bytes_total, download_total, files_total, update, .. } => eprintln!(
                "{} {manifest} into {install_dir}: {files_total} files, {:.1} MiB on disk, {:.1} MiB to download",
                if update { "Updating to" } else { "Installing" },
                mib(bytes_total),
                mib(download_total)
            ),
            Event::Phase { phase, .. } => eprintln!("\r{:70}\r[{phase:?}]", ""),
            Event::Progress { downloaded, download_total, files_done, files_total, bps, .. } => {
                let pct = if download_total > 0 { downloaded as f64 * 100.0 / download_total as f64 } else { 100.0 };
                eprint!(
                    "\r  {:.1}/{:.1} MiB ({pct:5.1}%), {files_done}/{files_total} files, {:.1} MiB/s   ",
                    mib(downloaded),
                    mib(download_total),
                    mib(bps)
                );
            }
            Event::FileFailed { path, error, .. } => eprintln!("\r  failed: {path}: {error}"),
            Event::Warning { message, .. } => eprintln!("\r  warning: {message}"),
            Event::InstallFinished { .. } | Event::UninstallFinished { .. } => eprintln!(),
        }
    }
}
