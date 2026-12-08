//! Live data: `daisy-ipc`'s wire types → [`crate::data`] (friends, presence, invites, chat, and the Club's level,
//! challenges, rewards and achievements). The daemon sends friends already sorted (`daisy_ipc::sort_friends`), and
//! [`crate::state::UiState::friend_groups`] keeps that order within each group.

use daisy_ipc::{
    AchievementInfo, ChallengeInfo, ChatChannelInfo, ClubInfo, FriendInfo, FriendRequestInfo, GameInviteInfo, PresenceStatus,
    RewardInfo,
};

use crate::data::{
    Achievement, Achievements, AvatarTint, Challenge, ChatEntry, ChatThread, ClubStatus, Friend, FriendRequest, GameInvite,
    Presence, Reward, RewardState, Sender, ThreadKind,
};
use crate::state::UiState;

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// `(year, month, day)` of a day count from [`days_from_civil`].
fn civil_from_days(z: i64) -> (i64, usize, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m as usize, d)
}

/// Unix seconds of a calendar date and time (UTC).
pub fn unix_secs(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s
}

/// An RFC 3339 time as Ubisoft sends it (`2026-12-08T10:00:00Z`, with optional fractional seconds and `±hh:mm`
/// offset; none at all means UTC) → Unix seconds.
pub fn parse_time(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, mo, d, h, mi, se) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "" | "Z" | "z" => 0,
        o if o.len() == 6 && matches!(&o[..1], "+" | "-") && &o[3..4] == ":" => {
            let v = o[1..3].parse::<i64>().ok()? * 3600 + o[4..6].parse::<i64>().ok()? * 60;
            if o.starts_with('-') { -v } else { v }
        }
        _ => return None,
    };
    Some(unix_secs(y, mo, d, h, mi, se) - offset)
}

/// "Dec 15" (`with_year`: "Dec 15, 2024") of Unix seconds, in UTC.
fn day_label(t: i64, with_year: bool) -> String {
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    if with_year { format!("{} {d}, {y}", MONTHS[m - 1]) } else { format!("{} {d}", MONTHS[m - 1]) }
}

/// Where we are in time, for chat stamps in local time: now and the local UTC offset, in seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clock {
    pub now: i64,
    pub offset: i64,
}

impl Clock {
    pub fn now() -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        Clock { now, offset: crate::win32::utc_offset_secs() }
    }

    /// A message's stamp: "9:41" today, "Yesterday, 9:41", else "Dec 3, 9:41" (empty if unreadable).
    pub fn stamp(&self, at: &str) -> String {
        let Some(t) = parse_time(at) else { return String::new() };
        let local = t + self.offset;
        let (day, secs) = (local.div_euclid(86_400), local.rem_euclid(86_400));
        let hm = format!("{}:{:02}", secs / 3600, secs % 3600 / 60);
        match (self.now + self.offset).div_euclid(86_400) - day {
            0 => hm,
            1 => format!("Yesterday, {hm}"),
            _ => format!("{}, {hm}", day_label(local, false)),
        }
    }
}

pub fn presence_from_ipc(p: PresenceStatus) -> Presence {
    match p {
        PresenceStatus::Online => Presence::Online,
        PresenceStatus::Away => Presence::Away,
        PresenceStatus::DoNotDisturb => Presence::DoNotDisturb,
        PresenceStatus::Invisible => Presence::Invisible,
        PresenceStatus::Offline => Presence::Offline,
    }
}

pub fn presence_to_ipc(p: Presence) -> PresenceStatus {
    match p {
        Presence::Online => PresenceStatus::Online,
        Presence::Away => PresenceStatus::Away,
        Presence::DoNotDisturb => PresenceStatus::DoNotDisturb,
        Presence::Invisible => PresenceStatus::Invisible,
        Presence::Offline => PresenceStatus::Offline,
    }
}

