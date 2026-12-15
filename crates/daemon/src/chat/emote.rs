//! Message -> segments: Twitch emote ranges are authoritative and
//! positional; the text between them is tokenized for third-party codes
//! (7TV/BTTV/FFZ, in that fixed priority after the channel sets), then
//! mentions and links. A token that resolves to an emote image becomes an
//! `Emote` segment instead of text, and a zero-width emote stacks onto the
//! previous one by carrying `zero_width` (the renderer overlays it).
//!
//! Set loading lives here too: provider parsers (pure, fixture-tested),
//! the fetch+disk-cache jobs, and the resolution order. Failures never
//! block chat — a provider that cannot be reached just resolves nothing,
//! and one info log line says which.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::protocol::FFZ_EFFECT_HIDDEN;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;

use crate::http::Client;

/// The global emote sets, loaded once for every room.
#[derive(Debug, Default)]
pub struct GlobalEmotes {
    pub seven_tv: HashMap<String, EmoteDef>,
    pub bttv: HashMap<String, EmoteDef>,
    pub ffz: HashMap<String, EmoteDef>,
    pub seven_tv_loaded: bool,
    pub bttv_loaded: bool,
    pub ffz_loaded: bool,
    /// Priority-resolved lookup table (FFZ > BTTV > 7TV); one hash lookup
    /// per token instead of probing each provider. Rebuilt when a set lands.
    resolved: HashMap<String, EmoteDef>,
}

impl GlobalEmotes {
    /// Rebuilds the merged lookup table: insert lowest priority first so
    /// later (higher priority) providers overwrite duplicate codes.
    pub fn rebuild(&mut self) {
        let mut resolved =
            HashMap::with_capacity(self.seven_tv.len() + self.bttv.len() + self.ffz.len());
        for (code, def) in &self.seven_tv {
            resolved.insert(code.clone(), def.clone());
        }
        for (code, def) in &self.bttv {
            resolved.insert(code.clone(), def.clone());
        }
        for (code, def) in &self.ffz {
            resolved.insert(code.clone(), def.clone());
        }
        self.resolved = resolved;
    }
}

/// One room's third-party emote sets, by provider, plus which have landed.
#[derive(Debug, Default)]
pub struct RoomEmotes {
    pub seven_tv_channel: HashMap<String, EmoteDef>,
    /// The 7TV emote-set id behind `seven_tv_channel`, for `EventAPI`
    /// subscriptions (`emote_set.update` by object id).
    pub seven_tv_set_id: Option<String>,
    pub bttv_channel: HashMap<String, EmoteDef>,
    pub ffz_channel: HashMap<String, EmoteDef>,
    pub seven_tv_loaded: bool,
    pub bttv_loaded: bool,
    pub ffz_loaded: bool,
    /// Priority-resolved channel lookup table (FFZ > BTTV > 7TV). Personal
    /// emotes and the global table sit outside this one.
    resolved: HashMap<String, EmoteDef>,
}

impl RoomEmotes {
    /// Rebuilds the merged channel lookup table after any provider set
    /// changes (initial load, 7TV/BTTV live refresh).
    pub fn rebuild(&mut self) {
        let mut resolved = HashMap::with_capacity(
            self.seven_tv_channel.len() + self.bttv_channel.len() + self.ffz_channel.len(),
        );
        for (code, def) in &self.seven_tv_channel {
            resolved.insert(code.clone(), def.clone());
        }
        for (code, def) in &self.bttv_channel {
            resolved.insert(code.clone(), def.clone());
        }
        for (code, def) in &self.ffz_channel {
            resolved.insert(code.clone(), def.clone());
        }
        self.resolved = resolved;
    }
}

/// The outcome of one set-loading pass: each provider's map when it has
/// one (fresh from the network, or the disk cache when the network failed
/// or the cache is still fresh).
#[derive(Debug, Default)]
pub struct LoadedSets {
    pub seven_tv: Option<HashMap<String, EmoteDef>>,
    pub seven_tv_set_id: Option<String>,
    pub bttv: Option<HashMap<String, EmoteDef>>,
    pub ffz: Option<HashMap<String, EmoteDef>>,
}

/// Resolves one code against the sender's 7TV personal emotes (only on that
/// sender's messages), then the room and global sets, in the fixed priority
/// order: 7TV personal, FFZ channel, BTTV channel, 7TV channel, FFZ global,
/// BTTV global, 7TV global.
#[must_use]
pub fn resolve_third_party<'a>(
    code: &str,
    room: &'a RoomEmotes,
    global: &'a GlobalEmotes,
    personal: Option<&'a HashMap<String, EmoteDef>>,
) -> Option<&'a EmoteDef> {
    personal
        .and_then(|personal| personal.get(code))
        .or_else(|| room.resolved.get(code))
        .or_else(|| global.resolved.get(code))
}

/// One third-party emote definition, as a provider set resolves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmoteDef {
    pub code: String,
    pub url: String,
    pub animated: bool,
    pub zero_width: bool,
    /// FFZ modifier flags (`modifier_flags`); zero for non-modifiers and
    /// non-FFZ providers.
    pub modifier_flags: u32,
}

/// Chatters' 7TV personal emote sets (public entitlements): each set is
/// owned by one or more Twitch users and only resolves codes in those users'
/// messages. Bounded FIFO so a busy wall cannot grow it without limit.
#[derive(Debug, Default)]
pub struct PersonalEmotes {
    /// Twitch user id -> set ids entitled to that user.
    pub by_owner: HashMap<u64, HashSet<String>>,
    /// Set id -> owning Twitch user ids.
    pub by_set: HashMap<String, HashSet<u64>>,
    /// Loaded set id -> parsed emote codes.
    pub sets: HashMap<String, HashMap<String, EmoteDef>>,
    /// Owner -> merged personal map across their loaded sets.
    pub merged: HashMap<u64, HashMap<String, EmoteDef>>,
    /// BTTV personal emotes per Twitch user (from `lookup_user` events);
    /// 7TV personal entries take precedence when both define a code.
    pub bttv_personal: HashMap<u64, HashMap<String, EmoteDef>>,
    /// Insertion order for FIFO eviction.
    order: VecDeque<String>,
}

impl PersonalEmotes {
    /// Cap on personal sets held at once (the `EventAPI` subscription limit
    /// is 500; room channel sets and entitlement subscriptions share it).
    pub const MAX_SETS: usize = 256;

