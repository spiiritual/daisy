//! The floating panels: an opaque, draggable, capped-height shell with internal scrolling, and the content of
//! Friends, Chat, Challenges, Rewards, Achievements, Settings and the game-triggered UNO friend picker.

use std::time::Duration;

use daisy_app::data::{fmt_thousands, AvatarTint, ChallengeTab, ChatEntry, Friend, Presence, RewardState, Sender, ThreadKind};
use daisy_app::state::{Corner, Panel, PinResult};
use gpui::{
    div, prelude::*, px, Animation, AnimationExt, AnyElement, Context, Div, Entity, Focusable, FontWeight, HighlightStyle,
    MouseButton, MouseDownEvent, SharedString, Stateful, StyledText, UnderlineStyle, Window,
};

use super::chrome::corner_icon;
use super::input::TextInput;
use super::theme::*;
use super::{measure, store, DragTarget, Overlay};

fn sid(prefix: &str, id: impl std::fmt::Display) -> SharedString {
    SharedString::from(format!("{prefix}-{id}"))
}

/// Name with the search match underlined in gold (`<mark>` in the prototype).
fn highlighted(name: &str, query: &str) -> AnyElement {
    let q = query.trim().to_lowercase();
    let lower = name.to_lowercase();
    match lower.find(&q).filter(|_| !q.is_empty() && lower.len() == name.len()) {
        Some(i) => StyledText::new(name.to_string())
            .with_highlights(vec![(
                i..i + q.len(),
                HighlightStyle {
                    color: Some(hex(0xffffff)),
                    font_weight: Some(FontWeight::SEMIBOLD),
                    underline: Some(UnderlineStyle { color: Some(acc_a(0.6)), thickness: px(1.), wavy: false }),
                    ..Default::default()
                },
            )])
            .into_any_element(),
        None => name.to_string().into_any_element(),
    }
}

/// `.row`: a 46px list row with hover background.
fn row(id: SharedString) -> Stateful<Div> {
    div()
        .id(id)
        .group("row")
        .min_h(px(46.))
        .flex()
        .items_center()
        .gap(px(11.))
        .px(px(10.))
        .rounded(px(6.))
        .hover(|s| s.bg(wa(0.05)))
}

impl Overlay {
    /// The open panels, back to front.
    pub(super) fn render_panels(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let front = self.ui.layout.front();
        let z = self.ui.layout.z.clone();
        z.into_iter()
            .map(|p| {
                let content = match p {
                    Panel::Friends => self.friends(window, cx),
                    Panel::Chat => self.chat(window, cx),
                    Panel::Challenges => self.challenges(cx),
                    Panel::Rewards => self.rewards(cx),
                    Panel::Achievements => self.achievements(cx),
                    Panel::Settings => self.settings(cx),
                    Panel::Picker => self.picker(window, cx),
                };
                self.card(p, front == Some(p), content, cx)
            })
            .collect()
    }

