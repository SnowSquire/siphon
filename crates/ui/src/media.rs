//! The UI's receiving half of the media lane: objects back into access units.
//!
//! The daemon pushes one object per frame, and this module reassembles: the
//! header names the lane (`crates/shared/src/riffle/object.rs`), so it
//! demultiplexes by `(lane, class)` before reassembling by `obj_id` and
//! `frag_offset`. Fragments may arrive out of order, and two objects or two
//! lanes may interleave; the reassembly is per object, not per connection.
//!
//! # Two carriers, one assembler
//!
//! The bytes are the same either way. A QUIC DATAGRAM frame carries one object;
//! on the local pipe, one object is the payload of a class-1 frame on the
//! control stream. [`Source`] is the only place that difference exists, so the
//! reassembly, the deadlines and the counters are shared.
//!
//! # Whole objects only
//!
//! A missing fragment dooms the object: a truncated access unit is not a
//! cheaper picture, it is a broken bitstream. So an object is dropped whole —
//! and counted — as soon as a newer object on the same lane completes, or when
//! its deadline passes. Nothing partial ever reaches the sink.
//!
//! # Client-side counters
//!
//! Delivered and dropped counts live here, in the UI. The daemon's `ConnStats`
//! is the send side (`lost` is a datagram the carrier refused); a receive-side
//! loss is a different number on a different machine, so folding it into the
//! daemon's counters would make one number mean two things.
//!
//! There is no decoder or player yet: [`run`] is the network task, and the
//! counters plus the last delivered unit's lane and `pts` are the surface a
//! view can read. The production sink is [`FeedSink`]: it copies each unit
//! into an owned [`Packet`] and hands it to the decoder on a channel, but
//! only once the lane's `StreamConfig` has arrived — on QUIC the control
//! stream and the datagrams can overtake each other, so units that beat
//! their config are held (bounded) and flushed behind it.

// The datagram handle and the receiver are `!Send` by design: compio runs the
// whole worker on one thread. This is the same deliberate exception `riffle`
// takes.
#![allow(clippy::future_not_send)]

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::Class;
use siphon_shared::riffle::Flags;
use siphon_shared::riffle::StreamConfig;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::codec::RiffleFrame;
use siphon_shared::riffle::object::Object;
use siphon_shared::riffle::object::TIMESTAMP_PREFIX;
use siphon_shared::riffle::quic::Datagrams;

use crate::riffle::UiEvent;

/// How long a fragment may wait for the rest of its object.
///
/// Live Twitch media is a couple of seconds behind the sender at most, and a
/// reordered datagram arrives within a path's worth of packets; half a second
/// is far past either, so an object still incomplete then is genuinely lost.
const REASSEMBLY_DEADLINE: Duration = Duration::from_millis(500);

/// How often the network task wakes to expire abandoned partials.
const TICK: Duration = Duration::from_millis(100);

/// How often the counters are pushed to the window.
const REPORT_INTERVAL: Duration = Duration::from_millis(250);

/// Buffers kept for reuse, so a stream does not allocate one per access unit.
const POOL_DEPTH: usize = 16;

/// The classes the datagram lane carries. Control rides the bidirectional
/// stream and blobs their own; neither has a timestamp prefix, so neither is
/// assembled here.
const fn is_media(class: Class) -> bool {
    matches!(class, Class::Video | Class::Audio)
}

fn slot(class: Class) -> usize {
    usize::from(class.as_u8())
}

/// One reassembled access unit, borrowed for the length of [`Sink::deliver`].
// No field is read by the unit sink below; this is the contract a real sink
// receives, not internal state.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct AccessUnit<'a> {
    pub lane: u16,
    pub class: Class,
    /// Presentation time, from the object's 16-byte payload prefix, in the
    /// track's timescale.
    pub pts: i64,
    /// Decode time, from the same prefix.
    pub dts: i64,
    pub keyframe: bool,
    /// The access unit itself: the prefix has been stripped.
    pub bytes: &'a [u8],
}

/// Where completed access units go. Held only for the call, so the assembler
/// can take its reassembly buffer back when the sink returns.
pub trait Sink {
    fn deliver(&mut self, unit: AccessUnit<'_>);

    /// Units dropped after reassembly because the sink would not take them,
    /// by class. Zero for a sink that takes everything.
    fn feed_dropped(&self, _class: Class) -> u64 {
        0
    }
}

/// The sink that counts without consuming: the tests' starting point, and
/// what a receiver with no decoder attached would use. `run` uses
/// [`FeedSink`].
impl Sink for () {
    fn deliver(&mut self, _unit: AccessUnit<'_>) {}
}

/// One access unit, owned: the copy [`FeedSink`] makes before handing a unit
/// to the decoder, because the unit only borrows the reassembler's buffer
/// for the length of the call.
// Unread until the decoder lands; this is the handoff contract, not state.
#[allow(dead_code)]
#[derive(Debug)]
pub struct Packet {
    pub lane: u16,
    pub class: Class,
    pub pts: i64,
    pub dts: i64,
    pub keyframe: bool,
    pub bytes: Vec<u8>,
}

/// What the media task hands the decoder: a lane's configuration and its
/// packets, in the order the lane produced them. A second `Config` for a
/// lane (a discontinuity, a new init segment) means flush and reopen;
/// the packets that follow it belong to the new configuration.
// Unread until the decoder lands; see `Packet`.
#[allow(dead_code)]
#[derive(Debug)]
pub enum FeedMsg {
    /// A lane's configuration. `key` rides along because packets carry
    /// only the lane number: this message is where a consumer learns
    /// which lane belongs to which stream.
    Config {
        lane: u16,
        key: StreamKey,
        config: StreamConfig,
    },
    Packet(Packet),
}

/// How many packets may wait for a lane's config, and how many bytes: the
/// config normally lands inside the first segment, so this is a bound on a
/// lost control frame, not a buffer anyone plays from.
const PENDING_PACKETS: usize = 256;
const PENDING_BYTES: usize = 32 * 1024 * 1024;

/// One lane's feed state: whether its config has been forwarded, and what is
/// held behind it.
#[derive(Default)]
struct LaneFeed {
    configured: bool,
    /// The stream this lane belongs to, learned from its config: packets
    /// carry only the lane number, so this is the fan-out routing key.
    key: Option<StreamKey>,
    pending: VecDeque<Packet>,
    pending_bytes: usize,
}

impl LaneFeed {
    /// Whether one more packet fits under the pending bounds.
    fn has_room(&self, bytes: usize) -> bool {
        self.pending.len() < PENDING_PACKETS
            && self.pending_bytes.saturating_add(bytes) <= PENDING_BYTES
    }

