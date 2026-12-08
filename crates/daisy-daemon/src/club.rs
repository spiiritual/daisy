//! The Club panel: the player's Ubisoft Connect level, XP and Units, and the running game's challenges, rewards and
//! achievements, from the Ubisoft Connect GraphQL API (`POST
//! https://public-ubiservices.ubi.com/v1/profiles/me/uplay/graphql`), with the queries Ubisoft Connect's own web UI
//! sends (checked live against Siege, UNO, Watch Dogs 2 and XDefiant).
//!
//! Games are named by their Ubisoft Connect space id: demux's `OwnedGame.30` ([`AccountSession::game_space_id`],
//! Siege PC's is `0d2ae42d-…`), else the `viewer { games }` entry whose PC `applicationId` is the game's. A resolver
//! error (`NOT_FOUND`, …) comes back as HTTP 200 with `errors`; validation errors as HTTP 400.
//!
//! Fetched once the game's session is ready (after `InitReq`, like friends: never during the launch or the Denuvo
//! activation), and again on [`daisy_ipc::UiCommand::RefreshClub`] and after a redeem.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use daisy_ipc::{AchievementInfo, ChallengeInfo, ClubInfo, MetaProgressionInfo, RewardInfo};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::auth::{AccountSession, UBISERVICES_URL};
use crate::handler::AppState;
use crate::ubiapi::{ApiError, UbiApi};

pub const GRAPHQL_URL: &str = "https://public-ubiservices.ubi.com/v1/profiles/me/uplay/graphql";

/// Pages of standard achievements read at most (100 each).
const MAX_ACHIEVEMENT_PAGES: usize = 10;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ───────────────────────────── queries ─────────────────────────────

pub const VIEWER_GAMES: &str =
    "query ViewerGames { viewer { id games { totalCount nodes { id spaceId name platform { id type name applicationId } } } } }";

pub const GET_META_PROGRESSION: &str = "query GetMetaProgression { viewer { id level xp nextLevelXp levelProgression } }";

const CLASSIC_FRAGMENT: &str = "fragment ClassicChallengeFragment on ClassicChallenge { id challengeId description name xpPrize targetCompletion icon viewer { meta { id completionDate isCompleted currentCompletion } } }";
pub const GET_CLASSIC_CHALLENGES: &str = "query GetClassicChallenges($spaceId: String!) { game(spaceId: $spaceId) { id viewer { meta { id classicChallenges { totalCount totalXpCount completedCount xpEarnedCount nodes { ...ClassicChallengeFragment } } } } } }";

const PERIODIC_FRAGMENT: &str = "fragment PeriodicChallengeFragment on PeriodicChallenge { id challengeId startDate endDate isExpired xpPrize operation description imageUrl name previewUrl target: valueV2 type currencyPrizes: prizes(filterBy: { type: CURRENCY }) { nodes { id imageUrl name } } itemPrizes: prizes(filterBy: { type: ITEM }) { nodes { id imageUrl name } } rewardPrizes: prizes(filterBy: { type: REWARD }) { nodes { id imageUrl name } } viewer { meta { id isActivated isCollectible isCompleted isInProgress completedTimesTotal contribution progressPercentage progress: progressV2 } } thresholds { totalCount nodes { id value: valueV2 cumulatedValue: cumulatedValueV2 xpPrize viewer { meta { id isCollected isCollectible } } } } }";
pub const GET_PERIODIC_CHALLENGES: &str = "query GetPeriodicChallenges($spaceId: String!) { game(spaceId: $spaceId) { id viewer { meta { id periodicChallenges { totalCount collectiblePrizesCount challenges: nodes { ...PeriodicChallengeFragment } } } } } }";

const ACHIEVEMENT_FRAGMENT: &str =
    "fragment AchievementFragment on Achievement { id achievementId title description icon viewer { meta { id completionDate isCompleted } } }";
pub const GET_ACHIEVEMENTS: &str = "query GetAchievements($spaceId: String!, $productId: Int) { game(spaceId: $spaceId) { id viewer { meta { id achievements(productId: $productId) { totalCount completedCount nodes { ...AchievementFragment } } } } } }";

