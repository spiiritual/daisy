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
//!
//! Env: `DAISY_CONTROL_PIPE` overrides the control pipe path; `RUST_LOG` the log filter (default `daisy_app=info`).

mod ui;

use std::path::PathBuf;
use std::time::Duration;

use daisy_app::capture;
use daisy_app::control::{self, ControlMsg};
use daisy_app::hotkey::Hotkey;
use daisy_app::model::TriggerSource;
use daisy_app::state::Panel;
use daisy_app::win32::{self, Hwnd};
use daisy_ipc::UiCommand;
use gpui::{
    point, px, size, App, AppContext, Bounds, Context, Window, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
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
            other => tracing::warn!("ignoring unknown argument {other:?}"),
        }
    }
    a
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
    let opts = LaunchOptions { preview: args.preview };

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

    // The global hotkey on its own message-loop thread.
    let (hotkey_tx, hotkey_rx) = unbounded_channel::<()>();
    let hotkey = {
        let tx = hotkey_tx.clone();
        match Hotkey::register_shift_f2(move || {
            let _ = tx.send(());
        }) {
            Ok(h) => {
                tracing::info!("Shift+F2 registered");
                Some(h)
            }
            Err(e) => {
                tracing::error!("{e} (is another daisy-app running?); the overlay can still open from the game");
                None
            }
        }
    };
    if args.open && !args.preview {
        let _ = hotkey_tx.send(());
    }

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