    /// Drops the oldest video packet, if one is held, and returns its bytes
    /// to the budget. Audio is never the one evicted for video's sake; the
    /// caller decides whether the newcomer is worth the eviction.
    fn evict_video(&mut self) -> bool {
        let Some(index) = self
            .pending
            .iter()
            .position(|packet| packet.class == Class::Video)
        else {
            return false;
        };
        let evicted = self
            .pending
            .remove(index)
            .expect("the position was just found");
        self.pending_bytes = self.pending_bytes.saturating_sub(evicted.bytes.len());
        true
    }
}

/// Per-stream feed senders, registered by the app as players start and
/// removed as they stop. One shared registry (not a receiver handed from
/// player to player) is what makes multi-player fan-out structural: a
/// player can only ever receive its own stream's messages, and a player
/// stopping cannot strand the next one's feed.
pub type FeedSinks = Arc<Mutex<HashMap<StreamKey, kanal::AsyncSender<FeedMsg>>>>;

/// The production sink: completed access units, copied into [`Packet`]s and
/// forwarded to the decoder — but per lane, only behind that lane's
/// configuration, and per stream to whichever player registered for it.
///
/// Completed units queue here first (per stream) and [`Self::drain`]
/// awaits channel space: a full feed applies backpressure to the receiver
/// task instead of dropping the unit (measured at lane open: the daemon's
/// initial burst overflowed the bounded channel and dropped ~560 packets
/// that the decoder would have played). The queues are memory-bounded in
/// practice by the daemon's buffer-ahead cap (~10 s of media per stream),
/// since producers stop offering past it. Only a closed feed still drops,
/// counted by class like before.
pub struct FeedSink {
    sinks: FeedSinks,
    /// Test-only single sender used when no player is registered.
    fallback: Option<kanal::AsyncSender<FeedMsg>>,
    queues: HashMap<StreamKey, VecDeque<FeedMsg>>,
    lanes: HashMap<u16, LaneFeed>,
    dropped_video: u64,
    dropped_audio: u64,
}

impl FeedSink {
    #[must_use]
    pub fn new(sinks: FeedSinks) -> Self {
        Self {
            sinks,
            fallback: None,
            queues: HashMap::new(),
            lanes: HashMap::new(),
            dropped_video: 0,
            dropped_audio: 0,
        }
    }

    /// Test sink: every stream routes to the one channel.
    #[cfg(test)]
    fn with_fallback(tx: kanal::AsyncSender<FeedMsg>) -> Self {
        Self {
            fallback: Some(tx),
            ..Self::new(Arc::new(Mutex::new(HashMap::new())))
        }
    }

    fn sender_for(&self, key: &StreamKey) -> Option<kanal::AsyncSender<FeedMsg>> {
        let registered = self
            .sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned();
        registered.or_else(|| self.fallback.clone())
    }

    /// Packets dropped because the feed would not take them, by class.
    #[must_use]
    pub const fn dropped(&self, class: Class) -> u64 {
        match class {
            Class::Video => self.dropped_video,
            _ => self.dropped_audio,
        }
    }

    const fn note_dropped(&mut self, class: Class) {
        match class {
            Class::Video => self.dropped_video = self.dropped_video.saturating_add(1),
            _ => self.dropped_audio = self.dropped_audio.saturating_add(1),
        }
    }

    /// Queues one packet for its stream's decoder, behind everything
    /// queued for that stream before it, and tries to flush.
    fn forward(&mut self, packet: Packet) {
        let Some(key) = self
            .lanes
            .get(&packet.lane)
            .and_then(|feed| feed.key.clone())
        else {
            return;
        };
        self.queues
            .entry(key.clone())
            .or_default()
            .push_back(FeedMsg::Packet(packet));
        self.try_drain_key(&key);
    }

    /// Sends one stream's queued messages while its channel takes them
    /// without waiting; a full channel (or no registered player yet)
    /// leaves the rest queued for [`Self::drain`]. A closed feed drops
    /// and counts by class.
    fn try_drain_key(&mut self, key: &StreamKey) {
        let Some(tx) = self.sender_for(key) else {
            return;
        };
        let dropped = {
            let Some(queue) = self.queues.get_mut(key) else {
                return;
            };
            let mut dropped: Vec<Class> = Vec::new();
            while !queue.is_empty() {
                // `try_send_option` leaves the message in the option on
                // both full and closed, so it goes back only when full.
                let mut message = Some(
                    queue
                        .pop_front()
                        .expect("the queue was just checked non-empty"),
                );
                match tx.try_send_option(&mut message) {
                    Ok(true) => {}
                    Ok(false) => {
                        queue.push_front(message.expect("still queued"));
                        break;
                    }
                    Err(_) => {
                        if let Some(FeedMsg::Packet(packet)) = message {
                            dropped.push(packet.class);
                        }
                    }
                }
            }
            dropped
        };
        for class in dropped {
            self.note_dropped(class);
        }
    }

