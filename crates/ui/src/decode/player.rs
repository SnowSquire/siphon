//! The player's shared timing state: the audio ring buffer and the clock.
//!
//! Audio is the master clock (`notes/riffle.md`): the output callback
//! pulls samples from the ring, and the playhead is where the *consumed*
//! samples say it is — an underrun freezes the clock (silence is played,
//! but not counted), so video freezes with it instead of drifting.
//! The decode thread re-anchors the clock on every frame it pushes: the
//! frame's presentation time paired with the ring position it was written
//! at. Between anchors the clock is that pairing plus the samples the
//! callback has consumed since, which stays exact across seeks (a new
//! anchor, after the ring is discarded) and drops (a missing frame is a
//! jump at the next anchor, not a permanent offset).
//!
//! Video-only streams have no audio clock; the playhead then advances by
//! wall time from the last decoded frame's anchor.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

/// Converts track ticks to milliseconds, saturating rather than wrapping
/// (a lying timestamp must not become a wild playhead).
#[must_use]
pub fn ticks_to_ms(ticks: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    let ms = i128::from(ticks) * 1000 / i128::from(timescale);
    i64::try_from(ms).unwrap_or(if ticks < 0 { i64::MIN } else { i64::MAX })
}

/// A single-producer/single-consumer ring of interleaved `f32` samples,
/// in whole frames: pushes and pops round down to the frame size so a
/// partial write can never split a frame the callback half-plays.
///
/// Indices are monotonic counters masked into the buffer; `pushed` and
/// `popped` count every sample ever accepted or consumed, which is what
/// the clock anchors against (dropping the buffer's contents must not
/// renumber the timeline).
pub struct Ring {
    buffer: Vec<f32>,
    mask: usize,
    /// Samples per frame (the device's channel count).
    frame: usize,
    /// Producer index (only the decode thread advances it... and
    /// `discard_all`, also the decode thread).
    tail: AtomicUsize,
    /// Consumer index (the audio callback; `discard_all` fast-forwards it
    /// from the decode thread — a bounds-safe race, at worst a glitch of
    /// stale samples on a seek).
    head: AtomicUsize,
    pushed: AtomicU64,
    popped: AtomicU64,
}

impl Ring {
    /// A ring holding at least `frames` frames of `channels` samples,
    /// rounded up to a power of two.
    #[must_use]
    pub fn with_capacity(frames: usize, channels: usize) -> Self {
        let frames = frames.max(1);
        let channels = channels.max(1);
        let wanted = frames.saturating_mul(channels).max(1);
        let capacity = wanted.next_power_of_two();
        Self {
            buffer: vec![0.0; capacity],
            mask: capacity - 1,
            frame: channels,
            tail: AtomicUsize::new(0),
            head: AtomicUsize::new(0),
            pushed: AtomicU64::new(0),
            popped: AtomicU64::new(0),
        }
    }

    /// Writes as much of `samples` as fits (whole frames only), returning
    /// how many samples were accepted. The rest is the caller's to count.
    pub fn push(&self, samples: &[f32]) -> usize {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let room = self.buffer.len() - tail.wrapping_sub(head);
        let accept = (room.min(samples.len()) / self.frame) * self.frame;
        let mut done = 0;
        while done < accept {
            let at = (tail + done) & self.mask;
            let chunk = (self.buffer.len() - at).min(accept - done);
            // SAFETY: this producer is the buffer's only writer; the range
            // `at..at+chunk` is in bounds, and no consumer reads these
            // indices until the release store below publishes them.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    samples.as_ptr().add(done),
                    self.buffer.as_ptr().cast_mut().add(at),
                    chunk,
                );
            }
            done += chunk;
        }
        self.tail.store(tail + done, Ordering::Release);
        self.pushed.fetch_add(done as u64, Ordering::Relaxed);
        done
    }

    /// Reads up to `out.len()` samples (whole frames), returning how many
    /// were there. Short reads are the callback's underrun signal.
    pub fn pop(&self, out: &mut [f32]) -> usize {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let readable = ((tail.wrapping_sub(head)) / self.frame) * self.frame;
        let read = readable.min((out.len() / self.frame) * self.frame);
        let mut done = 0;
        while done < read {
            let at = (head + done) & self.mask;
            let chunk = (self.buffer.len() - at).min(read - done);
            // SAFETY: consumer-exclusive range; the producer's release
            // store published these samples before we acquired `tail`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.buffer.as_ptr().add(at),
                    out.as_mut_ptr().add(done),
                    chunk,
                );
            }
            done += chunk;
        }
        self.head.store(head + done, Ordering::Release);
        self.popped.fetch_add(done as u64, Ordering::Relaxed);
        done
    }

    /// Drops everything buffered (a seek): the consumer jumps to the
    /// producer's position, and both totals jump together so the clock's
    /// arithmetic is undisturbed (its anchors are reset by the caller).
    pub fn discard_all(&self) {
        let tail = self.tail.load(Ordering::Relaxed);
        self.head.store(tail, Ordering::Release);
        let pushed = self.pushed.load(Ordering::Relaxed);
        self.popped.store(pushed, Ordering::Relaxed);
    }

    /// Samples currently buffered.
    #[must_use]
    pub fn available(&self) -> usize {
        self.tail
            .load(Ordering::Relaxed)
            .wrapping_sub(self.head.load(Ordering::Relaxed))
    }

    /// Every sample ever accepted (the producer's timeline position).
    #[must_use]
    pub fn pushed_total(&self) -> u64 {
        self.pushed.load(Ordering::Relaxed)
    }

    /// Every sample ever consumed (the callback's timeline position).
    #[must_use]
    pub fn popped_total(&self) -> u64 {
        self.popped.load(Ordering::Relaxed)
    }
}

/// Which clock is driving, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// No clock anchored: nothing decoded yet, or a seek in flight.
    None,
    /// Audio samples consumed from the ring.
    Audio,
    /// Video frames against wall time (no audio track).
    Video,
}

/// One time-stretched audio chunk pushed into the ring: output samples
/// from `out_pos` onward carry media time `pts` in `timescale`, advancing
/// at `speed` media seconds per output second. The ring can hold chunks
/// stretched at different speeds during a catch-up, so the clock keeps
/// the anchors queued and picks the one covering the consumed position.
#[derive(Clone, Copy)]
struct AudioAnchor {
    out_pos: u64,
    pts: i64,
    timescale: u32,
    sample_rate: u32,
    channels: u32,
    speed: f32,
}