    /// Registers a set entitlement. Returns every owner whose messages need
    /// republishing (the new owner and anyone evicted), plus whether the set
    /// still needs its initial load.
    pub fn add_entitlement(&mut self, owner: u64, set_id: String) -> (Vec<u64>, bool) {
        let mut affected = Vec::new();
        if let Some(owners) = self.by_set.get_mut(&set_id) {
            if !owners.insert(owner) {
                return (affected, false);
            }
            self.by_owner
                .entry(owner)
                .or_default()
                .insert(set_id.clone());
            affected.push(owner);
            if self.sets.contains_key(&set_id) {
                self.rebuild_owner(owner);
                return (affected, false);
            }
            return (affected, false);
        }
        let needs_load = !self.sets.contains_key(&set_id);
        let inserted_id = set_id.clone();
        self.by_set.insert(set_id.clone(), HashSet::from([owner]));
        self.by_owner
            .entry(owner)
            .or_default()
            .insert(set_id.clone());
        self.order.push_back(set_id);
        affected.push(owner);
        while self.by_set.len() > Self::MAX_SETS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            let Some(owners) = self.by_set.remove(&oldest) else {
                continue;
            };
            self.sets.remove(&oldest);
            for old_owner in owners {
                if let Some(sets) = self.by_owner.get_mut(&old_owner) {
                    sets.remove(&oldest);
                    if sets.is_empty() {
                        self.by_owner.remove(&old_owner);
                    }
                }
                self.rebuild_owner(old_owner);
                if !affected.contains(&old_owner) {
                    affected.push(old_owner);
                }
            }
        }
        (
            affected,
            needs_load && self.by_set.contains_key(&inserted_id),
        )
    }

    /// Removes one entitlement pair. Returns the affected owner when it
    /// actually existed.
    pub fn remove_entitlement(&mut self, owner: u64, set_id: &str) -> Option<u64> {
        let removed = self.by_set.get_mut(set_id)?.remove(&owner);
        if !removed {
            return None;
        }
        if let Some(sets) = self.by_owner.get_mut(&owner) {
            sets.remove(set_id);
            if sets.is_empty() {
                self.by_owner.remove(&owner);
            }
        }
        if self.by_set.get(set_id).is_some_and(HashSet::is_empty) {
            self.by_set.remove(set_id);
            self.sets.remove(set_id);
            self.order.retain(|id| id != set_id);
        }
        self.rebuild_owner(owner);
        Some(owner)
    }

    pub fn has_set(&self, set_id: &str) -> bool {
        self.by_set.contains_key(set_id)
    }

    /// Stores a freshly fetched set and rebuilds every owner's merged map.
    /// Returns the affected owners.
    pub fn set_loaded(&mut self, set_id: &str, map: HashMap<String, EmoteDef>) -> Vec<u64> {
        let owners: Vec<u64> = match self.by_set.get(set_id) {
            Some(owners) => owners.iter().copied().collect(),
            None => return Vec::new(),
        };
        self.sets.insert(set_id.to_owned(), map);
        for owner in &owners {
            self.rebuild_owner(*owner);
        }
        owners
    }

    /// Stores (or clears) one chatter's BTTV personal emotes. Returns whether
    /// the merged resolution map changed (so callers know to republish).
    pub fn set_bttv_personal(&mut self, owner: u64, map: HashMap<String, EmoteDef>) -> bool {
        let previous = if map.is_empty() {
            self.bttv_personal.remove(&owner)
        } else {
            self.bttv_personal.insert(owner, map)
        };
        let changed = previous.as_ref() != self.bttv_personal.get(&owner);
        if changed {
            self.rebuild_owner(owner);
        }
        changed
    }

    fn rebuild_owner(&mut self, owner: u64) {
        let mut merged = HashMap::new();
        if let Some(map) = self.bttv_personal.get(&owner) {
            merged.extend(map.iter().map(|(code, def)| (code.clone(), def.clone())));
        }
        if let Some(set_ids) = self.by_owner.get(&owner) {
            for set_id in set_ids {
                if let Some(map) = self.sets.get(set_id) {
                    merged.extend(map.iter().map(|(code, def)| (code.clone(), def.clone())));
                }
            }
        }
        if merged.is_empty() {
            self.merged.remove(&owner);
        } else {
            self.merged.insert(owner, merged);
        }
    }

    /// The merged personal map for one chatter, if any.
    #[must_use]
    pub fn for_owner(&self, owner: u64) -> Option<&HashMap<String, EmoteDef>> {
        self.merged.get(&owner)
    }

    /// Drops every set owned by one user (their account signed out).
    pub fn remove_owner(&mut self, owner: u64) {
        let sets: Vec<String> = self
            .by_owner
            .remove(&owner)
            .map_or_else(Vec::new, |sets| sets.into_iter().collect());
        for set_id in sets {
            if let Some(owners) = self.by_set.get_mut(&set_id) {
                owners.remove(&owner);
                if owners.is_empty() {
                    self.by_set.remove(&set_id);
                    self.sets.remove(&set_id);
                    self.order.retain(|id| id != &set_id);
                }
            }
        }
        self.merged.remove(&owner);
        self.bttv_personal.remove(&owner);
    }
}

/// The image URL for a Twitch emote id: the static (first-frame) rendition.
#[must_use]
pub fn twitch_image_url(id: &str) -> String {
    format!("https://static-cdn.jtvnw.net/emoticons/v2/{id}/static/light/2.0")
}

/// Builds the display segments for one message.
///
/// `twitch` is `(byte_start, byte_end, emote_id)` ranges into `text`, sorted
/// and non-overlapping (the caller converted UTF-16 ranges already).
/// `reply_display_name` strips one leading `@Name ` web clients prepend to
/// reply bodies (the raw `text` keeps it for search). `images` maps an image
/// URL to its content id once downloaded; a range whose picture has not
/// landed yet falls back to its code as text, and the caller kicks the
/// download (the enriched republish lands the image segment when it does).
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_segments(
    text: &str,
    twitch: &[(usize, usize, String)],
    reply_display_name: Option<&str>,
    images: &HashMap<String, u128>,
    room: &RoomEmotes,
    global: &GlobalEmotes,
    personal: Option<&HashMap<String, EmoteDef>>,
    third_party_on: bool,
) -> Vec<ChatSegment> {
    let mut segments: Vec<ChatSegment> = Vec::new();
    let mut cursor = 0usize;
    let mut first_run = true;
    for (start, end, id) in twitch {
        let (start, end) = (*start, *end);
        if start < cursor || end > text.len() || start > end {
            continue;
        }
        if cursor < start {
            push_text_run(
                &mut segments,
                &text[cursor..start],
                first_run.then_some(reply_display_name).flatten(),
                images,
                room,
                global,
                personal,
                third_party_on,
            );
            first_run = false;
        }
        let code = &text[start..end];
        let url = twitch_image_url(id);
        match images.get(&url) {
            Some(image) => segments.push(ChatSegment::Emote {
                image: *image,
                code: code.to_owned(),
                animated: false,
                zero_width: false,
                effects: 0,
            }),
            None => push_text(&mut segments, code),
        }
        cursor = end;
    }
    if cursor < text.len() {
        push_text_run(
            &mut segments,
            &text[cursor..],
            first_run.then_some(reply_display_name).flatten(),
            images,
            room,
            global,
            personal,
            third_party_on,
        );
    }
    if segments.is_empty() {
        segments.push(ChatSegment::Text(String::new()));
    }
    segments
}

/// Drops a whitespace-only trailing text segment when an emote directly
/// precedes it: the gap a zero-width or FFZ modifier emote was typed across
/// so it can attach to that emote. Returns whether a target emote remains
/// last.
fn take_modifier_gap(segments: &mut Vec<ChatSegment>) -> bool {
    let Some(ChatSegment::Text(tail)) = segments.last() else {
        return false;
    };
    if !tail.trim().is_empty()
        || segments.len() < 2
        || !matches!(segments[segments.len() - 2], ChatSegment::Emote { .. })
    {
        return false;
    }
    segments.pop();
    true
}

/// ORs FFZ modifier flags (minus the consumed `Hidden` bit) into the base
/// emote of the trailing stack.
const fn apply_emote_effects(segments: &mut [ChatSegment], flags: u32) -> bool {
    let Some(mut index) = segments.len().checked_sub(1) else {
        return false;
    };
    if !matches!(segments[index], ChatSegment::Emote { .. }) {
        return false;
    }
    while index > 0
        && matches!(
            segments[index],
            ChatSegment::Emote {
                zero_width: true,
                ..
            }
        )
        && matches!(segments[index - 1], ChatSegment::Emote { .. })
    {
        index -= 1;
    }
    if let ChatSegment::Emote { effects, .. } = &mut segments[index] {
        *effects |= flags & !FFZ_EFFECT_HIDDEN;
        true
    } else {
        false
    }
}

/// Appends plain text, coalescing into a trailing text segment.
fn push_text(segments: &mut Vec<ChatSegment>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(ChatSegment::Text(existing)) = segments.last_mut() {
        existing.push_str(text);
    } else {
        segments.push(ChatSegment::Text(text.to_owned()));
    }
}