    fn try_drain(&mut self) {
        let keys: Vec<StreamKey> = self.queues.keys().cloned().collect();
        for key in keys {
            self.try_drain_key(&key);
        }
    }

    /// Sends everything queued that has a registered player, waiting for
    /// channel space. This is the receiver task's backpressure point:
    /// while it waits, no further datagrams are read and the sender's own
    /// queues absorb the burst instead of the units being dropped here.
    /// Items for streams with no player yet stay queued (bounded by the
    /// producer's buffer-ahead cap) and flush when one registers.
    pub async fn drain(&mut self) {
        loop {
            self.try_drain();
            // One awaited send per pass, on the first queued stream that
            // has a player; other streams already try-drained above.
            let mut candidate: Option<(StreamKey, kanal::AsyncSender<FeedMsg>)> = None;
            for (key, queue) in &self.queues {
                if queue.is_empty() {
                    continue;
                }
                if let Some(tx) = self.sender_for(key) {
                    candidate = Some((key.clone(), tx));
                    break;
                }
            }
            let Some((key, tx)) = candidate else {
                return;
            };
            let message = self
                .queues
                .get_mut(&key)
                .and_then(VecDeque::pop_front)
                .expect("the candidate queue was just found non-empty");
            let dropped_class = match &message {
                FeedMsg::Packet(packet) => Some(packet.class),
                FeedMsg::Config { .. } => None,
            };
            if tx.send(message).await.is_err() {
                // The player is gone (unregistered between try_drain and
                // the send): unregister it so its remaining queue holds
                // for a future registration instead of spinning here,
                // and count the lost message.
                if let Ok(mut sinks) = self.sinks.lock() {
                    sinks.remove(&key);
                }
                if let Some(class) = dropped_class {
                    self.note_dropped(class);
                }
            }
        }
    }

    /// A lane's configuration arrived: queue it, then everything held
    /// behind it, in order. Called by [`run`] as control updates arrive; a
    /// re-sent config (unchanged) forwards again, which is the flush cue.
    pub fn set_config(&mut self, lane: u16, key: &StreamKey, config: StreamConfig) {
        self.queues
            .entry(key.clone())
            .or_default()
            .push_back(FeedMsg::Config {
                lane,
                key: key.clone(),
                config,
            });
        let pending = {
            let feed = self.lanes.entry(lane).or_default();
            feed.configured = true;
            feed.key = Some(key.clone());
            feed.pending_bytes = 0;
            std::mem::take(&mut feed.pending)
        };
        for packet in pending {
            self.forward(packet);
        }
        self.try_drain_key(key);
    }
}

impl Sink for FeedSink {
    fn feed_dropped(&self, class: Class) -> u64 {
        self.dropped(class)
    }

    fn deliver(&mut self, unit: AccessUnit<'_>) {
        let packet = Packet {
            lane: unit.lane,
            class: unit.class,
            pts: unit.pts,
            dts: unit.dts,
            keyframe: unit.keyframe,
            bytes: unit.bytes.to_vec(),
        };
        let configured = self
            .lanes
            .get(&packet.lane)
            .is_some_and(|feed| feed.configured);
        if configured {
            self.forward(packet);
            return;
        }
        // Behind the config: hold, evicting the oldest video packet for an
        // audio frame but never the other way round — a held keyframe is
        // worth more than the newest non-keyframe, and audio is short and
        // clock-bearing besides. The counters are written as fields here,
        // not through `note_dropped`, because the lane entry borrows
        // `self.lanes` and a method call would borrow all of `self`.
        let feed = self.lanes.entry(packet.lane).or_default();
        if !feed.has_room(packet.bytes.len()) {
            if packet.class == Class::Audio && feed.evict_video() {
                self.dropped_video = self.dropped_video.saturating_add(1);
            } else {
                match packet.class {
                    Class::Video => {
                        self.dropped_video = self.dropped_video.saturating_add(1);
                    }
                    _ => {
                        self.dropped_audio = self.dropped_audio.saturating_add(1);
                    }
                }
                return;
            }
        }
        feed.pending_bytes = feed.pending_bytes.saturating_add(packet.bytes.len());
        feed.pending.push_back(packet);
    }
}

/// What the window can show of the receive side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaView {
    pub delivered: u64,
    /// Dropped objects, by class.
    pub dropped_video: u64,
    pub dropped_audio: u64,
    pub dropped_control: u64,
    pub dropped_blob: u64,
    /// Units the receiver completed but the feed to the decoder dropped:
    /// held past the pending bound awaiting a config, or the feed closed
    /// under them. A merely full feed queues instead (see `FeedSink`).
    /// Separate from the reassembly drops above: these arrived whole.
    pub dropped_feed_video: u64,
    pub dropped_feed_audio: u64,
    /// How long ago the last whole-object drop happened.
    pub last_drop_age_ms: Option<u64>,
    /// The lane of the last delivered access unit.
    pub last_lane: Option<u16>,
    /// Its presentation time, in the track's timescale.
    pub last_pts: Option<i64>,
}

/// Receive-side counters. Local to this client, by design: see the module docs.
#[derive(Debug, Default)]
pub struct MediaStats {
    delivered: u64,
    dropped: [u64; 4],
    last_drop: Option<Instant>,
    last_lane: Option<u16>,
    last_pts: Option<i64>,
}

impl MediaStats {
    #[must_use]
    pub const fn delivered(&self) -> u64 {
        self.delivered
    }

