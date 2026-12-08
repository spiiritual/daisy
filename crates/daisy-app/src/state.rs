//! The overlay's UI state and layout math, independent of GPUI: free-floating panels (dragged by their header,
//! clamped below the top bar, click-to-front, positions remembered across close/reopen), the pinned-challenges HUD,
//! and a toast stack in a configurable corner that dodges the HUD / top bar.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use daisy_ipc::{FriendPicker, PickerPurpose, UiCommand};

use crate::data::{ChatEntry, ChatThread, Friend, OverlayData, Presence, RewardState, Sender, ThreadKind};
use crate::hotkey::HotkeySpec;

/// Top of the panel area (the bar sits at y=30..80).
pub const TOP: f32 = 96.0;
/// Gap between auto-placed panels.
pub const GAP: f32 = 20.0;
/// Minimum distance from the viewport edges.
pub const EDGE: f32 = 8.0;
/// Pinned challenges HUD width.
pub const HUD_W: f32 = 270.0;
/// The most challenges that can be pinned to the HUD.
pub const MAX_PINS: usize = 3;
/// The most friends the preview's UNO picker can invite at once (live: the game's request says).
pub const MAX_PICKS: usize = 3;
/// UNO's Ubisoft product id (its picker gets the UNO badge).
pub const UNO_PRODUCT_ID: u32 = 3352;
/// The most toasts on screen at once (oldest dropped first).
pub const MAX_TOASTS: usize = 4;
/// Toast stack geometry.
pub const TOAST_W: f32 = 340.0;
pub const TOAST_MARGIN: f32 = 28.0;
pub const TOAST_GAP: f32 = 12.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Panel {
    /// The game-triggered "Invite to UNO" friend picker.
    Picker,
    Friends,
    Chat,
    Challenges,
    Rewards,
    Achievements,
    Settings,
}

impl Panel {
    /// The top bar tabs, left to right.
    pub const TABS: [Panel; 6] =
        [Panel::Friends, Panel::Chat, Panel::Challenges, Panel::Rewards, Panel::Achievements, Panel::Settings];

    pub fn label(self) -> &'static str {
        match self {
            Panel::Picker => "Invite to UNO",
            Panel::Friends => "Friends",
            Panel::Chat => "Chat",
            Panel::Challenges => "Challenges",
            Panel::Rewards => "Rewards",
            Panel::Achievements => "Achievements",
            Panel::Settings => "Settings",
        }
    }

    pub fn width(self) -> f32 {
        if self == Panel::Chat { 680.0 } else { 384.0 }
    }

    /// `max-height: min(640px, 100vh - 140px)` (Friends and Chat: 560px).
    pub fn max_height(self, vh: f32) -> f32 {
        let cap: f32 = if matches!(self, Panel::Friends | Panel::Chat) { 560.0 } else { 640.0 };
        cap.min(vh - 140.0).max(160.0)
    }

    /// A conservative height used until the panel has been laid out once.
    pub fn estimated_height(self, vh: f32) -> f32 {
        let natural: f32 = match self {
            Panel::Picker | Panel::Friends | Panel::Chat | Panel::Achievements => 560.0,
            Panel::Challenges => 540.0,
            Panel::Rewards => 600.0,
            Panel::Settings => 420.0,
        };
        natural.min(self.max_height(vh))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec2 {
    pub x: f32,
    pub y: f32,
}

impl Vec2 {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
}

/// Keep a `size` box at `pos` inside the viewport: `EDGE` from the sides and bottom, at or below `min_top`.
pub fn clamp(pos: Vec2, size: (f32, f32), vp: (f32, f32), min_top: f32) -> Vec2 {
    let (w, h) = size;
    let (vw, vh) = vp;
    let x = pos.x.max(EDGE).min((vw - w - EDGE).max(EDGE));
    let y = pos.y.max(min_top).min((vh - h - EDGE).max(min_top));
    Vec2::new(x.round(), y.round())
}

/// The area two rects share.
fn overlap(a: Rect, b: Rect) -> f32 {
    let w = (a.right().min(b.right()) - a.x.max(b.x)).max(0.0);
    let h = (a.bottom().min(b.bottom()) - a.y.max(b.y)).max(0.0);
    w * h
}

/// Sorted, de-duplicated positions from `lo` to `hi` (at least `lo`): every 8px, both ends, and the `extra` in range.
fn candidates(lo: f32, hi: f32, extra: impl Iterator<Item = f32>) -> Vec<f32> {
    let hi = hi.max(lo);
    let grid = (0..).map(|i| lo + 8.0 * i as f32).take_while(|v| *v <= hi);
    let mut v: Vec<f32> = grid.chain([hi]).chain(extra.filter(|e| (lo..=hi).contains(e))).collect();
    v.sort_by(f32::total_cmp);
    v.dedup();
    v
}

/// Open panels, their z-order and their remembered positions.
#[derive(Clone, Debug, Default)]
pub struct Layout {
    /// Open panels in the order they were opened (drives the active tabs).
    pub open: Vec<Panel>,
    /// Open panels back-to-front.
    pub z: Vec<Panel>,
    /// Remembered top-left corners (kept when a panel closes, so it reopens where it was dragged to).
    pub pos: HashMap<Panel, Vec2>,
    /// Laid-out sizes, reported by the view after each paint.
    pub measured: HashMap<Panel, (f32, f32)>,
    /// What was open before the UNO picker took over.
    pub before_picker: Option<Vec<Panel>>,
}

impl Layout {
    pub fn is_open(&self, p: Panel) -> bool {
        self.open.contains(&p)
    }

    pub fn front(&self) -> Option<Panel> {
        self.z.last().copied()
    }

    pub fn size_of(&self, p: Panel, vp: (f32, f32)) -> (f32, f32) {
        self.measured.get(&p).copied().unwrap_or((p.width(), p.estimated_height(vp.1)))
    }

    /// Record a laid-out size; returns whether it changed.
    pub fn set_measured(&mut self, p: Panel, size: (f32, f32)) -> bool {
        let rounded = (size.0.round(), size.1.round());
        self.measured.insert(p, rounded) != Some(rounded)
    }

    /// The remembered position of `p`, picking a free spot first if it has none.
    fn ensure_pos(&mut self, p: Panel, vp: (f32, f32)) -> Vec2 {
        if let Some(pos) = self.pos.get(&p) {
            return *pos;
        }
        let spot = self.find_spot(p, vp);
        self.pos.insert(p, spot);
        spot
    }

    /// The clamped on-screen position of an open panel.
    pub fn position(&mut self, p: Panel, vp: (f32, f32)) -> Vec2 {
        let pos = self.ensure_pos(p, vp);
        clamp(pos, self.size_of(p, vp), vp, TOP)
    }

    /// Where an open panel is on screen (its remembered position, clamped into the viewport).
    fn rect_of(&self, p: Panel, vp: (f32, f32)) -> Option<Rect> {
        let size = self.size_of(p, vp);
        let pos = clamp(*self.pos.get(&p)?, size, vp, TOP);
        Some(Rect::new(pos.x, pos.y, size.0, size.1))
    }

    /// Where a newly opened panel goes: centred if alone; else beside the others on the top row; else the first
    /// free spot anywhere (row by row); and when nothing is free, the spot that covers the open panels the least,
    /// so it never lands directly on top of one.
    fn find_spot(&self, p: Panel, vp: (f32, f32)) -> Vec2 {
        let (vw, vh) = vp;
        let (w, h) = self.size_of(p, vp);
        let others: Vec<Rect> = self.open.iter().filter(|o| **o != p).filter_map(|o| self.rect_of(*o, vp)).collect();
        let top = TOP + 12.0;
        if others.is_empty() {
            return clamp(Vec2::new((vw - w) / 2.0, top), (w, h), vp, TOP);
        }
        let fits = |x: f32| x >= EDGE && x + w <= vw - EDGE;
        let clear = |x: f32, y: f32| {
            !others.iter().any(|o| x < o.right() + GAP && x + w + GAP > o.x && y < o.bottom() + GAP && y + h + GAP > o.y)
        };
        let right = others.iter().map(Rect::right).fold(f32::MIN, f32::max) + GAP;
        if fits(right) && clear(right, top) {
            return Vec2::new(right, top);
        }
        let left = others.iter().map(|o| o.x).fold(f32::MAX, f32::min) - GAP - w;
        if fits(left) && clear(left, top) {
            return Vec2::new(left, top);
        }
        // Candidates: an 8px grid plus the spots flush against each open panel and the viewport edges.
        let xs = candidates(EDGE, vw - w - EDGE, others.iter().flat_map(|o| [o.right() + GAP, o.x - GAP - w]));
        let ys = candidates(top, vh - h - EDGE, others.iter().flat_map(|o| [o.y, o.bottom() + GAP]));
        let spots = || ys.iter().flat_map(|y| xs.iter().map(move |x| (*x, *y)));
        let spot = spots().find(|(x, y)| clear(*x, *y)).unwrap_or_else(|| {
            let covered = |x: f32, y: f32| others.iter().map(|o| overlap(Rect::new(x, y, w, h), *o)).sum::<f32>();
            let mut best = (EDGE, top, f32::MAX);
            for (x, y) in spots() {
                let c = covered(x, y);
                if c < best.2 {
                    best = (x, y, c);
                }
            }
            (best.0, best.1)
        });
        clamp(Vec2::new(spot.0, spot.1), (w, h), vp, TOP)
    }

    pub fn raise(&mut self, p: Panel) {
        if self.is_open(p) {
            self.z.retain(|q| *q != p);
            self.z.push(p);
        }
    }

    pub fn open_panel(&mut self, p: Panel, vp: (f32, f32)) {
        if !self.is_open(p) {
            self.ensure_pos(p, vp);
            self.open.push(p);
        }
        self.raise(p);
    }

    pub fn close_panel(&mut self, p: Panel) {
        self.open.retain(|q| *q != p);
        self.z.retain(|q| *q != p);
    }

    /// Tab click: open (to the front) or close. Returns whether it is now open.
    pub fn toggle(&mut self, p: Panel, vp: (f32, f32)) -> bool {
        let open = !self.is_open(p);
        if open { self.open_panel(p, vp) } else { self.close_panel(p) }
        open
    }

    /// Replace the whole set of open panels (keeps remembered positions).
    pub fn set_open(&mut self, panels: &[Panel], vp: (f32, f32)) {
        self.open.clear();
        self.z.clear();
        for p in panels {
            self.open_panel(*p, vp);
        }
    }

    /// "Reset panel layout": forget dragged positions and lay the open panels out in a centred row (or, when they
    /// do not fit side by side, on the first free spots).
    pub fn reset(&mut self, vp: (f32, f32)) {
        self.pos.clear();
        let vis: Vec<Panel> = std::iter::once(Panel::Picker).chain(Panel::TABS).filter(|p| self.is_open(*p)).collect();
        let total: f32 = vis.iter().map(|p| self.size_of(*p, vp).0).sum::<f32>() + GAP * vis.len().saturating_sub(1) as f32;
        if total <= vp.0 - 32.0 {
            let mut x = (vp.0 - total) / 2.0;
            for p in &vis {
                self.pos.insert(*p, Vec2::new(x.round(), TOP + 12.0));
                x += self.size_of(*p, vp).0 + GAP;
            }
        } else {
            // Place one by one so each sees the ones before it.
            let open = std::mem::take(&mut self.open);
            for p in &vis {
                self.ensure_pos(*p, vp);
                self.open.push(*p);
            }
            self.open = open;
        }
    }
}

/// Toast stack corner (Settings → Notification corner).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Corner {
    TopLeft,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    pub const ALL: [Corner; 4] = [Corner::TopLeft, Corner::TopRight, Corner::BottomLeft, Corner::BottomRight];
    pub fn label(self) -> &'static str {
        match self {
            Corner::TopLeft => "Top left",
            Corner::TopRight => "Top right",
            Corner::BottomLeft => "Bottom left",
            Corner::BottomRight => "Bottom right",
        }
    }
    pub fn is_top(self) -> bool {
        matches!(self, Corner::TopLeft | Corner::TopRight)
    }
    pub fn is_left(self) -> bool {
        matches!(self, Corner::TopLeft | Corner::BottomLeft)
    }
}

