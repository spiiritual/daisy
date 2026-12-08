//! The GPUI overlay view.
//!
//! One transparent, borderless, topmost window laid over the game. Open: interactive top bar + free-floating
//! panels, focused so `Esc` works. Closed: the window turns click-through and non-activating and only draws the
//! pinned-challenges HUD and toasts (or hides entirely when there is nothing to draw).
//!
//! When the game has an in-game overlay surface ([`daisy_ipc::OverlaySurfaceInfo`]), the same view is drawn into it
//! instead: the window stays cloaked off-screen and never takes the foreground, each drawn frame is copied into the
//! surface, and the game forwards the player's input (see [`daisy_app::offscreen`]).
//!
//! - [`chrome`]: backdrop, top bar, presence popover, HUD, toasts.
//! - [`panels`]: the panel shell and Friends / Chat / Challenges / Rewards / Achievements / Settings / UNO picker.
//! - [`theme`]: tokens, icons, small components. [`input`]: the text field.

pub mod chrome;
pub mod input;
pub mod panels;
pub mod theme;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use daisy_app::data::{GameInvite, OverlayData, Presence, ThreadKind};
use daisy_app::hotkey::{Hotkey, HotkeyReject, HotkeySpec, Mods};
use daisy_app::control::ControlMsg;
use daisy_app::model::{self, Intent, OverlayModel, TriggerSource};
use daisy_app::offscreen::{self, Compositor, InputMapper, SurfaceChange};
use daisy_app::settings_store::{Persisted, SettingsStore};
use daisy_app::state::{self, Panel, PendingAction, Rect, Toast, ToastKind, UiState, Vec2};
use daisy_app::win32::{self, Hwnd};
use daisy_app::{avatars, live};
use daisy_ipc::{FriendPicker, GameInviteInfo, OverlayInput, OverlaySurfaceInfo, UiCommand};
use gpui::{
    actions, canvas, div, prelude::*, px, App, Context, DispatchPhase, Entity, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, MouseMoveEvent, MouseUpEvent, Point, Pixels, ScrollHandle, Subscription, WeakEntity, Window,
};
use tokio::sync::mpsc::UnboundedSender;

use input::{InputEvent, TextInput};

actions!(daisy, [CloseOverlay]);

pub const KEY_CONTEXT: &str = "DaisyOverlay";
const STORE_URL: &str = "https://store.ubisoft.com/";

/// Sizes the view measures while painting, folded back into the layout on the next render.
#[derive(Default)]
pub struct Measured {
    pub panels: HashMap<Panel, (f32, f32)>,
    pub hud: Option<(f32, f32)>,
    pub me_button: Option<Rect>,
    pub bar: Option<Rect>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DragTarget {
    Panel(Panel),
    Hud,
}

#[derive(Clone, Copy, Debug)]
struct Drag {
    target: DragTarget,
    /// Pointer minus the dragged box's top-left at mouse down.
    offset: Vec2,
    start: Vec2,
    /// Becomes true after a few pixels of movement, so clicks on header buttons stay clicks.
    active: bool,
}

pub struct Inputs {
    pub friend_search: Entity<TextInput>,
    pub add_friend: Entity<TextInput>,
    pub composer: Entity<TextInput>,
    pub picker_search: Entity<TextInput>,
}

/// How `daisy-app` was started.
#[derive(Clone, Debug, Default)]
pub struct LaunchOptions {
    /// Standalone demo: no daemon connection, placeholder data everywhere, a painted game backdrop.
    pub preview: bool,
    /// Where settings are saved (`None`: not saved, e.g. the preview), and what was loaded from there.
    pub store: Option<SettingsStore>,
    pub saved: Option<Persisted>,
    /// The hotkey actually registered at startup (the saved one, or `Shift+F2` if that failed).
    pub hotkey: Option<HotkeySpec>,
    /// Started by `daisy-daemon` (`--daemon-pid`): quit when it goes away.
    pub quit_with_daemon: bool,
    /// Profile ids to the background avatar worker; `None`: initials only.
    pub avatars: Option<UnboundedSender<String>>,
}

/// `--preview` presets: open panels, the UNO picker, the presence popover, the closed state, the demo toasts.
#[derive(Clone, Debug, Default)]
pub struct Preset {
    pub panels: Option<Vec<Panel>>,
    pub picker: bool,
    pub popover: bool,
    pub closed: bool,
    pub toasts: bool,
}

pub struct Overlay {
    model: OverlayModel,
    ui: UiState,
    hwnd: Hwnd,
    focus: FocusHandle,
    /// `None` in preview mode (no daemon).
    commands: Option<UnboundedSender<UiCommand>>,
    /// The window to give focus back to on close (the game, or whatever was in front when there is no game).
    restore_to: Option<Hwnd>,
    inputs: Inputs,
    drag: Option<Drag>,
    measured: Rc<RefCell<Measured>>,
    preview: bool,
    hotkey: Option<Hotkey>,
    hotkey_tx: UnboundedSender<()>,
    /// Bumped on every open (re-runs the bar's settle animation) and per panel on every show (card-in).
    open_gen: u64,
    panel_gen: HashMap<Panel, u64>,
    /// Whether the closed-state layer (HUD / toasts) is currently shown click-through.
    closed_layer_shown: bool,
    /// Last laid-out viewport in logical px.
    vp: (f32, f32),
    chat_scroll: ScrollHandle,
    /// The model's `friends_rev` / `invites_rev` last copied into `ui` (live mode only), and `games_rev` last acted on.
    friends_rev: u64,
    invites_rev: u64,
    games_rev: u64,
    /// The model's `chat_rev` / `club_rev` last shown.
    chat_rev: u64,
    club_rev: u64,
    /// Channels whose messages were asked for (once per overlay open), and the thread the composer is set up for.
    chat_requested: HashSet<String>,
    composer_for: String,
    /// The user picked a presence in this run: from then on it is ours, not the daemon's snapshot.
    presence_picked: bool,
    /// Where settings are saved, and what was last written (or loaded), so unchanged settings aren't rewritten.
    store: Option<SettingsStore>,
    last_saved: Option<Persisted>,
    /// Profile pictures: requests go to the avatar worker; files it reports ready are shown by profile id.
    avatar_tx: Option<UnboundedSender<String>>,
    avatars_requested: HashSet<String>,
    pics: HashMap<String, Arc<Path>>,
    /// The game surface the overlay is drawn into; `None`: the topmost window.
    comp: Option<Compositor>,
    /// The game that last asked for the overlay (its surface is preferred).
    surface_game: Option<u32>,
    /// The game's forwarded input → our window's messages.
    input: InputMapper,
    /// Bumped whenever the surface's pixels change behind GPUI's back (cleared, or a new surface); `rendered_epoch` is
    /// its value at the last render, so a frame drawn before that reset is never copied over it.
    frame_epoch: u64,
    rendered_epoch: u64,
    capture_scheduled: bool,
    /// The cursor last sent to the game (`IDC_*`).
    last_cursor: Option<u32>,
    _subs: Vec<Subscription>,
}

/// `9:41`-style local time.
pub fn now_hm() -> String {
    let t = unsafe {
        let mut st = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut st);
        st
    };
    format!("{}:{:02}", t.wHour, t.wMinute)
}