const PLAYER_ACHIEVEMENT_FRAGMENT: &str = "fragment PlayerAchievementFragment on StandardAchievement { id achievementDefinitionId name description completedIconUrl notCompletedIconUrl secretIconUrl isSecretUntilCompletion difficultyGrade targetValue productType viewer { meta { id isCompleted completedAt currentValue } } }";
pub const GET_PLAYER_ACHIEVEMENTS: &str = "query GetPlayerAchievements($spaceId: String!, $nextToken: String) { game(spaceId: $spaceId) { id name viewer { meta { id standardAchievements(limit: 100, nextToken: $nextToken) { nextToken totalCount nodes { ...PlayerAchievementFragment } } } } } }";

const REWARD_FRAGMENT: &str = "fragment RewardsDetailsFragment on Reward { id cost count description imageUrl isNew name rarity rarityName rarityColor rewardId spaceId viewer { meta { id source isLocked redeemedCount isRedeemed currentCost } } }";
pub const GET_REWARD_LIST: &str = "query GetRewardList($spaceId: String!) { viewer { id unitsBalance game(spaceId: $spaceId) { node { id name } meta { id rewards(orderBy: [{ field: COST, direction: DESC }]) { nodes { ...RewardsDetailsFragment } } } } } }";

/// Ubisoft Connect's own `RedeemRewardMutation`, asking back only what the panel updates.
pub const REDEEM_REWARD: &str = "mutation RedeemRewardMutation($rewardId: String!, $spaceId: String!, $source: String!) { redeemReward(rewardId: $rewardId, spaceId: $spaceId, source: $source) { user { id unitsBalance } rewardEdge { meta { id rewardId isLocked redeemedCount isRedeemed } } } }";

/// `query` with the fragment it spreads.
fn with_fragment(query: &str, fragment: &str) -> String {
    format!("{query} {fragment}")
}

// ───────────────────────────── parsing ─────────────────────────────

/// A number that may come as an integer, a float or a string.
fn num(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    v.as_u64()
        .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f.round() as u64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()).filter(|f| f.is_finite() && *f >= 0.0).map(|f| f.round() as u64))
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string()
}

fn opt_text(v: &Value, key: &str) -> Option<String> {
    Some(text(v, key)).filter(|s| !s.is_empty())
}

/// An id that may be a string or a number.
fn id_of(v: &Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|k| v.get(*k))
        .find_map(|x| x.as_str().map(String::from).filter(|s| !s.is_empty()).or_else(|| x.as_u64().map(|n| n.to_string())))
        .unwrap_or_default()
}

fn flag(v: &Value, pointer: &str) -> Option<bool> {
    v.pointer(pointer).and_then(Value::as_bool)
}

fn nodes<'a>(v: &'a Value, pointer: &str) -> &'a [Value] {
    v.pointer(pointer).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

/// `GetMetaProgression` → (level, xp, nextLevelXp).
pub fn parse_progression(data: &Value) -> Option<(u32, u64, u64)> {
    let v = data.get("viewer")?;
    let level = num(v.get("level"))? as u32;
    Some((level, num(v.get("xp")).unwrap_or(0), num(v.get("nextLevelXp")).unwrap_or(0)))
}

/// `GetClassicChallenges`.
pub fn parse_classic(data: &Value) -> Vec<ChallengeInfo> {
    nodes(data, "/game/viewer/meta/classicChallenges/nodes")
        .iter()
        .map(|c| ChallengeInfo {
            id: id_of(c, &["challengeId", "id"]),
            name: text(c, "name"),
            description: text(c, "description"),
            periodic: false,
            completed: flag(c, "/viewer/meta/isCompleted").unwrap_or(false),
            progress: num(c.pointer("/viewer/meta/currentCompletion")).unwrap_or(0),
            target: num(c.get("targetCompletion")).unwrap_or(0),
            xp_prize: num(c.get("xpPrize")).unwrap_or(0) as u32,
            prize_label: None,
            end_date: None,
        })
        .collect()
}

/// A stable panel order, so a refresh never reshuffles the list (Ubisoft returns periodic challenges in a varying
/// order): open before completed, then time-limited ones by when they end, then by name and id.
pub fn sort_challenges(list: &mut [ChallengeInfo]) {
    list.sort_by(|a, b| {
        (a.completed, !a.periodic, a.end_date.as_deref(), a.name.as_str(), a.id.as_str()).cmp(&(
            b.completed,
            !b.periodic,
            b.end_date.as_deref(),
            b.name.as_str(),
            b.id.as_str(),
        ))
    });
}

