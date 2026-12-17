//! Decoding access units into frames the renderer can present.
//!
//! One backend per platform, picked by `#[cfg]` like `chain`, not a trait
//! object: only one is ever linked (`notes/video-decode.md`). Linux decodes
//! H.264/H.265 in hardware through VA-API (`linux`), with libavcodec doing
//! the bitstream orchestration and libplacebo importing the resulting
//! surfaces. There is no software fallback by design — a codec the GPU
//! cannot decode means no video, reported at open time.
//!
//! Above the backend: the packet feed from `media`, the player clock and
//! audio (the later milestones). This module's first job is the capability
//! probe ([`probe`]): whether this machine can decode at all, and if not,
//! why — naming the remedy, not just the failure.

#![allow(dead_code)]

pub mod align;
#[cfg(all(feature = "video", target_os = "linux"))]
mod linux;
#[cfg(all(feature = "video", target_os = "linux"))]
mod player;
#[cfg(all(feature = "video", target_os = "linux"))]
mod sys;
mod tap;
#[cfg(all(feature = "video", target_os = "linux"))]
mod tempo;
#[cfg(all(feature = "video", target_os = "linux"))]
pub use linux::Frame as DecodedFrame;
#[cfg(all(feature = "video", target_os = "linux"))]
pub use linux::HwDevice;
#[cfg(all(feature = "video", target_os = "linux"))]
#[allow(unused_imports)]
pub use linux::VideoSlot;
#[cfg(all(feature = "video", target_os = "linux"))]
#[allow(unused_imports)]
pub use player::Player;
#[cfg(not(all(feature = "video", target_os = "linux")))]
pub use stub::HwDevice;
#[cfg(not(all(feature = "video", target_os = "linux")))]
pub use stub::Player;
#[cfg(not(all(feature = "video", target_os = "linux")))]
pub use stub::VideoSlot;
pub use tap::AudioTap;

/// Commands from the UI thread to a lane's decode thread.
#[derive(Debug)]
#[allow(variant_size_differences)]
pub enum PlayerCmd {
    /// Restart from a daemon `StreamStarted` position: flush both
    /// decoders, discard buffered audio, and discard decoded frames
    /// before `target_ms` (broadcast milliseconds — the user's seek
    /// target, which the daemon's GOP-aligned start precedes).
    /// `start_pts_ms` is where the daemon actually started (the GOP
    /// keyframe, from its `StreamStarted` reply); the first frame after
    /// the seek anchors the broadcast offset against it.
    Seek {
        target_ms: u64,
        start_pts_ms: u64,
    },
    /// Per-stream mixer routing (Mute/Solo): the output callback ramps
    /// gain to zero while continuing to consume the ring, so the audio
    /// clock, video pacer and sync-group tap keep running in real time.
    Audible(bool),
    /// Per-stream mixer gain/pan: applied in the output callback with a
    /// per-buffer ramp so fader moves do not click.
    Gain(f32),
    Pan(f32),
    /// Sets the playback tempo (catch-up). 1.0 is normal speed; WSOLA
    /// stretches audio without shifting pitch while video is paced off
    /// the same accelerated clock.
    SetSpeed(f32),
    /// Stop the decode thread (the lane closed, or the window went away).
    Close,
}

/// What a lane's decode thread has done, for the Watch tab (and for
/// telling "no drops" from "drops nobody counted").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Video frames decoded and handed to the slot.
    pub video_frames: u64,
    /// Slot frames the renderer actually mapped for presenting. Puts
    /// minus presented is frames the slot overwrote unseen (the frame
    /// loop is slower than the decode thread) — the drop no other
    /// counter sees.
    pub video_presented: u64,
    /// Video frames dropped as more than a second behind the audio clock.
    pub video_dropped_late: u64,
    /// Video frames discarded by a seek's precise target.
    pub video_dropped_seek: u64,
    /// Audio packets decoded.
    pub audio_packets: u64,
    /// Audio samples the ring would not take (the thread is behind).
    pub audio_samples_dropped: u64,
    /// Audio callback underruns (silence played, clock frozen).
    pub underruns: u64,
    /// Decoder reopens after an error.
    pub resyncs: u64,
}

#[cfg(all(feature = "video", target_os = "linux"))]
use linux::probe as probe_impl;