/// Register the global overlay hotkey; each press is sent on `tx`.
pub fn register_hotkey(spec: &HotkeySpec, tx: &UnboundedSender<()>) -> Result<Hotkey, String> {
    let tx = tx.clone();
    Hotkey::register(spec, move || {
        let _ = tx.send(());
    })
}

impl Overlay {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        hwnd: Hwnd,
        opts: &LaunchOptions,
        commands: Option<UnboundedSender<UiCommand>>,
        hotkey: Option<Hotkey>,
        hotkey_tx: UnboundedSender<()>,
        vp: (f32, f32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Placeholder data (and its pinned challenge) only in the preview demo: over a real game the closed layer must
        // stay empty until real toasts exist.
        let ui = if opts.preview { UiState::preview() } else { UiState::new(OverlayData::default()) };
        let mut ui = ui.with_default_panels(vp);
        if let Some(saved) = &opts.saved {
            saved.apply(&mut ui, vp);
        }
        // Show the hotkey that works; keep (and keep saving) the chosen one if startup had to fall back.
        if let Some(h) = &opts.hotkey {
            ui.set_active_hotkey(h.clone());
        }
        let last_saved = opts.store.as_ref().map(|_| Persisted::capture(&ui));
        let first_thread = ui.data.threads.first().map(|t| t.name.clone()).unwrap_or_default();
        let first_thread_id = ui.active_thread.clone();
        let inputs = Inputs {
            friend_search: cx.new(|cx| TextInput::new("Search friends", cx)),
            add_friend: cx.new(|cx| TextInput::new("Add friend by Ubisoft name…", cx)),
            composer: cx.new(|cx| TextInput::new(format!("Message {first_thread}"), cx)),
            picker_search: cx.new(|cx| TextInput::new("Search friends", cx)),
        };
        let search = |this: &mut Self, _: &Entity<TextInput>, ev: &InputEvent, window: &mut Window, cx: &mut Context<Self>| {
            match ev {
                InputEvent::Cancel => this.escape(window, cx),
                _ => cx.notify(),
            }
        };
        let subs = vec![
            cx.subscribe_in(&inputs.friend_search, window, search),
            cx.subscribe_in(&inputs.picker_search, window, search),
            cx.subscribe_in(&inputs.add_friend, window, |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Submit => this.submit_add_friend(window, cx),
                // Esc collapses the field, never closes the overlay.
                InputEvent::Cancel => this.set_add_open(false, window, cx),
                InputEvent::Changed => cx.notify(),
            }),
            cx.subscribe_in(&inputs.composer, window, |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Submit => this.send_message(cx),
                InputEvent::Cancel => this.escape(window, cx),
                InputEvent::Changed => cx.notify(),
            }),
            // Alt+Tab, Win+D, a click on another app or monitor, a link opening the browser: close at once, so no
            // click-blocking shade is left over the desktop, and leave focus wherever the user went.
            // (In a game's surface the window is never active: the game keeps the foreground.)
            cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() && this.model.open && this.comp.is_none() {
                    this.dismiss(cx);
                }
            }),
        ];

        // Toast lifetimes (and a surface frame that waited out a lost `OverlayFrameConsumed`).
        cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(225)).await;
            if this.update_in(cx, |this, window, cx| this.tick(window, cx)).is_err() {
                break;
            }
        })
        .detach();

        let mut overlay = Overlay {
            model: OverlayModel { quit_with_daemon: opts.quit_with_daemon, ..Default::default() },
            ui,
            hwnd,
            focus: cx.focus_handle(),
            commands,
            restore_to: None,
            inputs,
            drag: None,
            measured: Rc::default(),
            preview: opts.preview,
            hotkey,
            hotkey_tx,
            open_gen: 0,
            panel_gen: HashMap::new(),
            closed_layer_shown: false,
            vp,
            chat_scroll: ScrollHandle::new(),
            friends_rev: 0,
            invites_rev: 0,
            games_rev: 0,
            chat_rev: 0,
            club_rev: 0,
            chat_requested: HashSet::new(),
            composer_for: first_thread_id,
            presence_picked: false,
            store: opts.store.clone(),
            last_saved,
            avatar_tx: opts.avatars.clone(),
            avatars_requested: HashSet::new(),
            pics: HashMap::new(),
            comp: None,
            surface_game: None,
            input: InputMapper::default(),
            frame_epoch: 0,
            rendered_epoch: 0,
            capture_scheduled: false,
            last_cursor: None,
            _subs: subs,
        };
        // The preview's placeholder people (live data asks once the daemon's snapshot arrives).
        overlay.request_avatars();
        // Live, the hotkey (registered at startup to settle which one works) waits for a game.
        if !overlay.preview {
            overlay.sync_hotkey(cx);
        }
        overlay
    }

    // ----- profile pictures -----

    /// `profile_id`'s cached picture, once the avatar worker has it.
    pub(crate) fn pic(&self, profile_id: &str) -> Option<Arc<Path>> {
        self.pics.get(profile_id).cloned()
    }

    /// Our own profile id: the live session's, else the data's stand-in (preview).
    fn self_profile_id(&self) -> Option<&str> {
        let session = self.model.session.as_ref().map(|s| s.profile_id.as_str());
        session.filter(|id| !id.is_empty()).or_else(|| Some(self.ui.data.self_id.as_str()).filter(|id| !id.is_empty()))
    }

    pub(crate) fn self_pic(&self) -> Option<Arc<Path>> {
        self.self_profile_id().and_then(|id| self.pic(id))
    }

    /// Ask the avatar worker (without blocking) for everyone on screen not asked about yet: us, friends, friend
    /// requests, the pending invite's sender and toast senders. It answers through [`Overlay::avatar_ready`].
    pub fn request_avatars(&mut self) {
        let Some(tx) = self.avatar_tx.clone() else { return };
        let d = &self.ui.data;
        let ids: Vec<String> = self
            .self_profile_id()
            .into_iter()
            .chain(d.friends.iter().map(|f| f.id.as_str()))
            .chain(d.requests.iter().map(|r| r.id.as_str()))
            .chain(d.invite.iter().map(|i| i.from.as_str()))
            .chain(d.threads.iter().filter_map(|t| match &t.kind {
                ThreadKind::Direct(id) => Some(id.as_str()),
                ThreadKind::Group(_) => None,
            }))
            .chain(self.ui.toasts.iter().filter_map(|t| t.friend.as_deref()))
            .filter(|id| avatars::valid_profile_id(id) && !self.avatars_requested.contains(*id))
            .map(str::to_string)
            .collect();
        for id in ids {
            if self.avatars_requested.insert(id.clone()) {
                let _ = tx.send(id);
            }
        }
    }

    /// The avatar worker has `profile_id`'s picture (downloaded, or from the disk cache).
    pub fn avatar_ready(&mut self, profile_id: String, path: PathBuf, cx: &mut Context<Self>) {
        let path: Arc<Path> = path.into();
        if self.pics.get(&profile_id) != Some(&path) {
            self.pics.insert(profile_id, path);
            cx.notify();
        }
    }

    /// Save the settings if they changed since the last save. Called after renders, never mid-drag.
    fn persist(&mut self) {
        let Some(store) = &self.store else { return };
        let now = Persisted::capture(&self.ui);
        if self.last_saved.as_ref() == Some(&now) {
            return;
        }
        match store.save(&now) {
            Ok(()) => tracing::debug!("overlay settings saved"),
            // Not retried until something else changes.
            Err(e) => tracing::warn!(error = %e, "cannot save the overlay settings"),
        }
        self.last_saved = Some(now);
    }

    /// The daemon that started us is gone: put the game back in front and exit.
    pub fn quit(&mut self, cx: &mut Context<Self>) {
        tracing::info!("daisy-daemon is gone; daisy-app quits with it");
        self.persist();
        self.close(cx);
        cx.quit();
    }

    pub fn hwnd(&self) -> Hwnd {
        self.hwnd
    }

    fn send(&self, cmd: UiCommand) {
        if let Some(tx) = &self.commands {
            let _ = tx.send(cmd);
        }
    }

    // ----- open / close -----

    /// A control pipe message. The surface's pacing and input are handled on their own (they come at the game's
    /// frame and input rate, and change nothing else); everything else goes through the model and a re-render.
    pub fn on_control(&mut self, msg: ControlMsg, window: &mut Window, cx: &mut Context<Self>) {
        match self.model.apply_control(msg) {
            Intent::FrameConsumed { game_pid, generation } => self.frame_consumed(game_pid, generation, window, cx),
            Intent::SurfaceInput { game_pid, input } => self.surface_input(game_pid, &input),
            intent => {
                self.sync_live();
                self.handle_intent(intent, window, cx);
                cx.notify();
            }
        }
    }

    pub fn handle_intent(&mut self, intent: Intent, window: &mut Window, cx: &mut Context<Self>) {
        match intent {
            Intent::None => {}
            Intent::FrameConsumed { game_pid, generation } => self.frame_consumed(game_pid, generation, window, cx),
            Intent::SurfaceInput { game_pid, input } => self.surface_input(game_pid, &input),
            Intent::Open { source, game_pid } => {
                self.open(source, game_pid, window, cx);
                if let TriggerSource::InGame { section } = source {
                    if let Some(p) = model::panel_for_section(section) {
                        self.show_panel(p);
                    }
                }
            }
            Intent::Close => self.close(cx),
            Intent::ShowPanel(p) => {
                self.show_panel(p);
                cx.notify();
            }
            Intent::ShowPicker(picker) => self.show_live_picker(picker, window, cx),
            Intent::PickerClosed(id) => {
                if self.ui.picker.as_ref().is_some_and(|p| p.picker_id == id) {
                    self.drop_picker(cx);
                }
            }
            Intent::InviteReceived(invite) => self.invite_received(&invite, cx),
            Intent::ChatMessage(message) => self.chat_message(&message, cx),
            Intent::ActionResult { action_id, action: _, ok, message } => self.action_result(action_id, ok, &message, cx),
            Intent::ConnectionLost => {
                if let Some(t) = self.ui.fail_pending() {
                    self.push_toast(t, true, cx);
                }
                // The daemon cancels its pickers when its UI goes away.
                if self.ui.picker.is_some() {
                    self.drop_picker(cx);
                }
            }
            Intent::Quit => self.quit(cx),
        }
        self.sync_game(cx);
        self.sync_chat_view(cx);
        // A game's surface came, went or was resized.
        self.sync_surface(cx);
        // Game pids / session may have changed what the closed layer shows.
        self.sync_closed_layer(cx);
    }

    // ----- the game's in-game overlay surface -----

    /// Draw into the surface of the game that asked (else the first running game's), or into the topmost window
    /// when no game has one.
    fn sync_surface(&mut self, cx: &mut Context<Self>) {
        let wanted = self.model.surface_for(self.surface_game).cloned();
        match offscreen::surface_change(self.comp.as_ref().map(|c| &c.info), wanted.as_ref()) {
            SurfaceChange::Keep => {}
            SurfaceChange::Enter(new) => self.attach_surface(new, cx),
            SurfaceChange::Switch { new, clear_old } => {
                if clear_old {
                    // The other game still composites our last frame: take it down there.
                    self.clear_surface();
                }
                self.attach_surface(new, cx);
            }
            SurfaceChange::Leave => self.detach_surface(cx),
        }
    }

    fn attach_surface(&mut self, info: OverlaySurfaceInfo, cx: &mut Context<Self>) {
        let (game_pid, generation, w, h) = (info.game_pid, info.generation, info.width, info.height);
        let comp = match Compositor::open(info) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(game_pid, generation, error = %e, "cannot open the game's overlay surface; using the window");
                if self.comp.is_some() {
                    self.detach_surface(cx);
                }
                return;
            }
        };
        tracing::info!(game_pid, generation, w, h, "drawing the overlay into the game's surface");
        let entering = self.comp.replace(comp).is_none();
        self.frame_epoch += 1;
        self.last_cursor = None;
        offscreen::subclass::set_compositing(true);
        if entering {
            self.input = InputMapper::new(offscreen::window::caps_lock_on());
            if self.model.open {
                // Open as a topmost window until now: move it into the game, which hands over its input once told
                // the overlay is up.
                self.restore_to = None;
                self.send(UiCommand::SetOverlayOpen { open: true });
            }
        }
        self.closed_layer_shown = !self.model.open && self.closed_layer_has_content();
        if self.model.open || self.closed_layer_shown {
            self.show_surface_window(cx);
        } else {
            let hwnd = self.hwnd;
            cx.spawn(async move |_this, _cx| win32::hide(hwnd)).detach();
        }
        cx.notify();
    }

    /// The game's surface is gone: back to the topmost window (the daemon has closed the overlay in that game).
    fn detach_surface(&mut self, cx: &mut Context<Self>) {
        let Some(comp) = self.comp.take() else { return };
        tracing::info!(game_pid = comp.game_pid(), "the game's overlay surface is gone; using the window");
        offscreen::subclass::set_compositing(false);
        self.input = InputMapper::default();
        self.dismiss(cx);
        let hwnd = self.hwnd;
        cx.spawn(async move |_this, _cx| offscreen::window::leave_surface(hwnd)).detach();
        // Re-show the closed layer (toasts, HUD) as the topmost window if it has anything.
        self.closed_layer_shown = false;
        self.sync_closed_layer(cx);
    }

    /// Show the cloaked, off-screen window at the surface's size, so GPUI draws it.
    fn show_surface_window(&self, cx: &mut Context<Self>) {
        let Some(c) = &self.comp else { return };
        let (hwnd, w, h) = (self.hwnd, c.info.width, c.info.height);
        // Deferred like in `open`: these Win32 calls re-enter the window procedure.
        cx.spawn(async move |_this, _cx| offscreen::window::show_for_surface(hwnd, w, h)).detach();
    }

    /// Wipe our pixels from the surface (nothing of ours over the game) and tell the game.
    fn clear_surface(&mut self) {
        self.frame_epoch += 1;
        let Some(c) = &mut self.comp else { return };
        let cmd = match c.clear() {
            Ok(cmd) => cmd,
            Err(e) => {
                tracing::warn!(game_pid = c.game_pid(), error = %e, "cannot clear the game's overlay surface");
                None
            }
        };
        if let Some(cmd) = cmd {
            c.pacer.sent(Instant::now());
            self.send(cmd);
        }
    }

    /// Copy the frame GPUI drew last into the surface (called right after it was drawn, or when the game caught up).
    /// A frame that changed something is followed by another look on the next frame: GPU-side animations (the
    /// loading spinner's `TimedTransformation`) move without a re-render, so that keeps them going at the game's pace
    /// and stops one frame after everything is still.
    fn capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let Some(c) = &mut self.comp else { return };
        // That frame predates a clear or a new surface: the draw that follows is copied instead.
        if self.rendered_epoch != self.frame_epoch {
            return;
        }
        if !c.pacer.can_send(now) {
            c.pacer.defer();
            return;
        }
        let img = match window.render_to_image() {
            Ok(img) => img,
            Err(e) => {
                tracing::warn!("cannot read the overlay frame back: {e:#}");
                return;
            }
        };
        let cmd = match c.present(img.as_raw(), img.width(), img.height()) {
            Ok(cmd) => cmd,
            Err(e) => {
                // Retried from `tick`.
                tracing::debug!(error = %e, "overlay frame skipped");
                c.pacer.defer();
                None
            }
        };
        if let Some(cmd) = cmd {
            c.pacer.sent(now);
            self.send(cmd);
            self.request_capture(window, cx);
        }
    }

    /// After each draw while a surface is in use: copy the frame once it is on the GPU.
    fn schedule_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rendered_epoch = self.frame_epoch;
        self.request_capture(window, cx);
    }

    /// Capture on the next frame (once, however often asked before then).
    fn request_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.comp.is_none() || std::mem::replace(&mut self.capture_scheduled, true) {
            return;
        }
        let this = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            let _ = this.update(cx, |this, cx| {
                this.capture_scheduled = false;
                this.capture(window, cx);
            });
        });
    }

    fn frame_consumed(&mut self, game_pid: u32, generation: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.comp.as_mut().filter(|c| c.is(game_pid, generation)) else { return };
        if c.pacer.consumed() {
            self.capture(window, cx);
        }
    }

    /// The player's input in the game, while the overlay is open there: replayed on our window, in order.
    fn surface_input(&mut self, game_pid: u32, input: &OverlayInput) {
        if !self.model.open || self.comp.as_ref().is_none_or(|c| c.game_pid() != game_pid) {
            return;
        }
        let origin = match input {
            OverlayInput::Wheel { .. } => win32::client_rect_on_screen(self.hwnd).map_or((0, 0), |r| (r.left, r.top)),
            _ => (0, 0),
        };
        let messages = self.input.map(input, origin);
        offscreen::window::post(self.hwnd, &messages);
    }

    /// GPUI changed the cursor (window subclass): show the same one in the game while the overlay is open there (the
    /// last one is sent again on open).
    pub fn cursor_changed(&mut self, hcursor: isize) {
        let Some(game_pid) = self.comp.as_ref().map(Compositor::game_pid) else { return };
        let Some(cursor) = offscreen::window::cursor_id(hcursor) else { return };
        if self.last_cursor != Some(cursor) {
            self.last_cursor = Some(cursor);
            if self.model.open {
                self.send(UiCommand::SetOverlayCursor { game_pid, cursor });
            }
        }
    }

    /// Live, while the open Chat panel shows a channel: load its messages if none are, tell Ubisoft it has been read,
    /// and keep the composer's placeholder on its name.
    fn sync_chat_view(&mut self, cx: &mut Context<Self>) {
        let id = self.ui.active_thread.clone();
        if self.composer_for != id {
            let name = self.ui.data.thread(&id).map(|t| t.name.clone()).unwrap_or_default();
            self.inputs.composer.update(cx, |i, cx| i.set_placeholder(format!("Message {name}"), cx));
            self.composer_for = id.clone();
        }
        if self.preview || !self.model.open || !self.ui.layout.is_open(Panel::Chat) || id.is_empty() {
            return;
        }
        if self.model.chat_unloaded(&id) && self.chat_requested.insert(id.clone()) {
            self.send(UiCommand::LoadChatMessages { channel_id: id.clone() });
        }
        if let Some(message_id) = self.model.ack_chat(&id) {
            self.send(UiCommand::AckChatChannel { channel_id: id, message_id });
            self.sync_live();
            cx.notify();
        }
    }

    /// A new chat message: scroll to it if its thread is on show, else a subtle toast (not for our own).
    fn chat_message(&mut self, m: &daisy_ipc::ChatMessageInfo, cx: &mut Context<Self>) {
        let on_show = self.model.open && self.ui.layout.is_open(Panel::Chat) && self.ui.active_thread == m.channel_id;
        if on_show || m.channel_id == self.ui.active_thread {
            self.chat_scroll.scroll_to_bottom();
        }
        if on_show || self.model.is_me(&m.author_id) {
            return;
        }
        let who = match self.ui.data.thread(&m.channel_id) {
            Some(t) if matches!(t.kind, ThreadKind::Direct(_)) => t.name.clone(),
            Some(t) => {
                let author = self.ui.data.friend(&m.author_id).map_or("Someone", |f| f.name.as_str());
                format!("{author} · {}", t.name)
            }
            None => self.ui.data.friend(&m.author_id).map_or_else(|| "New message".into(), |f| f.name.clone()),
        };
        let toast = Toast::new(ToastKind::Chat, who, m.text.clone()).with_friend(m.author_id.clone()).with_thread(m.channel_id.clone());
        self.push_toast(toast, false, cx);
    }

    /// A game started or ended (live only; the preview has no daemon).
    fn sync_game(&mut self, cx: &mut Context<Self>) {
        if self.model.games_rev == self.games_rev {
            return;
        }
        self.games_rev = self.model.games_rev;
        // A new match / game: everyone can be invited again.
        self.ui.invited.clear();
        if !self.model.game_running() {
            // Nothing left to overlay: don't leave a shade over the desktop.
            self.dismiss(cx);
        }
        self.sync_hotkey(cx);
    }

    /// Whether the global hotkey should be held: live, only while a game runs, so it is never swallowed on the desktop.
    fn hotkey_wanted(&self) -> bool {
        self.preview || self.model.game_running()
    }

    /// Register or release the global hotkey to match [`Overlay::hotkey_wanted`].
    fn sync_hotkey(&mut self, cx: &mut Context<Self>) {
        let want = self.hotkey_wanted();
        if self.ui.capturing_hotkey || want == self.hotkey.is_some() {
            return;
        }
        if !want {
            tracing::info!("no game running: overlay hotkey released");
            self.hotkey = None;
            return;
        }
        let spec = self.ui.settings.hotkey.clone();
        match register_hotkey(&spec, &self.hotkey_tx) {
            Ok(h) => {
                tracing::info!(hotkey = %spec.label(), "game running: overlay hotkey registered");
                self.hotkey = Some(h);
            }
            Err(e) => {
                tracing::warn!("{e}");
                let sub = format!("{} is in use by another app · pick another in Settings", spec.label());
                self.push_toast(Toast::new(ToastKind::Info, "Overlay hotkey is off", sub), true, cx);
            }
        }
    }

    /// The rect to cover (the game's client area, else the primary monitor) and the window to restore focus to.
    fn target(&self, game_pid: Option<u32>) -> (win32::Rect, Option<Hwnd>) {
        let game = win32::find_game_window(&self.model.candidate_pids(game_pid));
        let rect = game.and_then(win32::client_rect_on_screen).unwrap_or_else(win32::primary_monitor_rect);
        (rect, win32::restore_target(game, win32::foreground_window(), self.hwnd))
    }

    pub fn open(&mut self, source: TriggerSource, game_pid: Option<u32>, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.open {
            return;
        }
        // The game that asked gets the overlay in its own surface, if it has one.
        if game_pid.is_some() {
            self.surface_game = game_pid;
            self.sync_surface(cx);
        }
        let overlay = self.hwnd;
        let in_game = self.comp.as_ref().map(|c| (c.game_pid(), c.info.width, c.info.height));
        let (rect, restore_to) = match in_game {
            Some(_) => (win32::Rect::default(), None),
            None => self.target(game_pid),
        };
        match in_game {
            Some((pid, w, h)) => tracing::info!(%source, game_pid = pid, w, h, "opening overlay in the game's surface"),
            None => tracing::info!(%source, ?restore_to, ?rect, "opening overlay"),
        }
        self.restore_to = restore_to;
        self.model.set_open(true, Some(source));
        self.send(UiCommand::SetOverlayOpen { open: true });
        self.open_gen += 1;
        self.ui.popover = false;
        // Opening while an invite toast is up lands on Friends.
        if let Some(id) = self.ui.toasts.iter().find(|t| t.kind == ToastKind::Invite).map(|t| t.id) {
            self.ui.dismiss_toast(id);
            self.show_panel(Panel::Friends);
        }
        for p in self.ui.layout.open.clone() {
            self.bump_panel(p);
        }
        self.closed_layer_shown = false;
        // Ask again for everyone shown: answered from the worker's memory (no network) unless a failed download's
        // retry backoff has run out.
        self.avatars_requested.clear();
        self.request_avatars();
        // Channels that came up empty last time may have messages now.
        self.chat_requested.clear();
        cx.notify();

        // Win32 calls that synchronously re-enter GPUI's window procedure (WM_SIZE, WM_ACTIVATE, ...) must not run
        // while the App is borrowed, i.e. inside this update. Run them on the next main-loop turn instead.
        let focus = self.focus.clone();
        if let Some((game_pid, w, h)) = in_game {
            // In the game: the game keeps the foreground and forwards the input; only GPUI's own focus moves.
            self.input = InputMapper::new(offscreen::window::caps_lock_on());
            if let Some(cursor) = self.last_cursor {
                self.send(UiCommand::SetOverlayCursor { game_pid, cursor });
            }
            cx.spawn_in(window, async move |_this, cx| {
                offscreen::window::show_for_surface(overlay, w, h);
                let _ = cx.update(|window, cx| window.focus(&focus, cx));
            })
            .detach();
            return;
        }
        cx.spawn_in(window, async move |_this, cx| {
            win32::place_topmost(overlay, rect);
            win32::set_click_through(overlay, false);
            let focused = win32::show_and_focus(overlay);
            tracing::debug!(focused, "overlay shown");
            let _ = cx.update(|window, cx| window.focus(&focus, cx));
        })
        .detach();
    }

    /// Close by the user's hand (Esc, the hotkey, the shade, ...): focus goes back to where it was on open.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.close_with(true, cx);
    }

    /// Close because the user went elsewhere (or the game is gone): leave focus where it is now.
    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.close_with(false, cx);
    }

    fn close_with(&mut self, restore_focus: bool, cx: &mut Context<Self>) {
        if !self.model.open {
            return;
        }
        let restore_to = self.restore_to.take().filter(|_| restore_focus);
        tracing::info!(?restore_to, "closing overlay");
        self.model.set_open(false, None);
        self.send(UiCommand::SetOverlayOpen { open: false });
        self.ui.popover = false;
        self.end_hotkey_capture(None, cx);
        self.drag = None;
        if self.ui.layout.is_open(Panel::Picker) {
            // A live picker closed with the overlay is a cancel, which the game hears about.
            match self.ui.submit_picker(false, self.vp) {
                Some(cmd) => self.send(cmd),
                None => {
                    self.ui.close_picker(self.vp);
                }
            }
        }
        let keep = self.closed_layer_has_content();
        self.closed_layer_shown = keep;
        cx.notify();

        let overlay = self.hwnd;
        if self.comp.is_some() {
            // In the game: let go of any key or button still held, and with nothing left to show take our pixels off
            // the game at once (the game got its input back with `SetOverlayOpen { open: false }`).
            let release = self.input.release();
            offscreen::window::post(overlay, &release);
            if !keep {
                self.clear_surface();
                cx.spawn(async move |_this, _cx| win32::hide(overlay)).detach();
            }
            return;
        }

        // Deferred like in `open`: these Win32 calls re-enter the window procedure.
        cx.spawn(async move |_this, _cx| {
            win32::set_click_through(overlay, true);
            if !keep {
                win32::hide(overlay);
            }
            if let Some(game) = restore_to {
                win32::hand_back_focus(game);
            }
        })
        .detach();
    }

    pub fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The hotkey is unregistered while Settings listens for a new one, but a press may already be queued.
        if self.ui.capturing_hotkey {
            return;
        }
        let intent = self.model.hotkey();
        self.handle_intent(intent, window, cx);
    }

    /// The closed layer only draws over a running game (or in preview), and only when it has something to show.
    fn closed_layer_has_content(&self) -> bool {
        let game = self.preview || !self.model.active_game_pids.is_empty();
        game && (!self.ui.toasts.is_empty() || self.ui.hud_visible())
    }

    /// While closed: show the click-through layer when it has content, hide the window when it does not.
    fn sync_closed_layer(&mut self, cx: &mut Context<Self>) {
        let want = self.closed_layer_has_content();
        if self.model.open || want == self.closed_layer_shown {
            return;
        }
        self.closed_layer_shown = want;
        let overlay = self.hwnd;
        if self.comp.is_some() {
            if want {
                self.show_surface_window(cx);
            } else {
                // The last toast went: take it off the game now, and stop drawing (0 fps while there is nothing).
                self.clear_surface();
                cx.spawn(async move |_this, _cx| win32::hide(overlay)).detach();
            }
            return;
        }
        let rect = want.then(|| self.target(None).0);
        // Deferred like in `open`: these Win32 calls re-enter the window procedure.
        cx.spawn(async move |_this, _cx| match rect {
            Some(rect) => {
                win32::set_click_through(overlay, true);
                win32::place_topmost(overlay, rect);
                win32::show_no_activate(overlay);
            }
            None => win32::hide(overlay),
        })
        .detach();
    }

    // ----- panels -----

    fn bump_panel(&mut self, p: Panel) {
        *self.panel_gen.entry(p).or_default() += 1;
    }

    fn show_panel(&mut self, p: Panel) {
        if !self.ui.layout.is_open(p) {
            self.bump_panel(p);
        }
        self.ui.ensure_panel(p, self.vp);
    }

    fn toggle_panel(&mut self, p: Panel, cx: &mut Context<Self>) {
        if !self.ui.layout.is_open(p) {
            self.bump_panel(p);
            if p == Panel::Chat {
                self.chat_scroll.scroll_to_bottom();
            }
        }
        self.ui.toggle_panel(p, self.vp);
        self.sync_chat_view(cx);
        cx.notify();
    }

    /// The game's "invite friends" flow: the UNO picker takes over the panel area.
    fn show_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ui.open_picker(self.vp);
        self.present_picker(TriggerSource::Hotkey, None, window, cx);
    }

    /// The daemon relayed a game's picker request: show it over the game (only live; the preview has no daemon).
    fn show_live_picker(&mut self, picker: FriendPicker, window: &mut Window, cx: &mut Context<Self>) {
        if self.preview {
            return;
        }
        let game_pid = picker.game_pid;
        self.ui.open_live_picker(picker, self.vp);
        self.present_picker(TriggerSource::InGame { section: 5 }, game_pid, window, cx);
    }

    fn present_picker(&mut self, source: TriggerSource, game_pid: Option<u32>, window: &mut Window, cx: &mut Context<Self>) {
        self.bump_panel(Panel::Picker);
        self.inputs.picker_search.update(cx, |i, cx| i.clear(cx));
        if self.model.open {
            cx.notify();
        } else {
            self.open(source, game_pid, window, cx);
        }
    }

    /// The daemon's picker went away: take it (and the overlay) down.
    fn drop_picker(&mut self, cx: &mut Context<Self>) {
        self.ui.close_picker(self.vp);
        self.close(cx);
    }

    fn finish_picker(&mut self, send: bool, cx: &mut Context<Self>) {
        if self.ui.picker.is_some() {
            // Live: the daemon answers the game. A send keeps the picker up until it says it's done; a cancel
            // closes it (and the overlay) at once.
            if let Some(cmd) = self.ui.submit_picker(send, self.vp) {
                self.send(cmd);
            }
            if send {
                cx.notify();
            } else {
                self.close(cx);
            }
            return;
        }
        let names = self.ui.close_picker(self.vp);
        self.close(cx);
        if send && !names.is_empty() {
            let toast = Toast::new(ToastKind::Info, format!("Invited {}", names.join(", ")), "UNO · invites sent from the game");
            self.push_toast(toast, true, cx);
        }
    }

    // ----- escape / keys -----

    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ui.capturing_hotkey {
            self.end_hotkey_capture(None, cx);
        } else if self.ui.popover {
            self.ui.popover = false;
        } else if self.ui.layout.is_open(Panel::Picker) {
            self.finish_picker(false, cx);
        } else {
            self.close(cx);
            return;
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Settings → Overlay hotkey is listening: the next non-modifier key becomes the hotkey.
    fn capture_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        // Escape is handled by the CloseOverlay action.
        if !self.ui.capturing_hotkey || k.key == "escape" {
            return;
        }
        cx.stop_propagation();
        let m = k.modifiers;
        let mods = Mods { ctrl: m.control, alt: m.alt, shift: m.shift, win: m.platform };
        match HotkeySpec::from_key(mods, &k.key) {
            Ok(spec) => self.end_hotkey_capture(Some(spec), cx),
            // A bare modifier, Escape, arrows, ...: keep listening quietly.
            Err(HotkeyReject::Unsupported) => {}
            // A bare typing key: keep listening and say why it was refused.
            Err(e @ HotkeyReject::NeedsModifier) => {
                self.ui.hotkey_hint = Some(e.to_string());
                cx.notify();
            }
        }
    }

    /// Settings → Overlay hotkey → Change: unregister the current hotkey while listening, so pressing it neither
    /// toggles the overlay nor gets swallowed before we can capture it.
    fn begin_hotkey_capture(&mut self, cx: &mut Context<Self>) {
        if self.ui.capturing_hotkey {
            return;
        }
        self.ui.capturing_hotkey = true;
        self.ui.hotkey_hint = None;
        drop(self.hotkey.take());
        cx.notify();
    }

    /// Stop listening: register `new` if given (falling back to the previous hotkey if that fails), else restore the
    /// previous hotkey. Any failure is surfaced as a toast rather than silently leaving no hotkey.
    fn end_hotkey_capture(&mut self, new: Option<HotkeySpec>, cx: &mut Context<Self>) {
        if !self.ui.capturing_hotkey {
            return;
        }
        self.ui.capturing_hotkey = false;
        self.ui.hotkey_hint = None;
        if let Some(spec) = new {
            match register_hotkey(&spec, &self.hotkey_tx) {
                Ok(h) => {
                    tracing::info!(hotkey = %spec.label(), "overlay hotkey changed");
                    self.hotkey = Some(h);
                    self.ui.hotkey_changed(spec);
                }
                Err(e) => {
                    tracing::warn!("{e}");
                    let t = Toast::new(ToastKind::Info, format!("{} is unavailable", spec.label()), "Another app already uses it");
                    self.push_toast(t, true, cx);
                }
            }
        }
        if self.hotkey.is_none() && self.hotkey_wanted() {
            let old = self.ui.settings.hotkey.clone();
            match register_hotkey(&old, &self.hotkey_tx) {
                Ok(h) => self.hotkey = Some(h),
                Err(e) => {
                    tracing::error!("restoring the overlay hotkey failed: {e}");
                    let sub = format!("{} could not be re-registered · pick another in Settings", old.label());
                    self.push_toast(Toast::new(ToastKind::Info, "Overlay hotkey is off", sub), true, cx);
                }
            }
        }
        // A new hotkey picked with no game running was only checked: release it until one starts.
        self.sync_hotkey(cx);
        cx.notify();
    }

    // ----- toasts -----

    pub fn push_toast(&mut self, toast: Toast, force: bool, cx: &mut Context<Self>) {
        if self.ui.push_toast(toast, force).is_none() {
            tracing::debug!("toast suppressed (muted or do not disturb)");
        }
        // e.g. an invite from someone we hadn't asked about yet.
        self.request_avatars();
        cx.notify();
        self.sync_closed_layer(cx);
    }

    fn click_toast(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(t) = self.ui.dismiss_toast(id) else { return };
        if let Some(thread) = t.thread.filter(|th| self.ui.data.thread(th).is_some()) {
            self.ui.select_thread(&thread);
            self.chat_scroll.scroll_to_bottom();
        }
        if let Some(p) = t.opens {
            self.show_panel(p);
        }
        self.sync_chat_view(cx);
        cx.notify();
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        if self.ui.expire_toasts(now) {
            cx.notify();
            self.sync_closed_layer(cx);
        }
        if self.comp.as_ref().is_some_and(|c| c.pacer.overdue(now)) {
            self.capture(window, cx);
        }
    }

    // ----- friends / chat / misc actions -----

    /// Copy the daemon's friends, requests and presence (from the control pipe) into what the panels show (not in
    /// preview: that keeps its placeholder friends), then ask for the profile pictures of anyone new.
    pub fn sync_live(&mut self) {
        if !self.preview {
            if self.model.invites_rev != self.invites_rev {
                self.invites_rev = self.model.invites_rev;
                live::apply_invites(&mut self.ui, &self.model.invites);
            }
            let friends_changed = self.model.friends_rev != self.friends_rev;
            if friends_changed {
                self.friends_rev = self.model.friends_rev;
                live::apply_friends(&mut self.ui, &self.model.friends, &self.model.requests);
                if let Some(p) = self.model.presence.filter(|_| !self.presence_picked) {
                    self.ui.presence = live::presence_from_ipc(p);
                }
            }
            // Thread names come from the friends list too.
            if friends_changed || self.model.chat_rev != self.chat_rev {
                self.chat_rev = self.model.chat_rev;
                let me = self.model.session.as_ref().map(|s| s.profile_id.clone()).unwrap_or_default();
                live::apply_chat(&mut self.ui, &self.model.chat_channels, &me, live::Clock::now());
            }
            if self.model.club_rev != self.club_rev {
                self.club_rev = self.model.club_rev;
                live::apply_club(&mut self.ui, &self.model.club);
            }
        }
        self.request_avatars();
    }

    /// A friend invited us to a game (the invite card itself comes from [`Overlay::sync_live`]).
    fn invite_received(&mut self, invite: &GameInviteInfo, cx: &mut Context<Self>) {
        let game = invite.product_name.clone().unwrap_or_else(|| "their game".into());
        let t = Toast::new(ToastKind::Invite, format!("{} invited you", invite.from_name), game).with_friend(invite.from_profile_id.clone());
        self.push_toast(t, false, cx);
    }

    /// The daemon answered one of our actions: say how it went.
    fn action_result(&mut self, action_id: u64, ok: bool, message: &str, cx: &mut Context<Self>) {
        let outcome = self.ui.action_result(action_id, ok, message);
        match outcome.action {
            // A cancelled picker needs no toast.
            Some(PendingAction::Picker { picked: 0, .. }) if ok => {}
            // Joining: hand the screen back to the game, which takes it from here.
            Some(PendingAction::RespondInvite { accept: true, .. }) if ok => {
                self.close(cx);
                self.push_toast(outcome.toast, true, cx);
            }
            // Sent: the message itself is the confirmation. Clear the composer if it still holds what was sent.
            Some(PendingAction::SendChat { thread, text }) if ok => {
                let composer = self.inputs.composer.read(cx).text().trim().to_string();
                if thread == self.ui.active_thread && composer == text {
                    self.inputs.composer.update(cx, |i, cx| i.clear(cx));
                }
                self.chat_scroll.scroll_to_bottom();
            }
            _ => self.push_toast(outcome.toast, true, cx),
        }
        cx.notify();
    }

    /// The presence popover: show it at once, and have the daemon tell Ubisoft.
    fn set_presence(&mut self, p: Presence, cx: &mut Context<Self>) {
        self.ui.presence = p;
        self.ui.popover = false;
        self.presence_picked = true;
        self.send(UiCommand::SetPresence { status: live::presence_to_ipc(p) });
        cx.notify();
    }

    fn set_add_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.ui.add_open = open;
        if open {
            let f = self.inputs.add_friend.read(cx).focus_handle(cx);
            window.focus(&f, cx);
        } else {
            self.inputs.add_friend.update(cx, |i, cx| i.clear(cx));
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    /// Do a friends action: live, it returns the command for the daemon; the preview does it locally.
    fn act(&mut self, action: impl FnOnce(&mut UiState) -> Option<UiCommand>, cx: &mut Context<Self>) {
        if let Some(cmd) = action(&mut self.ui) {
            self.send(cmd);
        }
        cx.notify();
    }

    fn submit_add_friend(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.inputs.add_friend.read(cx).text().to_string();
        match self.ui.add_friend(&name) {
            Ok(cmd) => {
                self.set_add_open(false, window, cx);
                self.act(|_| cmd, cx);
            }
            Err(e) => {
                tracing::debug!(?e, "add friend rejected");
                self.inputs.add_friend.update(cx, |i, cx| i.select_all_text(cx));
            }
        }
    }

    /// Live, the message goes to Ubisoft through the daemon and the composer keeps it until that worked (the message
    /// itself shows when it comes back); the preview adds it locally.
    fn send_message(&mut self, cx: &mut Context<Self>) {
        let text = self.inputs.composer.read(cx).text().to_string();
        if self.preview {
            if self.ui.send_message(&text, &now_hm()) {
                self.inputs.composer.update(cx, |i, cx| i.clear(cx));
                self.chat_scroll.scroll_to_bottom();
            }
        } else if let Some(cmd) = self.ui.send_chat(&text) {
            self.send(cmd);
        }
        cx.notify();
    }

    fn select_thread(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.ui.select_thread(id);
        self.after_thread_change(window, cx);
    }

    // ----- rewards / challenges -----

    /// Redeem: a free reward at once; one that costs Units asks to confirm first.
    fn redeem_click(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.ui.ask_redeem(id) {
            self.confirm_redeem(id, cx);
        }
        cx.notify();
    }

    fn confirm_redeem(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(cmd) = self.ui.redeem(id) {
            self.send(cmd);
        }
        cx.notify();
    }

    /// Fetch level, challenges, rewards and achievements again.
    fn refresh_club(&mut self, cx: &mut Context<Self>) {
        self.send(UiCommand::RefreshClub);
        cx.notify();
    }

    fn open_thread_for(&mut self, friend: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ui.layout.is_open(Panel::Chat) {
            self.bump_panel(Panel::Chat);
        }
        self.ui.open_thread_for(friend, self.vp);
        self.after_thread_change(window, cx);
    }

    fn after_thread_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_chat_view(cx);
        self.chat_scroll.scroll_to_bottom();
        let f = self.inputs.composer.read(cx).focus_handle(cx);
        window.focus(&f, cx);
        cx.notify();
    }

    /// Whether the invite on show is a live one (Ubisoft hears about the answer) rather than the preview's.
    fn live_invite(&self) -> bool {
        self.ui.data.invite.as_ref().is_some_and(|i| i.invite_id.is_some())
    }

    fn decline_invite(&mut self, cx: &mut Context<Self>) {
        if self.live_invite() {
            self.act(|ui| ui.respond_invite(false), cx);
        } else {
            self.ui.data.invite = None;
            cx.notify();
        }
    }

    fn accept_invite(&mut self, cx: &mut Context<Self>) {
        if self.live_invite() {
            // The daemon hands the session to the game; the result closes the overlay.
            self.act(|ui| ui.respond_invite(true), cx);
            return;
        }
        // The preview: pretend to join.
        let Some(inv) = self.ui.data.invite.as_mut().filter(|i| !i.joining) else { return };
        inv.joining = true;
        let from = inv.from.clone();
        let who = self.ui.data.friend(&from).map(|f| f.name.clone()).unwrap_or_default();
        let game = self.ui.data.game_title.clone().unwrap_or_else(|| "Squad".into());
        // The overlay session this accept belongs to: if the user closes and reopens within the delay, the new
        // session must not be closed out from under them.
        let session = self.open_gen;
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Overlay>, cx| {
            cx.background_executor().timer(Duration::from_millis(900)).await;
            let _ = this.update(cx, |this, cx| {
                this.ui.data.invite = None;
                if this.open_gen == session {
                    this.close(cx);
                }
                let t = Toast::new(ToastKind::Info, format!("Joined {who}’s squad"), format!("{game} · loading lobby"));
                this.push_toast(t, true, cx);
            });
        })
        .detach();
    }

    // ----- `--preview` presets -----

    /// Open the preview demo in `preset`'s state, like the prototype's screenshot URL params.
    pub fn preview(&mut self, preset: &Preset, window: &mut Window, cx: &mut Context<Self>) {
        self.open(TriggerSource::Hotkey, None, window, cx);
        if let Some(panels) = &preset.panels {
            self.ui.layout.set_open(panels, self.vp);
            self.ui.layout.reset(self.vp);
            for p in panels {
                self.bump_panel(*p);
            }
        }
        if preset.picker {
            self.show_picker(window, cx);
            self.ui.toggle_pick("v");
            self.ui.toggle_pick("l");
        }
        self.ui.popover |= preset.popover;
        if preset.closed {
            self.close(cx);
        }
        if preset.toasts {
            self.preview_toasts(cx);
        }
        cx.notify();
    }

    /// The prototype's demo strip: a squad invite, an achievement, and a friend coming online.
    fn preview_toasts(&mut self, cx: &mut Context<Self>) {
        let detail = "Rainbow Six Siege · casual squad · 1 of 5";
        self.ui.data.invite = Some(GameInvite { from: "v".into(), from_name: "Vireo".into(), detail: detail.into(), joining: false, invite_id: None });
        if let Some(f) = self.ui.data.friend_mut("n") {
            f.presence = Presence::Online;
            f.status = "Online · just now".into();
        }
        for mut t in [
            Toast::new(ToastKind::Invite, "Vireo invited you", detail).with_friend("v"),
            Toast::new(ToastKind::Achievement, "Achievement unlocked", "Untouchable · Win a round without taking damage"),
            Toast::new(ToastKind::FriendOnline, "nullbyte", "is online").with_friend("n"),
        ] {
            t.life = Duration::from_secs(3600); // keep them up for screenshots
            self.push_toast(t, false, cx);
        }
    }

    // ----- dragging -----

    fn start_drag(&mut self, target: DragTarget, pointer: Point<Pixels>) {
        let p = Vec2::new(f32::from(pointer.x), f32::from(pointer.y));
        let origin = match target {
            DragTarget::Panel(panel) => {
                self.ui.layout.raise(panel);
                self.ui.layout.position(panel, self.vp)
            }
            DragTarget::Hud => self.ui.hud_position(self.vp),
        };
        self.drag = Some(Drag { target, offset: Vec2::new(p.x - origin.x, p.y - origin.y), start: p, active: false });
    }

    fn drag_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(mut d) = self.drag else { return };
        if ev.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        let p = Vec2::new(f32::from(ev.position.x), f32::from(ev.position.y));
        if !d.active && ((p.x - d.start.x).abs() + (p.y - d.start.y).abs()) < 3.0 {
            return;
        }
        d.active = true;
        self.drag = Some(d);
        let to = Vec2::new(p.x - d.offset.x, p.y - d.offset.y);
        match d.target {
            DragTarget::Panel(panel) => {
                let size = self.ui.layout.size_of(panel, self.vp);
                self.ui.layout.pos.insert(panel, state::clamp(to, size, self.vp, state::TOP));
            }
            DragTarget::Hud => self.ui.hud_pos = Some(state::clamp(to, self.ui.hud_size, self.vp, state::EDGE)),
        }
        cx.notify();
    }

    fn drag_end(&mut self, cx: &mut Context<Self>) {
        if self.drag.take().is_some_and(|d| d.active) {
            cx.notify();
        }
    }

    /// While a drag is pending/active, follow the mouse anywhere in the window (panels occlude what is behind
    /// them, so element-level move handlers would not see every move).
    fn drag_tracker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = cx.entity().downgrade();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let w = weak.clone();
                window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _window, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = w.update(cx, |this, cx| this.drag_move(ev, cx));
                    }
                });
                let w = weak.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _window, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = w.update(cx, |this, cx| this.drag_end(cx));
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }

    /// Fold sizes measured during the last paint into the layout.
    fn absorb_measurements(&mut self) {
        let m = self.measured.borrow();
        for (p, size) in &m.panels {
            self.ui.layout.set_measured(*p, *size);
        }
        if let Some(h) = m.hud {
            self.ui.hud_size = h;
        }
    }

    /// Obstacles the toast stack steps around.
    fn toast_obstacles(&self) -> Vec<Rect> {
        let m = self.measured.borrow();
        let mut obs = Vec::new();
        if self.ui.hud_visible() {
            let p = self.ui.hud_position(self.vp);
            obs.push(Rect::new(p.x, p.y, self.ui.hud_size.0, self.ui.hud_size.1));
        }
        if self.model.open {
            obs.extend(m.bar);
            if let Some(me) = m.me_button.filter(|_| self.ui.popover) {
                obs.push(Rect::new(me.x, me.bottom() + 14.0, 236.0, 4.0 * 34.0 + 12.0));
            }
        }
        obs
    }
}

