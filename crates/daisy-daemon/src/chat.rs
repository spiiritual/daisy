//! Chat: Ubisoft's channel service (`https://channel-service.upc.ubi.com`, chat space [`CHAT_SPACE_ID`]) for the
//! overlay's chat panel, live through the UbiServices notification websocket ([`crate::notifications`]).
//!
//! REST, as Ubisoft Connect's own chat SDK calls it (the GETs checked live; every request carries the session's
//! `ubi_v1` ticket, see [`crate::ubiapi`]):
//! - `GET /v1/profiles/me/channels?spaceId=S[&pageToken=T]` → `{channels: [{id, type: "DM", lastMessageTime,
//!   unreadCount, memberships: [{profileId, membershipType}], metadata?}], nextToken}` (`""`: last page);
//! - `GET /v1/spaces/S/channels/{id}/messages?limit=N[&pageToken=T]` → `{messages: [{id, channelId, authorId, type,
//!   textMessage, createTime}], nextToken}`, newest first;
//! - `POST /v1/spaces/S/channels` `{channel: {parentId: "", metadata: {name: "", topic: ""}, type: "DM"}, members:
//!   [profileId]}` opens a direct message channel;
//! - `POST /v1/spaces/S/channels/{id}/messages` `{channelId, textMessage, type: "TEXT_MESSAGE"}` with
//!   `x-client-trace-id: <uuid>` sends one (answers the message);
//! - `POST /v1/profiles/me/channels/{id}/messages/{messageId}/ack?spaceId=S` `{}` moves the read marker.
//!
//! Live: `upc_channel_message_created` (`content: {message, clientTraceId}`), `upc_channel_created` (`content:
//! {channel}`) and the membership/metadata pushes. Everything here runs inside a game session (the listener's
//! [`crate::listen`] session tasks, or [`AppState::spawn`] for commands) and stops with it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use daisy_ipc::{ChatChannelInfo, ChatMessageInfo, DaemonEvent};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{AccountSession, UBISERVICES_URL};
use crate::handler::AppState;
use crate::notifications::{Notification, NotificationConnector};
use crate::ubiapi::{uuid_v4, ApiError, UbiApi};

pub const CHANNEL_SERVICE_URL: &str = "https://channel-service.upc.ubi.com";
/// Ubisoft Connect's chat space (the one the PC launcher's chat lists channels in).
pub const CHAT_SPACE_ID: &str = "c0539e9c-90ab-4af8-a2d6-ef7b3883f430";
/// The pushes chat listens to (the chat SDK's own set, minus edits and deletions the panel doesn't show).
pub const CHAT_NOTIFICATION_TYPES: [&str; 6] = [
    "upc_channel_message_created",
    "upc_channel_created",
    "upc_channel_memberships_created",
    "upc_channel_membership_updated",
    "upc_channel_membership_deleted",
    "upc_channel_metadata_updated",
];

/// Messages per [`daisy_ipc::UiCommand::LoadChatMessages`] (text messages; other kinds are skipped).
pub const PAGE_LIMIT: usize = 50;
/// After the channel list loads, the latest messages of this many of the most recent channels come with it.
const PREFETCH_CHANNELS: usize = 10;
const PREFETCH_LIMIT: usize = 20;
/// Pages read at most to fill one load (non-text messages don't count), as the SDK does.
const MAX_MESSAGE_PAGES: usize = 5;
const MAX_CHANNEL_PAGES: usize = 20;
/// Messages kept per channel (oldest dropped first).
const MAX_KEPT_MESSAGES: usize = 200;
/// Reconnect back-off for the notification websocket; a connection that lasted [`STABLE`] resets it.
const RECONNECT_MIN: Duration = Duration::from_secs(5);
const RECONNECT_MAX: Duration = Duration::from_secs(300);
const STABLE: Duration = Duration::from_secs(60);

