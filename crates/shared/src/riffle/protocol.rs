//! Serializable state shared by the Siphon backend and its UI.
//!
//! Every type in this module crosses the RPC, so the two sides cannot drift:
//! the daemon builds these values and the UI renders them. Behavior (config
//! files, GQL, Hermes, pipelines) stays in the daemon; this crate only owns
//! the shape and the frame codec.

use std::num::NonZeroU16;
use std::num::NonZeroU64;

use serde::Deserialize;
use serde::Serialize;

/// Monotonic protocol revision. Both sides refuse a mismatch before decoding
/// anything else, so a stale UI gets a typed error instead of a panic.
pub const PROTOCOL_VERSION: u16 = 14; // Arbitrary until release.

/// First field of `Hello`; a cheap guard against a client that connected to
/// the wrong endpoint or some unrelated local service.
pub const MAGIC: u32 = 0x5349_5048; // "SIPH"

/// Largest accepted frame. Rejected before allocating the payload.
pub const MAX_FRAME: usize = 1024 * 1024;

/// Largest avatar [`Request::GetAvatar`] will return.
///
/// Well under [`MAX_FRAME`]: the payload is one `Vec<u8>`, and an oversized
/// picture has to fail as *that picture* rather than as a frame that takes the
/// whole connection down. Twitch's profile pictures are tens of kilobytes.
pub const MAX_AVATAR: usize = 512 * 1024;

/// Largest emote image [`Request::GetEmoteImage`] will return: an emote is a
/// few kilobytes by design, so this cap only refuses a picture that was never
/// an emote.
pub const MAX_EMOTE_IMAGE: usize = 256 * 1024;

/// What quality a request asks for: an exact variant id, or a height cap.
///
/// Keeping them distinct matters: an exact id that happens to look like
/// a height (`720p`) is still an exact id and wins by name, while a
/// height cap resolves to the best rendition at or below it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum QualityRef {
    /// An exact Twitch `STABLE-VARIANT-ID`.
    Exact(Box<str>),
    /// A height cap in pixels (the preferred-quality setting).
    Height(NonZeroU16),
}

impl QualityRef {
    /// An exact variant id, from user-typed text.
    #[must_use]
    pub fn exact(text: &str) -> Self {
        Self::Exact(text.into())
    }
}

impl std::fmt::Display for QualityRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(id) => formatter.write_str(id),
            Self::Height(height) => write!(formatter, "{height}p"),
        }
    }
}

/// Identity of one pipeline: a Twitch channel id and an optional
/// `STABLE-VARIANT-ID`. `None` means the monitor's best variant.
///
/// The id, not the login: the daemon already holds `config.channels[].id`, and
/// a login is a name the Channels list can resolve, not an identity. The UI
/// resolves the login for display from its channel list.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamKey {
    /// Twitch channel id. Display and attribution; it is not the identity of a
    /// broadcast, so a restream reuses it.
    pub channel: u64,
    /// Twitch's `BROADCAST-ID`. This *is* the identity: a streamer who ends and
    /// restarts is a different stream, and a lane watching the old one must not
    /// silently inherit the new one. `None` means "not resolved yet".
    pub stream_id: Option<NonZeroU64>,
    /// What quality was asked for: an exact `STABLE-VARIANT-ID`
    /// (`chunked`, `720p60`, `audio_only`, ...), a height cap, or the
    /// default (best) rendition when `None`.
    pub quality: Option<QualityRef>,
}

impl StreamKey {
    /// A key for a request that has not resolved its broadcast yet.
    #[must_use]
    pub const fn new(channel: u64, quality: Option<QualityRef>) -> Self {
        Self {
            channel,
            stream_id: None,
            quality,
        }
    }

    /// The same key, pinned to the broadcast it turned out to be.
    #[must_use]
    pub fn with_stream(self, stream_id: NonZeroU64) -> Self {
        Self {
            stream_id: Some(stream_id),
            ..self
        }
    }
}

/// One pipeline's identity: the channel and the variant it serves.
///
/// A [`StreamKey`] is this plus the broadcast id. The two are different
/// identities: a restream keeps the pipeline key while the broadcast id
/// changes, and a viewer of the old broadcast must not inherit the new one.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineId {
    pub channel: u64,
    pub quality: Option<QualityRef>,
}

impl PipelineId {
    #[must_use]
    pub fn new(channel: u64, quality: Option<&QualityRef>) -> Self {
        Self {
            channel,
            quality: quality.cloned(),
        }
    }
}

impl From<&StreamKey> for PipelineId {
    fn from(key: &StreamKey) -> Self {
        Self::new(key.channel, key.quality.as_ref())
    }
}

/// Where a lane is playing.
///
/// Externally tagged, not `#[serde(tag = ...)]`: an internally tagged enum is
/// deserialized through `deserialize_any`, which postcard refuses
/// (`WontImplement`), so a tagged version makes every `StreamOpen`/
/// `StreamUpdate`/`StreamSeek` undecodable on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlaybackPosition {
    /// The live edge. Never faster than the source, so this is where a viewer
    /// that has caught up sits.
    Live,
    /// An absolute point, in milliseconds since the start of the broadcast.
    Absolute { pts_ms: u64 },
}

/// What a lane is doing, sent when it changes and as a drift correction every
/// five seconds. The daemon predicts the playhead from this; it is the whole of
/// the flow control.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamPlayback {
    pub position: PlaybackPosition,
    /// `0.25..=4.0`. Above 1.0 is catch-up; the client stalls when it runs dry.
    pub rate: f32,
    /// How far ahead of the playhead the client may be pushed. This is the
    /// client's RAM, clamped to `1_000..=120_000` by the daemon.
    pub buffer_ms: u32,
}

/// One codec's configuration record, sent once and reliably before any object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VideoCodec {
    H264,
    H265,
    Av1,
}

/// Video configuration. `extradata` is the raw `avcC` / `hvcC` / `av1C` record,
/// which is bit-for-bit what `avcodec_open2` takes, so the daemon never models
/// parameter sets and a new codec needs no new message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoConfig {
    pub codec: VideoCodec,
    pub extradata: Vec<u8>,
    pub timescale: u32,
    pub width: u32,
    pub height: u32,
    /// Broadcast-ms origin of the container video clock: container
    /// pts ticks convert to broadcast ms as
    /// `ticks * 1000 / timescale + origin_ms`. The client adds it
    /// when reporting consumed position for flow control (its own
    /// frame pts are container-based; the daemon's playhead is
    /// broadcast-based). Zero until the producer's anchor is known.
    #[serde(default)]
    pub origin_ms: i64,
}

/// Audio configuration: raw AAC, no ADTS, with the `AudioSpecificConfig` in
/// `extradata`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioConfig {
    pub extradata: Vec<u8>,
    pub timescale: u32,
    pub sample_rate: u32,
    pub channels: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamConfig {
    pub video: Option<VideoConfig>,
    pub audio: Option<AudioConfig>,
}

/// Ask for a position. The daemon aligns to the GOP's keyframe, so the answer
/// is [`StreamStarted`], not this position verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamSeek {
    pub target: PlaybackPosition,
}

/// Where the daemon actually started.
///
/// The client discards decoded frames until its own target. `trimmed` is true
/// when the request had to be clamped forward because it fell outside the
/// retained window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamStarted {
    pub start_pts_ms: u64,
    pub start_sequence: u64,
    pub trimmed: bool,
}