/// `GetPeriodicChallenges`: the ones not yet expired.
pub fn parse_periodic(data: &Value) -> Vec<ChallengeInfo> {
    nodes(data, "/game/viewer/meta/periodicChallenges/challenges")
        .iter()
        .filter(|c| c.get("isExpired").and_then(Value::as_bool) != Some(true))
        .map(|c| {
            let prize = ["itemPrizes", "currencyPrizes", "rewardPrizes"]
                .iter()
                .find_map(|k| nodes(c, &format!("/{k}/nodes")).iter().find_map(|p| opt_text(p, "name")));
            ChallengeInfo {
                id: id_of(c, &["challengeId", "id"]),
                name: text(c, "name"),
                description: text(c, "description"),
                periodic: true,
                completed: flag(c, "/viewer/meta/isCompleted").unwrap_or(false),
                progress: num(c.pointer("/viewer/meta/progress")).unwrap_or(0),
                target: num(c.get("target")).unwrap_or(0),
                xp_prize: num(c.get("xpPrize")).unwrap_or(0) as u32,
                prize_label: prize,
                end_date: opt_text(c, "endDate"),
            }
        })
        .collect()
}

/// `GetRewardList` → (Units balance, rewards).
pub fn parse_rewards(data: &Value) -> (Option<u32>, Vec<RewardInfo>) {
    let units = num(data.pointer("/viewer/unitsBalance")).map(|u| u as u32);
    let rewards = nodes(data, "/viewer/game/meta/rewards/nodes")
        .iter()
        .map(|r| RewardInfo {
            id: id_of(r, &["rewardId", "id"]),
            name: text(r, "name"),
            description: text(r, "description"),
            cost: num(r.pointer("/viewer/meta/currentCost")).or_else(|| num(r.get("cost"))).unwrap_or(0) as u32,
            rarity: opt_text(r, "rarityName").or_else(|| opt_text(r, "rarity")),
            redeemed: flag(r, "/viewer/meta/isRedeemed").unwrap_or(false),
            // As Ubisoft's web UI: unknown counts as locked.
            locked: flag(r, "/viewer/meta/isLocked").unwrap_or(true),
            source: r.pointer("/viewer/meta/source").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from),
        })
        .filter(|r| !r.id.is_empty())
        .collect();
    (units, rewards)
}

/// `GetAchievements` (the game's classic Ubisoft Connect achievements).
pub fn parse_achievements(data: &Value) -> Vec<AchievementInfo> {
    nodes(data, "/game/viewer/meta/achievements/nodes")
        .iter()
        .map(|a| AchievementInfo {
            id: id_of(a, &["achievementId", "id"]),
            name: text(a, "title"),
            description: text(a, "description"),
            completed: flag(a, "/viewer/meta/isCompleted").unwrap_or(false),
            completed_at: a.pointer("/viewer/meta/completionDate").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from),
            progress: None,
            target: None,
        })
        .collect()
}

/// `GetPlayerAchievements` (standard achievements) → (achievements, next page token).
pub fn parse_player_achievements(data: &Value) -> (Vec<AchievementInfo>, Option<String>) {
    let list = nodes(data, "/game/viewer/meta/standardAchievements/nodes")
        .iter()
        .map(|a| {
            let target = num(a.get("targetValue"));
            let counted = target.is_some_and(|t| t > 1);
            AchievementInfo {
                id: id_of(a, &["achievementDefinitionId", "id"]),
                name: text(a, "name"),
                description: text(a, "description"),
                completed: flag(a, "/viewer/meta/isCompleted").unwrap_or(false),
                completed_at: a.pointer("/viewer/meta/completedAt").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from),
                progress: counted.then(|| num(a.pointer("/viewer/meta/currentValue")).unwrap_or(0)),
                target: target.filter(|_| counted),
            }
        })
        .collect();
    let next = data.pointer("/game/viewer/meta/standardAchievements/nextToken").and_then(Value::as_str).filter(|t| !t.is_empty()).map(String::from);
    (list, next)
}

