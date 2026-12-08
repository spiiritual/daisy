//! Design tokens, icons and small building blocks, transcribed from the approved overlay prototype.

use std::path::Path;
use std::sync::Arc;

use daisy_app::data::{AvatarTint, Presence};
use daisy_app::state::Corner;
use gpui::{
    canvas, div, hsla, img, linear_color_stop, linear_gradient, prelude::*, px, rgb, svg, Background, BoxShadow, Canvas,
    Div, FontWeight, Hsla, ObjectFit, SharedString, Stateful, StyledImage, TransformationMatrix,
};

/// Inter is not shipped with Windows; Segoe UI Variable is the closest system face.
pub const FONT: &str = "Segoe UI Variable Text";

pub const W450: FontWeight = FontWeight(450.0);
pub const W500: FontWeight = FontWeight::MEDIUM;
pub const W550: FontWeight = FontWeight(550.0);
pub const W600: FontWeight = FontWeight::SEMIBOLD;

/// White at `a` opacity (`rgba(255,255,255,a)`).
pub fn wa(a: f32) -> Hsla {
    hsla(0.0, 0.0, 1.0, a)
}
/// Black at `a` opacity.
pub fn ba(a: f32) -> Hsla {
    hsla(0.0, 0.0, 0.0, a)
}
pub fn hex(c: u32) -> Hsla {
    rgb(c).into()
}
pub fn hexa(c: u32, a: f32) -> Hsla {
    Hsla { a, ..hex(c) }
}

/// `--acc`: the gold accent.
pub fn acc() -> Hsla {
    hex(0xE5C46B)
}
pub fn acc_a(a: f32) -> Hsla {
    hexa(0xE5C46B, a)
}
/// Body text.
pub fn fg() -> Hsla {
    hex(0xECEDEF)
}
/// Bright text.
pub fn fg_hi() -> Hsla {
    hex(0xF2F2F3)
}
/// `--t2` / `--t3`: secondary and tertiary text.
pub fn t2() -> Hsla {
    wa(0.5)
}
pub fn t3() -> Hsla {
    wa(0.36)
}
/// `--hair`
pub fn hair() -> Hsla {
    wa(0.07)
}
/// `--card`: opaque panel background.
pub const CARD: u32 = 0x0E1014;
/// Popover / tooltip background.
pub const POP: u32 = 0x18191C;
pub const ONLINE: u32 = 0x46C287;

pub fn shadow(y: f32, a: f32, blur: f32) -> BoxShadow {
    BoxShadow::new(px(0.), px(y), ba(a)).blur_radius(px(blur))
}
/// `.surf` shadows (the 1px ring is a border, the top highlight an inset shadow); `.card.front` is a little deeper.
pub fn card_shadow(front: bool) -> Vec<BoxShadow> {
    let (y, a, blur) = if front { (28., 0.55, 70.) } else { (24., 0.5, 60.) };
    vec![BoxShadow::new(px(0.), px(1.), wa(0.045)).inset(), shadow(y, a, blur), shadow(4., 0.25, 14.)]
}

/// A `.surf` box: translucent dark fill, hairline ring, soft shadow.
pub fn surf() -> Div {
    div().bg(hexa(0x111214, 0.955)).border_1().border_color(wa(0.08)).shadow(card_shadow(false))
}

/// Layout shorthands: a centred flex box, a vertically centred row with `gap`, a column.
pub fn center() -> Div {
    div().flex().items_center().justify_center()
}
pub fn hbox(gap: f32) -> Div {
    div().flex().items_center().gap(px(gap))
}
pub fn vbox() -> Div {
    div().flex().flex_col()
}

pub fn gradient(a: u32, b: u32) -> Background {
    linear_gradient(140.0, linear_color_stop(hex(a), 0.0), linear_color_stop(hex(b), 1.0))
}

/// A presence dot: filled for online/away/dnd, hollow ring for invisible/offline.
pub fn presence_dot(p: Presence, size: f32, ring: Hsla, ring_w: f32) -> Div {
    let d = div().size(px(size)).rounded_full().border(px(ring_w)).border_color(ring);
    match p {
        Presence::Online => d.bg(hex(ONLINE)),
        Presence::Away => d.bg(hex(0xD4A84B)),
        Presence::DoNotDisturb => d.bg(hex(0xD86A5F)),
        // Hollow: an inner 1.5px ring inside the outer ring.
        Presence::Invisible | Presence::Offline => {
            let c = if p == Presence::Invisible { 0x8a8d93 } else { 0x6b6e75 };
            d.bg(ring).child(div().size_full().rounded_full().border(px(1.5)).border_color(hex(c)))
        }
    }
}