pub fn friend(f: &FriendInfo) -> Friend {
    let presence = presence_from_ipc(f.presence);
    let game = f.game.as_ref().filter(|_| presence.reachable()).map(|g| g.name.clone().unwrap_or_default());
    let status = match (&game, presence) {
        (Some(name), _) if !name.is_empty() => format!("In {name}"),
        (Some(_), _) => "In game".into(),
        (None, p) => p.label().into(),
    };
    Friend { id: f.profile_id.clone(), name: f.display_name.clone(), tint: AvatarTint::for_name(&f.profile_id), presence, status, game }
}

pub fn request(r: &FriendRequestInfo) -> FriendRequest {
    FriendRequest {
        id: r.profile_id.clone(),
        name: r.display_name.clone(),
        tint: AvatarTint::for_name(&r.profile_id),
        sub: "Wants to be friends".into(),
    }
}

/// Replace the shown friends and requests with the daemon's. Picks (UNO picker) of friends that are gone are dropped.
pub fn apply_friends(ui: &mut UiState, friends: &[FriendInfo], requests: &[FriendRequestInfo]) {
    ui.data.friends = friends.iter().map(friend).collect();
    ui.data.requests = requests.iter().map(request).collect();
    let data = &ui.data;
    ui.picks.retain(|id| data.friend(id).is_some());
}

/// What the invite card shows for a live invite.
pub fn invite(i: &GameInviteInfo) -> GameInvite {
    let game = i.product_name.clone().unwrap_or_else(|| format!("Product {}", i.product_id));
    GameInvite {
        from: i.from_profile_id.clone(),
        from_name: i.from_name.clone(),
        detail: format!("{game} · game invite"),
        joining: false,
        invite_id: Some(i.invite_id),
    }
}

/// Show the newest of the daemon's open invites (or none). One being joined keeps its spinner.
pub fn apply_invites(ui: &mut UiState, invites: &[GameInviteInfo]) {
    let joining = ui.data.invite.as_ref().filter(|i| i.joining).and_then(|i| i.invite_id);
    ui.data.invite = invites.last().map(|i| {
        let mut shown = invite(i);
        shown.joining = joining == Some(i.invite_id);
        shown
    });
}

// ----- chat -----

/// The thread id of a chat not started yet with friend `id`: the DM button opens it, and the first message sent makes
/// it a channel (`SendChatMessage` with the friend as recipient).
pub fn draft_id(friend: &str) -> String {
    format!("new:{friend}")
}

fn thread(ui: &UiState, c: &ChatChannelInfo, me: &str, clock: Clock) -> ChatThread {
    // A DM is called after the partner (their current friends-list name beats the channel's own metadata name).
    let friend_name = c.other_profile_id.as_deref().and_then(|p| ui.data.friend(p)).map(|f| f.name.clone());
    let own_name = c.name.clone().filter(|n| !n.trim().is_empty());
    let name = friend_name.or(own_name).unwrap_or_else(|| "Chat".into());
    let kind = match &c.other_profile_id {
        Some(p) => ThreadKind::Direct(p.clone()),
        None => ThreadKind::Group(Vec::new()),
    };
    let entries = c
        .messages
        .iter()
        .map(|m| {
            let from = if !me.is_empty() && m.author_id == me { Sender::Me } else { Sender::Friend(m.author_id.clone()) };
            ChatEntry::Message { from, time: clock.stamp(&m.created_at), text: m.text.clone() }
        })
        .collect();
    ChatThread { id: c.id.clone(), name, kind, unread: c.unread_count, entries }
}

/// Show the daemon's chat channels (newest first) as threads. A draft (see [`draft_id`]) stays until its channel exists;
/// then the channel takes its place (and its selection). The selection falls back to the newest thread.
pub fn apply_chat(ui: &mut UiState, channels: &[ChatChannelInfo], me: &str, clock: Clock) {
    let mut threads: Vec<ChatThread> = channels.iter().map(|c| thread(ui, c, me, clock)).collect();
    let drafts: Vec<ChatThread> = ui.data.threads.iter().filter(|t| t.id.starts_with("new:")).cloned().collect();
    for d in drafts.into_iter().rev() {
        match threads.iter().find(|t| t.kind == d.kind) {
            Some(t) if ui.active_thread == d.id => ui.active_thread = t.id.clone(),
            Some(_) => {}
            None => threads.insert(0, d),
        }
    }
    ui.data.threads = threads;
    if ui.data.thread(&ui.active_thread).is_none() {
        ui.active_thread = ui.data.threads.first().map(|t| t.id.clone()).unwrap_or_default();
    }
}

