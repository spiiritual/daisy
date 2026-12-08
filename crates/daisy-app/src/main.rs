//! `daisy-app`: Daisy's GPUI in-game overlay.
//!
//! One transparent, borderless, topmost window. The overlay hotkey (`Shift+F2` by default, rebindable in Settings) or
//! the game's "Open Overlay" button (relayed by `daisy-daemon`) lays it over the game and focuses it; `Esc`, the
//! hotkey, the bar's ✕ or a click on the backdrop close it and hand focus back to the game. While closed, the window
//! is click-through and only draws the pinned-challenges HUD and toasts.
//!
//! Flags:
//! - `--open`: show the overlay right away (standalone desktop testing).
//! - `--preview`: standalone demo (no daemon, placeholder data, painted backdrop), with presets like the prototype's
//!   URL params: `--panels friends,chat,...`, `--picker`, `--popover`, `--closed`, `--toasts`.
//! - `--screenshot <path.png>` (after `--screenshot-delay-ms <ms>`, default 1500): save a PNG of the overlay window as
//!   it appears on screen, then exit. Live mode too (with `--open`).
//! - `--daemon-pid <pid>`: passed by `daisy-daemon`; we quit when it exits or its control pipe closes.
//!
//! Settings are kept in `%LOCALAPPDATA%\daisy\overlay-settings.json` (not in preview) and profile pictures cached in
//! `%LOCALAPPDATA%\daisy\avatars\` (the preview only shows cached ones, never touching the network).
//! Env: `DAISY_CONTROL_PIPE` (control pipe path), `DAISY_DATA_DIR` (settings and avatar cache directory), `RUST_LOG`
//! (default `daisy_app=info`).

mod ui;

use std::path::PathBuf;
use std::time::Duration;

use daisy_app::avatars::{self, Avatars, DiskCache, Fetcher};
use daisy_app::capture;
use daisy_app::control::{self, ControlMsg};
use daisy_app::hotkey::HotkeySpec;
use daisy_app::offscreen;
use daisy_app::settings_store::SettingsStore;
use daisy_app::state::Panel;
use daisy_app::win32::{self, Hwnd};
use daisy_ipc::UiCommand;
use gpui::{
    point, px, size, App, AppContext, Bounds, Context, Window, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use ui::{register_hotkey, LaunchOptions, Overlay, Preset};

#[derive(Debug, Default)]
struct Args {
    open: bool,
    preview: bool,
    preset: Preset,
    screenshot: Option<PathBuf>,
    screenshot_delay: Option<Duration>,
    daemon_pid: Option<u32>,
}

fn parse_panel(s: &str) -> Option<Panel> {
    Panel::TABS.into_iter().find(|p| p.label().eq_ignore_ascii_case(s.trim()))
}

fn parse_args() -> Args {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--open" => a.open = true,
            "--preview" => a.preview = true,
            "--picker" => a.preset.picker = true,
            "--popover" => a.preset.popover = true,
            "--closed" => a.preset.closed = true,
            "--toasts" => a.preset.toasts = true,
            "--panels" => a.preset.panels = it.next().map(|v| v.split(',').filter_map(parse_panel).collect()),
            "--screenshot" => a.screenshot = it.next().map(PathBuf::from),
            "--screenshot-delay-ms" => a.screenshot_delay = it.next().and_then(|v| v.parse().ok()).map(Duration::from_millis),
            "--daemon-pid" => a.daemon_pid = it.next().and_then(|v| v.parse().ok()),
            other => tracing::warn!("ignoring unknown argument {other:?}"),
        }
    }
    a
}

/// The avatar cache + background worker. Live: HTTPS from Ubisoft's CDN. Preview: offline (disk cache only).
/// `None` (initials only) without a cache directory or if the worker can't start.
fn start_avatars(preview: bool, ready: UnboundedSender<(String, PathBuf)>) -> Option<UnboundedSender<String>> {
    let Some(dir) = avatars::default_cache_dir() else {
        tracing::warn!("no LOCALAPPDATA / DAISY_DATA_DIR: avatars disabled");
        return None;
    };
    fn service(dir: &std::path::Path, fetcher: impl Fetcher) -> Avatars {
        Avatars::new(DiskCache::new(dir), fetcher, avatars::AVATAR_CDN_URL, avatars::Policy::default())
    }
    let http = (!preview).then(avatars::HttpFetcher::new).and_then(|http| {
        http.inspect_err(|e| tracing::warn!("avatar downloads disabled ({e}); showing cached ones only")).ok()
    });
    let service = match http {
        Some(http) => service(&dir, http),
        None => service(&dir, avatars::OfflineFetcher),
    };
    match avatars::spawn_worker(service, ready) {
        Ok(tx) => {
            tracing::info!(offline = preview, "avatar cache: {}", dir.display());
            Some(tx)
        }
        Err(e) => {
            tracing::warn!(error = %e, "cannot start the avatar worker; showing initials");
            None
        }
    }
}

