//! Everything around the panels: the preview backdrop, the shade, the top pill bar, the presence popover, the FPS
//! pill, the pinned-challenges HUD and the toast stack.

use std::time::Duration;

use daisy_app::data::{AvatarTint, Presence};
use daisy_app::state::{self, Corner, Panel, Toast, ToastKind};
use gpui::{
    div, ease_out_quint, prelude::*, px, Animation, AnimationExt, AnyElement, BoxShadow, Context, Hsla, MouseButton,
    SharedString,
};

use super::theme::{self, *};
use super::{measure, store, DragTarget, Overlay};

/// A soft radial light centred at (`x`, `y`) (fractions of the viewport) with radius `r`: many concentric,
/// very faint discs, so the falloff reads as a smooth out-of-focus glow.
fn glow(x: f32, y: f32, color: Hsla, r: f32) -> gpui::Div {
    const STEPS: usize = 24;
    let mut step = color;
    step.a = color.a / STEPS as f32 * 1.6;
    div().absolute().left(gpui::relative(x)).top(gpui::relative(y)).children((0..STEPS).map(move |i| {
        // Radii shrink faster than linearly: denser rings near the centre, a long soft tail outwards.
        let t = 1.0 - i as f32 / STEPS as f32;
        let ri = (r * t * t.sqrt()).max(1.0);
        div().absolute().left(px(-ri)).top(px(-ri)).size(px(ri * 2.0)).rounded_full().bg(step)
    }))
}

fn block(left: f32, w: f32, h: f32, color: u32) -> gpui::Div {
    div()
        .absolute()
        .left(gpui::relative(left))
        .bottom(gpui::relative(0.47))
        .w(gpui::relative(w))
        .h(gpui::relative(h))
        .rounded_t(px(6.))
        .bg(hexa(color, 0.72))
}

/// `--preview` only: an out-of-focus game frame (dusky city, warm key light) like the prototype's backdrop.
pub fn backdrop() -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .overflow_hidden()
        .bg(hex(0x08080a))
        // Sky and floor.
        .child(div().absolute().left_0().top_0().w_full().h(gpui::relative(0.53)).bg(gpui::linear_gradient(
            180.,
            gpui::linear_color_stop(hex(0x0d121a), 0.),
            gpui::linear_color_stop(hex(0x24262a), 1.),
        )))
        .child(div().absolute().left_0().bottom_0().w_full().h(gpui::relative(0.47)).bg(gpui::linear_gradient(
            180.,
            gpui::linear_color_stop(hex(0x121112), 0.),
            gpui::linear_color_stop(hex(0x060607), 1.),
        )))
        // Key lights.
        .child(glow(0.70, 0.36, hexa(0xCD8248, 0.55), 560.))
        .child(glow(0.20, 0.22, hexa(0x4E6C94, 0.45), 520.))
        .child(glow(0.50, 0.52, hexa(0x968273, 0.18), 420.))
        .child(glow(0.70, 0.58, hexa(0xD28C50, 0.25), 300.))
        // Silhouettes.
        .child(block(0.0, 0.19, 0.33, 0x07090c))
        .child(block(0.18, 0.095, 0.23, 0x0a0d11))
        .child(block(0.295, 0.07, 0.39, 0x07090c))
        .child(block(0.375, 0.175, 0.19, 0x0c0f13))
        .child(block(0.565, 0.10, 0.28, 0x080a0d))
        .child(block(0.80, 0.26, 0.35, 0x07090c))
        // Window lights.
        .child(glow(0.70, 0.33, hexa(0xFFBE78, 0.6), 90.))
        .child(glow(0.04, 0.35, hexa(0xFFAA5A, 0.4), 22.))
        .child(glow(0.09, 0.39, hexa(0xFFAA5A, 0.35), 17.))
        .child(glow(0.59, 0.41, hexa(0xFFAA5A, 0.45), 20.))
        .child(glow(0.86, 0.31, hexa(0xFFAA5A, 0.38), 17.))
        .child(glow(0.33, 0.27, hexa(0x8CB4E6, 0.4), 40.))
        // Vignette: darken the top and bottom edges.
        .child(div().absolute().left_0().top_0().w_full().h(gpui::relative(0.25)).bg(gpui::linear_gradient(
            180.,
            gpui::linear_color_stop(ba(0.45), 0.),
            gpui::linear_color_stop(ba(0.), 1.),
        )))
        .child(div().absolute().left_0().bottom_0().w_full().h(gpui::relative(0.3)).bg(gpui::linear_gradient(
            0.,
            gpui::linear_color_stop(ba(0.55), 0.),
            gpui::linear_color_stop(ba(0.), 1.),
        )))
}