    #[must_use]
    pub fn dropped(&self, class: Class) -> u64 {
        self.dropped[slot(class)]
    }

    /// The counters as the window reads them, with the drop age resolved at
    /// `now` because an age is only meaningful at a moment.
    #[must_use]
    pub fn view(&self, now: Instant) -> MediaView {
        MediaView {
            delivered: self.delivered(),
            dropped_video: self.dropped(Class::Video),
            dropped_audio: self.dropped(Class::Audio),
            dropped_control: self.dropped(Class::Control),
            dropped_blob: self.dropped(Class::Blob),
            // The sink's own drops are merged in by `MediaReceiver::view`.
            dropped_feed_video: 0,
            dropped_feed_audio: 0,
            last_drop_age_ms: self.last_drop.map(|at| {
                u64::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u64::MAX)
            }),
            last_lane: self.last_lane,
            last_pts: self.last_pts,
        }
    }

    const fn note_delivered(&mut self, lane: u16, pts: i64) {
        self.delivered = self.delivered.saturating_add(1);
        self.last_lane = Some(lane);
        self.last_pts = Some(pts);
    }

    fn note_drop(&mut self, class: Class, now: Instant) {
        let count = &mut self.dropped[slot(class)];
        *count = count.saturating_add(1);
        self.last_drop = Some(now);
    }
}

/// One object's bytes and the ranges that have arrived.
///
/// The ranges are kept sorted and merged, so "complete" is one comparison
/// against `total_len` and a duplicate fragment changes nothing.
#[derive(Default)]
struct Buffer {
    bytes: Vec<u8>,
    ranges: Vec<(usize, usize)>,
}

impl Buffer {
    fn insert(&mut self, start: usize, payload: &[u8]) {
        let end = start.saturating_add(payload.len());
        if let Some(dst) = self.bytes.get_mut(start..end) {
            dst.copy_from_slice(payload);
        }
        self.cover(start, end);
    }

    /// Adds one half-open range, then merges everything it touches.
    fn cover(&mut self, start: usize, end: usize) {
        let at = self.ranges.partition_point(|&(from, _)| from < start);
        self.ranges.insert(at, (start, end));
        let mut index = 0;
        while index + 1 < self.ranges.len() {
            let (_, left_end) = self.ranges[index];
            let (right_start, right_end) = self.ranges[index + 1];
            if right_start <= left_end {
                self.ranges[index].1 = left_end.max(right_end);
                self.ranges.remove(index + 1);
            } else {
                index += 1;
            }
        }
    }

    fn covered(&self) -> u64 {
        self.ranges.iter().fold(0u64, |sum, &(start, end)| {
            sum.saturating_add(u64::try_from(end.saturating_sub(start)).unwrap_or(0))
        })
    }
}

/// Buffers returned after a delivery or a drop, so a steady stream allocates
/// nothing per access unit once the pool has warmed up.
#[derive(Default)]
struct Pool {
    buffers: Vec<Buffer>,
}

impl Pool {
    fn take(&mut self, total_len: u32) -> Buffer {
        let mut buffer = self.buffers.pop().unwrap_or_default();
        buffer.bytes.clear();
        buffer
            .bytes
            .resize(usize::try_from(total_len).unwrap_or(0), 0);
        buffer.ranges.clear();
        buffer
    }

    fn give(&mut self, mut buffer: Buffer) {
        buffer.bytes.clear();
        buffer.ranges.clear();
        if self.buffers.len() < POOL_DEPTH {
            self.buffers.push(buffer);
        }
    }
}

/// One object being reassembled.
struct Partial {
    obj_id: u64,
    class: Class,
    keyframe: bool,
    total_len: u32,
    first_seen: Instant,
    buffer: Buffer,
}

impl Partial {
    fn is_complete(&self) -> bool {
        self.buffer.covered() == u64::from(self.total_len)
    }
}

/// The per-lane reassembly state: each class's highest completed object
/// id, and one pending list per class so `(lane, class)` is the
/// demultiplex key. The high-water mark is per class, not per lane:
/// object ids are lane-global, but completion order across classes is
/// not — the sender drains audio ahead of (low-priority, behind-edge)
/// video, so a completed audio object must not doom video objects whose
/// fragments are still in flight.
struct LaneState {
    last_completed: [Option<u64>; 4],
    pending: [Vec<Partial>; 4],
}

impl Default for LaneState {
    fn default() -> Self {
        Self {
            last_completed: [None; 4],
            pending: std::array::from_fn(|_| Vec::new()),
        }
    }
}

/// Turns the connection's datagrams back into whole access units.
pub struct MediaReceiver<S: Sink> {
    sink: S,
    lanes: HashMap<u16, LaneState>,
    pool: Pool,
    stats: MediaStats,
}

impl<S: Sink> MediaReceiver<S> {
    #[must_use]
    pub fn new(sink: S) -> Self {
        Self {
            sink,
            lanes: HashMap::new(),
            pool: Pool::default(),
            stats: MediaStats::default(),
        }
    }

    #[must_use]
    pub fn view(&self, now: Instant) -> MediaView {
        let mut view = self.stats.view(now);
        view.dropped_feed_video = self.sink.feed_dropped(Class::Video);
        view.dropped_feed_audio = self.sink.feed_dropped(Class::Audio);
        view
    }