#[cfg(not(all(feature = "video", target_os = "linux")))]
mod stub {
    use super::AudioTap;
    use super::Capabilities;

    /// No backend is linked on this build: the `video` feature is off, or
    /// the platform's backend (Windows D3D12 Video) does not exist yet.
    pub fn probe() -> Capabilities {
        Capabilities {
            vaapi: false,
            h264: false,
            hevc: false,
            reason: Some("video decoding is not available in this build".to_owned()),
        }
    }

    /// The stub's device handle: unconstructible, because there is no
    /// device to open. Kept so callers are written once against the real
    /// signature.
    pub struct HwDevice;

    impl HwDevice {
        pub fn open_vaapi() -> eros::Result<Self> {
            eros::bail!("video decoding is not available in this build")
        }
    }

    /// The stub's video slot: no frames, ever.
    pub struct VideoSlot;

    impl VideoSlot {
        #[must_use]
        pub const fn new() -> Self {
            Self
        }
    }

    impl Default for VideoSlot {
        fn default() -> Self {
            Self::new()
        }
    }

    /// The stub's player: starting one is the error `probe` predicts.
    pub struct Player {
        slot: std::sync::Arc<VideoSlot>,
    }

    #[allow(
        clippy::unused_self,
        clippy::missing_const_for_fn,
        clippy::unnecessary_wraps,
        clippy::needless_pass_by_ref_mut
    )]
    impl Player {
        pub fn start(
            _feed: kanal::Receiver<crate::media::FeedMsg>,
            _key: siphon_shared::riffle::StreamKey,
            _device: std::sync::Arc<HwDevice>,
            _audible: bool,
        ) -> eros::Result<Self> {
            eros::bail!("video decoding is not available in this build")
        }

        pub const fn seek(&self, _target_ms: u64, _start_pts_ms: u64) {}

        pub const fn set_audible(&self, _audible: bool) {}

        pub const fn set_speed(&self, _speed: f32) {}

        pub const fn set_gain(&self, _gain: f32) {}

        pub const fn set_pan(&self, _pan: f32) {}

        #[must_use]
        pub fn tap(&self) -> std::sync::Arc<AudioTap> {
            std::sync::Arc::new(AudioTap::new(48_000))
        }

        #[must_use]
        pub const fn last_put_pts(&self) -> Option<u64> {
            None
        }

        pub fn close(&mut self) {}

        #[must_use]
        pub const fn is_finished(&self) -> bool {
            true
        }

        #[must_use]
        pub const fn position(&self) -> Option<i64> {
            None
        }

        #[must_use]
        pub fn error(&self) -> Option<String> {
            Some("video decoding is not available in this build".to_owned())
        }

        #[must_use]
        pub const fn stats(&self) -> super::Stats {
            super::Stats {
                video_frames: 0,
                video_presented: 0,
                video_dropped_late: 0,
                video_dropped_seek: 0,
                audio_packets: 0,
                audio_samples_dropped: 0,
                underruns: 0,
                resyncs: 0,
            }
        }

        pub fn slot(&self) -> &std::sync::Arc<VideoSlot> {
            &self.slot
        }
    }
}

#[cfg(not(all(feature = "video", target_os = "linux")))]
use stub::probe as probe_impl;

/// What this machine can decode, probed once: hardware decode through
/// VA-API at all, and the two codecs Twitch actually sends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// A VA-API device opened and a hardware pixel format negotiated.
    pub vaapi: bool,
    /// H.264 hardware decode is among the device's profiles.
    pub h264: bool,
    /// H.265 hardware decode is among the device's profiles.
    pub hevc: bool,
    /// Why not, when something above is false: the failure and its remedy
    /// in one string, for the Watch tab to show verbatim.
    pub reason: Option<String>,
}

/// Probes hardware decode on this machine. Cheap enough to call when a
/// lane opens; the answer is the same until the GPU or driver changes.
#[must_use]
pub fn probe() -> Capabilities {
    probe_impl()
}

// `HwDevice` is imported above under both cfg arms so the player —
// written against the one spelling — compiles unchanged on the stub
// platforms, where opening one is an error rather than a handle.
#[allow(dead_code)]
type Device = HwDevice;