/// One attached lane, for the UI's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LaneState {
    Attached,
    /// Feeding, but the client's buffer is full.
    Paused,
    /// The window no longer holds the position.
    Starved,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneView {
    pub key: StreamKey,
    pub state: LaneState,
    /// Where the client says it is.
    pub position_ms: u64,
    /// Where the daemon thinks it is, after rate and elapsed time.
    pub playhead_ms: u64,
    /// How far ahead of the playhead the daemon has pushed.
    pub buffered_ahead_ms: u64,
    pub rate: f32,
    pub dropped_video: u32,
    pub dropped_audio: u32,
    /// True while the picture is smeared and waiting for the next IDR.
    pub recovering: bool,
    pub started_ms: u64,
}

/// One followed channel.
///
/// `record` is the per-channel monitor: true starts a recording pipeline on
/// `stream-up`. It is the only switch left here, because it is the only one
/// that makes the daemon *do* something; the notification switches belong to
/// the client and live in its own settings file (`siphon_shared::settings`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Channel {
    pub login: String,
    pub id: u64,
    pub display_name: Option<String>,
    pub record: bool,
}

/// Reads an optional avatar content id. The id is a `u128` (the xxh3-128
/// of the picture bytes); config files written before it was typed carry
/// it as the 32-char lowercase hex string it used to be, and those still
/// read, so an upgrade keeps the account (and its picture id) instead of
/// discarding the whole config over one field's shape.
fn de_opt_u128_id<'de, D>(deserializer: D) -> Result<Option<u128>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct AvatarIdValue;
    impl serde::de::Visitor<'_> for AvatarIdValue {
        type Value = u128;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an avatar content id as u128 or legacy hex string")
        }

        fn visit_u128<E: serde::de::Error>(self, value: u128) -> Result<Self::Value, E> {
            Ok(value)
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
            Ok(u128::from(value))
        }

        fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
            u128::try_from(value).map_err(|_| E::custom("avatar id is negative"))
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
            let trimmed = value.trim();
            let hex = trimmed.strip_prefix("0x").unwrap_or(trimmed);
            u128::from_str_radix(hex, 16)
                .map_err(|_| E::custom("avatar id is not a 128-bit hex string"))
        }

        fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
            self.visit_str(&value)
        }
    }

    struct AvatarId;
    impl<'de> serde::de::Visitor<'de> for AvatarId {
        type Value = Option<u128>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an avatar content id as u128 or legacy hex string")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            // Human-readable formats (the JSON config) carry the id as a
            // hex string (see Account's Serialize impl) and may also meet
            // a plain number in a hand-edited file, so they get
            // `deserialize_any`; the postcard wire carries the `u128`
            // itself and is not self-describing.
            if deserializer.is_human_readable() {
                deserializer.deserialize_any(AvatarIdValue).map(Some)
            } else {
                deserializer.deserialize_u128(AvatarIdValue).map(Some)
            }
        }

        fn visit_u128<E: serde::de::Error>(self, value: u128) -> Result<Self::Value, E> {
            Ok(Some(value))
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
            AvatarIdValue.visit_str(value).map(Some)
        }
    }
    deserializer.deserialize_option(AvatarId)
}

/// Writes an optional `u128` id: as the integer itself on the wire, as
/// zero-padded hex in human-readable formats (the JSON config files
/// existing installs already carry).
#[allow(
    clippy::ref_option,
    reason = "serde's serialize_with passes &Option<T> by convention"
)]
fn ser_opt_u128_id<S>(id: &Option<u128>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match id {
        Some(id) if serializer.is_human_readable() => {
            serializer.serialize_some(&format!("{id:032x}"))
        }
        Some(id) => serializer.serialize_some(id),
        None => serializer.serialize_none(),
    }
}

/// Reads an optional ms-epoch timestamp whose persisted legacy form
/// used `0` for "none" (streak-attempt fields before they were
/// `Option<i64>`): `0` and null both read as `None`, anything else as
/// `Some`. The wire form is a plain `Option<i64>`.
fn de_opt_i64_zero_none<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Timestamp;
    impl serde::de::Visitor<'_> for Timestamp {
        type Value = Option<i64>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an optional ms epoch timestamp")
        }

        fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
            Ok((value != 0).then_some(value))
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
            i64::try_from(value)
                .map(|v| (v != 0).then_some(v))
                .map_err(|_| E::custom("timestamp out of i64 range"))
        }
    }

    struct OptTimestamp;
    impl<'de> serde::de::Visitor<'de> for OptTimestamp {
        type Value = Option<i64>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an optional ms epoch timestamp")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            if deserializer.is_human_readable() {
                deserializer.deserialize_any(Timestamp)
            } else {
                deserializer.deserialize_i64(Timestamp)
            }
        }
    }
    deserializer.deserialize_option(OptTimestamp)
}

/// Who this daemon is acting as, cached from the token.
///
/// Not a credential: the token itself is in `auth.json` and is authoritative.
/// The id is here because a few queries need the authenticated user's id, and
/// reading it out of the token would be a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub login: String,
    pub user_id: u64,
    /// The avatar cache content id, resolved at enrollment; `None` until
    /// the account's picture has been fetched (or after an upgrade whose
    /// older files never recorded one).
    #[serde(
        default,
        deserialize_with = "de_opt_u128_id",
        serialize_with = "ser_opt_u128_id"
    )]
    pub avatar: Option<u128>,
}

/// Where a TV device-flow login currently stands. This is state, not a
/// request/response pair: a UI reconnecting mid-flow resumes showing the
/// code from the snapshot alone.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LoginPhase {
    /// No login in progress.
    #[default]
    Idle,
    /// Waiting for the user to approve the code in their browser.
    Pending {
        /// The code the user types at the verification page, verbatim.
        user_code: String,
        /// Where the user approves the code.
        verification_uri: String,
        /// When the code stops being usable, ms since the unix epoch.
        expires_at_ms: i64,
    },
    /// Approved; the daemon is exchanging and storing the credential.
    Authorizing,
    /// The attempt failed; the string is the user-readable reason.
    Failed(String),
}

/// The daemon's login state as the UI renders it.
///
/// Who is signed in (the same identity the config caches, mirrored here
/// so the row follows the credential rather than the file), where an
/// enrollment stands, and whether the stored credential stopped working
/// and wants a fresh login.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AuthView {
    pub account: Option<Account>,
    pub phase: LoginPhase,
    /// The TV credential was rejected (revoked, rotated elsewhere, or
    /// expired): signed out until the user logs in again. Fires once per
    /// transition into this state, never per retry.
    pub login_again: bool,
    /// The current TV token was granted `chat:edit`, so chat sending can
    /// work. Existing tokens enrolled before the scope was requested answer
    /// false; the dock then asks for a fresh sign-in instead of offering a
    /// composer that can never send.
    pub chat_edit: bool,
}