/// Places a layer on the avatar frame's outer edge (layers inside the 1px border are laid out from the padding box).
fn on_frame<E: Styled>(e: E, size: f32) -> E {
    e.absolute().top(px(-1.)).left(px(-1.)).size(px(size)).rounded(px(4.))
}

/// A crisp 4px-rounded square avatar: the cached profile picture `pic` (cover) over a tinted initial tile, which shows
/// whenever there is no picture (none cached, decoding, undecodable); plus an optional round presence dot, ringed in
/// `ring` (the surface behind it), over the bottom-right corner.
pub fn avatar(name: &str, tint: AvatarTint, size: f32, presence: Option<Presence>, ring: Hsla, pic: Option<Arc<Path>>) -> Div {
    let initial: SharedString = name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into();
    let (a, b) = match tint {
        AvatarTint::Moss => (0x4a5a52, 0x27302b),
        AvatarTint::Plum => (0x4f4760, 0x2a2533),
        AvatarTint::Slate => (0x3e5168, 0x212b38),
        AvatarTint::Clay => (0x66544a, 0x362c26),
        AvatarTint::Olive => (0x5c5a48, 0x302f25),
        AvatarTint::Steel => (0x4a4d55, 0x26282d),
        AvatarTint::Me => (0x6b6f7a, 0x3a3d45),
    };
    let (dot, ring_w) = if size >= 30.0 { (9.0, 2.5) } else { (8.0, 2.0) };
    center()
        .relative()
        .flex_none()
        .size(px(size))
        .rounded(px(4.))
        .bg(gradient(a, b))
        .border_1()
        .border_color(wa(0.08))
        .text_color(wa(0.92))
        .text_size(px((size * 0.38).round()))
        .font_weight(W550)
        .child(initial)
        .when_some(pic, |d, path| {
            // Nothing while decoding or on error: the initial tile shows through. The `.av` hairline goes back on top.
            let pic = img(path).overflow_hidden().object_fit(ObjectFit::Cover);
            d.child(on_frame(pic, size).with_loading(|| div().into_any_element()).with_fallback(|| div().into_any_element()))
                .child(on_frame(div(), size).border_1().border_color(wa(0.08)))
        })
        .when_some(presence, |d, p| {
            // `.av .p { right: -2px; bottom: -2px }` from the outer edge; insets here start inside the 1px border, and
            // the ring is drawn outside the dot.
            let inset = -3.0 - ring_w;
            d.child(presence_dot(p, dot + ring_w * 2.0, ring, ring_w).absolute().right(px(inset)).bottom(px(inset)))
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Users,
    Chat,
    Target,
    Gift,
    Trophy,
    Gear,
    Plus,
    Search,
    Send,
    X,
    Check,
    Down,
    Right,
    Ext,
    Bell,
    Clock,
    Units,
    Bag,
    Keyboard,
    Lock,
    Pin,
    EyeOff,
    Layers,
    Corner,
    Refresh,
    Alert,
}

impl Icon {
    fn body(self) -> &'static str {
        match self {
            Icon::Users => r#"<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2"/><circle cx="9" cy="7" r="4"/><path d="M22 21v-2a4 4 0 0 0-3-3.87"/><path d="M16 3.13a4 4 0 0 1 0 7.75"/>"#,
            Icon::Chat => r#"<path d="M7.9 20A9 9 0 1 0 4 16.1L2 22Z"/>"#,
            Icon::Target => r#"<circle cx="12" cy="12" r="9"/><circle cx="12" cy="12" r="5"/><circle cx="12" cy="12" r="1.2"/>"#,
            Icon::Gift => r#"<rect x="3" y="8" width="18" height="4" rx="1"/><path d="M12 8v13"/><path d="M19 12v7a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2v-7"/><path d="M7.5 8a2.5 2.5 0 0 1 0-5C10 3 12 8 12 8s2-5 4.5-5a2.5 2.5 0 0 1 0 5"/>"#,
            Icon::Trophy => r#"<path d="M6 9H4.5a2.5 2.5 0 0 1 0-5H6"/><path d="M18 9h1.5a2.5 2.5 0 0 0 0-5H18"/><path d="M4 22h16"/><path d="M10 14.66V17c0 .55-.47.98-.97 1.21C7.85 18.75 7 20.24 7 22"/><path d="M14 14.66V17c0 .55.47.98.97 1.21C16.15 18.75 17 20.24 17 22"/><path d="M18 2H6v7a6 6 0 0 0 12 0V2Z"/>"#,
            Icon::Gear => r#"<path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/>"#,
            Icon::Plus => r#"<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2"/><circle cx="9" cy="7" r="4"/><path d="M19 8v6"/><path d="M22 11h-6"/>"#,
            Icon::Search => r#"<circle cx="11" cy="11" r="7"/><path d="m20 20-3.5-3.5"/>"#,
            Icon::Send => r#"<path d="m22 2-7 20-4-9-9-4Z"/><path d="M22 2 11 13"/>"#,
            Icon::X => r#"<path d="M18 6 6 18"/><path d="m6 6 12 12"/>"#,
            Icon::Check => r#"<path d="M20 6 9 17l-5-5"/>"#,
            Icon::Down => r#"<path d="m6 9 6 6 6-6"/>"#,
            Icon::Right => r#"<path d="m9 18 6-6-6-6"/>"#,
            Icon::Ext => r#"<path d="M15 3h6v6"/><path d="M10 14 21 3"/><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>"#,
            Icon::Bell => r#"<path d="M6 8a6 6 0 0 1 12 0c0 7 3 9 3 9H3s3-2 3-9"/><path d="M10.3 21a1.94 1.94 0 0 0 3.4 0"/>"#,
            Icon::Clock => r#"<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/>"#,
            Icon::Units => r#"<circle cx="12" cy="12" r="9"/><path d="M9 8v4.5a3 3 0 0 0 6 0V8"/>"#,
            Icon::Bag => r#"<path d="M6 2 3 6v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V6l-3-4Z"/><path d="M3 6h18"/><path d="M16 10a4 4 0 0 1-8 0"/>"#,
            Icon::Keyboard => r#"<rect x="2" y="5" width="20" height="14" rx="2"/><path d="M6 9h.01M10 9h.01M14 9h.01M18 9h.01M8 13h.01M12 13h.01M16 13h.01M7 16h10"/>"#,
            Icon::Lock => r#"<rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/>"#,
            Icon::Pin => r#"<path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/>"#,
            Icon::EyeOff => r#"<path d="M9.88 9.88a3 3 0 1 0 4.24 4.24"/><path d="M10.73 5.08A10.43 10.43 0 0 1 12 5c7 0 10 7 10 7a13.16 13.16 0 0 1-1.67 2.68"/><path d="M6.61 6.61A13.53 13.53 0 0 0 2 12s3 7 10 7a9.74 9.74 0 0 0 5.39-1.61"/><path d="M2 2l20 20"/>"#,
            Icon::Layers => r#"<path d="m12 2 10 5-10 5L2 7z"/><path d="m2 17 10 5 10-5"/><path d="m2 12 10 5 10-5"/>"#,
            Icon::Corner => r#"<rect x="3" y="3" width="18" height="18" rx="2"/><path d="M14 3v7h7"/>"#,
            Icon::Refresh => r#"<path d="M21 12a9 9 0 1 1-9-9c2.52 0 4.93 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/>"#,
            Icon::Alert => r#"<circle cx="12" cy="12" r="9"/><path d="M12 8v4"/><path d="M12 16h.01"/>"#,
        }
    }
}

/// A single-colour vector drawn in the *inherited* text colour (so parent hover / active colours apply, like
/// `currentColor`). GPUI's own `svg()` only honours a colour set on the svg element itself.
fn mono_svg(key: String, src: String, w: f32, h: f32) -> Canvas<()> {
    let path = SharedString::from(key);
    canvas(
        |_, _, _| {},
        move |bounds, _, window, cx| {
            let color = window.text_style().color;
            let _ = window.paint_svg(bounds, path, Some(src.as_bytes()), TransformationMatrix::unit(), color, cx);
        },
    )
    .w(px(w))
    .h(px(h))
    .flex_none()
}

/// A stroked 24×24 icon at `size` px, drawn in the current text colour.
pub fn icon_w(name: Icon, size: f32, stroke: f32) -> Canvas<()> {
    let src = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="{stroke}" stroke-linecap="round" stroke-linejoin="round">{}</svg>"##,
        name.body()
    );
    mono_svg(format!("daisy-icon-{}-{stroke}", name as u8), src, size, size)
}