const TEXT_MESSAGE: &str = "TEXT_MESSAGE";
const DIRECT_MESSAGE: &str = "DM";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ───────────────────────────── wire ─────────────────────────────

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WireMembership {
    #[serde(default)]
    pub profile_id: String,
    #[serde(default)]
    pub membership_type: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct WireMetadata {
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WireChannel {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub last_message_time: Option<String>,
    #[serde(default)]
    pub unread_count: Option<u32>,
    #[serde(default)]
    pub memberships: Option<Vec<WireMembership>>,
    #[serde(default)]
    pub metadata: Option<WireMetadata>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WireMessage {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub channel_id: String,
    #[serde(default)]
    pub author_id: String,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub text_message: Option<String>,
    #[serde(default)]
    pub create_time: Option<String>,
}

/// The panel's view of a channel. `me` is the signed-in profile (the other member of a DM is whoever isn't).
pub fn channel_info(c: &WireChannel, me: &str) -> ChatChannelInfo {
    let members = c.memberships.as_deref().unwrap_or_default();
    let other = (c.kind.as_deref() == Some(DIRECT_MESSAGE))
        .then(|| members.iter().find(|m| !m.profile_id.is_empty() && m.profile_id != me).map(|m| m.profile_id.clone()))
        .flatten();
    ChatChannelInfo {
        id: c.id.clone(),
        other_profile_id: other,
        name: c.metadata.as_ref().and_then(|m| m.name.clone()).filter(|n| !n.trim().is_empty()),
        last_message_time: c.last_message_time.clone().filter(|t| !t.is_empty()),
        unread_count: c.unread_count.unwrap_or(0),
        messages: Vec::new(),
    }
}

/// A text message as the panel shows it; `None` for other kinds (joins, invites, renames) and empty ones.
pub fn message_info(m: WireMessage) -> Option<ChatMessageInfo> {
    if m.kind.as_deref() != Some(TEXT_MESSAGE) || m.id.is_empty() || m.channel_id.is_empty() {
        return None;
    }
    let text = m.text_message.filter(|t| !t.is_empty())?;
    Some(ChatMessageInfo { id: m.id, channel_id: m.channel_id, author_id: m.author_id, text, created_at: m.create_time.unwrap_or_default() })
}

/// `{channels, nextToken}`: the channels, and the next page's token (`None` on the last page).
pub fn parse_channel_page(v: &Value) -> Result<(Vec<WireChannel>, Option<String>), ApiError> {
    let channels = v.get("channels").cloned().unwrap_or(Value::Array(vec![]));
    let channels: Vec<WireChannel> = serde_json::from_value(channels).map_err(|e| ApiError::Decode(format!("channels: {e}")))?;
    Ok((channels, next_token(v)))
}

/// `{messages, nextToken}` (newest first, as the service sends them).
pub fn parse_message_page(v: &Value) -> Result<(Vec<WireMessage>, Option<String>), ApiError> {
    let messages = v.get("messages").cloned().unwrap_or(Value::Array(vec![]));
    let messages: Vec<WireMessage> = serde_json::from_value(messages).map_err(|e| ApiError::Decode(format!("messages: {e}")))?;
    Ok((messages, next_token(v)))
}

fn next_token(v: &Value) -> Option<String> {
    v.get("nextToken").and_then(Value::as_str).filter(|t| !t.is_empty()).map(String::from)
}

/// A created channel: `{channel: {…}}` or the channel itself.
pub fn parse_created_channel(v: &Value) -> Option<WireChannel> {
    let c = v.get("channel").filter(|c| c.is_object()).unwrap_or(v);
    serde_json::from_value::<WireChannel>(c.clone()).ok().filter(|c| !c.id.is_empty())
}

/// `{profiles: [{profileId, platformType, nameOnPlatform}]}` → Ubisoft (`uplay`) names by profile id.
pub fn parse_profile_names(v: &Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for p in v.get("profiles").and_then(Value::as_array).into_iter().flatten() {
        let (Some(id), Some(name)) = (p.get("profileId").and_then(Value::as_str), p.get("nameOnPlatform").and_then(Value::as_str)) else { continue };
        let platform = p.get("platformType").and_then(Value::as_str).unwrap_or("uplay");
        if platform == "uplay" && !name.is_empty() {
            out.insert(id.to_string(), name.to_string());
        }
    }
    out
}

// ───────────────────────────── backend ─────────────────────────────

/// The chat service (production: [`ChannelService`]).
#[async_trait]
pub trait ChatBackend: Send + Sync {
    /// Every channel we are a member of.
    async fn channels(&self, s: &AccountSession) -> Result<Vec<WireChannel>, ApiError>;
    /// The latest messages of `channel_id`, newest first: at least `limit` text messages unless the channel has fewer.
    async fn messages(&self, s: &AccountSession, channel_id: &str, limit: usize) -> Result<Vec<WireMessage>, ApiError>;
    /// Open a direct message channel with `profile_id`.
    async fn create_dm(&self, s: &AccountSession, profile_id: &str) -> Result<WireChannel, ApiError>;
    /// Send `text` to `channel_id`; the sent message, when the answer carries it.
    async fn send_text(&self, s: &AccountSession, channel_id: &str, text: &str) -> Result<Option<WireMessage>, ApiError>;
    /// Move our read marker in `channel_id` to `message_id`.
    async fn ack(&self, s: &AccountSession, channel_id: &str, message_id: &str) -> Result<(), ApiError>;
    /// Ubisoft names of `profile_ids` (for DMs with people who aren't friends).
    async fn names(&self, s: &AccountSession, profile_ids: &[String]) -> Result<HashMap<String, String>, ApiError>;
}

/// The production chat service.
pub struct ChannelService {
    api: Arc<UbiApi>,
    base: String,
    ubiservices: String,
    space: String,
}

impl ChannelService {
    pub fn new(api: Arc<UbiApi>) -> Self {
        Self { api, base: CHANNEL_SERVICE_URL.into(), ubiservices: UBISERVICES_URL.into(), space: CHAT_SPACE_ID.into() }
    }

    async fn get(&self, s: &AccountSession, url: &str, query: &[(&str, &str)]) -> Result<Value, ApiError> {
        self.api.send_json(self.api.request(reqwest::Method::GET, url, s).query(query)).await
    }
}

#[async_trait]
impl ChatBackend for ChannelService {
    async fn channels(&self, s: &AccountSession) -> Result<Vec<WireChannel>, ApiError> {
        let url = format!("{}/v1/profiles/me/channels", self.base);
        let (mut all, mut token) = (Vec::new(), None::<String>);
        for _ in 0..MAX_CHANNEL_PAGES {
            let mut q = vec![("spaceId", self.space.as_str())];
            if let Some(t) = token.as_deref() {
                q.push(("pageToken", t));
            }
            let (page, next) = parse_channel_page(&self.get(s, &url, &q).await?)?;
            all.extend(page);
            match next {
                Some(t) if Some(&t) != token.as_ref() => token = Some(t),
                _ => break,
            }
        }
        Ok(all)
    }

    async fn messages(&self, s: &AccountSession, channel_id: &str, limit: usize) -> Result<Vec<WireMessage>, ApiError> {
        let url = format!("{}/v1/spaces/{}/channels/{}/messages", self.base, self.space, path_segment(channel_id)?);
        let limit_s = limit.to_string();
        let (mut all, mut token) = (Vec::new(), None::<String>);
        for _ in 0..MAX_MESSAGE_PAGES {
            let mut q = vec![("limit", limit_s.as_str())];
            if let Some(t) = token.as_deref() {
                q.push(("pageToken", t));
            }
            let (page, next) = parse_message_page(&self.get(s, &url, &q).await?)?;
            all.extend(page);
            let texts = all.iter().filter(|m| m.kind.as_deref() == Some(TEXT_MESSAGE)).count();
            match next {
                Some(t) if texts < limit && Some(&t) != token.as_ref() => token = Some(t),
                _ => break,
            }
        }
        Ok(all)
    }

    async fn create_dm(&self, s: &AccountSession, profile_id: &str) -> Result<WireChannel, ApiError> {
        let url = format!("{}/v1/spaces/{}/channels", self.base, self.space);
        let body = json!({
            "channel": { "parentId": "", "metadata": { "name": "", "topic": "" }, "type": DIRECT_MESSAGE },
            "members": [profile_id],
        });
        let v = self.api.send_json(self.api.request(reqwest::Method::POST, &url, s).body(body.to_string())).await?;
        parse_created_channel(&v).ok_or_else(|| ApiError::Decode("created channel has no id".into()))
    }

    async fn send_text(&self, s: &AccountSession, channel_id: &str, text: &str) -> Result<Option<WireMessage>, ApiError> {
        let url = format!("{}/v1/spaces/{}/channels/{}/messages", self.base, self.space, path_segment(channel_id)?);
        let body = json!({ "channelId": channel_id, "textMessage": text, "type": TEXT_MESSAGE });
        let rb = self.api.request(reqwest::Method::POST, &url, s).header("x-client-trace-id", uuid_v4()).body(body.to_string());
        let v = self.api.send_json(rb).await?;
        let m = v.get("message").filter(|m| m.is_object()).unwrap_or(&v);
        Ok(serde_json::from_value::<WireMessage>(m.clone()).ok().filter(|m| !m.id.is_empty()))
    }

    async fn ack(&self, s: &AccountSession, channel_id: &str, message_id: &str) -> Result<(), ApiError> {
        let url = format!("{}/v1/profiles/me/channels/{}/messages/{}/ack", self.base, path_segment(channel_id)?, path_segment(message_id)?);
        let rb = self.api.request(reqwest::Method::POST, &url, s).query(&[("spaceId", self.space.as_str())]).body("{}");
        self.api.send_json(rb).await.map(drop)
    }

    async fn names(&self, s: &AccountSession, profile_ids: &[String]) -> Result<HashMap<String, String>, ApiError> {
        let mut out = HashMap::new();
        for chunk in profile_ids.chunks(50) {
            let ids = chunk.join(",");
            let v = self.get(s, &format!("{}/v3/profiles", self.ubiservices), &[("profileIds", ids.as_str())]).await?;
            out.extend(parse_profile_names(&v));
        }
        Ok(out)
    }
}

/// An id that is safe as one URL path segment (ids are UUIDs; anything else is refused rather than escaped).
fn path_segment(id: &str) -> Result<&str, ApiError> {
    if !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        Ok(id)
    } else {
        Err(ApiError::Decode("not a valid id".into()))
    }
}

// ───────────────────────────── state ─────────────────────────────

/// What [`ChatBook::add_message`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Added {
    New,
    /// Already there (our own message coming back over the websocket, say).
    Duplicate,
    /// Not in a channel we know: the channel list needs a reload.
    UnknownChannel,
}

/// The channels and what has been loaded of them.
#[derive(Default)]
pub struct ChatBook {
    channels: Vec<ChatChannelInfo>,
    /// Names of DM partners who aren't friends (looked up by profile id).
    names: HashMap<String, String>,
}

impl ChatBook {
    /// The channel list as the service now reports it: messages already loaded stay with their channel.
    pub fn set_channels(&mut self, new: Vec<ChatChannelInfo>) {
        let mut old: HashMap<String, Vec<ChatMessageInfo>> = self.channels.drain(..).map(|c| (c.id, c.messages)).collect();
        self.channels = new
            .into_iter()
            .map(|mut c| {
                c.messages = old.remove(&c.id).unwrap_or_default();
                c
            })
            .collect();
        self.sort();
    }

    /// Add (or replace) one channel, e.g. one just opened.
    pub fn upsert_channel(&mut self, c: ChatChannelInfo) {
        match self.channels.iter_mut().find(|x| x.id == c.id) {
            Some(x) => {
                let messages = std::mem::take(&mut x.messages);
                *x = ChatChannelInfo { messages, ..c };
            }
            None => self.channels.push(c),
        }
        self.sort();
    }

    /// Merge a loaded page (oldest first) into `channel_id`'s messages. `false` if there is no such channel.
    pub fn merge_messages(&mut self, channel_id: &str, page: Vec<ChatMessageInfo>) -> bool {
        let Some(c) = self.channels.iter_mut().find(|c| c.id == channel_id) else { return false };
        for m in page {
            if !c.messages.iter().any(|x| x.id == m.id) {
                c.messages.push(m);
            }
        }
        c.messages.sort_by(|a, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));
        let excess = c.messages.len().saturating_sub(MAX_KEPT_MESSAGES);
        c.messages.drain(..excess);
        true
    }

    /// A new message (live, or one we just sent). One from someone else raises the channel's unread count.
    pub fn add_message(&mut self, m: ChatMessageInfo, me: &str) -> Added {
        let Some(c) = self.channels.iter_mut().find(|c| c.id == m.channel_id) else { return Added::UnknownChannel };
        if c.messages.iter().any(|x| x.id == m.id) {
            return Added::Duplicate;
        }
        if m.author_id != me {
            c.unread_count = c.unread_count.saturating_add(1);
        }
        if !m.created_at.is_empty() && c.last_message_time.as_deref().is_none_or(|t| t < m.created_at.as_str()) {
            c.last_message_time = Some(m.created_at.clone());
        }
        let id = c.id.clone();
        self.merge_messages(&id, vec![m]);
        self.sort();
        Added::New
    }

    /// Everything in `channel_id` has been read. Whether it changed anything.
    pub fn mark_read(&mut self, channel_id: &str) -> bool {
        match self.channels.iter_mut().find(|c| c.id == channel_id) {
            Some(c) if c.unread_count != 0 => {
                c.unread_count = 0;
                true
            }
            _ => false,
        }
    }

    /// Our direct message channel with `profile_id`, if there is one.
    pub fn dm_with(&self, profile_id: &str) -> Option<String> {
        self.channels.iter().find(|c| c.other_profile_id.as_deref() == Some(profile_id)).map(|c| c.id.clone())
    }

    pub fn messages_of(&self, channel_id: &str) -> Option<Vec<ChatMessageInfo>> {
        self.channels.iter().find(|c| c.id == channel_id).map(|c| c.messages.clone())
    }

    /// DM partners whose name we don't know yet (and `known` doesn't either).
    fn unnamed(&self, known: impl Fn(&str) -> bool) -> Vec<String> {
        let mut ids: Vec<String> = self
            .channels
            .iter()
            .filter(|c| c.name.is_none())
            .filter_map(|c| c.other_profile_id.clone())
            .filter(|p| !self.names.contains_key(p) && !known(p))
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// Channels, newest first; a DM without a name of its own is called by `friend_name`, else a looked-up name.
    pub fn view(&self, friend_name: impl Fn(&str) -> Option<String>) -> Vec<ChatChannelInfo> {
        self.channels
            .iter()
            .map(|c| {
                let mut c = c.clone();
                if c.name.is_none() {
                    c.name = c.other_profile_id.as_deref().and_then(|p| friend_name(p).or_else(|| self.names.get(p).cloned()));
                }
                c
            })
            .collect()
    }

    fn sort(&mut self) {
        // Newest first; channels without messages last. RFC 3339 UTC times sort as strings.
        self.channels.sort_by(|a, b| b.last_message_time.cmp(&a.last_message_time).then_with(|| a.id.cmp(&b.id)));
    }
}

/// Chat for one game session: the backend and the [`ChatBook`].
#[derive(Default)]
pub struct ChatState {
    backend: Option<Arc<dyn ChatBackend>>,
    book: Mutex<ChatBook>,
}

impl ChatState {
    pub fn new(backend: Arc<dyn ChatBackend>) -> Self {
        Self { backend: Some(backend), book: Mutex::default() }
    }

    pub fn backend(&self) -> Option<&Arc<dyn ChatBackend>> {
        self.backend.as_ref()
    }

    /// Work on the book.
    pub fn with_book<R>(&self, f: impl FnOnce(&mut ChatBook) -> R) -> R {
        f(&mut lock(&self.book))
    }
}

// ───────────────────────────── the session's chat ─────────────────────────────

fn not_signed_in() -> String {
    "Not signed in to Ubisoft".into()
}

impl AppState {
    /// The chat channels as the panel shows them (for snapshots and [`DaemonEvent::ChatUpdated`]).
    pub fn chat_channels(&self) -> Vec<ChatChannelInfo> {
        self.chat().with_book(|b| b.view(|p| self.friends().name_of(p)))
    }

    fn publish_chat(&self) {
        self.emit(DaemonEvent::ChatUpdated { channels: self.chat_channels() });
    }

    /// Load the channel list (with the latest messages of the most recent channels and the names of DM partners who
    /// aren't friends) and tell UI clients.
    pub async fn reload_chat(&self, backend: &dyn ChatBackend, s: &AccountSession) -> Result<(), ApiError> {
        let started = Instant::now();
        let channels: Vec<ChatChannelInfo> = backend.channels(s).await?.iter().map(|c| channel_info(c, &s.profile_id)).collect();
        let count = channels.len();
        self.chat().with_book(|b| b.set_channels(channels));
        // The newest channels' latest messages, side by side (previews and unread badges need them).
        let prefetch: Vec<String> = self.chat().with_book(|b| {
            b.channels.iter().take(PREFETCH_CHANNELS).filter(|c| c.messages.is_empty() && c.last_message_time.is_some()).map(|c| c.id.clone()).collect()
        });
        let pages = futures_util::future::join_all(prefetch.iter().map(|id| backend.messages(s, id, PREFETCH_LIMIT))).await;
        for (id, page) in prefetch.iter().zip(pages) {
            match page {
                Ok(page) => {
                    let page: Vec<ChatMessageInfo> = page.into_iter().rev().filter_map(message_info).collect();
                    self.chat().with_book(|b| b.merge_messages(id, page));
                }
                Err(e) => tracing::warn!(error = %e, "chat: cannot load a channel's latest messages"),
            }
        }
        let unnamed = self.chat().with_book(|b| b.unnamed(|p| self.friends().name_of(p).is_some()));
        if !unnamed.is_empty() {
            match backend.names(s, &unnamed).await {
                Ok(names) => self.chat().with_book(|b| b.names.extend(names)),
                Err(e) => tracing::warn!(error = %e, "chat: cannot look up the names of chat partners"),
            }
        }
        tracing::info!(channels = count, prefetched = prefetch.len(), ms = started.elapsed().as_millis() as u64, "chat: channels loaded");
        self.publish_chat();
        Ok(())
    }

    /// [`daisy_ipc::UiCommand::LoadChatMessages`]: the latest page of `channel_id`, answered with
    /// [`DaemonEvent::ChatMessages`] (nothing is sent if it can't be loaded; the failure is logged).
    pub async fn load_chat_messages(&self, channel_id: &str) {
        let (Some(backend), Some(s)) = (self.chat().backend().cloned(), self.session()) else {
            tracing::info!("chat: LoadChatMessages without a session or chat service");
            return;
        };
        match backend.messages(&s, channel_id, PAGE_LIMIT).await {
            Ok(page) => {
                let page: Vec<ChatMessageInfo> = page.into_iter().rev().filter_map(message_info).collect();
                let known = self.chat().with_book(|b| b.merge_messages(channel_id, page.clone()).then(|| b.messages_of(channel_id)).flatten());
                // A channel we don't list (yet): its page as loaded.
                let messages = known.unwrap_or(page);
                tracing::debug!(messages = messages.len(), "chat: messages loaded");
                self.emit(DaemonEvent::ChatMessages { channel_id: channel_id.to_string(), messages });
            }
            Err(e) => tracing::warn!(error = %e, "chat: cannot load messages"),
        }
    }

    /// [`daisy_ipc::UiCommand::AckChatChannel`]: move Ubisoft's read marker; the channel's unread count drops to 0.
    pub async fn ack_chat_channel(&self, channel_id: &str, message_id: &str) {
        let (Some(backend), Some(s)) = (self.chat().backend().cloned(), self.session()) else { return };
        match backend.ack(&s, channel_id, message_id).await {
            Ok(()) => {
                if self.chat().with_book(|b| b.mark_read(channel_id)) {
                    self.publish_chat();
                }
            }
            Err(e) => tracing::warn!(error = %e, "chat: cannot set the read marker"),
        }
    }

    /// [`daisy_ipc::UiCommand::SendChatMessage`]: to `channel_id`, or the DM channel with `recipient` (opened first if
    /// there is none). The toast text on success or failure.
    pub async fn send_chat_message(&self, channel_id: Option<String>, recipient: Option<String>, text: &str) -> Result<String, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Type a message first".into());
        }
        let Some(s) = self.session() else { return Err(not_signed_in()) };
        let Some(backend) = self.chat().backend().cloned() else { return Err("Chat isn't available".into()) };
        let channel = match (channel_id.filter(|c| !c.is_empty()), recipient.filter(|r| !r.is_empty())) {
            (Some(c), _) => c,
            (None, Some(p)) if p == s.profile_id => return Err("That's you".into()),
            (None, Some(p)) => match self.chat().with_book(|b| b.dm_with(&p)) {
                Some(c) => c,
                None => {
                    let who = self.friends().name_of(&p).unwrap_or_else(|| crate::friends::UNKNOWN_NAME.into());
                    let created = backend.create_dm(&s, &p).await.map_err(|e| format!("Couldn't open a chat with {who}: {}", e.user_message()))?;
                    let info = channel_info(&created, &s.profile_id);
                    let id = info.id.clone();
                    tracing::info!("chat: opened a direct message channel");
                    self.chat().with_book(|b| b.upsert_channel(info));
                    self.publish_chat();
                    id
                }
            },
            (None, None) => return Err("No one to send it to".into()),
        };
        let sent = backend.send_text(&s, &channel, text).await.map_err(|e| format!("Couldn't send: {}", e.user_message()))?;
        // The websocket brings it too; whichever comes first is shown, the other is a duplicate.
        if let Some(m) = sent.and_then(message_info) {
            if self.chat().with_book(|b| b.add_message(m.clone(), &s.profile_id)) == Added::New {
                self.emit(DaemonEvent::ChatMessageReceived { message: m });
            }
        }
        tracing::info!("chat: message sent");
        Ok("Message sent".into())
    }

    /// One push from the notification websocket.
    async fn on_chat_notification(&self, backend: &dyn ChatBackend, s: &AccountSession, n: Notification) {
        match n.kind.as_str() {
            "upc_channel_message_created" => {
                let Some(m) = n.content.get("message").cloned().and_then(|v| serde_json::from_value::<WireMessage>(v).ok()).and_then(message_info)
                else {
                    return;
                };
                let mut added = self.chat().with_book(|b| b.add_message(m.clone(), &s.profile_id));
                if added == Added::UnknownChannel {
                    // A channel someone just opened with us: list it, then add the message.
                    if let Err(e) = self.reload_chat(backend, s).await {
                        tracing::warn!(error = %e, "chat: cannot reload the channels for a new message");
                    }
                    added = self.chat().with_book(|b| b.add_message(m.clone(), &s.profile_id));
                }
                if added == Added::New {
                    tracing::debug!("chat: new message");
                    self.emit(DaemonEvent::ChatMessageReceived { message: m });
                }
            }
            kind if CHAT_NOTIFICATION_TYPES.contains(&kind) => {
                tracing::debug!(kind, "chat: channels changed");
                if let Err(e) = self.reload_chat(backend, s).await {
                    tracing::warn!(error = %e, "chat: cannot reload the channels");
                }
            }
            _ => {}
        }
    }
}