impl Overlay {
    /// The dim layer behind the panels; clicking it closes the overlay.
    pub(super) fn render_shade(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("shade")
            .absolute()
            .inset_0()
            .bg(gpui::linear_gradient(180., gpui::linear_color_stop(ba(0.42), 0.), gpui::linear_color_stop(ba(0.22), 1.)))
            .on_click(cx.listener(|this, _, _, cx| this.close(cx)))
    }

    fn tab(&self, p: Panel, icon_name: Icon, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.ui.layout.is_open(p);
        let extra: Option<AnyElement> = match p {
            Panel::Friends if self.ui.data.friends_badge() => Some(badge().into_any_element()),
            Panel::Chat if self.ui.data.unread_total() > 0 => Some(count(self.ui.data.unread_total(), false).into_any_element()),
            Panel::Rewards if self.ui.data.rewards_badge() => Some(badge().into_any_element()),
            _ => None,
        };
        div()
            .id(SharedString::from(format!("tab-{}", p.label())))
            .h(px(36.))
            .px(px(13.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .gap(px(7.))
            .text_size(px(13.))
            .font_weight(W500)
            .cursor_pointer()
            .map(|d| {
                if active {
                    d.bg(wa(0.085)).text_color(fg_hi())
                } else {
                    d.text_color(wa(0.5)).hover(|s| s.text_color(wa(0.85)).bg(wa(0.04)))
                }
            })
            .child(icon(icon_name, 15.))
            .child(p.label())
            .children(extra)
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_panel(p, cx)))
    }

    /// The top-centre floating bar (a crisp 10px-rounded rectangle).
    pub(super) fn render_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let me_name = self
            .model
            .session
            .as_ref()
            .map(|s| if s.display_name.is_empty() { s.username.clone() } else { s.display_name.clone() })
            .filter(|n| !n.is_empty())
            .or_else(|| Some(self.ui.data.self_name.clone()).filter(|n| !n.is_empty()))
            .unwrap_or_else(|| "Signed out".into());
        let tabs = [
            (Panel::Friends, Icon::Users),
            (Panel::Chat, Icon::Chat),
            (Panel::Challenges, Icon::Target),
            (Panel::Rewards, Icon::Gift),
            (Panel::Achievements, Icon::Trophy),
            (Panel::Settings, Icon::Gear),
        ];
        let popover = self.ui.popover;