// ----- the Club: level, challenges, rewards, achievements -----

fn challenge(c: &ChallengeInfo) -> Challenge {
    let ends = c.end_date.as_deref().filter(|_| c.periodic).and_then(parse_time).map(|t| format!("Ends {}", day_label(t, false)));
    let meta: Vec<String> = c.prize_label.iter().cloned().chain(ends).collect();
    Challenge {
        id: c.id.clone(),
        title: c.name.clone(),
        desc: if c.description == c.name { String::new() } else { c.description.clone() },
        current: c.progress,
        target: c.target,
        xp: c.xp_prize.into(),
        meta: (!meta.is_empty()).then(|| meta.join(" · ")),
        completed: c.completed,
    }
}

fn reward(r: &RewardInfo) -> Reward {
    let state = match (r.redeemed, r.locked) {
        (true, _) => RewardState::Claimed,
        (false, true) => RewardState::Unavailable,
        (false, false) => RewardState::Ready,
    };
    Reward {
        id: r.id.clone(),
        title: r.name.clone(),
        sub: r.description.clone(),
        cost: r.cost.into(),
        state,
        rarity: r.rarity.clone().filter(|s| !s.is_empty()),
        source: r.source.clone(),
    }
}

fn achievements(list: &[AchievementInfo]) -> Achievements {
    let mut done: Vec<&AchievementInfo> = list.iter().filter(|a| a.completed).collect();
    // Newest first (RFC 3339 strings of one format sort by time); undated ones last.
    done.sort_by(|a, b| b.completed_at.cmp(&a.completed_at));
    let item = |a: &AchievementInfo| Achievement {
        title: a.name.clone(),
        desc: a.description.clone(),
        when: a.completed_at.as_deref().and_then(parse_time).map(|t| day_label(t, true)).unwrap_or_default(),
        progress: a.progress.zip(a.target).filter(|_| !a.completed),
    };
    Achievements {
        unlocked: done.len() as u32,
        total: list.len() as u32,
        recent: done.into_iter().map(item).collect(),
        locked: list.iter().filter(|a| !a.completed).map(item).collect(),
        hidden: 0,
    }
}

/// Show the daemon's Club state: level / XP / Units (only once known), periodic challenges under "Limited time" and
/// classic ones under "Core", rewards and achievements, and whether a fetch is running or failed.
pub fn apply_club(ui: &mut UiState, club: &ClubInfo) {
    let d = &mut ui.data;
    d.club = ClubStatus { ready: club.progression.is_some(), loading: club.loading, error: club.error.clone() };
    if let Some(p) = club.progression {
        (d.challenges.level, d.challenges.xp, d.challenges.xp_next) = (p.level, p.xp, p.next_level_xp);
        d.units = p.units.into();
    }
    let ch = &mut d.challenges;
    ch.weekly.clear();
    ch.limited = club.challenges.iter().filter(|c| c.periodic).map(challenge).collect();
    ch.core = club.challenges.iter().filter(|c| !c.periodic).map(challenge).collect();
    let next_end = club.challenges.iter().filter(|c| c.periodic && !c.completed).filter_map(|c| c.end_date.as_deref()).filter_map(parse_time).min();
    ch.limited_ends = next_end.map(|t| format!("Next one ends {}", day_label(t, false))).unwrap_or_default();
    (ch.weekly_resets, ch.limited_ends_short, ch.core_note) = (String::new(), String::new(), "Permanent challenges".into());
    d.rewards = club.rewards.iter().map(reward).collect();
    d.achievements = achievements(&club.achievements);
    // A confirmation pending for a reward that can't be redeemed any more goes away.
    if ui.confirm_redeem.as_ref().is_some_and(|id| !ui.data.rewards.iter().any(|r| r.id == *id && r.state == RewardState::Ready)) {
        ui.confirm_redeem = None;
    }
}