pub fn icon(name: Icon, size: f32) -> Canvas<()> {
    icon_w(name, size, 1.6)
}

/// The Daisy mark (Mark #2). GPUI rasterises an SVG as a one-colour alpha mask, so the white bloom and the `#E6C25A`
/// centre are two exactly stacked layers, re-rasterised at the drawn size (sharp at any DPI).
pub fn mark(size: f32) -> Div {
    let layer = |data: &'static [u8], color| svg().data(data).absolute().top_0().left_0().size(px(size)).text_color(hex(color));
    div()
        .relative()
        .flex_none()
        .size(px(size))
        .child(layer(include_bytes!("../../assets/daisy-mark-bloom.svg"), 0xFFFFFF))
        .child(layer(include_bytes!("../../assets/daisy-mark-center.svg"), 0xE6C25A))
}

/// The notification-corner glyph: a screen outline with corner `c` filled.
pub fn corner_glyph(c: Corner) -> Canvas<()> {
    let (top, left) = (c.is_top(), c.is_left());
    let x = if left { 2.6 } else { 8.4 };
    let y = if top { 2.6 } else { 6.4 };
    let src = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="12" viewBox="0 0 16 12"><rect x=".75" y=".75" width="14.5" height="10.5" rx="2.2" fill="none" stroke="#000" stroke-width="1.2" stroke-opacity=".55"/><rect x="{x}" y="{y}" width="5" height="3" rx=".9" fill="#000"/></svg>"##
    );
    mono_svg(format!("daisy-corner-{top}-{left}"), src, 16., 12.)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Btn {
    /// `.btn.w`: white primary.
    White,
    /// `.btn.s`: soft secondary.
    Soft,
    /// `.btn.q`: quiet, hairline ring.
    Quiet,
    /// `.btn.g`: ghost text.
    Ghost,
    /// `.btn.ok`: gold confirmation (not clickable).
    Ok,
    /// `.btn.dis`: disabled.
    Disabled,
}