/// Where the toast stack sits: `inset` from the corner's side edge and `offset` from its top/bottom edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StackPlacement {
    pub corner: Corner,
    pub inset: f32,
    pub offset: f32,
}

/// Place the toast stack in `corner`, pushed clear of any `obstacles` (HUD, top bar, popover) that
/// overlap its column on the same half of the screen.
pub fn place_toasts(corner: Corner, vp: (f32, f32), obstacles: &[Rect]) -> StackPlacement {
    let (vw, vh) = vp;
    let x0 = if corner.is_left() { TOAST_MARGIN } else { vw - TOAST_MARGIN - TOAST_W };
    let x1 = x0 + TOAST_W;
    let in_column = obstacles.iter().filter(|r| r.w > 0.0 && r.right() > x0 && r.x < x1);
    let offset = if corner.is_top() {
        in_column.filter(|r| r.y < vh / 2.0).map(|r| r.bottom() + TOAST_GAP).fold(TOAST_MARGIN, f32::max)
    } else {
        in_column.filter(|r| r.bottom() > vh / 2.0).map(|r| vh - r.y + TOAST_GAP).fold(TOAST_MARGIN, f32::max)
    };
    StackPlacement { corner, inset: TOAST_MARGIN, offset }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Invite,
    Achievement,
    FriendOnline,
    Chat,
    Info,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub title: String,
    pub sub: String,
    /// Friend id for the avatar (invite / chat / online).
    pub friend: Option<String>,
    /// The compact pill style ("Vireo is online").
    pub mini: bool,
    pub life: Duration,
    pub born: Instant,
    /// What clicking it opens.
    pub opens: Option<Panel>,
    /// The chat thread clicking it selects (a new message).
    pub thread: Option<String>,
}

impl Toast {
    pub fn new(kind: ToastKind, title: impl Into<String>, sub: impl Into<String>) -> Self {
        let (life, mini, opens) = match kind {
            ToastKind::Invite => (Duration::from_secs(6), false, Some(Panel::Friends)),
            ToastKind::Achievement => (Duration::from_secs(6), false, Some(Panel::Achievements)),
            ToastKind::FriendOnline => (Duration::from_secs(4), true, Some(Panel::Friends)),
            ToastKind::Chat => (Duration::from_millis(4500), false, Some(Panel::Chat)),
            ToastKind::Info => (Duration::from_millis(3500), false, None),
        };
        Toast { id: 0, kind, title: title.into(), sub: sub.into(), friend: None, mini, life, born: Instant::now(), opens, thread: None }
    }
    pub fn with_friend(mut self, id: impl Into<String>) -> Self {
        self.friend = Some(id.into());
        self
    }
    pub fn with_thread(mut self, id: impl Into<String>) -> Self {
        self.thread = Some(id.into());
        self
    }
    pub fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.born) >= self.life
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinResult {
    Pinned,
    Unpinned,
    Full,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddFriendError {
    Empty,
    AlreadyFriends(String),
}

/// A live friends / invite action sent to the daemon and not answered yet (`DaemonEvent::ActionResult`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingAction {
    Accept(String),
    Decline(String),
    Invite(String),
    AddFriend(String),
    RespondInvite { invite_id: u32, accept: bool },
    Picker { picker_id: u32, picked: usize },
    /// Chat message `text` to thread `thread` (a channel id, or a draft's [`crate::live::draft_id`]).
    SendChat { thread: String, text: String },
    Redeem { reward: String },
}

/// What the view does once an action is answered.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionOutcome {
    /// What was asked (`None`: not one of ours, e.g. from before a reconnect).
    pub action: Option<PendingAction>,
    pub ok: bool,
    pub toast: Toast,
}

/// Settings panel state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub toasts: bool,
    pub corner: Corner,
    pub hotkey: HotkeySpec,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { toasts: true, corner: Corner::TopRight, hotkey: HotkeySpec::shift_f2() }
    }
}

