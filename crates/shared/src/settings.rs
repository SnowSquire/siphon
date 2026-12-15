//! The settings a client keeps for itself.
//!
//! These are per-client, not per-daemon: a display setting belongs to the
//! screen the window is on, and a notification switch belongs to the person
//! looking at it, so two UIs attached to one daemon must be able to differ.
//! That is why they live in their own file instead of the daemon's config,
//! which travels with the broadcast setup rather than with a display.
//!
//! Notification policy lives here too. The daemon publishes transitions
//! (`StreamEvent`); the switches, the word filter and the mute window that
//! decide whether a transition becomes a toast are the client's.

use std::collections::BTreeMap;
use std::path::PathBuf;

use sonic_rs::Deserialize;
use sonic_rs::Serialize;

use crate::riffle::protocol::QualityRef;
use crate::riffle::quic::Pin;
use crate::store;

/// The file under the app id's configuration directory.
pub const FILE: &str = "ui.json";

/// How a chain asks the display for high dynamic range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HdrMode {
    /// Leave the display in SDR. The switch in Preferences writes this when it
    /// is turned off, for a display left in HDR that something cannot capture
    /// from.
    Off,
    /// Use PQ/Rec.2020 when the display already reports HDR for this output.
    /// The default: the interface is then graded to the display instead of being
    /// handed to the compositor's SDR-in-HDR mapping.
    #[default]
    Auto,
    /// Ask for PQ/Rec.2020 regardless; a display that refuses is an error
    /// rather than a silent fallback.
    On,
}

impl HdrMode {
    /// Every mode with the label the settings select shows, in display
    /// order: the one table `label` and `from_label` both read.
    pub const OPTIONS: [(Self, &'static str); 3] =
        [(Self::Off, "Off"), (Self::Auto, "Auto"), (Self::On, "On")];

    /// The label the settings select shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Auto => "Auto",
            Self::On => "On",
        }
    }

    /// The mode a select label names, or `None` for a label this build
    /// never offered (never a silent fallback to a default).
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        Self::OPTIONS
            .iter()
            .find(|(_, text)| *text == label)
            .map(|(mode, _)| *mode)
    }
}

/// The recording/watch quality this client asks for by default.
///
/// A human-facing height, not a Twitch variant id: `Source` asks for no
/// preference (the daemon's default variant), and a height sends the
/// `<height>p` token the daemon's `choose_variant` resolves to the best
/// variant at or below that height. Persisted per client, unlike the
/// daemon's recording directory, which is a path on the daemon machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PreferredQuality {
    /// Best available.
    #[default]
    Source,
    P1440,
    P1080,
    P720,
    P480,
}

impl PreferredQuality {
    /// Every quality with the label the settings select shows, in display
    /// order: the one table `label` and `from_label` both read.
    pub const OPTIONS: [(Self, &'static str); 5] = [
        (Self::Source, "Source"),
        (Self::P1440, "1440p"),
        (Self::P1080, "1080p"),
        (Self::P720, "720p"),
        (Self::P480, "480p"),
    ];

    /// The label the settings select shows.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Source => "Source",
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
        }
    }

    /// The quality a select label names, or `None` for a label this build
    /// never offered (never a silent fallback to a default).
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        Self::OPTIONS
            .iter()
            .find(|(_, text)| *text == label)
            .map(|(quality, _)| *quality)
    }

    /// The height cap in pixels, or `None` for source.
    #[must_use]
    pub const fn height(self) -> Option<u16> {
        match self {
            Self::Source => None,
            Self::P1440 => Some(1440),
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
            Self::P480 => Some(480),
        }
    }

    /// The quality a record-once request asks for: the height cap, or
    /// `None` for source (the daemon's own default).
    #[must_use]
    pub fn quality_ref(self) -> Option<QualityRef> {
        self.height().map(|height| {
            QualityRef::Height(
                std::num::NonZeroU16::new(height).unwrap_or(std::num::NonZeroU16::MIN),
            )
        })
    }
}

/// The part of the settings the renderer reads, by value.
///
/// Kept `Copy` so the window can hand it to the renderer without lending the
/// whole document, which is the reason the old settings type was `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderSettings {
    pub hdr: HdrMode,
    pub tearing: bool,
}

/// Notification policy: the global switches, the word filter and the mute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Notifications {
    /// Play a sound with a toast.
    pub sound: bool,
    /// Notify when a followed channel changes its title or game.
    pub title_changes: bool,
    /// A title containing one of these is not notified.
    pub filtered_words: Vec<String>,
    /// How long after a stream ends its title/game notices stay muted: the
    /// churn around the end of a broadcast is noise, going live again is not.
    pub mute_after_stream_down_secs: u64,
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            sound: true,
            title_changes: true,
            filtered_words: vec!["offline".to_owned()],
            mute_after_stream_down_secs: 600,
        }
    }
}