    /// The sink, for the task that owns the receiver to configure it (a
    /// lane's config arriving out of band of the object stream).
    pub const fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Feeds one object in its datagram form: a QUIC datagram, or the payload
    /// of a class-1 frame on the pipe. A whole object is delivered to the sink
    /// if this fragment completed one; otherwise nothing happens but
    /// bookkeeping.
    pub fn push(&mut self, datagram: &[u8], now: Instant) {
        // A live stream delivers often enough that this is the only expiry
        // needed; the network task's tick covers an idle connection.
        self.expire(now);
        let Ok(object) = Object::decode_datagram(datagram) else {
            return;
        };
        if !is_media(object.class) {
            return;
        }
        let Ok(start) = usize::try_from(object.frag_offset) else {
            return;
        };

        let Self {
            sink,
            lanes,
            pool,
            stats,
        } = self;
        let lane = lanes.entry(object.lane).or_default();
        // A completed object is its class's high-water mark. Anything at
        // or below it is either a duplicate of what was delivered or an
        // object whose moment has passed. (Per class, not per lane: a
        // completed audio object must not doom in-flight video objects —
        // see `LaneState`.)
        if lane.last_completed[slot(object.class)].is_some_and(|last| object.obj_id <= last) {
            return;
        }

        let pending = &mut lane.pending[slot(object.class)];
        let index = pending
            .iter()
            .position(|partial| partial.obj_id == object.obj_id)
            .unwrap_or_else(|| {
                pending.push(Partial {
                    obj_id: object.obj_id,
                    class: object.class,
                    keyframe: object.flags.contains(Flags::KEYFRAME),
                    total_len: object.total_len,
                    first_seen: now,
                    buffer: pool.take(object.total_len),
                });
                pending.len() - 1
            });
        let partial = &mut pending[index];
        // A fragment that disagrees with the object it claims to belong to is
        // not recoverable: drop the object whole rather than splice it.
        if partial.total_len != object.total_len {
            let partial = pending.swap_remove(index);
            stats.note_drop(partial.class, now);
            pool.give(partial.buffer);
            return;
        }
        partial.buffer.insert(start, object.payload);
        if !partial.is_complete() {
            return;
        }

        let partial = pending.swap_remove(index);
        lane.last_completed[slot(object.class)] = Some(object.obj_id);
        // Every older object of this class is now doomed: the newer object
        // took its place in the timeline. Other classes keep their
        // partials — their object ids interleave with this class's, so
        // cross-class doom would drop in-flight video whenever audio
        // completes first.
        {
            let older = &mut lane.pending[slot(object.class)];
            let mut at = 0;
            while at < older.len() {
                if older[at].obj_id < object.obj_id {
                    let dropped = older.swap_remove(at);
                    stats.note_drop(dropped.class, now);
                    pool.give(dropped.buffer);
                } else {
                    at += 1;
                }
            }
        }

        let Some((pts, dts)) = timestamps(&partial.buffer.bytes) else {
            stats.note_drop(partial.class, now);
            pool.give(partial.buffer);
            return;
        };
        stats.note_delivered(object.lane, pts);
        sink.deliver(AccessUnit {
            lane: object.lane,
            class: partial.class,
            pts,
            dts,
            keyframe: partial.keyframe,
            bytes: &partial.buffer.bytes[TIMESTAMP_PREFIX..],
        });
        pool.give(partial.buffer);
    }

    /// Drops every partial whose deadline has passed, counting each object
    /// once. Called on every datagram and by the network task's tick.
    pub fn expire(&mut self, now: Instant) {
        let Self {
            lanes, pool, stats, ..
        } = self;
        for lane in lanes.values_mut() {
            for pending in &mut lane.pending {
                let mut at = 0;
                while at < pending.len() {
                    if now.saturating_duration_since(pending[at].first_seen) >= REASSEMBLY_DEADLINE
                    {
                        let dropped = pending.swap_remove(at);
                        stats.note_drop(dropped.class, now);
                        pool.give(dropped.buffer);
                    } else {
                        at += 1;
                    }
                }
            }
        }
    }
}

/// `pts` then `dts`, both big-endian `i64`. `None` when the object is shorter
/// than the prefix, which only a corrupt media object can be.
fn timestamps(payload: &[u8]) -> Option<(i64, i64)> {
    let pts = payload.get(..8)?;
    let dts = payload.get(8..TIMESTAMP_PREFIX)?;
    Some((
        i64::from_be_bytes(pts.try_into().ok()?),
        i64::from_be_bytes(dts.try_into().ok()?),
    ))
}

/// Where media objects arrive from.
///
/// The two carriers hand over the same bytes — one object in the datagram form
/// — so this is the whole of the difference between them.
pub enum Source {
    /// The datagram channel of a QUIC connection.
    Datagrams(Datagrams),
    /// Class-1 frames on the local pipe, taken off the control stream.
    Frames(kanal::AsyncReceiver<RiffleFrame>),
}

/// What one wait produced.
enum Arrival {
    Datagram(Vec<u8>),
    Frame(RiffleFrame),
    /// The carrier is gone: the connection closed.
    Closed,
    /// Nothing arrived before the tick.
    Idle,
}