/// Run `f` on the overlay for each message from `rx`, until either side goes away.
fn forward<T: 'static>(
    mut rx: UnboundedReceiver<T>,
    window: &Window,
    cx: &mut Context<Overlay>,
    f: impl Fn(&mut Overlay, T, &mut Window, &mut Context<Overlay>) + 'static,
) {
    cx.spawn_in(window, async move |this, cx| {
        while let Some(msg) = rx.recv().await {
            if this.update_in(cx, |this, window, cx| f(this, msg, window, cx)).is_err() {
                break;
            }
        }
    })
    .detach();
}

fn hwnd_of(window: &Window) -> Option<Hwnd> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(Hwnd(h.hwnd.get())),
        _ => None,
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("daisy_app=info")),
        )
        .init();

    let args = parse_args();
    // Saved settings (live only: the preview always starts from its demo state and saves nothing).
    let store = if args.preview { None } else { SettingsStore::default_path().map(SettingsStore::new) };
    let saved = store.as_ref().and_then(SettingsStore::load);
    if let Some(s) = &store {
        tracing::info!(found = saved.is_some(), "overlay settings: {}", s.path().display());
    }
    let daemon_pid = args.daemon_pid.filter(|_| !args.preview);

    // Control pipe client on its own thread + tokio runtime (not in preview: no daemon, nothing sent to a game).
    let (control_tx, control_rx) = unbounded_channel::<ControlMsg>();
    let commands = if args.preview {
        tracing::info!("daisy-app starting in preview mode");
        drop(control_tx);
        None
    } else {
        let pipe_name = control::resolve_pipe_name();
        tracing::info!(pipe = %pipe_name, "daisy-app starting");
        let (command_tx, command_rx) = unbounded_channel::<UiCommand>();
        control::spawn(pipe_name, control_tx, command_rx).expect("spawn control thread");
        Some(command_tx)
    };

    // The global hotkey on its own message-loop thread: the saved one, else (or if it can't be had) Shift+F2.
    let (hotkey_tx, hotkey_rx) = unbounded_channel::<()>();
    let wanted = saved.as_ref().and_then(|s| s.hotkey_spec()).unwrap_or_else(HotkeySpec::shift_f2);
    let registered = match register_hotkey(&wanted, &hotkey_tx) {
        Ok(h) => {
            tracing::info!(hotkey = %wanted.label(), "overlay hotkey registered");
            Ok((h, wanted))
        }
        Err(e) if wanted != HotkeySpec::shift_f2() => {
            tracing::warn!("{e}; falling back to Shift+F2");
            register_hotkey(&HotkeySpec::shift_f2(), &hotkey_tx).map(|h| (h, HotkeySpec::shift_f2()))
        }
        Err(e) => Err(e),
    };
    let (hotkey, hotkey_spec) = match registered {
        Ok((h, spec)) => (Some(h), Some(spec)),
        Err(e) => {
            tracing::error!("{e} (is another daisy-app running?); the overlay can still open from the game");
            (None, None)
        }
    };
    if args.open && !args.preview {
        let _ = hotkey_tx.send(());
    }

    // Started by daisy-daemon: quit when it exits (the control pipe closing is the other signal; see the model).
    let (quit_tx, quit_rx) = unbounded_channel::<()>();
    if let Some(pid) = daemon_pid {
        tracing::info!(pid, "started by daisy-daemon; quitting with it");
        let spawned = std::thread::Builder::new().name("daisy-daemon-watch".into()).spawn(move || {
            match win32::wait_for_process_exit(pid) {
                Ok(()) => {
                    tracing::info!(pid, "daisy-daemon exited");
                    let _ = quit_tx.send(());
                }
                Err(e) => tracing::warn!(pid, error = %e, "cannot watch daisy-daemon; relying on its control pipe"),
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cannot start the daisy-daemon watcher");
        }
    } else {
        drop(quit_tx);
    }

    // Profile pictures on their own thread + tokio runtime; ready files come back on `avatar_ready_rx`.
    let (avatar_ready_tx, avatar_ready_rx) = unbounded_channel::<(String, PathBuf)>();
    let avatars = start_avatars(args.preview, avatar_ready_tx);
    let quit_with_daemon = daemon_pid.is_some();
    let opts = LaunchOptions { preview: args.preview, store, saved, hotkey: hotkey_spec, quit_with_daemon, avatars };
    // GPUI's cursor changes (seen by the window subclass), for a game drawing the overlay in its own surface.
    let (cursor_tx, cursor_rx) = unbounded_channel::<isize>();

    gpui_platform::application().run(move |cx: &mut App| {
        ui::bind_keys(cx);

        // Lay the hidden window out at the primary monitor's size from the start, so the first frame after
        // showing already has the right viewport (it is moved over the game window on open).
        // GPUI takes logical px; the monitor rect is physical (e.g. 1920 wide at 150 % is 1280 logical).
        let (mon, dpi) = (win32::primary_monitor_rect(), win32::primary_monitor_dpi());
        let (w, h) = (win32::to_logical(mon.width(), dpi), win32::to_logical(mon.height(), dpi));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(w.max(960.)), px(h.max(600.))),
            })),
            titlebar: None,
            focus: false,
            show: false,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Transparent,
            app_id: Some("daisy-app".into()),
            // Never throttled for being inactive: drawn into a game's surface, the window never is active, and the
            // game paces the frames (frames are only drawn when something changed either way).
            inactive_frame_interval: None,
            ..Default::default()
        };

        let opened = cx.open_window(options, move |window, cx| {
            let hwnd = hwnd_of(window).expect("GPUI window has a Win32 HWND");
            let vp = window.viewport_size();
            let vp = (f32::from(vp.width), f32::from(vp.height));
            cx.new(move |cx: &mut Context<Overlay>| {
                // Control pipe events → model → open/close.
                forward(control_rx, window, cx, |this, msg, window, cx| this.on_control(msg, window, cx));
                forward(cursor_rx, window, cx, |this, hcursor, _, _| this.cursor_changed(hcursor));
                // Avatar worker → the picture shows wherever that profile appears.
                forward(avatar_ready_rx, window, cx, |this, (id, path), _, cx| this.avatar_ready(id, path, cx));
                // The daemon that started us exited → quit.
                forward(quit_rx, window, cx, |this, (), _, cx| this.quit(cx));
                forward(hotkey_rx, window, cx, |this, (), window, cx| this.toggle(window, cx));

                // Alt+F4 / WM_CLOSE on the overlay just closes it; the window lives as long as the app.
                let weak = cx.entity().downgrade();
                window.on_window_should_close(cx, move |_window, cx| {
                    let _ = weak.update(cx, |this, cx| this.close(cx));
                    false
                });

                Overlay::new(hwnd, &opts, commands, hotkey, hotkey_tx, vp, window, cx)
            })
        });

        let handle = match opened {
            Ok(handle) => handle,
            Err(e) => {
                tracing::error!("failed to open the overlay window: {e:#}");
                cx.quit();
                return;
            }
        };

        // Style the HWND outside of any GPUI update (SetWindowPos re-enters the window procedure).
        cx.spawn(async move |cx| {
            if let Ok(hwnd) = handle.update(cx, |view, _window, _cx| view.hwnd()) {
                win32::make_overlay_window(hwnd);
                offscreen::subclass::install(hwnd, cursor_tx);
            }
            if !args.preview && args.screenshot.is_none() {
                return;
            }
            // Preview: open with the requested preset. (Live mode with `--screenshot` just waits for the daemon's
            // data: pair it with `--open`.)
            if args.preview {
                let _ = handle.update(cx, |view, window, cx| view.preview(&args.preset, window, cx));
            }
            let Some(path) = args.screenshot.clone() else { return };
            cx.background_executor().timer(args.screenshot_delay.unwrap_or(Duration::from_millis(1500))).await;
            let result = handle
                .update(cx, |view, _, _| view.hwnd())
                .ok()
                .and_then(win32::client_rect_on_screen)
                .ok_or_else(|| std::io::Error::other("overlay window has no rect"))
                .and_then(capture::capture_screen)
                .and_then(|img| capture::save_png(&img, &path).map(|()| (img.width, img.height)));
            match result {
                Ok((w, h)) => tracing::info!(path = %path.display(), w, h, "screenshot saved"),
                Err(e) => tracing::error!(path = %path.display(), "screenshot failed: {e}"),
            }
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}