/// What this client remembers about one followed channel.
///
/// Keyed by Twitch's channel id, so it survives a rename and means the same
/// thing on every connection. Only a deviation from the defaults is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChannelPrefs {
    /// Notify when this channel goes live.
    pub notify_live: bool,
    /// Notify when its title or game changes.
    pub notify_titles: bool,
    /// Keep it above the sort, whatever the sort says.
    pub pinned: bool,
}

impl Default for ChannelPrefs {
    fn default() -> Self {
        Self {
            notify_live: true,
            notify_titles: true,
            pinned: false,
        }
    }
}

/// The id of one [`Connection`]: built in, or derived from a remote
/// endpoint's text so it survives restarts and re-pairs. Serializes to
/// the exact strings older files carry (`local`, `remote-<8 hex>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnectionId {
    Local,
    /// FNV-1a (truncated to 32 bits) over the endpoint text.
    Remote(u32),
}

impl ConnectionId {
    /// A short, stable id for one remote endpoint: FNV-1a over its text,
    /// so the id in `activeConnection` survives a restart and a re-pair.
    #[must_use]
    pub fn remote_for(endpoint: &str) -> Self {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in endpoint.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self::Remote((hash & 0xffff_ffff) as u32)
    }
}

impl std::fmt::Display for ConnectionId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => formatter.write_str("local"),
            Self::Remote(hash) => write!(formatter, "remote-{hash:08x}"),
        }
    }
}

impl Serialize for ConnectionId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ConnectionId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct IdVisitor;
        impl serde::de::Visitor<'_> for IdVisitor {
            type Value = ConnectionId;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a connection id: `local` or `remote-<8 hex>`")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value == "local" {
                    return Ok(ConnectionId::Local);
                }
                let hex = value
                    .strip_prefix("remote-")
                    .ok_or_else(|| E::custom("connection id is neither local nor remote-"))?;
                u32::from_str_radix(hex, 16)
                    .map(ConnectionId::Remote)
                    .map_err(|_| E::custom("connection id hash is not 8 hex characters"))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                self.visit_str(&value)
            }
        }
        deserializer.deserialize_str(IdVisitor)
    }
}

/// One daemon this client can talk to.
///
/// `Local` is this install's pipe or socket. `Remote` is a network daemon;
/// `fingerprint` is the key remembered from enrollment, and the connection is
/// refused when it does not match. `id` is stable across renames and is what
/// `active_connection` names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Connection {
    Local {
        id: ConnectionId,
        label: String,
    },
    Remote {
        id: ConnectionId,
        /// `host:port`.
        endpoint: String,
        /// Pinned server key, as printed by the daemon at enrollment.
        fingerprint: Pin,
        label: String,
    },
}

impl Connection {
    #[must_use]
    pub const fn id(&self) -> &ConnectionId {
        match self {
            Self::Local { id, .. } | Self::Remote { id, .. } => id,
        }
    }

    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Local { label, .. } | Self::Remote { label, .. } => label,
        }
    }

    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }
}

impl Default for Connection {
    fn default() -> Self {
        Self::Local {
            id: ConnectionId::Local,
            label: "this machine".to_owned(),
        }
    }
}

/// This client's chat display preferences: presentational only, so they
/// live here rather than in the daemon's config (which owns what the daemon
/// resolves, like third-party emotes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChatClientPrefs {
    /// Show a timestamp on each chat message.
    pub show_timestamps: bool,
}

impl Default for ChatClientPrefs {
    fn default() -> Self {
        Self {
            show_timestamps: true,
        }
    }
}

/// What a client persists for itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClientSettings {
    pub version: u64,
    /// The display mode the chain asks for.
    pub hdr: HdrMode,
    /// Present without waiting for a vertical blank.
    ///
    /// The newest frame then wins instead of a queue of older ones being shown
    /// in order, and the display is free to vary its refresh rate. On a
    /// fixed-rate display it may tear; the frame the compositor is showing is
    /// the one that is torn, never a stale one.
    pub tearing: bool,
    /// The default quality for ad-hoc recordings and watch lanes.
    pub preferred_quality: PreferredQuality,
    pub notifications: Notifications,
    pub chat: ChatClientPrefs,
    /// Per-channel preferences, keyed by the channel id as text so the JSON
    /// object keys are what a person would write. Sparse: an entry exists only
    /// where this client deviates from [`ChannelPrefs::default`].
    pub channels: BTreeMap<String, ChannelPrefs>,
    pub connections: Vec<Connection>,
    /// The `id` of the connection in use.
    pub active_connection: ConnectionId,
}

