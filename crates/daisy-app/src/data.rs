//! What the panels show: live, everything comes from `daisy-daemon` through [`crate::live`]; the `--preview` demo
//! uses [`OverlayData::placeholder`].

/// A friend's (or our own) presence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Presence {
    Online,
    Away,
    DoNotDisturb,
    Invisible,
    Offline,
}

impl Presence {
    /// What we can pick for ourselves in the presence popover, in menu order.
    pub const SELF_OPTIONS: [Presence; 4] = [Presence::Online, Presence::Away, Presence::DoNotDisturb, Presence::Invisible];

    pub fn label(self) -> &'static str {
        match self {
            Presence::Online => "Online",
            Presence::Away => "Away",
            Presence::DoNotDisturb => "Do not disturb",
            Presence::Invisible => "Invisible",
            Presence::Offline => "Offline",
        }
    }

    /// The grey hint on the right of the popover item.
    pub fn hint(self) -> Option<&'static str> {
        match self {
            Presence::DoNotDisturb => Some("Mutes toasts"),
            Presence::Invisible => Some("Appear offline"),
            _ => None,
        }
    }

    /// Can receive game invites / messages (the Friends list shows `Message` + `Invite`).
    pub fn reachable(self) -> bool {
        !matches!(self, Presence::Offline | Presence::Invisible)
    }
}

/// One of the six avatar gradients (`g1`..`g6` in the prototype); [`AvatarTint::Me`] is our own neutral one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AvatarTint {
    Moss,
    Plum,
    Slate,
    Clay,
    Olive,
    Steel,
    Me,
}

