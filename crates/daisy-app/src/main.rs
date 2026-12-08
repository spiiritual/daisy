//! `daisy-app`: Daisy's GPUI in-game overlay.
//!
//! One transparent, borderless, topmost GPUI window. The overlay hotkey (`Shift+F2` by default, rebindable in
//! Settings) or the game's "Open Overlay" button (relayed by `daisy-daemon` as `DaemonEvent::OverlayShowRequested`)
//! lays it over the game window, shows and focuses it, and tells the daemon `SetOverlayOpen { open: true }`; `Esc`,
//! the hotkey, the bar's ✕ or a click on the backdrop close it again, tell the daemon, and hand focus back to the
//! game. While closed, the window is click-through and only draws the FPS pill, pinned-challenges HUD and toasts.
//!
//! Flags:
//! - `--open`: show the overlay right away (handy for standalone desktop testing).
//! - `--preview`: standalone demo: no daemon connection, placeholder data, a painted game backdrop, opens at once.
//!   Presets (like the prototype's URL params): `--panels friends,chat,...`, `--picker`, `--popover`, `--closed`,
//!   `--toasts`.
//! - `--screenshot <path.png>`: after `--screenshot-delay-ms <ms>` (default 1500) save a PNG of the overlay window
//!   as it appears on screen, then exit. Live mode too (with `--open`), e.g. against
//!   `cargo run -p daisy-app --example fake_friends_daemon`.
//! - `--daemon-pid <pid>`: passed by `daisy-daemon` when it starts us for a game. We quit when that process exits or
//!   its control pipe closes (after having connected), so no overlay outlives its daemon. (The daemon also keeps us in
//!   a kill-on-close Job Object, for when it crashes.)
//!
//! Settings (toasts, corner, HUD, FPS, hotkey, open panels and where they were dragged) are kept in
//! `%LOCALAPPDATA%\daisy\overlay-settings.json` (not in preview); see [`daisy_app::settings_store`].
//!
//! Profile pictures are downloaded in the background into `%LOCALAPPDATA%\daisy\avatars\` (see
//! [`daisy_app::avatars`]). The preview never touches the network: it only shows avatars already in that folder (use
//! `DAISY_DATA_DIR` to point it at a demo cache).
//!
//! Env: `DAISY_CONTROL_PIPE` overrides the control pipe path; `DAISY_DATA_DIR` the settings and avatar cache
//! directory; `RUST_LOG` the log filter (default `daisy_app=info`).

mod ui;

use std::path::PathBuf;
use std::time::Duration;

use daisy_app::avatars;
use daisy_app::capture;
use daisy_app::control::{self, ControlMsg};
use daisy_app::hotkey::{Hotkey, HotkeySpec};
use daisy_app::model::TriggerSource;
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
use ui::{LaunchOptions, Overlay};

#[derive(Debug, Default)]
struct Args {
    open: bool,
    preview: bool,
    panels: Option<Vec<Panel>>,
    picker: bool,
    popover: bool,
    closed: bool,
    toasts: bool,
    screenshot: Option<PathBuf>,
    screenshot_delay: Option<Duration>,
    daemon_pid: Option<u32>,
}

fn parse_panel(s: &str) -> Option<Panel> {
    Some(match s.trim().to_ascii_lowercase().as_str() {
        "friends" => Panel::Friends,
        "chat" => Panel::Chat,
        "challenges" => Panel::Challenges,
        "rewards" => Panel::Rewards,
        "achievements" => Panel::Achievements,
        "settings" => Panel::Settings,
        _ => return None,
    })
}

