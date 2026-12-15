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
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;

use siphon_shared::riffle::ChatSegment;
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
}

/// One room's third-party emote sets, by provider, plus which have landed.
#[derive(Debug, Default)]
pub struct RoomEmotes {
    pub seven_tv_channel: HashMap<String, EmoteDef>,
    pub bttv_channel: HashMap<String, EmoteDef>,
    pub ffz_channel: HashMap<String, EmoteDef>,
    pub seven_tv_loaded: bool,
    pub bttv_loaded: bool,
    pub ffz_loaded: bool,
}

/// The outcome of one set-loading pass: each provider's map when it has
/// one (fresh from the network, or the disk cache when the network failed
/// or the cache is still fresh).
#[derive(Debug, Default)]
pub struct LoadedSets {
    pub seven_tv: Option<HashMap<String, EmoteDef>>,
    pub bttv: Option<HashMap<String, EmoteDef>>,
    pub ffz: Option<HashMap<String, EmoteDef>>,
}

/// Resolves one code against the room and global sets, in the fixed
/// priority order: FFZ channel, BTTV channel, 7TV channel, FFZ global,
/// BTTV global, 7TV global (7TV personal sets are skipped in v1).
#[must_use]
pub fn resolve_third_party<'a>(
    code: &str,
    room: &'a RoomEmotes,
    global: &'a GlobalEmotes,
) -> Option<&'a EmoteDef> {
    room.ffz_channel
        .get(code)
        .or_else(|| room.bttv_channel.get(code))
        .or_else(|| room.seven_tv_channel.get(code))
        .or_else(|| global.ffz.get(code))
        .or_else(|| global.bttv.get(code))
        .or_else(|| global.seven_tv.get(code))
}

/// One third-party emote definition, as a provider set resolves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmoteDef {
    pub code: String,
    pub url: String,
    pub animated: bool,
    pub zero_width: bool,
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
pub fn build_segments(
    text: &str,
    twitch: &[(usize, usize, String)],
    reply_display_name: Option<&str>,
    images: &HashMap<String, u128>,
    room: &RoomEmotes,
    global: &GlobalEmotes,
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
            third_party_on,
        );
    }
    if segments.is_empty() {
        segments.push(ChatSegment::Text(String::new()));
    }
    segments
}