/// Everything the overlay view renders besides the live session.
#[derive(Clone, Debug)]
pub struct UiState {
    pub data: OverlayData,
    /// The `--preview` demo: friends actions (accept, decline, invite, add) change the placeholder data locally.
    /// Live, they become [`UiCommand`]s for the daemon and the data changes when Ubisoft says so.
    pub demo: bool,
    pub layout: Layout,
    pub settings: Settings,
    pub presence: Presence,
    /// Presence popover open.
    pub popover: bool,
    /// Settings → Overlay hotkey is waiting for a key.
    pub capturing_hotkey: bool,
    /// Why the last key pressed while capturing was refused (e.g. "needs Ctrl, Alt or Win").
    pub hotkey_hint: Option<String>,
    /// The hotkey the user chose, when it isn't the one in use (`settings.hotkey`) because it couldn't be registered
    /// this run (another app held it): it is still what gets saved. See [`UiState::set_active_hotkey`].
    pub preferred_hotkey: Option<HotkeySpec>,
    // Friends
    pub add_open: bool,
    pub requests_open: bool,
    pub invited: HashSet<String>,
    // Chat
    pub active_thread: String,
    // Challenges / rewards
    pub challenge_tab: crate::data::ChallengeTab,
    pub pins: Vec<String>,
    /// The reward whose Redeem was clicked once and now asks "Confirm — Spend N Units?".
    pub confirm_redeem: Option<String>,
    // Friend picker (the game's): `picker` is the daemon's request (live only).
    pub picks: Vec<String>,
    pub picker: Option<FriendPicker>,
    // Live actions waiting for the daemon's answer, by action id.
    pub pending: HashMap<u64, PendingAction>,
    next_action: u64,
    // HUD
    pub hud_pos: Option<Vec2>,
    pub hud_size: (f32, f32),
    // Toasts
    pub toasts: Vec<Toast>,
    next_toast: u64,
}

impl UiState {
    pub fn new(data: OverlayData) -> Self {
        let active_thread = data.threads.first().map(|t| t.id.clone()).unwrap_or_default();
        UiState {
            data,
            demo: false,
            layout: Layout::default(),
            settings: Settings::default(),
            presence: Presence::Online,
            popover: false,
            capturing_hotkey: false,
            hotkey_hint: None,
            preferred_hotkey: None,
            add_open: false,
            requests_open: true,
            invited: HashSet::new(),
            active_thread,
            challenge_tab: crate::data::ChallengeTab::Weekly,
            pins: Vec::new(),
            confirm_redeem: None,
            picks: Vec::new(),
            picker: None,
            pending: HashMap::new(),
            next_action: 1,
            hud_pos: None,
            hud_size: (HUD_W, 96.0),
            toasts: Vec::new(),
            next_toast: 1,
        }
    }

    /// The `--preview` demo: placeholder data with the prototype's first weekly challenge pinned to the HUD. The live
    /// app uses `UiState::new(OverlayData::default())` (no data, no pins, so no HUD until the user pins something).
    pub fn preview() -> Self {
        let mut s = UiState::new(OverlayData::placeholder());
        s.pins = vec!["w1".into()];
        s.demo = true;
        s
    }

    /// `active` is the hotkey actually registered at startup. If it isn't the chosen one (`settings.hotkey`, e.g. from
    /// the saved settings), that choice is kept in `preferred_hotkey` so a temporary clash doesn't overwrite it on disk.
    pub fn set_active_hotkey(&mut self, active: HotkeySpec) {
        if active != self.settings.hotkey {
            let chosen = std::mem::replace(&mut self.settings.hotkey, active);
            self.preferred_hotkey.get_or_insert(chosen);
        }
    }

    /// The user picked `spec` in Settings and it registered: it is now both the active and the chosen hotkey.
    pub fn hotkey_changed(&mut self, spec: HotkeySpec) {
        self.settings.hotkey = spec;
        self.preferred_hotkey = None;
    }

    /// The hotkey to save: the one the user chose, even if another is in use for now.
    pub fn chosen_hotkey(&self) -> &HotkeySpec {
        self.preferred_hotkey.as_ref().unwrap_or(&self.settings.hotkey)
    }

    /// The panels the overlay starts with (as in the prototype): Friends and Challenges side by side.
    pub fn with_default_panels(mut self, vp: (f32, f32)) -> Self {
        self.layout.set_open(&[Panel::Friends, Panel::Challenges], vp);
        self.layout.reset(vp);
        self
    }

    // ----- panels -----

    pub fn toggle_panel(&mut self, p: Panel, vp: (f32, f32)) {
        if self.layout.toggle(p, vp) && p == Panel::Chat {
            let id = self.active_thread.clone();
            self.mark_read(&id);
        }
    }

    pub fn ensure_panel(&mut self, p: Panel, vp: (f32, f32)) {
        self.layout.open_panel(p, vp);
    }

    /// The game asked for the UNO friend picker: it takes over the panel area until sent or cancelled.
    pub fn open_picker(&mut self, vp: (f32, f32)) {
        if !self.layout.is_open(Panel::Picker) {
            self.layout.before_picker = Some(self.layout.open.clone());
        }
        self.picks.clear();
        self.layout.set_open(&[Panel::Picker], vp);
    }

    /// The game's live picker request: like [`UiState::open_picker`], remembering what the game allows.
    pub fn open_live_picker(&mut self, picker: FriendPicker, vp: (f32, f32)) {
        self.open_picker(vp);
        self.picker = Some(picker);
    }

    /// Close the picker and restore the panels that were open before. Returns the picked friends' names.
    pub fn close_picker(&mut self, vp: (f32, f32)) -> Vec<String> {
        let names = self.picks.iter().filter_map(|id| self.data.friend(id)).map(|f| f.name.clone()).collect();
        let before = self.layout.before_picker.take().unwrap_or_else(|| vec![Panel::Friends]);
        self.layout.set_open(&before, vp);
        self.picks.clear();
        self.picker = None;
        names
    }

    /// How many friends the picker takes: the game's limit, or the preview's [`MAX_PICKS`].
    pub fn max_picks(&self) -> usize {
        self.picker.as_ref().map_or(MAX_PICKS, |p| p.max_picks.max(1) as usize)
    }

    /// Whether the picker is inviting (vs. the game asking which friend).
    pub fn picker_invites(&self) -> bool {
        self.picker.as_ref().is_none_or(|p| p.purpose == PickerPurpose::Invite)
    }

    /// The picker's title.
    pub fn picker_title(&self) -> String {
        match &self.picker {
            None => Panel::Picker.label().into(),
            Some(p) if p.purpose == PickerPurpose::Invite => match self.data.game_title.as_deref() {
                Some(g) => format!("Invite to {g}"),
                None if p.product_id == UNO_PRODUCT_ID => "Invite to UNO".into(),
                None => "Invite to game".into(),
            },
            Some(p) if p.max_picks > 1 => "Choose friends".into(),
            Some(_) => "Choose a friend".into(),
        }
    }

    /// Whether `f` can be picked: a friend the game allows, and (for invites) one who can receive them.
    pub fn can_pick(&self, f: &Friend) -> bool {
        let allowed = self.picker.as_ref().is_none_or(|p| p.allowed.is_empty() || p.allowed.contains(&f.id));
        allowed && (!self.picker_invites() || f.presence != Presence::Offline)
    }

    pub fn toggle_pick(&mut self, id: &str) {
        let pickable = self.data.friend(id).is_some_and(|f| self.can_pick(f));
        let max = self.max_picks();
        if let Some(i) = self.picks.iter().position(|p| p == id) {
            self.picks.remove(i);
        } else if pickable && max == 1 {
            // A single choice works like a radio button.
            self.picks = vec![id.into()];
        } else if pickable && self.picks.len() < max {
            self.picks.push(id.into());
        }
    }

    /// The live picker's Send (`send`) or Cancel: the command for the daemon (an empty selection cancels). The picker
    /// stays up until the daemon closes it (`FriendPickerClosed`), except a cancel, which closes it at once.
    /// `None` in the preview or with no live picker.
    pub fn submit_picker(&mut self, send: bool, vp: (f32, f32)) -> Option<UiCommand> {
        let picker_id = self.picker.as_ref()?.picker_id;
        let selected = if send { self.picks.clone() } else { Vec::new() };
        if send && self.pending.values().any(|p| matches!(p, PendingAction::Picker { picker_id: id, .. } if *id == picker_id)) {
            return None;
        }
        let action_id = self.begin(PendingAction::Picker { picker_id, picked: selected.len() });
        if !send {
            self.close_picker(vp);
        }
        Some(UiCommand::SubmitFriendPicker { action_id, picker_id, selected })
    }

    /// Whether the live picker's Send is waiting for the daemon.
    pub fn picker_sending(&self) -> bool {
        let Some(id) = self.picker.as_ref().map(|p| p.picker_id) else { return false };
        self.pending.values().any(|p| matches!(p, PendingAction::Picker { picker_id, picked } if *picker_id == id && *picked > 0))
    }

    // ----- live actions -----

    fn begin(&mut self, action: PendingAction) -> u64 {
        let id = self.next_action;
        self.next_action += 1;
        self.pending.insert(id, action);
        id
    }

    /// [`UiState::begin`] unless `busy` (the same action is already on its way).
    fn begin_unless(&mut self, busy: bool, action: PendingAction) -> Option<u64> {
        (!busy).then(|| self.begin(action))
    }