/// A zero-layout canvas that reports its parent's bounds (logical px) into `measured` after layout, and asks the
/// view to re-render once when they change.
pub fn measure(
    cell: &Rc<RefCell<Measured>>,
    view: WeakEntity<Overlay>,
    store: impl Fn(&mut Measured, Rect) -> bool + 'static,
) -> impl IntoElement {
    let cell = cell.clone();
    canvas(
        move |b, _window, cx| {
            let r = Rect::new(f32::from(b.origin.x), f32::from(b.origin.y), f32::from(b.size.width), f32::from(b.size.height));
            if store(&mut cell.borrow_mut(), r) {
                cx.defer(move |cx| {
                    let _ = view.update(cx, |_, cx| cx.notify());
                });
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

impl Render for Overlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let vp = window.viewport_size();
        self.vp = (f32::from(vp.width), f32::from(vp.height));
        self.absorb_measurements();
        // Every settings / layout change ends in a render: save here, but not while a panel is being dragged (the
        // drop is saved) nor while a new hotkey is being captured.
        if self.drag.is_none() && !self.ui.capturing_hotkey {
            self.persist();
        }
        // In a game's surface: copy this frame there once it is drawn.
        self.schedule_capture(window, cx);
        let open = self.model.open;

        div()
            .id("daisy-overlay")
            .track_focus(&self.focus)
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &CloseOverlay, window, cx| this.escape(window, cx)))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| this.capture_key(ev, cx)))
            .size_full()
            .relative()
            .overflow_hidden()
            .font_family(theme::FONT)
            .text_size(px(13.))
            .line_height(gpui::relative(1.35))
            .text_color(theme::fg())
            .when(self.preview, |d| d.child(chrome::backdrop()))
            .when(open, |d| d.child(self.render_shade(cx)).children(self.render_panels(window, cx)).child(self.render_bar(cx)))
            .when(self.ui.hud_visible(), |d| d.child(self.render_hud(cx)))
            .when(open && self.ui.popover, |d| d.child(self.render_popover(cx)))
            .child(self.render_toasts(cx))
            .when(self.drag.is_some(), |d| d.child(self.drag_tracker(cx)))
    }
}

