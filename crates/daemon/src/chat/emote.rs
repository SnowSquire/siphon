//! Message -> segments: Twitch emote ranges are authoritative and
//! positional; the text between them is drawn with mention/link detection.
//! Third-party provider resolution (7TV/BTTV/FFZ) builds on this in a later
//! phase: a token that resolves to an emote image becomes an `Emote`
//! segment instead of text, and a zero-width emote stacks onto the previous
//! one by carrying `zero_width` (the renderer overlays it).

use std::collections::HashMap;

use siphon_shared::riffle::ChatSegment;

/// One room's third-party emote sets, by provider. Empty until the room's
/// set loads land (a later phase); Twitch ranges need none of this.
#[derive(Debug, Default)]
#[allow(
    dead_code,
    reason = "provider sets are loaded and read by segment resolution in the emotes phase"
)]
pub struct RoomEmotes {
    pub seven_tv_channel: HashMap<String, EmoteDef>,
    pub bttv_channel: HashMap<String, EmoteDef>,
    pub ffz_channel: HashMap<String, EmoteDef>,
    pub seven_tv_loaded: bool,
    pub bttv_loaded: bool,
    pub ffz_loaded: bool,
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
        );
    }
    if segments.is_empty() {
        segments.push(ChatSegment::Text(String::new()));
    }
    segments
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

/// Splits one text run on whitespace, classifying each token as a mention or
/// a link where it plainly is one; everything else stays text (coalesced).
fn push_text_run(segments: &mut Vec<ChatSegment>, run: &str, strip_mention: Option<&str>) {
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
        if let Some(host) = link_host(token) {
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
        let early = build_segments(text, &ranges, None, &HashMap::new());
        assert_eq!(text_of(&early), text);
        // After: the image segment carries the code for fallback/tips.
        let mut images = HashMap::new();
        images.insert(twitch_image_url("25"), 42u128);
        let late = build_segments(text, &ranges, None, &images);
        assert!(matches!(
            &late[1],
            ChatSegment::Emote { image: 42, code, .. } if code == "Kappa"
        ));
    }

    #[test]
    fn a_reply_leading_mention_is_stripped_for_display() {
        let segments = build_segments("@Bob hello there", &[], Some("Bob"), &HashMap::new());
        assert_eq!(text_of(&segments), "hello there");
    }

    #[test]
    fn mentions_and_links_are_classified() {
        let segments = build_segments(
            "hey @Alice see https://Example.com/x, ok",
            &[],
            None,
            &HashMap::new(),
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
}