    fn is_pending(&self, f: impl Fn(&PendingAction) -> bool) -> bool {
        self.pending.values().any(f)
    }

    /// Remember a sent friend request (newest first, at most 3).
    fn remember_sent(&mut self, name: &str) {
        self.data.sent_requests.insert(0, name.to_string());
        self.data.sent_requests.truncate(3);
    }

    /// Whether friend request `id` is being accepted or declined.
    pub fn request_pending(&self, id: &str) -> bool {
        self.is_pending(|p| matches!(p, PendingAction::Accept(r) | PendingAction::Decline(r) if r == id))
    }

    /// Whether a game invite to friend `id` is on its way.
    pub fn invite_pending(&self, id: &str) -> bool {
        self.is_pending(|p| matches!(p, PendingAction::Invite(r) if r == id))
    }

    /// The daemon answered action `action_id`: update what it changed and say how it went.
    pub fn action_result(&mut self, action_id: u64, ok: bool, message: &str) -> ActionOutcome {
        let action = self.pending.remove(&action_id);
        let sub = match &action {
            Some(PendingAction::Invite(_) | PendingAction::RespondInvite { .. } | PendingAction::Picker { .. }) => "Game invites",
            Some(PendingAction::SendChat { .. }) => "Chat",
            Some(PendingAction::Redeem { .. }) => "Ubisoft Connect rewards",
            _ => "Ubisoft friends",
        };
        match (&action, ok) {
            (Some(PendingAction::Invite(id)), true) => {
                self.invited.insert(id.clone());
            }
            (Some(PendingAction::AddFriend(name)), true) => self.remember_sent(name),
            // Joined, or declined (a decline closes the invite even if Ubisoft didn't hear it): the card goes.
            (Some(PendingAction::RespondInvite { invite_id, accept }), ok)
                if self.data.invite.as_ref().is_some_and(|i| i.invite_id == Some(*invite_id)) =>
            {
                if ok || !accept {
                    self.data.invite = None;
                } else if let Some(inv) = self.data.invite.as_mut() {
                    // A refused accept leaves the invite open on the daemon (e.g. the game isn't running yet): keep
                    // the card so it can be tried again or declined. (If it really is gone, `GameInviteClosed` says so.)
                    inv.joining = false;
                }
            }
            _ => {}
        }
        let message = if message.trim().is_empty() { if ok { "Done" } else { "That didn't work" } } else { message };
        ActionOutcome { action, ok, toast: Toast::new(ToastKind::Info, message, sub) }
    }

    /// The daemon went away: nothing pending will be answered. A toast saying so, if anything was pending.
    pub fn fail_pending(&mut self) -> Option<Toast> {
        let n = self.pending.len();
        if n == 0 {
            return None;
        }
        self.pending.clear();
        if let Some(inv) = self.data.invite.as_mut() {
            inv.joining = false;
        }
        let what = if n == 1 { "1 action".to_string() } else { format!("{n} actions") };
        Some(Toast::new(ToastKind::Info, "Lost the connection to Daisy", format!("{what} may not have gone through")))
    }

    /// Answer the invite on show: the command for a live invite (`None` for the preview's, or one already answered).
    pub fn respond_invite(&mut self, accept: bool) -> Option<UiCommand> {
        let inv = self.data.invite.as_mut()?;
        let invite_id = inv.invite_id?;
        if inv.joining {
            return None;
        }
        if accept {
            inv.joining = true;
        }
        let action_id = self.begin(PendingAction::RespondInvite { invite_id, accept });
        Some(UiCommand::RespondGameInvite { action_id, invite_id, accept })
    }

    // ----- friends -----