/// One watch-streak attempt's persisted progress.
///
/// Heartbeats sent toward counting this channel's streak on one
/// broadcast, the round/rest state machine over them (rounds of 15
/// events, 30 min rests, at most 3 rounds), and the last streak stamp
/// Twitch confirmed, against which a newer stamp restarts the attempt
/// instead of settling it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StreakAttempt {
    pub channel_id: u64,
    /// The broadcast this attempt belongs to; a different live broadcast
    /// restarts it. `None` before the first heartbeat names one.
    pub broadcast_id: Option<u64>,
    /// Minute-watched events sent in the current round.
    pub events_in_round: u32,
    /// Rounds already completed on this broadcast (0-based count).
    pub round: u32,
    /// Ms epoch until which this channel rests; `None` = not resting.
    #[serde(default, deserialize_with = "de_opt_i64_zero_none")]
    pub rest_until_ms: Option<i64>,
    /// Ms epoch of the last heartbeat sent for this attempt.
    #[serde(default, deserialize_with = "de_opt_i64_zero_none")]
    pub last_event_ms: Option<i64>,
    /// The last streak value Twitch confirmed for this channel.
    pub last_value: u32,
    /// Its `achievedAt`, ms epoch; `None` = never confirmed.
    #[serde(default, deserialize_with = "de_opt_i64_zero_none")]
    pub last_achieved_ms: Option<i64>,
}

/// Persisted watchpoints state.
///
/// Streak attempts in flight and bonus claim ids already redeemed (a
/// claim is one-shot; the id set is what stops a catch-up read from
/// claiming the same chest twice).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WatchpointsState {
    pub attempts: Vec<StreakAttempt>,
    pub claimed: Vec<String>,
}

/// How the admin surface may be reached beyond the local pipe/socket.
///
/// `listen` is empty by default: a local install has no network surface at all.
/// A non-empty vector is the whole gate — a remote client gets the full intent
/// set, because the operator of a remote daemon is the same person as this one.
/// There is deliberately no per-intent capability list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Network {
    /// `host:port` addresses to bind the Riffle listener on.
    pub listen: Vec<String>,
}

/// The persisted daemon configuration.
///
/// Only what makes the daemon act belongs here. What the client shows and says
/// — the notification switches, the word filter, the channel order — is in the
/// client's own settings file, so two clients on one daemon can differ.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    pub version: u64,
    pub channels: Vec<Channel>,
    /// Where complete broadcasts are recorded, one directory per broadcast.
    /// `None` (or empty) disables recording; the daemon otherwise reports that
    /// recording needs a directory.
    pub record_dir: Option<String>,
    /// Record both orientations of a dual-format broadcast. A single-format
    /// broadcast is always recorded, whichever orientation it carries, so this
    /// only ever adds a second recording. It is a global preference, not a
    /// per-channel one: it never changes *what* is recorded as the primary.
    pub record_dual_format: bool,
    /// Resolve third-party (7TV/BTTV/FFZ) emote codes into images in chat.
    /// The daemon resolves segments for every client, so this is daemon
    /// config rather than a client preference. Off still renders Twitch
    /// emote ranges; it only drops the third-party segments.
    pub chat_third_party_emotes: bool,
    /// Who this daemon is acting as, cached from the token.
    pub account: Option<Account>,
    /// How the admin surface may be reached beyond the local pipe/socket.
    pub network: Network,
    /// One stable device id per install, sent as `X-Device-Id` on authed
    /// points/playback requests. Generated on first load when absent.
    #[serde(
        default,
        deserialize_with = "de_opt_u128_id",
        serialize_with = "ser_opt_u128_id"
    )]
    pub device_id: Option<u128>,
    /// Watch-streak attempts and redeemed claim ids (see
    /// [`WatchpointsState`]).
    pub watchpoints: WatchpointsState,
    /// Send minute-watched heartbeats, work streak attempts, and claim
    /// bonus chests on the user's behalf. Off still reads the streak list
    /// and points balance for display, but sends no earning or claim
    /// mutations to Twitch.
    pub watchpoints_active: bool,
}

impl Config {
    /// Current on-disk schema.
    pub const VERSION: u64 = 9;
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: Self::VERSION,
            channels: Vec::new(),
            record_dir: None,
            record_dual_format: false,
            chat_third_party_emotes: true,
            account: None,
            network: Network::default(),
            device_id: None,
            watchpoints: WatchpointsState::default(),
            watchpoints_active: true,
        }
    }
}

/// Hermes connection health as the UI header renders it. Three static states,
/// so the UI picks a string off the enum without an allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConnHealth {
    Connected,
    #[default]
    Connecting,
    NoChannels,
}

/// Live statistics for one Riffle connection.
///
/// Datamosh makes dropped video normal, so the counts have to be visible: without
/// them "the picture is smearing because the link is lossy" is indistinguishable
/// from "it is smearing because something is broken".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnStats {
    pub rtt_us: u32,
    pub cwnd_bytes: u32,
    pub lost: u32,
    pub dropped_video: u32,
    pub dropped_audio: u32,
    /// Milliseconds since the last dropped object, saturating;
    /// `None` when nothing has been dropped yet.
    pub last_drop_age_ms: Option<u32>,
}

impl ConnStats {
    /// Whether the picture is still recovering: something was dropped recently
    /// enough that the reference chain has probably not healed at an IDR yet.
    #[must_use]
    pub const fn recovering(self) -> bool {
        self.dropped_video > 0 && matches!(self.last_drop_age_ms, Some(age) if age < 4_000)
    }
}

/// The color a channel's switches and chevron take.
///
/// Two producers, one value: Twitch's `chatColor` is `#RRGGBB`, and a channel
/// that never picked one gets a generated color. The generated one is authored
/// in OKLCH because the palette is — its chromas reach outside sRGB, so packing
/// it down to RGB would change the color the design asks for. Either way the
/// UI only needs the CSS text, which `Display` is; a string on the wire would
/// put an unvalidated value straight into a style property, and cost more than
/// this does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChatColor {
    /// Twitch's `chatColor`, packed as `0xRRGGBB`.
    Twitch(u32),
    /// The generated fallback, in thousandths so the type stays `Eq`.
    Generated {
        lightness_milli: u16,
        chroma_milli: u16,
        hue: u16,
    },
}

impl std::fmt::Display for ChatColor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Twitch(rgb) => write!(formatter, "#{:06x}", rgb & 0x00ff_ffff),
            Self::Generated {
                lightness_milli,
                chroma_milli,
                hue,
            } => write!(
                formatter,
                "oklch(0.{lightness_milli:03} 0.{chroma_milli:03} {hue})"
            ),
        }
    }
}