async fn arrive(source: &Source) -> Arrival {
    match source {
        Source::Datagrams(datagrams) => match compio::time::timeout(TICK, datagrams.recv()).await {
            Ok(Some(datagram)) => Arrival::Datagram(datagram),
            Ok(None) => Arrival::Closed,
            Err(_) => Arrival::Idle,
        },
        Source::Frames(frames) => match compio::time::timeout(TICK, frames.recv()).await {
            Ok(Ok(frame)) => Arrival::Frame(frame),
            Ok(Err(_)) => Arrival::Closed,
            Err(_) => Arrival::Idle,
        },
    }
}

/// Reads objects from either carrier until the connection closes, then reports
/// the final counters. Runs on the RPC worker's compio thread, never the frame
/// loop.
///
/// `config`s is where the connection loop posts each lane's `StreamConfig`
/// as the control stream delivers it: on QUIC it can arrive after the first
/// datagrams of the lane it configures, and the sink holds those packets
/// until it lands. `feed` is where completed, configured packets go to the
/// decoder.
pub async fn run(
    source: Source,
    events: kanal::Sender<UiEvent>,
    feed: FeedSinks,
    configs: kanal::Receiver<(u16, StreamKey, StreamConfig)>,
) {
    let mut receiver = MediaReceiver::new(FeedSink::new(feed));
    let mut last_report = Instant::now();
    loop {
        match arrive(&source).await {
            Arrival::Datagram(datagram) => receiver.push(&datagram, Instant::now()),
            Arrival::Frame(frame) => receiver.push(frame.payload(), Instant::now()),
            Arrival::Closed => break,
            Arrival::Idle => receiver.expire(Instant::now()),
        }
        // Checked every pass, not only on idle: a config that lands a
        // segment behind its packets is the normal QUIC case, and the tick
        // alone would hold a whole segment for up to 100 ms.
        while let Ok(Some((lane, key, config))) = configs.try_recv() {
            receiver.sink_mut().set_config(lane, &key, config);
        }
        // Backpressure point: wait for feed space before reading more,
        // so a decoder-side backlog queues here (bounded by the
        // daemon's buffer-ahead cap) instead of dropping packets.
        receiver.sink_mut().drain().await;
        let now = Instant::now();
        if now.saturating_duration_since(last_report) >= REPORT_INTERVAL {
            last_report = now;
            let _ = events.try_send(UiEvent::Media(receiver.view(now)));
        }
    }
    let _ = events.try_send(UiEvent::Media(receiver.view(Instant::now())));
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::object::DATAGRAM_HEADER;

    use super::*;

    /// One delivered unit, copied so a test can look at it after the sink call.
    #[derive(Debug, PartialEq, Eq)]
    struct Delivered {
        lane: u16,
        class: Class,
        pts: i64,
        dts: i64,
        keyframe: bool,
        bytes: Vec<u8>,
    }

    #[derive(Default)]
    struct Collected {
        units: Vec<Delivered>,
    }

    impl Sink for Collected {
        fn deliver(&mut self, unit: AccessUnit<'_>) {
            self.units.push(Delivered {
                lane: unit.lane,
                class: unit.class,
                pts: unit.pts,
                dts: unit.dts,
                keyframe: unit.keyframe,
                bytes: unit.bytes.to_vec(),
            });
        }
    }

    fn receiver() -> MediaReceiver<Collected> {
        MediaReceiver::new(Collected::default())
    }

    /// The prefixed payload cut into no more than `chunk` bytes, encoded as the
    /// datagrams one object becomes.
    fn fragments(
        lane: u16,
        class: Class,
        obj_id: u64,
        (pts, dts): (i64, i64),
        keyframe: bool,
        data: &[u8],
        chunk: usize,
    ) -> Vec<Vec<u8>> {
        let mut payload = Vec::with_capacity(TIMESTAMP_PREFIX + data.len());
        payload.extend_from_slice(&pts.to_be_bytes());
        payload.extend_from_slice(&dts.to_be_bytes());
        payload.extend_from_slice(data);
        let total_len = u32::try_from(payload.len()).expect("a test object fits");
        let mut datagrams = Vec::new();
        let mut offset = 0;
        while offset < payload.len() {
            let end = (offset + chunk).min(payload.len());
            let start = u32::try_from(offset).unwrap();
            let mut flags = if keyframe {
                Flags::KEYFRAME
            } else {
                Flags::NONE
            };
            if end == payload.len() {
                flags = flags.union(Flags::LAST_FRAGMENT);
            }
            let object = Object {
                class,
                lane,
                flags,
                obj_id,
                total_len,
                frag_offset: start,
                payload: &payload[offset..end],
            };
            let mut datagram = vec![0u8; DATAGRAM_HEADER + (end - offset)];
            let written = object
                .encode_datagram(&mut datagram)
                .expect("a test datagram encodes");
            datagram.truncate(written);
            datagrams.push(datagram);
            offset = end;
        }
        datagrams
    }

    #[test]
    fn fragments_in_order_deliver_one_access_unit() {
        let now = Instant::now();
        let data = vec![0xAB; 250];
        let mut receiver = receiver();
        for datagram in fragments(4, Class::Video, 9, (90_001, 89_999), true, &data, 100) {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 1);
        let unit = &receiver.sink.units[0];
        assert_eq!(unit.lane, 4);
        assert_eq!(unit.class, Class::Video);
        assert!(unit.keyframe);
        assert_eq!(unit.bytes, data);
        assert_eq!(receiver.stats.delivered(), 1);
    }

    #[test]
    fn fragments_out_of_order_deliver_one_access_unit() {
        let now = Instant::now();
        let data = vec![0xCD; 250];
        let mut datagrams = fragments(4, Class::Video, 9, (1, 2), false, &data, 100);
        datagrams.reverse();
        let mut receiver = receiver();
        for datagram in datagrams {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 1);
        assert_eq!(receiver.sink.units[0].bytes, data);
    }

    #[test]
    fn interleaved_lanes_and_objects_reassemble_separately() {
        let now = Instant::now();
        let video = vec![0x11; 250];
        let audio = vec![0x22; 40];
        let video_fragments = fragments(1, Class::Video, 3, (10, 10), true, &video, 100);
        let audio_fragments = fragments(2, Class::Audio, 40, (20, 20), false, &audio, 30);
        let mut interleaved = Vec::new();
        let mut video_fragments = video_fragments.into_iter();
        let mut audio_fragments = audio_fragments.into_iter();
        loop {
            let video = video_fragments.next();
            let audio = audio_fragments.next();
            if video.is_none() && audio.is_none() {
                break;
            }
            interleaved.extend(video);
            interleaved.extend(audio);
        }

        let mut receiver = receiver();
        for datagram in interleaved {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 2);
        let video_unit = receiver
            .sink
            .units
            .iter()
            .find(|unit| unit.class == Class::Video)
            .expect("the video object arrived");
        let audio_unit = receiver
            .sink
            .units
            .iter()
            .find(|unit| unit.class == Class::Audio)
            .expect("the audio object arrived");
        assert_eq!(video_unit.lane, 1);
        assert_eq!(video_unit.bytes, video);
        assert_eq!(audio_unit.lane, 2);
        assert_eq!(audio_unit.bytes, audio);
        assert_eq!(receiver.stats.delivered(), 2);
    }

    #[test]
    fn a_missing_fragment_drops_the_whole_access_unit() {
        let now = Instant::now();
        let mut broken = fragments(1, Class::Video, 10, (1, 1), false, &[0x33; 250], 100);
        // Lose the middle fragment: the object can never complete.
        broken.remove(1);
        let newer = fragments(1, Class::Video, 11, (2, 2), false, &[0x44; 40], 100);

        let mut receiver = receiver();
        for datagram in broken {
            receiver.push(&datagram, now);
        }
        for datagram in newer {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 1, "only the complete object");
        assert_eq!(receiver.sink.units[0].bytes, vec![0x44; 40]);
        assert_eq!(
            receiver.stats.dropped(Class::Video),
            1,
            "the partial object is counted once"
        );
        assert!(receiver.view(now).last_drop_age_ms.is_some());
    }

    #[test]
    fn a_stale_object_id_is_discarded() {
        let now = Instant::now();
        let mut receiver = receiver();
        for datagram in fragments(1, Class::Video, 5, (1, 1), false, &[0x55; 40], 100) {
            receiver.push(&datagram, now);
        }
        // An older id arrives late; it is not a loss, it is simply behind.
        for datagram in fragments(1, Class::Video, 4, (0, 0), false, &[0x66; 40], 100) {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 1);
        assert_eq!(receiver.sink.units[0].bytes, vec![0x55; 40]);
        assert_eq!(receiver.stats.delivered(), 1);
        assert_eq!(receiver.stats.dropped(Class::Video), 0);
    }

    #[test]
    fn a_duplicate_completes_once() {
        let now = Instant::now();
        let mut datagrams = fragments(1, Class::Audio, 7, (1, 1), false, &[0x77; 250], 100);
        let duplicate = datagrams[0].clone();
        datagrams.insert(1, duplicate);
        let mut receiver = receiver();
        for datagram in datagrams {
            receiver.push(&datagram, now);
        }
        // Audio is sent twice by design: a second copy of the whole object is
        // also stale by the high-water mark.
        for datagram in fragments(1, Class::Audio, 7, (1, 1), false, &[0x77; 250], 100) {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 1);
        assert_eq!(receiver.stats.delivered(), 1);
    }

    #[test]
    fn the_timestamp_prefix_round_trips() {
        let now = Instant::now();
        let data = vec![0x88; 40];
        let mut receiver = receiver();
        for datagram in fragments(6, Class::Audio, 1, (-90_123, -90_456), false, &data, 100) {
            receiver.push(&datagram, now);
        }
        let unit = &receiver.sink.units[0];
        assert_eq!(unit.pts, -90_123);
        assert_eq!(unit.dts, -90_456);
        assert_eq!(unit.bytes, data, "the prefix is not part of the bytes");
        assert_eq!(receiver.view(now).last_lane, Some(6));
        assert_eq!(receiver.view(now).last_pts, Some(-90_123));
    }

    /// The pipe delivers one object per class-1 frame on the control stream.
    /// Framed and read back the way the worker does it, the assembler must
    /// produce exactly the unit the datagram path produces — same bytes, same
    /// times, same keyframe bit.
    #[test]
    fn a_pipe_frame_delivers_the_same_access_unit_as_a_datagram() {
        use siphon_shared::riffle::codec::FrameClass;
        use siphon_shared::riffle::codec::FrameDecoder;
        use siphon_shared::riffle::codec::encode_media;

        let now = Instant::now();
        let data = vec![0x4C; 250];
        let datagrams = fragments(3, Class::Video, 12, (90_000, 89_998), true, &data, 100);

        let mut from_datagrams = receiver();
        for datagram in &datagrams {
            from_datagrams.push(datagram, now);
        }

        // What the daemon writes: each object framed, class byte included.
        let mut wire = Vec::new();
        for datagram in &datagrams {
            encode_media(datagram, &mut wire).expect("a media frame encodes");
        }
        let mut decoder = FrameDecoder::new();
        decoder.push(&wire);
        let mut from_pipe = receiver();
        while let Some(frame) = decoder.next_frame().expect("a whole frame") {
            assert_eq!(frame.class(), FrameClass::Media);
            from_pipe.push(frame.payload(), now);
        }

        assert_eq!(from_pipe.sink.units.len(), 1);
        assert_eq!(from_pipe.sink.units, from_datagrams.sink.units);
        assert_eq!(from_pipe.stats.delivered(), 1);
    }

    #[test]
    fn an_abandoned_partial_expires() {
        let now = Instant::now();
        let mut datagrams = fragments(1, Class::Video, 2, (1, 1), false, &[0x99; 250], 100);
        datagrams.pop();
        let mut receiver = receiver();
        for datagram in datagrams {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.sink.units.len(), 0);
        receiver.expire(now + REASSEMBLY_DEADLINE);
        assert_eq!(receiver.stats.dropped(Class::Video), 1);
        assert_eq!(receiver.sink.units.len(), 0, "no partial is delivered");
    }

    fn test_config() -> StreamConfig {
        use siphon_shared::riffle::VideoCodec;
        use siphon_shared::riffle::VideoConfig;

        StreamConfig {
            video: Some(VideoConfig {
                codec: VideoCodec::H264,
                extradata: vec![1, 2, 3],
                timescale: 90_000,
                width: 1920,
                height: 1080,
                origin_ms: 0,
            }),
            audio: None,
        }
    }

    /// A receiver feeding a real channel, with a capacity a test can fill.
    fn feed_receiver(cap: usize) -> (MediaReceiver<FeedSink>, kanal::Receiver<FeedMsg>) {
        let (tx, rx) = kanal::bounded(cap);
        (
            MediaReceiver::new(FeedSink::with_fallback(tx.to_async())),
            rx,
        )
    }

    fn next_feed(rx: &kanal::Receiver<FeedMsg>) -> Option<FeedMsg> {
        rx.try_recv().expect("the feed channel is open")
    }

    #[test]
    fn packets_wait_for_the_config_then_flush_behind_it_in_order() {
        let now = Instant::now();
        let (mut receiver, rx) = feed_receiver(8);
        for datagram in fragments(4, Class::Video, 9, (90_001, 89_999), true, &[0xAB; 40], 100) {
            receiver.push(&datagram, now);
        }
        assert_eq!(receiver.stats.delivered(), 1, "reassembled, but held");
        assert!(
            next_feed(&rx).is_none(),
            "nothing reaches the decoder unconfigured"
        );

        receiver
            .sink_mut()
            .set_config(4, &StreamKey::new(4, None), test_config());
        match next_feed(&rx) {
            Some(FeedMsg::Config { lane, config, .. }) => {
                assert_eq!(lane, 4);
                assert_eq!(config.video.expect("configured").width, 1920);
            }
            other => panic!("the config comes first, got {other:?}"),
        }
        match next_feed(&rx) {
            Some(FeedMsg::Packet(packet)) => {
                assert_eq!(packet.lane, 4);
                assert_eq!(packet.pts, 90_001);
                assert!(packet.keyframe);
                assert_eq!(packet.bytes, vec![0xAB; 40]);
            }
            other => panic!("then the held packet, got {other:?}"),
        }
        assert!(next_feed(&rx).is_none());
    }

    #[test]
    fn a_configured_lane_forwards_immediately_while_another_still_waits() {
        let now = Instant::now();
        let (mut receiver, rx) = feed_receiver(8);
        receiver
            .sink_mut()
            .set_config(1, &StreamKey::new(1, None), test_config());
        for datagram in fragments(2, Class::Video, 1, (5, 5), true, &[0x01; 10], 100) {
            receiver.push(&datagram, now);
        }
        for datagram in fragments(1, Class::Audio, 1, (6, 6), false, &[0x02; 10], 100) {
            receiver.push(&datagram, now);
        }
        match next_feed(&rx) {
            Some(FeedMsg::Config { lane: 1, .. }) => {}
            other => panic!("lane 1's config, got {other:?}"),
        }
        match next_feed(&rx) {
            Some(FeedMsg::Packet(packet)) => {
                assert_eq!(packet.lane, 1, "the configured lane forwards at once");
                assert_eq!(packet.class, Class::Audio);
            }
            other => panic!("lane 1's packet, got {other:?}"),
        }
        assert!(
            next_feed(&rx).is_none(),
            "lane 2 is still held for its config"
        );
        assert_eq!(receiver.view(now).dropped_feed_video, 0);
    }

    #[test]
    fn a_full_feed_queues_instead_of_dropping() {
        let now = Instant::now();
        // One slot: the config takes it, and the packet behind it waits in
        // the sink's queue — the receiver task drains it (awaiting space)
        // rather than dropping a whole, reassembled unit under a burst.
        let (mut receiver, rx) = feed_receiver(1);
        receiver
            .sink_mut()
            .set_config(1, &StreamKey::new(1, None), test_config());
        for datagram in fragments(1, Class::Video, 1, (7, 7), true, &[0x03; 10], 100) {
            receiver.push(&datagram, now);
        }
        let view = receiver.view(now);
        assert_eq!(view.dropped_feed_video, 0);
        assert_eq!(view.dropped_feed_audio, 0);
        assert_eq!(view.delivered, 1, "reassembled whole, queued at the feed");
        // The config took the one slot; freeing it lets the packet through.
        assert!(matches!(next_feed(&rx), Some(FeedMsg::Config { .. })));
        receiver.sink_mut().try_drain();
        assert!(matches!(
            next_feed(&rx),
            Some(FeedMsg::Packet(packet)) if packet.pts == 7
        ));
    }
}