/// `.btn`: 28px, crisp 6px corners.
pub fn btn(id: impl Into<gpui::ElementId>, kind: Btn) -> Stateful<Div> {
    let b = center().id(id).h(px(28.)).px(px(12.)).flex_none().gap(px(6.)).text_size(px(12.5)).font_weight(W550);
    let b = b.whitespace_nowrap().rounded(px(6.));
    match kind {
        Btn::White => b.bg(hex(0xEDEDEF)).text_color(hex(0x0d0e10)).cursor_pointer().hover(|s| s.bg(hex(0xffffff))),
        Btn::Soft => b.bg(wa(0.065)).text_color(wa(0.88)).cursor_pointer().hover(|s| s.bg(wa(0.1))),
        Btn::Quiet => {
            let b = b.text_color(wa(0.66)).border_1().border_color(wa(0.1)).cursor_pointer();
            b.hover(|s| s.text_color(hex(0xffffff)).bg(wa(0.05)))
        }
        Btn::Ghost => b.text_color(wa(0.55)).cursor_pointer().hover(|s| s.text_color(hex(0xffffff))),
        Btn::Ok => b.text_color(acc()).bg(acc_a(0.1)),
        Btn::Disabled => b.text_color(t3()).border_1().border_color(wa(0.06)),
    }
}

/// `.ib`: a square icon button.
pub fn icon_btn(id: impl Into<gpui::ElementId>, name: Icon, icon_size: f32, size: f32) -> Stateful<Div> {
    center()
        .id(id)
        .size(px(size))
        .flex_none()
        .rounded(px(6.))
        .text_color(wa(0.5))
        .cursor_pointer()
        .hover(|s| s.bg(wa(0.07)).text_color(hex(0xffffff)))
        .child(icon(name, icon_size))
}