    /// The panel shell: position, opaque surface, ring + shadow, capped height, click-to-front, card-in motion.
    fn card(&mut self, p: Panel, front: bool, content: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let pos = self.ui.layout.position(p, self.vp);
        let max_h = p.max_height(self.vp.1);
        let gen = self.panel_gen.get(&p).copied().unwrap_or(0);
        div()
            .id(sid("card", p.label()))
            .occlude()
            .absolute()
            .left(px(pos.x))
            .top(px(pos.y))
            .w(px(p.width()))
            .max_h(px(max_h))
            .when(p == Panel::Chat, |d| d.h(px(max_h)))
            .rounded(px(10.))
            .bg(hex(CARD))
            .border_1()
            .border_color(wa(if front { 0.1 } else { 0.08 }))
            .shadow(if front { front_shadow() } else { surf_shadow() })
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if this.ui.layout.front() != Some(p) {
                        this.ui.layout.raise(p);
                        cx.notify();
                    }
                }),
            )
            .child(measure(&self.measured, cx.entity().downgrade(), store::panel(p)))
            .child(content)
            .with_animation(
                (sid("card-in", p.label()), gen as usize),
                Animation::new(Duration::from_millis(100)).with_easing(gpui::ease_out_quint()),
                move |el, d| el.opacity(d).top(px(pos.y + 4. * (1. - d))),
            )
            .into_any_element()
    }

    /// `.ch`: the drag-handle header row with the panel's ✕.
    fn header(&self, p: Panel, title: &str, extra: Vec<AnyElement>, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id(sid("ch", p.label()))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(8.))
            .pb(px(14.))
            .min_h(px(30.))
            .cursor_grab()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    this.start_drag(DragTarget::Panel(p), ev.position);
                    cx.notify();
                }),
            )
            .child(div().text_size(px(15.)).font_weight(W600).child(title.to_string()))
            .child(spacer())
            .children(extra)
            .child(self.close_btn(p, cx))
    }

    fn close_btn(&self, p: Panel, cx: &mut Context<Self>) -> impl IntoElement {
        icon_btn(sid("close", p.label()), Icon::X, 15., 28.).mr(px(-4.)).on_click(cx.listener(move |this, _, _, cx| {
            if p == Panel::Picker {
                this.finish_picker(false, cx);
            } else {
                this.close_panel(p, cx);
            }
        }))
    }

    /// The card's padded column (`padding: 18px 12px 12px`).
    fn column() -> Div {
        div().flex().flex_col().flex_1().min_h_0().pt(px(18.)).px(px(12.))
    }

    /// The scrolling part of a panel.
    fn scroll(id: &str) -> Stateful<Div> {
        div().id(SharedString::from(id.to_string())).flex().flex_col().flex_1().min_h_0().overflow_y_scroll().pb(px(12.))
    }

    /// `.foot`: full-width footer strip.
    fn foot() -> Div {
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(40.))
            .text_size(px(12.))
            .text_color(t3())
            .border_t_1()
            .border_color(hair())
            .px(px(22.))
    }

    /// `.field`: a 34px input pill with a leading icon.
    fn field(&self, lead: Icon, input: &Entity<TextInput>, trailing: Option<AnyElement>, window: &Window, cx: &Context<Self>) -> Div {
        let focused = input.read(cx).focus_handle(cx).is_focused(window);
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(9.))
            .h(px(34.))
            .mx(px(2.))
            .mb(px(8.))
            .pl(px(12.))
            .pr(px(5.))
            .rounded(px(6.))
            .bg(wa(0.045))
            .border_1()
            .border_color(if focused { wa(0.18) } else { gpui::transparent_black() })
            .text_size(px(13.))
            .text_color(t3())
            .child(icon(lead, 14.))
            .child(input.clone())
            .children(trailing)
    }

    fn invite_button(&self, friend_id: &str, cx: &mut Context<Self>) -> AnyElement {
        if self.ui.invite_pending(friend_id) {
            btn(sid("inviting", friend_id), Btn::Disabled)
                .h(px(26.))
                .px(px(11.))
                .text_size(px(12.))
                .child(spinner(11.))
                .child("Inviting")
                .into_any_element()
        } else if self.ui.invited.contains(friend_id) {
            btn(sid("invited", friend_id), Btn::Ok)
                .h(px(26.))
                .px(px(11.))
                .text_size(px(12.))
                .child(icon_w(Icon::Check, 12., 2.2))
                .child("Invited")
                .into_any_element()
        } else {
            let id = friend_id.to_string();
            btn(sid("invite", friend_id), Btn::Quiet)
                .h(px(26.))
                .px(px(11.))
                .text_size(px(12.))
                .child("Invite")
                .on_click(cx.listener(move |this, _, _, cx| this.invite_friend(&id, cx)))
                .into_any_element()
        }
    }

    // ===================================================================== Friends

    fn friend_row(&self, f: &Friend, query: &str, cx: &mut Context<Self>) -> AnyElement {
        let reachable = f.presence != Presence::Offline;
        let keep = self.ui.invited.contains(&f.id);
        let fid = f.id.clone();
        row(sid("fr", &f.id))
            .when(!reachable, |d| d.opacity(0.45))
            .child(avatar(&f.name, f.tint, 30., Some(f.presence), hex(0x1a1c1f), self.pic(&f.id)))
            .child(two_lines(highlighted(&f.name, query), f.status.clone()))
            .child(spacer())
            .when(reachable, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .when(!keep, |d| d.opacity(0.).group_hover("row", |s| s.opacity(1.)))
                        .child(icon_btn(sid("dm", &f.id), Icon::Chat, 14., 26.).on_click(cx.listener(
                            move |this, _, window, cx| this.open_thread_for(&fid, window, cx),
                        )))
                        .child(self.invite_button(&f.id, cx)),
                )
            })
            .into_any_element()
    }

    fn friends(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let query = self.inputs.friend_search.read(cx).text().to_string();
        let add_open = self.ui.add_open;
        let add_btn = btn("add-toggle", Btn::Quiet)
            .h(px(28.))
            .pl(px(8.))
            .pr(px(11.))
            .gap(px(5.))
            .text_size(px(12.))
            .when(add_open, |d| d.text_color(hex(0xffffff)).bg(wa(0.08)).border_color(wa(0.14)))
            .child(icon(Icon::Plus, 14.))
            .child("Add friend")
            .on_click(cx.listener(move |this, _, window, cx| this.set_add_open(!add_open, window, cx)));

        let add_field = add_open.then(|| {
            let send = btn("add-send", Btn::Soft)
                .h(px(26.))
                .text_size(px(12.))
                .child("Send")
                .on_click(cx.listener(|this, _, window, cx| this.submit_add_friend(window, cx)));
            self.field(Icon::Plus, &self.inputs.add_friend, Some(send.into_any_element()), window, cx)
                .with_animation("add-drop", Animation::new(Duration::from_millis(90)), |el, d| el.opacity(d))
        });

        let clear = (!query.is_empty()).then(|| {
            icon_btn("clear-search", Icon::X, 12., 24.)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.inputs.friend_search.update(cx, |i, cx| i.clear(cx));
                    let f = this.inputs.friend_search.read(cx).focus_handle(cx);
                    window.focus(&f, cx);
                }))
                .into_any_element()
        });
        let search = self.field(Icon::Search, &self.inputs.friend_search, clear, window, cx);

        // Pending squad invite.
        let invite = self.ui.data.invite.clone().and_then(|inv| {
            let f = self.ui.data.friend(&inv.from)?.clone();
            let acts: AnyElement = if inv.joining {
                tag(true).child(spinner(12.)).child("Joining squad…")
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .gap(px(6.))
                    .child(btn("accept-invite", Btn::White).child("Accept").on_click(cx.listener(|this, _, _, cx| this.accept_invite(cx))))
                    .child(btn("decline-invite", Btn::Quiet).child("Decline").on_click(cx.listener(|this, _, _, cx| this.decline_invite(cx))))
                    .into_any_element()
            };
            Some(
                div()
                    .flex_none()
                    .mx(px(2.))
                    .mb(px(4.))
                    .p(px(12.))
                    .rounded(px(8.))
                    .border_1()
                    .map(|d| {
                        if inv.joining {
                            d.bg(acc_a(0.06)).border_color(acc_a(0.35))
                        } else {
                            d.bg(wa(0.035)).border_color(hair())
                        }
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(11.))
                            .child(avatar(&f.name, f.tint, 32., None, hex(CARD), self.pic(&f.id)))
                            .child(two_lines(
                                div()
                                    .flex()
                                    .gap(px(4.))
                                    .child(f.name.clone())
                                    .child(div().text_color(t2()).font_weight(gpui::FontWeight::NORMAL).child("invited you")),
                                inv.detail.clone(),
                            )),
                    )
                    .child(div().mt(px(12.)).pl(px(43.)).child(acts)),
            )
        });

        // Friend requests (collapsible).
        let req_open = self.ui.requests_open;
        let requests = (!self.ui.data.requests.is_empty()).then(|| {
            let toggle = div()
                .id("req-toggle")
                .flex()
                .flex_none()
                .items_center()
                .gap(px(8.))
                .h(px(36.))
                .px(px(10.))
                .mt(px(6.))
                .rounded(px(6.))
                .text_size(px(12.5))
                .font_weight(W500)
                .text_color(wa(0.8))
                .cursor_pointer()
                .hover(|s| s.bg(wa(0.035)))
                .child(icon(if req_open { Icon::Down } else { Icon::Right }, 14.))
                .child("Friend requests")
                .child(count(self.ui.data.requests.len() as u32, true))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.ui.requests_open = !this.ui.requests_open;
                    cx.notify();
                }));
            let pending: Vec<bool> = self.ui.data.requests.iter().map(|r| self.ui.request_pending(&r.id)).collect();
            let rows = self.ui.data.requests.clone().into_iter().zip(pending).filter(|_| req_open).map(|(r, busy)| {
                let (a, b) = (r.id.clone(), r.id.clone());
                row(sid("req", &r.id))
                    .flex_none()
                    // Waiting for Ubisoft: dimmed (a second click is ignored).
                    .when(busy, |d| d.opacity(0.5))
                    .child(avatar(&r.name, r.tint, 30., None, hex(CARD), self.pic(&r.id)))
                    .child(two_lines(r.name.clone(), r.sub.clone()))
                    .child(spacer())
                    .child(
                        icon_btn(sid("req-decline", &r.id), Icon::X, 13., 26.)
                            .bg(wa(0.05))
                            .on_click(cx.listener(move |this, _, _, cx| this.decline_request(&a, cx))),
                    )
                    .child(
                        icon_btn(sid("req-accept", &r.id), Icon::Check, 13., 26.)
                            .bg(wa(0.05))
                            .text_color(hex(0xffffff))
                            .on_click(cx.listener(move |this, _, _, cx| this.accept_request(&b, cx))),
                    )
            });
            div().flex().flex_col().flex_none().child(toggle).children(rows)
        });

        let sent = self.ui.data.sent_requests.iter().map(|n| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(8.))
                .h(px(30.))
                .px(px(10.))
                .text_size(px(12.))
                .text_color(t2())
                .child(div().text_color(acc()).child(icon_w(Icon::Check, 13., 2.)))
                .child("Request sent to")
                .child(div().text_color(hex(0xffffff)).font_weight(W500).child(n.clone()))
        });

        // The scrolling list.
        let groups = self.ui.friend_groups(&query);
        let mut list: Vec<AnyElement> = Vec::new();
        for (label, friends) in groups.iter() {
            if friends.is_empty() {
                continue;
            }
            list.push(sec(format!("{label} · {}", friends.len())).into_any_element());
            for f in friends {
                list.push(self.friend_row(f, &query, cx));
            }
        }
        if list.is_empty() && !query.trim().is_empty() {
            list.push(
                div()
                    .flex()
                    .justify_center()
                    .my(px(24.))
                    .text_size(px(11.5))
                    .text_color(t3())
                    .child(format!("No friends match “{}”", query.trim()))
                    .into_any_element(),
            );
        }

        Self::column()
            .child(self.header(Panel::Friends, "Friends", vec![add_btn.into_any_element()], cx))
            .children(add_field)
            .child(search)
            .children(invite)
            .children(requests)
            .children(sent)
            .child(
                div()
                    .id("fr-list")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(96.))
                    .overflow_y_scroll()
                    .mx(px(-12.))
                    .px(px(12.))
                    .pb(px(12.))
                    .children(list),
            )
            .into_any_element()
    }

    // ===================================================================== Chat

    fn thread_avatar(&self, kind: &ThreadKind, size: f32, ring: gpui::Hsla) -> AnyElement {
        match kind {
            ThreadKind::Direct(fid) => match self.ui.data.friend(fid) {
                Some(f) => avatar(&f.name, f.tint, size, Some(f.presence), ring, self.pic(&f.id)).into_any_element(),
                None => avatar("?", AvatarTint::Steel, size, None, ring, self.pic(fid)).into_any_element(),
            },
            ThreadKind::Group(ids) => {
                let a = ids.first().and_then(|i| self.ui.data.friend(i));
                let b = ids.get(1).and_then(|i| self.ui.data.friend(i));
                let mini = |f: Option<&Friend>| {
                    f.map_or_else(|| avatar("?", AvatarTint::Steel, 22., None, ring, None), |f| avatar(&f.name, f.tint, 22., None, ring, self.pic(&f.id)))
                };
                div()
                    .relative()
                    .flex_none()
                    .size(px(32.))
                    .child(mini(a).absolute().left_0().top_0())
                    .child(div().absolute().right(px(-2.)).bottom(px(-2.)).p(px(2.)).rounded(px(6.)).bg(ring).child(mini(b)))
                    .into_any_element()
            }
        }
    }

    fn chat(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let active = self.ui.active_thread.clone();
        let convs = self.ui.data.threads.iter().map(|t| {
            let sel = t.id == active;
            let unread = t.unread > 0;
            let (preview, time) = match t.last_message() {
                Some((from, time, text)) => {
                    let who = match from {
                        Sender::Me => "You: ".to_string(),
                        Sender::Friend(id) if matches!(t.kind, ThreadKind::Group(_)) => {
                            self.ui.data.friend(id).map(|f| format!("{}: ", f.name)).unwrap_or_default()
                        }
                        Sender::Friend(_) => String::new(),
                    };
                    (format!("{who}{text}"), time.to_string())
                }
                None => (String::new(), String::new()),
            };
            let id = t.id.clone();
            let ring = if sel { hex(0x1d1f22) } else { hex(CARD) };
            div()
                .id(sid("conv", &t.id))
                .flex()
                .flex_none()
                .items_center()
                .gap(px(11.))
                .h(px(56.))
                .px(px(10.))
                .rounded(px(6.))
                .cursor_pointer()
                .map(|d| if sel { d.bg(wa(0.065)) } else { d.hover(|s| s.bg(wa(0.035))) })
                .child(self.thread_avatar(&t.kind, 32., ring))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .items_baseline()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .font_weight(if unread { W600 } else { W500 })
                                        .when(unread, |d| d.text_color(hex(0xffffff)))
                                        .truncate()
                                        .child(t.name.clone()),
                                )
                                .child(div().ml_auto().text_size(px(11.)).text_color(t3()).whitespace_nowrap().child(time)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .mt(px(2.))
                                .text_size(px(12.))
                                .text_color(if unread { wa(0.8) } else { t2() })
                                .child(div().flex_1().min_w_0().truncate().child(preview))
                                .when(unread, |d| d.child(div().size(px(7.)).flex_none().rounded_full().bg(acc()))),
                        ),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.select_thread(&id, window, cx)))
        });

        let conv_col = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(262.))
            .border_r_1()
            .border_color(hair())
            .pt(px(18.))
            .px(px(10.))
            .pb(px(10.))
            .child(
                div()
                    .id("ch-Chat")
                    .flex()
                    .items_center()
                    .px(px(8.))
                    .pb(px(12.))
                    .min_h(px(30.))
                    .cursor_grab()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            this.start_drag(DragTarget::Panel(Panel::Chat), ev.position);
                            cx.notify();
                        }),
                    )
                    .child(div().text_size(px(15.)).font_weight(W600).child("Chat")),
            )
            .child(div().id("conv-list").flex().flex_col().flex_1().min_h_0().overflow_y_scroll().children(convs));

        let Some(t) = self.ui.data.thread(&active).cloned() else {
            return div().flex().flex_1().child(conv_col).into_any_element();
        };
        let direct = match &t.kind {
            ThreadKind::Direct(fid) => self.ui.data.friend(fid).cloned(),
            ThreadKind::Group(_) => None,
        };
        let status = match (&direct, &t.kind) {
            (Some(f), _) => f.status.clone(),
            (None, ThreadKind::Group(ids)) => {
                let names: Vec<String> = ids.iter().filter_map(|i| self.ui.data.friend(i)).map(|f| f.name.clone()).collect();
                format!("{} and you", names.join(", "))
            }
            _ => String::new(),
        };
        let head_action: AnyElement = match (&direct, &t.kind) {
            (Some(f), _) => self.invite_button(&f.id, cx),
            (None, ThreadKind::Group(ids)) => tag(false).child(format!("{} members", ids.len() + 1)).into_any_element(),
            _ => div().into_any_element(),
        };
        let thread_head = div()
            .id("thh")
            .flex()
            .flex_none()
            .items_center()
            .gap(px(12.))
            .h(px(66.))
            .pl(px(20.))
            .pr(px(14.))
            .border_b_1()
            .border_color(hair())
            .cursor_grab()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    this.start_drag(DragTarget::Panel(Panel::Chat), ev.position);
                    cx.notify();
                }),
            )
            .child(self.thread_avatar(&t.kind, 34., hex(CARD)))
            .child(two_lines(t.name.clone(), status))
            .child(spacer())
            .child(head_action)
            .child(div().ml(px(-4.)).child(self.close_btn(Panel::Chat, cx)));

        // Messages.
        let mut msgs: Vec<AnyElement> = vec![div()
            .mt_auto()
            .flex()
            .items_center()
            .gap(px(12.))
            .text_size(px(11.))
            .text_color(t3())
            .child(div().flex_1().h(px(1.)).bg(hair()))
            .child("Today")
            .child(div().flex_1().h(px(1.)).bg(hair()))
            .into_any_element()];
        let me_name = self.ui.data.self_name.clone();
        let mut prev: Option<(Sender, String)> = None;
        for (i, e) in t.entries.iter().enumerate() {
            match e {
                ChatEntry::Invite { from, detail } => {
                    prev = None;
                    let Some(f) = self.ui.data.friend(from).cloned() else { continue };
                    let live = self.ui.data.invite.as_ref().is_some_and(|inv| inv.from == *from && !inv.joining);
                    msgs.push(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(12.))
                            .ml(px(39.))
                            .py(px(10.))
                            .px(px(12.))
                            .max_w(px(360.))
                            .rounded(px(8.))
                            .bg(wa(0.035))
                            .border_1()
                            .border_color(hair())
                            .child(avatar(&f.name, f.tint, 28., None, hex(CARD), self.pic(&f.id)))
                            .child(div().flex_1().child(two_lines("Squad invite", detail.clone())))
                            .child(if live {
                                btn(sid("ev-accept", i), Btn::White)
                                    .h(px(26.))
                                    .text_size(px(12.))
                                    .child("Accept")
                                    .on_click(cx.listener(|this, _, _, cx| this.accept_invite(cx)))
                                    .into_any_element()
                            } else {
                                tag(false).child("Expired").into_any_element()
                            })
                            .into_any_element(),
                    );
                }
                ChatEntry::Message { from, time, text } => {
                    let cont = prev.as_ref().is_some_and(|(s, t)| s == from && t == time);
                    let (name, tint, pic) = match from {
                        Sender::Me => (me_name.clone(), AvatarTint::Me, self.self_pic()),
                        Sender::Friend(id) => {
                            let (name, tint) = self.ui.data.friend(id).map_or(("?".into(), AvatarTint::Steel), |f| (f.name.clone(), f.tint));
                            (name, tint, self.pic(id))
                        }
                    };
                    msgs.push(
                        div()
                            .flex()
                            .gap(px(11.))
                            .when(cont, |d| d.mt(px(-12.)))
                            .child(if cont {
                                div().w(px(28.)).flex_none()
                            } else {
                                avatar(&name, tint, 28., None, hex(CARD), pic).mt(px(2.))
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .when(!cont, |d| {
                                        d.child(
                                            div()
                                                .flex()
                                                .items_baseline()
                                                .gap(px(7.))
                                                .text_size(px(12.5))
                                                .font_weight(W550)
                                                .child(name.clone())
                                                .child(div().text_size(px(11.5)).font_weight(gpui::FontWeight::NORMAL).text_color(t3()).child(time.clone())),
                                        )
                                    })
                                    .child(
                                        div()
                                            .mt(px(2.))
                                            .text_size(px(13.5))
                                            .line_height(gpui::relative(1.5))
                                            .text_color(wa(0.86))
                                            .child(text.clone()),
                                    ),
                            )
                            .into_any_element(),
                    );
                    prev = Some((from.clone(), time.clone()));
                }
            }
        }

        let has_text = !self.inputs.composer.read(cx).text().trim().is_empty();
        let composer_focused = self.inputs.composer.read(cx).focus_handle(cx).is_focused(window);
        let composer = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .mt(px(8.))
            .mx(px(14.))
            .mb(px(14.))
            .h(px(46.))
            .pl(px(14.))
            .pr(px(8.))
            .rounded(px(6.))
            .bg(wa(0.045))
            .border_1()
            .border_color(wa(if composer_focused { 0.2 } else { 0.08 }))
            .text_size(px(13.5))
            .child(self.inputs.composer.clone())
            .child(div().text_size(px(11.)).text_color(t3()).whitespace_nowrap().child("Enter to send"))
            .child(
                div()
                    .id("send")
                    .size(px(30.))
                    .flex_none()
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .map(|d| {
                        if has_text {
                            d.bg(hex(0xEDEDEF)).text_color(hex(0x111111)).cursor_pointer()
                        } else {
                            d.bg(wa(0.07)).text_color(t3())
                        }
                    })
                    .child(icon_w(Icon::Send, 14., 2.))
                    .on_click(cx.listener(|this, _, _, cx| this.send_message(cx))),
            );

        div()
            .flex()
            .flex_1()
            .min_h_0()
            .child(conv_col)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(thread_head)
                    .child(
                        div()
                            .id("msgs")
                            .track_scroll(&self.chat_scroll)
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .gap(px(14.))
                            .pt(px(16.))
                            .px(px(20.))
                            .pb(px(6.))
                            .children(msgs),
                    )
                    .child(composer),
            )
            .into_any_element()
    }

    // ===================================================================== Challenges

    fn challenges(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let ch = &self.ui.data.challenges;
        let tab = self.ui.challenge_tab;
        let game = self.ui.data.game_title.clone();
        let level_frac = if ch.xp_next == 0 { 1.0 } else { ch.xp as f32 / ch.xp_next as f32 };
        let level = div()
            .px(px(8.))
            .pb(px(2.))
            .flex_none()
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(8.))
                    .text_size(px(12.5))
                    .text_color(t2())
                    .child(div().text_size(px(26.)).font_weight(W600).text_color(fg_hi()).child(format!("Level {}", ch.level)))
                    .child(spacer())
                    .child(format!("{} / {} XP", fmt_thousands(ch.xp), fmt_thousands(ch.xp_next))),
            )
            .child(div().mt(px(12.)).child(progress(level_frac, acc())));

        let seg = div()
            .flex()
            .flex_none()
            .mt(px(18.))
            .mx(px(2.))
            .mb(px(6.))
            .p(px(3.))
            .rounded(px(6.))
            .bg(wa(0.04))
            .children(ChallengeTab::ALL.map(|t| {
                let a = t == tab;
                div()
                    .id(sid("chtab", t.label()))
                    .flex_1()
                    .h(px(28.))
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.5))
                    .font_weight(W500)
                    .cursor_pointer()
                    .map(|d| if a { d.bg(wa(0.09)).text_color(fg_hi()) } else { d.text_color(t2()).hover(|s| s.text_color(hex(0xffffff))) })
                    .child(t.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ui.challenge_tab = t;
                        cx.notify();
                    }))
            }));

        let items: Vec<AnyElement> = ch
            .tab(tab)
            .iter()
            .map(|c| {
                let done = c.done();
                let pinned = self.ui.pins.contains(&c.id);
                let id = c.id.clone();
                let right: AnyElement = if done {
                    tag(true).child(icon_w(Icon::Check, 11., 2.4)).child("Done").into_any_element()
                } else {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(div().text_size(px(12.)).text_color(t2()).child(format!("{} / {}", fmt_thousands(c.current), fmt_thousands(c.target))))
                        .child(
                            div()
                                .id(sid("pin", &c.id))
                                .size(px(26.))
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .map(|d| {
                                    if pinned {
                                        d.text_color(acc()).bg(acc_a(0.12))
                                    } else {
                                        d.text_color(wa(0.3)).hover(|s| s.text_color(hex(0xffffff)).bg(wa(0.06)))
                                    }
                                })
                                .child(icon(Icon::Pin, 13.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.ui.toggle_pin(&id) == PinResult::Full {
                                        tracing::debug!("pin limit reached");
                                    }
                                    cx.notify();
                                })),
                        )
                        .into_any_element()
                };
                let mut meta: Vec<AnyElement> = vec![div()
                    .text_color(t2())
                    .child(if done { format!("+{} XP earned", fmt_thousands(c.xp)) } else { format!("+{} XP", fmt_thousands(c.xp)) })
                    .into_any_element()];
                if pinned {
                    meta.push(div().child("·").into_any_element());
                    meta.push(div().text_color(acc()).child("Pinned to HUD").into_any_element());
                }
                if let Some(m) = &c.meta {
                    meta.push(div().child("·").into_any_element());
                    meta.push(div().child(m.clone()).into_any_element());
                }
                div()
                    .id(sid("cl", &c.id))
                    .flex_none()
                    .pt(px(11.))
                    .pb(px(11.))
                    .pl(px(10.))
                    .pr(px(8.))
                    .rounded(px(6.))
                    .hover(|s| s.bg(wa(0.035)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(13.5))
                                    .font_weight(W500)
                                    .when(done, |d| d.text_color(t2()))
                                    .child(c.title.clone()),
                            )
                            .child(right),
                    )
                    .child(div().mt(px(9.)).child(progress(c.fraction(), if pinned || done { acc() } else { wa(0.82) })))
                    .child(div().flex().items_center().gap(px(7.)).mt(px(7.)).text_size(px(11.5)).text_color(t3()).children(meta))
                    .into_any_element()
            })
            .collect();

        let mut extra = Vec::new();
        if let Some(g) = &game {
            extra.push(div().text_size(px(12.5)).text_color(t3()).child(g.clone()).into_any_element());
        }
        let footer = ch.footer(tab).to_string();
        let ends_short = ch.limited_ends_short.clone();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                Self::column()
                    .child(self.header(Panel::Challenges, "Challenges", extra, cx))
                    .child(
                        Self::scroll("ch-body")
                            .child(level)
                            .child(seg)
                            .when(tab == ChallengeTab::Limited, |d| d.child(sec(ends_short).mt(px(8.)).child(div())))
                            .children(items),
                    ),
            )
            .child(Self::foot().child(footer))
            .into_any_element()
    }

    // ===================================================================== Rewards

    fn rewards(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let units = self.ui.data.units;
        let rewards = self.ui.data.rewards.clone();
        let get_units = div()
            .id("get-units")
            .flex()
            .items_center()
            .gap(px(5.))
            .text_size(px(12.5))
            .text_color(t3())
            .cursor_pointer()
            .hover(|s| s.text_color(wa(0.8)))
            .child("Get Units")
            .child(icon(Icon::Ext, 12.))
            .on_click(cx.listener(|this, _, _, cx| this.open_store(cx)));

        let balance = div()
            .flex()
            .flex_none()
            .items_end()
            .gap(px(12.))
            .px(px(8.))
            .pt(px(2.))
            .pb(px(4.))
            .child(div().text_color(acc()).mb(px(6.)).child(icon_w(Icon::Units, 26., 1.5)))
            .child(div().text_size(px(30.)).font_weight(W600).line_height(gpui::relative(1.2)).child(fmt_thousands(units)))
            .child(div().text_size(px(13.)).text_color(t2()).mb(px(5.)).child("Ubisoft Units"));

        let rw_row = |id: &str| div().id(sid("rw", id)).flex().flex_none().items_center().gap(px(12.)).min_h(px(58.)).px(px(8.)).rounded(px(6.));

        let ready: Vec<AnyElement> = rewards
            .iter()
            .filter(|r| r.state == RewardState::Ready)
            .map(|r| {
                let id = r.id.clone();
                let action: AnyElement = if r.cost > units {
                    btn(sid("need", &r.id), Btn::Disabled).child(format!("Need {} more", fmt_thousands(r.cost - units))).into_any_element()
                } else {
                    btn(sid("claim", &r.id), if r.cost > 0 { Btn::Soft } else { Btn::White })
                        .child("Claim")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ui.claim(&id);
                            cx.notify();
                        }))
                        .into_any_element()
                };
                let sub: AnyElement = if r.cost > 0 {
                    div().flex().items_center().gap(px(4.)).child(icon(Icon::Units, 11.)).child(format!("{} Units", fmt_thousands(r.cost))).into_any_element()
                } else {
                    format!("{} · free", r.sub).into_any_element()
                };
                rw_row(&r.id)
                    .child(thumb(Icon::Gift, 16., r.cost == 0, false))
                    .child(div().flex_1().min_w_0().child(two_lines(r.title.clone(), sub)))
                    .child(action)
                    .into_any_element()
            })
            .collect();
        let claimed: Vec<AnyElement> = rewards
            .iter()
            .filter(|r| r.state == RewardState::Claimed)
            .map(|r| {
                rw_row(&r.id)
                    .child(thumb(Icon::Gift, 16., false, false))
                    .child(div().flex_1().min_w_0().text_color(t2()).child(two_lines(r.title.clone(), r.sub.clone())))
                    .child(tag(true).child(icon_w(Icon::Check, 11., 2.4)).child("Claimed"))
                    .into_any_element()
            })
            .collect();
        let locked: Vec<AnyElement> = rewards
            .iter()
            .filter_map(|r| match r.state {
                RewardState::Locked { level, needed } => Some((r, level, needed)),
                _ => None,
            })
            .map(|(r, level, needed)| {
                rw_row(&r.id)
                    .child(thumb(Icon::Lock, 15., false, true))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_size(px(13.5)).font_weight(W500).text_color(wa(0.6)).child(r.title.clone()))
                            .child(div().text_size(px(12.)).text_color(t2()).mt(px(1.)).child(r.sub.clone()))
                            .child(div().mt(px(8.)).child(progress(level as f32 / needed.max(1) as f32, wa(0.35)))),
                    )
                    .child(div().ml(px(14.)).text_size(px(11.5)).text_color(t2()).child(format!("{level} / {needed}")))
                    .into_any_element()
            })
            .collect();

        Self::column()
            .child(self.header(Panel::Rewards, "Rewards", vec![get_units.into_any_element()], cx))
            .child(
                Self::scroll("rw-body")
                    .child(balance)
                    .when(!ready.is_empty(), |d| d.child(sec("Ready to claim")).children(ready))
                    .when(!claimed.is_empty(), |d| d.child(sec("Claimed")).children(claimed))
                    .when(!locked.is_empty(), |d| d.child(sec("Locked")).children(locked))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .pt(px(10.))
                            .px(px(8.))
                            .pb(px(2.))
                            .text_size(px(11.5))
                            .text_color(t3())
                            .child(icon(Icon::Clock, 12.))
                            .child("Claimed items arrive in-game within a minute."),
                    ),
            )
            .into_any_element()
    }

    // ===================================================================== Achievements

    fn achievements(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let a = self.ui.data.achievements.clone();
        let pct = a.percent();
        let mut extra = Vec::new();
        if let Some(g) = &self.ui.data.game_title {
            extra.push(div().text_size(px(12.5)).text_color(t3()).child(g.clone()).into_any_element());
        }
        let ach_row = || div().flex().flex_none().items_center().gap(px(12.)).min_h(px(54.)).px(px(8.));
        Self::column()
            .child(self.header(Panel::Achievements, "Achievements", extra, cx))
            .child(
                Self::scroll("ac-body")
                    .child(
                        div()
                            .px(px(8.))
                            .flex_none()
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(8.))
                                    .child(div().text_size(px(26.)).font_weight(W600).child(format!("{pct}%")))
                                    .child(div().text_size(px(12.5)).text_color(t2()).child(format!("{} of {} unlocked", a.unlocked, a.total))),
                            )
                            .child(div().mt(px(12.)).child(progress(pct as f32 / 100.0, acc()))),
                    )
                    .child(sec("Recently unlocked").mt(px(20.)))
                    .children(a.recent.iter().take(4).map(|x| {
                        ach_row()
                            .child(thumb(Icon::Trophy, 16., true, false))
                            .child(two_lines(x.title.clone(), x.desc.clone()))
                            .child(div().ml_auto().text_size(px(11.5)).text_color(t3()).whitespace_nowrap().child(x.when.clone()))
                    }))
                    .child(sec("Locked"))
                    .children(a.locked.iter().take(2).map(|x| {
                        ach_row()
                            .child(thumb(Icon::Lock, 15., false, true))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(div().text_size(px(13.5)).font_weight(W500).text_color(wa(0.62)).child(x.title.clone()))
                                    .child(div().text_size(px(12.)).text_color(t2()).mt(px(1.)).child(x.desc.clone())),
                            )
                    }))
                    .when(a.hidden > 0, |d| {
                        d.child(
                            ach_row().child(thumb(Icon::EyeOff, 15., false, true)).child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(div().text_size(px(13.5)).font_weight(W500).text_color(wa(0.5)).child("Hidden achievement"))
                                    .child(div().text_size(px(12.)).text_color(t2()).mt(px(1.)).child(format!("Keep playing to reveal · {} more", a.hidden))),
                            ),
                        )
                    }),
            )
            .into_any_element()
    }

    // ===================================================================== Settings

    fn settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = self.ui.settings.clone();
        let capturing = self.ui.capturing_hotkey;
        let set_row = |id: &str, ico: Icon, label: &str| {
            div()
                .id(sid("set", id))
                .flex()
                .flex_none()
                .items_center()
                .gap(px(12.))
                .min_h(px(48.))
                .px(px(8.))
                .rounded(px(6.))
                .text_size(px(13.))
                .child(div().text_color(t2()).child(icon(ico, 16.)))
                .child(label.to_string())
                .child(spacer())
        };
        let toggle_row = |id: &str, ico: Icon, label: &str, on: bool| {
            set_row(id, ico, label).cursor_pointer().hover(|st| st.bg(wa(0.035))).child(switch(on))
        };

        let corners = div().flex().gap(px(2.)).p(px(2.)).rounded(px(6.)).bg(wa(0.05)).children(Corner::ALL.map(|c| {
            let a = c == s.corner;
            div()
                .id(sid("corner", c.label()))
                .w(px(30.))
                .h(px(24.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .map(|d| if a { d.bg(wa(0.1)).text_color(hex(0xffffff)) } else { d.text_color(t3()).hover(|st| st.text_color(wa(0.8))) })
                .child(corner_icon(c))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.ui.settings.corner != c {
                        this.ui.settings.corner = c;
                        if this.ui.toasts.is_empty() {
                            let t = daisy_app::state::Toast::new(daisy_app::state::ToastKind::Info, "Notifications appear here", c.label());
                            this.push_toast(t, true, cx);
                        }
                        cx.notify();
                    }
                }))
        }));

        let hotkey_cap: AnyElement = if capturing && self.ui.hotkey_hint.is_some() {
            // Refused a bare typing key: say why, keep listening.
            kb("Add Ctrl, Alt or Win", 20., 11.).bg(hexa(0xE0645A, 0.14)).text_color(hex(0xE0645A)).into_any_element()
        } else if capturing {
            kb("Listening…", 20., 11.)
                .bg(acc_a(0.14))
                .text_color(acc())
                .with_animation("hk-blink", Animation::new(Duration::from_millis(1000)).repeat(), |el, t| {
                    el.opacity(if t < 0.5 { 1.0 } else { 0.55 })
                })
                .into_any_element()
        } else {
            kb(s.hotkey.label(), 20., 11.).into_any_element()
        };
        let hotkey_row = set_row("hotkey", Icon::Keyboard, "Overlay hotkey")
            .child(hotkey_cap)
            .child(
                btn("rebind", Btn::Ghost)
                    .h(px(24.))
                    .px(px(6.))
                    .text_size(px(12.))
                    .child(if capturing { "Cancel" } else { "Change" })
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.ui.capturing_hotkey {
                            this.end_hotkey_capture(None, cx);
                        } else {
                            this.begin_hotkey_capture(cx);
                        }
                        window.focus(&this.focus, cx);
                        cx.notify();
                    })),
            );

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                Self::column().child(self.header(Panel::Settings, "Settings", vec![], cx)).child(
                    Self::scroll("se-body")
                        .child(sec("Overlay").mt(px(2.)))
                        .child(toggle_row("toasts", Icon::Bell, "Notification toasts", s.toasts).on_click(cx.listener(|this, _, _, cx| {
                            this.ui.settings.toasts = !this.ui.settings.toasts;
                            cx.notify();
                        })))
                        .child(set_row("corner", Icon::Corner, "Notification corner").child(corners))
                        .child(toggle_row("fps", Icon::Gauge, "FPS counter", s.fps).on_click(cx.listener(|this, _, _, cx| {
                            this.ui.settings.fps = !this.ui.settings.fps;
                            cx.notify();
                        })))
                        .child(toggle_row("hud", Icon::Pin, "Pinned challenges HUD", s.hud).on_click(cx.listener(|this, _, _, cx| {
                            this.ui.settings.hud = !this.ui.settings.hud;
                            cx.notify();
                        })))
                        .child(hotkey_row)
                        .child(
                            set_row("reset", Icon::Layers, "Reset panel layout").cursor_pointer().hover(|st| st.bg(wa(0.035))).on_click(
                                cx.listener(|this, _, _, cx| {
                                    let vp = this.vp;
                                    this.ui.layout.reset(vp);
                                    this.ui.hud_pos = None;
                                    cx.notify();
                                }),
                            ),
                        ),
                ),
            )
            .child(
                div()
                    .id("store-link")
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(10.))
                    .h(px(44.))
                    .px(px(20.))
                    .border_t_1()
                    .border_color(hair())
                    .text_size(px(13.))
                    .text_color(wa(0.75))
                    .cursor_pointer()
                    .hover(|st| st.text_color(hex(0xffffff)))
                    .child(icon(Icon::Bag, 15.))
                    .child("Open Ubisoft Store in browser")
                    .child(spacer())
                    .child(div().text_color(t3()).child(icon(Icon::Ext, 13.)))
                    .on_click(cx.listener(|this, _, _, cx| this.open_store(cx))),
            )
            .into_any_element()
    }

    // ===================================================================== UNO picker

    fn picker(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let q = self.inputs.picker_search.read(cx).text().trim().to_lowercase();
        let picks = self.ui.picks.clone();
        let max = self.ui.max_picks();
        // A single choice swaps on click, so it is never "full".
        let full = max > 1 && picks.len() >= max;
        let invites = self.ui.picker_invites();
        let sending = self.ui.picker_sending();
        let title = self.ui.picker_title();
        let badge = if self.ui.picker.as_ref().is_none_or(|p| p.product_id == daisy_app::state::UNO_PRODUCT_ID) { "UNO" } else { "GO" };
        let friends: Vec<Friend> =
            self.ui.data.friends.iter().filter(|f| q.is_empty() || f.name.to_lowercase().contains(&q)).cloned().collect();
        let pickable: std::collections::HashSet<String> =
            friends.iter().filter(|f| self.ui.can_pick(f)).map(|f| f.id.clone()).collect();
        let pick_row = |f: &Friend, cx: &mut Context<Self>| {
            let sel = picks.contains(&f.id);
            let can = pickable.contains(&f.id);
            let offline = f.presence == Presence::Offline;
            let dim = !can || (full && !sel);
            let id = f.id.clone();
            let sub = match (can, offline && invites) {
                (true, _) => f.status.clone(),
                (false, true) => "Offline · can’t receive invites".to_string(),
                (false, false) => "Can’t be picked here".to_string(),
            };
            row(sid("pick", &f.id))
                .flex_none()
                .when(sel, |d| d.bg(wa(0.04)))
                .when(dim, |d| d.opacity(0.45))
                .when(can && !sending, |d| {
                    d.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                        this.ui.toggle_pick(&id);
                        cx.notify();
                    }))
                })
                .child(
                    div()
                        .size(px(18.))
                        .flex_none()
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .map(|d| {
                            if sel {
                                d.bg(hex(0xEDEDEF)).text_color(hex(0x111111)).child(icon_w(Icon::Check, 12., 2.6))
                            } else {
                                d.border(px(1.5)).border_color(wa(0.22))
                            }
                        }),
                )
                .child(avatar(&f.name, f.tint, 30., Some(f.presence), hex(0x1a1c1f), self.pic(&f.id)))
                .child(two_lines(f.name.clone(), sub))
                .into_any_element()
        };
        let online: Vec<AnyElement> = friends.iter().filter(|f| pickable.contains(&f.id)).map(|f| pick_row(f, cx)).collect();
        let offline: Vec<AnyElement> = friends.iter().filter(|f| !pickable.contains(&f.id)).map(|f| pick_row(f, cx)).collect();
        let unavailable = if invites { "Offline" } else { "Unavailable" };
        let n = picks.len();
        let send_label = match (sending, invites, n) {
            (true, _, _) => "Sending…".to_string(),
            (false, true, 0) => "Send invites".to_string(),
            (false, true, n) => format!("Send invites ({n})"),
            (false, false, 0) => "Choose".to_string(),
            (false, false, n) if max > 1 => format!("Choose ({n})"),
            (false, false, _) => "Choose".to_string(),
        };
        let uno = div()
            .size(px(34.))
            .flex_none()
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(hex(0xffffff))
            .bg(gradient(0x4c3b3b, 0x271d1d))
            .border_1()
            .border_color(wa(0.08))
            .child(badge);

        let search = self.field(Icon::Search, &self.inputs.picker_search, None, window, cx);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                Self::column()
                    .child(
                        div()
                            .id("ch-picker")
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(12.))
                            .px(px(8.))
                            .pb(px(16.))
                            .min_h(px(30.))
                            .cursor_grab()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                                    this.start_drag(DragTarget::Panel(Panel::Picker), ev.position);
                                    cx.notify();
                                }),
                            )
                            .child(uno)
                            .child(div().text_size(px(15.)).font_weight(W600).child(title))
                            .child(spacer())
                            .child(self.close_btn(Panel::Picker, cx)),
                    )
                    .child(search)
                    .child(
                        Self::scroll("pk-list")
                            .when(!online.is_empty(), |d| d.child(sec("Available").mt(px(6.))).children(online))
                            .when(!offline.is_empty(), |d| d.child(sec(unavailable)).children(offline)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .p(px(12.))
                    .border_t_1()
                    .border_color(hair())
                    .bg(hex(CARD))
                    .child(spacer())
                    .child(btn("picker-cancel", Btn::Ghost).child("Cancel").on_click(cx.listener(|this, _, _, cx| this.finish_picker(false, cx))))
                    .child(if n > 0 && !sending {
                        btn("picker-send", Btn::White)
                            .child(send_label)
                            .on_click(cx.listener(|this, _, _, cx| this.finish_picker(true, cx)))
                            .into_any_element()
                    } else {
                        btn("picker-send", Btn::Disabled).child(send_label).into_any_element()
                    }),
            )
            .into_any_element()
    }
}