/// A game session's chat: once signed in, load the channels, then follow the notification websocket (reconnecting
/// with back-off, and reloading the channels after a drop so nothing sent meanwhile is missed). Ends with the session
/// (the caller owns the task). Does nothing without a chat backend.
pub async fn run(state: Arc<AppState>, notifications: Arc<dyn NotificationConnector>) {
    let Some(backend) = state.chat().backend().cloned() else { return };
    let mut sessions = state.subscribe_session();
    if sessions.wait_for(Option::is_some).await.is_err() {
        return;
    }
    drop(sessions);
    let mut backoff = RECONNECT_MIN;
    let mut reload = true;
    loop {
        let Some(s) = state.session() else { return };
        if reload {
            match state.reload_chat(backend.as_ref(), &s).await {
                Ok(()) => reload = false,
                Err(e) => tracing::warn!(error = %e, "chat: cannot load the channels"),
            }
        }
        let connected = Instant::now();
        match notifications.connect(&s, &[CHAT_SPACE_ID], &CHAT_NOTIFICATION_TYPES).await {
            Ok(mut stream) => {
                tracing::info!("chat: live (notification websocket connected)");
                while let Some(n) = stream.next().await {
                    state.on_chat_notification(backend.as_ref(), &s, n).await;
                }
                tracing::info!(secs = connected.elapsed().as_secs(), "chat: notification websocket closed");
                reload = true;
                if connected.elapsed() >= STABLE {
                    backoff = RECONNECT_MIN;
                }
            }
            Err(e) => tracing::warn!(error = %e, retry_s = backoff.as_secs(), "chat: cannot connect the notification websocket"),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, channel: &str, author: &str, at: &str) -> ChatMessageInfo {
        ChatMessageInfo { id: id.into(), channel_id: channel.into(), author_id: author.into(), text: "t".into(), created_at: at.into() }
    }

    #[test]
    fn parses_the_live_channel_and_message_shapes() {
        let v: Value = serde_json::from_str(
            r#"{"channels":[{"id":"c1","type":"DM","spaceId":"s","parentId":"","creatorId":"","lastMessageTime":"2026-12-01T10:00:00.000Z",
              "unreadCount":2,"memberships":[{"channelId":"c1","profileId":"me","addedBy":"me","membershipType":"ACTIVE"},
              {"channelId":"c1","profileId":"f1","membershipType":"ACTIVE"}]},
              {"id":"g1","type":"GROUP","lastMessageTime":null,"unreadCount":null,"memberships":null,"metadata":{"name":"Squad","topic":""}}],
              "nextToken":"1"}"#,
        )
        .unwrap();
        let (channels, next) = parse_channel_page(&v).unwrap();
        assert_eq!(next.as_deref(), Some("1"));
        let dm = channel_info(&channels[0], "me");
        assert_eq!((dm.other_profile_id.as_deref(), dm.unread_count, dm.name), (Some("f1"), 2, None));
        let g = channel_info(&channels[1], "me");
        assert_eq!((g.other_profile_id, g.unread_count, g.name.as_deref(), g.last_message_time), (None, 0, Some("Squad"), None));
        assert_eq!(parse_channel_page(&serde_json::json!({"channels":[],"nextToken":""})).unwrap().1, None);

        let v: Value = serde_json::from_str(
            r#"{"messages":[{"id":"m2","channelId":"c1","authorId":"f1","type":"TEXT_MESSAGE","textMessage":"gg","mentions":[],"parentId":"",
              "createTime":"2026-12-01T10:00:00.000Z","updateTime":"x"},{"id":"m1","channelId":"c1","authorId":"me","type":"USER_JOINED"}],"nextToken":""}"#,
        )
        .unwrap();
        let (messages, next) = parse_message_page(&v).unwrap();
        assert_eq!(next, None);
        let shown: Vec<ChatMessageInfo> = messages.into_iter().rev().filter_map(message_info).collect();
        assert_eq!(shown, [ChatMessageInfo { id: "m2".into(), channel_id: "c1".into(), author_id: "f1".into(), text: "gg".into(), created_at: "2026-12-01T10:00:00.000Z".into() }]);
    }

    #[test]
    fn created_channels_and_profile_names_parse() {
        let wrapped = serde_json::json!({"channel": {"id": "c9", "type": "DM", "memberships": [{"profileId": "f2"}, {"profileId": "me"}]}});
        assert_eq!(parse_created_channel(&wrapped).unwrap().id, "c9");
        assert_eq!(channel_info(&parse_created_channel(&wrapped).unwrap(), "me").other_profile_id.as_deref(), Some("f2"));
        assert_eq!(parse_created_channel(&serde_json::json!({"id": "c8", "type": "DM"})).unwrap().id, "c8");
        assert_eq!(parse_created_channel(&serde_json::json!({"ok": true})), None);
        let names = parse_profile_names(&serde_json::json!({"profiles": [
            {"profileId": "a", "platformType": "uplay", "nameOnPlatform": "Moth"},
            {"profileId": "a", "platformType": "psn", "nameOnPlatform": "moth_psn"},
            {"profileId": "b", "nameOnPlatform": "Corvid"}]}));
        assert_eq!(names.get("a").map(String::as_str), Some("Moth"));
        assert_eq!(names.get("b").map(String::as_str), Some("Corvid"));
    }

    #[test]
    fn the_book_merges_dedups_counts_unread_and_sorts() {
        let mut b = ChatBook::default();
        let ch = |id: &str, at: Option<&str>, other: Option<&str>| ChatChannelInfo {
            id: id.into(),
            other_profile_id: other.map(String::from),
            last_message_time: at.map(String::from),
            ..Default::default()
        };
        b.set_channels(vec![ch("old", Some("2026-01-01T00:00:00Z"), Some("f1")), ch("new", Some("2026-06-01T00:00:00Z"), None), ch("empty", None, Some("f9"))]);
        assert_eq!(b.channels.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["new", "old", "empty"]);
        assert!(b.merge_messages("old", vec![msg("m1", "old", "f1", "2026-01-01T00:00:00Z")]));
        assert!(!b.merge_messages("nope", vec![]));

        // A message from a friend: unread +1, the channel moves to the top.
        assert_eq!(b.add_message(msg("m2", "old", "f1", "2026-12-08T00:00:00Z"), "me"), Added::New);
        assert_eq!(b.channels[0].id, "old");
        assert_eq!(b.channels[0].unread_count, 1);
        // Our own: no unread; the same id again is a duplicate; an unknown channel says so.
        assert_eq!(b.add_message(msg("m3", "old", "me", "2026-12-08T00:00:01Z"), "me"), Added::New);
        assert_eq!(b.channels[0].unread_count, 1);
        assert_eq!(b.add_message(msg("m3", "old", "me", "2026-12-08T00:00:01Z"), "me"), Added::Duplicate);
        assert_eq!(b.add_message(msg("x", "brand-new", "f5", "2026-12-08T00:00:02Z"), "me"), Added::UnknownChannel);
        assert_eq!(b.messages_of("old").unwrap().iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["m1", "m2", "m3"]);

        // A reload keeps what was loaded; read marks clear the count once.
        b.set_channels(vec![ch("old", Some("2026-12-08T00:00:01Z"), Some("f1"))]);
        assert_eq!(b.messages_of("old").unwrap().len(), 3);
        b.channels[0].unread_count = 4;
        assert!(b.mark_read("old"));
        assert!(!b.mark_read("old"));
        assert_eq!(b.dm_with("f1").as_deref(), Some("old"));
        assert_eq!(b.dm_with("f2"), None);

        // Names: friends first, then looked-up ones.
        b.upsert_channel(ch("dm2", None, Some("stranger")));
        assert_eq!(b.unnamed(|p| p == "f1"), ["stranger"]);
        b.names.insert("stranger".into(), "Wren".into());
        let view = b.view(|p| (p == "f1").then(|| "Kestrel".to_string()));
        assert_eq!(view.iter().map(|c| c.name.as_deref()).collect::<Vec<_>>(), [Some("Kestrel"), Some("Wren")]);
    }

    #[test]
    fn only_so_many_messages_are_kept() {
        let mut b = ChatBook::default();
        b.set_channels(vec![ChatChannelInfo { id: "c".into(), ..Default::default() }]);
        let page: Vec<ChatMessageInfo> = (0..MAX_KEPT_MESSAGES + 20).map(|i| msg(&format!("m{i:04}"), "c", "f", &format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60))).collect();
        b.merge_messages("c", page);
        let kept = b.messages_of("c").unwrap();
        assert_eq!(kept.len(), MAX_KEPT_MESSAGES);
        assert_eq!(kept[0].id, "m0020", "the oldest go first");
    }

    #[test]
    fn ids_must_be_plain_path_segments() {
        assert!(path_segment("6f1c2a5e-0000-4000-8000-000000000000").is_ok());
        assert!(path_segment("../x").is_err());
        assert!(path_segment("a/b").is_err());
        assert!(path_segment("").is_err());
        assert!(path_segment("a?b").is_err());
    }
}
