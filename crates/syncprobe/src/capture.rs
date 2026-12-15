//! Capture: find a live broadcast's private DVR playlist, download its
//! first minutes (audio and video variants), and store the PDT table that
//! makes the capture reusable without re-downloading.
//!
//! Discovery is the daemon's (`crates/daemon/src/media/dvr.rs`): the
//! broadcast's `StreamMetadata` gives channel id, stream id and start;
//! the private DVR object lives at
//! `sha1("{channel}_{stream_id}_{start}")[..20]_{channel}_{stream_id}_{start}/{variant}/index-dvr.m3u8`
//! on one of Twitch's VOD domains. There is no HTTP client in this crate:
//! curl fetches, ffmpeg decodes, both already on the box, and all the
//! interesting mathematics is in `dsp`/`analyze`.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use sonic_rs::JsonValueTrait as _;
use sonic_rs::pointer;

use crate::playlist::ParsedPlaylist;
use crate::playlist::Segment;
use crate::playlist::StreamManifest;
use crate::playlist::TrackManifest;
use crate::playlist::parse_iso8601_millis;
use crate::playlist::parse_media_playlist;
use crate::sha1;

const GQL_ENDPOINT: &str = "https://gql.twitch.tv/gql";
const DEFAULT_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const STREAM_METADATA_HASH: &str =
    "b57f9b910f8cd1a4659d894fe7550ccc81ec9052c01e438b290fd66a040b9b93";

/// Twitch's VOD edge hosts; a private DVR lives on exactly one of them.
const VOD_DOMAINS: [&str; 12] = [
    "https://ds0h3roq6wcgc.cloudfront.net",
    "https://d2nvs31859zcd8.cloudfront.net",
    "https://d2aba1wr3818hz.cloudfront.net",
    "https://d3c27h4odz752x.cloudfront.net",
    "https://dgeft87wbj63p.cloudfront.net",
    "https://d1m7jfoe9zdc1j.cloudfront.net",
    "https://d3vd9lfkzbru3h.cloudfront.net",
    "https://ddacn6pr5v0tl.cloudfront.net",
    "https://d3aqoihi2n8ty8.cloudfront.net",
    "https://d3fi1amfgojobc.cloudfront.net",
    "https://d2vi6trrdongqn.cloudfront.net",
    "https://d3stzm2eumvgb4.cloudfront.net",
];

/// Audio rate the decode targets: speech sync needs far less than 48 kHz,
/// and 16 kHz keeps a 15-minute GCC-PHAT window cheap.
pub const SAMPLE_RATE: u32 = 16_000;

/// Run a program, returning stdout. On failure the error carries the tail
/// of stderr (curl/ffmpeg are chatty exactly where it matters).
fn run(program: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("spawn {program}: {error}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr
            .chars()
            .rev()
            .take(800)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        Err(format!(
            "{program} {} failed ({}): {tail}",
            args.join(" "),
            output.status
        ))
    }
}

fn curl_get(url: &str) -> Result<Vec<u8>, String> {
    run("curl", &["-fsSL", "--max-time", "120", url])
}

fn curl_head_ok(url: &str) -> bool {
    run(
        "curl",
        &[
            "-sSL",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-I",
            "--max-time",
            "10",
            url,
        ],
    )
    .is_ok_and(|out| String::from_utf8_lossy(&out).trim() == "200")
}

fn curl_download(url: &str, dest: &Path) -> Result<(), String> {
    if let Ok(metadata) = std::fs::metadata(dest)
        && metadata.len() > 0
    {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let tmp = dest.with_extension("part");
    run(
        "curl",
        &[
            "-fsSL",
            "--retry",
            "3",
            "-o",
            tmp.to_str().ok_or("non-utf8 path")?,
            url,
        ],
    )?;
    std::fs::rename(&tmp, dest).map_err(|error| error.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(0)
        })
}