/// `.spin`: a small gold ring spinner (faint track + bright arc, one turn per 0.7s).
pub fn spinner(size: f32) -> Div {
    const TRACK: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 12 12"><circle cx="6" cy="6" r="5.25" fill="none" stroke="#000" stroke-width="1.5"/></svg>"##;
    const ARC: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 12 12"><path d="M6 .75A5.25 5.25 0 0 1 11.25 6" fill="none" stroke="#000" stroke-width="1.5" stroke-linecap="round"/></svg>"##;
    let spin = gpui::TimedTransformation::rotation(std::time::Duration::from_millis(700), gpui::Transformation::default());
    div()
        .relative()
        .flex_none()
        .size(px(size))
        .child(svg().data(TRACK).absolute().size(px(size)).text_color(acc_a(0.25)))
        .child(svg().data(ARC).absolute().size(px(size)).text_color(acc()).with_timed_transformation(spin))
}

/// `.sw`: a 30×18 toggle switch.
pub fn switch(on: bool) -> Div {
    let knob = div().absolute().top(px(2.)).left(px(if on { 14. } else { 2. })).size(px(14.)).rounded(px(2.5));
    div()
        .relative()
        .flex_none()
        .w(px(30.))
        .h(px(18.))
        .rounded(px(4.))
        .bg(if on { hex(0xEDEDEF) } else { wa(0.12) })
        .child(knob.bg(if on { hex(0x111111) } else { wa(0.7) }))
}

/// `.bar`: a thin 3px progress bar.
pub fn progress(fraction: f32, fill: Hsla) -> Div {
    let bar = div().h_full().w(gpui::relative(fraction.clamp(0.0, 1.0))).rounded(px(3.)).bg(fill);
    div().h(px(3.)).w_full().rounded(px(3.)).bg(wa(0.08)).overflow_hidden().child(bar)
}

/// `.count`: a small number chip (gold with `accent`).
pub fn count(n: u32, accent: bool) -> Div {
    center()
        .h(px(16.))
        .min_w(px(16.))
        .px(px(5.))
        .rounded(px(4.))
        .text_size(px(10.5))
        .font_weight(W600)
        .bg(if accent { acc_a(0.16) } else { wa(0.1) })
        .text_color(if accent { acc() } else { wa(0.78) })
        .child(n.to_string())
}

/// `.badge`: the subtle 6px gold dot on tabs.
pub fn badge() -> Div {
    div().size(px(6.)).rounded_full().bg(acc())
}

/// `.kb`: a key cap label.
pub fn kb(label: impl Into<SharedString>, h: f32, size: f32) -> Div {
    let d = div().flex().items_center().h(px(h)).px(px(6.)).rounded(px(4.)).bg(wa(0.07)).text_color(wa(0.6));
    d.text_size(px(size)).whitespace_nowrap().child(label.into())
}

/// `.tag.gold` / `.tag.dim`.
pub fn tag(gold: bool) -> Div {
    hbox(4.)
        .h(px(22.))
        .px(px(8.))
        .rounded(px(5.))
        .flex_none()
        .text_size(px(11.))
        .font_weight(W550)
        .whitespace_nowrap()
        .text_color(if gold { acc() } else { t2() })
        .bg(if gold { acc_a(0.12) } else { wa(0.06) })
}

/// `.thumb`: a 34px 6px-rounded tile with an icon (gold for earned/free things).
pub fn thumb(name: Icon, icon_size: f32, gold: bool, dim: bool) -> Div {
    let d = center().size(px(34.)).flex_none().rounded(px(6.)).border_1();
    let d = if gold {
        d.bg(gradient(0x3a3324, 0x1c1a15)).border_color(acc_a(0.18)).text_color(acc())
    } else {
        d.bg(gradient(0x2a2c31, 0x18191c)).border_color(wa(0.07)).text_color(if dim { wa(0.3) } else { wa(0.55) })
    };
    d.child(icon(name, icon_size))
}

/// `.sec`: a small section label.
pub fn sec(label: impl Into<SharedString>) -> Div {
    let d = hbox(7.).text_size(px(11.5)).font_weight(W500).text_color(t3());
    d.mt(px(16.)).mb(px(4.)).mx(px(10.)).child(label.into())
}

/// `.t1` / `.t2`: a primary and a secondary text line.
pub fn t1(title: impl IntoElement) -> Div {
    div().text_size(px(13.5)).font_weight(W500).child(title)
}
pub fn t2_line(sub: impl IntoElement) -> Div {
    div().text_size(px(12.)).text_color(t2()).mt(px(1.)).child(sub)
}
pub fn two_lines(title: impl IntoElement, sub: impl IntoElement) -> Div {
    vbox().min_w_0().child(t1(title)).child(t2_line(sub).truncate())
}

pub fn spacer() -> Div {
    div().flex_1()
}
