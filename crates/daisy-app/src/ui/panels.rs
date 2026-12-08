//! The floating panels: an opaque, draggable, capped-height shell with internal scrolling, and the content of
//! Friends, Chat, Challenges, Rewards, Achievements, Settings and the game-triggered UNO friend picker.

use std::collections::HashSet;
use std::time::Duration;

use daisy_app::data::{fmt_thousands, AvatarTint, ChallengeTab, ChatEntry, Friend, Presence, RewardState, Sender, ThreadKind};
use daisy_app::state::{Corner, Panel, PinResult, Settings, Toast, ToastKind, UNO_PRODUCT_ID};
use gpui::{
    div, prelude::*, px, relative, Animation, AnimationExt, AnyElement, Context, Div, ElementId, Entity, Focusable,
    FontWeight, HighlightStyle, Hsla, MouseButton, MouseDownEvent, SharedString, Stateful, StyledText, UnderlineStyle,
    Window,
};

use super::input::TextInput;
use super::theme::*;
use super::{measure, store, DragTarget, Overlay, STORE_URL};

fn sid(prefix: &str, id: impl std::fmt::Display) -> SharedString {
    SharedString::from(format!("{prefix}-{id}"))
}

/// Name with the search match underlined in gold (`<mark>` in the prototype).
fn highlighted(name: &str, query: &str) -> AnyElement {
    let q = query.trim().to_lowercase();
    let lower = name.to_lowercase();
    let Some(i) = lower.find(&q).filter(|_| !q.is_empty() && lower.len() == name.len()) else {
        return name.to_string().into_any_element();
    };
    let mark = HighlightStyle {
        color: Some(hex(0xffffff)),
        font_weight: Some(FontWeight::SEMIBOLD),
        underline: Some(UnderlineStyle { color: Some(acc_a(0.6)), thickness: px(1.), wavy: false }),
        ..Default::default()
    };
    StyledText::new(name.to_string()).with_highlights(vec![(i..i + q.len(), mark)]).into_any_element()
}

/// `.row`: a 46px list row with hover background.
fn row(id: SharedString) -> Stateful<Div> {
    hbox(11.).id(id).group("row").min_h(px(46.)).px(px(10.)).rounded(px(6.)).hover(|s| s.bg(wa(0.05)))
}

/// A panel title.
fn title(text: impl Into<SharedString>) -> Div {
    div().text_size(px(15.)).font_weight(W600).child(text.into())
}

/// `items` under a section label, or nothing when there are none.
fn section(label: Div, items: Vec<AnyElement>) -> Vec<AnyElement> {
    if items.is_empty() {
        return items;
    }
    std::iter::once(label.into_any_element()).chain(items).collect()
}

/// A greyed-out title over a secondary line (locked / hidden things).
fn dim_lines(title: impl IntoElement, sub: impl IntoElement, color: Hsla) -> Div {
    vbox().child(t1(title).text_color(color)).child(t2_line(sub))
}

/// A big figure and its detail over a gold progress bar (Challenges level, Achievements completion).
fn stat_head(big: String, color: Hsla, spread: bool, detail: String, fraction: f32) -> Div {
    let line = div().flex().items_baseline().gap(px(8.)).text_size(px(12.5)).text_color(t2());
    let line = line.child(div().text_size(px(26.)).font_weight(W600).text_color(color).child(big));
    div()
        .px(px(8.))
        .flex_none()
        .child(line.when(spread, |d| d.child(spacer())).child(detail))
        .child(div().mt(px(12.)).child(progress(fraction, acc())))
}

/// The card's padded column (`padding: 18px 12px 12px`).
fn column() -> Div {
    vbox().flex_1().min_h_0().pt(px(18.)).px(px(12.))
}

/// The scrolling part of a panel.
fn scroll(id: &'static str) -> Stateful<Div> {
    vbox().id(id).flex_1().min_h_0().overflow_y_scroll().pb(px(12.))
}

/// A panel body with a full-width footer strip under it.
fn with_foot(body: Div, foot: impl IntoElement) -> AnyElement {
    vbox().flex_1().min_h_0().child(body).child(foot).into_any_element()
}

/// `.foot`: full-width footer strip.
fn foot() -> Div {
    let d = div().flex().flex_none().items_center().h(px(40.)).text_size(px(12.)).text_color(t3());
    d.border_t_1().border_color(hair()).px(px(22.))
}