/// Splits one text run on whitespace, classifying each token: a third-party
/// emote code when one resolves, else a mention or a link where it plainly
/// is one; everything else stays text (coalesced).
#[allow(clippy::too_many_arguments)]
fn push_text_run(
    segments: &mut Vec<ChatSegment>,
    run: &str,
    strip_mention: Option<&str>,
    images: &HashMap<String, u128>,
    room: &RoomEmotes,
    global: &GlobalEmotes,
    personal: Option<&HashMap<String, EmoteDef>>,
    third_party_on: bool,
) {
    let run = match strip_mention {
        Some(name) if !name.is_empty() => run.strip_prefix(&format!("@{name} ")).unwrap_or(run),
        _ => run,
    };
    let mut rest = run;
    while !rest.is_empty() {
        // The whitespace separator itself is text.
        let ws_len = rest.len() - rest.trim_start().len();
        if ws_len > 0 {
            push_text(segments, &rest[..ws_len]);
            rest = &rest[ws_len..];
            continue;
        }
        let token_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..token_len];
        rest = &rest[token_len..];
        let third_party = third_party_on
            .then(|| resolve_third_party(token, room, global, personal))
            .flatten();
        if let Some(def) = third_party {
            // FFZ effect modifiers (`ffzX`, `ffzY`, `ffzW`, `ffzCursed`, …)
            // attach to the preceding emote as flags instead of rendering
            // their own icon; a hidden one produces no segment at all. With
            // no target they render as ordinary emotes, per the FFZ docs.
            if def.zero_width && def.modifier_flags != 0 {
                if take_modifier_gap(segments) && apply_emote_effects(segments, def.modifier_flags)
                {
                    if def.modifier_flags & FFZ_EFFECT_HIDDEN == 0
                        && let Some(image) = images.get(&def.url)
                    {
                        segments.push(ChatSegment::Emote {
                            image: *image,
                            code: token.to_owned(),
                            animated: def.animated,
                            zero_width: true,
                            effects: 0,
                        });
                    }
                } else if let Some(image) = images.get(&def.url) {
                    segments.push(ChatSegment::Emote {
                        image: *image,
                        code: token.to_owned(),
                        animated: def.animated,
                        zero_width: false,
                        effects: 0,
                    });
                } else {
                    push_text(segments, token);
                }
            } else {
                match images.get(&def.url) {
                    Some(image) => {
                        // A zero-width emote stacks onto the emote before it
                        // (`base WIDEALERT`), so the whitespace tokenizer
                        // emitted between the two must not split them.
                        let attached = def.zero_width && take_modifier_gap(segments);
                        segments.push(ChatSegment::Emote {
                            image: *image,
                            code: token.to_owned(),
                            animated: def.animated,
                            zero_width: attached,
                            effects: 0,
                        });
                    }
                    None => push_text(segments, token),
                }
            }
        } else if let Some(host) = link_host(token) {
            segments.push(ChatSegment::Link { host });
        } else if let Some((login, display_name)) = mention_parts(token) {
            segments.push(ChatSegment::Mention {
                login,
                display_name,
            });
        } else {
            push_text(segments, token);
        }
    }
}

/// The host of a link-looking token, trimmed of trailing sentence
/// punctuation. `None` when the token is not a link.
fn link_host(token: &str) -> Option<String> {
    let after = token
        .strip_prefix("https://")
        .or_else(|| token.strip_prefix("http://"))
        .or_else(|| token.strip_prefix("www."))?;
    let host = after.split('/').next()?;
    let host = host.trim_end_matches(['.', ',', '!', '?', ')', ']']);
    (!host.is_empty() && host.contains('.')).then(|| host.to_owned())
}

/// `(login, display_name)` for an `@name` token.
fn mention_parts(token: &str) -> Option<(String, String)> {
    let name = token.strip_prefix('@')?;
    let name = name.trim_end_matches(['.', ',', '!', '?', ':', ';']);
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((name.to_lowercase(), name.to_owned()))
}

/// How long a cached emote set stays fresh before a refetch.
const SET_TTL_MS: i64 = 3_600_000;
/// Byte cap on one provider set response (7TV sets run to megabytes).
const SET_FETCH_LIMIT: usize = 8 * 1024 * 1024;

/// 7TV v4 GraphQL (the current public API; the v3 REST API is maintenance
/// mode). Public emote reads need no auth.
const SEVEN_TV_GQL_URL: &str = "https://api.7tv.app/v4/gql";
/// One page of a set fetch: the set capacity is 1000 slots, so a normal set
/// lands in one request; larger future sets paginate by `totalCount`.
const SEVEN_TV_SET_PAGE_SIZE: u64 = 1000;
const SEVEN_TV_SET_MAX_PAGES: usize = 8;
const SEVEN_TV_GQL_QUERY: &str = r"query SetPage($id: Id!, $page: Int!, $perPage: Int!) {
  emoteSets {
    emoteSet(id: $id) {
      id
      emotes(page: $page, perPage: $perPage) {
        totalCount
        items {
          id
          alias
          flags { zeroWidth }
          emote {
            id
            defaultName
            flags { animated defaultZeroWidth }
            images { url mime scale }
          }
        }
      }
    }
  }
}";
const SEVEN_TV_GLOBAL_ID_QUERY: &str = r"query GlobalSetId {
  emoteSets { global { id } }
}";
const SEVEN_TV_CHANNEL_SET_ID_QUERY: &str = r"query ChannelSetId($platformId: String!) {
  users {
    userByConnection(platform: TWITCH, platformId: $platformId) {
      style { activeEmoteSetId activeEmoteSet { id } }
    }
  }
}";
const SEVEN_TV_OWN_SETS_QUERY: &str = r"query OwnSets($platformId: String!) {
  users {
    userByConnection(platform: TWITCH, platformId: $platformId) {
      emoteSets { id kind }
      personalEmoteSet { id kind }
    }
  }
}";

/// The directory provider set payloads are cached in.
fn sets_dir() -> Option<PathBuf> {
    Some(
        dirs::data_local_dir()?
            .join(crate::config::APP_ID)
            .join("emotes")
            .join("sets"),
    )
}

fn set_path(key: &str) -> Option<PathBuf> {
    Some(sets_dir()?.join(format!("{key}.json")))
}

/// Reads one cached set payload: `(fetched_at_ms, body)`.
async fn read_cached_set(key: &str) -> Option<(i64, Value)> {
    let path = set_path(key)?;
    let bytes = compio::fs::read(&path).await.ok()?;
    let wrapper: Value = sonic_rs::from_slice(&bytes).ok()?;
    let fetched_at = wrapper["fetched_at_ms"].as_i64()?;
    let payload = wrapper["payload"].clone();
    if payload.is_null() {
        return None;
    }
    Some((fetched_at, payload))
}

/// Writes one set payload with its fetched-at stamp.
async fn write_cached_set(key: &str, body: &Value) {
    let Some(path) = set_path(key) else {
        return;
    };
    if let Some(dir) = path.parent()
        && let Err(error) = compio::fs::create_dir_all(dir).await
    {
        tracing::info!(target: "chat", "could not create emote set cache {dir:?}: {error}");
        return;
    }
    let wrapper = sonic_rs::json!({
        "fetched_at_ms": crate::time::now_ms(),
        "payload": body,
    });
    let Ok(bytes) = sonic_rs::to_vec(&wrapper) else {
        return;
    };
    if let Err(error) = compio::fs::write(&path, bytes).await.0 {
        tracing::info!(target: "chat", "could not cache emote set {key}: {error}");
    }
}

