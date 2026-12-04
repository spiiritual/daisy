//! `daisy-app`: the GPUI overlay spike (Phase 1B).
//!
//! One transparent, borderless, topmost GPUI window that starts hidden. `Shift+F2` or the game's "Open Overlay"
//! button (relayed by `daisy-daemon` as `DaemonEvent::OverlayShowRequested`) lays it over the game window, shows
//! and focuses it, and tells the daemon `SetOverlayOpen { open: true }`; `Esc`, `Shift+F2` or the Close button hide
//! it again, tell the daemon, and hand focus back to the game.
//!
//! Flags: `--open` shows the overlay right away (handy for standalone desktop testing).
//! Env: `DAISY_CONTROL_PIPE` overrides the control pipe path; `RUST_LOG` the log filter (default `daisy_app=info`).

use daisy_app::control::{self, ControlMsg};
use daisy_app::hotkey::Hotkey;
use daisy_app::model::{Intent, OverlayModel, TriggerSource};
use daisy_app::win32::{self, Hwnd};
use daisy_ipc::UiCommand;
use gpui::{
    actions, div, point, prelude::*, px, rgb, rgba, size, App, Bounds, Context, FocusHandle, FontWeight,
    KeyBinding, Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

actions!(daisy, [CloseOverlay]);

const KEY_CONTEXT: &str = "DaisyOverlay";

struct Overlay {
    model: OverlayModel,
    hwnd: Hwnd,
    focus: FocusHandle,
    commands: UnboundedSender<UiCommand>,
    /// The window to give focus back to on close (the game, or whatever was in front when there is no game).
    restore_to: Option<Hwnd>,
}

impl Overlay {
    fn handle_intent(&mut self, intent: Intent, window: &mut Window, cx: &mut Context<Self>) {
        match intent {
            Intent::None => {}
            Intent::Open { source, game_pid } => self.open(source, game_pid, window, cx),
            Intent::Close => self.close(cx),
        }
    }

    fn open(&mut self, source: TriggerSource, game_pid: Option<u32>, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.open {
            return;
        }
        let overlay = self.hwnd;
        let pids = self.model.candidate_pids(game_pid);
        let (rect, restore_to) = match win32::find_game_window(&pids) {
            Some(game) => (win32::client_rect_on_screen(game).unwrap_or_else(win32::primary_monitor_rect), Some(game)),
            None => (win32::primary_monitor_rect(), win32::foreground_window().filter(|h| *h != overlay)),
        };
        tracing::info!(%source, ?pids, ?restore_to, ?rect, "opening overlay");
        self.restore_to = restore_to;
        self.model.set_open(true, Some(source));
        let _ = self.commands.send(UiCommand::SetOverlayOpen { open: true });
        cx.notify();

        // Win32 calls that synchronously re-enter GPUI's window procedure (WM_SIZE, WM_ACTIVATE, ...) must not run
        // while the App is borrowed, i.e. inside this update. Run them on the next main-loop turn instead.
        let focus = self.focus.clone();
        cx.spawn_in(window, async move |_this, cx| {
            win32::place_topmost(overlay, rect);
            let focused = win32::show_and_focus(overlay);
            tracing::debug!(focused, "overlay shown");
            let _ = cx.update(|window, cx| window.focus(&focus, cx));
        })
        .detach();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if !self.model.open {
            return;
        }
        tracing::info!(restore_to = ?self.restore_to, "closing overlay");
        self.model.set_open(false, None);
        let _ = self.commands.send(UiCommand::SetOverlayOpen { open: false });
        cx.notify();

        let overlay = self.hwnd;
        let restore_to = self.restore_to.take();
        cx.spawn(async move |_this, _cx| {
            win32::hide(overlay);
            if let Some(game) = restore_to.filter(|h| h.is_alive()) {
                win32::force_foreground(game);
            }
        })
        .detach();
    }
}

fn info_row(label: &'static str, value: String) -> impl IntoElement {
    div()
        .flex()
        .justify_between()
        .gap_4()
        .child(div().text_sm().text_color(rgb(0x8b93a3)).child(label))
        .child(div().text_sm().child(value))
}

impl Render for Overlay {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = &self.model;
        let (pill_text, pill_fg, pill_bg) = if m.connected {
            ("Connected", rgb(0x4ade80), rgba(0x22c55e33))
        } else {
            ("Waiting for daisy-daemon...", rgb(0xfbbf24), rgba(0xf59e0b33))
        };

        div()
            .id("daisy-overlay")
            .track_focus(&self.focus)
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &CloseOverlay, _window, cx| this.close(cx)))
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            // rgba(10, 12, 16, 0.55)
            .bg(rgba(0x0a0c108c))
            .text_color(rgb(0xe6e9ef))
            .child(
                div()
                    .w(px(440.))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_6()
                    .rounded_xl()
                    .bg(rgb(0x14171d))
                    .border_1()
                    .border_color(rgb(0x2a2f3a))
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .mb_2()
                            .child(div().text_xl().font_weight(FontWeight::BOLD).child("Daisy"))
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(pill_bg)
                                    .text_color(pill_fg)
                                    .text_xs()
                                    .child(pill_text),
                            ),
                    )
                    .child(info_row("Signed in", m.user_label()))
                    .child(info_row("Game PID(s)", m.pids_label()))
                    .child(info_row("Product ID", m.product_label()))
                    .child(info_row("Last trigger", m.trigger_label()))
                    .child(
                        div()
                            .id("close-overlay")
                            .mt_3()
                            .px_4()
                            .py_2()
                            .flex()
                            .justify_center()
                            .rounded_md()
                            .bg(rgb(0x2b5fd9))
                            .hover(|s| s.bg(rgb(0x3b72f0)))
                            .active(|s| s.bg(rgb(0x2250bf)))
                            .cursor_pointer()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Close Overlay (Esc / Shift+F2)")
                            .on_click(cx.listener(|this, _, _window, cx| this.close(cx))),
                    ),
            )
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

    let open_now = std::env::args().skip(1).any(|a| a == "--open");

    // Control pipe client on its own thread + tokio runtime.
    let pipe_name = control::resolve_pipe_name();
    tracing::info!(pipe = %pipe_name, "daisy-app starting");
    let (control_tx, control_rx) = unbounded_channel::<ControlMsg>();
    let (command_tx, command_rx) = unbounded_channel::<UiCommand>();
    control::spawn(pipe_name, control_tx, command_rx).expect("spawn control thread");

    // Global Shift+F2 on its own message-loop thread.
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
    if open_now {
        let _ = hotkey_tx.send(());
    }

    gpui_platform::application().run(move |cx: &mut App| {
        cx.bind_keys([KeyBinding::new("escape", CloseOverlay, Some(KEY_CONTEXT))]);

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds { origin: point(px(0.), px(0.)), size: size(px(960.), px(600.)) })),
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
            cx.new(move |cx: &mut Context<Overlay>| {
                // Control pipe events → model → open/close.
                cx.spawn_in(window, async move |this, cx| {
                    let mut rx: UnboundedReceiver<ControlMsg> = control_rx;
                    while let Some(msg) = rx.recv().await {
                        let alive = this.update_in(cx, |this, window, cx| {
                            let intent = this.model.apply_control(msg);
                            this.handle_intent(intent, window, cx);
                            cx.notify();
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                })
                .detach();

                // Shift+F2 → toggle.
                cx.spawn_in(window, async move |this, cx| {
                    let mut rx: UnboundedReceiver<()> = hotkey_rx;
                    while rx.recv().await.is_some() {
                        let alive = this.update_in(cx, |this, window, cx| {
                            let intent = this.model.hotkey();
                            this.handle_intent(intent, window, cx);
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                })
                .detach();

                // Alt+F4 / WM_CLOSE on the overlay just hides it; the window lives as long as the app.
                let weak = cx.entity().downgrade();
                window.on_window_should_close(cx, move |_window, cx| {
                    let _ = weak.update(cx, |this, cx| this.close(cx));
                    false
                });

                Overlay { model: OverlayModel::default(), hwnd, focus: cx.focus_handle(), commands: command_tx, restore_to: None }
            })
        });

        match opened {
            Ok(handle) => {
                // Style the HWND outside of any GPUI update (SetWindowPos re-enters the window procedure).
                cx.spawn(async move |cx| {
                    let _ = handle.update(cx, |view, _window, _cx| view.hwnd).map(win32::make_overlay_window);
                })
                .detach();
            }
            Err(e) => {
                tracing::error!("failed to open the overlay window: {e:#}");
                cx.quit();
            }
        }
    });

    drop(hotkey);
}