/// A Settings row: icon, label, then whatever is added.
fn set_row(id: &str, ico: Icon, label: &str) -> Stateful<Div> {
    hbox(12.)
        .id(sid("set", id))
        .flex_none()
        .min_h(px(48.))
        .px(px(8.))
        .rounded(px(6.))
        .text_size(px(13.))
        .child(div().text_color(t2()).child(icon(ico, 16.)))
        .child(label.to_string())
        .child(spacer())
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
        vbox()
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
            .shadow(card_shadow(front))
            .overflow_hidden()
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

    /// A row that drags panel `p` around.
    fn handle(&self, id: impl Into<ElementId>, p: Panel, cx: &Context<Self>) -> Stateful<Div> {
        let drag = cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
            this.start_drag(DragTarget::Panel(p), ev.position);
            cx.notify();
        });
        div().id(id).flex().flex_none().items_center().cursor_grab().on_mouse_down(MouseButton::Left, drag)
    }

    /// `.ch`: the drag-handle header row with the panel's ✕.
    fn header(&self, p: Panel, text: &str, extra: Option<AnyElement>, cx: &Context<Self>) -> Stateful<Div> {
        let close = self.close_btn(p, cx);
        let d = self.handle(sid("ch", p.label()), p, cx).gap(px(8.)).px(px(8.)).pb(px(14.)).min_h(px(30.));
        d.child(title(text.to_string())).child(spacer()).children(extra).child(close)
    }

    fn close_btn(&self, p: Panel, cx: &Context<Self>) -> Stateful<Div> {
        icon_btn(sid("close", p.label()), Icon::X, 15., 28.).mr(px(-4.)).on_click(cx.listener(move |this, _, _, cx| {
            if p == Panel::Picker {
                this.finish_picker(false, cx);
            } else {
                this.ui.layout.close_panel(p);
                cx.notify();
            }
        }))
    }

    /// The current game's title, shown in a panel header.
    fn game_label(&self) -> Option<AnyElement> {
        let game = self.ui.data.game_title.clone()?;
        Some(div().text_size(px(12.5)).text_color(t3()).child(game).into_any_element())
    }

    /// `.field`: a 34px input pill with a leading icon.
    fn field(&self, lead: Icon, input: &Entity<TextInput>, trailing: Option<AnyElement>, window: &Window, cx: &Context<Self>) -> Div {
        let focused = input.read(cx).focus_handle(cx).is_focused(window);
        hbox(9.)
            .flex_none()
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

    fn invite_button(&self, friend_id: &str, cx: &Context<Self>) -> Stateful<Div> {
        let small = |b: Stateful<Div>| b.h(px(26.)).px(px(11.)).text_size(px(12.));
        if self.ui.invite_pending(friend_id) {
            small(btn(sid("inviting", friend_id), Btn::Disabled)).child(spinner(11.)).child("Inviting")
        } else if self.ui.invited.contains(friend_id) {
            small(btn(sid("invited", friend_id), Btn::Ok)).child(icon_w(Icon::Check, 12., 2.2)).child("Invited")
        } else {
            let id = friend_id.to_string();
            small(btn(sid("invite", friend_id), Btn::Quiet))
                .child("Invite")
                .on_click(cx.listener(move |this, _, _, cx| this.act(|ui| ui.invite_friend(&id), cx)))
        }
    }

    // ===================================================================== Friends

    fn friend_row(&self, f: &Friend, query: &str, cx: &mut Context<Self>) -> AnyElement {
        let reachable = f.presence != Presence::Offline;
        let keep = self.ui.invited.contains(&f.id);
        let fid = f.id.clone();
        let dm = self.ui.has_panel(Panel::Chat).then(|| {
            icon_btn(sid("dm", &f.id), Icon::Chat, 14., 26.)
                .on_click(cx.listener(move |this, _, window, cx| this.open_thread_for(&fid, window, cx)))
        });
        row(sid("fr", &f.id))
            .when(!reachable, |d| d.opacity(0.45))
            .child(avatar(&f.name, f.tint, 30., Some(f.presence), hex(0x1a1c1f), self.pic(&f.id)))
            .child(two_lines(highlighted(&f.name, query), f.status.clone()))
            .child(spacer())
            .when(reachable, |d| {
                d.child(
                    hbox(6.)
                        .when(!keep, |d| d.opacity(0.).group_hover("row", |s| s.opacity(1.)))
                        .children(dm)
                        .child(self.invite_button(&f.id, cx)),
                )
            })
            .into_any_element()
    }

    fn friends(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let query = self.inputs.friend_search.read(cx).text().to_string();
        let add_open = self.ui.add_open;
        let add_btn = btn("add-toggle", Btn::Quiet)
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
        let invite = self.ui.data.invite.clone().map(|inv| {
            // Not a friend (yet): the name the invite came with.
            let (name, tint) = match self.ui.data.friend(&inv.from) {
                Some(f) => (f.name.clone(), f.tint),
                None => (inv.from_name.clone(), AvatarTint::for_name(&inv.from)),
            };
            let acts = if inv.joining {
                tag(true).child(spinner(12.)).child("Joining squad…")
            } else {
                let accept = btn("accept-invite", Btn::White).child("Accept");
                let decline = btn("decline-invite", Btn::Quiet).child("Decline");
                div()
                    .flex()
                    .gap(px(6.))
                    .child(accept.on_click(cx.listener(|this, _, _, cx| this.accept_invite(cx))))
                    .child(decline.on_click(cx.listener(|this, _, _, cx| this.decline_invite(cx))))
            };
            let who = div()
                .flex()
                .gap(px(4.))
                .child(name.clone())
                .child(div().text_color(t2()).font_weight(FontWeight::NORMAL).child("invited you"));
            let (bg, ring) = if inv.joining { (acc_a(0.06), acc_a(0.35)) } else { (wa(0.035), hair()) };
            let card = div().flex_none().mx(px(2.)).mb(px(4.)).p(px(12.)).rounded(px(8.)).border_1().bg(bg).border_color(ring);
            let head = hbox(11.).child(avatar(&name, tint, 32., None, hex(CARD), self.pic(&inv.from)));
            card.child(head.child(two_lines(who, inv.detail.clone()))).child(div().mt(px(12.)).pl(px(43.)).child(acts))
        });

        // Friend requests (collapsible).
        let req_open = self.ui.requests_open;
        let requests = (!self.ui.data.requests.is_empty()).then(|| {
            let toggle = hbox(8.)
                .id("req-toggle")
                .flex_none()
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
            let rows = self.ui.data.requests.iter().filter(|_| req_open).map(|r| {
                let (a, b) = (r.id.clone(), r.id.clone());
                let decline = icon_btn(sid("req-decline", &r.id), Icon::X, 13., 26.).bg(wa(0.05));
                let accept = icon_btn(sid("req-accept", &r.id), Icon::Check, 13., 26.).bg(wa(0.05)).text_color(hex(0xffffff));
                row(sid("req", &r.id))
                    .flex_none()
                    // Waiting for Ubisoft: dimmed (a second click is ignored).
                    .when(self.ui.request_pending(&r.id), |d| d.opacity(0.5))
                    .child(avatar(&r.name, r.tint, 30., None, hex(CARD), self.pic(&r.id)))
                    .child(two_lines(r.name.clone(), r.sub.clone()))
                    .child(spacer())
                    .child(decline.on_click(cx.listener(move |this, _, _, cx| this.act(|ui| ui.decline_request(&a), cx))))
                    .child(accept.on_click(cx.listener(move |this, _, _, cx| this.act(|ui| ui.accept_request(&b), cx))))
            });
            vbox().flex_none().child(toggle).children(rows)
        });

        let sent = self.ui.data.sent_requests.iter().map(|n| {
            hbox(8.)
                .flex_none()
                .h(px(30.))
                .px(px(10.))
                .text_size(px(12.))
                .text_color(t2())
                .child(div().text_color(acc()).child(icon_w(Icon::Check, 13., 2.)))
                .child("Request sent to")
                .child(div().text_color(hex(0xffffff)).font_weight(W500).child(n.clone()))
        });

        // The scrolling list.
        let mut items = Vec::new();
        for (label, friends) in self.ui.friend_groups(&query).iter() {
            let rows = friends.iter().map(|f| self.friend_row(f, &query, cx)).collect();
            items.extend(section(sec(format!("{label} · {}", friends.len())), rows));
        }
        if items.is_empty() && !query.trim().is_empty() {
            let none = div().flex().justify_center().my(px(24.)).text_size(px(11.5)).text_color(t3());
            items.push(none.child(format!("No friends match “{}”", query.trim())).into_any_element());
        }
        let list = vbox().id("fr-list").flex_1().min_h(px(96.)).overflow_y_scroll().mx(px(-12.)).px(px(12.)).pb(px(12.));

        column()
            .child(self.header(Panel::Friends, "Friends", Some(add_btn.into_any_element()), cx))
            .children(add_field)
            .child(search)
            .children(invite)
            .children(requests)
            .children(sent)
            .child(list.children(items))
            .into_any_element()
    }

    // ===================================================================== Chat

    fn thread_avatar(&self, kind: &ThreadKind, size: f32, ring: Hsla) -> Div {
        let person = |id: &str, size, presence: bool| match self.ui.data.friend(id) {
            Some(f) => avatar(&f.name, f.tint, size, presence.then_some(f.presence), ring, self.pic(&f.id)),
            None => avatar("?", AvatarTint::Steel, size, None, ring, self.pic(id)),
        };
        match kind {
            ThreadKind::Direct(fid) => person(fid, size, true),
            ThreadKind::Group(ids) => {
                let mini = |i: usize| match ids.get(i) {
                    Some(id) if self.ui.data.friend(id).is_some() => person(id, 22., false),
                    _ => avatar("?", AvatarTint::Steel, 22., None, ring, None),
                };
                div()
                    .relative()
                    .flex_none()
                    .size(px(32.))
                    .child(mini(0).absolute().left_0().top_0())
                    .child(div().absolute().right(px(-2.)).bottom(px(-2.)).p(px(2.)).rounded(px(6.)).bg(ring).child(mini(1)))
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
            let name = div()
                .text_size(px(13.5))
                .font_weight(if unread { W600 } else { W500 })
                .when(unread, |d| d.text_color(hex(0xffffff)))
                .truncate()
                .child(t.name.clone());
            let top = div().flex().items_baseline().gap(px(8.)).child(name).child(
                div().ml_auto().text_size(px(11.)).text_color(t3()).whitespace_nowrap().child(time),
            );
            let bottom = hbox(8.)
                .mt(px(2.))
                .text_size(px(12.))
                .text_color(if unread { wa(0.8) } else { t2() })
                .child(div().flex_1().min_w_0().truncate().child(preview))
                .when(unread, |d| d.child(div().size(px(7.)).flex_none().rounded_full().bg(acc())));
            hbox(11.)
                .id(sid("conv", &t.id))
                .flex_none()
                .h(px(56.))
                .px(px(10.))
                .rounded(px(6.))
                .cursor_pointer()
                .map(|d| if sel { d.bg(wa(0.065)) } else { d.hover(|s| s.bg(wa(0.035))) })
                .child(self.thread_avatar(&t.kind, 32., if sel { hex(0x1d1f22) } else { hex(CARD) }))
                .child(vbox().flex_1().min_w_0().child(top).child(bottom))
                .on_click(cx.listener(move |this, _, window, cx| this.select_thread(&id, window, cx)))
        });

        let conv_col = vbox()
            .flex_none()
            .w(px(262.))
            .border_r_1()
            .border_color(hair())
            .pt(px(18.))
            .px(px(10.))
            .pb(px(10.))
            .child(self.handle("ch-Chat", Panel::Chat, cx).px(px(8.)).pb(px(12.)).min_h(px(30.)).child(title("Chat")))
            .child(vbox().id("conv-list").flex_1().min_h_0().overflow_y_scroll().children(convs));

        let Some(t) = self.ui.data.thread(&active).cloned() else {
            return div().flex().flex_1().child(conv_col).into_any_element();
        };
        let (status, head_action) = match &t.kind {
            ThreadKind::Direct(fid) => match self.ui.data.friend(fid) {
                Some(f) => (f.status.clone(), self.invite_button(&f.id, cx).into_any_element()),
                None => (String::new(), div().into_any_element()),
            },
            ThreadKind::Group(ids) => {
                let names: Vec<String> = ids.iter().filter_map(|i| self.ui.data.friend(i)).map(|f| f.name.clone()).collect();
                let members = tag(false).child(format!("{} members", ids.len() + 1));
                (format!("{} and you", names.join(", ")), members.into_any_element())
            }
        };
        let close = self.close_btn(Panel::Chat, cx);
        let thread_head = self
            .handle("thh", Panel::Chat, cx)
            .gap(px(12.))
            .h(px(66.))
            .pl(px(20.))
            .pr(px(14.))
            .border_b_1()
            .border_color(hair())
            .child(self.thread_avatar(&t.kind, 34., hex(CARD)))
            .child(two_lines(t.name.clone(), status))
            .child(spacer())
            .child(head_action)
            .child(div().ml(px(-4.)).child(close));

        // Messages.
        let rule = || div().flex_1().h(px(1.)).bg(hair());
        let today = hbox(12.).mt_auto().text_size(px(11.)).text_color(t3()).child(rule()).child("Today").child(rule());
        let mut msgs: Vec<AnyElement> = vec![today.into_any_element()];
        let mut prev: Option<(&Sender, &String)> = None;
        for (i, e) in t.entries.iter().enumerate() {
            match e {
                ChatEntry::Invite { from, detail } => {
                    prev = None;
                    let Some(f) = self.ui.data.friend(from) else { continue };
                    let live = self.ui.data.invite.as_ref().is_some_and(|inv| inv.from == *from && !inv.joining);
                    let action = if live {
                        let accept = btn(sid("ev-accept", i), Btn::White).h(px(26.)).text_size(px(12.)).child("Accept");
                        accept.on_click(cx.listener(|this, _, _, cx| this.accept_invite(cx))).into_any_element()
                    } else {
                        tag(false).child("Expired").into_any_element()
                    };
                    let card = hbox(12.).ml(px(39.)).py(px(10.)).px(px(12.)).max_w(px(360.)).rounded(px(8.));
                    let card = card.bg(wa(0.035)).border_1().border_color(hair());
                    msgs.push(
                        card.child(avatar(&f.name, f.tint, 28., None, hex(CARD), self.pic(&f.id)))
                            .child(div().flex_1().child(two_lines("Squad invite", detail.clone())))
                            .child(action)
                            .into_any_element(),
                    );
                }
                ChatEntry::Message { from, time, text } => {
                    let cont = prev.is_some_and(|(s, at)| s == from && at == time);
                    let (name, tint, pic) = match from {
                        Sender::Me => (self.ui.data.self_name.clone(), AvatarTint::Me, self.self_pic()),
                        Sender::Friend(id) => match self.ui.data.friend(id) {
                            Some(f) => (f.name.clone(), f.tint, self.pic(id)),
                            None => ("?".into(), AvatarTint::Steel, self.pic(id)),
                        },
                    };
                    let lead = if cont { div().w(px(28.)).flex_none() } else { avatar(&name, tint, 28., None, hex(CARD), pic).mt(px(2.)) };
                    let byline = div().flex().items_baseline().gap(px(7.)).text_size(px(12.5)).font_weight(W550);
                    let stamp = div().text_size(px(11.5)).font_weight(FontWeight::NORMAL).text_color(t3()).child(time.clone());
                    let body = div().mt(px(2.)).text_size(px(13.5)).line_height(relative(1.5)).text_color(wa(0.86));
                    msgs.push(
                        div()
                            .flex()
                            .gap(px(11.))
                            .when(cont, |d| d.mt(px(-12.)))
                            .child(lead)
                            .child(
                                vbox()
                                    .min_w_0()
                                    .when(!cont, |d| d.child(byline.child(name.clone()).child(stamp)))
                                    .child(body.child(text.clone())),
                            )
                            .into_any_element(),
                    );
                    prev = Some((from, time));
                }
            }
        }

        let has_text = !self.inputs.composer.read(cx).text().trim().is_empty();
        let composer_focused = self.inputs.composer.read(cx).focus_handle(cx).is_focused(window);
        let send = center()
            .id("send")
            .size(px(30.))
            .flex_none()
            .rounded(px(4.))
            .when(has_text, |d| d.bg(hex(0xEDEDEF)).text_color(hex(0x111111)).cursor_pointer())
            .when(!has_text, |d| d.bg(wa(0.07)).text_color(t3()))
            .child(icon_w(Icon::Send, 14., 2.))
            .on_click(cx.listener(|this, _, _, cx| this.send_message(cx)));
        let composer = hbox(10.)
            .flex_none()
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
            .child(send);
        let messages = vbox().id("msgs").track_scroll(&self.chat_scroll).flex_1().min_h_0().overflow_y_scroll();

        div()
            .flex()
            .flex_1()
            .min_h_0()
            .child(conv_col)
            .child(
                vbox()
                    .flex_1()
                    .min_w_0()
                    .child(thread_head)
                    .child(messages.gap(px(14.)).pt(px(16.)).px(px(20.)).pb(px(6.)).children(msgs))
                    .child(composer),
            )
            .into_any_element()
    }

    // ===================================================================== Challenges

    fn challenges(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let ch = &self.ui.data.challenges;
        let tab = self.ui.challenge_tab;
        let level_frac = if ch.xp_next == 0 { 1.0 } else { ch.xp as f32 / ch.xp_next as f32 };
        let xp = format!("{} / {} XP", fmt_thousands(ch.xp), fmt_thousands(ch.xp_next));
        let level = stat_head(format!("Level {}", ch.level), fg_hi(), true, xp, level_frac).pb(px(2.));

        let seg = div().flex().flex_none().mt(px(18.)).mx(px(2.)).mb(px(6.)).p(px(3.)).rounded(px(6.)).bg(wa(0.04));
        let seg = seg.children(ChallengeTab::ALL.map(|t| {
            center()
                .id(sid("chtab", t.label()))
                .flex_1()
                .h(px(28.))
                .rounded(px(4.))
                .text_size(px(12.5))
                .font_weight(W500)
                .cursor_pointer()
                .when(t == tab, |d| d.bg(wa(0.09)).text_color(fg_hi()))
                .when(t != tab, |d| d.text_color(t2()).hover(|s| s.text_color(hex(0xffffff))))
                .child(t.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.ui.challenge_tab = t;
                    cx.notify();
                }))
        }));

        let items: Vec<_> = ch
            .tab(tab)
            .iter()
            .map(|c| {
                let done = c.done();
                let pinned = self.ui.pins.contains(&c.id);
                let id = c.id.clone();
                let right = if done {
                    tag(true).child(icon_w(Icon::Check, 11., 2.4)).child("Done")
                } else {
                    let pin = center()
                        .id(sid("pin", &c.id))
                        .size(px(26.))
                        .rounded(px(6.))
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
                        }));
                    let progress = format!("{} / {}", fmt_thousands(c.current), fmt_thousands(c.target));
                    hbox(10.).child(div().text_size(px(12.)).text_color(t2()).child(progress)).child(pin)
                };
                let xp = fmt_thousands(c.xp);
                let mut meta = vec![div().text_color(t2()).child(if done { format!("+{xp} XP earned") } else { format!("+{xp} XP") })];
                if pinned {
                    meta.extend([div().child("·"), div().text_color(acc()).child("Pinned to HUD")]);
                }
                if let Some(m) = &c.meta {
                    meta.extend([div().child("·"), div().child(m.clone())]);
                }
                let name = t1(c.title.clone()).flex_1().when(done, |d| d.text_color(t2()));
                div()
                    .id(sid("cl", &c.id))
                    .flex_none()
                    .py(px(11.))
                    .pl(px(10.))
                    .pr(px(8.))
                    .rounded(px(6.))
                    .hover(|s| s.bg(wa(0.035)))
                    .child(hbox(10.).child(name).child(right))
                    .child(div().mt(px(9.)).child(progress(c.fraction(), if pinned || done { acc() } else { wa(0.82) })))
                    .child(hbox(7.).mt(px(7.)).text_size(px(11.5)).text_color(t3()).children(meta))
            })
            .collect();

        let limited = (tab == ChallengeTab::Limited).then(|| sec(ch.limited_ends_short.clone()).mt(px(8.)).child(div()));
        let footer = ch.footer(tab).to_string();
        let body = column()
            .child(self.header(Panel::Challenges, "Challenges", self.game_label(), cx))
            .child(scroll("ch-body").child(level).child(seg).children(limited).children(items));
        with_foot(body, foot().child(footer))
    }

    // ===================================================================== Rewards

    fn rewards(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let units = self.ui.data.units;
        let rewards = self.ui.data.rewards.clone();
        let get_units = hbox(5.)
            .id("get-units")
            .text_size(px(12.5))
            .text_color(t3())
            .cursor_pointer()
            .hover(|s| s.text_color(wa(0.8)))
            .child("Get Units")
            .child(icon(Icon::Ext, 12.))
            .on_click(cx.listener(|_, _, _, cx| cx.open_url(STORE_URL)));

        let balance = div()
            .flex()
            .flex_none()
            .items_end()
            .gap(px(12.))
            .px(px(8.))
            .pt(px(2.))
            .pb(px(4.))
            .child(div().text_color(acc()).mb(px(6.)).child(icon_w(Icon::Units, 26., 1.5)))
            .child(div().text_size(px(30.)).font_weight(W600).line_height(relative(1.2)).child(fmt_thousands(units)))
            .child(div().text_size(px(13.)).text_color(t2()).mb(px(5.)).child("Ubisoft Units"));

        let rw_row = |id: &str| hbox(12.).id(sid("rw", id)).flex_none().min_h(px(58.)).px(px(8.)).rounded(px(6.));
        let (mut ready, mut claimed, mut locked) = (Vec::new(), Vec::new(), Vec::new());
        for r in &rewards {
            let base = rw_row(&r.id);
            match r.state {
                RewardState::Ready => {
                    let id = r.id.clone();
                    let action = if r.cost > units {
                        btn(sid("need", &r.id), Btn::Disabled).child(format!("Need {} more", fmt_thousands(r.cost - units)))
                    } else {
                        btn(sid("claim", &r.id), if r.cost > 0 { Btn::Soft } else { Btn::White }).child("Claim").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.ui.claim(&id);
                                cx.notify();
                            }),
                        )
                    };
                    let sub = if r.cost > 0 {
                        hbox(4.).child(icon(Icon::Units, 11.)).child(format!("{} Units", fmt_thousands(r.cost))).into_any_element()
                    } else {
                        format!("{} · free", r.sub).into_any_element()
                    };
                    ready.push(
                        base.child(thumb(Icon::Gift, 16., r.cost == 0, false))
                            .child(div().flex_1().min_w_0().child(two_lines(r.title.clone(), sub)))
                            .child(action)
                            .into_any_element(),
                    );
                }
                RewardState::Claimed => claimed.push(
                    base.child(thumb(Icon::Gift, 16., false, false))
                        .child(div().flex_1().min_w_0().text_color(t2()).child(two_lines(r.title.clone(), r.sub.clone())))
                        .child(tag(true).child(icon_w(Icon::Check, 11., 2.4)).child("Claimed"))
                        .into_any_element(),
                ),
                RewardState::Locked { level, needed } => locked.push(
                    base.child(thumb(Icon::Lock, 15., false, true))
                        .child(
                            dim_lines(r.title.clone(), r.sub.clone(), wa(0.6))
                                .flex_1()
                                .min_w_0()
                                .child(div().mt(px(8.)).child(progress(level as f32 / needed.max(1) as f32, wa(0.35)))),
                        )
                        .child(div().ml(px(14.)).text_size(px(11.5)).text_color(t2()).child(format!("{level} / {needed}")))
                        .into_any_element(),
                ),
            }
        }
        let note = hbox(6.).pt(px(10.)).px(px(8.)).pb(px(2.)).text_size(px(11.5)).text_color(t3());

        column()
            .child(self.header(Panel::Rewards, "Rewards", Some(get_units.into_any_element()), cx))
            .child(
                scroll("rw-body")
                    .child(balance)
                    .children(section(sec("Ready to claim"), ready))
                    .children(section(sec("Claimed"), claimed))
                    .children(section(sec("Locked"), locked))
                    .child(note.child(icon(Icon::Clock, 12.)).child("Claimed items arrive in-game within a minute.")),
            )
            .into_any_element()
    }

    // ===================================================================== Achievements

    fn achievements(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let a = &self.ui.data.achievements;
        let pct = a.percent();
        let ach_row = || hbox(12.).flex_none().min_h(px(54.)).px(px(8.));
        let summary = stat_head(format!("{pct}%"), fg(), false, format!("{} of {} unlocked", a.unlocked, a.total), pct as f32 / 100.0);
        let recent = a.recent.iter().take(4).map(|x| {
            ach_row()
                .child(thumb(Icon::Trophy, 16., true, false))
                .child(two_lines(x.title.clone(), x.desc.clone()))
                .child(div().ml_auto().text_size(px(11.5)).text_color(t3()).whitespace_nowrap().child(x.when.clone()))
        });
        let locked = a.locked.iter().take(2).map(|x| {
            ach_row().child(thumb(Icon::Lock, 15., false, true)).child(dim_lines(x.title.clone(), x.desc.clone(), wa(0.62)))
        });
        let hidden = (a.hidden > 0).then(|| {
            let more = format!("Keep playing to reveal · {} more", a.hidden);
            ach_row().child(thumb(Icon::EyeOff, 15., false, true)).child(dim_lines("Hidden achievement", more, wa(0.5)))
        });
        let body = scroll("ac-body")
            .child(summary)
            .child(sec("Recently unlocked").mt(px(20.)))
            .children(recent)
            .child(sec("Locked"))
            .children(locked)
            .children(hidden);
        column().child(self.header(Panel::Achievements, "Achievements", self.game_label(), cx)).child(body).into_any_element()
    }

    // ===================================================================== Settings

    /// A Settings row with a switch that flips `field`.
    fn toggle_row(&self, id: &str, ico: Icon, label: &str, field: fn(&mut Settings) -> &mut bool, cx: &Context<Self>) -> Stateful<Div> {
        let on = *field(&mut self.ui.settings.clone());
        set_row(id, ico, label).cursor_pointer().hover(|st| st.bg(wa(0.035))).child(switch(on)).on_click(cx.listener(
            move |this, _, _, cx| {
                let v = field(&mut this.ui.settings);
                *v = !*v;
                cx.notify();
            },
        ))
    }

    fn settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = self.ui.settings.clone();
        let capturing = self.ui.capturing_hotkey;

        let corners = div().flex().gap(px(2.)).p(px(2.)).rounded(px(6.)).bg(wa(0.05)).children(Corner::ALL.map(|c| {
            center()
                .id(sid("corner", c.label()))
                .w(px(30.))
                .h(px(24.))
                .rounded(px(4.))
                .cursor_pointer()
                .when(c == s.corner, |d| d.bg(wa(0.1)).text_color(hex(0xffffff)))
                .when(c != s.corner, |d| d.text_color(t3()).hover(|st| st.text_color(wa(0.8))))
                .child(corner_glyph(c))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.ui.settings.corner != c {
                        this.ui.settings.corner = c;
                        if this.ui.toasts.is_empty() {
                            this.push_toast(Toast::new(ToastKind::Info, "Notifications appear here", c.label()), true, cx);
                        }
                        cx.notify();
                    }
                }))
        }));

        let hotkey_cap = if capturing && self.ui.hotkey_hint.is_some() {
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
        let rebind = btn("rebind", Btn::Ghost).h(px(24.)).px(px(6.)).text_size(px(12.));
        let rebind = rebind.child(if capturing { "Cancel" } else { "Change" }).on_click(cx.listener(|this, _, window, cx| {
            if this.ui.capturing_hotkey {
                this.end_hotkey_capture(None, cx);
            } else {
                this.begin_hotkey_capture(cx);
            }
            window.focus(&this.focus, cx);
            cx.notify();
        }));
        let reset = set_row("reset", Icon::Layers, "Reset panel layout").cursor_pointer().hover(|st| st.bg(wa(0.035)));
        let reset = reset.on_click(cx.listener(|this, _, _, cx| {
            this.ui.layout.reset(this.vp);
            this.ui.hud_pos = None;
            cx.notify();
        }));

        let body = scroll("se-body")
            .child(sec("Overlay").mt(px(2.)))
            .child(self.toggle_row("toasts", Icon::Bell, "Notification toasts", |s| &mut s.toasts, cx))
            .child(set_row("corner", Icon::Corner, "Notification corner").child(corners))
            // No live FPS source or challenges yet: these only do something in the preview.
            .when(self.ui.demo, |d| {
                d.child(self.toggle_row("fps", Icon::Gauge, "FPS counter", |s| &mut s.fps, cx))
                    .child(self.toggle_row("hud", Icon::Pin, "Pinned challenges HUD", |s| &mut s.hud, cx))
            })
            .child(set_row("hotkey", Icon::Keyboard, "Overlay hotkey").child(hotkey_cap).child(rebind))
            .child(reset);
        let store_link = hbox(10.)
            .id("store-link")
            .flex_none()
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
            .on_click(cx.listener(|_, _, _, cx| cx.open_url(STORE_URL)));
        with_foot(column().child(self.header(Panel::Settings, "Settings", None, cx)).child(body), store_link)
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
        let badge = if self.ui.picker.as_ref().is_none_or(|p| p.product_id == UNO_PRODUCT_ID) { "UNO" } else { "GO" };
        let friends: Vec<Friend> =
            self.ui.data.friends.iter().filter(|f| q.is_empty() || f.name.to_lowercase().contains(&q)).cloned().collect();
        let pickable: HashSet<String> = friends.iter().filter(|f| self.ui.can_pick(f)).map(|f| f.id.clone()).collect();
        let pick_row = |f: &Friend, cx: &mut Context<Self>| {
            let sel = picks.contains(&f.id);
            let can = pickable.contains(&f.id);
            let id = f.id.clone();
            let sub = match (can, f.presence == Presence::Offline && invites) {
                (true, _) => f.status.clone(),
                (false, true) => "Offline · can’t receive invites".to_string(),
                (false, false) => "Can’t be picked here".to_string(),
            };
            let check = center().size(px(18.)).flex_none().rounded(px(4.)).map(|d| {
                if sel {
                    d.bg(hex(0xEDEDEF)).text_color(hex(0x111111)).child(icon_w(Icon::Check, 12., 2.6))
                } else {
                    d.border(px(1.5)).border_color(wa(0.22))
                }
            });
            row(sid("pick", &f.id))
                .flex_none()
                .when(sel, |d| d.bg(wa(0.04)))
                .when(!can || (full && !sel), |d| d.opacity(0.45))
                .when(can && !sending, |d| {
                    d.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                        this.ui.toggle_pick(&id);
                        cx.notify();
                    }))
                })
                .child(check)
                .child(avatar(&f.name, f.tint, 30., Some(f.presence), hex(0x1a1c1f), self.pic(&f.id)))
                .child(two_lines(f.name.clone(), sub))
                .into_any_element()
        };
        let (online, offline): (Vec<&Friend>, Vec<&Friend>) = friends.iter().partition(|f| pickable.contains(&f.id));
        let online: Vec<_> = online.into_iter().map(|f| pick_row(f, cx)).collect();
        let offline: Vec<_> = offline.into_iter().map(|f| pick_row(f, cx)).collect();
        let n = picks.len();
        let send_label = match (sending, invites, n) {
            (true, _, _) => "Sending…".to_string(),
            (false, true, 0) => "Send invites".to_string(),
            (false, true, n) => format!("Send invites ({n})"),
            (false, false, n) if n > 0 && max > 1 => format!("Choose ({n})"),
            (false, false, _) => "Choose".to_string(),
        };
        let uno = center()
            .size(px(34.))
            .flex_none()
            .rounded(px(6.))
            .text_size(px(11.))
            .font_weight(FontWeight::BOLD)
            .text_color(hex(0xffffff))
            .bg(gradient(0x4c3b3b, 0x271d1d))
            .border_1()
            .border_color(wa(0.08))
            .child(badge);
        let close = self.close_btn(Panel::Picker, cx);
        let head = self.handle("ch-picker", Panel::Picker, cx).gap(px(12.)).px(px(8.)).pb(px(16.)).min_h(px(30.));
        let head = head.child(uno).child(title(self.ui.picker_title())).child(spacer()).child(close);
        let send = if n > 0 && !sending {
            btn("picker-send", Btn::White).child(send_label).on_click(cx.listener(|this, _, _, cx| this.finish_picker(true, cx)))
        } else {
            btn("picker-send", Btn::Disabled).child(send_label)
        };
        let cancel = btn("picker-cancel", Btn::Ghost).child("Cancel");
        let cancel = cancel.on_click(cx.listener(|this, _, _, cx| this.finish_picker(false, cx)));
        let footer = hbox(8.).flex_none().p(px(12.)).border_t_1().border_color(hair()).bg(hex(CARD));

        let body = column().child(head).child(self.field(Icon::Search, &self.inputs.picker_search, None, window, cx)).child(
            scroll("pk-list")
                .children(section(sec("Available").mt(px(6.)), online))
                .children(section(sec(if invites { "Offline" } else { "Unavailable" }), offline)),
        );
        with_foot(body, footer.child(spacer()).child(cancel).child(send))
    }
}
