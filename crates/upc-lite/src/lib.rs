//! upc-lite: answers Siege's Ubisoft launcher pipes without the real launcher.

pub mod auth;
pub mod avatars;
pub mod cli;
pub mod dmx;
pub mod framing;
pub mod handler;
pub mod lifecycle;
pub mod pipes;
pub mod proto;

/// Largest frame accepted on any pipe. Real frames top out around 66 KB (avatars).
pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;