#[derive(Clone)]
struct State {
    mode: Mode,
    /// Audio anchors, oldest first. `out_pos` is in interleaved samples.
    audio: VecDeque<AudioAnchor>,
    /// Video: the last anchored frame's presentation time and timescale,
    /// and when it was anchored.
    video_anchor_pts: i64,
    video_timescale: u32,
    video_anchor_at: Option<Instant>,
    /// Playback speed for the video-only wall clock (the audio clock
    /// carries each chunk's speed in its anchor).
    speed: f32,
    /// Broadcast-milliseconds offset: `ticks_to_ms(pts) + offset` is the
    /// position the daemon understands. Zero until a seek's
    /// `StreamStarted` anchors it; a live lane reports `Live` instead.
    offset_ms: i64,
    /// Whether a seek has anchored the offset (distinguishes "offset 0 by
    /// anchor" from "never anchored").
    anchored: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            mode: Mode::None,
            audio: VecDeque::new(),
            video_anchor_pts: 0,
            video_timescale: 0,
            video_anchor_at: None,
            speed: 1.0,
            offset_ms: 0,
            anchored: false,
        }
    }
}

/// The playhead estimate shared by the decode thread (writer), the audio
/// callback (reader, via the ring) and the UI thread (position queries).
pub struct Clock {
    state: Mutex<State>,
}

impl Clock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Appends an audio anchor for a chunk the decode thread is about to
    /// push at ring sample position `out_pos`.
    #[allow(clippy::too_many_arguments, reason = "one ring chunk's timeline tuple")]
    pub fn push_audio_anchor(
        &self,
        pts: i64,
        out_pos: u64,
        timescale: u32,
        sample_rate: u32,
        channels: u32,
        speed: f32,
    ) {
        let mut state = self.lock();
        if state.mode != Mode::Audio {
            state.audio.clear();
        }
        state.mode = Mode::Audio;
        state.audio.push_back(AudioAnchor {
            out_pos,
            pts,
            timescale,
            sample_rate,
            channels,
            speed: sanitize_speed(speed),
        });
        // A ring's worth of history is plenty; the consumed anchor is
        // trimmed in `now_ticks` well before this.
        while state.audio.len() > 4096 {
            state.audio.pop_front();
        }
        drop(state);
    }

    /// Sets the tempo used by the video-only wall clock.
    pub fn set_speed(&self, speed: f32) {
        self.lock().speed = sanitize_speed(speed);
    }

    /// Anchors the video clock at a decoded frame.
    pub fn set_video_anchor(&self, pts: i64, timescale: u32) {
        let mut state = self.lock();
        state.mode = Mode::Video;
        state.video_anchor_pts = pts;
        state.video_timescale = timescale;
        state.video_anchor_at = Some(Instant::now());
    }

    /// Anchors the broadcast offset from a seek's `StreamStarted`: the
    /// keyframe it named, in the video track's ticks, is at `start_pts_ms`.
    pub fn anchor_offset(&self, keyframe_pts: i64, video_timescale: u32, start_pts_ms: u64) {
        let mut state = self.lock();
        state.offset_ms = i64::try_from(start_pts_ms).unwrap_or(i64::MAX)
            - ticks_to_ms(keyframe_pts, video_timescale);
        state.anchored = true;
    }

    /// Whether a seek has anchored the broadcast offset.
    #[must_use]
    pub fn anchored(&self) -> bool {
        self.lock().anchored
    }

    /// Clears the clock (a seek before its anchors land, a close).
    pub fn clear(&self) {
        *self.lock() = State::default();
    }

    /// The current playhead: `(ticks, timescale)` in the active clock's
    /// own units, or `None` before the first anchor.
    #[must_use]
    pub fn now_ticks(&self, ring: &Ring) -> Option<(i64, u32)> {
        let mut state = self.lock();
        match state.mode {
            Mode::None => None,
            Mode::Audio => {
                let popped = ring.popped_total();
                while state.audio.len() >= 2
                    && state
                        .audio
                        .get(1)
                        .is_some_and(|next| next.out_pos <= popped)
                {
                    state.audio.pop_front();
                }
                let anchor = state.audio.front()?;
                if anchor.sample_rate == 0 || anchor.timescale == 0 || anchor.channels == 0 {
                    return None;
                }
                let consumed = i128::from(popped) - i128::from(anchor.out_pos);
                let delta = consumed as f64 * f64::from(anchor.timescale) * f64::from(anchor.speed)
                    / (f64::from(anchor.sample_rate) * f64::from(anchor.channels));
                let ticks = anchor.pts as f64 + delta;
                Some((
                    i64::try_from(ticks.round() as i128).unwrap_or(if ticks < 0.0 {
                        i64::MIN
                    } else {
                        i64::MAX
                    }),
                    anchor.timescale,
                ))
            }
            Mode::Video => {
                let at = state.video_anchor_at?;
                let elapsed = at.elapsed();
                let ms = i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX);
                let advanced = (ms as f64 * f64::from(state.speed)).round() as i64;
                Some((
                    state.video_anchor_pts.saturating_add(
                        advanced.saturating_mul(i64::from(state.video_timescale)) / 1000,
                    ),
                    state.video_timescale,
                ))
            }
        }
    }

    /// The playhead in broadcast milliseconds, when a seek has anchored
    /// the offset. `None` on a live lane never sought (report `Live`).
    #[must_use]
    pub fn broadcast_ms(&self, ring: &Ring) -> Option<i64> {
        let (ticks, timescale) = self.now_ticks(ring)?;
        let state = self.lock();
        state
            .anchored
            .then(|| ticks_to_ms(ticks, timescale).saturating_add(state.offset_ms))
    }

    /// The active clock's mode.
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.lock().mode
    }
}