    /// "Add friend": `Ok(None)` when done locally (the preview), `Ok(Some(cmd))` to send live.
    pub fn add_friend(&mut self, name: &str) -> Result<Option<UiCommand>, AddFriendError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(AddFriendError::Empty);
        }
        if let Some(f) = self.data.friends.iter().find(|f| f.name.eq_ignore_ascii_case(name)) {
            return Err(AddFriendError::AlreadyFriends(f.name.clone()));
        }
        self.add_open = false;
        if !self.demo {
            let action_id = self.begin(PendingAction::AddFriend(name.to_string()));
            return Ok(Some(UiCommand::AddFriend { action_id, name: name.to_string() }));
        }
        self.remember_sent(name);
        Ok(None)
    }

    /// Accept friend request `id`: the command to send live (`None`: done locally, or already on its way).
    pub fn accept_request(&mut self, id: &str) -> Option<UiCommand> {
        if !self.demo {
            let action_id = self.begin_unless(self.request_pending(id), PendingAction::Accept(id.to_string()))?;
            return Some(UiCommand::AcceptFriendRequest { action_id, profile_id: id.to_string() });
        }
        if let Some(i) = self.data.requests.iter().position(|r| r.id == id) {
            let r = self.data.requests.remove(i);
            let at = self.data.friends.iter().filter(|f| f.presence == Presence::Online).count();
            let status = "Online · new friend".into();
            let f = Friend { id: r.id, name: r.name, tint: r.tint, presence: Presence::Online, status, game: None };
            self.data.friends.insert(at.min(self.data.friends.len()), f);
        }
        None
    }

    /// Decline friend request `id` (see [`UiState::accept_request`]).
    pub fn decline_request(&mut self, id: &str) -> Option<UiCommand> {
        if !self.demo {
            let action_id = self.begin_unless(self.request_pending(id), PendingAction::Decline(id.to_string()))?;
            return Some(UiCommand::DeclineFriendRequest { action_id, profile_id: id.to_string() });
        }
        self.data.requests.retain(|r| r.id != id);
        None
    }

    /// Invite friend `id` to the game (see [`UiState::accept_request`]).
    pub fn invite_friend(&mut self, id: &str) -> Option<UiCommand> {
        if !self.demo {
            let busy = self.invited.contains(id) || self.invite_pending(id);
            let action_id = self.begin_unless(busy, PendingAction::Invite(id.to_string()))?;
            return Some(UiCommand::SendGameInvite { action_id, profile_id: id.to_string() });
        }
        self.invited.insert(id.to_string());
        None
    }

    /// Friends grouped for the list (Online, In game, Away, Offline; empty groups are not drawn), filtered by `query`
    /// (case-insensitive substring). Order within a group is the data's.
    pub fn friend_groups(&self, query: &str) -> [(&'static str, Vec<&Friend>); 4] {
        let q = query.trim().to_lowercase();
        let matches = |f: &&Friend| q.is_empty() || f.name.to_lowercase().contains(&q);
        let by = |pred: fn(&Friend) -> bool| self.data.friends.iter().filter(|f| pred(f)).filter(matches).collect();
        [
            ("Online", by(|f| matches!(f.presence, Presence::Online | Presence::DoNotDisturb) && f.game.is_none())),
            ("In game", by(|f| matches!(f.presence, Presence::Online | Presence::DoNotDisturb) && f.game.is_some())),
            ("Away", by(|f| f.presence == Presence::Away)),
            ("Offline", by(|f| matches!(f.presence, Presence::Offline | Presence::Invisible))),
        ]
    }

    // ----- chat -----

    /// The preview marks a thread read when it is looked at. Live, only Ubisoft's read marker does (the view acks the
    /// channel, and the daemon's unread count follows).
    pub fn mark_read(&mut self, thread: &str) {
        if !self.demo {
            return;
        }
        if let Some(t) = self.data.threads.iter_mut().find(|t| t.id == thread) {
            t.unread = 0;
        }
    }

    pub fn select_thread(&mut self, id: &str) {
        self.active_thread = id.to_string();
        self.mark_read(id);
    }

    /// The composer's placeholder for the active thread: "Message <partner>" for a DM (their friends-list name),
    /// "Message <group>" otherwise, plain "Message" with no thread.
    pub fn composer_placeholder(&self) -> String {
        let Some(t) = self.data.thread(&self.active_thread) else { return "Message".into() };
        let name = match &t.kind {
            ThreadKind::Direct(fid) => self.data.friend(fid).map_or(t.name.as_str(), |f| f.name.as_str()),
            ThreadKind::Group(_) => t.name.as_str(),
        };
        if name.trim().is_empty() { "Message".into() } else { format!("Message {name}") }
    }

    /// Message button on a friend: open the direct thread with them (live, a draft until the first message makes it a
    /// channel) and the Chat panel.
    pub fn open_thread_for(&mut self, friend_id: &str, vp: (f32, f32)) {
        let kind = ThreadKind::Direct(friend_id.into());
        let id = match self.data.threads.iter().find(|t| t.kind == kind) {
            Some(t) => t.id.clone(),
            None => {
                let Some(f) = self.data.friend(friend_id) else { return };
                let id = if self.demo { friend_id.to_string() } else { crate::live::draft_id(friend_id) };
                let t = ChatThread { id: id.clone(), name: f.name.clone(), kind, unread: 0, entries: vec![] };
                self.data.threads.insert(0, t);
                id
            }
        };
        self.select_thread(&id);
        self.ensure_panel(Panel::Chat, vp);
    }

    /// Live: send `text` to the active thread. The command for the daemon, unless the text is blank, there is no
    /// thread, or a message to it is still on its way. Nothing is added locally: the message shows when Ubisoft has it
    /// (`ChatMessageReceived`).
    pub fn send_chat(&mut self, text: &str) -> Option<UiCommand> {
        let text = text.trim();
        let t = self.data.thread(&self.active_thread)?;
        if self.demo || text.is_empty() || self.chat_sending(&t.id) {
            return None;
        }
        let (channel_id, recipient_profile_id) = match (&t.kind, t.id.starts_with("new:")) {
            (ThreadKind::Direct(friend), true) => (None, Some(friend.clone())),
            _ => (Some(t.id.clone()), None),
        };
        let action_id = self.begin(PendingAction::SendChat { thread: t.id.clone(), text: text.to_string() });
        Some(UiCommand::SendChatMessage { action_id, channel_id, recipient_profile_id, text: text.to_string() })
    }

    /// Whether a message to `thread` is on its way.
    pub fn chat_sending(&self, thread: &str) -> bool {
        self.is_pending(|p| matches!(p, PendingAction::SendChat { thread: t, .. } if t == thread))
    }

    /// The preview: append our message to the active thread and move that thread to the top. False for blank text, and
    /// always live (see [`UiState::send_chat`]).
    pub fn send_message(&mut self, text: &str, time: &str) -> bool {
        let text = text.trim();
        if text.is_empty() || !self.demo {
            return false;
        }
        let Some(i) = self.data.threads.iter().position(|t| t.id == self.active_thread) else { return false };
        let mut t = self.data.threads.remove(i);
        t.entries.push(ChatEntry::Message { from: Sender::Me, time: time.into(), text: text.into() });
        self.data.threads.insert(0, t);
        true
    }

    // ----- challenges / rewards -----

    pub fn toggle_pin(&mut self, id: &str) -> PinResult {
        if let Some(i) = self.pins.iter().position(|p| p == id) {
            self.pins.remove(i);
            PinResult::Unpinned
        } else if self.pins.len() >= MAX_PINS {
            PinResult::Full
        } else {
            self.pins.push(id.into());
            PinResult::Pinned
        }
    }

    /// The Challenges tabs to offer: all of them in the preview; live, those Ubisoft has challenges for.
    pub fn challenge_tabs(&self) -> Vec<crate::data::ChallengeTab> {
        let ch = &self.data.challenges;
        crate::data::ChallengeTab::ALL.into_iter().filter(|t| self.demo || !ch.tab(*t).is_empty()).collect()
    }

    /// The tab on show: the chosen one if offered, else the first that is.
    pub fn shown_challenge_tab(&self) -> crate::data::ChallengeTab {
        let tabs = self.challenge_tabs();
        if tabs.contains(&self.challenge_tab) { self.challenge_tab } else { tabs.first().copied().unwrap_or(self.challenge_tab) }
    }

    pub fn pinned(&self) -> Vec<&crate::data::Challenge> {
        self.data.challenges.all().filter(|c| self.pins.contains(&c.id)).collect()
    }

    /// A ready reward we can afford, and not already being redeemed.
    fn redeemable(&self, id: &str) -> Option<&crate::data::Reward> {
        let r = self.data.rewards.iter().find(|r| r.id == id)?;
        (r.state == RewardState::Ready && r.cost <= self.data.units && !self.redeem_pending(id)).then_some(r)
    }

    /// Whether redeeming reward `id` is on its way.
    pub fn redeem_pending(&self, id: &str) -> bool {
        self.is_pending(|p| matches!(p, PendingAction::Redeem { reward } if reward == id))
    }

    /// First click on Redeem for a reward that costs Units: ask to confirm (nothing is spent yet). Returns whether it
    /// now asks.
    pub fn ask_redeem(&mut self, id: &str) -> bool {
        let asks = self.redeemable(id).is_some_and(|r| r.cost > 0);
        if asks {
            self.confirm_redeem = Some(id.to_string());
        }
        asks
    }

    pub fn cancel_redeem(&mut self) {
        self.confirm_redeem = None;
    }

    /// Redeem reward `id`: a free one at once, one that costs Units only as the confirming second click (see
    /// [`UiState::ask_redeem`]). Live, the command for the daemon (the reward shows as redeemed when Ubisoft says
    /// so); the preview claims it locally. `None` if it can't be redeemed (now).
    pub fn redeem(&mut self, id: &str) -> Option<UiCommand> {
        let r = self.redeemable(id)?;
        if r.cost > 0 && self.confirm_redeem.as_deref() != Some(id) {
            return None;
        }
        let (cost, source) = (r.cost, r.source.clone());
        self.confirm_redeem = None;
        if self.demo {
            let r = self.data.rewards.iter_mut().find(|r| r.id == id)?;
            r.state = RewardState::Claimed;
            r.sub = "Claimed just now".into();
            self.data.units -= cost;
            return None;
        }
        let action_id = self.begin(PendingAction::Redeem { reward: id.to_string() });
        Some(UiCommand::RedeemReward { action_id, reward_id: id.to_string(), source })
    }

    // ----- HUD -----

    pub fn hud_visible(&self) -> bool {
        // Pins that match no known challenge draw nothing, so they don't count.
        !self.pinned().is_empty()
    }

    pub fn hud_position(&self, vp: (f32, f32)) -> Vec2 {
        let pos = self.hud_pos.unwrap_or(Vec2::new(vp.0 - HUD_W - 24.0, 24.0));
        clamp(pos, self.hud_size, vp, EDGE)
    }

    // ----- toasts -----

    /// Whether a non-forced toast would be shown right now.
    pub fn toasts_muted(&self) -> bool {
        !self.settings.toasts || self.presence == Presence::DoNotDisturb
    }

    /// Show a toast unless notifications are muted (`force` shows it anyway). Returns its id if shown.
    pub fn push_toast(&mut self, mut toast: Toast, force: bool) -> Option<u64> {
        if !force && self.toasts_muted() {
            return None;
        }
        toast.id = self.next_toast;
        self.next_toast += 1;
        self.toasts.push(toast);
        while self.toasts.len() > MAX_TOASTS {
            self.toasts.remove(0);
        }
        Some(self.next_toast - 1)
    }

    pub fn dismiss_toast(&mut self, id: u64) -> Option<Toast> {
        let i = self.toasts.iter().position(|t| t.id == id)?;
        Some(self.toasts.remove(i))
    }

    /// Drop expired toasts; returns whether any were removed.
    pub fn expire_toasts(&mut self, now: Instant) -> bool {
        let before = self.toasts.len();
        self.toasts.retain(|t| !t.expired(now));
        self.toasts.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::ChallengeTab;

    const VP: (f32, f32) = (1920.0, 1080.0);

    fn ui() -> UiState {
        UiState::preview()
    }

    #[test]
    fn live_state_starts_empty_with_no_hud() {
        let s = UiState::new(OverlayData::default()).with_default_panels(VP);
        assert!(s.pins.is_empty());
        assert!(!s.hud_visible());
        assert!(s.toasts.is_empty());
        assert!(s.data.friends.is_empty() && s.data.threads.is_empty());
    }

    #[test]
    fn every_tab_opens_live() {
        let mut s = UiState::new(OverlayData::default()).with_default_panels(VP);
        assert_eq!(s.layout.open, [Panel::Friends, Panel::Challenges]);
        assert_eq!(Panel::TABS.len(), 6);
        for p in Panel::TABS {
            s.layout.close_panel(p);
            s.toggle_panel(p, VP);
            assert!(s.layout.is_open(p), "{p:?} opens live");
            s.toggle_panel(p, VP);
            assert!(!s.layout.is_open(p), "{p:?} closes again");
            s.ensure_panel(p, VP);
            assert!(s.layout.is_open(p), "{p:?} can be shown (toast, game request)");
        }
        // The preview starts the same.
        assert_eq!(ui().with_default_panels(VP).layout.open, [Panel::Friends, Panel::Challenges]);
    }

    #[test]
    fn live_challenge_tabs_are_the_ones_with_challenges() {
        let mut s = UiState::new(OverlayData::default());
        assert!(s.challenge_tabs().is_empty());
        assert_eq!(s.shown_challenge_tab(), ChallengeTab::Weekly);
        let c = crate::data::Challenge {
            id: "c1".into(),
            title: "Win".into(),
            desc: String::new(),
            current: 0,
            target: 1,
            xp: 10,
            meta: None,
            completed: false,
        };
        s.data.challenges.core.push(c.clone());
        assert_eq!(s.challenge_tabs(), [ChallengeTab::Core]);
        assert_eq!(s.shown_challenge_tab(), ChallengeTab::Core, "Weekly has none: the first that has");
        s.data.challenges.limited.push(crate::data::Challenge { id: "l1".into(), ..c });
        assert_eq!(s.challenge_tabs(), [ChallengeTab::Limited, ChallengeTab::Core]);
        s.challenge_tab = ChallengeTab::Core;
        assert_eq!(s.shown_challenge_tab(), ChallengeTab::Core);
        // The preview offers all three.
        assert_eq!(ui().challenge_tabs(), ChallengeTab::ALL);
    }

    #[test]
    fn stale_pins_do_not_show_the_hud() {
        let mut s = UiState::new(OverlayData::default());
        s.pins = vec!["w1".into()];
        assert!(!s.hud_visible());
    }

    #[test]
    fn clamp_keeps_boxes_inside_and_below_the_bar() {
        assert_eq!(clamp(Vec2::new(-50.0, 0.0), (384.0, 500.0), VP, TOP), Vec2::new(EDGE, TOP));
        assert_eq!(clamp(Vec2::new(5000.0, 5000.0), (384.0, 500.0), VP, TOP), Vec2::new(1920.0 - 384.0 - 8.0, 1080.0 - 500.0 - 8.0));
        // Taller than the viewport: pinned to min_top rather than going above it.
        assert_eq!(clamp(Vec2::new(10.0, 10.0), (384.0, 2000.0), VP, TOP).y, TOP);
    }

    #[test]
    fn default_panels_sit_side_by_side_centred() {
        let mut s = ui().with_default_panels(VP);
        let f = s.layout.position(Panel::Friends, VP);
        let c = s.layout.position(Panel::Challenges, VP);
        assert_eq!(f.y, TOP + 12.0);
        assert_eq!(c.x - f.x, 384.0 + GAP);
        let total = 384.0 * 2.0 + GAP;
        assert_eq!(f.x, ((1920.0 - total) / 2.0_f32).round());
    }

    #[test]
    fn new_panels_go_beside_the_open_ones_and_positions_are_remembered() {
        let mut s = ui().with_default_panels(VP);
        s.toggle_panel(Panel::Rewards, VP);
        let r = s.layout.position(Panel::Rewards, VP);
        let c = s.layout.position(Panel::Challenges, VP);
        assert_eq!(r.x, c.x + 384.0 + GAP);
        assert_eq!(s.layout.front(), Some(Panel::Rewards));

        // Drag it somewhere, close and reopen: same spot.
        s.layout.pos.insert(Panel::Rewards, Vec2::new(40.0, 300.0));
        s.toggle_panel(Panel::Rewards, VP);
        assert!(!s.layout.is_open(Panel::Rewards));
        s.toggle_panel(Panel::Rewards, VP);
        assert_eq!(s.layout.position(Panel::Rewards, VP), Vec2::new(40.0, 300.0));
    }

    #[test]
    fn raise_moves_to_front_only_when_open() {
        let mut s = ui().with_default_panels(VP);
        s.layout.raise(Panel::Friends);
        assert_eq!(s.layout.front(), Some(Panel::Friends));
        s.layout.raise(Panel::Settings);
        assert_eq!(s.layout.front(), Some(Panel::Friends));
    }

    #[test]
    fn reset_forgets_drags() {
        let mut s = ui().with_default_panels(VP);
        let before = s.layout.position(Panel::Friends, VP);
        s.layout.pos.insert(Panel::Friends, Vec2::new(900.0, 400.0));
        s.layout.reset(VP);
        assert_eq!(s.layout.position(Panel::Friends, VP), before);
    }

    #[test]
    fn reset_falls_back_to_free_spots_when_too_wide() {
        let mut s = ui();
        let vp = (1280.0, 720.0);
        s.layout.set_open(&[Panel::Friends, Panel::Chat, Panel::Challenges, Panel::Settings], vp);
        s.layout.reset(vp);
        for p in [Panel::Friends, Panel::Chat, Panel::Challenges, Panel::Settings] {
            let pos = s.layout.position(p, vp);
            assert!(pos.x >= EDGE && pos.x + p.width() <= vp.0 - EDGE + 0.5, "{p:?} at {pos:?}");
            assert!(pos.y >= TOP);
        }
    }

    #[test]
    fn a_new_panel_never_lands_on_top_of_an_open_one() {
        let rect = |s: &mut UiState, p: Panel, vp| {
            let pos = s.layout.position(p, vp);
            Rect::new(pos.x, pos.y, p.width(), p.estimated_height(vp.1))
        };
        // Roomy screen: Chat, then Settings beside it, then Achievements on the other side: nothing overlaps.
        let mut s = ui();
        for p in [Panel::Chat, Panel::Settings, Panel::Achievements] {
            s.layout.toggle(p, VP);
        }
        let (c, st, a) = (rect(&mut s, Panel::Chat, VP), rect(&mut s, Panel::Settings, VP), rect(&mut s, Panel::Achievements, VP));
        assert_eq!(overlap(a, st) + overlap(a, c) + overlap(st, c), 0.0, "{c:?} {st:?} {a:?}");

        // The live UNO case: a 1280x720 game, where the three cannot sit side by side. Achievements used to
        // cascade 36px off Settings, hiding its toggles; now it takes the least-covered spot and leaves
        // Settings fully visible.
        let vp = (1280.0, 720.0);
        let mut s = ui();
        for p in [Panel::Chat, Panel::Settings, Panel::Achievements] {
            s.layout.toggle(p, vp);
        }
        let (c, st, a) = (rect(&mut s, Panel::Chat, vp), rect(&mut s, Panel::Settings, vp), rect(&mut s, Panel::Achievements, vp));
        assert_eq!(overlap(a, st), 0.0, "Achievements {a:?} covers Settings {st:?}");
        assert!(overlap(a, c) < a.w * a.h / 4.0, "Achievements {a:?} mostly covers Chat {c:?}");
        assert!(overlap(st, c) < st.w * st.h / 4.0, "Settings {st:?} mostly covers Chat {c:?}");
        for r in [c, st, a] {
            assert!(r.x >= EDGE && r.right() <= vp.0 - EDGE && r.y >= TOP && r.bottom() <= vp.1 - EDGE, "{r:?} off screen");
        }
    }

    #[test]
    fn picker_takes_over_and_restores() {
        let mut s = ui().with_default_panels(VP);
        s.open_picker(VP);
        assert_eq!(s.layout.open, vec![Panel::Picker]);
        s.toggle_pick("v");
        s.toggle_pick("l");
        s.toggle_pick("n"); // offline: ignored
        s.toggle_pick("k");
        s.toggle_pick("m"); // full
        assert_eq!(s.picks, ["v", "l", "k"]);
        s.toggle_pick("l");
        assert_eq!(s.picks, ["v", "k"]);
        let names = s.close_picker(VP);
        assert_eq!(names, ["Vireo", "Kestrel_9"]);
        assert_eq!(s.layout.open, vec![Panel::Friends, Panel::Challenges]);
    }

    #[test]
    fn pins_cap_at_three() {
        let mut s = ui();
        assert_eq!(s.pins, ["w1"]);
        assert_eq!(s.toggle_pin("w2"), PinResult::Pinned);
        assert_eq!(s.toggle_pin("l1"), PinResult::Pinned);
        assert_eq!(s.toggle_pin("c1"), PinResult::Full);
        assert_eq!(s.toggle_pin("w1"), PinResult::Unpinned);
        assert_eq!(s.pinned().len(), 2);
        assert!(s.hud_visible());
        s.toggle_pin("w2");
        s.toggle_pin("l1");
        assert!(!s.hud_visible(), "nothing pinned: no HUD");
    }

    #[test]
    fn preview_redeem_confirms_costly_rewards_and_respects_balance() {
        let mut s = ui();
        // Free: one click.
        assert!(!s.ask_redeem("r1"), "free rewards need no confirmation");
        assert_eq!(s.redeem("r1"), None);
        assert_eq!(s.data.rewards[0].state, RewardState::Claimed);
        assert!(!s.ask_redeem("r1") && s.redeem("r1").is_none(), "already claimed");
        // Costs Units: the first click only asks.
        s.redeem("r2");
        assert_eq!(s.data.units, 1240, "nothing spent without the confirmation");
        assert!(s.ask_redeem("r2"));
        assert_eq!(s.confirm_redeem.as_deref(), Some("r2"));
        s.cancel_redeem();
        s.redeem("r2");
        assert_eq!(s.data.units, 1240, "cancelled");
        assert!(s.ask_redeem("r2"));
        s.redeem("r2");
        assert_eq!(s.data.units, 940);
        assert_eq!(s.confirm_redeem, None);
        assert!(!s.ask_redeem("r3"), "1,000 > 940");
        assert!(!s.ask_redeem("r5"), "locked");
        assert!(!s.data.rewards_badge());
    }

    #[test]
    fn live_redeem_is_two_clicks_then_a_command() {
        let mut s = UiState::new(OverlayData::placeholder());
        s.data.rewards[1].source = Some("club".into());
        let before = s.data.clone();
        assert_eq!(s.redeem("r2"), None, "costs Units: needs the confirmation first");
        assert!(s.ask_redeem("r2"));
        let cmd = s.redeem("r2").expect("a command");
        assert_eq!(cmd, UiCommand::RedeemReward { action_id: 1, reward_id: "r2".into(), source: Some("club".into()) });
        assert!(s.redeem_pending("r2"));
        assert_eq!(s.data, before, "nothing changes until Ubisoft says so");
        assert!(!s.ask_redeem("r2"), "already on its way");
        assert_eq!(s.redeem("r2"), None);
        // Free ones go at once.
        assert_eq!(s.redeem("r1"), Some(UiCommand::RedeemReward { action_id: 2, reward_id: "r1".into(), source: None }));
        // Unaffordable / locked ones never go.
        s.data.units = 900;
        assert!(!s.ask_redeem("r3") && s.redeem("r3").is_none(), "1,000 > 900");
        s.data.rewards[4].state = RewardState::Unavailable;
        assert!(!s.ask_redeem("r5") && s.redeem("r5").is_none());

        // Answers: a failure says why.
        let out = s.action_result(1, false, "Not enough Units");
        assert_eq!((out.ok, out.toast.title.as_str(), out.toast.sub.as_str()), (false, "Not enough Units", "Ubisoft Connect rewards"));
        assert!(!s.redeem_pending("r2"), "can be tried again");
        let out = s.action_result(2, true, "Redeemed Gold charm");
        assert_eq!((out.ok, out.action), (true, Some(PendingAction::Redeem { reward: "r1".into() })));
    }

    #[test]
    fn friends_requests_and_add() {
        let mut s = ui();
        assert_eq!(s.accept_request("c"), None, "the preview does it locally");
        assert!(s.data.friend("c").is_some_and(|f| f.presence == Presence::Online));
        assert_eq!(s.decline_request("h"), None);
        assert!(s.data.requests.is_empty());
        assert_eq!(s.add_friend("  "), Err(AddFriendError::Empty));
        assert_eq!(s.add_friend("vireo"), Err(AddFriendError::AlreadyFriends("Vireo".into())));
        for n in ["a", "b", "c2", "d"] {
            assert_eq!(s.add_friend(n), Ok(None));
        }
        assert_eq!(s.data.sent_requests, ["d", "c2", "b"]);
        let [on, in_game, away, off] = s.friend_groups("o");
        assert_eq!(on.1.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["Moth.exe", "Vireo", "lowtide", "Corvid"]);
        assert!(in_game.1.is_empty() && away.1.is_empty(), "the preview has no in-game friends");
        assert_eq!(off.1.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["Oaken"]);
    }

    #[test]
    fn live_friends_actions_become_commands_and_change_nothing_until_answered() {
        // The placeholder data, but live: what the daemon sent must stay as it is until Ubisoft says otherwise.
        let mut s = UiState::new(OverlayData::placeholder());
        let before = s.data.clone();
        let accept = s.accept_request("c").expect("a command");
        assert_eq!(accept, UiCommand::AcceptFriendRequest { action_id: 1, profile_id: "c".into() });
        assert!(s.request_pending("c"));
        assert_eq!(s.accept_request("c"), None, "already on its way");
        assert_eq!(s.decline_request("c"), None, "already on its way");
        assert_eq!(s.decline_request("h"), Some(UiCommand::DeclineFriendRequest { action_id: 2, profile_id: "h".into() }));
        assert_eq!(s.invite_friend("v"), Some(UiCommand::SendGameInvite { action_id: 3, profile_id: "v".into() }));
        assert_eq!(s.invite_friend("v"), None);
        assert_eq!(s.add_friend(" someone_new "), Ok(Some(UiCommand::AddFriend { action_id: 4, name: "someone_new".into() })));
        assert_eq!(s.pending.get(&4), Some(&PendingAction::AddFriend("someone_new".into())));
        // Validation still answers first.
        assert_eq!(s.add_friend(" "), Err(AddFriendError::Empty));
        assert_eq!(s.add_friend("vireo"), Err(AddFriendError::AlreadyFriends("Vireo".into())));
        assert_eq!(s.data, before);
        assert!(s.invited.is_empty());

        // Answers.
        let out = s.action_result(3, true, "Invited Vireo");
        assert_eq!((out.action, out.ok, out.toast.title.as_str()), (Some(PendingAction::Invite("v".into())), true, "Invited Vireo"));
        assert!(s.invited.contains("v"));
        let out = s.action_result(4, true, "Friend request sent to someone_new");
        assert!(out.ok);
        assert_eq!(s.data.sent_requests, ["someone_new"]);
        let out = s.action_result(1, false, "Couldn't accept Corvid: Ubisoft refused it");
        assert!(!out.ok);
        assert_eq!(out.toast.title, "Couldn't accept Corvid: Ubisoft refused it");
        assert!(!s.request_pending("c"));
        // An id we don't know (e.g. from before a reconnect) still says something.
        assert_eq!(s.action_result(99, true, "").action, None);

        // The daemon went away with one still pending.
        assert!(s.fail_pending().is_some());
        assert!(s.pending.is_empty());
        assert_eq!(s.fail_pending(), None);

        // The preview demo still plays along.
        let mut p = ui();
        assert_eq!(p.invite_friend("v"), None);
        assert!(p.invited.contains("v"));
        assert_eq!(p.add_friend("someone_new"), Ok(None));
        assert!(p.pending.is_empty());
    }

    fn live_picker(max_picks: u32, purpose: PickerPurpose, allowed: &[&str]) -> FriendPicker {
        FriendPicker {
            picker_id: 7,
            game_pid: Some(1),
            product_id: UNO_PRODUCT_ID,
            allowed: allowed.iter().map(|s| s.to_string()).collect(),
            max_picks,
            purpose,
        }
    }

    #[test]
    fn live_picker_follows_the_game_request() {
        let mut s = UiState::new(OverlayData::placeholder()).with_default_panels(VP);
        s.open_live_picker(live_picker(1, PickerPurpose::Select, &[]), VP);
        assert_eq!(s.picker_title(), "Choose a friend");
        assert_eq!(s.max_picks(), 1);
        s.toggle_pick("v");
        s.toggle_pick("k");
        assert_eq!(s.picks, ["k"], "one pick: the last click wins");
        s.toggle_pick("n");
        assert_eq!(s.picks, ["n"], "choosing (not inviting): offline friends can be picked");

        let cmd = s.submit_picker(true, VP).unwrap();
        assert_eq!(cmd, UiCommand::SubmitFriendPicker { action_id: 1, picker_id: 7, selected: vec!["n".into()] });
        assert!(s.picker_sending());
        assert_eq!(s.submit_picker(true, VP), None, "already sending");
        assert!(s.layout.is_open(Panel::Picker), "stays up until the daemon closes it");
        s.action_result(1, true, "Sent to the game");
        s.close_picker(VP);
        assert_eq!(s.picker, None);
        assert_eq!(s.layout.open, [Panel::Friends, Panel::Challenges]);

        // Inviting, limited to some friends: offline and disallowed friends can't be picked.
        s.open_live_picker(live_picker(8, PickerPurpose::Invite, &["v", "k", "n"]), VP);
        assert_eq!(s.picker_title(), "Invite to Rainbow Six Siege", "the placeholder's game title");
        s.data.game_title = None;
        assert_eq!(s.picker_title(), "Invite to UNO");
        for id in ["v", "k", "n", "l"] {
            s.toggle_pick(id);
        }
        assert_eq!(s.picks, ["v", "k"]);
        // Cancel: an empty selection, and the picker closes at once.
        let cmd = s.submit_picker(false, VP).unwrap();
        assert_eq!(cmd, UiCommand::SubmitFriendPicker { action_id: 2, picker_id: 7, selected: vec![] });
        assert!(!s.layout.is_open(Panel::Picker));

        // The preview's picker has no daemon to answer.
        let mut p = ui();
        p.open_picker(VP);
        assert_eq!(p.submit_picker(true, VP), None);
        assert_eq!(p.picker_title(), "Invite to UNO");
    }

    #[test]
    fn live_invites_are_answered_through_the_daemon() {
        let mut s = UiState::new(OverlayData::placeholder());
        // The preview's invite has no id: nothing to send.
        assert_eq!(s.respond_invite(true), None);
        s.data.invite = Some(crate::data::GameInvite { from: "k".into(), from_name: "Kestrel_9".into(), detail: "UNO".into(), joining: false, invite_id: Some(5) });
        let cmd = s.respond_invite(true).unwrap();
        assert_eq!(cmd, UiCommand::RespondGameInvite { action_id: 1, invite_id: 5, accept: true });
        assert!(s.data.invite.as_ref().unwrap().joining);
        assert_eq!(s.respond_invite(true), None, "already joining");
        // It failed: the daemon keeps the invite open, so the card stays, ready for another try.
        let out = s.action_result(1, false, "No game is connected to join Kestrel_9");
        assert!(!out.ok);
        assert!(!s.data.invite.as_ref().unwrap().joining, "spinner off");
        let cmd = s.respond_invite(true).unwrap();
        assert_eq!(cmd, UiCommand::RespondGameInvite { action_id: 2, invite_id: 5, accept: true });
        let out = s.action_result(2, true, "Joining Kestrel_9");
        assert!(out.ok);
        assert_eq!(s.data.invite, None);

        s.data.invite = Some(crate::data::GameInvite { from: "k".into(), from_name: "Kestrel_9".into(), detail: "UNO".into(), joining: false, invite_id: Some(6) });
        let cmd = s.respond_invite(false).unwrap();
        assert_eq!(cmd, UiCommand::RespondGameInvite { action_id: 3, invite_id: 6, accept: false });
        assert!(!s.data.invite.as_ref().unwrap().joining, "declining shows no spinner");
        // A decline closes the invite even when Ubisoft couldn't be told.
        s.action_result(3, false, "Couldn't decline Kestrel_9’s invite: not connected");
        assert_eq!(s.data.invite, None);
    }

    #[test]
    fn chat_threads() {
        let mut s = ui().with_default_panels(VP);
        assert_eq!(s.active_thread, "k");
        s.toggle_panel(Panel::Chat, VP);
        s.select_thread("sq");
        assert_eq!(s.data.thread("sq").unwrap().unread, 0);
        assert!(!s.send_message("   ", "9:50"));
        assert!(s.send_message("on my way", "9:50"));
        assert_eq!(s.data.threads[0].id, "sq");
        s.open_thread_for("b", VP);
        assert_eq!(s.active_thread, "b");
        assert_eq!(s.data.threads[0].name, "Brisk");
        s.open_thread_for("k", VP);
        assert_eq!(s.active_thread, "k");
        assert_eq!(s.data.threads.iter().filter(|t| t.id == "k").count(), 1);

    }

    #[test]
    fn live_chat_sends_through_the_daemon_and_never_fakes_it() {
        let mut s = UiState::new(OverlayData::placeholder()).with_default_panels(VP);
        let before = s.data.threads.clone();
        // Nothing is added locally live.
        assert!(!s.send_message("on my way", "9:50"));
        // An existing channel: sent by channel id.
        s.select_thread("sq");
        assert_eq!(s.send_chat("   "), None, "blank");
        let cmd = s.send_chat(" on my way ").expect("a command");
        assert_eq!(cmd, UiCommand::SendChatMessage { action_id: 1, channel_id: Some("sq".into()), recipient_profile_id: None, text: "on my way".into() });
        assert!(s.chat_sending("sq"));
        assert_eq!(s.send_chat("again"), None, "one at a time per thread");
        assert_eq!(s.data.threads, before, "nothing shows until Ubisoft has it");
        assert_eq!(s.data.thread("sq").unwrap().unread, before.iter().find(|t| t.id == "sq").unwrap().unread, "read only by Ubisoft's marker");

        // A friend with no thread yet: a draft, sent to the friend.
        s.open_thread_for("b", VP);
        assert_eq!(s.active_thread, "new:b");
        assert!(s.layout.is_open(Panel::Chat));
        assert_eq!(s.data.threads[0].name, "Brisk");
        let cmd = s.send_chat("hey").expect("a command");
        assert_eq!(cmd, UiCommand::SendChatMessage { action_id: 2, channel_id: None, recipient_profile_id: Some("b".into()), text: "hey".into() });

        // Answers: an error says why and frees the thread; a success has the text to clear.
        let out = s.action_result(1, false, "Couldn't send: chat is unavailable");
        assert_eq!((out.ok, out.toast.title.as_str(), out.toast.sub.as_str()), (false, "Couldn't send: chat is unavailable", "Chat"));
        assert!(!s.chat_sending("sq"));
        let out = s.action_result(2, true, "Sent");
        assert_eq!(out.action, Some(PendingAction::SendChat { thread: "new:b".into(), text: "hey".into() }));
        // The preview has no daemon.
        let mut p = ui();
        assert_eq!(p.send_chat("hi"), None);
    }

    #[test]
    fn chat_toasts_carry_their_thread() {
        let t = Toast::new(ToastKind::Chat, "Vireo", "gg").with_friend("v").with_thread("ch-1");
        assert_eq!((t.opens, t.thread.as_deref(), t.friend.as_deref()), (Some(Panel::Chat), Some("ch-1"), Some("v")));
        assert_eq!(Toast::new(ToastKind::Info, "a", "b").thread, None);
    }

    #[test]
    fn toasts_mute_cap_and_expire() {
        let mut s = ui();
        s.presence = Presence::DoNotDisturb;
        assert_eq!(s.push_toast(Toast::new(ToastKind::Achievement, "a", "b"), false), None);
        assert!(s.push_toast(Toast::new(ToastKind::Info, "i", "forced"), true).is_some());
        s.presence = Presence::Online;
        for i in 0..5 {
            s.push_toast(Toast::new(ToastKind::Chat, format!("t{i}"), ""), false);
        }
        assert_eq!(s.toasts.len(), MAX_TOASTS);
        assert_eq!(s.toasts[0].title, "t1");
        let id = s.toasts[0].id;
        assert!(s.dismiss_toast(id).is_some());
        assert!(s.expire_toasts(Instant::now() + Duration::from_secs(10)));
        assert!(s.toasts.is_empty());
    }

    #[test]
    fn toast_stack_dodges_obstacles() {
        // Top right with the HUD in its default spot: pushed below it.
        let hud = Rect::new(1920.0 - 270.0 - 24.0, 24.0, 270.0, 120.0);
        let p = place_toasts(Corner::TopRight, VP, &[hud]);
        assert_eq!(p.offset, 24.0 + 120.0 + TOAST_GAP);
        // Top left: only what is in that column counts (the HUD dragged to 20,20 at 80x28).
        let left = Rect::new(20.0, 20.0, 80.0, 28.0);
        assert_eq!(place_toasts(Corner::TopLeft, VP, &[hud, left]).offset, TOAST_MARGIN.max(48.0 + TOAST_GAP));
        // Bottom corners ignore top-half obstacles.
        assert_eq!(place_toasts(Corner::BottomRight, VP, &[hud]).offset, TOAST_MARGIN);
        let low = Rect::new(1700.0, 1000.0, 100.0, 40.0);
        assert_eq!(place_toasts(Corner::BottomRight, VP, &[low]).offset, 1080.0 - 1000.0 + TOAST_GAP);
    }

    #[test]
    fn hud_defaults_top_right_and_clamps() {
        let mut s = ui();
        assert_eq!(s.hud_position(VP), Vec2::new(1920.0 - HUD_W - 24.0, 24.0));
        s.hud_pos = Some(Vec2::new(-100.0, -100.0));
        assert_eq!(s.hud_position(VP), Vec2::new(EDGE, EDGE));
    }
}