/// One JSON GET, `None` on any transport or parse failure.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn fetch_json(client: &Client, url: &str) -> Option<Value> {
    let bytes = crate::gql::fetch_bytes(client, url, SET_FETCH_LIMIT)
        .await
        .ok()?;
    sonic_rs::from_slice(&bytes).ok()
}

/// One provider set's load: a still-fresh disk cache wins; otherwise fetch,
/// cache, and fall back to whatever the disk holds when the fetch fails.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn load_provider_set<Fut>(key: &str, provider: &str, fetch: Fut) -> Option<Value>
where
    Fut: Future<Output = Option<Value>>,
{
    let cached = read_cached_set(key).await;
    if let Some((fetched_at, body)) = &cached
        && crate::time::now_ms() - fetched_at < SET_TTL_MS
    {
        return Some(body.clone());
    }
    if let Some(body) = fetch.await {
        write_cached_set(key, &body).await;
        Some(body)
    } else {
        tracing::info!(
            target: "chat",
            "{provider} emote set {key} unavailable; using the cached copy if there is one"
        );
        cached.map(|(_, body)| body)
    }
}

/// One POST to 7TV's v4 GraphQL endpoint, returning the `data` payload.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn fetch_seven_tv_gql(client: &Client, query: &str, variables: Value) -> Option<Value> {
    let body = sonic_rs::to_vec(&sonic_rs::json!({
        "query": query,
        "variables": variables,
    }))
    .ok()?;
    let mut response = crate::http::timeout(
        Duration::from_secs(15),
        client.post(
            SEVEN_TV_GQL_URL,
            "application/json",
            &body,
            &[("User-Agent", "Siphon")],
        ),
    )
    .await
    .ok()?
    .ok()?;
    if !response.status.is_success() {
        tracing::info!(
            target: "chat",
            "7TV v4 GQL returned status {}",
            response.status
        );
        return None;
    }
    let bytes = crate::http::timeout(
        Duration::from_secs(15),
        response.body.read_to_end(SET_FETCH_LIMIT),
    )
    .await
    .ok()?
    .ok()?;
    let value: Value = sonic_rs::from_slice(&bytes).ok()?;
    if let Some(errors) = value["errors"].as_array()
        && !errors.is_empty()
    {
        tracing::info!(
            target: "chat",
            "7TV v4 GQL returned errors: {}",
            value["errors"]
        );
        return None;
    }
    let data = value["data"].clone();
    if data.is_null() { None } else { Some(data) }
}

/// Parses one raw v4 `EmoteSetEmote` item into its chat emote definition.
/// The set alias (or the emote's default name) is the chat code; the 2x
/// static WebP is preferred since the UI draws a static frame.
fn parse_seven_tv_v4_item(item: &Value) -> Option<(String, EmoteDef)> {
    let emote = &item["emote"];
    let code = item["alias"]
        .as_str()
        .filter(|alias| !alias.is_empty())
        .or_else(|| emote["defaultName"].as_str())?;
    let images = emote["images"].as_array()?;
    let pick = images
        .iter()
        .find(|img| {
            img["scale"].as_u64() == Some(2)
                && img["url"]
                    .as_str()
                    .is_some_and(|url| url.ends_with("2x_static.webp"))
        })
        .or_else(|| {
            images.iter().find(|img| {
                img["scale"].as_u64() == Some(2)
                    && img["url"]
                        .as_str()
                        .is_some_and(|url| url.ends_with("2x.webp"))
            })
        })
        .or_else(|| {
            images.iter().find(|img| {
                img["scale"].as_u64() == Some(1)
                    && img["url"].as_str().is_some_and(|url| {
                        url.ends_with("1x_static.webp") || url.ends_with("1x.webp")
                    })
            })
        })
        .or_else(|| {
            images
                .iter()
                .find(|img| img["mime"].as_str() == Some("image/webp"))
        })
        .or_else(|| images.first())?;
    let url = pick["url"].as_str()?.to_owned();
    let animated = emote["flags"]["animated"].as_bool().unwrap_or(false);
    let zero_width = item["flags"]["zeroWidth"].as_bool().unwrap_or(false)
        || emote["flags"]["defaultZeroWidth"]
            .as_bool()
            .unwrap_or(false);
    Some((
        code.to_owned(),
        EmoteDef {
            code: code.to_owned(),
            url,
            animated,
            zero_width,
            modifier_flags: 0,
        },
    ))
}

/// Fetches one 7TV set by id through v4 GraphQL, all pages merged into a
/// compact normalized payload (`{id, emotes:[{name,url,animated,zero_width}]}`)
/// that is what the disk cache stores and `parse_seven_tv_set` reads.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn fetch_seven_tv_v4_set(client: &Client, set_id: &str) -> Option<Value> {
    let mut entries: Vec<Value> = Vec::new();
    let mut fetched = 0usize;
    let mut total = usize::MAX;
    let mut resolved_id = set_id.to_owned();
    for page in 1..=SEVEN_TV_SET_MAX_PAGES {
        let data = fetch_seven_tv_gql(
            client,
            SEVEN_TV_GQL_QUERY,
            sonic_rs::json!({
                "id": resolved_id,
                "page": page,
                "perPage": SEVEN_TV_SET_PAGE_SIZE,
            }),
        )
        .await?;
        let set = &data["emoteSets"]["emoteSet"];
        if set.is_null() {
            return None;
        }
        let id = set["id"].as_str()?;
        if page == 1 {
            id.clone_into(&mut resolved_id);
        }
        let page_items = set["emotes"]["items"].as_array()?;
        if page == 1 {
            total = set["emotes"]["totalCount"]
                .as_u64()
                .and_then(|count| usize::try_from(count).ok())
                .unwrap_or(page_items.len());
        }
        fetched += page_items.len();
        for item in page_items {
            if let Some((code, def)) = parse_seven_tv_v4_item(item) {
                entries.push(sonic_rs::json!({
                    "name": code,
                    "url": def.url,
                    "animated": def.animated,
                    "zero_width": def.zero_width,
                }));
            }
        }
        if page_items.is_empty() || fetched >= total {
            break;
        }
    }
    if fetched < total {
        tracing::info!(
            target: "chat",
            "7TV set {resolved_id} pagination stopped at {fetched}/{total} emotes"
        );
    }
    Some(sonic_rs::json!({
        "id": resolved_id,
        "emotes": entries,
    }))
}

/// Fetches the current global 7TV set through v4 GraphQL.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn fetch_seven_tv_global_set(client: &Client) -> Option<Value> {
    let data = fetch_seven_tv_gql(client, SEVEN_TV_GLOBAL_ID_QUERY, sonic_rs::json!({})).await?;
    let set_id = data["emoteSets"]["global"]["id"].as_str()?;
    fetch_seven_tv_v4_set(client, set_id).await
}

/// Fetches a Twitch channel's active 7TV emote set through v4 GraphQL.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn fetch_seven_tv_channel_set(client: &Client, channel_id: u64) -> Option<Value> {
    let data = fetch_seven_tv_gql(
        client,
        SEVEN_TV_CHANNEL_SET_ID_QUERY,
        sonic_rs::json!({ "platformId": channel_id.to_string() }),
    )
    .await?;
    let user = &data["users"]["userByConnection"];
    let set_id = user["style"]["activeEmoteSetId"]
        .as_str()
        .or_else(|| user["style"]["activeEmoteSet"]["id"].as_str())?;
    fetch_seven_tv_v4_set(client, set_id).await
}