        let bar = surf()
            .id("bar")
            .relative()
            .occlude()
            .h(px(50.))
            .rounded(px(10.))
            .flex()
            .items_center()
            .gap(px(2.))
            .pl(px(14.))
            .pr(px(7.))
            .whitespace_nowrap()
            .child(measure(&self.measured, view.clone(), store::bar))
            // Brand: the mark only, no wordmark.
            .child(div().flex().items_center().mr(px(12.)).child(mark(20.)))
            .children(tabs.map(|(p, i)| self.tab(p, i, cx)))
            .child(hairline_v(20.))
            .child(
                div()
                    .id("me")
                    .relative()
                    .h(px(36.))
                    .pl(px(4.))
                    .pr(px(10.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(12.5))
                    .font_weight(W500)
                    .cursor_pointer()
                    .bg(wa(if popover { 0.1 } else { 0.05 }))
                    .hover(|s| s.bg(wa(0.1)))
                    .child(measure(&self.measured, view, store::me_button))
                    .child(avatar(&me_name, AvatarTint::Me, 28., Some(self.ui.presence), hex(0x1a1b1e), self.self_pic()))
                    .child(me_name)
                    .child(div().text_color(wa(0.6)).child(icon(Icon::Down, 13.)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.ui.popover = !this.ui.popover;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("close-overlay")
                    .group("xbtn")
                    .relative()
                    .ml(px(4.))
                    .size(px(36.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(wa(0.5))
                    .cursor_pointer()
                    .hover(|s| s.bg(wa(0.07)).text_color(hex(0xffffff)))
                    .child(icon(Icon::X, 15.))
                    .child(
                        div()
                            .absolute()
                            .top(px(46.))
                            .right(px(-4.))
                            .h(px(28.))
                            .pl(px(10.))
                            .pr(px(6.))
                            .rounded(px(6.))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .whitespace_nowrap()
                            .text_size(px(12.))
                            .font_weight(W500)
                            .text_color(fg())
                            .bg(hex(POP))
                            .border_1()
                            .border_color(wa(0.1))
                            .shadow(vec![BoxShadow::new(px(0.), px(10.), ba(0.5)).blur_radius(px(28.))])
                            .opacity(0.)
                            .group_hover("xbtn", |s| s.opacity(1.))
                            .child("Close")
                            .child(kb("Esc", 18., 10.5)),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .with_animation(
                ("bar-settle", self.open_gen),
                Animation::new(Duration::from_millis(110)).with_easing(ease_out_quint()),
                |el, d| el.top(px(-4. * (1. - d))),
            );

        div().absolute().top(px(30.)).left_0().w_full().flex().justify_center().child(bar)
    }

    /// The 4-option presence popover under the account pill (plus an invisible click-catcher behind it).
    pub(super) fn render_popover(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let me = self.measured.borrow().me_button.unwrap_or(state::Rect::new(self.vp.0 / 2.0 + 300.0, 33.0, 140.0, 36.0));
        let left = if me.x + 236.0 > self.vp.0 - 12.0 { self.vp.0 - 248.0 } else { me.x };
        let top = me.bottom() + 14.0;
        let current = self.ui.presence;
        let items = Presence::SELF_OPTIONS.map(|p| {
            let sel = p == current;
            let dot = match p {
                Presence::Invisible => div().size(px(8.)).rounded_full().border(px(1.5)).border_color(hex(0x8a8d93)),
                _ => presence_dot(p, 8., gpui::transparent_black(), 0.),
            };
            div()
                .id(SharedString::from(format!("pres-{}", p.label())))
                .h(px(34.))
                .px(px(10.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .gap(px(10.))
                .text_size(px(13.))
                .text_color(wa(0.86))
                .cursor_pointer()
                .when(sel, |d| d.bg(wa(0.07)))
                .hover(|s| s.bg(wa(0.06)))
                .child(dot)
                .child(p.label())
                .when_some(p.hint(), |d, h| d.child(div().ml_auto().text_size(px(11.5)).text_color(t3()).child(h)))
                .when(sel, |d| {
                    d.child(
                        div()
                            .map(|d| if p.hint().is_some() { d.ml(px(8.)) } else { d.ml_auto() })
                            .text_color(hex(0xffffff))
                            .child(icon(Icon::Check, 14.)),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| this.set_presence(p, cx)))
        });

        div()
            .absolute()
            .inset_0()
            .child(
                div()
                    .id("pop-catcher")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.ui.popover = false;
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .id("popover")
                    .occlude()
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(236.))
                    .p(px(6.))
                    .rounded(px(6.))
                    .bg(hex(POP))
                    .border_1()
                    .border_color(wa(0.1))
                    .shadow(pop_shadow())
                    .flex()
                    .flex_col()
                    .children(items)
                    .with_animation(
                        "pop-in",
                        Animation::new(Duration::from_millis(90)),
                        move |el, d| el.opacity(d).top(px(top - 3. * (1. - d))),
                    ),
            )
    }

    pub(super) fn render_fps(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let fps = self.ui.data.fps.unwrap_or_default();
        surf()
            .absolute()
            .left(px(20.))
            .top(px(20.))
            .h(px(28.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .gap(px(7.))
            .px(px(11.))
            .text_size(px(12.))
            .font_weight(W550)
            .child(measure(&self.measured, cx.entity().downgrade(), store::fps))
            .child(div().size(px(6.)).rounded_full().bg(hex(ONLINE)))
            .child(fps.to_string())
            .child(div().text_color(t3()).font_weight(W450).child("FPS"))
    }

    /// Pinned challenges HUD: visible open or closed; draggable by its header while the overlay is open.
    pub(super) fn render_hud(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pos = self.ui.hud_position(self.vp);
        let open = self.model.open;
        let items = self.ui.pinned().into_iter().map(|c| {
            div()
                .py(px(6.))
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap(px(8.))
                        .text_size(px(12.5))
                        .font_weight(W500)
                        .child(div().flex_1().truncate().child(c.title.clone()))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(t2())
                                .font_weight(W450)
                                .child(format!("{} / {}", daisy_app::data::fmt_thousands(c.current), daisy_app::data::fmt_thousands(c.target))),
                        ),
                )
                .child(div().mt(px(6.)).child(progress(c.fraction(), acc())))
        });
        surf()
            .id("hud")
            .when(open, |d| d.occlude())
            .absolute()
            .left(px(pos.x))
            .top(px(pos.y))
            .w(px(state::HUD_W))
            .rounded(px(10.))
            .py(px(12.))
            .px(px(14.))
            .child(measure(&self.measured, cx.entity().downgrade(), store::hud))
            .child(
                div()
                    .id("hud-h")
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .mb(px(8.))
                    .text_size(px(11.))
                    .font_weight(W500)
                    .text_color(t3())
                    .when(open, |d| d.cursor_grab())
                    .child(div().text_color(acc()).child(icon(Icon::Pin, 12.)))
                    .child("Pinned challenges")
                    .child(spacer())
                    .when(open, |d| d.child("drag to move"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                            if this.model.open {
                                this.start_drag(DragTarget::Hud, ev.position);
                                cx.notify();
                            }
                        }),
                    ),
            )
            .children(items)
    }

    fn toast_body(&self, t: &Toast) -> AnyElement {
        let friend = t.friend.as_deref().and_then(|id| self.ui.data.friend(id));
        // The toast's profile picture even if they aren't (yet) in our friends list (e.g. an invite).
        let pic = t.friend.as_deref().and_then(|id| self.pic(id));
        let ring = hex(0x131416);
        if t.mini {
            let (name, tint, pres) = friend.map_or((t.title.as_str(), AvatarTint::Steel, Presence::Online), |f| (f.name.as_str(), f.tint, f.presence));
            return div()
                .flex()
                .items_center()
                .gap(px(9.))
                .text_size(px(12.5))
                .child(avatar(name, tint, 28., Some(pres), ring, pic))
                .child(div().font_weight(W550).child(name.to_string()))
                .child(div().text_color(t2()).child(t.sub.clone()))
                .into_any_element();
        }
        let lead: AnyElement = match (t.kind, friend) {
            (ToastKind::Invite | ToastKind::Chat, Some(f)) => avatar(&f.name, f.tint, 32., None, ring, pic).into_any_element(),
            // An invite from someone not in our list: their picture if we have it, else their initial.
            (ToastKind::Invite | ToastKind::Chat, None) if t.friend.is_some() => {
                avatar(&t.title, AvatarTint::for_name(t.friend.as_deref().unwrap_or_default()), 32., None, ring, pic).into_any_element()
            }
            (ToastKind::Achievement, _) => thumb(Icon::Trophy, 15., true, false).size(px(32.)).into_any_element(),
            _ => thumb(Icon::Check, 15., true, false).size(px(32.)).into_any_element(),
        };
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .w_full()
            .child(lead)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_size(px(13.5)).font_weight(W500).child(t.title.clone()))
                    .child(div().text_size(px(12.)).text_color(t2()).mt(px(1.)).truncate().child(t.sub.clone())),
            )
            .when(t.kind == ToastKind::Invite, |d| d.child(kb(self.ui.settings.hotkey.label(), 20., 11.)))
            .into_any_element()
    }

    /// The toast stack in the chosen corner, nudged clear of the HUD, FPS pill and (when open) the bar.
    pub(super) fn render_toasts(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let corner = self.ui.settings.corner;
        let place = state::place_toasts(corner, self.vp, &self.toast_obstacles());
        let dx = if corner.is_left() { -8. } else { 8. };
        let mut toasts: Vec<AnyElement> = self
            .ui
            .toasts
            .iter()
            .map(|t| {
                let id = t.id;
                let life = t.life;
                let elapsed = t.born.elapsed().min(life);
                let remaining = 1.0 - elapsed.as_secs_f32() / life.as_secs_f32().max(0.001);
                let el = surf()
                    .id(("toast", id as usize))
                    .relative()
                    .overflow_hidden()
                    .cursor_pointer()
                    .map(|d| {
                        if t.mini {
                            d.h(px(38.)).pl(px(5.)).pr(px(14.)).rounded(px(8.)).flex().items_center()
                        } else {
                            d.w(px(state::TOAST_W)).py(px(12.)).px(px(14.)).rounded(px(8.)).flex().items_center()
                        }
                    })
                    .child(self.toast_body(t))
                    .when(!t.mini, |d| {
                        d.child(
                            div()
                                .absolute()
                                .left(px(14.))
                                .right(px(14.))
                                .bottom_0()
                                .h(px(2.))
                                .rounded(px(2.))
                                .bg(wa(0.06))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .rounded(px(2.))
                                        .bg(wa(0.4))
                                        .w(gpui::relative(remaining))
                                        .with_animation(
                                            ("toast-life", id as usize),
                                            Animation::new(life.saturating_sub(elapsed).max(Duration::from_millis(1))),
                                            move |el, d| el.w(gpui::relative(remaining * (1. - d))),
                                        ),
                                ),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.click_toast(id, cx)))
                    .with_animation(
                        ("toast-in", id as usize),
                        Animation::new(Duration::from_millis(140)).with_easing(ease_out_quint()),
                        move |el, d| el.opacity(d).left(px(dx * (1. - d))),
                    );
                el.into_any_element()
            })
            .collect();
        if corner.is_top() {
            toasts.reverse(); // newest nearest the corner
        }
        div()
            .absolute()
            .flex()
            .flex_col()
            .gap(px(10.))
            .map(|d| if corner.is_left() { d.left(px(place.inset)).items_start() } else { d.right(px(place.inset)).items_end() })
            .map(|d| if corner.is_top() { d.top(px(place.offset)) } else { d.bottom(px(place.offset)) })
            .children(toasts)
    }
}

/// Settings → Notification corner selector glyph for `c`.
pub fn corner_icon(c: Corner) -> impl IntoElement {
    theme::corner_glyph(c.is_top(), c.is_left())
}