impl ClientSettings {
    /// Current on-disk schema.
    pub const VERSION: u64 = 2;

    /// The values the renderer needs, without the rest of the document.
    #[must_use]
    pub const fn render(&self) -> RenderSettings {
        RenderSettings {
            hdr: self.hdr,
            tearing: self.tearing,
        }
    }

    /// This client's preferences for one channel, or the defaults.
    #[must_use]
    pub fn channel(&self, id: u64) -> ChannelPrefs {
        self.channels
            .get(&id.to_string())
            .copied()
            .unwrap_or_default()
    }

    /// Writes one channel's preferences, dropping the entry when it has become
    /// the default again so the file does not accumulate no-op rows.
    pub fn set_channel(&mut self, id: u64, prefs: ChannelPrefs) {
        let key = id.to_string();
        if prefs == ChannelPrefs::default() {
            self.channels.remove(&key);
        } else {
            self.channels.insert(key, prefs);
        }
    }

    #[must_use]
    pub fn pinned(&self, id: u64) -> bool {
        self.channel(id).pinned
    }

    /// Flips one channel's pin and returns the new state.
    pub fn toggle_pin(&mut self, id: u64) -> bool {
        let mut prefs = self.channel(id);
        prefs.pinned = !prefs.pinned;
        self.set_channel(id, prefs);
        prefs.pinned
    }

    /// The connection in use, falling back to the local one when the id in the
    /// file no longer names anything.
    #[must_use]
    pub fn active(&self) -> &Connection {
        self.connections
            .iter()
            .find(|connection| *connection.id() == self.active_connection)
            .or_else(|| self.connections.first())
            .map_or_else(
                // `connections` is never empty in a default document, but a
                // hand-edited file can be: the local daemon is always there.
                || unreachable_local(),
                |connection| connection,
            )
    }

    /// Records a daemon this client has paired with, and makes it the active
    /// connection. Returns its id.
    ///
    /// Keyed by endpoint: pairing the same daemon again — after its key
    /// changed, or to retry — refreshes the fingerprint and the label rather
    /// than adding a second row that names the same machine twice.
    pub fn remember_remote(
        &mut self,
        endpoint: &str,
        fingerprint: &Pin,
        label: &str,
    ) -> ConnectionId {
        let id = ConnectionId::remote_for(endpoint);
        let connection = Connection::Remote {
            id,
            endpoint: endpoint.to_owned(),
            fingerprint: *fingerprint,
            label: label.to_owned(),
        };
        match self.connections.iter_mut().find(|existing| {
            matches!(existing, Connection::Remote { endpoint: seen, .. } if seen == endpoint)
        }) {
            Some(existing) => *existing = connection,
            None => self.connections.push(connection),
        }
        self.active_connection = id;
        id
    }
}

/// A `Connection::Local` for the one case a document cannot supply: an empty
/// `connections` array. Returned by reference, so it has to outlive the call.
fn unreachable_local() -> &'static Connection {
    static LOCAL: std::sync::OnceLock<Connection> = std::sync::OnceLock::new();
    LOCAL.get_or_init(Connection::default)
}

impl Default for ClientSettings {
    fn default() -> Self {
        let local = Connection::default();
        Self {
            version: Self::VERSION,
            hdr: HdrMode::default(),
            tearing: false,
            preferred_quality: PreferredQuality::default(),
            notifications: Notifications::default(),
            chat: ChatClientPrefs::default(),
            channels: BTreeMap::new(),
            active_connection: *local.id(),
            connections: vec![local],
        }
    }
}

/// One client's settings file.
#[must_use]
pub fn path(app_id: &str) -> PathBuf {
    store::path(app_id, FILE)
}

/// Reads a client's settings.
///
/// A file that cannot be read, or one written by a newer build, is a fresh
/// default: display settings must never be the reason a window does not open.
#[must_use]
pub fn load(app_id: &str) -> ClientSettings {
    let path = path(app_id);
    match store::read::<ClientSettings>(&path) {
        Ok(Some(settings)) if settings.version <= ClientSettings::VERSION => settings,
        Ok(Some(settings)) => {
            tracing::info!(
                target: "settings",
                "ignoring settings version {} at {path:?}",
                settings.version
            );
            ClientSettings::default()
        }
        Ok(None) => ClientSettings::default(),
        Err(error) => {
            tracing::info!(target: "settings", "starting with default settings: {error}");
            ClientSettings::default()
        }
    }
}