/// Loads every global set (7TV, BTTV, FFZ), disk-cached.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
#[allow(
    clippy::large_futures,
    reason = "a cold set-loading job; boxing every provider future would churn the loader for no hot-path gain"
)]
pub async fn load_global_sets(client: &Rc<Client>) -> LoadedSets {
    let seven = load_provider_set("7tv4-global", "7TV", fetch_seven_tv_global_set(client))
        .await
        .map(|body| parse_seven_tv_set(&body));
    let bttv = load_provider_set(
        "bttv-global",
        "BTTV",
        fetch_json(client, "https://api.betterttv.net/3/cached/emotes/global"),
    )
    .await
    .map(|body| parse_bttv_list(&body));
    let ffz = load_provider_set(
        "ffz-global",
        "FFZ",
        fetch_json(client, "https://api.frankerfacez.com/v1/set/global"),
    )
    .await
    .map(|body| parse_ffz_global(&body));
    LoadedSets {
        seven_tv: seven,
        seven_tv_set_id: None,
        bttv,
        ffz,
    }
}

/// Loads one channel's sets (7TV, BTTV, FFZ), disk-cached per channel.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
#[allow(
    clippy::large_futures,
    reason = "a cold set-loading job; boxing every provider future would churn the loader for no hot-path gain"
)]
pub async fn load_room_sets(client: &Rc<Client>, channel_id: u64) -> LoadedSets {
    let seven_body = load_provider_set(
        &format!("7tv4-{channel_id}"),
        "7TV",
        fetch_seven_tv_channel_set(client, channel_id),
    )
    .await;
    let seven_tv_set_id = seven_body
        .as_ref()
        .and_then(|body| body["id"].as_str().map(str::to_owned));
    let seven = seven_body.map(|body| parse_seven_tv_set(&body));
    let bttv = load_provider_set(
        &format!("bttv-{channel_id}"),
        "BTTV",
        fetch_json(
            client,
            &format!("https://api.betterttv.net/3/cached/users/twitch/{channel_id}"),
        ),
    )
    .await
    .map(|body| {
        let mut merged = parse_bttv_list(&body["channelEmotes"]);
        merged.extend(parse_bttv_list(&body["sharedEmotes"]));
        merged
    });
    let ffz = load_provider_set(
        &format!("ffz-{channel_id}"),
        "FFZ",
        fetch_json(
            client,
            &format!("https://api.frankerfacez.com/v1/room/id/{channel_id}"),
        ),
    )
    .await
    .map(|body| parse_ffz_room(&body));
    LoadedSets {
        seven_tv: seven,
        seven_tv_set_id,
        bttv,
        ffz,
    }
}

/// Prefixes a CDN-relative URL (`//cdn…/x`) into an absolute one.
fn absolute_url(url: &str) -> String {
    url.strip_prefix("//")
        .map_or_else(|| url.to_owned(), |rest| format!("https://{rest}"))
}

/// Parses the normalized 7TV set payload cached/fetched by the v4 loader:
/// `{id, emotes: [{name, url, animated, zero_width}]}` keyed by code.
#[must_use]
pub fn parse_seven_tv_set(value: &Value) -> HashMap<String, EmoteDef> {
    let mut out = HashMap::new();
    let Some(emotes) = value["emotes"].as_array() else {
        return out;
    };
    for entry in emotes {
        let (Some(code), Some(url)) = (entry["name"].as_str(), entry["url"].as_str()) else {
            continue;
        };
        out.insert(
            code.to_owned(),
            EmoteDef {
                code: code.to_owned(),
                url: url.to_owned(),
                animated: entry["animated"].as_bool().unwrap_or(false),
                zero_width: entry["zero_width"].as_bool().unwrap_or(false),
                modifier_flags: 0,
            },
        );
    }
    out
}

/// Fetches and parses one 7TV set by id (live refresh jobs and entitlement-
/// discovered personal sets). A channel-set refresh also updates that
/// channel's disk cache so the next join sees it without a network round trip.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
pub async fn refresh_seven_tv_set(
    client: &Client,
    set_id: &str,
    channel_id: Option<u64>,
) -> Option<HashMap<String, EmoteDef>> {
    let body = fetch_seven_tv_v4_set(client, set_id).await?;
    if body["id"].as_str() != Some(set_id) {
        return None;
    }
    if let Some(channel_id) = channel_id {
        write_cached_set(&format!("7tv4-{channel_id}"), &body).await;
    }
    Some(parse_seven_tv_set(&body))
}

/// Finds a Twitch account's 7TV personal emote-set ids (v4 `kind: PERSONAL`).
/// Used for our own account at login; other chatters arrive through
/// `EventAPI` `entitlement.*` events. `None` when the account has no 7TV user.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
pub async fn fetch_seven_tv_personal_set_ids(
    client: &Client,
    twitch_id: u64,
) -> Option<Vec<String>> {
    let data = fetch_seven_tv_gql(
        client,
        SEVEN_TV_OWN_SETS_QUERY,
        sonic_rs::json!({ "platformId": twitch_id.to_string() }),
    )
    .await?;
    let user = &data["users"]["userByConnection"];
    if user.is_null() {
        return None;
    }
    let mut ids = Vec::new();
    if let Some(sets) = user["emoteSets"].as_array() {
        for set in sets {
            if set["kind"].as_str() == Some("PERSONAL")
                && let Some(id) = set["id"].as_str()
            {
                ids.push(id.to_owned());
            }
        }
    }
    if let Some(id) = user["personalEmoteSet"]["id"].as_str() {
        ids.push(id.to_owned());
    }
    ids.sort();
    ids.dedup();
    Some(ids)
}

/// Fetches and parses one channel's BTTV emote set (live-update refresh),
/// updating the disk cache the next join reads.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
pub async fn refresh_bttv_channel_set(
    client: &Client,
    channel_id: u64,
) -> Option<HashMap<String, EmoteDef>> {
    let body = fetch_json(
        client,
        &format!("https://api.betterttv.net/3/cached/users/twitch/{channel_id}"),
    )
    .await?;
    if body["channelEmotes"].is_array() {
        write_cached_set(&format!("bttv-{channel_id}"), &body).await;
    }
    let mut merged = parse_bttv_list(&body["channelEmotes"]);
    merged.extend(parse_bttv_list(&body["sharedEmotes"]));
    Some(merged)
}

/// Parses a BTTV emote list (`[{id, code, animated, …}]`) keyed by code.
#[must_use]
pub fn parse_bttv_list(value: &Value) -> HashMap<String, EmoteDef> {
    let mut out = HashMap::new();
    let Some(emotes) = value.as_array() else {
        return out;
    };
    for entry in emotes {
        let (Some(code), Some(id)) = (entry["code"].as_str(), entry["id"].as_str()) else {
            continue;
        };
        let animated = entry["animated"].as_bool().unwrap_or(false);
        // An animated BTTV emote has both a live `/2x.webp` and a
        // `/static/2x.webp` first-frame rendition (the latter is what v1
        // draws); a static emote only has `/2x.webp` — `/static/2x.webp`
        // 404s for it. Verified against the CDN live.
        let size = if animated {
            "static/2x.webp"
        } else {
            "2x.webp"
        };
        let zero_width = entry["modifier"].as_bool() == Some(true)
            || entry["modifiers"]
                .as_array()
                .is_some_and(|list| !list.is_empty());
        out.insert(
            code.to_owned(),
            EmoteDef {
                code: code.to_owned(),
                url: format!("https://cdn.betterttv.net/emote/{id}/{size}"),
                animated,
                zero_width,
                modifier_flags: 0,
            },
        );
    }
    out
}