/// `ViewerGames` → the space id of the PC game whose UbiServices application id is `app_id`.
pub fn space_for_app(data: &Value, app_id: &str) -> Option<String> {
    nodes(data, "/viewer/games/nodes")
        .iter()
        .find(|g| g.pointer("/platform/applicationId").and_then(Value::as_str).is_some_and(|a| a.eq_ignore_ascii_case(app_id)))
        .and_then(|g| opt_text(g, "spaceId"))
}

/// `RedeemRewardMutation` → (new Units balance, the reward now counts as redeemed).
pub fn parse_redeemed(data: &Value) -> (Option<u32>, Option<bool>) {
    let r = data.get("redeemReward").unwrap_or(&Value::Null);
    (num(r.pointer("/user/unitsBalance")).map(|u| u as u32), flag(r, "/rewardEdge/meta/isRedeemed"))
}

// ───────────────────────────── backend ─────────────────────────────

/// The Club's data source (production: [`UbiClub`]).
#[async_trait]
pub trait ClubBackend: Send + Sync {
    /// Run a GraphQL operation; its `data`.
    async fn graphql(&self, s: &AccountSession, operation: &str, query: &str, variables: Value) -> Result<Value, ApiError>;
    /// The Units balance (REST), for when no game space is known.
    async fn units(&self, s: &AccountSession) -> Result<u32, ApiError>;
}

pub struct UbiClub {
    api: Arc<UbiApi>,
    graphql_url: String,
    ubiservices: String,
}

impl UbiClub {
    pub fn new(api: Arc<UbiApi>) -> Self {
        Self { api, graphql_url: GRAPHQL_URL.into(), ubiservices: UBISERVICES_URL.into() }
    }
}

#[async_trait]
impl ClubBackend for UbiClub {
    async fn graphql(&self, s: &AccountSession, operation: &str, query: &str, variables: Value) -> Result<Value, ApiError> {
        self.api.graphql(&self.graphql_url, s, operation, query, variables).await
    }

    async fn units(&self, s: &AccountSession) -> Result<u32, ApiError> {
        if s.profile_id.is_empty() || !s.profile_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Err(ApiError::NotSignedIn);
        }
        let url = format!("{}/v1/profiles/{}/global/ubiconnect/economy/api/units", self.ubiservices, s.profile_id);
        let v = self.api.send_json(self.api.request(reqwest::Method::GET, &url, s)).await?;
        num(v.get("units")).map(|u| u as u32).ok_or_else(|| ApiError::Decode("no units".into()))
    }
}

// ───────────────────────────── state ─────────────────────────────

/// The Club for one game session.
#[derive(Default)]
pub struct ClubState {
    backend: Option<Arc<dyn ClubBackend>>,
    info: Mutex<ClubInfo>,
    /// The game's space id, once resolved.
    space: Mutex<Option<String>>,
    refresh: Notify,
    /// [`run`] is following refresh requests.
    running: AtomicBool,
}

impl ClubState {
    pub fn new(backend: Arc<dyn ClubBackend>) -> Self {
        Self { backend: Some(backend), ..Default::default() }
    }

    pub fn backend(&self) -> Option<&Arc<dyn ClubBackend>> {
        self.backend.as_ref()
    }

    pub fn info(&self) -> ClubInfo {
        lock(&self.info).clone()
    }

    fn update<R>(&self, f: impl FnOnce(&mut ClubInfo) -> R) -> R {
        f(&mut lock(&self.info))
    }

    /// Ask [`run`] to fetch again; `false` if it isn't running (no session yet, or no backend).
    pub fn refresh(&self) -> bool {
        let running = self.running.load(Ordering::SeqCst);
        if running {
            self.refresh.notify_one();
        }
        running
    }
}

/// What failed in a fetch, for the panel's error line.
fn failure_message(failed: &[(&str, ApiError)]) -> Option<String> {
    let (_, first) = failed.first()?;
    let mut parts: Vec<&str> = failed.iter().map(|(what, _)| *what).collect();
    parts.dedup();
    Some(format!("Couldn't load {}: {}", parts.join(", "), first.user_message()))
}

impl AppState {
    /// The Club panel's state (for snapshots).
    pub fn club_info(&self) -> ClubInfo {
        self.club().info()
    }

    fn publish_club(&self) {
        self.emit(self.club().info().to_event());
    }

