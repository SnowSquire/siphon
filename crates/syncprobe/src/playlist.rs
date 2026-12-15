//! Media-playlist parsing and the on-disk capture manifest.
//!
//! The parser mirrors the daemon's (`crates/daemon/src/playlist.rs`):
//! positional sequence numbers, `#EXT-X-TWITCH-ELAPSED-SECS` seeding the
//! broadcast-relative clock, `EXTINF` titles containing `|` are ads, and
//! `#EXT-X-PROGRAM-DATE-TIME` (PDT) applies to the next segment and is
//! extrapolated afterwards. PDT is the wall-clock anchor this whole probe
//! exists to test: a segment's PDT claims when its content was presented,
//! so two broadcasts of one room event should line up in PDT coordinates
//! up to their ingest pipelines.

use serde::Deserialize;
use serde::Serialize;

/// One media segment as recorded in a capture manifest.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Segment {
    /// Positional sequence number (`EXT-X-MEDIA-SEQUENCE` + index).
    pub sequence: u64,
    /// Broadcast-relative start, milliseconds from the broadcast origin.
    pub start_ms: u64,
    /// `EXTINF` duration, milliseconds.
    pub duration_ms: u64,
    /// Absolute `EXT-X-PROGRAM-DATE-TIME` of this segment, ms since epoch.
    /// `None` only before the first PDT tag in the playlist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pdt_ms: Option<u64>,
    /// Absolute segment URL.
    pub uri: String,
    /// Local file name under the track directory, once downloaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Absolute `EXT-X-MAP` (init) URL in effect, fMP4 only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub map_uri: Option<String>,
    /// Local init file name, once downloaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub map_file: Option<String>,
    /// Ad filler (`Amazon|...` in the `EXTINF` title): in the timeline,
    /// but not room audio, so windows covering it must not be trusted.
    pub is_ad: bool,
    /// An `EXT-X-DISCONTINUITY` preceded this segment.
    pub discontinuity_before: bool,
}

/// A captured track (one variant): playlist, segments, local files.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TrackManifest {
    /// `STABLE-VARIANT-ID` this track was captured from
    /// (`audio_only`, `720p60`, ...).
    pub variant: String,
    /// The DVR playlist URL it was parsed from.
    pub playlist_url: String,
    /// Segments in broadcast order (the captured prefix, normally).
    pub segments: Vec<Segment>,
}

/// Everything known about one captured broadcast.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct StreamManifest {
    /// Channel login, lowercase.
    pub login: String,
    pub user_id: String,
    /// Twitch broadcast id (`stream.id` from `StreamMetadata`).
    pub stream_id: String,
    /// Broadcast start as Twitch reported it (`stream.createdAt`).
    pub created_at: String,
    /// Broadcast start, ms since epoch.
    pub created_ms: i64,
    /// When this capture ran, ms since epoch.
    pub captured_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<TrackManifest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<TrackManifest>,
}

impl StreamManifest {
    /// The first captured audio segment's PDT: the wall-clock time of
    /// sample 0 of the decoded PCM, up to AAC priming.
    #[must_use]
    pub fn audio_pdt_ms(&self) -> Option<u64> {
        self.audio
            .as_ref()
            .and_then(|track| track.segments.first())
            .and_then(|segment| segment.pdt_ms)
    }

    /// Broadcast-relative start of the first captured audio segment.
    #[must_use]
    pub fn audio_first_start_ms(&self) -> u64 {
        self.audio
            .as_ref()
            .and_then(|track| track.segments.first())
            .map_or(0, |segment| segment.start_ms)
    }

    /// Whether any captured audio segment in `[start_ms, end_ms)`
    /// (broadcast-relative) is marked as an ad.
    #[must_use]
    pub fn audio_covers_ad(&self, start_ms: u64, end_ms: u64) -> bool {
        let Some(track) = self.audio.as_ref() else {
            return false;
        };
        track.segments.iter().any(|segment| {
            segment.is_ad
                && segment.start_ms < end_ms
                && start_ms < segment.start_ms.saturating_add(segment.duration_ms)
        })
    }
}

/// A parsed media playlist.
#[derive(Debug, Default)]
pub struct ParsedPlaylist {
    pub segments: Vec<Segment>,
    pub ended: bool,
}