#[cfg(test)]
mod tests {
    use daisy_ipc::{ChatMessageInfo, FriendGame, MetaProgressionInfo};

    use super::*;
    use crate::data::OverlayData;

    fn info(id: &str, name: &str, presence: PresenceStatus, game: Option<&str>) -> FriendInfo {
        FriendInfo {
            profile_id: id.into(),
            display_name: name.into(),
            presence,
            game: game.map(|g| FriendGame { product_id: 1, name: (!g.is_empty()).then(|| g.into()) }),
            favorite: false,
        }
    }

    #[test]
    fn presence_round_trips() {
        for p in [Presence::Online, Presence::Away, Presence::DoNotDisturb, Presence::Invisible, Presence::Offline] {
            assert_eq!(presence_from_ipc(presence_to_ipc(p)), p);
        }
    }

    #[test]
    fn friends_become_rows_grouped_online_in_game_away_offline() {
        let mut friends = vec![
            info("4", "nullbyte", PresenceStatus::Offline, None),
            info("2", "Kestrel_9", PresenceStatus::Online, Some("Rainbow Six Siege")),
            info("3", "Brisk", PresenceStatus::Away, None),
            info("1", "Vireo", PresenceStatus::Online, None),
            info("5", "lowtide", PresenceStatus::DoNotDisturb, Some("")),
        ];
        daisy_ipc::sort_friends(&mut friends);
        let requests = [FriendRequestInfo { profile_id: "9".into(), display_name: "Corvid".into() }];
        let mut ui = UiState::new(OverlayData::default());
        ui.picks = vec!["1".into(), "gone".into()];
        apply_friends(&mut ui, &friends, &requests);

        assert_eq!(ui.picks, ["1"]);
        assert_eq!(ui.data.requests[0].name, "Corvid");
        let groups = ui.friend_groups("");
        let names: Vec<(&str, Vec<&str>)> = groups.iter().map(|(l, fs)| (*l, fs.iter().map(|f| f.name.as_str()).collect())).collect();
        assert_eq!(
            names,
            [
                ("Online", vec!["Vireo"]),
                ("In game", vec!["Kestrel_9", "lowtide"]),
                ("Away", vec!["Brisk"]),
                ("Offline", vec!["nullbyte"])
            ]
        );
        let status = |id: &str| ui.data.friend(id).unwrap().status.clone();
        assert_eq!(status("2"), "In Rainbow Six Siege");
        assert_eq!(status("5"), "In game");
        assert_eq!(status("3"), "Away");
        assert_eq!(status("4"), "Offline");
        assert_eq!(ui.data.friend("2").unwrap().tint, AvatarTint::for_name("2"));
    }

    #[test]
    fn the_newest_invite_is_shown_and_keeps_its_spinner() {
        let inv = |id: u32, from: &str, name: Option<&str>| GameInviteInfo {
            invite_id: id,
            from_profile_id: from.into(),
            from_name: "x".into(),
            product_id: 3352,
            product_name: name.map(Into::into),
        };
        let mut ui = UiState::new(OverlayData::default());
        apply_invites(&mut ui, &[inv(1, "a", Some("UNO"))]);
        let shown = ui.data.invite.clone().unwrap();
        assert_eq!((shown.from.as_str(), shown.detail.as_str(), shown.invite_id), ("a", "UNO · game invite", Some(1)));
        assert_eq!(shown.from_name, "x", "the card can name a sender who isn't a friend (yet)");
        ui.data.invite.as_mut().unwrap().joining = true;
        apply_invites(&mut ui, &[inv(1, "a", Some("UNO")), inv(2, "b", None)]);
        let shown = ui.data.invite.clone().unwrap();
        assert_eq!((shown.invite_id, shown.joining, shown.detail.as_str()), (Some(2), false, "Product 3352 · game invite"));
        apply_invites(&mut ui, &[inv(1, "a", Some("UNO"))]);
        assert!(!ui.data.invite.as_ref().unwrap().joining, "only the one being joined spins");
        apply_invites(&mut ui, &[]);
        assert_eq!(ui.data.invite, None);
    }