/// One channel row, as the UI renders it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelView {
    pub id: u64,
    pub login: String,
    pub display_name: String,
    /// Twitch's chat color for the channel's switches, with a generated
    /// fallback when Twitch reports none.
    pub chat_color: ChatColor,
    /// The avatar's content id: the 128-bit xxh3 hash of the image bytes,
    /// never a path. `None` until the daemon has the picture.
    ///
    /// A path would only work for a client on the daemon's own machine: the
    /// client fetches the bytes with [`Request::GetAvatar`] and caches them in
    /// its own directory, which is also what makes two channels with the same
    /// picture share one file.
    pub avatar: Option<u128>,
    pub live: bool,
    pub title: Option<String>,
    pub game: Option<String>,
    /// Twitch's game id; `None` when no game was ever resolved.
    pub game_id: Option<u64>,
    pub viewers: Option<u32>,
    pub collaboration_viewers: Option<u32>,
    /// The broadcast's real start, from `stream.createdAt`: milliseconds since
    /// the unix epoch, `None` while offline. An uptime or a duration reads
    /// this, never [`Self::last_live_ms`].
    pub stream_start_ms: Option<i64>,
    /// When this channel was last seen live — an *ordering key*, not a start.
    ///
    /// Twitch's `lastBroadcast.startedAt`, and the name is a misnomer: while
    /// live it is roughly the broadcast's start, reported a few seconds after
    /// the real one; while offline it is when that broadcast *ended*. The
    /// accurate start is [`Self::stream_start_ms`] (`stream.createdAt`), so
    /// anything user-visible — an uptime, a duration — reads that one.
    ///
    /// `stream-down` writes the local end time first, so the row never shows
    /// the start of a stream that just stopped, and the next baseline poll
    /// replaces it with Twitch's end time a few seconds off.
    pub last_live_ms: Option<i64>,
    /// Twitch's `BROADCAST-ID` for the active stream; `None` while offline.
    pub stream_id: Option<NonZeroU64>,
    /// The last failure this channel itself hit (a GQL refresh, not the
    /// connection): the row draws a warning when it is set. Pipeline and disk
    /// failures are carried by their own entities and merged in the UI.
    pub error: Option<String>,
    pub record: bool,
    /// Watchpoints standing for this channel, when the daemon has any:
    /// its streak count, whether the streak needs progress today,
    /// whether this channel currently holds a credited slot, and
    /// whether a bonus chest is waiting to be claimed on it.
    pub points: Option<PointsChannelView>,
}

/// Per-channel points/streak standing, as far as the daemon knows it.
/// Only present when something worth showing exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PointsChannelView {
    /// Confirmed streak count from Twitch's streak list.
    pub streak_value: Option<u32>,
    /// The streak list says this channel needs progress today.
    pub due: bool,
    /// This channel currently holds one of the two credited slots.
    pub credited: bool,
    /// A bonus chest is available to claim on this channel.
    pub claim_available: bool,
}

/// Lifecycle of a pipeline's scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PipelineState {
    Starting,
    Live,
    Offline,
    Stopped,
    Failed,
}

/// One running (or last-known) pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineView {
    pub key: StreamKey,
    pub title: String,
    pub variant: Option<String>,
    pub state: PipelineState,
    /// Desired by configuration: never evicted for capacity.
    pub pinned: bool,
    pub recording: bool,
    pub sessions: u32,
    pub position_ms: Option<u64>,
    pub live_edge_ms: Option<u64>,
    pub segment_tail: u64,
    pub prefetch_tail: u64,
    pub window: u32,
    pub polls: u64,
    pub poll_failures: u64,
    pub last_error: Option<String>,
    /// The recorder behind this pipeline, when one is attached.
    pub disk: Option<DiskView>,
}

/// Terminal outcome of one segment fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FetchOutcome {
    Complete,
    Failed,
}

/// One segment fetch, scalar-only: the ring must never pin an arena slot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SegmentRecord {
    pub sequence: u64,
    pub timestamp_ms: u64,
    pub duration_ms: u64,
    pub pdt_ms: u64,
    pub bytes: u64,
    pub elapsed_ms: u64,
    pub retries: u32,
    pub outcome: FetchOutcome,
}

/// Arena occupancy summary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArenaSummary {
    pub live_slots: u32,
    pub arenas: u32,
    pub high_water: u32,
    pub alloc_failures: u64,
    pub spool_cap_failures: u64,
    pub backoffs: u64,
}

/// Downloader queue summary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloaderSummary {
    pub queued: u32,
    pub capacity: u32,
    pub in_flight: u32,
    pub retries: u64,
}

/// Live counters from the recorder behind one pipeline.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskView {
    pub active: bool,
    pub runs: u32,
    pub segments: u64,
    pub bytes: u64,
    pub position_ms: u64,
    pub last_error: Option<String>,
}

/// Why a stream event was published.
///
/// These are edges, not state: `Update::ChannelUpsert` carries an entity and is
/// coalesced per channel, so it can drop the transition a notification is made
/// of. A client applies its own switches and word filter to these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamEventKind {
    Live,
    Offline,
    Title,
    Game,
}

/// One transition of one channel, with the row as it stood at that moment.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamEvent {
    pub kind: StreamEventKind,
    /// Milliseconds since the unix epoch.
    pub at_ms: i64,
    /// What the value was before a `Title` or `Game` event: the old title, or
    /// the old game name. Empty when there was none.
    pub previous: Option<String>,
    /// The channel as it stood when the event was raised.
    pub view: Box<ChannelView>,
}

/// Severity of one event in the daemon's log ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogLevel {
    Info,
    Error,
}

/// One line of the daemon's event log.
///
/// The stream identity is carried beside the message rather than folded into
/// it, so the Logs tab can show and filter it: a stream event without the
/// broadcast id and Twitch's `createdAt` is a line nobody can correlate with
/// the recording on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    /// Monotonic within one daemon process; the UI drops anything it has seen.
    pub seq: u64,
    /// Milliseconds since the unix epoch.
    pub at_ms: i64,
    pub level: LogLevel,
    /// Subsystem that produced the line (`hermes`, `recording`, `notify`, ...).
    pub target: String,
    pub message: String,
    pub login: Option<String>,
    pub stream_id: Option<NonZeroU64>,
}

/// An update offer rendered by the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateView {
    pub version: String,
    /// Release page, for builds with no installer.
    pub page_url: String,
    /// True when `ApplyUpdate` downloads and runs the installer.
    pub installer: bool,
}

/// One badge on a chat sender, as `{set}-{version}` from the IRC `badges`
/// tag (for example `subscriber/12`, `moderator/1`). Rendered as a text chip
/// in v1; badge images are polish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatBadge {
    pub set: String,
    pub version: String,
}

/// A chat sender as the UI renders them: identity, chosen color, badges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatUserView {
    pub id: u64,
    pub login: String,
    pub display_name: String,
    /// Twitch's `color` tag, packed as `0xRRGGBB`; `None` when the sender
    /// never picked one (the UI falls back to a dim grey).
    pub color: Option<ChatColor>,
    pub badges: Vec<ChatBadge>,
}

impl ChatUserView {
    /// Whether this sender carries the badge with `set`.
    #[must_use]
    pub fn has_badge(&self, set: &str) -> bool {
        self.badges.iter().any(|badge| badge.set == set)
    }

    /// Whether this sender is a channel moderator (the `moderator` badge).
    #[must_use]
    pub fn is_mod(&self) -> bool {
        self.has_badge("moderator")
    }

    /// Whether this sender is a VIP (the `vip` badge).
    #[must_use]
    pub fn is_vip(&self) -> bool {
        self.has_badge("vip")
    }

    /// Whether this sender is a subscriber (the `subscriber` badge).
    #[must_use]
    pub fn is_subscriber(&self) -> bool {
        self.has_badge("subscriber")
    }
}

/// What kind of row a chat message is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChatKind {
    /// An ordinary `PRIVMSG`.
    Normal,
    /// An `/me` action (`PRIVMSG` with the `ACTION` wrapper).
    Action,
    /// An announcement `USERNOTICE`.
    Announcement,
    /// Another `USERNOTICE`, named by its `msg-id` (`sub`, `raid`, ...).
    Notice(String),
}