/// Parse `text` (a media playlist fetched from `base_url`).
#[must_use]
pub fn parse_media_playlist(base_url: &str, text: &str) -> ParsedPlaylist {
    let mut out = ParsedPlaylist::default();
    let mut sequence: u64 = 0;
    let mut timestamp_ms: u64 = 0;
    let mut extinf: Option<(u64, bool)> = None;
    let mut pending_pdt: Option<u64> = None;
    let mut last_pdt: Option<u64> = None;
    let mut last_duration_ms: u64 = 0;
    let mut current_map: Option<String> = None;
    let mut discontinuity = false;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Some(tag) = line.strip_prefix('#') else {
            let Some((duration_ms, is_ad)) = extinf.take() else {
                continue;
            };
            let pdt_ms = pending_pdt
                .take()
                .or_else(|| last_pdt.map(|pdt| pdt.saturating_add(last_duration_ms)));
            last_pdt = pdt_ms;
            last_duration_ms = duration_ms;
            out.segments.push(Segment {
                sequence,
                start_ms: timestamp_ms,
                duration_ms,
                pdt_ms,
                uri: resolve_url(base_url, line),
                file: None,
                map_uri: current_map.clone(),
                map_file: None,
                is_ad,
                discontinuity_before: discontinuity,
            });
            discontinuity = false;
            sequence += 1;
            timestamp_ms += duration_ms;
            continue;
        };

        let (name, value) = tag.split_once(':').unwrap_or((tag, ""));
        match name {
            "EXT-X-MEDIA-SEQUENCE" => {
                if let Ok(front) = value.parse() {
                    sequence = front;
                }
            }
            "EXT-X-TWITCH-ELAPSED-SECS" => {
                if let Some(ms) = decimal_to_millis(value) {
                    timestamp_ms = ms;
                }
            }
            "EXT-X-MAP" => {
                if let Some(uri) = quoted_attribute(value, "URI") {
                    current_map = Some(resolve_url(base_url, uri));
                }
            }
            "EXT-X-DISCONTINUITY" => discontinuity = true,
            "EXT-X-PROGRAM-DATE-TIME" => {
                if let Some(ms) = parse_iso8601_millis(value)
                    && let Ok(ms) = u64::try_from(ms)
                {
                    pending_pdt = Some(ms);
                }
            }
            "EXT-X-ENDLIST" => out.ended = true,
            "EXT-X-TWITCH-PREFETCH" | "EXT-X-PREFETCH" => sequence += 1,
            "EXTINF" => {
                let (duration, title) = value.split_once(',').unwrap_or((value, ""));
                if let Some(ms) = decimal_to_millis(duration) {
                    extinf = Some((ms, title.contains('|')));
                }
            }
            _ => {}
        }
    }
    out
}

/// Resolve a possibly-relative URI against the playlist URL. Same rules as
/// the daemon's `dvr::resolve_url`.
#[must_use]
pub fn resolve_url(base_url: &str, uri: &str) -> String {
    if uri.starts_with("http://") || uri.starts_with("https://") {
        return uri.to_owned();
    }
    let origin_len = base_url.find("://").map_or(0, |index| index + 3);
    let path_start = base_url[origin_len..]
        .find('/')
        .map_or(base_url.len(), |index| origin_len + index);
    let origin = &base_url[..path_start];
    if let Some(absolute) = uri.strip_prefix('/') {
        return format!("{origin}/{absolute}");
    }
    let path_end = base_url.find('?').unwrap_or(base_url.len());
    let directory = base_url[..path_end]
        .rfind('/')
        .map_or(origin, |slash| &base_url[..slash]);
    format!("{directory}/{uri}")
}

/// `KEY="value"` out of a tag attribute list.
fn quoted_attribute<'a>(value: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{key}=\"");
    let start = value.find(&needle)? + needle.len();
    let rest = &value[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// Decimal seconds (`2.000`, `0.235`) to milliseconds, rounding half up on
/// the fourth fractional digit. Integer-only, like the daemon's.
#[must_use]
pub fn decimal_to_millis(text: &str) -> Option<u64> {
    let text = text.trim();
    let (int_part, frac_part) = text.split_once('.').unwrap_or((text, ""));
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let secs: u64 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().ok()?
    };
    // Ten-thousandths of a second, then round to millis.
    let mut frac: u64 = 0;
    for (index, byte) in frac_part.bytes().take(4).enumerate() {
        frac += u64::from(byte - b'0') * [1000, 100, 10, 1][index];
    }
    secs.checked_mul(1000)
        .and_then(|ms| ms.checked_add((frac + 5) / 10))
}