/// Parses one FFZ emote list (`[{id, name, animated, modifier, urls}]`).
fn parse_ffz_list(value: &Value) -> HashMap<String, EmoteDef> {
    let mut out = HashMap::new();
    let Some(emotes) = value.as_array() else {
        return out;
    };
    for entry in emotes {
        let Some(code) = entry["name"].as_str() else {
            continue;
        };
        let urls = &entry["urls"];
        let Some(url) = urls["2"].as_str().or_else(|| urls["1"].as_str()) else {
            continue;
        };
        let zero_width = entry["modifier"].as_bool() == Some(true)
            || entry["is_modifier"].as_bool() == Some(true);
        let modifier_flags = entry["modifier_flags"]
            .as_u64()
            .and_then(|flags| u32::try_from(flags).ok())
            .unwrap_or(0);
        out.insert(
            code.to_owned(),
            EmoteDef {
                code: code.to_owned(),
                url: absolute_url(url),
                animated: entry["animated"].as_bool().unwrap_or(false),
                zero_width,
                modifier_flags,
            },
        );
    }
    out
}

/// Parses the FFZ global sets: `{default_sets: [ids], sets: {id: {emoticons}}}`.
/// Only the `default_sets` ids are available to every user; sets listed under
/// the payload's `users` map are restricted to specific channels (the API
/// docs ask clients that cannot enforce that to leave them out entirely).
#[must_use]
pub fn parse_ffz_global(value: &Value) -> HashMap<String, EmoteDef> {
    let mut out = HashMap::new();
    let defaults: Vec<String> = value["default_sets"]
        .as_array()
        .map_or_else(Vec::new, |list| {
            list.iter()
                .filter_map(|id| {
                    id.as_str()
                        .map(str::to_owned)
                        .or_else(|| id.as_u64().map(|id| id.to_string()))
                })
                .collect()
        });
    if let Some(sets) = value["sets"].as_object() {
        for (id, set) in sets {
            if defaults.iter().any(|default| default == id) {
                out.extend(parse_ffz_list(&set["emoticons"]));
            }
        }
    } else if value["set"].is_object() {
        // Legacy docs shape `{set: {emoticons: [...]}}`, kept as a fallback.
        out.extend(parse_ffz_list(&value["set"]["emoticons"]));
    }
    out
}

