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

#[cfg(all(feature = "video", target_os = "linux"))]
mod linux;
#[cfg(all(feature = "video", target_os = "linux"))]
mod sys;
#[cfg(all(feature = "video", target_os = "linux"))]
use linux::HwDevice;
#[cfg(all(feature = "video", target_os = "linux"))]
use linux::probe as probe_impl;

#[cfg(not(all(feature = "video", target_os = "linux")))]
mod stub {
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
}

#[cfg(not(all(feature = "video", target_os = "linux")))]
use stub::HwDevice;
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