    /// The game's Connect space id: demux's `OwnedGame.30` when it came with the game ticket, else looked up in
    /// `viewer { games }` by the game's application id. Cached for the session.
    async fn club_space(&self, backend: &dyn ClubBackend, s: &AccountSession) -> Result<Option<String>, ApiError> {
        if let Some(sp) = lock(&self.club().space).clone() {
            return Ok(Some(sp));
        }
        let found = match s.game_space_id.clone() {
            Some(sp) => Some(sp),
            None => {
                let app = s.game_app_id.clone().or_else(|| crate::auth::game_app_id(self.product_id()).map(String::from));
                match app {
                    Some(app) => {
                        let games = backend.graphql(s, "ViewerGames", VIEWER_GAMES, json!({})).await?;
                        space_for_app(&games, &app)
                    }
                    None => None,
                }
            }
        };
        tracing::info!(product_id = self.product_id(), space_id = ?found, from_demux = s.game_space_id.is_some(), "club: the game's Ubisoft Connect space");
        if let Some(sp) = &found {
            *lock(&self.club().space) = Some(sp.clone());
        }
        Ok(found)
    }

    /// Fetch everything the Club panel shows and tell UI clients (a `loading` update first). Parts that fail leave
    /// their list empty and are named in `error`.
    pub async fn fetch_club(&self, backend: &dyn ClubBackend) {
        let Some(s) = self.session() else { return };
        let started = Instant::now();
        self.club().update(|c| c.loading = true);
        self.publish_club();
        let mut failed: Vec<(&str, ApiError)> = Vec::new();
        let space = match self.club_space(backend, &s).await {
            Ok(sp) => sp,
            Err(e) => {
                failed.push(("this game", e));
                None
            }
        };
        let progression = async {
            let d = backend.graphql(&s, "GetMetaProgression", GET_META_PROGRESSION, json!({})).await?;
            parse_progression(&d).ok_or_else(|| ApiError::Decode("no level".into()))
        };
        let mut info = ClubInfo::default();
        match space {
            Some(space) => {
                let vars = json!({ "spaceId": space });
                let (q_classic, q_periodic, q_rewards) = (
                    with_fragment(GET_CLASSIC_CHALLENGES, CLASSIC_FRAGMENT),
                    with_fragment(GET_PERIODIC_CHALLENGES, PERIODIC_FRAGMENT),
                    with_fragment(GET_REWARD_LIST, REWARD_FRAGMENT),
                );
                let classic = backend.graphql(&s, "GetClassicChallenges", &q_classic, vars.clone());
                let periodic = backend.graphql(&s, "GetPeriodicChallenges", &q_periodic, vars.clone());
                let rewards = backend.graphql(&s, "GetRewardList", &q_rewards, vars.clone());
                let achievements = self.fetch_achievements(backend, &s, &space);
                let (progression, classic, periodic, rewards, achievements) = tokio::join!(progression, classic, periodic, rewards, achievements);
                let mut units = None;
                match rewards {
                    Ok(d) => {
                        let (u, list) = parse_rewards(&d);
                        (units, info.rewards) = (u, list);
                    }
                    Err(e) => failed.push(("rewards", e)),
                }
                for r in [classic.map(|d| parse_classic(&d)), periodic.map(|d| parse_periodic(&d))] {
                    match r {
                        Ok(list) => info.challenges.extend(list),
                        Err(e) => failed.push(("challenges", e)),
                    }
                }
                sort_challenges(&mut info.challenges);
                match achievements {
                    Ok(list) => info.achievements = list,
                    Err(e) => failed.push(("achievements", e)),
                }
                if units.is_none() {
                    units = backend.units(&s).await.inspect_err(|e| tracing::warn!(error = %e, "club: no Units balance")).ok();
                }
                match progression {
                    Ok((level, xp, next)) => info.progression = Some(MetaProgressionInfo { level, xp, next_level_xp: next, units: units.unwrap_or(0) }),
                    Err(e) => failed.push(("your level", e)),
                }
            }
            None => {
                let (progression, units) = tokio::join!(progression, backend.units(&s));
                match progression {
                    Ok((level, xp, next)) => info.progression = Some(MetaProgressionInfo { level, xp, next_level_xp: next, units: units.unwrap_or(0) }),
                    Err(e) => failed.push(("your level", e)),
                }
                if failed.is_empty() {
                    info.error = Some("Couldn't find this game on Ubisoft Connect, so there are no challenges or rewards to show".into());
                }
            }
        }
        if info.error.is_none() {
            info.error = failure_message(&failed);
        }
        tracing::info!(
            challenges = info.challenges.len(),
            rewards = info.rewards.len(),
            achievements = info.achievements.len(),
            level = ?info.progression.map(|p| p.level),
            failed = failed.len(),
            ms = started.elapsed().as_millis() as u64,
            "club: fetched"
        );
        *lock(&self.club().info) = info;
        self.publish_club();
    }