/// Parses an FFZ room payload (`{sets: {<id>: {emoticons: […]}}}`): every
/// set the room lists, merged by code.
#[must_use]
pub fn parse_ffz_room(value: &Value) -> HashMap<String, EmoteDef> {
    let mut out = HashMap::new();
    if let Some(sets) = value["sets"].as_object() {
        for (_, set) in sets {
            out.extend(parse_ffz_list(&set["emoticons"]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use siphon_shared::riffle::ChatSegment;

    use super::*;

    fn text_of(segments: &[ChatSegment]) -> String {
        segments
            .iter()
            .map(|segment| match segment {
                ChatSegment::Text(text) => text.clone(),
                ChatSegment::Emote { code, .. } => code.clone(),
                ChatSegment::Mention { display_name, .. } => format!("@{display_name}"),
                ChatSegment::Link { host } => host.clone(),
            })
            .collect()
    }

    #[test]
    fn twitch_ranges_become_emote_segments_once_the_image_lands() {
        let text = "hi Kappa bye";
        let ranges = [(3, 8, "25".to_owned())];
        // Before the download: the code as text, nothing lost.
        let early = build_segments(
            text,
            &ranges,
            None,
            &HashMap::new(),
            &RoomEmotes::default(),
            &GlobalEmotes::default(),
            None,
            true,
        );
        assert_eq!(text_of(&early), text);
        // After: the image segment carries the code for fallback/tips.
        let mut images = HashMap::new();
        images.insert(twitch_image_url("25"), 42u128);
        let late = build_segments(
            text,
            &ranges,
            None,
            &images,
            &RoomEmotes::default(),
            &GlobalEmotes::default(),
            None,
            true,
        );
        assert!(matches!(
            &late[1],
            ChatSegment::Emote { image: 42, code, .. } if code == "Kappa"
        ));
    }

    #[test]
    fn a_reply_leading_mention_is_stripped_for_display() {
        let segments = build_segments(
            "@Bob hello there",
            &[],
            Some("Bob"),
            &HashMap::new(),
            &RoomEmotes::default(),
            &GlobalEmotes::default(),
            None,
            true,
        );
        assert_eq!(text_of(&segments), "hello there");
    }

    #[test]
    fn mentions_and_links_are_classified() {
        let segments = build_segments(
            "hey @Alice see https://Example.com/x, ok",
            &[],
            None,
            &HashMap::new(),
            &RoomEmotes::default(),
            &GlobalEmotes::default(),
            None,
            true,
        );
        assert!(segments.iter().any(|segment| matches!(
            segment,
            ChatSegment::Mention { login, .. } if login == "alice"
        )));
        assert!(segments.iter().any(|segment| matches!(
            segment,
            ChatSegment::Link { host } if host == "Example.com"
        )));
    }

    fn def(code: &str, url: &str) -> EmoteDef {
        EmoteDef {
            code: code.to_owned(),
            url: url.to_owned(),
            animated: false,
            zero_width: false,
            modifier_flags: 0,
        }
    }

    #[test]
    fn third_party_resolution_follows_the_fixed_priority() {
        let mut room = RoomEmotes::default();
        room.seven_tv_channel
            .insert("X".to_owned(), def("X", "7tv-channel"));
        room.bttv_channel
            .insert("X".to_owned(), def("X", "bttv-channel"));
        room.ffz_channel
            .insert("X".to_owned(), def("X", "ffz-channel"));
        let mut global = GlobalEmotes::default();
        global.ffz.insert("X".to_owned(), def("X", "ffz-global"));
        global.bttv.insert("X".to_owned(), def("X", "bttv-global"));
        global
            .seven_tv
            .insert("X".to_owned(), def("X", "7tv-global"));
        room.rebuild();
        global.rebuild();
        assert_eq!(
            resolve_third_party("X", &room, &global, None)
                .expect("def")
                .url,
            "ffz-channel"
        );
        room.ffz_channel.clear();
        room.rebuild();
        assert_eq!(
            resolve_third_party("X", &room, &global, None)
                .expect("def")
                .url,
            "bttv-channel"
        );
        room.bttv_channel.clear();
        room.rebuild();
        assert_eq!(
            resolve_third_party("X", &room, &global, None)
                .expect("def")
                .url,
            "7tv-channel"
        );
        room.seven_tv_channel.clear();
        room.rebuild();
        assert_eq!(
            resolve_third_party("X", &room, &global, None)
                .expect("def")
                .url,
            "ffz-global"
        );
        assert_eq!(resolve_third_party("nope", &room, &global, None), None);
    }

    #[test]
    fn personal_emotes_win_only_for_their_owner() {
        let mut room = RoomEmotes::default();
        room.seven_tv_channel
            .insert("X".to_owned(), def("X", "7tv-channel"));
        let mut global = GlobalEmotes::default();
        global.ffz.insert("X".to_owned(), def("X", "ffz-global"));
        room.rebuild();
        global.rebuild();
        let mut personal = HashMap::new();
        personal.insert("X".to_owned(), def("X", "7tv-personal"));
        assert_eq!(
            resolve_third_party("X", &room, &global, Some(&personal))
                .expect("def")
                .url,
            "7tv-personal"
        );
        assert_eq!(
            resolve_third_party("X", &room, &global, None)
                .expect("def")
                .url,
            "7tv-channel"
        );
    }

    #[test]
    fn seven_tv_v4_items_parse_alias_renditions_and_zero_width() {
        let animated: Value = sonic_rs::from_str(
            r#"{"id":"E1","alias":"wide","flags":{"zeroWidth":true},
                "emote":{"id":"E1","defaultName":"defaultWide","flags":{"animated":true,"defaultZeroWidth":false},
                    "images":[
                        {"url":"https://cdn.7tv.app/emote/E1/1x.webp","mime":"image/webp","scale":1},
                        {"url":"https://cdn.7tv.app/emote/E1/2x.webp","mime":"image/webp","scale":2},
                        {"url":"https://cdn.7tv.app/emote/E1/2x_static.webp","mime":"image/webp","scale":2}
                    ]}}"#,
        )
        .expect("json");
        let (code, def) = parse_seven_tv_v4_item(&animated).expect("animated item");
        assert_eq!(code, "wide");
        assert_eq!(def.url, "https://cdn.7tv.app/emote/E1/2x_static.webp");
        assert!(def.animated);
        assert!(def.zero_width);

        let plain: Value = sonic_rs::from_str(
            r#"{"id":"E2","alias":"","flags":{"zeroWidth":false},
                "emote":{"id":"E2","defaultName":"plain","flags":{"animated":false,"defaultZeroWidth":true},
                    "images":[
                        {"url":"https://cdn.7tv.app/emote/E2/1x.webp","mime":"image/webp","scale":1},
                        {"url":"https://cdn.7tv.app/emote/E2/2x.webp","mime":"image/webp","scale":2}
                    ]}}"#,
        )
        .expect("json");
        let (code, def) = parse_seven_tv_v4_item(&plain).expect("plain item");
        assert_eq!(code, "plain");
        assert_eq!(def.url, "https://cdn.7tv.app/emote/E2/2x.webp");
        assert!(!def.animated);
        assert!(def.zero_width);

        let normalized: Value = sonic_rs::from_str(
            r#"{"id":"E","emotes":[
                {"name":"wide","url":"https://cdn.7tv.app/emote/E1/2x_static.webp","animated":true,"zero_width":true},
                {"name":"plain","url":"https://cdn.7tv.app/emote/E2/2x.webp","animated":false,"zero_width":false}
            ]}"#,
        )
        .expect("json");
        let parsed = parse_seven_tv_set(&normalized);
        assert_eq!(parsed.len(), 2);
        assert!(parsed["wide"].zero_width && parsed["wide"].animated);
        assert!(!parsed["plain"].zero_width);
    }

    #[test]
    fn personal_entitlements_merge_across_owners_and_revoke_one() {
        let mut personal = PersonalEmotes::default();
        let (affected, needs_load) = personal.add_entitlement(10, "SET".to_owned());
        assert_eq!(affected, vec![10]);
        assert!(needs_load);
        let (affected, needs_load) = personal.add_entitlement(20, "SET".to_owned());
        assert_eq!(affected, vec![20]);
        assert!(!needs_load);

        let mut map = HashMap::new();
        map.insert("X".to_owned(), def("X", "https://cdn/x.webp"));
        let owners = personal.set_loaded("SET", map);
        assert_eq!(owners.len(), 2);
        assert_eq!(
            personal.for_owner(10).expect("owner 10")["X"].url,
            "https://cdn/x.webp"
        );
        assert_eq!(
            personal.for_owner(20).expect("owner 20")["X"].url,
            "https://cdn/x.webp"
        );

        assert_eq!(personal.remove_entitlement(10, "SET"), Some(10));
        assert!(personal.for_owner(10).is_none());
        assert!(personal.for_owner(20).is_some());
        assert!(personal.has_set("SET"));

        assert_eq!(personal.remove_entitlement(20, "SET"), Some(20));
        assert!(!personal.has_set("SET"));
        assert!(personal.for_owner(20).is_none());
        assert!(!personal.has_set("SET"));
    }

    #[test]
    fn personal_sets_evict_oldest_owner_when_over_cap() {
        let mut personal = PersonalEmotes::default();
        for i in 0..=PersonalEmotes::MAX_SETS {
            let owner = u64::try_from(i + 1).unwrap_or(1);
            let (affected, _) = personal.add_entitlement(owner, format!("SET-{i}"));
            if i == PersonalEmotes::MAX_SETS {
                // Adding one past the cap evicts the oldest owner's set.
                assert!(affected.contains(&1));
            }
        }
        assert_eq!(personal.by_set.len(), PersonalEmotes::MAX_SETS);
        assert!(!personal.has_set("SET-0"));
        assert!(!personal.by_owner.contains_key(&1));
        let newest = format!("SET-{}", PersonalEmotes::MAX_SETS);
        assert!(personal.has_set(&newest));
    }

    #[test]
    fn third_party_tokens_become_segments_and_zero_width_stacks() {
        let mut room = RoomEmotes::default();
        room.seven_tv_channel
            .insert("wide".to_owned(), def("wide", "https://cdn/wide.webp"));
        let mut zw = def("zw", "https://cdn/zw.webp");
        zw.zero_width = true;
        room.seven_tv_channel.insert("zw".to_owned(), zw);
        room.rebuild();
        let images: HashMap<String, u128> = [
            ("https://cdn/wide.webp".to_owned(), 1u128),
            ("https://cdn/zw.webp".to_owned(), 2u128),
        ]
        .into_iter()
        .collect();
        let segments = build_segments(
            "wide zw done",
            &[],
            None,
            &images,
            &room,
            &GlobalEmotes::default(),
            None,
            true,
        );
        assert!(matches!(
            &segments[0],
            ChatSegment::Emote {
                image: 1,
                zero_width: false,
                ..
            }
        ));
        // The zero-width emote is adjacent to its base emote (the space
        // between them was consumed), flagged for overlay by the renderer.
        assert!(matches!(
            &segments[1],
            ChatSegment::Emote {
                image: 2,
                zero_width: true,
                ..
            }
        ));
        assert_eq!(text_of(&segments), "widezw done");
        // Off means no third-party segments at all (Twitch ranges unaffected).
        let off = build_segments(
            "wide zw done",
            &[],
            None,
            &images,
            &room,
            &GlobalEmotes::default(),
            None,
            false,
        );
        assert_eq!(text_of(&off), "wide zw done");
    }

    #[test]
    fn ffz_modifier_flags_parse_and_apply_to_the_target() {
        let body: Value = sonic_rs::from_str(
            r#"[{"id":720508,"name":"ffzX","animated":false,"modifier":true,
                "modifier_flags":3,"urls":{"1":"//cdn/ffzx/1","2":"//cdn/ffzx/2"}}]"#,
        )
        .expect("json");
        let parsed = parse_ffz_list(&body);
        assert_eq!(parsed["ffzX"].modifier_flags, 3);
        assert!(parsed["ffzX"].zero_width);

        let mut room = RoomEmotes::default();
        room.ffz_channel
            .insert("Cat".to_owned(), def("Cat", "https://cdn/cat.webp"));
        let mut flip_x = def("ffzX", "https://cdn/ffzx.webp");
        flip_x.zero_width = true;
        flip_x.modifier_flags = 3; // Hidden | FlipX
        room.ffz_channel.insert("ffzX".to_owned(), flip_x);
        let mut flip_y = def("ffzY", "https://cdn/ffzy.webp");
        flip_y.zero_width = true;
        flip_y.modifier_flags = 5; // Hidden | FlipY
        room.ffz_channel.insert("ffzY".to_owned(), flip_y);
        let mut grow = def("ffzW", "https://cdn/ffzw.webp");
        grow.zero_width = true;
        grow.modifier_flags = 9; // Hidden | GrowX
        room.ffz_channel.insert("ffzW".to_owned(), grow);
        room.rebuild();

        // Hidden modifiers apply even without their own image downloaded,
        // consume the separating whitespace, and emit no extra segment.
        let mut images: HashMap<String, u128> = HashMap::new();
        images.insert("https://cdn/cat.webp".to_owned(), 1);
        let segments = build_segments(
            "Cat ffzX ffzY ffzW",
            &[],
            None,
            &images,
            &room,
            &GlobalEmotes::default(),
            None,
            true,
        );
        assert_eq!(segments.len(), 1);
        match &segments[0] {
            ChatSegment::Emote {
                image,
                effects,
                zero_width: false,
                ..
            } => {
                assert_eq!(*image, 1);
                assert_eq!(*effects, 2 | 4 | 8);
            }
            other => panic!("expected one effected emote, got {other:?}"),
        }

        // A modifier with no target emote renders as an ordinary emote.
        images.insert("https://cdn/ffzx.webp".to_owned(), 2);
        let standalone = build_segments(
            "ffzX",
            &[],
            None,
            &images,
            &room,
            &GlobalEmotes::default(),
            None,
            true,
        );
        assert!(matches!(
            &standalone[0],
            ChatSegment::Emote {
                image: 2,
                zero_width: false,
                effects: 0,
                ..
            }
        ));
    }

    #[test]
    fn bttv_personal_merges_below_seven_tv_for_the_owner() {
        let mut personal = PersonalEmotes::default();
        let mut bttv = HashMap::new();
        bttv.insert("X".to_owned(), def("X", "bttv"));
        bttv.insert("B".to_owned(), def("B", "bttv-only"));
        assert!(personal.set_bttv_personal(7, bttv));
        assert_eq!(personal.for_owner(7).expect("owner")["X"].url, "bttv");
        assert_eq!(personal.for_owner(7).expect("owner")["B"].url, "bttv-only");

        personal.add_entitlement(7, "SET".to_owned());
        let mut seven = HashMap::new();
        seven.insert("X".to_owned(), def("X", "7tv"));
        personal.set_loaded("SET", seven);
        // 7TV personal wins on a code collision; BTTV-only codes stay.
        assert_eq!(personal.for_owner(7).expect("owner")["X"].url, "7tv");
        assert_eq!(personal.for_owner(7).expect("owner")["B"].url, "bttv-only");

        assert!(personal.set_bttv_personal(7, HashMap::new()));
        assert_eq!(personal.for_owner(7).expect("owner")["X"].url, "7tv");
        assert!(!personal.for_owner(7).expect("owner").contains_key("B"));
    }

    #[test]
    #[ignore = "live: fetches FFZ/BTTV provider endpoints and image URLs"]
    fn live_provider_sets_parse_and_images_resolve() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let client = Rc::new(Client::new());
            let ffz_global = fetch_json(&client, "https://api.frankerfacez.com/v1/set/global")
                .await
                .expect("ffz global");
            let ffz_global = parse_ffz_global(&ffz_global);
            assert!(!ffz_global.is_empty(), "no FFZ default-set emotes parsed");
            let ffz_room = fetch_json(&client, "https://api.frankerfacez.com/v1/room/id/22484632")
                .await
                .expect("ffz room");
            let ffz_room = parse_ffz_room(&ffz_room);
            assert!(!ffz_room.is_empty(), "no FFZ room emotes parsed");

            let bttv_global =
                fetch_json(&client, "https://api.betterttv.net/3/cached/emotes/global")
                    .await
                    .expect("bttv global");
            let bttv_global = parse_bttv_list(&bttv_global);
            assert!(!bttv_global.is_empty(), "no BTTV global emotes parsed");
            let bttv_user = fetch_json(
                &client,
                "https://api.betterttv.net/3/cached/users/twitch/22484632",
            )
            .await
            .expect("bttv channel");
            let mut bttv_room = parse_bttv_list(&bttv_user["channelEmotes"]);
            bttv_room.extend(parse_bttv_list(&bttv_user["sharedEmotes"]));
            assert!(!bttv_room.is_empty(), "no BTTV channel emotes parsed");

            // Every resolved static URL must actually return image bytes: one
            // FFZ, one static BTTV and one animated BTTV (static first frame).
            let ffz_url = ffz_room
                .values()
                .find(|def| !def.zero_width)
                .or_else(|| ffz_room.values().next())
                .expect("ffz url")
                .url
                .clone();
            let bttv_static = bttv_room
                .values()
                .find(|def| !def.animated && !def.zero_width)
                .expect("bttv static")
                .url
                .clone();
            let bttv_animated = bttv_room
                .values()
                .find(|def| def.animated)
                .expect("bttv animated")
                .url
                .clone();
            for url in [&ffz_url, &bttv_static, &bttv_animated] {
                let bytes =
                    crate::gql::fetch_bytes(&client, url, siphon_shared::riffle::MAX_EMOTE_IMAGE)
                        .await
                        .unwrap_or_else(|error| panic!("{url}: {error}"));
                assert!(!bytes.is_empty(), "{url} returned an empty body");
                println!("image ok: {url} ({} bytes)", bytes.len());
            }
            println!(
                "providers ok: ffz global={} ffz room={} bttv global={} bttv room={}",
                ffz_global.len(),
                ffz_room.len(),
                bttv_global.len(),
                bttv_room.len()
            );
        });
    }

    #[test]
    fn provider_fixtures_parse() {
        let seven: Value = sonic_rs::from_str(
            r#"{"id":"S","emotes":[
                {"name":"wide","url":"https://cdn.7tv.app/emote/AAA/2x_static.webp","animated":true,"zero_width":true},
                {"name":"plain","url":"https://cdn.7tv.app/emote/BBB/2x.webp","animated":false,"zero_width":false}
            ]}"#,
        )
        .expect("fixture");
        let parsed = parse_seven_tv_set(&seven);
        let wide = parsed.get("wide").expect("wide");
        assert_eq!(wide.url, "https://cdn.7tv.app/emote/AAA/2x_static.webp");
        assert!(wide.animated && wide.zero_width);
        assert!(!parsed.get("plain").expect("plain").zero_width);

        let bttv: Value = sonic_rs::from_str(
            r#"[{"id":"e1","code":"wave","animated":false},{"id":"e2","code":"spin","animated":true,"modifier":true}]"#,
        )
        .expect("fixture");
        let parsed = parse_bttv_list(&bttv);
        // Static emote: `/2x.webp`. Animated: the static first-frame
        // rendition is `/static/2x.webp` (verified against the CDN).
        assert_eq!(
            parsed.get("wave").expect("wave").url,
            "https://cdn.betterttv.net/emote/e1/2x.webp"
        );
        let spin = parsed.get("spin").expect("spin");
        assert_eq!(
            spin.url,
            "https://cdn.betterttv.net/emote/e2/static/2x.webp"
        );
        assert!(spin.zero_width);

        // Real FFZ shapes (2026-12-15): `emoticons`, not `emotes`; global is
        // `default_sets` + `sets`; user-restricted sets must be skipped.
        let ffz_room: Value = sonic_rs::from_str(
            r#"{"sets":{"1":{"emoticons":[{"id":9,"name":"mod","urls":{"1":"https://cdn.frankerfacez.com/emote/9/1","2":"https://cdn.frankerfacez.com/emote/9/2"},"modifier":true}]}}}"#,
        )
        .expect("fixture");
        let parsed = parse_ffz_room(&ffz_room);
        let emote = parsed.get("mod").expect("mod");
        assert_eq!(emote.url, "https://cdn.frankerfacez.com/emote/9/2");
        assert!(emote.zero_width);

        let ffz_global: Value = sonic_rs::from_str(
            r#"{"default_sets":[3],"sets":{
                "3":{"emoticons":[{"id":3,"name":"g","urls":{"1":"https://cdn.frankerfacez.com/emote/3/1"}}]},
                "99":{"emoticons":[{"id":4,"name":"restricted","urls":{"1":"https://cdn.frankerfacez.com/emote/4/1"}}]}
            },"users":{"99":["someone"]}}"#,
        )
        .expect("fixture");
        let parsed = parse_ffz_global(&ffz_global);
        assert_eq!(
            parsed.get("g").expect("g").url,
            "https://cdn.frankerfacez.com/emote/3/1"
        );
        assert!(
            !parsed.contains_key("restricted"),
            "user-restricted global sets must be skipped"
        );
    }
}
