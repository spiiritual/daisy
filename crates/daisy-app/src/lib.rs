//! `daisy-app`: the GPUI in-game overlay. Everything but the GPUI view lives here so it can be tested without a
//! window: the control pipe client ([`control`]), global hotkey ([`hotkey`]), live session model ([`model`]), panel
//! data ([`data`], [`live`]), UI state and layout math ([`state`]), persisted settings ([`settings_store`]), HWND
//! plumbing ([`win32`]), PNG screenshots ([`capture`]), cached Ubisoft profile pictures ([`avatars`]) and drawing
//! into a game's in-game overlay surface ([`offscreen`]).

use std::io::{self, Write};
use std::path::Path;

pub mod avatars;
pub mod capture;
pub mod control;
pub mod data;
pub mod hotkey;
pub mod live;
pub mod model;
pub mod offscreen;
pub mod settings_store;
pub mod state;
pub mod win32;

/// Write `bytes` to `tmp`, fsync, then rename it over `path`, so a reader (or a crash) never sees half a file. The
/// temporary file is removed on failure.
pub(crate) fn write_atomic(tmp: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let written = (|| {
        let mut f = std::fs::File::create(tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    written
}