/// FFZ modifier-effect flags (`modifier_flags` in the FFZ API).
///
/// Carried in [`ChatSegment::Emote`]'s `effects` after the daemon applies
/// them to the target emote. `HIDDEN` is consumed by the daemon (the
/// modifier's own icon is not emitted); the rest describe how the UI
/// presents the target.
pub const FFZ_EFFECT_HIDDEN: u32 = 1;
pub const FFZ_EFFECT_FLIP_X: u32 = 2;
pub const FFZ_EFFECT_FLIP_Y: u32 = 4;
pub const FFZ_EFFECT_GROW_X: u32 = 8;
pub const FFZ_EFFECT_SLIDE: u32 = 16;
pub const FFZ_EFFECT_APPEAR: u32 = 32;
pub const FFZ_EFFECT_LEAVE: u32 = 64;
pub const FFZ_EFFECT_ROTATE: u32 = 128;
pub const FFZ_EFFECT_GREYSCALE: u32 = 512;
pub const FFZ_EFFECT_SEPIA: u32 = 1024;
pub const FFZ_EFFECT_RAINBOW: u32 = 2048;
pub const FFZ_EFFECT_HYPER_RED: u32 = 4096;
pub const FFZ_EFFECT_SHAKE: u32 = 8192;
pub const FFZ_EFFECT_CURSED: u32 = 16384;
pub const FFZ_EFFECT_JAM: u32 = 32768;
pub const FFZ_EFFECT_BOUNCE: u32 = 65536;

/// One inline piece of a chat message, in display order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(
    variant_size_differences,
    reason = "segments are the message body; a boxed text run would allocate per run"
)]
pub enum ChatSegment {
    /// Plain text (also the fallback while an emote image is in flight).
    Text(String),
    /// An emote image: the content id the UI fetches like an avatar.
    Emote {
        image: u128,
        /// The code as typed (`Kappa`, a 7TV name), for fallback text and tips.
        code: String,
        /// The emote animates; v1 renders its first frame.
        animated: bool,
        /// A zero-width modifier stacked onto the previous emote.
        zero_width: bool,
        /// FFZ emote-effect bitmask (see `FFZ_EFFECT_*`), already applied to
        /// the target emote; zero for ordinary emotes.
        effects: u32,
    },
    /// An `@name` mention in the text.
    Mention { login: String, display_name: String },
    /// A link, by its host (the text itself stays in the raw message).
    Link { host: String },
}

/// The message a reply answers, resolved by the daemon (ring copy when the
/// parent is still there, the IRC tag snapshot otherwise).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyRef {
    /// The **direct parent's** room-local id: replying names this message,
    /// never the thread root.
    pub parent_id: String,
    /// The thread root's id, when Twitch named one.
    pub thread_root_id: Option<String>,
    pub sender_login: String,
    pub sender_display_name: String,
    pub body: String,
}

/// Where a shared-chat message came from: the other room it was sent in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedSource {
    pub channel_login: String,
}

/// One chat message as the UI renders it. `text` is the raw body (search and
/// copy read it); `segments` is the display form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessageView {
    pub channel: u64,
    /// The room-local message id, or `local:<nonce>` for a message this
    /// daemon sent over IRC (Twitch never echoes our own `PRIVMSG`).
    pub id: String,
    pub sender: ChatUserView,
    /// Milliseconds since the unix epoch (`tmi-sent-ts`).
    pub sent_at_ms: i64,
    pub kind: ChatKind,
    /// The raw text as received, wrapper stripped for actions.
    pub text: String,
    pub segments: Vec<ChatSegment>,
    pub reply: Option<ReplyRef>,
    pub bits: Option<u32>,
    pub first_msg: bool,
    /// Deleted by a moderator (`CLEARMSG`/`CLEARCHAT`): rendered as a dimmed
    /// placeholder, never silently vanished.
    pub deleted: bool,
    /// Sent by this daemon on the signed-in account's behalf.
    pub own: bool,
    pub source: Option<SharedSource>,
}

/// The channel's pinned message, from the Hermes pin topic (seeded by the
/// `GetPinnedChat` GQL snapshot on join).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinnedChatView {
    /// The pin's own id (distinct from the pinned message's id).
    pub pin_id: String,
    pub message: ChatMessageView,
    pub pinned_by_login: String,
    pub pinned_by_display_name: String,
    pub starts_at_ms: i64,
    /// When the pin expires; `None` for an until-stream-end pin.
    pub ends_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

/// A prediction's lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PredictionStatus {
    Active,
    Locked,
    ResolvePending,
    Resolved,
    CancelPending,
    Canceled,
}

/// An outcome's color (`BLUE`/`PINK`/other on the wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutcomeColor {
    Blue,
    Pink,
    Other,
}

/// One of an outcome's leading bettors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopPredictor {
    pub display_name: String,
    pub points: u64,
    /// Points won, once the prediction resolved.
    pub points_won: Option<u64>,
}

/// The signed-in account's own bet on a prediction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct YourBet {
    pub outcome_id: String,
    pub points: u64,
    /// Points won; `None` while pending (lost bets report `Some(0)`).
    pub points_won: Option<u64>,
    /// The result type once settled (`WIN`, `LOSE`, `REFUND`, ...).
    pub result: Option<String>,
}

/// One prediction outcome with its totals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PredictionOutcomeView {
    pub id: String,
    pub title: String,
    pub color: OutcomeColor,
    pub points: u64,
    pub users: u64,
    pub top_predictors: Vec<TopPredictor>,
}

/// The channel's live (or last) prediction, whole-object upserted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PredictionView {
    pub id: String,
    pub title: String,
    pub status: PredictionStatus,
    pub outcomes: Vec<PredictionOutcomeView>,
    pub winning_outcome_id: Option<String>,
    pub started_at_ms: i64,
    pub locks_at_ms: Option<i64>,
    pub ended_at_ms: Option<i64>,
    pub window_seconds: u32,
    pub your_bet: Option<YourBet>,
}

/// One poll choice with its vote tallies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PollChoiceView {
    pub id: String,
    pub title: String,
    pub votes_total: u64,
    pub votes_bits: u64,
    pub votes_channel_points: u64,
    pub voters: u64,
}

/// The channel's live (or last) poll, display-only in v1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PollView {
    pub id: String,
    pub title: String,
    /// Twitch's status string (`ACTIVE`, `TERMINATED`, ...), kept verbatim:
    /// the poll vocabulary is not yet fully enumerated by probes.
    pub status: String,
    pub choices: Vec<PollChoiceView>,
    pub total_votes: u64,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub duration_seconds: u32,
    pub multi_choice: bool,
}

/// A room's `ROOMSTATE` modes, as the composer hints read them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RoomModes {
    pub slow_seconds: Option<u32>,
    pub emote_only: bool,
    pub followers_only: Option<u32>,
    pub subs_only: bool,
    pub r9k: bool,
}

/// One joined (or joining, or unavailable) chat room.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChatRoomStatus {
    Joining,
    Joined,
    /// The room could not be joined; the string is the reason.
    Failed(String),
    /// Chat is signed out, so no room is joined.
    SignedOut,
}

/// One chat room as a snapshot carries it: status, modes, the pin/prediction/
/// poll cards, and the recent ring (last 100) for a reconnecting UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatRoomView {
    pub channel: u64,
    pub status: ChatRoomStatus,
    pub room_state: RoomModes,
    /// The signed-in account is a moderator here (`USERSTATE`): gates the
    /// pin menu.
    pub own_mod: bool,
    /// The signed-in account is a VIP here (`USERSTATE`).
    pub own_vip: bool,
    pub pinned: Option<PinnedChatView>,
    pub prediction: Option<PredictionView>,
    pub poll: Option<PollView>,
    pub recent: Vec<ChatMessageView>,
}

