//! One demuxed sample and the flat store both demuxers fill.
//!
//! MPEG-TS assembles video and audio independently, so the store keeps one byte
//! buffer per track; fMP4 writes each sample straight into its track's buffer.
//! Samples index the buffers with byte and NAL ranges, and the buffers are
//! reused across segments, so a stream allocates once instead of once per
//! access unit.

/// MPEG-TS PES timestamps are 90 kHz for every stream.
pub const TS_TIMESCALE: u32 = 90_000;

/// One demuxed sample: byte and NAL ranges in a [`SampleStore`] plus its timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub(super) video: bool,
    /// Container track id. Always 0 for MPEG-TS.
    pub(super) track: u32,
    /// Ticks of this track's clock per second.
    pub(super) timescale: u32,
    pub(super) pts: i64,
    pub(super) dts: i64,
    pub(super) duration: i64,
    /// The elementary stream says this is a random access point.
    pub(super) keyframe: bool,
    /// The container marked it a sync sample. [`Self::keyframe`] is
    /// authoritative.
    pub(super) sync: bool,
    pub(super) data_start: usize,
    pub(super) data_end: usize,
    pub(super) nals_start: usize,
    pub(super) nals_end: usize,
}

impl Sample {
    /// Presentation timestamp, in [`Self::timescale`] units.
    #[must_use]
    pub const fn pts(self) -> i64 {
        self.pts
    }

    /// Decode timestamp, in [`Self::timescale`] units.
    #[must_use]
    pub const fn dts(self) -> i64 {
        self.dts
    }

    /// Ticks of this track's clock per second.
    #[must_use]
    pub const fn timescale(self) -> u32 {
        self.timescale
    }

    /// The `tkhd`/`tfhd` track id this sample belongs to; 0 for MPEG-TS.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub const fn track(self) -> u32 {
        self.track
    }

    /// Sample duration, in [`Self::timescale`] units; 0 when the container does
    /// not say (MPEG-TS).
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub const fn duration(self) -> i64 {
        self.duration
    }

    /// The composition offset, in [`Self::timescale`] units.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub const fn composition_offset(self) -> i64 {
        self.pts - self.dts
    }

    #[must_use]
    pub const fn is_video(self) -> bool {
        self.video
    }

    /// Whether the elementary stream says this access unit is a random access
    /// point: an IDR NAL unit for H.264, any IRAP (16–23) for H.265. Always
    /// false for audio.
    #[must_use]
    pub const fn keyframe(self) -> bool {
        self.keyframe
    }

    /// Whether the container calls this a sync sample (`trun` sample flags or
    /// `sdtp`; true when the fragment says nothing).
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub const fn sync(self) -> bool {
        self.sync
    }
}

/// One segment's samples in flat buffers.
///
/// `video` holds access units back to back, `audio` the AAC frames, `nals`
/// every access unit's NAL ranges (relative to that sample's bytes), and
/// `samples` indexes them. Video and audio have separate buffers: Twitch
/// interleaves the two PES streams, so one shared buffer would put audio bytes
/// inside the access unit that is still being assembled.
#[derive(Debug, Default)]
pub struct SampleStore {
    pub(super) video: Vec<u8>,
    pub(super) audio: Vec<u8>,
    pub(super) nals: Vec<(usize, usize)>,
    pub(super) samples: Vec<Sample>,
}

impl SampleStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drops the segment's samples and keeps the capacity for the next one.
    pub fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
        self.nals.clear();
        self.samples.clear();
    }

    #[must_use]
    pub fn samples(&self) -> &[Sample] {
        &self.samples
    }

    /// The sample's bytes: an Annex B access unit, or one raw AAC frame.
    #[must_use]
    pub fn data(&self, sample: Sample) -> &[u8] {
        let bytes = if sample.video {
            &self.video
        } else {
            &self.audio
        };
        &bytes[sample.data_start..sample.data_end]
    }

    /// The sample's NAL units as ranges into [`Self::data`], empty for audio.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn nals(&self, sample: Sample) -> &[(usize, usize)] {
        &self.nals[sample.nals_start..sample.nals_end]
    }

    /// The byte buffer for one track, for a demuxer appending to it.
    pub(super) const fn bytes_mut(&mut self, video: bool) -> &mut Vec<u8> {
        if video {
            &mut self.video
        } else {
            &mut self.audio
        }
    }

    /// The byte buffer for one track and the NAL ranges at the same time.
    pub(super) const fn parts_mut(
        &mut self,
        video: bool,
    ) -> (&mut Vec<u8>, &mut Vec<(usize, usize)>) {
        let bytes = if video {
            &mut self.video
        } else {
            &mut self.audio
        };
        (bytes, &mut self.nals)
    }

    pub(super) fn push(&mut self, sample: Sample) {
        self.samples.push(sample);
    }

    /// The buffer lengths a failed segment is rolled back to.
    pub(super) const fn mark(&self) -> Mark {
        Mark {
            video: self.video.len(),
            audio: self.audio.len(),
            nals: self.nals.len(),
            samples: self.samples.len(),
        }
    }

    pub(super) fn rollback(&mut self, mark: Mark) {
        self.video.truncate(mark.video);
        self.audio.truncate(mark.audio);
        self.nals.truncate(mark.nals);
        self.samples.truncate(mark.samples);
    }
}

/// A [`SampleStore`]'s lengths, for rolling back a segment that failed to
/// demux.
#[derive(Clone, Copy)]
pub(super) struct Mark {
    video: usize,
    audio: usize,
    nals: usize,
    samples: usize,
}