const fn sanitize_speed(speed: f32) -> f32 {
    if speed.is_finite() {
        speed.clamp(0.25, 4.0)
    } else {
        1.0
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_round_trips_and_wraps() {
        let ring = Ring::with_capacity(4, 2); // 8 samples
        let data: Vec<f32> = (0..10i16).map(f32::from).collect();
        assert_eq!(ring.push(&data), 8, "whole frames only, up to capacity");
        let mut out = [0.0f32; 4];
        assert_eq!(ring.pop(&mut out), 4);
        assert_eq!(out, [0.0, 1.0, 2.0, 3.0]);
        assert_eq!(ring.push(&data[8..]), 2);
        let mut rest = [0.0f32; 8];
        assert_eq!(ring.pop(&mut rest), 6);
        assert_eq!(&rest[..6], &[4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
        assert_eq!(ring.pop(&mut rest), 0);
        assert_eq!(ring.pushed_total(), 10);
        assert_eq!(ring.popped_total(), 10);
    }

    #[test]
    fn ring_discards_to_the_producers_position() {
        let ring = Ring::with_capacity(16, 1);
        assert_eq!(ring.push(&[1.0, 2.0, 3.0, 4.0]), 4);
        ring.discard_all();
        assert_eq!(ring.available(), 0);
        assert_eq!(ring.pushed_total(), 4);
        assert_eq!(ring.popped_total(), 4);
        assert_eq!(ring.push(&[9.0]), 1);
        let mut out = [0.0f32; 1];
        assert_eq!(ring.pop(&mut out), 1);
        assert_eq!(out, [9.0]);
    }

    #[test]
    fn the_audio_clock_counts_consumed_samples() {
        let ring = Ring::with_capacity(48_000, 1);
        let clock = Clock::new();
        assert_eq!(clock.now_ticks(&ring), None);
        // 90 kHz track, 48 kHz mono device: 2 ticks per sample.
        clock.push_audio_anchor(90_000, 0, 90_000, 48_000, 1, 1.0);
        assert_eq!(clock.now_ticks(&ring), Some((90_000, 90_000)));
        // Play one second of samples: the playhead advances two seconds
        // of ticks... no — one second of samples at 48 kHz is 90_000
        // ticks at 90 kHz. Push and consume exactly that.
        let second = vec![0.0f32; 48_000];
        assert_eq!(ring.push(&second), 48_000);
        let mut played = vec![0.0f32; 48_000];
        assert_eq!(ring.pop(&mut played), 48_000);
        assert_eq!(clock.now_ticks(&ring), Some((180_000, 90_000)));
        // An underrun (nothing to pop) freezes the clock.
        assert_eq!(ring.pop(&mut played), 0);
        assert_eq!(clock.now_ticks(&ring), Some((180_000, 90_000)));
    }

    #[test]
    fn a_stereo_audio_clock_counts_frames_not_samples() {
        let ring = Ring::with_capacity(48_000, 2);
        let clock = Clock::new();
        clock.push_audio_anchor(90_000, 0, 90_000, 48_000, 2, 1.0);
        // One second of stereo samples is 96_000 values, still 90_000 ticks.
        let second = vec![0.0f32; 96_000];
        assert_eq!(ring.push(&second), 96_000);
        let mut played = vec![0.0f32; 96_000];
        assert_eq!(ring.pop(&mut played), 96_000);
        assert_eq!(clock.now_ticks(&ring), Some((180_000, 90_000)));
    }

    #[test]
    fn the_offset_anchors_broadcast_milliseconds() {
        let ring = Ring::with_capacity(16, 1);
        let clock = Clock::new();
        clock.set_video_anchor(90_000, 90_000);
        assert_eq!(clock.broadcast_ms(&ring), None, "unanchored reports Live");
        // The keyframe at tick 90_000 (1 s) is broadcast ms 61_000.
        clock.anchor_offset(90_000, 90_000, 61_000);
        let now = clock.broadcast_ms(&ring).expect("anchored");
        assert!(
            (60_000..=62_000).contains(&now),
            "near the anchor, got {now}"
        );
    }
}

// ------------------------------------------------------- decode thread

use std::sync::Arc;
use std::thread::JoinHandle;

use cpal::traits::DeviceTrait;
use cpal::traits::HostTrait;
use cpal::traits::StreamTrait;
use siphon_shared::riffle::Class;
use siphon_shared::riffle::StreamConfig;
use siphon_shared::riffle::StreamKey;

use super::PlayerCmd;
use super::Stats;
use super::linux::AudioDecoder;
use super::linux::Frame;
use super::linux::HwDevice;
use super::linux::SlotFrame;
use super::linux::VideoDecoder;
use super::linux::VideoSlot;
use super::tap::AudioTap;
use super::tap::push_capture;
use super::tempo::TempoStretcher;
use crate::media::FeedMsg;
use crate::media::Packet;

/// The decode thread's counters (see `Stats` for what the window sees).
struct Counters {
    video_frames: AtomicU64,
    video_dropped_late: AtomicU64,
    video_dropped_seek: AtomicU64,
    audio_packets: AtomicU64,
    audio_samples_dropped: AtomicU64,
    underruns: AtomicU64,
    resyncs: AtomicU64,
    /// Per-stream mixer routing, gain (linear, 0-4) and balance pan
    /// (-1..1), atomic so the audio callback reads them without locking.
    audible: AtomicBool,
    gain: AtomicU32,
    pan: AtomicU32,
    /// Pts (broadcast ms) of the last frame put to the slot: the true
    /// consumed position reported to the daemon for flow control.
    /// `i64::MIN` until the first put.
    last_put_pts: AtomicI64,
    /// The video config's broadcast-timeline origin (see
    /// `VideoConfig::origin_ms`), added to container pts when
    /// reporting (unless a seek already anchored the clock to
    /// broadcast ms, in which case put pts are already broadcast).
    video_origin_ms: AtomicI64,
}

impl Default for Counters {
    fn default() -> Self {
        Self {
            video_frames: AtomicU64::new(0),
            video_dropped_late: AtomicU64::new(0),
            video_dropped_seek: AtomicU64::new(0),
            audio_packets: AtomicU64::new(0),
            audio_samples_dropped: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            resyncs: AtomicU64::new(0),
            audible: AtomicBool::new(true),
            gain: AtomicU32::new(1.0f32.to_bits()),
            pan: AtomicU32::new(0.0f32.to_bits()),
            last_put_pts: AtomicI64::new(i64::MIN),
            video_origin_ms: AtomicI64::new(0),
        }
    }
}

impl Counters {
    fn snapshot(&self) -> Stats {
        Stats {
            video_frames: self.video_frames.load(Ordering::Relaxed),
            video_presented: 0,
            video_dropped_late: self.video_dropped_late.load(Ordering::Relaxed),
            video_dropped_seek: self.video_dropped_seek.load(Ordering::Relaxed),
            audio_packets: self.audio_packets.load(Ordering::Relaxed),
            audio_samples_dropped: self.audio_samples_dropped.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            resyncs: self.resyncs.load(Ordering::Relaxed),
        }
    }
}

/// One watched lane's player: a decode thread fed by `feed`, presenting
/// into `slot` and sounding through the output device. The UI thread
/// drives it with [`Player::seek`]/[`Player::close`] and reads
/// [`Player::position`] for its `StreamPlayback` heartbeat.
pub struct Player {
    cmd: Option<kanal::Sender<PlayerCmd>>,
    thread: Option<JoinHandle<()>>,
    /// The feed-forwarder thread (see `start`): stopped and joined in
    /// `close`. Each player owns its feed channel outright (registered
    /// per stream by the app), so there is no receiver to hand back.
    feed_thread: Option<JoinHandle<()>>,
    feed_stop: Arc<AtomicBool>,
    slot: Arc<VideoSlot>,
    clock: Arc<Clock>,
    ring: Arc<Ring>,
    counters: Arc<Counters>,
    error: Arc<Mutex<Option<String>>>,
    tap: Arc<AudioTap>,
    /// Last audibility routed to the decode thread; makes repeated
    /// per-tick mixer updates cheap and keeps the bounded cmd channel
    /// from filling with duplicates.
    audible: AtomicBool,
    gain: AtomicU32,
    pan: AtomicU32,
}

impl Player {
    /// Starts decoding `key`'s stream off `feed` (the connection's packet
    /// feed). The lane number its packets carry is learned from its first
    /// configuration message.
    ///
    /// Audio output is opened here: if the machine has none the player
    /// still runs video-only (the failure is recorded in
    /// [`Player::error`]), because a silent picture beats no picture.
    ///
    /// # Errors
    ///
    /// The decode thread itself could not spawn. (No hardware decode is
    /// not an error here — `probe` is where that is decided.)
    pub fn start(
        feed: kanal::Receiver<FeedMsg>,
        key: StreamKey,
        device: Arc<HwDevice>,
        audible: bool,
    ) -> eros::Result<Self> {
        let counters = Arc::new(Counters::default());
        counters.audible.store(audible, Ordering::Relaxed);
        let clock = Arc::new(Clock::new());
        let slot = Arc::new(VideoSlot::new());
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        // The output device's spec sizes the ring and gives the
        // resampler its target. The ring holds sixteen seconds: the
        // daemon may burst a full buffer ahead (10 s) at lane open, and
        // the decode thread works through that burst faster than
        // realtime — a two-second ring dropped the overflow as missing
        // audio (measured: ~118k samples at every 1080p60 open). Depth
        // costs only memory; the clock anchors per pushed frame, so a
        // deep ring adds no latency to the first samples. The stream
        // itself is opened on the decode thread (`cpal::Stream` is not
        // `Send`), against this spec. No device still gets a player:
        // the failure is recorded and the lane runs video-only silent.
        // Every wall player builds its output stream and decodes audio
        // even while mixer-muted: the callback consumes the ring and
        // emits silence (ramped to zero), so the audio clock stays
        // real-time and mute/unmute is a gain change, not a transport
        // restart (no dropped video frames, sync groups still measure
        // the stream, and unmute resumes at the live point).
        let (spec, ring) = match audio_spec() {
            Ok(spec) => {
                let ring = Arc::new(Ring::with_capacity(
                    usize::try_from(spec.sample_rate).unwrap_or(48_000) * 16,
                    usize::from(spec.channels),
                ));
                (Some(spec), ring)
            }
            Err(failure) => {
                *error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(format!("{failure}"));
                (None, Arc::new(Ring::with_capacity(96_000, 2)))
            }
        };

        let tap = Arc::new(AudioTap::new(spec.map_or(48_000, |spec| spec.sample_rate)));

        let (cmd_tx, cmd_rx) = kanal::bounded(8);
        // One blocking inbox for both sources (see `InMsg`): the feed and
        // command channels are forwarded onto it by parked threads, so
        // the runner never busy-waits.
        let (inbox_tx, inbox_rx) = kanal::bounded(256);
        let feed_fwd = inbox_tx.clone();
        let feed_stop = Arc::new(AtomicBool::new(false));
        let feed_thread = {
            let stop = Arc::clone(&feed_stop);
            std::thread::Builder::new()
                .name("siphon-feed-fwd".to_owned())
                .spawn(move || {
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        match feed.recv_timeout(Duration::from_millis(50)) {
                            Ok(msg) => {
                                if feed_fwd.send(InMsg::Feed(msg)).is_err() {
                                    break;
                                }
                            }
                            Err(kanal::ReceiveErrorTimeout::Timeout) => {}
                            Err(
                                kanal::ReceiveErrorTimeout::Closed
                                | kanal::ReceiveErrorTimeout::SendClosed,
                            ) => break,
                        }
                    }
                })
                .ok()
        };
        let cmd_fwd = inbox_tx;
        let _ = std::thread::Builder::new()
            .name("siphon-cmd-fwd".to_owned())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    if cmd_fwd.send(InMsg::Cmd(cmd)).is_err() {
                        break;
                    }
                }
            });
        let runner = Runner {
            inbox: inbox_rx,
            key,
            bound_lane: None,
            device,
            slot: Arc::clone(&slot),
            clock: Arc::clone(&clock),
            ring: Arc::clone(&ring),
            counters: Arc::clone(&counters),
            error: Arc::clone(&error),
            audio_spec: spec,
            video: None,
            audio: None,
            config: None,
            discard_before_ms: i64::MIN,
            pending_anchor_ms: None,
            pending: VecDeque::new(),
            deferred: VecDeque::new(),
            tap: Arc::clone(&tap),
            tempo: None,
            tempo_out: Vec::with_capacity(8192),
            speed: 1.0,
        };
        let thread = std::thread::Builder::new()
            .name("siphon-decode".to_owned())
            .spawn(move || runner.run())
            .map_err(|failure| eros::error!("spawn the decode thread: {failure}"))?;
        Ok(Self {
            cmd: Some(cmd_tx),
            thread: Some(thread),
            feed_thread,
            feed_stop,
            slot,
            clock,
            ring,
            counters,
            error,
            tap,
            audible: AtomicBool::new(audible),
            gain: AtomicU32::new(1.0f32.to_bits()),
            pan: AtomicU32::new(0.0f32.to_bits()),
        })
    }

    /// Seeks: `target_ms` is the user's target (broadcast ms, for the
    /// discard), `start_pts_ms` where the daemon actually started.
    pub fn seek(&self, target_ms: u64, start_pts_ms: u64) {
        if let Some(tx) = &self.cmd {
            let _ = tx.try_send(PlayerCmd::Seek {
                target_ms,
                start_pts_ms,
            });
        }
    }

    /// Sets whether this wall player's audio is routed to the output.
    pub fn set_audible(&self, audible: bool) {
        if self.audible.swap(audible, Ordering::Relaxed) != audible
            && let Some(tx) = &self.cmd
        {
            let _ = tx.try_send(PlayerCmd::Audible(audible));
        }
    }

    /// Per-stream mixer gain (linear 0..4; 1.0 is unity).
    pub fn set_gain(&self, gain: f32) {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 4.0)
        } else {
            1.0
        };
        let bits = gain.to_bits();
        if self.gain.swap(bits, Ordering::Relaxed) != bits
            && let Some(tx) = &self.cmd
        {
            let _ = tx.try_send(PlayerCmd::Gain(gain));
        }
    }

    /// Per-stream mixer pan/balance (-1 left .. 0 center .. 1 right).
    pub fn set_pan(&self, pan: f32) {
        let pan = if pan.is_finite() {
            pan.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let bits = pan.to_bits();
        if self.pan.swap(bits, Ordering::Relaxed) != bits
            && let Some(tx) = &self.cmd
        {
            let _ = tx.try_send(PlayerCmd::Pan(pan));
        }
    }

    /// Shared output tap and sync-delay handle for group audio sync.
    #[must_use]
    pub fn tap(&self) -> Arc<AudioTap> {
        Arc::clone(&self.tap)
    }

    /// Sets the playback tempo (catch-up): 1.0 normal, above 1.0 speeds up
    /// with WSOLA audio stretching.
    pub fn set_speed(&self, speed: f32) {
        if let Some(tx) = &self.cmd {
            let _ = tx.try_send(PlayerCmd::SetSpeed(speed));
        }
    }

    /// Stops the decode thread and drops the audio stream with it.
    /// Also stops and joins the feed forwarder.
    pub fn close(&mut self) {
        if let Some(tx) = &self.cmd {
            let _ = tx.try_send(PlayerCmd::Close);
        }
        self.feed_stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.feed_thread.take() {
            let _ = thread.join();
        }
    }

    /// The playhead in broadcast milliseconds, when a seek has anchored
    /// it. `None` on a live lane (the heartbeat reports `Live`).
    #[must_use]
    pub fn position(&self) -> Option<i64> {
        self.clock.broadcast_ms(&self.ring)
    }

    /// The last decode/audio failure, for the Watch tab to show.
    #[must_use]
    pub fn error(&self) -> Option<String> {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The decode counters so far, presented filled in from the slot
    /// (the renderer owns that count; the decode thread's snapshot
    /// leaves it zero).
    #[must_use]
    pub fn stats(&self) -> Stats {
        let mut stats = self.counters.snapshot();
        stats.video_presented = self.slot.presented_count();
        stats
    }

    /// Whether the decode thread has ended (its feed closed, or it was
    /// stopped). The window's watch tick uses it to notice a dead lane.
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// The slot the renderer presents from.
    pub const fn slot(&self) -> &Arc<VideoSlot> {
        &self.slot
    }

    /// Broadcast-ms pts of the last frame this player put to its
    /// slot: the consumed position the daemon's flow control should
    /// pace against (a muted lane that never reports leaves the
    /// daemon estimating from wall time alone, measured as
    /// producer pause/supersede cycles at segment cadence).
    /// `None` until the first put.
    #[must_use]
    pub fn last_put_pts(&self) -> Option<u64> {
        match self.counters.last_put_pts.load(Ordering::Relaxed) {
            i64::MIN => None,
            pts => u64::try_from(pts).ok(),
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.close();
    }
}

/// The output device's shape: channels and rate the resampler targets.
#[derive(Clone, Copy)]
struct AudioSpec {
    channels: u16,
    sample_rate: u32,
}

/// Queries the default output device's shape: an f32 config at its
/// default rate and channel count. The device itself is dropped here —
/// the stream is opened on the decode thread against this spec.
fn audio_spec() -> eros::Result<AudioSpec> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| eros::error!("no audio output device"))?;
    let supported = device
        .default_output_config()
        .map_err(|failure| eros::error!("audio output config: {failure}"))?;
    if supported.sample_format() != cpal::SampleFormat::F32 {
        eros::bail!(
            "audio output is {:?}, not f32 — this build resamples to f32 only",
            supported.sample_format()
        );
    }
    Ok(AudioSpec {
        channels: supported.channels(),
        sample_rate: supported.sample_rate().0,
    })
}