/// Everything the UI needs for one frame. Built on demand from app state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub config: Config,
    pub conn: ConnHealth,
    /// Counters for this Riffle connection itself, not for Twitch.
    pub conn_stats: ConnStats,
    pub channels: Vec<ChannelView>,
    pub pending: Vec<String>,
    pub pipelines: Vec<PipelineView>,
    /// The lanes attached on *this* connection. Lanes are per connection, so
    /// this is never the daemon's whole set.
    pub lanes: Vec<LaneView>,
    pub arena: ArenaSummary,
    pub downloader: DownloaderSummary,
    pub logs: Vec<LogEntry>,
    pub error: Option<String>,
    pub update: Option<UpdateView>,
    /// The login state. Defaulted so a snapshot from an older daemon (no
    /// auth surface yet) still parses as signed out.
    #[serde(default)]
    pub auth: AuthView,
    /// The account's channel-points balance, when the daemon has read
    /// one (a context read, a claim, or a points push). `None` while
    /// signed out or before the first read lands.
    #[serde(default)]
    pub points_balance: Option<u64>,
    /// The chat rooms the daemon has joined (or is joining), with each
    /// one's recent ring, so a reconnected UI resyncs without replays.
    #[serde(default)]
    pub chat_rooms: Vec<ChatRoomView>,
}

/// One entity-level change after a snapshot. Values are complete entities,
/// so applying an update twice is harmless and coalescing by entity is safe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(
    variant_size_differences,
    clippy::large_enum_variant,
    reason = "entity payloads are the wire format; boxing the pin/prediction cards would leak Box<Option<..>> into every consumer"
)]
pub enum Update {
    Config(Config),
    Conn(ConnHealth),
    ChannelUpsert(Box<ChannelView>),
    ChannelRemove(u64),
    Pending(Vec<String>),
    PipelineUpsert(PipelineView),
    PipelineRemove(StreamKey),
    Segment {
        key: StreamKey,
        record: SegmentRecord,
    },
    /// One lane, for the connection that owns it. Written straight to that
    /// connection's outbound queue, never published on the bus: the bus
    /// broadcasts the same bytes to every client, and a lane is per connection.
    Lane(LaneView),
    /// The lane was closed. Sent only to the connection that owned it.
    LaneRemove(StreamKey),
    /// The codec configuration of one lane, sent once per (re)configuration
    /// before any access unit under it is offered: a live open sends it with
    /// the first segment, a discontinuity or a new init segment re-sends it
    /// (possibly unchanged, which is itself the signal to flush and reopen).
    /// Per connection, like `Lane`: the producer encodes it straight into the
    /// owning connection's outbound queue, ahead of that segment's objects
    /// on the pipe. On QUIC the control stream and the datagrams can still
    /// overtake each other, so the client buffers a lane's access units
    /// until its config has arrived. `lane` is the number the objects'
    /// headers carry, which is also the binding from `lane` to `key` — no
    /// other message names it.
    StreamConfig {
        key: StreamKey,
        lane: u16,
        config: StreamConfig,
    },
    Arena(ArenaSummary),
    Downloader(DownloaderSummary),
    /// Append-only: never coalesced, because the transition is the value.
    StreamEvent(Box<StreamEvent>),
    Log(LogEntry),
    Error(Option<String>),
    Update(Option<UpdateView>),
    /// The login state moved: enrollment started/progressed/finished, or
    /// the credential stopped working.
    Auth(AuthView),
    /// The account points balance moved.
    PointsBalance(Option<u64>),
    /// One chat message in one room, upserted by `(channel, id)`: an enrich
    /// republish or a deletion replaces the row in place.
    ChatMessage(Box<ChatMessageView>),
    /// A room's pinned message moved (`None` = unpinned).
    ChatPin {
        channel: u64,
        pinned: Option<PinnedChatView>,
    },
    /// A room's prediction moved (`None` = no prediction).
    ChatPrediction {
        channel: u64,
        prediction: Option<PredictionView>,
    },
    /// A room's poll moved (`None` = no poll).
    ChatPoll {
        channel: u64,
        poll: Option<PollView>,
    },
    /// A room's join status or `ROOMSTATE` modes moved.
    ChatRoomState {
        channel: u64,
        status: ChatRoomStatus,
        room_state: RoomModes,
        own_mod: bool,
        own_vip: bool,
    },
    /// A refused chat send (`NOTICE` `msg-id`): the composer's status line.
    /// Append-only, like a log line.
    ChatNotice {
        channel: u64,
        message: String,
    },
}

/// Detail for one pipeline, including its recent segment ring.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamDetail {
    pub pipeline: PipelineView,
    pub segments: Vec<SegmentRecord>,
}

/// A UI request. Intents return an ack; the resulting state arrives as an
/// `Update`. Queries return their result in the `Response`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Request {
    /// Follow a login. The client's per-channel switches live in its own
    /// settings, so an undone removal restores them without the daemon knowing.
    AddLogin {
        login: String,
    },
    RemoveChannel(u64),
    /// Point new recordings at this directory; `None` disables recording.
    /// Recordings already running keep writing where they started.
    SetRecordDir(Option<String>),
    /// Record both orientations of dual-format broadcasts.
    SetRecordDualFormat(bool),
    /// Turn the per-channel recording monitor on or off.
    SetRecord {
        channel: u64,
        record: bool,
    },
    ClearError,
    /// Start a TV device-flow login. Progress arrives as `Update::Auth`;
    /// starting one while another runs is a no-op in the daemon.
    LoginStart,
    /// Abandon a login in progress. Stored credentials are untouched.
    LoginCancel,
    /// Sign out: clears the stored credential(s) and the cached account.
    Logout,
    /// Claim the bonus chest waiting on this channel, if any. The daemon
    /// resolves the claim id (context catch-up when none is known) and
    /// reports the outcome as log lines and a balance update.
    ClaimPoints {
        channel: u64,
    },
    ApplyUpdate,
    /// Stop serving; `force` also disconnects the viewers. The recording
    /// monitor (if any) stays desired.
    PipelineStop {
        key: StreamKey,
        force: bool,
    },
    PipelineRestart(StreamKey),
    /// Drop every viewer without touching the pipeline.
    DisconnectViewers(StreamKey),
    /// Record this stream only; nothing is persisted and it ends at
    /// `stream-down`.
    RecordOnce {
        login: String,
        quality: Option<QualityRef>,
    },
    /// Attach a lane on this connection and set its initial position, rate and
    /// buffer. Re-opening a key already attached here is idempotent: it only
    /// updates the lane.
    StreamOpen {
        key: StreamKey,
        playback: StreamPlayback,
    },
    /// The periodic correction: sent on change and as a 5 s heartbeat.
    StreamUpdate {
        key: StreamKey,
        playback: StreamPlayback,
    },
    /// Close a lane and release its claim on the pipeline.
    StreamClose {
        key: StreamKey,
    },
    /// Ask for a position. The daemon aligns to the GOP's keyframe, so the
    /// answer is [`Response::StreamStarted`], not this position verbatim.
    StreamSeek {
        key: StreamKey,
        target: PlaybackPosition,
    },
    GetSnapshot,
    GetStreamDetail(StreamKey),
    ListSegments {
        key: StreamKey,
        limit: u32,
    },
    GetArena,
    GetDownloader,
    GetDisk(StreamKey),
    /// Fetch one avatar's bytes by content id (see
    /// [`ChannelView::avatar`]).
    ///
    /// There is no size hint: the daemon has no image encoder, so it serves the
    /// picture exactly as Twitch did and the client scales it where it draws.
    GetAvatar {
        id: u128,
    },
    /// Set this connection's desired chat rooms (its wall members). The
    /// daemon unions every connection's set and joins the union; idempotent
    /// and self-healing on reconnect.
    ChatSetRooms(Vec<u64>),
    /// Send one chat message. `reply_to` is the direct parent's room-local
    /// message id when replying; a reply to a reply still names that reply.
    ChatSend {
        channel: u64,
        text: String,
        reply_to: Option<String>,
    },
    /// Pin one message in a room (moderator/broadcaster, server-enforced).
    ChatPin {
        channel: u64,
        message_id: String,
        duration_secs: Option<u32>,
    },
    /// Re-time the room's current pin.
    ChatPinSetDuration {
        channel: u64,
        duration_secs: Option<u32>,
    },
    /// Unpin the room's current pinned message.
    ChatUnpin {
        channel: u64,
    },
    /// Place a channel-points bet on a prediction outcome.
    PredictionPlaceBet {
        channel: u64,
        prediction_id: String,
        outcome_id: String,
        points: u64,
    },
    /// Resolve third-party emotes in chat (see
    /// [`Config::chat_third_party_emotes`]).
    SetThirdPartyEmotes(bool),
    /// Send watch heartbeats and claim bonus chests (see
    /// [`Config::watchpoints_active`]).
    SetWatchpointsActive(bool),
    /// Fetch one emote's bytes by content id (see
    /// [`ChatSegment::Emote`]); at most [`MAX_EMOTE_IMAGE`].
    GetEmoteImage {
        id: u128,
    },
}