/// Writes a client's settings, replacing the file.
pub fn save(app_id: &str, settings: &ClientSettings) -> Result<(), store::StoreError> {
    store::write(&path(app_id), settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_labels_round_trip_through_their_tables() {
        for (mode, label) in HdrMode::OPTIONS {
            assert_eq!(mode.label(), label);
            assert_eq!(HdrMode::from_label(label), Some(mode));
        }
        assert_eq!(HdrMode::from_label("hdr"), None);
        for (quality, label) in PreferredQuality::OPTIONS {
            assert_eq!(quality.label(), label);
            assert_eq!(PreferredQuality::from_label(label), Some(quality));
        }
        assert_eq!(PreferredQuality::from_label("2160p"), None);
    }

    #[test]
    fn a_file_without_the_newer_fields_keeps_the_defaults() {
        let settings: ClientSettings = sonic_rs::from_slice(br#"{"tearing":true}"#).expect("parse");
        assert_eq!(settings.version, ClientSettings::VERSION);
        assert_eq!(settings.hdr, HdrMode::Auto);
        assert_eq!(settings.preferred_quality, PreferredQuality::Source);
        assert_eq!(settings.preferred_quality.height(), None);
        assert!(settings.tearing);
        assert!(settings.notifications.sound);
        assert_eq!(settings.connections.len(), 1);
        assert!(settings.active().is_local());
    }

    #[test]
    fn a_round_trip_keeps_every_field() {
        let mut written = ClientSettings {
            tearing: true,
            preferred_quality: PreferredQuality::P720,
            ..ClientSettings::default()
        };
        written.notifications.filtered_words = vec!["offline".to_owned(), "brb".to_owned()];
        written.set_channel(
            42,
            ChannelPrefs {
                notify_titles: false,
                pinned: true,
                ..ChannelPrefs::default()
            },
        );
        written.connections.push(Connection::Remote {
            id: ConnectionId::Remote(0xc41f_0b2e),
            endpoint: "home.example.net:7418".to_owned(),
            fingerprint: Pin::parse(&format!("sha256:{}", "4f9c".repeat(16))).expect("pin"),
            label: "media box".to_owned(),
        });
        written.active_connection = ConnectionId::Remote(0xc41f_0b2e);
        let json = sonic_rs::to_string(&written).expect("serialize");
        let read_back: ClientSettings = sonic_rs::from_slice(json.as_bytes()).expect("parse");
        assert_eq!(read_back, written);
        assert!(!read_back.active().is_local());
    }

    #[test]
    fn only_a_deviation_is_written() {
        let mut settings = ClientSettings::default();
        settings.set_channel(
            7,
            ChannelPrefs {
                pinned: true,
                ..ChannelPrefs::default()
            },
        );
        assert!(settings.pinned(7));
        assert_eq!(settings.channels.len(), 1);
        assert!(!settings.toggle_pin(7));
        assert!(!settings.pinned(7));
        assert!(settings.channels.is_empty());
    }

    #[test]
    fn a_sparse_channel_entry_takes_the_defaults() {
        let settings: ClientSettings =
            sonic_rs::from_slice(br#"{"channels":{"42":{"pinned":true}}}"#).expect("parse");
        let prefs = settings.channel(42);
        assert!(prefs.pinned);
        assert!(prefs.notify_live);
        assert!(prefs.notify_titles);
        assert!(!settings.pinned(43));
    }

    #[test]
    fn the_render_projection_is_copy() {
        let settings = ClientSettings {
            hdr: HdrMode::On,
            tearing: true,
            ..ClientSettings::default()
        };
        let render = settings.render();
        let copy = render;
        assert_eq!(copy, render);
        assert_eq!(render.hdr, HdrMode::On);
    }

    #[test]
    fn re_pairing_one_endpoint_updates_its_row_and_activates_it() {
        let mut settings = ClientSettings::default();
        let pin_a = Pin::parse(&"aa".repeat(32)).expect("pin");
        let pin_b = Pin::parse(&"bb".repeat(32)).expect("pin");
        let id = settings.remember_remote("home.example.net:7418", &pin_a, "media box");
        assert_eq!(*settings.active().id(), id);
        assert!(matches!(
            settings.active(),
            Connection::Remote { endpoint, fingerprint, .. }
                if endpoint == "home.example.net:7418" && *fingerprint == pin_a
        ));

        // A second pairing of the same daemon is a refresh, not a second row.
        settings.remember_remote("home.example.net:7418", &pin_b, "media box 2");
        assert_eq!(settings.connections.len(), 2, "local plus one remote");
        assert!(matches!(
            settings.active(),
            Connection::Remote { fingerprint, label, .. }
                if *fingerprint == pin_b && label == "media box 2"
        ));

        // A different daemon is its own row.
        let pin_c = Pin::parse(&"cc".repeat(32)).expect("pin");
        let other = settings.remember_remote("10.0.0.2:7418", &pin_c, "attic");
        assert_ne!(other, id);
        assert_eq!(settings.connections.len(), 3);
        assert_eq!(settings.active_connection, other);
    }
}