/// Builds the output stream at `spec`, pulling from `ring`
/// (the callback owns clones; silence fills an underrun and freezes the
/// clock by not counting it — see `Clock`). The stream is left paused:
/// the decode loop starts it once the first samples exist, so an empty
/// ring waiting on the lane open is not counted as underruns. Called on
/// the decode thread: `cpal::Stream` is not `Send` and must live where
/// it was created.
fn build_stream(
    spec: AudioSpec,
    ring: &Arc<Ring>,
    counters: &Arc<Counters>,
    tap: &Arc<AudioTap>,
) -> eros::Result<cpal::Stream> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| eros::error!("no audio output device"))?;
    let config = cpal::StreamConfig {
        channels: spec.channels,
        sample_rate: cpal::SampleRate(spec.sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };
    let ring = Arc::clone(ring);
    let counters = Arc::clone(counters);
    let tap = Arc::clone(tap);
    let channels = usize::from(spec.channels);
    let mut last_gain = if counters.audible.load(Ordering::Relaxed) {
        1.0f32
    } else {
        0.0f32
    };
    let mut last_pan = 0.0f32;
    let stream = device
        .build_output_stream(
            &config,
            move |data: &mut [f32], _info: &cpal::OutputCallbackInfo| {
                if tap.delay_active() {
                    data.fill(0.0);
                    return;
                }
                let read = ring.pop(data);
                let frames = read / channels;
                let decimate = tap.decimate();
                let mut capture = if tap.is_capturing() {
                    Some(tap.lock_state())
                } else {
                    None
                };
                if frames > 0 {
                    let target_gain = if counters.audible.load(Ordering::Relaxed) {
                        f32::from_bits(counters.gain.load(Ordering::Relaxed))
                    } else {
                        0.0
                    };
                    let target_pan = f32::from_bits(counters.pan.load(Ordering::Relaxed));
                    let gain_step = (target_gain - last_gain) / frames as f32;
                    let pan_step = (target_pan - last_pan) / frames as f32;
                    for (index, frame) in data[..frames * channels]
                        .chunks_exact_mut(channels)
                        .enumerate()
                    {
                        if let Some(state) = capture.as_mut()
                            && state.active
                        {
                            let mono = frame.iter().sum::<f32>() / channels as f32;
                            push_capture(state, mono, decimate);
                        }
                        let at = (index + 1) as f32;
                        let gain = gain_step.mul_add(at, last_gain);
                        let pan = pan_step.mul_add(at, last_pan).clamp(-1.0, 1.0);
                        if channels == 2 {
                            let (left, right) = if pan >= 0.0 {
                                (1.0 - pan, 1.0)
                            } else {
                                (1.0, 1.0 + pan)
                            };
                            frame[0] *= gain * left;
                            frame[1] *= gain * right;
                        } else {
                            for sample in frame.iter_mut() {
                                *sample *= gain;
                            }
                        }
                    }
                    last_gain = target_gain;
                    last_pan = target_pan;
                }
                if capture.as_ref().is_some_and(|state| !state.active) {
                    drop(capture);
                    tap.mark_capture_done();
                } else {
                    drop(capture);
                }
                for sample in &mut data[read..] {
                    *sample = 0.0;
                }
                if read < data.len() {
                    counters.underruns.fetch_add(1, Ordering::Relaxed);
                }
            },
            move |failure| {
                tracing::warn!(target: "media", "audio output: {failure}");
            },
            None,
        )
        .map_err(|failure| eros::error!("audio stream: {failure}"))?;
    Ok(stream)
}