/// A successful query result. Intents answer `Ack`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Response {
    Ack,
    Snapshot(Box<Snapshot>),
    StreamDetail(Box<StreamDetail>),
    Segments(Vec<SegmentRecord>),
    /// The position the daemon will start serving a [`Request::StreamSeek`]
    /// from; the client discards decoded frames before its own target.
    StreamStarted(StreamStarted),
    Arena(ArenaSummary),
    Downloader(DownloaderSummary),
    Disk(DiskView),
    /// The image bytes for a [`Request::GetAvatar`], at most [`MAX_AVATAR`].
    Avatar(Vec<u8>),
    /// The image bytes for a [`Request::GetEmoteImage`], at most
    /// [`MAX_EMOTE_IMAGE`].
    EmoteImage(Vec<u8>),
}

/// Typed failure. The UI renders the message; the daemon never sends a raw
/// panic or a decode error through the frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RpcError {
    /// The request could not be applied (bad login, unknown channel, ...).
    BadRequest(String),
    /// No such channel/pipeline.
    NotFound,
    /// The backend does not implement this query yet.
    Unsupported,
    /// This connection cannot carry media: a QUIC peer that did not advertise
    /// DATAGRAM. (The local pipe carries media on the control connection, so it
    /// is never this.)
    NoMediaCarrier(String),
    /// A new pipeline would exceed `--max-streams`.
    Capacity,
    /// The backend hit an expected failure (config save, update download, ...).
    Failed(String),
    /// The connection ended before the request completed.
    Disconnected,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(message) | Self::Failed(message) => write!(formatter, "{message}"),
            Self::NotFound => formatter.write_str("not found"),
            Self::Unsupported => formatter.write_str("unsupported"),
            Self::NoMediaCarrier(message) => formatter.write_str(message),
            Self::Capacity => formatter.write_str("stream capacity reached"),
            Self::Disconnected => formatter.write_str("backend disconnected"),
        }
    }
}

impl std::error::Error for RpcError {}

/// The first exchange on a connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(
    variant_size_differences,
    reason = "the Request payload dwarfs PairConfirm now that its code is a Sas; boxing it is a separate change"
)]
pub enum ClientMessage {
    Hello {
        magic: u32,
        protocol: u16,
        app_version: String,
    },
    /// The answer to a pairing challenge, sent instead of `Hello` on a
    /// connection the daemon admitted only because a pairing window was open.
    ///
    /// `sas` is the short authentication string this client derived from the
    /// handshake (see `riffle::quic::Session::sas`). The daemon compares it
    /// with its own; a match proves both sides saw the same TLS transcript, so
    /// an active man in the middle cannot get past it. On a match the
    /// connection becomes a normal one and `Welcome` and the snapshot follow;
    /// a mismatch closes it. Any other message on a provisional connection is a
    /// protocol error.
    PairConfirm {
        sas: crate::riffle::quic::Sas,
        /// What the daemon records in `peers.json`. Display only.
        name: String,
    },
    Request {
        id: u64,
        request: Request,
    },
}

