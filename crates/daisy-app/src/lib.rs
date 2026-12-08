//! `daisy-app`: the GPUI process that draws Daisy's in-game overlay over the game window.
//!
//! Everything except the GPUI view lives here so it can be unit/integration tested without a window:
//! - [`control`]: the auto-reconnecting control pipe client (`daisy-daemon` ↔ `daisy-app`).
//! - [`hotkey`]: the global overlay hotkey (`RegisterHotKey` on a dedicated message thread).
//! - [`model`]: the live session state from the daemon, and what each event asks the UI to do.
//! - [`data`]: what the panels show (friends, chat, challenges, rewards, achievements; placeholder until `dmx`).
//! - [`live`]: the daemon's friends / requests / presence → [`data`].
//! - [`state`]: the overlay UI state and layout math (panels, drag/clamp, HUD, toasts), and live friends / invite
//!   actions waiting for the daemon.
//! - [`settings_store`]: the overlay settings and panel layout saved across restarts.
//! - [`win32`]: HWND plumbing (session id, game window lookup, topmost placement, focus handoff, click-through).
//! - [`capture`]: screenshotting the overlay to PNG (`--preview --screenshot`).
//! - [`avatars`]: Ubisoft profile pictures, downloaded in the background and cached on disk.

pub mod avatars;
pub mod capture;
pub mod control;
pub mod data;
pub mod hotkey;
pub mod live;
pub mod model;
pub mod settings_store;
pub mod state;
pub mod win32;