    #[test]
    fn times_parse_and_stamp_in_local_time() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-12-08T09:41:00.123Z"), Some(unix_secs(2026, 12, 8, 9, 41, 0)));
        assert_eq!(parse_time("2026-12-08T10:41:00+01:00"), parse_time("2026-12-08T09:41:00Z"));
        assert_eq!(parse_time("2026-12-08T04:41:00-05:00"), parse_time("2026-12-08T09:41:00Z"));
        assert_eq!(parse_time("2026-12-08T09:41:00"), parse_time("2026-12-08T09:41:00Z"), "no offset: UTC");
        assert_eq!(parse_time("2024-02-29T00:00:00Z"), Some(days_from_civil(2024, 3, 1) * 86_400 - 86_400), "leap day");
        for bad in ["", "yesterday", "2026-13-08T09:41:00Z", "2026-12-08T25:41:00Z", "2026-12-08T09:41:00+0100"] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
        // Now: 2026-12-08 15:00 local, 5 hours behind UTC.
        let clock = Clock { now: unix_secs(2026, 12, 8, 20, 0, 0), offset: -5 * 3600 };
        assert_eq!(clock.stamp("2026-12-08T14:41:00Z"), "9:41");
        assert_eq!(clock.stamp("2026-12-08T03:30:00Z"), "Yesterday, 22:30", "still Dec 7 locally");
        assert_eq!(clock.stamp("2026-12-03T14:41:00Z"), "Dec 3, 9:41");
        assert_eq!(clock.stamp("soon"), "");
    }

    fn chat_msg(id: &str, author: &str) -> ChatMessageInfo {
        ChatMessageInfo {
            id: id.into(),
            channel_id: "c1".into(),
            author_id: author.into(),
            text: format!("t{id}"),
            created_at: "2026-12-08T14:41:00Z".into(),
        }
    }

    #[test]
    fn chat_channels_become_threads() {
        let mut ui = UiState::new(OverlayData::default());
        apply_friends(&mut ui, &[info("f1", "Vireo", PresenceStatus::Online, None)], &[]);
        let clock = Clock { now: unix_secs(2026, 12, 8, 20, 0, 0), offset: 0 };
        let dm = ChatChannelInfo {
            id: "c1".into(),
            other_profile_id: Some("f1".into()),
            unread_count: 2,
            messages: vec![chat_msg("1", "f1"), chat_msg("2", "me")],
            ..Default::default()
        };
        let named = ChatChannelInfo { id: "c2".into(), other_profile_id: Some("s".into()), name: Some("Stranger".into()), ..Default::default() };
        let group = ChatChannelInfo { id: "c3".into(), name: Some("Squad".into()), ..Default::default() };
        apply_chat(&mut ui, &[dm.clone(), named, group], "me", clock);
        let t = &ui.data.threads;
        let names: Vec<_> = t.iter().map(|t| (t.id.as_str(), t.name.as_str())).collect();
        assert_eq!(names, [("c1", "Vireo"), ("c2", "Stranger"), ("c3", "Squad")]);
        assert_eq!((&t[0].kind, &t[2].kind), (&ThreadKind::Direct("f1".into()), &ThreadKind::Group(vec![])));
        assert_eq!(t[0].unread, 2);
        let me = ChatEntry::Message { from: Sender::Me, time: "14:41".into(), text: "t2".into() };
        let friend = ChatEntry::Message { from: Sender::Friend("f1".into()), time: "14:41".into(), text: "t1".into() };
        assert_eq!(t[0].entries, [friend, me]);
        assert_eq!(ui.active_thread, "c1", "the newest");

        // A draft (DM button) stays until its channel exists, then the channel takes its place and its selection.
        let draft = ChatThread { id: draft_id("f2"), name: "Kestrel".into(), kind: ThreadKind::Direct("f2".into()), unread: 0, entries: vec![] };
        ui.data.threads.insert(0, draft);
        ui.active_thread = draft_id("f2");
        apply_chat(&mut ui, std::slice::from_ref(&dm), "me", clock);
        assert_eq!((ui.data.threads[0].id.as_str(), ui.active_thread.as_str()), ("new:f2", "new:f2"));
        let started = ChatChannelInfo { id: "c9".into(), other_profile_id: Some("f2".into()), ..Default::default() };
        apply_chat(&mut ui, &[started, dm], "me", clock);
        assert!(ui.data.thread("new:f2").is_none());
        assert_eq!(ui.active_thread, "c9", "the selection follows to the real channel");
        apply_chat(&mut ui, &[], "me", clock);
        assert_eq!(ui.active_thread, "");
    }

    #[test]
    fn dm_composer_placeholder_names_the_partner() {
        let mut ui = UiState::new(OverlayData::default());
        let clock = Clock { now: unix_secs(2026, 12, 8, 20, 0, 0), offset: 0 };
        assert_eq!(ui.composer_placeholder(), "Message", "no thread");
        // The live UNO case: the DM's channel metadata carries a generic name and the friends list is not in yet.
        let dm = ChatChannelInfo { id: "c1".into(), other_profile_id: Some("vx".into()), name: Some("Chat".into()), ..Default::default() };
        apply_chat(&mut ui, std::slice::from_ref(&dm), "me", clock);
        assert_eq!(ui.active_thread, "c1");
        // Then the friends list arrives (the view re-applies chat on it): the partner's name wins.
        apply_friends(&mut ui, &[info("vx", "VxBoomerxV", PresenceStatus::Online, None)], &[]);
        assert_eq!(ui.composer_placeholder(), "Message VxBoomerxV", "even before chat is re-applied");
        apply_chat(&mut ui, std::slice::from_ref(&dm), "me", clock);
        assert_eq!(ui.data.threads[0].name, "VxBoomerxV");
        assert_eq!(ui.composer_placeholder(), "Message VxBoomerxV");
        // A group keeps its own name.
        let group = ChatChannelInfo { id: "g".into(), name: Some("Squad".into()), ..Default::default() };
        apply_chat(&mut ui, &[dm, group], "me", clock);
        ui.select_thread("g");
        assert_eq!(ui.composer_placeholder(), "Message Squad");
    }

    #[test]
    fn club_fills_level_challenges_rewards_and_achievements() {
        let mut ui = UiState::new(OverlayData::default());
        // Loading, nothing known yet: no level at all (never "Level 0").
        apply_club(&mut ui, &ClubInfo { loading: true, ..Default::default() });
        assert_eq!(ui.data.club, ClubStatus { ready: false, loading: true, error: None });

        let club = ClubInfo {
            progression: Some(MetaProgressionInfo { level: 12, xp: 300, next_level_xp: 1000, units: 450 }),
            challenges: vec![
                ChallengeInfo {
                    id: "p1".into(),
                    name: "Win 3".into(),
                    description: "Win 3 matches".into(),
                    periodic: true,
                    progress: 1,
                    target: 3,
                    xp_prize: 50,
                    prize_label: Some("Rare charm".into()),
                    end_date: Some("2026-12-15T00:00:00Z".into()),
                    ..Default::default()
                },
                ChallengeInfo { id: "p2".into(), name: "Done".into(), periodic: true, completed: true, end_date: Some("2026-12-10T00:00:00Z".into()), ..Default::default() },
                ChallengeInfo { id: "k1".into(), name: "Play".into(), description: "Play".into(), progress: 5, target: 5, xp_prize: 20, ..Default::default() },
            ],
            rewards: vec![
                RewardInfo { id: "r1".into(), name: "Charm".into(), cost: 100, rarity: Some("Epic".into()), source: Some("club".into()), ..Default::default() },
                RewardInfo { id: "r2".into(), name: "Skin".into(), cost: 50, redeemed: true, ..Default::default() },
                RewardInfo { id: "r3".into(), name: "Banner".into(), cost: 900, locked: true, rarity: Some(String::new()), ..Default::default() },
            ],
            achievements: vec![
                AchievementInfo { id: "a1".into(), name: "Old".into(), completed: true, completed_at: Some("2024-02-12T10:00:00Z".into()), ..Default::default() },
                AchievementInfo { id: "a2".into(), name: "Locked".into(), progress: Some(3), target: Some(10), ..Default::default() },
                AchievementInfo {
                    id: "a3".into(),
                    name: "New".into(),
                    completed: true,
                    completed_at: Some("2026-12-01T10:00:00Z".into()),
                    progress: Some(10),
                    target: Some(10),
                    ..Default::default()
                },
            ],
            loading: false,
            error: None,
        };
        ui.confirm_redeem = Some("r3".into());
        apply_club(&mut ui, &club);
        let d = &ui.data;
        assert_eq!(d.club, ClubStatus { ready: true, loading: false, error: None });
        assert_eq!((d.challenges.level, d.challenges.xp, d.challenges.xp_next, d.units), (12, 300, 1000, 450));
        // Periodic → "Limited time", classic → "Core".
        assert!(d.challenges.weekly.is_empty());
        assert_eq!(d.challenges.limited.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["p1", "p2"]);
        assert_eq!(d.challenges.core.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["k1"]);
        let p1 = &d.challenges.limited[0];
        assert_eq!(
            (p1.desc.as_str(), p1.current, p1.target, p1.xp, p1.meta.as_deref()),
            ("Win 3 matches", 1, 3, 50, Some("Rare charm · Ends Dec 15"))
        );
        assert!(d.challenges.limited[1].done() && d.challenges.core[0].done());
        assert_eq!(d.challenges.core[0].desc, "", "same as the name: nothing to add");
        assert_eq!(d.challenges.limited_ends, "Next one ends Dec 15", "the completed one doesn't count");
        // Rewards.
        let states: Vec<_> = d.rewards.iter().map(|r| &r.state).collect();
        assert_eq!(states, [&RewardState::Ready, &RewardState::Claimed, &RewardState::Unavailable]);
        assert_eq!((d.rewards[0].cost, d.rewards[0].rarity.as_deref(), d.rewards[0].source.as_deref()), (100, Some("Epic"), Some("club")));
        assert_eq!(d.rewards[2].rarity, None, "a blank rarity says nothing");
        assert_eq!(ui.confirm_redeem, None, "r3 can't be redeemed: its confirmation goes");
        // Achievements: newest unlocked first, with dates; locked ones with their progress.
        let a = &d.achievements;
        assert_eq!((a.unlocked, a.total), (2, 3));
        let recent: Vec<_> = a.recent.iter().map(|x| (x.title.as_str(), x.when.as_str(), x.progress)).collect();
        assert_eq!(recent, [("New", "Dec 1, 2026", None), ("Old", "Feb 12, 2024", None)]);
        assert_eq!(a.locked.iter().map(|x| (x.title.as_str(), x.progress)).collect::<Vec<_>>(), [("Locked", Some((3, 10)))]);

        // A confirmation for a reward that can still be redeemed stays.
        ui.confirm_redeem = Some("r1".into());
        apply_club(&mut ui, &club);
        assert_eq!(ui.confirm_redeem.as_deref(), Some("r1"));
        // A failed fetch: an error, and no level.
        apply_club(&mut ui, &ClubInfo { error: Some("Ubisoft is unreachable".into()), ..Default::default() });
        assert_eq!(ui.data.club, ClubStatus { ready: false, loading: false, error: Some("Ubisoft is unreachable".into()) });
        assert!(ui.data.rewards.is_empty() && ui.data.challenges.core.is_empty() && ui.data.achievements.total == 0);
    }
}