/// ISO-8601 (`2026-12-14T19:57:24.191Z`) to ms since the Unix epoch.
/// Twitch emits UTC; a numeric offset is accepted too.
#[must_use]
pub fn parse_iso8601_millis(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, rest) = text.split_once('T')?;
    let mut fields = date.split('-');
    let year: i64 = fields.next()?.parse().ok()?;
    let month: u32 = fields.next()?.parse().ok()?;
    let day: u32 = fields.next()?.parse().ok()?;
    if fields.next().is_some() || !(1..=12u32).contains(&month) || !(1..=31u32).contains(&day) {
        return None;
    }
    let (time, offset_minutes) = if let Some(time) = rest.strip_suffix('Z') {
        (time, 0i64)
    } else if let Some(position) = rest.rfind(['+', '-']) {
        let (time, offset) = rest.split_at(position);
        let sign: i64 = if offset.starts_with('-') { -1 } else { 1 };
        let (hours, minutes) = offset[1..].split_once(':')?;
        let hours: i64 = hours.parse().ok()?;
        let minutes: i64 = minutes.parse().ok()?;
        (time, sign * (hours * 60 + minutes))
    } else {
        (rest, 0)
    };
    let mut fields = time.split(':');
    let hour: i64 = fields.next()?.parse().ok()?;
    let minute: i64 = fields.next()?.parse().ok()?;
    let seconds = fields.next()?;
    if fields.next().is_some() || hour > 23 || minute > 59 {
        return None;
    }
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let second: i64 = seconds.parse().ok()?;
    if second > 60 {
        return None;
    }
    let mut millis: i64 = 0;
    for (index, byte) in fraction.bytes().take(3).enumerate() {
        if !byte.is_ascii_digit() {
            return None;
        }
        millis += i64::from(byte - b'0') * [100, 10, 1][index];
    }
    let days = days_from_civil(year, month, day);
    days.checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?
        .checked_mul(1_000)?
        .checked_add(millis)?
        .checked_sub(offset_minutes * 60_000)
}

/// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = i64::from((month + 9) % 12);
    let day_of_year = (153 * shifted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    const DVR: &str = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:12
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-TWITCH-ELAPSED-SECS:0.000
#EXT-X-PROGRAM-DATE-TIME:2026-12-14T19:57:24.191Z
#EXTINF:10.000,
dvr/0.ts
#EXTINF:10.000,
dvr/1.ts
#EXT-X-DISCONTINUITY
#EXTINF:2.000,Amazon|1
dvr/ad.ts
#EXT-X-ENDLIST
";

    #[test]
    fn parses_segments_pdts_ads_and_discontinuities() {
        let parsed = parse_media_playlist("https://cdn/v/index-dvr.m3u8", DVR);
        assert!(parsed.ended);
        assert_eq!(parsed.segments.len(), 3);
        assert_eq!(parsed.segments[0].start_ms, 0);
        assert_eq!(parsed.segments[0].pdt_ms, Some(1_797_278_244_191));
        // Extrapolated from the previous segment's end: +10 s.
        assert_eq!(parsed.segments[1].pdt_ms, Some(1_797_278_254_191));
        assert_eq!(parsed.segments[1].uri, "https://cdn/v/dvr/1.ts");
        assert!(parsed.segments[2].is_ad);
        assert!(parsed.segments[2].discontinuity_before);
        assert_eq!(parsed.segments[2].start_ms, 20_000);
    }

    #[test]
    fn tracks_map_changes() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init-a.mp4\"\n#EXTINF:10.000,\n0.m4s\n\
                    #EXT-X-MAP:URI=\"init-b.mp4\",BYTERANGE=\"100@5\"\n#EXTINF:10.000,\n1.m4s\n";
        let parsed = parse_media_playlist("https://cdn/v/index.m3u8", text);
        assert_eq!(
            parsed.segments[0].map_uri.as_deref(),
            Some("https://cdn/v/init-a.mp4")
        );
        assert_eq!(
            parsed.segments[1].map_uri.as_deref(),
            Some("https://cdn/v/init-b.mp4")
        );
    }

    #[test]
    fn iso8601_and_decimal() {
        assert_eq!(parse_iso8601_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso8601_millis("2026-12-14T19:57:24.191Z"),
            Some(1_797_278_244_191)
        );
        assert_eq!(
            parse_iso8601_millis("2024-02-29T12:34:56Z"),
            Some(1_709_210_096_000)
        );
        assert_eq!(
            parse_iso8601_millis("2000-01-01T01:00:00+01:00"),
            Some(946_684_800_000)
        );
        assert_eq!(parse_iso8601_millis("nope"), None);
        assert_eq!(decimal_to_millis("2.000"), Some(2000));
        assert_eq!(decimal_to_millis("0.2355"), Some(236));
        assert_eq!(decimal_to_millis(""), None);
        assert_eq!(decimal_to_millis("2.5x"), None);
    }
}