impl AvatarTint {
    /// A stable tint for an arbitrary name (for friends that arrive from `dmx` without one).
    pub fn for_name(name: &str) -> Self {
        const ALL: [AvatarTint; 6] =
            [AvatarTint::Moss, AvatarTint::Plum, AvatarTint::Slate, AvatarTint::Clay, AvatarTint::Olive, AvatarTint::Steel];
        let h = name.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
        ALL[(h % 6) as usize]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Friend {
    pub id: String,
    pub name: String,
    pub tint: AvatarTint,
    pub presence: Presence,
    /// "In Siege · lobby 2/5", "Away · 12m", "Last seen 2h ago".
    pub status: String,
    /// Set (to the game's name, possibly empty) while they play something: listed under "In game".
    pub game: Option<String>,
}

/// A pending game/squad invite from a friend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameInvite {
    pub from: String,
    /// The sender's name as the invite gave it, for when they aren't in `friends` (yet).
    pub from_name: String,
    pub detail: String,
    pub joining: bool,
    /// The daemon's id for a live invite (`None`: the preview's placeholder).
    pub invite_id: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FriendRequest {
    pub id: String,
    pub name: String,
    pub tint: AvatarTint,
    pub sub: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sender {
    Me,
    Friend(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatEntry {
    Message { from: Sender, time: String, text: String },
    /// An inline squad invite card (`from` is a friend id).
    Invite { from: String, detail: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadKind {
    Direct(String),
    Group(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatThread {
    pub id: String,
    pub name: String,
    pub kind: ThreadKind,
    pub unread: u32,
    pub entries: Vec<ChatEntry>,
}

impl ChatThread {
    pub fn last_message(&self) -> Option<(&Sender, &str, &str)> {
        self.entries.iter().rev().find_map(|e| match e {
            ChatEntry::Message { from, time, text } => Some((from, time.as_str(), text.as_str())),
            ChatEntry::Invite { .. } => None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChallengeTab {
    Weekly,
    Limited,
    Core,
}

impl ChallengeTab {
    pub const ALL: [ChallengeTab; 3] = [ChallengeTab::Weekly, ChallengeTab::Limited, ChallengeTab::Core];
    pub fn label(self) -> &'static str {
        match self {
            ChallengeTab::Weekly => "Weekly",
            ChallengeTab::Limited => "Limited time",
            ChallengeTab::Core => "Core",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Challenge {
    pub id: String,
    pub title: String,
    /// What to do, when Ubisoft says more than the title (empty: nothing to add).
    pub desc: String,
    pub current: u64,
    pub target: u64,
    pub xp: u64,
    pub meta: Option<String>,
    /// Ubisoft counts it as completed (even if the counter says otherwise).
    pub completed: bool,
}

impl Challenge {
    pub fn done(&self) -> bool {
        self.completed || self.current >= self.target
    }
    /// 0.0..=1.0
    pub fn fraction(&self) -> f32 {
        if self.target == 0 { 1.0 } else { (self.current as f32 / self.target as f32).clamp(0.0, 1.0) }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Challenges {
    pub level: u32,
    pub xp: u64,
    pub xp_next: u64,
    pub weekly: Vec<Challenge>,
    pub limited: Vec<Challenge>,
    pub core: Vec<Challenge>,
    /// Footer text per tab, e.g. "Resets in 2d 4h".
    pub weekly_resets: String,
    pub limited_ends: String,
    pub limited_ends_short: String,
    pub core_note: String,
}

impl Challenges {
    pub fn tab(&self, tab: ChallengeTab) -> &[Challenge] {
        match tab {
            ChallengeTab::Weekly => &self.weekly,
            ChallengeTab::Limited => &self.limited,
            ChallengeTab::Core => &self.core,
        }
    }
    pub fn all(&self) -> impl Iterator<Item = &Challenge> {
        self.weekly.iter().chain(&self.limited).chain(&self.core)
    }
    pub fn footer(&self, tab: ChallengeTab) -> &str {
        match tab {
            ChallengeTab::Weekly => &self.weekly_resets,
            ChallengeTab::Limited => &self.limited_ends,
            ChallengeTab::Core => &self.core_note,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RewardState {
    Ready,
    Claimed,
    /// Unlocks at a level.
    Locked { level: u32, needed: u32 },
    /// Locked, with nothing more said about why.
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reward {
    pub id: String,
    pub title: String,
    pub sub: String,
    /// Units; 0 = free.
    pub cost: u64,
    pub state: RewardState,
    /// E.g. "Legendary".
    pub rarity: Option<String>,
    /// What the daemon needs back to redeem it (live only).
    pub source: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Achievement {
    pub title: String,
    pub desc: String,
    pub when: String,
    /// `(progress, target)` of a locked one that counts something.
    pub progress: Option<(u64, u64)>,
}

/// Where the Club data (level, challenges, rewards, achievements) stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClubStatus {
    /// The level / XP / Units are known (never shown as "Level 0" before they are).
    pub ready: bool,
    pub loading: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Achievements {
    pub unlocked: u32,
    pub total: u32,
    pub recent: Vec<Achievement>,
    pub locked: Vec<Achievement>,
    pub hidden: u32,
}

impl Achievements {
    pub fn percent(&self) -> u32 {
        if self.total == 0 { 0 } else { ((self.unlocked as f32 / self.total as f32) * 100.0).round() as u32 }
    }
}

/// Everything the panels render (besides the live session in [`crate::model::OverlayModel`]).
///
/// The live app starts from [`OverlayData::default`] (nothing until a service fills it); only `--preview` uses
/// [`OverlayData::placeholder`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverlayData {
    /// Shown next to the Daisy mark and in the Challenges / Achievements headers.
    pub game_title: Option<String>,
    /// Our own name when there is no live session yet.
    pub self_name: String,
    /// Our own profile id (for our avatar) when there is no live session; the preview's stand-in.
    pub self_id: String,
    pub friends: Vec<Friend>,
    pub invite: Option<GameInvite>,
    pub requests: Vec<FriendRequest>,
    /// Names we sent friend requests to this session (newest first, at most 3 shown).
    pub sent_requests: Vec<String>,
    pub threads: Vec<ChatThread>,
    pub challenges: Challenges,
    pub units: u64,
    pub rewards: Vec<Reward>,
    pub achievements: Achievements,
    pub club: ClubStatus,
}

impl OverlayData {
    pub fn friend(&self, id: &str) -> Option<&Friend> {
        self.friends.iter().find(|f| f.id == id)
    }
    pub fn friend_mut(&mut self, id: &str) -> Option<&mut Friend> {
        self.friends.iter_mut().find(|f| f.id == id)
    }
    pub fn unread_total(&self) -> u32 {
        self.threads.iter().map(|t| t.unread).sum()
    }
    /// Friends badge: a pending invite or any friend request.
    pub fn friends_badge(&self) -> bool {
        self.invite.as_ref().is_some_and(|i| !i.joining) || !self.requests.is_empty()
    }
    /// Rewards badge: a free reward is ready to claim.
    pub fn rewards_badge(&self) -> bool {
        self.rewards.iter().any(|r| r.state == RewardState::Ready && r.cost == 0)
    }
    pub fn thread(&self, id: &str) -> Option<&ChatThread> {
        self.threads.iter().find(|t| t.id == id)
    }

    /// Placeholder data for the services `dmx` does not serve yet (and the full `--preview` demo).
    pub fn placeholder() -> Self {
        fn f(id: &str, name: &str, tint: AvatarTint, presence: Presence, status: &str) -> Friend {
            // No `game`: the preview keeps the prototype's Online / Away / Offline grouping.
            Friend { id: id.into(), name: name.into(), tint, presence, status: status.into(), game: None }
        }
        fn msg(from: Sender, time: &str, text: &str) -> ChatEntry {
            ChatEntry::Message { from, time: time.into(), text: text.into() }
        }
        fn ch(id: &str, title: &str, current: u64, target: u64, xp: u64, meta: Option<&str>) -> Challenge {
            let (desc, meta) = (String::new(), meta.map(Into::into));
            Challenge { id: id.into(), title: title.into(), desc, current, target, xp, meta, completed: false }
        }
        fn rw(id: &str, title: &str, sub: &str, cost: u64, state: RewardState) -> Reward {
            Reward { id: id.into(), title: title.into(), sub: sub.into(), cost, state, rarity: None, source: None }
        }
        fn ach(title: &str, desc: &str, when: &str) -> Achievement {
            Achievement { title: title.into(), desc: desc.into(), when: when.into(), progress: None }
        }
        fn thread(id: &str, name: &str, kind: ThreadKind, unread: u32, entries: Vec<ChatEntry>) -> ChatThread {
            ChatThread { id: id.into(), name: name.into(), kind, unread, entries }
        }
        let direct = |id: &str| ThreadKind::Direct(id.into());
        let by = |id: &str| Sender::Friend(id.into());
        use AvatarTint::*;
        use Presence::*;
        OverlayData {
            game_title: Some("Rainbow Six Siege".into()),
            self_name: "spiiritual".into(),
            self_id: "me".into(),
            friends: vec![
                f("k", "Kestrel_9", Moss, Online, "In Siege · lobby 2/5"),
                f("m", "Moth.exe", Plum, Online, "In Siege · in match"),
                f("v", "Vireo", Slate, Online, "Online"),
                f("l", "lowtide", Clay, Online, "In UNO · menu"),
                f("b", "Brisk", Olive, Away, "Away · 12m"),
                f("n", "nullbyte", Steel, Offline, "Last seen 2h ago"),
                f("o", "Oaken", Clay, Offline, "Last seen yesterday"),
                f("s", "Sable", Plum, Offline, "Last seen 3d ago"),
            ],
            invite: Some(GameInvite {
                from: "k".into(),
                from_name: "Kestrel_9".into(),
                detail: "Rainbow Six Siege · ranked squad · 2 of 5".into(),
                joining: false,
                invite_id: None,
            }),
            requests: vec![
                FriendRequest { id: "c".into(), name: "Corvid".into(), tint: Steel, sub: "3 mutual friends".into() },
                FriendRequest { id: "h".into(), name: "halcyon.rx".into(), tint: Olive, sub: "Played together today".into() },
            ],
            sent_requests: vec![],
            threads: vec![
                thread("k", "Kestrel_9", direct("k"), 0, vec![
                    msg(by("k"), "9:41", "gg, clean clutch last round"),
                    msg(by("k"), "9:41", "ranked after this one?"),
                    msg(Sender::Me, "9:42", "yeah, two more rounds"),
                    ChatEntry::Invite { from: "k".into(), detail: "Rainbow Six Siege · ranked · 2 of 5".into() },
                    msg(by("k"), "9:44", "hop in when you’re done"),
                ]),
                thread("sq", "Squad · Ranked", ThreadKind::Group(vec!["m".into(), "v".into()]), 2, vec![
                    msg(by("m"), "9:38", "who’s on anchor this half"),
                    msg(by("m"), "9:40", "ready when you are"),
                ]),
                thread("l", "lowtide", direct("l"), 1, vec![msg(by("l"), "9:12", "uno later? need a 4th")]),
                thread("v", "Vireo", direct("v"), 0, vec![
                    msg(by("v"), "Yesterday", "that last round was close"),
                    msg(Sender::Me, "Yesterday", "see you tomorrow"),
                ]),
            ],
            challenges: Challenges {
                level: 42,
                xp: 3450,
                xp_next: 5000,
                weekly: vec![
                    ch("w1", "Win 3 ranked matches", 2, 3, 600, None),
                    ch("w2", "Get 15 headshot kills", 11, 15, 400, None),
                    ch("w4", "Deal 5,000 damage", 3120, 5000, 350, None),
                    ch("w3", "Play 5 matches with a friend", 5, 5, 300, None),
                ],
                limited: vec![
                    ch("l1", "Plant the defuser 5 times", 3, 5, 1000, Some("Seasonal event")),
                    ch("l2", "Win 2 rounds as attacker", 0, 2, 500, Some("Seasonal event")),
                ],
                core: vec![
                    ch("c1", "Reach level 45", 42, 45, 1500, None),
                    ch("c2", "Unlock 40 achievements", 34, 40, 2000, None),
                    ch("c3", "Play 500 matches", 412, 500, 2500, None),
                ],
                weekly_resets: "Resets in 2d 4h".into(),
                limited_ends: "Event ends Dec 7".into(),
                limited_ends_short: "Ends in 18h".into(),
                core_note: "Season-long goals".into(),
            },
            units: 1240,
            rewards: vec![
                rw("r1", "Alpha Pack", "Weekly challenge reward", 0, RewardState::Ready),
                rw("r2", "Daisy weapon charm", "300 Units", 300, RewardState::Ready),
                rw("r3", "Obsidian headgear", "1,000 Units", 1000, RewardState::Ready),
                rw("r4", "Squad banner", "Claimed Nov 28", 0, RewardState::Claimed),
                rw("r5", "Obsidian operator skin", "Reach level 50", 0, RewardState::Locked { level: 42, needed: 50 }),
            ],
            achievements: Achievements {
                unlocked: 34,
                total: 50,
                recent: vec![
                    ach("Breacher", "Destroy 500 reinforced walls", "Nov 30"),
                    ach("Last one standing", "Win a 1v3 clutch", "Nov 28"),
                    ach("Better together", "Win 25 matches in a squad", "Nov 20"),
                ],
                locked: vec![
                    ach("Untouchable", "Win a round without taking damage", ""),
                    ach("Night shift", "Win 10 matches after midnight", ""),
                    ach("Wall of steel", "Reinforce 1,000 walls", ""),
                ],
                hidden: 3,
            },
            club: ClubStatus { ready: true, loading: false, error: None },
        }
    }
}

/// `1,240`-style thousands separators.
pub fn fmt_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands() {
        for (n, s) in [(0, "0"), (999, "999"), (1240, "1,240"), (1_234_567, "1,234,567")] {
            assert_eq!(fmt_thousands(n), s);
        }
    }

    #[test]
    fn placeholder_badges_and_lookups() {
        let d = OverlayData::placeholder();
        assert!(d.friends_badge());
        assert!(d.rewards_badge());
        assert_eq!(d.unread_total(), 3);
        assert_eq!(d.friend("k").unwrap().name, "Kestrel_9");
        assert_eq!(d.achievements.percent(), 68);
        let t = d.thread("v").unwrap();
        assert_eq!(t.last_message().map(|(_, _, txt)| txt), Some("see you tomorrow"));
        assert!(d.challenges.weekly.iter().any(Challenge::done));
    }

    #[test]
    fn challenge_fraction_is_clamped() {
        let c = Challenge { id: "x".into(), title: "t".into(), desc: String::new(), current: 9, target: 3, xp: 1, meta: None, completed: false };
        assert_eq!(c.fraction(), 1.0);
        assert!(c.done());
        let z = Challenge { target: 0, current: 0, ..c.clone() };
        assert_eq!(z.fraction(), 1.0);
        // Ubisoft's word counts even when the counter lags behind.
        let early = Challenge { current: 1, target: 3, completed: true, ..c };
        assert!(early.done());
        assert!(!Challenge { completed: false, ..early }.done());
    }

    #[test]
    fn tint_is_stable() {
        assert_eq!(AvatarTint::for_name("Corvid"), AvatarTint::for_name("Corvid"));
    }
}