/// Bind the overlay's keys (Esc) and the text field's keys.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([gpui::KeyBinding::new("escape", CloseOverlay, Some(KEY_CONTEXT))]);
    input::bind_keys(cx);
}

/// Measurement stores for [`measure`]: each records its slot and says whether it changed (by half a pixel or more).
pub mod store {
    use super::*;

    fn resized(prev: Option<(f32, f32)>, r: Rect) -> bool {
        prev.is_none_or(|(w, h)| (w - r.w).abs() >= 0.5 || (h - r.h).abs() >= 0.5)
    }
    fn rect(slot: &mut Option<Rect>, r: Rect) -> bool {
        let same = |a: Rect| (a.x - r.x).abs() < 0.5 && (a.y - r.y).abs() < 0.5 && (a.w - r.w).abs() < 0.5 && (a.h - r.h).abs() < 0.5;
        !slot.replace(r).is_some_and(same)
    }

    pub fn panel(p: Panel) -> impl Fn(&mut Measured, Rect) -> bool {
        move |m, r| resized(m.panels.insert(p, (r.w, r.h)), r)
    }
    pub fn hud(m: &mut Measured, r: Rect) -> bool {
        resized(m.hud.replace((r.w, r.h)), r)
    }
    pub fn me_button(m: &mut Measured, r: Rect) -> bool {
        rect(&mut m.me_button, r)
    }
    pub fn bar(m: &mut Measured, r: Rect) -> bool {
        rect(&mut m.bar, r)
    }
}