/// What the decode thread wakes for: a feed message or a command,
/// merged onto one blocking inbox (see `Player::start` — a timed wait
/// on either channel alone busy-yields a core in kanal's backoff).
enum InMsg {
    Feed(FeedMsg),
    Cmd(PlayerCmd),
}

/// The decode thread's state and loop. One lane, one thread.
struct Runner {
    inbox: kanal::Receiver<InMsg>,
    /// The stream being played (packets name only its lane number).
    key: StreamKey,
    /// The lane number that stream's packets carry, learned from its
    /// first configuration message.
    bound_lane: Option<u16>,
    device: Arc<HwDevice>,
    slot: Arc<VideoSlot>,
    clock: Arc<Clock>,
    ring: Arc<Ring>,
    counters: Arc<Counters>,
    tap: Arc<AudioTap>,
    error: Arc<Mutex<Option<String>>>,
    audio_spec: Option<AudioSpec>,
    video: Option<VideoDecoder>,
    audio: Option<AudioDecoder>,
    /// The last configuration seen, to reopen from after an error.
    config: Option<StreamConfig>,
    /// Discard decoded video before this broadcast-ms position (a seek).
    discard_before_ms: i64,
    /// A seek's start, to anchor the clock offset on the next frame.
    pending_anchor_ms: Option<u64>,
    /// Decoded frames waiting for the audio clock to reach them, in
    /// pts order. Putting frames as decoded presents each producer
    /// batch seconds early and then freezes; holding them here paces
    /// presentation to the clock without sleeping the thread that
    /// must decode the audio the clock runs on. Flushed by
    /// `flush_pending` on every packet into the slot queue, which
    /// the renderer pops at draw rate.
    pending: VecDeque<SlotFrame>,
    /// Video packets held back because `pending` is at
    /// [`DEFER_BOUND`]: compressed packets pin no decoder surfaces,
    /// so deferring them (instead of sleeping this thread in a
    /// bound-wait, or decoding ahead and evicting slot frames) lets
    /// the audio packets behind them decode first — the thread is
    /// the only audio decoder, and FIFO order starved the ring
    /// whenever a segment burst arrived video-first (measured:
    /// underrun spikes with the thread asleep in the wait or racing
    /// video batches). Drained one per loop pass once `pending`
    /// drops below the bound.
    deferred: VecDeque<Packet>,
    /// Real-time WSOLA tempo stretcher feeding the audio ring, and its
    /// reusable output scratch. `None` until an audio track is opened.
    tempo: Option<TempoStretcher>,
    tempo_out: Vec<f32>,
    /// Current playback tempo; 1.0 unless catch-up is active.
    speed: f32,
}