    /// The game's achievements: the classic list, else (none, or an error) the standard achievements.
    async fn fetch_achievements(&self, backend: &dyn ClubBackend, s: &AccountSession, space: &str) -> Result<Vec<AchievementInfo>, ApiError> {
        let vars = json!({ "spaceId": space, "productId": self.product_id() });
        let classic = backend.graphql(s, "GetAchievements", &with_fragment(GET_ACHIEVEMENTS, ACHIEVEMENT_FRAGMENT), vars).await.map(|d| parse_achievements(&d));
        match classic {
            Ok(list) if !list.is_empty() => return Ok(list),
            Ok(_) => {}
            Err(e) => tracing::info!(error = %e, "club: no classic achievements; trying standard ones"),
        }
        let (mut all, mut token) = (Vec::new(), None::<String>);
        for _ in 0..MAX_ACHIEVEMENT_PAGES {
            let vars = json!({ "spaceId": space, "nextToken": token });
            let d = backend.graphql(s, "GetPlayerAchievements", &with_fragment(GET_PLAYER_ACHIEVEMENTS, PLAYER_ACHIEVEMENT_FRAGMENT), vars).await?;
            let (list, next) = parse_player_achievements(&d);
            all.extend(list);
            match next {
                Some(t) if Some(&t) != token.as_ref() => token = Some(t),
                _ => break,
            }
        }
        Ok(all)
    }

    /// [`daisy_ipc::UiCommand::RedeemReward`]: spend Units on a reward of the running game. Only a reward the panel
    /// lists, unlocked and affordable (the same guard as Ubisoft's web UI); the toast text.
    pub async fn redeem_reward(&self, reward_id: &str, source: Option<String>) -> Result<String, String> {
        let Some(s) = self.session() else { return Err("Not signed in to Ubisoft".into()) };
        let Some(backend) = self.club().backend().cloned() else { return Err("Rewards aren't available".into()) };
        let info = self.club().info();
        let Some(reward) = info.rewards.iter().find(|r| r.id == reward_id).cloned() else {
            return Err("That reward isn't in the list; refresh and try again".into());
        };
        if reward.locked {
            return Err(format!("{} is locked", reward.name));
        }
        let units = info.progression.map(|p| p.units);
        if units.is_some_and(|u| u < reward.cost) {
            return Err(format!("Not enough Units for {} ({} needed)", reward.name, reward.cost));
        }
        let Some(source) = source.filter(|s| !s.is_empty()).or_else(|| reward.source.clone()) else {
            return Err(format!("{} can't be redeemed here", reward.name));
        };
        let space = match self.club_space(backend.as_ref(), &s).await {
            Ok(Some(sp)) => sp,
            Ok(None) => return Err("This game has no Ubisoft Connect rewards".into()),
            Err(e) => return Err(format!("Couldn't redeem {}: {}", reward.name, e.user_message())),
        };
        let vars = json!({ "rewardId": reward.id, "spaceId": space, "source": source });
        let data = backend.graphql(&s, "RedeemRewardMutation", REDEEM_REWARD, vars).await.map_err(|e| format!("Couldn't redeem {}: {}", reward.name, e.user_message()))?;
        let (balance, redeemed) = parse_redeemed(&data);
        tracing::info!(units = ?balance, ?redeemed, "club: reward redeemed");
        self.club().update(|c| {
            if let (Some(p), Some(b)) = (c.progression.as_mut(), balance) {
                p.units = b;
            }
            if let Some(r) = c.rewards.iter_mut().find(|r| r.id == reward.id) {
                r.redeemed = redeemed.unwrap_or(true);
            }
        });
        self.publish_club();
        // The full list again (counts, unlocks), in the background.
        self.club().refresh();
        Ok(format!("Redeemed {}", reward.name))
    }
}