/// `StreamMetadata` for a live channel: `(user_id, stream_id, created_ms,
/// created_at)`. `None` when the channel is offline.
fn stream_metadata(login: &str) -> Result<Option<(String, String, i64, String)>, String> {
    let body = sonic_rs::to_string(&sonic_rs::json!([{
        "operationName": "StreamMetadata",
        "variables": { "channelLogin": login, "includeIsDJ": false },
        "extensions": {
            "persistedQuery": { "version": 1, "sha256Hash": STREAM_METADATA_HASH }
        }
    }]))
    .map_err(|error| error.to_string())?;
    let stdout = run(
        "curl",
        &[
            "-fsSL",
            "--max-time",
            "30",
            "-X",
            "POST",
            GQL_ENDPOINT,
            "-H",
            &format!("Client-Id: {DEFAULT_CLIENT_ID}"),
            "-H",
            "Content-Type: text/plain;charset=UTF-8",
            "-d",
            &body,
        ],
    )?;
    let value: sonic_rs::Value =
        sonic_rs::from_slice(&stdout).map_err(|error| error.to_string())?;
    let user = value
        .pointer(pointer![0, "data", "user"])
        .ok_or("gql: no user")?;
    let user_id = user
        .pointer(pointer!["id"])
        .and_then(|id| id.as_str())
        .ok_or("gql: no user id")?
        .to_owned();
    let stream = user.pointer(pointer!["stream"]).ok_or("gql: no stream")?;
    if stream.is_null() {
        return Ok(None);
    }
    let stream_id = stream
        .pointer(pointer!["id"])
        .and_then(|id| id.as_str())
        .ok_or("gql: no stream id")?
        .to_owned();
    let created_at = stream
        .pointer(pointer!["createdAt"])
        .and_then(|at| at.as_str())
        .ok_or("gql: no createdAt")?
        .to_owned();
    let created_ms = parse_iso8601_millis(&created_at).ok_or("gql: bad createdAt")?;
    Ok(Some((user_id, stream_id, created_ms, created_at)))
}

/// Twitch's private DVR object name for one start-time offset.
fn dvr_path(channel: &str, stream_id: &str, start_secs: i64, offset: i64) -> (String, String) {
    let path = format!("{channel}_{stream_id}_{}", start_secs + offset);
    let digest = sha1::hex(path.as_bytes());
    (digest[..20].to_owned(), path)
}

/// Probe every VOD domain (offsets 0, -1, +1 s) for one variant's DVR
/// playlist. Returns the first URL that answers HEAD with 200.
fn find_dvr_url(channel: &str, stream_id: &str, start_secs: i64, variant: &str) -> Option<String> {
    for offset in [0i64, -1, 1] {
        let (hash, path) = dvr_path(channel, stream_id, start_secs, offset);
        for domain in VOD_DOMAINS {
            let url = format!("{domain}/{hash}_{path}/{variant}/index-dvr.m3u8");
            if curl_head_ok(&url) {
                return Some(url);
            }
        }
    }
    None
}

fn extension_of(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    match path.rsplit_once('.') {
        Some((_, ext))
            if !ext.is_empty()
                && ext.len() <= 5
                && ext.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            ext.to_ascii_lowercase()
        }
        _ => "ts".to_owned(),
    }
}

