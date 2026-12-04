//! `daisy-app`: the GPUI process that draws Daisy's in-game overlay over the game window.
//!
//! Everything except the GPUI view lives here so it can be unit/integration tested without a window:
//! - [`control`]: the auto-reconnecting control pipe client (`daisy-daemon` ↔ `daisy-app`).
//! - [`hotkey`]: the global `Shift+F2` hotkey (`RegisterHotKey` on a dedicated message thread).
//! - [`model`]: the overlay state the UI renders, and what each event asks the UI to do.
//! - [`win32`]: HWND plumbing (session id, game window lookup, topmost placement, focus handoff).

pub mod control;
pub mod hotkey;
pub mod model;
pub mod win32;