/// A game session's Club: once signed in, fetch, then fetch again on every refresh request. Ends with the session
/// (the caller owns the task). Does nothing without a backend.
pub async fn run(state: Arc<AppState>) {
    let Some(backend) = state.club().backend().cloned() else { return };
    let mut sessions = state.subscribe_session();
    if sessions.wait_for(Option::is_some).await.is_err() {
        return;
    }
    drop(sessions);
    state.club().running.store(true, Ordering::SeqCst);
    loop {
        state.fetch_club(backend.as_ref()).await;
        state.club().refresh.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenges_sort_stably_open_and_expiring_first() {
        let ch = |id: &str, periodic: bool, completed: bool, end: Option<&str>| ChallengeInfo {
            id: id.into(),
            name: format!("n{id}"),
            periodic,
            completed,
            end_date: end.map(Into::into),
            ..Default::default()
        };
        let mut a = vec![
            ch("4", false, true, None),
            ch("3", false, false, None),
            ch("2", true, false, Some("2026-12-10T17:00:00Z")),
            ch("1", true, false, Some("2026-12-09T17:00:00Z")),
            ch("0", true, true, Some("2026-12-08T17:00:00Z")),
        ];
        let mut b = a.clone();
        b.reverse();
        sort_challenges(&mut a);
        sort_challenges(&mut b);
        assert_eq!(a, b, "input order never matters");
        assert_eq!(a.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["1", "2", "3", "0", "4"]);
    }

    #[test]
    fn progression_and_rewards_parse_the_live_shapes() {
        let d = json!({"viewer": {"id": "x", "level": 36, "xp": 17850, "nextLevelXp": 18000, "levelProgression": 0.99}});
        assert_eq!(parse_progression(&d), Some((36, 17850, 18000)));
        assert_eq!(parse_progression(&json!({"viewer": {}})), None);

        let d = json!({"viewer": {"id": "x", "unitsBalance": 110, "game": {"node": {"id": "g", "name": "Siege"}, "meta": {"id": "m", "rewards": {"nodes": [
            {"id": "n1", "rewardId": "r1", "cost": 140, "count": 1, "name": "7-Day Booster", "description": "d", "rarity": "LEGENDARY", "rarityName": "Legendary",
             "viewer": {"meta": {"id": "v", "source": "UbiConnect", "isLocked": false, "redeemedCount": 0, "isRedeemed": false, "currentCost": 120}}},
            {"id": "n2", "rewardId": 77, "cost": 20, "name": "Charm", "viewer": {"meta": {"isRedeemed": true}}}
        ]}}}}});
        let (units, rewards) = parse_rewards(&d);
        assert_eq!(units, Some(110));
        assert_eq!(rewards[0], RewardInfo {
            id: "r1".into(),
            name: "7-Day Booster".into(),
            description: "d".into(),
            cost: 120,
            rarity: Some("Legendary".into()),
            redeemed: false,
            locked: false,
            source: Some("UbiConnect".into()),
        });
        assert_eq!((rewards[1].id.as_str(), rewards[1].cost, rewards[1].redeemed, rewards[1].locked, rewards[1].source.as_deref()), ("77", 20, true, true, None));
    }

    #[test]
    fn challenges_parse_classic_and_unexpired_periodic() {
        let classic = json!({"game": {"id": "g", "viewer": {"meta": {"id": "m", "classicChallenges": {"totalCount": 1, "nodes": [
            {"id": "c", "challengeId": "uno-1", "name": "Play 10 games", "description": "d", "xpPrize": 25, "targetCompletion": 10,
             "viewer": {"meta": {"isCompleted": false, "currentCompletion": 4}}}]}}}}});
        let c = parse_classic(&classic);
        assert_eq!((c[0].id.as_str(), c[0].progress, c[0].target, c[0].xp_prize, c[0].periodic), ("uno-1", 4, 10, 25, false));

        let periodic = json!({"game": {"id": "g", "viewer": {"meta": {"id": "m", "periodicChallenges": {"totalCount": 2, "challenges": [
            {"id": "p", "challengeId": "smg", "name": "Competitive SMG Master", "description": "d", "isExpired": false, "xpPrize": null,
             "target": "7", "endDate": "2026-12-15T09:00:00.000Z", "itemPrizes": {"nodes": [{"id": "i", "name": "Renown"}]},
             "currencyPrizes": {"nodes": []}, "viewer": {"meta": {"isCompleted": false, "progress": 3.0}}},
            {"id": "q", "challengeId": "old", "name": "Old", "isExpired": true}]}}}}});
        let p = parse_periodic(&periodic);
        assert_eq!(p.len(), 1, "expired challenges are left out");
        assert_eq!(p[0], ChallengeInfo {
            id: "smg".into(),
            name: "Competitive SMG Master".into(),
            description: "d".into(),
            periodic: true,
            completed: false,
            progress: 3,
            target: 7,
            xp_prize: 0,
            prize_label: Some("Renown".into()),
            end_date: Some("2026-12-15T09:00:00.000Z".into()),
        });
    }

    #[test]
    fn achievements_parse_both_kinds() {
        let legacy = json!({"game": {"viewer": {"meta": {"achievements": {"totalCount": 2, "nodes": [
            {"id": "a", "achievementId": 1, "title": "First", "description": "d", "viewer": {"meta": {"isCompleted": true, "completionDate": "2024-02-12T21:22:42"}}},
            {"id": "b", "achievementId": 2, "title": "Second", "description": "", "viewer": {"meta": {"isCompleted": false, "completionDate": null}}}]}}}}});
        let a = parse_achievements(&legacy);
        assert_eq!((a[0].id.as_str(), a[0].name.as_str(), a[0].completed, a[0].completed_at.as_deref()), ("1", "First", true, Some("2024-02-12T21:22:42")));
        assert_eq!((a[1].completed, a[1].completed_at.clone()), (false, None));

        let standard = json!({"game": {"viewer": {"meta": {"standardAchievements": {"nextToken": "p2", "nodes": [
            {"id": "x", "achievementDefinitionId": "def-1", "name": "Bronze", "description": "d", "difficultyGrade": "bronze", "targetValue": 1,
             "viewer": {"meta": {"isCompleted": true, "completedAt": "2025-01-01T00:00:00Z", "currentValue": 1}}},
            {"id": "y", "achievementDefinitionId": "def-2", "name": "Grind", "targetValue": 50, "viewer": {"meta": {"isCompleted": false, "currentValue": 12}}}]}}}}});
        let (s, next) = parse_player_achievements(&standard);
        assert_eq!(next.as_deref(), Some("p2"));
        assert_eq!((s[0].id.as_str(), s[0].progress, s[0].target), ("def-1", None, None), "a one-step achievement has no counter");
        assert_eq!((s[1].progress, s[1].target), (Some(12), Some(50)));
    }

    #[test]
    fn spaces_resolve_by_application_id_and_redeems_parse() {
        let games = json!({"viewer": {"games": {"totalCount": 2, "nodes": [
            {"id": "1", "spaceId": "old-space", "name": "Siege", "platform": {"type": "PS4", "applicationId": "aaaa"}},
            {"id": "2", "spaceId": "0d2ae42d-4c27-4cb7-af6c-2099062302bb", "name": "Siege", "platform": {"type": "PC", "applicationId": "E3D5EA9E-50BD-43B7-88BF-39794F4E3D40"}}]}}});
        assert_eq!(space_for_app(&games, "e3d5ea9e-50bd-43b7-88bf-39794f4e3d40").as_deref(), Some("0d2ae42d-4c27-4cb7-af6c-2099062302bb"));
        assert_eq!(space_for_app(&games, "nope"), None);
        let r = json!({"redeemReward": {"user": {"id": "u", "unitsBalance": 90}, "rewardEdge": {"meta": {"id": "m", "isRedeemed": true}}}});
        assert_eq!(parse_redeemed(&r), (Some(90), Some(true)));
        assert_eq!(num(Some(&json!("12.6"))), Some(13));
        assert_eq!(num(Some(&json!(-1))), None);
    }

    #[test]
    fn failures_name_what_is_missing() {
        assert_eq!(failure_message(&[]), None);
        let m = failure_message(&[("challenges", ApiError::Status(500, String::new())), ("challenges", ApiError::Network("x".into())), ("rewards", ApiError::NotSignedIn)]);
        assert_eq!(m.as_deref(), Some("Couldn't load challenges, rewards: Ubisoft answered HTTP 500"));
    }
}