fn parse_args() -> Args {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--open" => a.open = true,
            "--preview" => a.preview = true,
            "--picker" => a.picker = true,
            "--popover" => a.popover = true,
            "--closed" => a.closed = true,
            "--toasts" => a.toasts = true,
            "--panels" => a.panels = it.next().map(|v| v.split(',').filter_map(parse_panel).collect()),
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
    let cache = avatars::DiskCache::new(&dir);
    let service = if preview {
        avatars::Avatars::new(cache, avatars::OfflineFetcher, avatars::AVATAR_CDN_URL, avatars::Policy::default())
    } else {
        match avatars::HttpFetcher::new() {
            Ok(http) => avatars::Avatars::new(cache, http, avatars::AVATAR_CDN_URL, avatars::Policy::default()),
            Err(e) => {
                tracing::warn!("avatar downloads disabled ({e}); showing cached ones only");
                avatars::Avatars::new(cache, avatars::OfflineFetcher, avatars::AVATAR_CDN_URL, avatars::Policy::default())
            }
        }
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
    let register = |spec: &HotkeySpec| {
        let tx = hotkey_tx.clone();
        Hotkey::register(spec, move || {
            let _ = tx.send(());
        })
    };
    let (hotkey, hotkey_spec) = match register(&wanted) {
        Ok(h) => {
            tracing::info!(hotkey = %wanted.label(), "overlay hotkey registered");
            (Some(h), Some(wanted))
        }
        Err(e) if wanted != HotkeySpec::shift_f2() => {
            tracing::warn!("{e}; falling back to Shift+F2");
            match register(&HotkeySpec::shift_f2()) {
                Ok(h) => (Some(h), Some(HotkeySpec::shift_f2())),
                Err(e) => {
                    tracing::error!("{e} (is another daisy-app running?); the overlay can still open from the game");
                    (None, None)
                }
            }
        }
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

    let opts = LaunchOptions {
        preview: args.preview,
        store,
        saved,
        hotkey: hotkey_spec,
        quit_with_daemon: daemon_pid.is_some(),
        avatars,
    };

    gpui_platform::application().run(move |cx: &mut App| {
        ui::bind_keys(cx);

        // Lay the hidden window out at the primary monitor's size from the start, so the first frame after
        // showing already has the right viewport (it is moved over the game window on open).
        let mon = win32::primary_monitor_rect();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(mon.width().max(960) as f32), px(mon.height().max(600) as f32)),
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
            ..Default::default()
        };

        let opened = cx.open_window(options, move |window, cx| {
            let hwnd = hwnd_of(window).expect("GPUI window has a Win32 HWND");
            let vp = window.viewport_size();
            let vp = (f32::from(vp.width), f32::from(vp.height));
            cx.new(move |cx: &mut Context<Overlay>| {
                // Control pipe events → model → open/close.
                cx.spawn_in(window, async move |this, cx| {
                    let mut rx: UnboundedReceiver<ControlMsg> = control_rx;
                    while let Some(msg) = rx.recv().await {
                        let alive = this.update_in(cx, |this, window, cx| {
                            let intent = this.model_mut().apply_control(msg);
                            this.sync_live();
                            this.handle_intent(intent, window, cx);
                            cx.notify();
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                })
                .detach();

                // Avatar worker → the picture shows wherever that profile appears.
                cx.spawn_in(window, async move |this, cx| {
                    let mut rx: UnboundedReceiver<(String, PathBuf)> = avatar_ready_rx;
                    while let Some((id, path)) = rx.recv().await {
                        if this.update_in(cx, |this, _window, cx| this.avatar_ready(id, path, cx)).is_err() {
                            break;
                        }
                    }
                })
                .detach();

                // The daemon that started us exited → quit.
                cx.spawn_in(window, async move |this, cx| {
                    let mut rx: UnboundedReceiver<()> = quit_rx;
                    if rx.recv().await.is_some() {
                        let _ = this.update_in(cx, |this, _window, cx| this.quit(cx));
                    }
                })
                .detach();

                // Hotkey → toggle.
                cx.spawn_in(window, async move |this, cx| {
                    let mut rx: UnboundedReceiver<()> = hotkey_rx;
                    while rx.recv().await.is_some() {
                        if this.update_in(cx, |this, window, cx| this.toggle(window, cx)).is_err() {
                            break;
                        }
                    }
                })
                .detach();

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
            let _ = handle.update(cx, |view, _window, _cx| view.hwnd()).map(win32::make_overlay_window);
            if !args.preview && args.screenshot.is_none() {
                return;
            }
            // Preview: open with the requested preset, like the prototype's screenshot URL params. (Live mode with
            // `--screenshot` just waits for the daemon's data: pair it with `--open`.)
            let _ = handle.update(cx, |view, window, cx| {
                if !args.preview {
                    return;
                }
                view.open(TriggerSource::Hotkey, None, window, cx);
                if let Some(panels) = &args.panels {
                    view.preview_set_panels(panels, cx);
                }
                if args.picker {
                    view.show_picker(window, cx);
                    view.preview_pick(&["v", "l"], cx);
                }
                if args.popover {
                    view.preview_popover(cx);
                }
                if args.closed {
                    view.close(cx);
                }
                if args.toasts {
                    view.preview_toasts(cx);
                }
            });
            let Some(path) = args.screenshot.clone() else { return };
            cx.background_executor().timer(args.screenshot_delay.unwrap_or(Duration::from_millis(1500))).await;
            let hwnd = handle.update(cx, |view, _, _| view.hwnd()).ok();
            let result = hwnd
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