/// Everything the backend sends.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(
    variant_size_differences,
    clippy::large_enum_variant,
    reason = "the Update arm carries whole entities by design; boxing it would churn every construction site for one enum"
)]
pub enum ServerMessage {
    Welcome {
        protocol: u16,
        server_version: String,
    },
    /// The hello was refused before any state was sent. The client reports
    /// the reason instead of guessing at a decode error.
    Rejected(String),
    /// The full state, sent once after `Welcome` and on `GetSnapshot`.
    Snapshot(Box<Snapshot>),
    Update(Update),
    Response {
        id: u64,
        result: Result<Response, RpcError>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_to_the_current_version() {
        assert_eq!(Config::default().version, Config::VERSION);
        assert_eq!(Config::VERSION, 9);
    }

    #[test]
    fn an_legacy_hex_avatar_id_reads_as_u128() {
        let legacy: Account = sonic_rs::from_slice(
            br#"{"login":"alice","userId":7,"avatar":"4d66c2cf3c5383c8341af79f30529c3a"}"#,
        )
        .expect("parse legacy account");
        assert_eq!(
            legacy.avatar,
            Some(0x4d66_c2cf_3c53_83c8_341a_f79f_3052_9c3a)
        );
        let numeric: Account =
            sonic_rs::from_slice(br#"{"login":"alice","userId":7,"avatar":12345}"#)
                .expect("parse numeric account");
        assert_eq!(numeric.avatar, Some(12345));
    }

    #[test]
    fn a_u128_avatar_id_round_trips_through_json() {
        let account = Account {
            login: "alice".to_owned(),
            user_id: 7,
            avatar: Some(u128::MAX),
        };
        let json = sonic_rs::to_string_pretty(&account).expect("serialize");
        let back: Account = sonic_rs::from_slice(json.as_bytes()).expect("parse");
        assert_eq!(back, account);
    }

    #[test]
    fn a_u128_avatar_id_round_trips_over_postcard() {
        let account = Account {
            login: "alice".to_owned(),
            user_id: 7,
            avatar: Some(u128::MAX),
        };
        let bytes = postcard::to_allocvec(&account).expect("encode");
        let back: Account = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(back, account);
    }

    #[test]
    fn legacy_zero_streak_timestamps_read_as_none() {
        let attempt: StreakAttempt = sonic_rs::from_slice(
            br#"{"channelId":7,"restUntilMs":0,"lastEventMs":123,"lastAchievedMs":0}"#,
        )
        .expect("parse legacy attempt");
        assert_eq!(attempt.rest_until_ms, None);
        assert_eq!(attempt.last_event_ms, Some(123));
        assert_eq!(attempt.last_achieved_ms, None);

        let bytes = postcard::to_allocvec(&attempt).expect("encode");
        let back: StreakAttempt = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(back, attempt);
    }

    #[test]
    fn a_channel_defaults_to_not_recording() {
        let channel = Channel::default();
        assert!(!channel.record);
        assert_eq!(channel.id, 0);
    }

    #[test]
    fn a_local_install_listens_on_nothing() {
        assert_eq!(Network::default().listen.len(), 0);
    }

    /// Lanes are per connection, so a snapshot that names none is what a client
    /// that has not opened one gets.
    #[test]
    fn a_fresh_snapshot_carries_no_lanes() {
        assert_eq!(Snapshot::default().lanes.len(), 0);
    }

    #[test]
    fn a_stream_seek_answers_with_a_started_position() {
        let started = Response::StreamStarted(StreamStarted {
            start_pts_ms: 4_000,
            start_sequence: 12,
            trimmed: false,
        });
        assert!(matches!(
            started,
            Response::StreamStarted(StreamStarted {
                start_pts_ms: 4_000,
                start_sequence: 12,
                trimmed: false
            })
        ));
    }

    #[test]
    fn connection_stats_default_to_nothing_dropped_and_not_recovering() {
        let stats = ConnStats::default();
        assert_eq!(
            (
                stats.rtt_us,
                stats.cwnd_bytes,
                stats.lost,
                stats.dropped_video,
                stats.dropped_audio,
                stats.last_drop_age_ms
            ),
            (0, 0, 0, 0, 0, None)
        );
        assert!(!stats.recovering());
    }

    #[test]
    fn a_drop_a_hundred_milliseconds_ago_is_recovering() {
        let stats = ConnStats {
            dropped_video: 1,
            last_drop_age_ms: Some(100),
            ..ConnStats::default()
        };
        assert!(stats.recovering());
    }

    #[test]
    fn a_drop_four_seconds_ago_is_healed() {
        let stats = ConnStats {
            dropped_video: 1,
            last_drop_age_ms: Some(4_000),
            ..ConnStats::default()
        };
        assert!(!stats.recovering());
    }

    #[test]
    fn chat_views_round_trip_through_postcard_and_json() {
        let message = ChatMessageView {
            channel: 7,
            id: "m1".to_owned(),
            sender: ChatUserView {
                id: 42,
                login: "alice".to_owned(),
                display_name: "Alice".to_owned(),
                color: Some(ChatColor::Twitch(0xff_0000)),
                badges: vec![ChatBadge {
                    set: "moderator".to_owned(),
                    version: "1".to_owned(),
                }],
            },
            sent_at_ms: 1_797_000_000_000,
            kind: ChatKind::Action,
            text: "hi Kappa".to_owned(),
            segments: vec![
                ChatSegment::Text("hi ".to_owned()),
                ChatSegment::Emote {
                    image: 9,
                    code: "Kappa".to_owned(),
                    animated: true,
                    zero_width: false,
                    effects: 0,
                },
                ChatSegment::Mention {
                    login: "bob".to_owned(),
                    display_name: "Bob".to_owned(),
                },
                ChatSegment::Link {
                    host: "example.com".to_owned(),
                },
            ],
            reply: Some(ReplyRef {
                parent_id: "p1".to_owned(),
                thread_root_id: Some("root".to_owned()),
                sender_login: "bob".to_owned(),
                sender_display_name: "Bob".to_owned(),
                body: "parent".to_owned(),
            }),
            bits: Some(100),
            first_msg: true,
            deleted: false,
            own: false,
            source: Some(SharedSource {
                channel_login: "other".to_owned(),
            }),
        };
        let bytes = postcard::to_allocvec(&message).expect("encode");
        let back: ChatMessageView = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(back, message);
        let json = sonic_rs::to_vec(&message).expect("json encode");
        let from_json: ChatMessageView = sonic_rs::from_slice(&json).expect("json decode");
        assert_eq!(from_json, message);

        let room = ChatRoomView {
            channel: 7,
            status: ChatRoomStatus::Joined,
            room_state: RoomModes {
                slow_seconds: Some(30),
                emote_only: true,
                followers_only: None,
                subs_only: false,
                r9k: false,
            },
            own_mod: true,
            own_vip: false,
            pinned: Some(PinnedChatView {
                pin_id: "pin".to_owned(),
                message: message.clone(),
                pinned_by_login: "mod".to_owned(),
                pinned_by_display_name: "Mod".to_owned(),
                starts_at_ms: 1,
                ends_at_ms: Some(2),
                updated_at_ms: 3,
            }),
            prediction: Some(PredictionView {
                id: "pred".to_owned(),
                title: "P".to_owned(),
                status: PredictionStatus::Locked,
                outcomes: vec![PredictionOutcomeView {
                    id: "o1".to_owned(),
                    title: "yes".to_owned(),
                    color: OutcomeColor::Blue,
                    points: 10,
                    users: 2,
                    top_predictors: vec![TopPredictor {
                        display_name: "a".to_owned(),
                        points: 5,
                        points_won: None,
                    }],
                }],
                winning_outcome_id: None,
                started_at_ms: 1,
                locks_at_ms: Some(2),
                ended_at_ms: None,
                window_seconds: 300,
                your_bet: Some(YourBet {
                    outcome_id: "o1".to_owned(),
                    points: 10,
                    points_won: None,
                    result: Some("REFUND".to_owned()),
                }),
            }),
            poll: Some(PollView {
                id: "poll".to_owned(),
                title: "Q".to_owned(),
                status: "ACTIVE".to_owned(),
                choices: vec![PollChoiceView {
                    id: "c1".to_owned(),
                    title: "A".to_owned(),
                    votes_total: 1,
                    votes_bits: 0,
                    votes_channel_points: 1,
                    voters: 1,
                }],
                total_votes: 1,
                started_at_ms: 1,
                ended_at_ms: None,
                duration_seconds: 60,
                multi_choice: false,
            }),
            recent: vec![message],
        };
        let snapshot = Snapshot {
            chat_rooms: vec![room],
            ..Snapshot::default()
        };
        let bytes = postcard::to_allocvec(&snapshot).expect("snapshot encode");
        let back: Snapshot = postcard::from_bytes(&bytes).expect("snapshot decode");
        assert_eq!(back.chat_rooms, snapshot.chat_rooms);
        let json = sonic_rs::to_vec(&snapshot).expect("snapshot json encode");
        let from_json: Snapshot = sonic_rs::from_slice(&json).expect("snapshot json decode");
        assert_eq!(from_json.chat_rooms, snapshot.chat_rooms);
    }

    #[test]
    fn a_fresh_drop_with_no_video_dropped_is_not_recovering() {
        let stats = ConnStats {
            dropped_audio: 3,
            last_drop_age_ms: Some(10),
            ..ConnStats::default()
        };
        assert!(!stats.recovering());
    }
}
