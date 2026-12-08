//! daisy-daemon (formerly upc-lite): answers Siege's Ubisoft launcher pipes without the real launcher, and serves
//! the Daisy control pipe for `daisy-app`.

pub mod account_choice;
pub mod accounts;
pub mod auth;
pub mod avatars;
pub mod cdn;
pub mod chat;
pub mod cli;
pub mod club;
pub mod commands;
#[cfg(windows)]
pub mod console;
pub mod dmx;
pub mod download_service;
pub mod events;
pub mod framing;
pub mod friends;
pub mod games;
pub mod handler;
pub mod install;
#[cfg(windows)]
pub mod launch_gate;
pub mod launch_cache;
pub mod launcher_registry;
pub mod library;
pub mod lifecycle;
pub mod listen;
pub mod manifest;
pub mod notifications;
pub mod overlay;
pub mod overlay_method;
pub mod overlay_proto;
#[cfg(windows)]
pub mod overlay_spawn;
pub mod pipes;
pub mod profiles;
pub mod proto;
pub mod runtime;
pub mod social;
pub mod ubiapi;
pub mod uninstall;
pub mod uplay_aux;
pub mod verify;
#[cfg(windows)]
pub mod webview_login;
pub mod weblogin;

use std::ffi::OsString;

/// Largest frame accepted on any pipe. Real frames top out around 66 KB (avatars).
pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;

/// Setting `name`: `DAISY_<name>`, else the pre-rename `UPC_LITE_<name>`.
pub fn env_var_os(name: &str) -> Option<OsString> {
    std::env::var_os(format!("DAISY_{name}")).or_else(|| std::env::var_os(format!("UPC_LITE_{name}")))
}

/// Daisy's own data directory: `DAISY_DATA_DIR`, else `%LOCALAPPDATA%\daisy`.
pub fn data_dir() -> Option<std::path::PathBuf> {
    env_var_os("DATA_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("daisy")))
}

/// [`env_var_os`] as a `String`; a value that isn't valid Unicode counts as unset.
pub fn env_var(name: &str) -> Option<String> {
    env_var_os(name).and_then(|v| v.into_string().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_prefers_daisy_and_falls_back_to_upc_lite() {
        // A name no other test or the environment uses.
        let name = format!("ENV_TEST_{}", std::process::id());
        assert_eq!(env_var(&name), None);
        std::env::set_var(format!("UPC_LITE_{name}"), "old");
        assert_eq!(env_var(&name).as_deref(), Some("old"));
        std::env::set_var(format!("DAISY_{name}"), "new");
        assert_eq!(env_var(&name).as_deref(), Some("new"));
        std::env::remove_var(format!("DAISY_{name}"));
        std::env::remove_var(format!("UPC_LITE_{name}"));
    }
}
