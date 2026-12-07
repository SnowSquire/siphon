//! The in-memory identity of one HLS media segment.
//!
//! Every layer that carries a segment before it becomes a packed disk record or
//! a wire message uses this one shape: the playlist lexer, the scheduler's live
//! window, the DVR timeline, the fetch metrics and the media lane. The on-disk
//! index and the Riffle protocol keep their own packed records; they are
//! formats, converted at the boundary.

use std::fmt;

/// Milliseconds on the broadcast timeline, 0 at the start of the broadcast.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BroadcastMs(u64);

impl BroadcastMs {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn new(ms: u64) -> Self {
        Self(ms)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn saturating_add(self, ms: u64) -> Self {
        Self(self.0.saturating_add(ms))
    }

    #[must_use]
    pub const fn saturating_sub(self, ms: u64) -> Self {
        Self(self.0.saturating_sub(ms))
    }
}

impl From<u64> for BroadcastMs {
    fn from(ms: u64) -> Self {
        Self(ms)
    }
}

impl From<BroadcastMs> for u64 {
    fn from(ms: BroadcastMs) -> Self {
        ms.0
    }
}

impl fmt::Display for BroadcastMs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}ms", self.0)
    }
}

/// Milliseconds since the Unix epoch (the `EXT-X-PROGRAM-DATE-TIME` clock).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WallMs(u64);

impl WallMs {
    #[must_use]
    pub const fn new(ms: u64) -> Self {
        Self(ms)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The signed form the origin arithmetic uses.
    #[must_use]
    #[allow(
        clippy::cast_possible_wrap,
        reason = "epoch milliseconds fit i64 for the lifetime of the format"
    )]
    pub const fn as_i64(self) -> i64 {
        self.0 as i64
    }
}

impl From<u64> for WallMs {
    fn from(ms: u64) -> Self {
        Self(ms)
    }
}

impl From<WallMs> for u64 {
    fn from(ms: WallMs) -> Self {
        ms.0
    }
}

/// One segment's place on the broadcast timeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentMeta {
    /// The playlist's media sequence number.
    pub sequence: u64,
    /// Presentation time since the start of the broadcast.
    pub start_ms: BroadcastMs,
    pub duration_ms: u64,
    /// Absolute `EXT-X-PROGRAM-DATE-TIME`, when the playlist published one.
    pub pdt_ms: Option<WallMs>,
}

impl SegmentMeta {
    /// End of the segment on the broadcast timeline.
    #[must_use]
    pub const fn end_ms(self) -> BroadcastMs {
        self.start_ms.saturating_add(self.duration_ms)
    }
}