/// Drops a whitespace-only trailing text segment when the segment before it
/// is an emote: the gap a zero-width emote was typed across so it can stack
/// directly onto that emote.
fn strip_space_before_zero_width(segments: &mut Vec<ChatSegment>) {
    let Some(ChatSegment::Text(tail)) = segments.last() else {
        return;
    };
    if !tail.trim().is_empty() || segments.len() < 2 {
        return;
    }
    if matches!(segments[segments.len() - 2], ChatSegment::Emote { .. }) {
        segments.pop();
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
fn push_text_run(
    segments: &mut Vec<ChatSegment>,
    run: &str,
    strip_mention: Option<&str>,
    images: &HashMap<String, u128>,
    room: &RoomEmotes,
    global: &GlobalEmotes,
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
            .then(|| resolve_third_party(token, room, global))
            .flatten();
        if let Some(def) = third_party {
            match images.get(&def.url) {
                Some(image) => {
                    // A zero-width emote stacks onto the emote before it
                    // (`base WIDEALERT`), so the whitespace tokenizer
                    // emitted between the two must not split them.
                    if def.zero_width {
                        strip_space_before_zero_width(segments);
                    }
                    segments.push(ChatSegment::Emote {
                        image: *image,
                        code: token.to_owned(),
                        animated: def.animated,
                        zero_width: def.zero_width,
                    });
                }
                None => push_text(segments, token),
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

/// `flags` bit marking a 7TV emote zero-width (stacks on the previous one).
/// 256, measured on WIDEALERT (`01GD0BSJMG000FR6FMGA73Z2C6`, the canonical
/// zero-width emote) via `GET /v3/emotes/{id}`.
const SEVEN_TV_ZERO_WIDTH: u64 = 1 << 8;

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

/// The 7TV set object a channel's user payload names: embedded in the user
/// response, or fetched by the id either spelling carries.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn fetch_seven_tv_channel_set(client: &Client, channel_id: u64) -> Option<Value> {
    let user = fetch_json(
        client,
        &format!("https://7tv.io/v3/users/twitch/{channel_id}"),
    )
    .await?;
    if user["emote_set"]["emotes"].is_array() {
        return Some(user["emote_set"].clone());
    }
    let set_id = user["emote_set_id"]
        .as_str()
        .or_else(|| user["connections"][0]["emote_set_id"].as_str())?;
    fetch_json(client, &format!("https://7tv.io/v3/emote-sets/{set_id}")).await
}

/// Loads every global set (7TV, BTTV, FFZ), disk-cached.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
#[allow(
    clippy::large_futures,
    reason = "a cold set-loading job; boxing every provider future would churn the loader for no hot-path gain"
)]
pub async fn load_global_sets(client: &Rc<Client>) -> LoadedSets {
    let seven = load_provider_set(
        "7tv-global",
        "7TV",
        fetch_json(client, "https://7tv.io/v3/emote-sets/global"),
    )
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
    let seven = load_provider_set(
        &format!("7tv-{channel_id}"),
        "7TV",
        fetch_seven_tv_channel_set(client, channel_id),
    )
    .await
    .map(|body| parse_seven_tv_set(&body));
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
        bttv,
        ffz,
    }
}

/// Prefixes a CDN-relative URL (`//cdn…/x`) into an absolute one.
fn absolute_url(url: &str) -> String {
    url.strip_prefix("//")
        .map_or_else(|| url.to_owned(), |rest| format!("https://{rest}"))
}

/// Parses a 7TV emote-set object (`{emotes: [{name, data: {animated, flags,
/// tags, host: {url, files}}}]}`) keyed by code. The 2x WebP is the image.
#[must_use]
pub fn parse_seven_tv_set(value: &Value) -> HashMap<String, EmoteDef> {
    let mut out = HashMap::new();
    let Some(emotes) = value["emotes"].as_array() else {
        return out;
    };
    for entry in emotes {
        let data = &entry["data"];
        let Some(code) = entry["name"].as_str().or_else(|| data["name"].as_str()) else {
            continue;
        };
        let Some(host) = data["host"]["url"].as_str() else {
            continue;
        };
        let files = data["host"]["files"].as_array();
        let file = files.and_then(|list| {
            list.iter()
                .find(|f| f["name"].as_str() == Some("2x.webp"))
                .or_else(|| {
                    list.iter()
                        .find(|f| f["name"].as_str().is_some_and(|n| n.ends_with("2x.webp")))
                })
                .or_else(|| list.iter().find(|f| f["format"].as_str() == Some("WEBP")))
                .or_else(|| list.first())
        });
        let Some(file_name) = file.and_then(|f| f["name"].as_str()) else {
            continue;
        };
        let flags = data["flags"]
            .as_u64()
            .or_else(|| entry["flags"].as_u64())
            .unwrap_or(0);
        let zero_width = flags & SEVEN_TV_ZERO_WIDTH != 0
            || data["tags"].as_array().is_some_and(|tags| {
                tags.iter().any(|tag| {
                    tag.as_str().is_some_and(|t| {
                        t.eq_ignore_ascii_case("zero-width") || t.eq_ignore_ascii_case("zerowidth")
                    })
                })
            });
        let url = absolute_url(&format!("{host}/{file_name}"));
        out.insert(
            code.to_owned(),
            EmoteDef {
                code: code.to_owned(),
                url,
                animated: data["animated"].as_bool().unwrap_or(false),
                zero_width,
            },
        );
    }
    out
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
        out.insert(
            code.to_owned(),
            EmoteDef {
                code: code.to_owned(),
                url: absolute_url(url),
                animated: entry["animated"].as_bool().unwrap_or(false),
                zero_width,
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
        assert_eq!(
            resolve_third_party("X", &room, &global).expect("def").url,
            "ffz-channel"
        );
        room.ffz_channel.clear();
        assert_eq!(
            resolve_third_party("X", &room, &global).expect("def").url,
            "bttv-channel"
        );
        room.bttv_channel.clear();
        assert_eq!(
            resolve_third_party("X", &room, &global).expect("def").url,
            "7tv-channel"
        );
        room.seven_tv_channel.clear();
        assert_eq!(
            resolve_third_party("X", &room, &global).expect("def").url,
            "ffz-global"
        );
        assert_eq!(resolve_third_party("nope", &room, &global), None);
    }

    #[test]
    fn third_party_tokens_become_segments_and_zero_width_stacks() {
        let mut room = RoomEmotes::default();
        room.seven_tv_channel
            .insert("wide".to_owned(), def("wide", "https://cdn/wide.webp"));
        let mut zw = def("zw", "https://cdn/zw.webp");
        zw.zero_width = true;
        room.seven_tv_channel.insert("zw".to_owned(), zw);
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
            false,
        );
        assert_eq!(text_of(&off), "wide zw done");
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
            r#"{"emotes":[
                {"name":"wide","data":{"animated":true,"flags":256,"host":{"url":"//cdn.7tv.app/emote/AAA","files":[{"name":"1x.webp","format":"WEBP"},{"name":"2x.webp","format":"WEBP"},{"name":"2x.gif","format":"GIF"}]}}},
                {"name":"plain","data":{"animated":false,"flags":0,"host":{"url":"//cdn.7tv.app/emote/BBB","files":[{"name":"1x.webp","format":"WEBP"}]}}}
            ]}"#,
        )
        .expect("fixture");
        let parsed = parse_seven_tv_set(&seven);
        let wide = parsed.get("wide").expect("wide");
        assert_eq!(wide.url, "https://cdn.7tv.app/emote/AAA/2x.webp");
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
