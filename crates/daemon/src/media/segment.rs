//! The in-memory identity of one HLS media segment.
//!
//! Every layer that carries a segment before it becomes a packed disk record or
//! a wire message uses this one shape: the playlist lexer, the scheduler's live
//! window, the DVR timeline, the fetch metrics and the media lane. The on-disk
//! index and the Riffle protocol keep their own packed records; they are
//! formats, converted at the boundary.

/// One segment's place on the broadcast timeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentMeta {
    /// The playlist's media sequence number.
    pub sequence: u64,
    /// Presentation time since the start of the broadcast, in milliseconds.
    pub start_ms: u64,
    pub duration_ms: u64,
    /// Absolute `EXT-X-PROGRAM-DATE-TIME` (Unix epoch milliseconds), when the
    /// playlist published one.
    pub pdt_ms: Option<u64>,
}

impl SegmentMeta {
    /// End of the segment on the broadcast timeline.
    #[must_use]
    pub const fn end_ms(self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms)
    }
}