/// Download one track's segments (and init maps), write the raw playlist
/// and a local playlist ffmpeg can decode offline, and return its
/// manifest with `file`/`map_file` filled and PDTs intact.
fn capture_track(
    track_dir: &Path,
    variant_preferences: &[String],
    login: &str,
    stream_id: &str,
    start_secs: i64,
    upto_ms: u64,
) -> Result<Option<TrackManifest>, String> {
    let mut chosen: Option<(String, String, Vec<u8>, ParsedPlaylist)> = None;
    for variant in variant_preferences {
        let Some(url) = find_dvr_url(login, stream_id, start_secs, variant) else {
            continue;
        };
        let bytes = curl_get(&url)?;
        let text = String::from_utf8(bytes).map_err(|error| error.to_string())?;
        let parsed = parse_media_playlist(&url, &text);
        if parsed.segments.is_empty() {
            continue;
        }
        std::fs::create_dir_all(track_dir).map_err(|error| error.to_string())?;
        std::fs::write(track_dir.join("playlist.m3u8"), &text)
            .map_err(|error| error.to_string())?;
        chosen = Some((variant.clone(), url, text.into_bytes(), parsed));
        break;
    }
    let Some((variant, playlist_url, _raw, parsed)) = chosen else {
        return Ok(None);
    };

    let segs_dir = track_dir.join("segs");
    std::fs::create_dir_all(&segs_dir).map_err(|error| error.to_string())?;

    let mut segments: Vec<Segment> = parsed
        .segments
        .into_iter()
        .filter(|segment| segment.start_ms < upto_ms)
        .collect();

    // Init maps first: distinct, in first-appearance order.
    let mut init_files: Vec<(String, String)> = Vec::new();
    for segment in &segments {
        let Some(map_uri) = segment.map_uri.clone() else {
            continue;
        };
        if !init_files.iter().any(|(uri, _)| uri == &map_uri) {
            let name = format!("init{}.{}", init_files.len(), extension_of(&map_uri));
            curl_download(&map_uri, &track_dir.join(&name))?;
            init_files.push((map_uri, name));
        }
    }
    let mut downloaded = 0usize;
    for segment in &mut segments {
        let name = format!(
            "segs/{:06}.{}",
            segment.sequence,
            extension_of(&segment.uri)
        );
        curl_download(&segment.uri, &track_dir.join(&name))?;
        if let Some(map_uri) = &segment.map_uri {
            segment.map_file = init_files
                .iter()
                .find(|(uri, _)| uri == map_uri)
                .map(|(_, name)| name.clone());
        }
        segment.file = Some(name);
        downloaded += 1;
    }
    write_local_playlist(track_dir, &segments)?;
    println!("capture: {login} {variant} {downloaded} segment(s) from {playlist_url}");
    Ok(Some(TrackManifest {
        variant,
        playlist_url,
        segments,
    }))
}

/// A local HLS playlist over the downloaded files, for ffmpeg.
fn write_local_playlist(track_dir: &Path, segments: &[Segment]) -> Result<(), String> {
    use std::fmt::Write as _;
    let mut text = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    let target = segments
        .iter()
        .map(|segment| segment.duration_ms.div_ceil(1000))
        .max()
        .unwrap_or(1);
    let _ = writeln!(text, "#EXT-X-TARGETDURATION:{target}");
    if let Some(first) = segments.first() {
        let _ = writeln!(text, "#EXT-X-MEDIA-SEQUENCE:{}", first.sequence);
    }
    let mut current_map: Option<&str> = None;
    for (index, segment) in segments.iter().enumerate() {
        if segment.discontinuity_before && index > 0 {
            text.push_str("#EXT-X-DISCONTINUITY\n");
        }
        if let Some(map_file) = segment.map_file.as_deref()
            && current_map != Some(map_file)
        {
            let _ = writeln!(text, "#EXT-X-MAP:URI=\"{map_file}\"");
            current_map = Some(map_file);
        }
        let seconds = format!(
            "{}.{:03}",
            segment.duration_ms / 1000,
            segment.duration_ms % 1000
        );
        let _ = writeln!(text, "#EXTINF:{seconds},");
        text.push_str(segment.file.as_deref().unwrap_or(""));
        text.push('\n');
    }
    text.push_str("#EXT-X-ENDLIST\n");
    std::fs::write(track_dir.join("local.m3u8"), text).map_err(|error| error.to_string())
}

