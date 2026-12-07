//! The daemon's one codec-config value for a track.
//!
//! The wire types [`VideoConfig`] and [`AudioConfig`] are already the canonical
//! shapes; this enum is only the sum of them, so "a track is both video and
//! audio" is not representable. The demuxers fill it: fMP4 parses it from the
//! init segment, the TS demuxer builds it from the SPS/PPS and ADTS header.

use siphon_shared::riffle::AudioConfig;
use siphon_shared::riffle::VideoCodec;
use siphon_shared::riffle::VideoConfig;

/// A track's codec record: exactly one of the two shared configs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecConfig {
    /// Video: the raw `avcC`/`hvcC` record (what `extradata` means), the
    /// dimensions and the track timescale.
    Video(VideoConfig),
    /// Audio: the `AudioSpecificConfig`, sample rate and layout.
    Audio(AudioConfig),
}

impl CodecConfig {
    /// The track's media timescale: sample counts per second.
    #[must_use]
    pub const fn timescale(&self) -> u32 {
        match self {
            Self::Video(config) => config.timescale,
            Self::Audio(config) => config.timescale,
        }
    }

    /// The codec of a video track, `None` for audio.
    #[must_use]
    pub const fn codec(&self) -> Option<VideoCodec> {
        match self {
            Self::Video(config) => Some(config.codec),
            Self::Audio(_) => None,
        }
    }

    #[must_use]
    pub const fn video(&self) -> Option<&VideoConfig> {
        match self {
            Self::Video(config) => Some(config),
            Self::Audio(_) => None,
        }
    }

    #[must_use]
    pub const fn audio(&self) -> Option<&AudioConfig> {
        match self {
            Self::Video(_) => None,
            Self::Audio(config) => Some(config),
        }
    }
}