/// Held decoded frames at which new video packets stop decoding
/// until `flush_pending` puts some. Sized with the slot queue (56)
/// and the mapped frame against the 128-surface pool, leaving the
/// decoder's reorder buffer its share (see `SLOT_BOUND`).
const DEFER_BOUND: usize = 24;

impl Runner {
    fn run(mut self) {
        // The output stream lives here, on this thread, for the thread's
        // life (dropping it stops the output). It is built even for a
        // player that starts mixer-muted: the callback consumes the ring
        // and emits silence, keeping the audio clock and video pacer
        // running so mute/unmute stays in real time.
        let stream = match self.audio_spec {
            Some(spec) => match build_stream(spec, &self.ring, &self.counters, &self.tap) {
                Ok(stream) => Some(stream),
                Err(failure) => {
                    self.note_error(format!("{failure}"));
                    None
                }
            },
            None => None,
        };
        // The stream starts on the first produced samples and pauses on a
        // seek: an empty ring before either is waiting, not an underrun.
        let mut stream_started = false;
        // Audio has priority: inbox messages are drained without
        // blocking first (audio decodes at once; video past
        // `DEFER_BOUND` defers — see the field). Held-back video
        // drains BEFORE the inbox whenever `pending` is below the
        // bound: behind a never-empty inbox it would starve and its
        // frames age past the late window (measured: late drops
        // after the lane-open freeze). The inversion is bounded —
        // at most one deferred decode ahead of the next audio
        // packet, and only while below the bound. The blocking
        // receive is the last resort; `try_recv` first also keeps
        // Close prompt while video is deferred.
        'outer: loop {
            if self.pending.len() < DEFER_BOUND
                && let Some(packet) = self.deferred.pop_front()
            {
                let produced_audio = self.on_packet(&packet);
                if produced_audio && !stream_started {
                    stream_started = true;
                    if let Some(out) = &stream
                        && let Err(failure) = out.play()
                    {
                        self.note_error(format!("start the audio stream: {failure}"));
                    }
                }
                continue 'outer;
            }
            match self.inbox.try_recv() {
                Ok(Some(msg)) => {
                    if !self.handle(msg, stream.as_ref(), &mut stream_started) {
                        break 'outer;
                    }
                }
                Ok(None) => {
                    if !self.pending.is_empty() {
                        // Timed flush: puts are paced by the audio
                        // clock, not by packet arrivals — audio
                        // events alone cap puts near 47/s against
                        // 60/s video, and the deferred backlog then
                        // ages into late drops (measured). Polling
                        // the clock every few ms while frames wait
                        // keeps puts at frame cadence; the sleep is
                        // the inbox-empty wait, not a busy loop.
                        std::thread::sleep(Duration::from_millis(4));
                        self.flush_pending();
                        continue 'outer;
                    }
                    match self.inbox.recv() {
                        Ok(msg) => {
                            if !self.handle(msg, stream.as_ref(), &mut stream_started) {
                                break 'outer;
                            }
                        }
                        Err(_) => break 'outer,
                    }
                }
                Err(_) => break 'outer,
            }
        }
        tracing::debug!(target: "media", channel = self.key.channel, "decode thread stopped");
    }

    /// One inbox message; `false` when the loop should stop (Close).
    fn handle(
        &mut self,
        msg: InMsg,
        stream: Option<&cpal::Stream>,
        stream_started: &mut bool,
    ) -> bool {
        match msg {
            InMsg::Cmd(PlayerCmd::SetSpeed(speed)) => {
                self.speed = if speed.is_finite() {
                    speed.clamp(0.25, 4.0)
                } else {
                    1.0
                };
                self.clock.set_speed(self.speed);
                if let Some(now) = self.clock_now_ms() {
                    let keep = if self.speed > 1.001 { 40 } else { 20 };
                    self.slot.trim_before(now.saturating_sub(keep));
                }
                tracing::debug!(target: "media", channel = self.key.channel, speed = self.speed, "playback speed");
                true
            }
            InMsg::Cmd(PlayerCmd::Gain(gain)) => {
                let gain = if gain.is_finite() {
                    gain.clamp(0.0, 4.0)
                } else {
                    1.0
                };
                self.counters.gain.store(gain.to_bits(), Ordering::Relaxed);
                tracing::debug!(target: "media", channel = self.key.channel, gain, "mixer gain");
                true
            }
            InMsg::Cmd(PlayerCmd::Pan(pan)) => {
                let pan = if pan.is_finite() {
                    pan.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                self.counters.pan.store(pan.to_bits(), Ordering::Relaxed);
                tracing::debug!(target: "media", channel = self.key.channel, pan, "mixer pan");
                true
            }
            InMsg::Cmd(PlayerCmd::Close) => false,
            InMsg::Cmd(PlayerCmd::Seek {
                target_ms,
                start_pts_ms,
            }) => {
                self.on_seek(target_ms, start_pts_ms);
                self.deferred.clear();
                if *stream_started {
                    *stream_started = false;
                    if let Some(out) = stream
                        && let Err(failure) = out.pause()
                    {
                        self.note_error(format!("pause the audio stream: {failure}"));
                    }
                }
                true
            }
            InMsg::Cmd(PlayerCmd::Audible(audible)) => {
                // Mixer routing only: the callback ramps gain to zero or
                // back without stopping ring consumption, so the audio
                // clock and video pacer never jump and unmute lands at
                // the live point.
                self.counters.audible.store(audible, Ordering::Relaxed);
                tracing::debug!(target: "media", channel = self.key.channel, audible, "audio routing");
                true
            }
            InMsg::Feed(FeedMsg::Config { lane, key, config }) => {
                if key == self.key {
                    self.bound_lane = Some(lane);
                    self.on_config(config);
                }
                true
            }
            InMsg::Feed(FeedMsg::Packet(packet)) => {
                if packet.class == Class::Video
                    && (self.pending.len() >= DEFER_BOUND || !self.deferred.is_empty())
                {
                    // FIFO within the video track: once one packet is
                    // held, every later video packet queues behind it
                    // (decoding a later packet first loses its
                    // references — measured h264 POC errors).
                    self.deferred.push_back(packet);
                } else if self.on_packet(&packet) && !*stream_started {
                    *stream_started = true;
                    if let Some(out) = stream.as_ref()
                        && let Err(failure) = out.play()
                    {
                        self.note_error(format!("start the audio stream: {failure}"));
                    }
                }
                true
            }
        }
    }

    fn note_error(&self, message: String) {
        tracing::warn!(target: "media", channel = self.key.channel, "{message}");
        *self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
    }

    fn on_config(&mut self, config: StreamConfig) {
        if let Some(video) = &config.video {
            self.counters
                .video_origin_ms
                .store(video.origin_ms, Ordering::Relaxed);
        }
        // An origin-only re-send (the producer's anchor correction,
        // alternating as discontinuities reset it) must not flush
        // the decoders: measured as a flush+resync cycle every
        // segment on TS lanes. Everything else equal: keep the
        // decoders, just take the new origin above.
        if let Some(old) = &self.config {
            let mut normalized = old.clone();
            if let Some(video) = &mut normalized.video {
                video.origin_ms = config.video.as_ref().map_or(0, |video| video.origin_ms);
            }
            if normalized == config {
                self.config = Some(config);
                return;
            }
        }
        self.config = Some(config);
        self.video = None;
        self.audio = None;
        self.clock.clear();
        self.clock.set_speed(self.speed);
        self.ring.discard_all();
        self.tempo = None;
        self.tempo_out.clear();
        self.slot.clear();
        self.pending.clear();
        self.deferred.clear();
        self.reopen_video(false);
        self.reopen_audio(false);
    }

    fn reopen_video(&mut self, after_error: bool) {
        let Some(config) = self.config.as_ref() else {
            return;
        };
        let Some(video_config) = &config.video else {
            return;
        };
        match VideoDecoder::open(video_config, &self.device) {
            Ok(decoder) => {
                self.video = Some(decoder);
                if after_error {
                    self.counters.resyncs.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(failure) => self.note_error(format!("video decoder: {failure}")),
        }
    }

    fn reopen_audio(&mut self, after_error: bool) {
        let Some(config) = self.config.as_ref() else {
            return;
        };
        let Some(audio_config) = &config.audio else {
            return;
        };
        match AudioDecoder::open(audio_config) {
            Ok(mut decoder) => {
                if let Some(spec) = self.audio_spec {
                    decoder.configure_output(spec.channels, spec.sample_rate);
                    self.tempo = Some(TempoStretcher::new(
                        spec.channels,
                        spec.sample_rate,
                        decoder.timescale,
                    ));
                }
                self.audio = Some(decoder);
                if after_error {
                    self.counters.resyncs.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(failure) => self.note_error(format!("audio decoder: {failure}")),
        }
    }

    fn on_seek(&mut self, target_ms: u64, start_pts_ms: u64) {
        self.discard_before_ms = i64::try_from(target_ms).unwrap_or(i64::MAX);
        self.pending_anchor_ms = Some(start_pts_ms);
        if let Some(video) = &mut self.video {
            video.flush();
        }
        if let Some(audio) = &mut self.audio {
            audio.flush();
        }
        self.ring.discard_all();
        self.slot.clear();
        self.pending.clear();
        self.clock.clear();
        self.clock.set_speed(self.speed);
        if let Some(tempo) = self.tempo.as_mut() {
            tempo.clear();
        }
    }

    /// The clock's playhead in broadcast ms (anchored offset applied,
    /// zero before any anchor).
    fn clock_now_ms(&self) -> Option<i64> {
        let (ticks, timescale) = self.clock.now_ticks(&self.ring)?;
        let offset = self.clock.lock().offset_ms;
        Some(ticks_to_ms(ticks, timescale).saturating_add(offset))
    }

    /// Handles one packet; `true` when it produced audio samples.
    fn on_packet(&mut self, packet: &Packet) -> bool {
        if self.bound_lane != Some(packet.lane) {
            return false;
        }
        match packet.class {
            Class::Video => {
                self.on_video(packet);
                false
            }
            Class::Audio => self.on_audio(packet),
            _ => false,
        }
    }

    fn on_video(&mut self, packet: &Packet) {
        if self.video.is_none() {
            self.reopen_video(false);
        }
        let Some(decoder) = &mut self.video else {
            return;
        };
        match decoder.push(packet) {
            Ok(frames) => {
                let timescale = decoder.timescale;
                for frame in frames {
                    self.present_video(frame, timescale);
                }
            }
            Err(failure) => {
                self.note_error(format!("video decode: {failure}"));
                self.video = None;
                self.reopen_video(true);
            }
        }
    }

    /// One decoded frame's way into the slot: seek discards, the
    /// one-second-late supersede against the audio clock, pacing to
    /// that clock, then the put.
    fn present_video(&mut self, frame: Frame, timescale: u32) {
        let pts_ticks = frame.pts();
        if let Some(start_ms) = self.pending_anchor_ms.take() {
            self.clock.anchor_offset(pts_ticks, timescale, start_ms);
        }
        let offset = self.clock.lock().offset_ms;
        let pts_ms = ticks_to_ms(pts_ticks, timescale).saturating_add(offset);
        if pts_ms < self.discard_before_ms {
            self.counters
                .video_dropped_seek
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.audio.is_some()
            && let Some(now_ms) = self.clock_now_ms()
            && pts_ms < now_ms - 1_000
        {
            let dropped = self
                .counters
                .video_dropped_late
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            if dropped <= 3 || dropped.is_multiple_of(120) {
                tracing::debug!(
                    target: "media",
                    pts_ms,
                    now_ms,
                    pts_ticks,
                    timescale,
                    "video frame dropped as late"
                );
            }
            return;
        }
        let (width, height) = (frame.width(), frame.height());
        // Anchor the wall-clock video clock ONCE (first frame after a
        // start/seek/config clear), never per frame: re-anchoring to
        // each decoded frame makes every frame instantly due, so the
        // decoder races through the buffered media faster than
        // realtime and then starves (measured on a muted 1080p60
        // tile: burst puts, then stalls for lack of data).
        if self.audio.is_none() && self.clock.mode() == Mode::None {
            self.clock.set_video_anchor(pts_ticks, timescale);
        }
        self.pending.push_back(SlotFrame {
            frame,
            pts_ms,
            width,
            height,
        });
        self.flush_pending();
    }

    /// Puts every pending frame the audio clock has reached (50 ms
    /// early, for the draw that follows) into the slot, oldest first.
    ///
    /// Without this the decode thread races through each producer
    /// batch at decoder speed and then starves until the next: the
    /// one-deep slot presents frames seconds early in a burst, then
    /// freezes — measured as slot pts frozen for seconds, then jumping
    /// ~10 s, with presented frames at a few per second while puts ran
    /// at 60/s. Holding frames here keeps the thread decoding the
    /// audio the clock runs on: every packet flushes again after its
    /// anchor moves.
    ///
    /// The throttle lives at packet admission, not here: the run
    /// loop defers video packets while `pending` is at
    /// [`DEFER_BOUND`]. Earlier throttles slept this thread in a
    /// bound-wait (measured: the wait starved the audio decoding it
    /// waited for — underruns climbing past 100 at lane open, and a
    /// ~10 s covered-wait freeze until the ring drained) or raced
    /// the burst into the slot (measured: a ~1350-frame cumulative
    /// presented gap against the 40-deep queue). Holding compressed
    /// packets costs no surfaces; held frames here pin them, and the
    /// admission bound keeps the total (pending + slot + mapped)
    /// inside the pool. This flush only puts clock-due frames and
    /// never sleeps.
    ///
    /// Every due frame is put: due-ness accumulates at the clock's
    /// realtime pace, so a call puts the frame or two that just came
    /// due (measured: capping at one put per audio packet throttled
    /// puts to ~47/s against 60/s video, and the deferred backlog
    /// aged into late drops). After a supply gap the clock does not
    /// jump (it froze with consumption), so the due backlog is
    /// bounded by what `pending` held across the gap.
    fn flush_pending(&mut self) {
        // Video-only streams (no audio track) put everything; streams
        // with audio pace off the audio clock (audio output stays
        // consumed even while mixer-muted).
        let force_all = self.audio.is_none();
        while let Some(front_pts) = self.pending.front().map(|frame| frame.pts_ms) {
            let now_ms = self.clock_now_ms();
            let due =
                force_all || now_ms.is_some_and(|now_ms| front_pts <= now_ms.saturating_add(50));
            if !due {
                break;
            }
            let frame = self
                .pending
                .pop_front()
                .expect("the front was just borrowed");
            // While speeding up, frames can become due faster than the
            // display draws; keep only frames close to the audio clock so
            // the slot does not hold a backlog the display would have to
            // play through at 1x after catch-up ends.
            if !force_all
                && self.speed > 1.001
                && now_ms.is_some_and(|now_ms| frame.pts_ms < now_ms.saturating_sub(40))
            {
                continue;
            }
            // Report in broadcast ms: frame pts are container-based
            // unless a seek anchored the clock (then they already
            // carry the broadcast offset — see `present_video`).
            let reported_pts = if self.clock.lock().anchored {
                frame.pts_ms
            } else {
                frame
                    .pts_ms
                    .saturating_add(self.counters.video_origin_ms.load(Ordering::Relaxed))
            };
            self.counters
                .last_put_pts
                .store(reported_pts, Ordering::Relaxed);
            if !force_all
                && self.speed > 1.001
                && let Some(now_ms) = now_ms
            {
                self.slot.trim_before(now_ms.saturating_sub(40));
            }
            self.slot.put(frame);
            self.counters.video_frames.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Decodes one audio packet into the ring; `true` when it produced
    /// samples (the loop starts the output stream on the first of those).
    fn on_audio(&mut self, packet: &Packet) -> bool {
        if self.audio.is_none() {
            self.reopen_audio(false);
        }
        let Some(spec) = self.audio_spec else {
            return false;
        };
        let Some(tempo) = self.tempo.as_mut() else {
            return false;
        };
        let Some(decoder) = self.audio.as_mut() else {
            return false;
        };
        let ring = Arc::clone(&self.ring);
        let clock = Arc::clone(&self.clock);
        let counters = Arc::clone(&self.counters);
        let timescale = decoder.timescale;
        let speed = self.speed;
        let mut tempo_out = std::mem::take(&mut self.tempo_out);
        let mut produced = false;
        let mut emit = |pts: i64, samples: &[f32]| {
            if samples.is_empty() {
                return;
            }
            tempo.push(pts, samples);
            while let Some(chunk_pts) = tempo.next_chunk(speed, &mut tempo_out) {
                let before = ring.pushed_total();
                let written = ring.push(&tempo_out);
                if written < tempo_out.len() {
                    counters.audio_samples_dropped.fetch_add(
                        u64::try_from(tempo_out.len() - written).unwrap_or(0),
                        Ordering::Relaxed,
                    );
                }
                if written > 0 {
                    produced = true;
                    clock.push_audio_anchor(
                        chunk_pts,
                        before,
                        timescale,
                        spec.sample_rate,
                        u32::from(spec.channels),
                        speed,
                    );
                }
            }
        };
        let result = decoder.push(packet, &mut emit);
        self.tempo_out = tempo_out;
        match result {
            Ok(()) => {
                self.counters.audio_packets.fetch_add(1, Ordering::Relaxed);
            }
            Err(failure) => {
                self.note_error(format!("audio decode: {failure}"));
                self.audio = None;
                self.reopen_audio(true);
            }
        }
        // The anchor just moved: pending frames may be due now.
        self.flush_pending();
        produced
    }
}