/// Capture one live channel's audio and (optionally) video tracks into
/// `<out>/<login>/`, plus its PDT manifest. Returns the manifest.
pub fn capture_stream(
    login: &str,
    out_dir: &Path,
    minutes: u64,
    audio_variants: &[String],
    video_variants: Option<&[String]>,
) -> Result<StreamManifest, String> {
    let login = login.to_ascii_lowercase();
    let Some((user_id, stream_id, created_ms, created_at)) = stream_metadata(&login)? else {
        return Err(format!("{login} is not live (no StreamMetadata stream)"));
    };
    let start_secs = created_ms.div_euclid(1000);
    let upto_ms = minutes.saturating_mul(60_000);
    let root = out_dir.join(&login);
    std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;

    let audio = capture_track(
        &root.join("audio"),
        audio_variants,
        &login,
        &stream_id,
        start_secs,
        upto_ms,
    )?;
    let video = match video_variants {
        Some(preferences) => capture_track(
            &root.join("video"),
            preferences,
            &login,
            &stream_id,
            start_secs,
            upto_ms,
        )?,
        None => None,
    };
    if audio.is_none() && video.is_none() {
        return Err(format!(
            "{login}: no DVR playlist for any of {audio_variants:?}"
        ));
    }
    let manifest = StreamManifest {
        login: login.clone(),
        user_id,
        stream_id,
        created_at,
        created_ms,
        captured_at_ms: now_ms(),
        audio,
        video,
    };
    let json = sonic_rs::to_string_pretty(&manifest).map_err(|error| error.to_string())?;
    std::fs::write(root.join("manifest.json"), json).map_err(|error| error.to_string())?;
    println!(
        "capture: {} manifest -> {}",
        login,
        root.join("manifest.json").display()
    );
    Ok(manifest)
}

/// Load `<login>/manifest.json` from a capture directory.
pub fn load_manifest(login_dir: &Path) -> Result<StreamManifest, String> {
    let text = std::fs::read_to_string(login_dir.join("manifest.json"))
        .map_err(|error| format!("{}: {error}", login_dir.display()))?;
    sonic_rs::from_str(&text).map_err(|error| error.to_string())
}

/// Logins captured under `capture_dir` (subdirectories with a manifest),
/// sorted.
#[must_use]
pub fn captured_logins(capture_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(capture_dir) else {
        return Vec::new();
    };
    let mut logins: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().join("manifest.json").exists())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    logins.sort();
    logins
}

/// Decode one captured stream: audio track to mono 16 kHz f32le PCM
/// (`<login>/audio.pcm`), video track remuxed by copy (`<login>/video.mp4`).
/// Sample 0 of the PCM is the first captured audio segment's first sample;
/// the manifest's first-segment PDT and `start_ms` anchor it in wall and
/// broadcast-relative time respectively.
pub fn decode_stream(login_dir: &Path) -> Result<(), String> {
    let manifest = load_manifest(login_dir)?;
    if manifest.audio.is_some() {
        let pcm = login_dir.join("audio.pcm");
        let playlist = login_dir.join("audio").join("local.m3u8");
        run(
            "ffmpeg",
            &[
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-i",
                playlist.to_str().ok_or("non-utf8 path")?,
                "-vn",
                "-ac",
                "1",
                "-ar",
                &SAMPLE_RATE.to_string(),
                "-f",
                "f32le",
                pcm.to_str().ok_or("non-utf8 path")?,
            ],
        )?;
        let bytes = std::fs::metadata(&pcm).map_or(0, |meta| meta.len());
        println!(
            "decode: {} audio.pcm {} samples ({:.1} s)",
            manifest.login,
            bytes / 4,
            bytes as f64 / 4.0 / f64::from(SAMPLE_RATE)
        );
    }
    if manifest
        .video
        .as_ref()
        .is_some_and(|track| track.variant != "audio_only")
    {
        let mp4: PathBuf = login_dir.join("video.mp4");
        if !mp4.exists() {
            let playlist = login_dir.join("video").join("local.m3u8");
            run(
                "ffmpeg",
                &[
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-i",
                    playlist.to_str().ok_or("non-utf8 path")?,
                    "-map",
                    "0:v:0",
                    "-c:v",
                    "copy",
                    "-movflags",
                    "+faststart",
                    mp4.to_str().ok_or("non-utf8 path")?,
                ],
            )?;
        }
        println!("decode: {} video.mp4", manifest.login);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dvr_path_matches_the_daemon_vector() {
        let (hash, path) = dvr_path("sunnys", "123", 1_794_119_852, 0);
        assert_eq!(hash, "22de0f875bc867cf4d8f");
        assert_eq!(path, "sunnys_123_1794119852");
    }

    #[test]
    fn extension_parsing() {
        assert_eq!(extension_of("https://cdn/a/1.ts"), "ts");
        assert_eq!(extension_of("https://cdn/a/1.m4s?x=1"), "m4s");
        assert_eq!(extension_of("https://cdn/a/noext"), "ts");
    }
}
