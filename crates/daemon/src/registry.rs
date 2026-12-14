//! The pipeline registry: one runtime per `(login, quality)`, the followed
//! channels with their record preference, and the watch/record lifecycle.
//!
//! A runtime exists only while it is recording or watched. Recording starts on
//! `stream-up` (or when record is toggled on), a DESCRIBE attaches the media
//! engine to an existing recording runtime, and the last viewer of a
//! non-recording runtime drops it together with the channel entry.
//!
//! The registry is a field of the app loop, so it has no handle on the reactor:
//! work that has to run after the call returns — an activation, a recording
//! that finished — goes back to that loop as a [`Job`] through its job queue.
//! Its state is behind `RefCell` because the loop calls it from `&self`
//! contexts too (a snapshot, a connection close).

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::future::poll_fn;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::rc::Rc;
use std::task::Poll;
use std::task::Waker;

use compio::buf::IoBuf as _;
use kanal::AsyncSender;
use siphon_shared::riffle::ArenaSummary;
use siphon_shared::riffle::DiskView;
use siphon_shared::riffle::DownloaderSummary;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::PipelineState;
use siphon_shared::riffle::PipelineView;
use siphon_shared::riffle::QualityRef;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::StreamDetail;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamStarted;
use siphon_shared::riffle::Update;
use tracing::Instrument;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::info_span;
use tracing::warn;

use crate::app::JobDone;
use crate::arena::ArenaSet;
use crate::bus::Bus;
use crate::disk::DiskOptions;
use crate::disk::DiskOutput;
use crate::downloader::ToDownloader;
use crate::http::Client;
use crate::media::dvr::Dvr;
use crate::media::lane::LaneConsumer;
use crate::media::wire::Container;
use crate::media::wire::SegmentSource;
use crate::metrics::DiskMetrics;
use crate::metrics::DownloaderMetrics;
use crate::metrics::StreamMetrics;
use crate::notify::Notifier;
use crate::scheduler::ConsumerRegistration;
use crate::scheduler::LiveSegment;
use crate::scheduler::StreamScheduler;
use crate::spool::ConsumerWake;
use crate::spool::Reader;
use crate::spool::WakeSet;
/// Why a channel could not be resolved into a pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResolveError(u16);

impl ResolveError {
    const NOT_FOUND: Self = Self(404);
    const UNAVAILABLE: Self = Self(503);

    const fn status(self) -> u16 {
        self.0
    }
}

use crate::variant::Unavailable;
use crate::variant::Variant;
use crate::variant::VariantKind;
use crate::variant::VariantPlaylistError;
use crate::variant::best_variant;
use crate::variant::choose_variant;
use crate::variant::resolve_variants;
use crate::variant::withheld_above;

/// Options shared by every stream the registry creates.
pub struct Options {
    pub client_id: Option<String>,
    /// The stable per-install device id for playback requests. No auth
    /// token lives here: playback rides the TV access token the app
    /// loop pushes in via `set_playback_auth`, or stays anonymous.
    pub device_id: Option<u128>,
    pub low_latency: bool,
    /// Recording settings at startup. The live values are on the registry,
    /// because the UI can change them while the daemon runs.
    pub recording: Recording,
    pub notify: Option<Notifier>,
    pub keep_runs: bool,
}
/// Where complete broadcasts go and whether the second orientation is kept.
pub struct Recording {
    pub output: Option<PathBuf>,
    /// Record both orientations of dual-format broadcasts.
    pub dual_format: bool,
}

/// Work the registry hands back to the app loop.
///
/// The registry is owned by [`App`](crate::app::App), so it cannot clone itself
/// into a task to finish something later. A call that has to resolve a channel
/// over the network, or react to a recorder ending, queues one of these instead
/// and the loop performs it on its next pass. It is the same queue the loop's
/// other background work returns through, never a channel of its own.
#[derive(Clone, Debug)]
pub enum Job {
    /// Start the recording pipeline for a wanted channel, unless it is running.
    Activate(StreamKey),
    /// Start a one-shot recording of the broadcast that is live right now.
    ActivateOnce(StreamKey),
    /// The disk recorder for this key ended, so its runtime can be released.
    Finished(StreamKey),
}

/// Everything the registry shares between streams.
pub struct Registry {
    client: Rc<Client>,
    arena: Rc<ArenaSet>,
    downloaders: AsyncSender<ToDownloader>,
    client_id: Option<String>,
    /// The current TV access token for user-bound playback, pushed by
    /// the app loop on enrollment/refresh/logout. `None` is anonymous.
    playback_token: RefCell<Option<String>>,
    /// The stable per-install device id for playback requests.
    playback_device_id: RefCell<Option<u128>>,
    low_latency: bool,
    notify: Option<Notifier>,
    keep_runs: bool,
    /// The live recording settings: the UI can change them while the daemon
    /// runs, so they are not part of the immutable options.
    recording: RefCell<Recording>,
    bus: Rc<Bus>,
    downloader_metrics: Rc<DownloaderMetrics>,
    /// Every channel the registry serves: the followed ones from config, plus
    /// any a stream request pulled in on demand.
    channels: RefCell<Vec<Channel>>,
    /// Live streams, by `(login, quality)`. At most a handful, so the scan is
    /// cheaper than hashing two strings.
    streams: RefCell<HashMap<PipelineId, Rc<StreamRuntime>>>,
    gate: Gate,
    /// Where a [`Job`] goes: the app loop's queue, drained every pass.
    jobs: kanal::Sender<Box<JobDone>>,
    /// Test-only: the next pipeline spawned serves its consumers from here
    /// instead of a playlist, so the media lane can be fed fixture segments.
    #[cfg(all(test, not(miri)))]
    fixture: RefCell<Option<kanal::AsyncReceiver<crate::scheduler::SegmentMessage>>>,
    /// Test-only: how many consumers that feed currently serves.
    #[cfg(all(test, not(miri)))]
    fixture_consumers: Rc<Cell<usize>>,
}

/// A channel row: the followed preference, the identity, and once fetched, the
/// broadcast data every quality of that channel shares.
#[derive(Clone)]
struct Channel {
    login: String,
    /// Twitch channel id: what a stream is keyed by. Known from the follow list,
    /// or learned from GQL for a channel a stream request pulled in.
    id: Option<u64>,
    /// Display name, from the follow list or GQL.
    title: Option<String>,
    /// The persisted "record when live" preference, mirrored from the config.
    record: bool,
    /// The user stopped this broadcast. Compared against the broadcast id, so a
    /// restream (a new id) is not suppressed.
    stopped: Option<NonZeroU64>,
    /// False for a channel a stream request pulled in, so it can be dropped
    /// when its last pipeline goes away.
    followed: bool,
    data: Option<Rc<ChannelData>>,
}

/// What one GQL + usher round trip learns about a live channel.
struct ChannelData {
    id: u64,
    login: String,
    title: String,
    variants: Vec<Variant>,
    broadcast_id: NonZeroU64,
    /// Renditions the master withheld from this request (entitlement,
    /// dual-format filtering, …). Empty unless the master said otherwise.
    unavailable: Vec<Unavailable>,
}

/// One pipeline's identity: the channel id and the variant, never the login.
type PipelineId = siphon_shared::riffle::PipelineId;

/// Where a lane's pipeline is right now, as scalars.
///
/// Read from the live window under one borrow; a `Segment` is never copied out,
/// because it owns a `Reader` and cloning it pins an arena slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LanePlace {
    /// End of the newest live segment, in broadcast milliseconds.
    pub position_ms: u64,
    /// The oldest position this runtime can still serve, or `0` when it is not
    /// known yet (nothing published, or the runtime is gone).
    pub window_start_ms: u64,
    /// Playlist sequence of the newest live segment, or `0`.
    pub sequence: u64,
}

/// Where a seek will actually begin: the daemon's answer, in the wire type it
/// is sent as.
///
/// The daemon is GOP-accurate and the client is precise: a start is the last
/// keyframe at or before the target, never the target itself, because trimming
/// back to the target would remove the keyframe the target needs to decode.
pub type SeekPoint = StreamStarted;

/// One running pipeline.
pub struct StreamRuntime {
    key: StreamKey,
    /// The channel's login: display, logging and the DVR's archive lookup. Not
    /// identity; `key.channel` is.
    login: String,
    title: String,
    dvr: Rc<Dvr>,
    client: Rc<Client>,
    wakes: Rc<WakeSet>,
    live_window: Rc<RefCell<Vec<LiveSegment>>>,
    /// The playlist's current `EXT-X-MAP` reader, shared with the scheduler: a
    /// seek into an fMP4 segment needs it to build a demuxer.
    init: Rc<RefCell<Option<Reader>>>,
    registration: RefCell<Option<kanal::Sender<ConsumerRegistration>>>,
    reader_wake: Rc<ConsumerWake>,
    /// What keeps this runtime alive: attached lanes and the disk recorder.
    consumers: RefCell<Consumers>,
    dvr_spawned: Cell<bool>,
    broadcast_id: NonZeroU64,
    /// `STABLE-VARIANT-ID` of the variant this runtime serves; names its
    /// recording directory.
    variant: Box<str>,
    /// That variant's kind, so the second recording can be the other
    /// orientation.
    variant_kind: VariantKind,
    metrics: Rc<StreamMetrics>,
}

/// The consumers of one pipeline. They are one value because removal is one
/// question: a runtime goes away exactly when both are gone and the channel is
/// not wanted.
#[derive(Default)]
struct Consumers {
    /// Lanes attached to this runtime across every connection.
    viewers: u32,
    /// The disk recorder while this pipeline is recording.
    recording: Option<Recorder>,
}

impl Consumers {
    const fn empty(&self) -> bool {
        self.viewers == 0 && self.recording.is_none()
    }

    const fn viewers(&self) -> u32 {
        self.viewers
    }

    const fn is_recording(&self) -> bool {
        self.recording.is_some()
    }

    const fn attach(&mut self) {
        self.viewers = self.viewers.saturating_add(1);
    }

    const fn detach(&mut self) -> u32 {
        self.viewers = self.viewers.saturating_sub(1);
        self.viewers
    }

    const fn set_viewers(&mut self, viewers: u32) {
        self.viewers = viewers;
    }

    const fn take_recording(&mut self) -> Option<Recorder> {
        self.recording.take()
    }

    fn set_recording(&mut self, recorder: Recorder) {
        self.recording = Some(recorder);
    }
}

struct Recorder {
    disk: Rc<DiskOutput>,
    metrics: Rc<DiskMetrics>,
}

impl StreamRuntime {
    fn is_recording(&self) -> bool {
        self.consumers.borrow().is_recording()
    }

    /// Everything a media lane needs to read this pipeline: the registration
    /// channel and a wake registered with the spools' wake set.
    ///
    /// `None` once the scheduler has gone, which is a pipeline that will never
    /// publish again: a lane opened on it could not be fed, so the caller has to
    /// fail the open rather than serve a lane that produces nothing.
    pub fn lane_consumer(&self) -> Option<LaneConsumer> {
        let slot = self.registration.borrow().clone()?;
        let wake = ConsumerWake::new();
        self.wakes.register(&wake);
        Some(LaneConsumer {
            slot,
            wake,
            reader_wake: Rc::clone(&self.reader_wake),
        })
    }

    fn stop(&self) {
        self.dvr.stop();
        self.reader_wake.wake();
        self.registration.borrow_mut().take();
        if let Some(recording) = self.consumers.borrow_mut().take_recording() {
            recording.disk.stop();
        }
    }

    fn ensure_dvr(&self) {
        if self.dvr_spawned.replace(true) {
            return;
        }
        crate::media::dvr::spawn(
            Rc::clone(&self.client),
            Some(self.login.clone()),
            Rc::clone(&self.dvr),
        );
    }

    /// Where this pipeline is right now: the live edge, the retained window's
    /// front, and the newest sequence. Scalars only, under one borrow.
    ///
    /// The retained window is the DVR archive's front when one has been
    /// discovered, otherwise the live playlist's oldest segment. A watch-only
    /// runtime does not spawn the DVR, so that half is usually absent.
    pub(crate) fn place(&self) -> LanePlace {
        let (position_ms, live_start_ms, sequence) = {
            let window = self.live_window.borrow();
            let first = window.first().map(|segment| segment.meta.start_ms.get());
            let last = window.last();
            (
                last.map_or(0, |segment| segment.meta.end_ms().get()),
                first,
                last.map_or(0, |segment| segment.meta.sequence),
            )
        };
        let dvr_start_ms = self.dvr.snapshot().and_then(|timeline| {
            timeline
                .segments
                .first()
                .map(|segment| segment.meta.start_ms.get())
        });
        let window_start_ms = match (dvr_start_ms, live_start_ms) {
            (Some(dvr), Some(live)) => dvr.min(live),
            (Some(dvr), None) => dvr,
            (None, live) => live.unwrap_or(0),
        };
        LanePlace {
            position_ms,
            window_start_ms,
            sequence,
        }
    }

    /// Where a seek to `target_ms` begins, GOP-aligned.
    ///
    /// `None` when this pipeline retains nothing to aim at yet, so the caller
    /// answers with the place and no start.
    pub(crate) async fn seek_point(&self, target_ms: u64) -> Option<SeekPoint> {
        // A `RefCell` borrow must not survive an await, so the window is copied
        // out first. A `Segment` is a `Reader`, which pins its slot for the
        // length of the request and nothing longer.
        let window: Vec<LiveSegment> = self.live_window.borrow().clone();
        let init = self.init.borrow().clone();
        seek_point(&window, init.as_ref(), target_ms, &self.wakes).await
    }
}

/// Where a seek begins, from the segments a pipeline retains.
///
/// The newest segment in the window is usually still being written, so only a
/// closed spool is demuxed: reading an open one would wait for the rest of the
/// download inside a request handler. The last keyframe before a segment that
/// is still arriving is a GOP-aligned start too, and the client's discard
/// covers the difference.
///
/// Segments are tried newest first, so the answer is the last keyframe at or
/// before the target in the newest segment that can be read. `trimmed` is the
/// clamp: the target predates the window, so the start is its oldest segment's
/// keyframe and the client is told it jumped.
///
/// `None` only when the window is empty, which is a pipeline that has published
/// nothing (or is parked with no readers).
pub async fn seek_point(
    window: &[LiveSegment],
    init: Option<&Reader>,
    target_ms: u64,
    wakes: &Rc<WakeSet>,
) -> Option<SeekPoint> {
    let oldest = window.first()?;
    let window_start = oldest.meta.start_ms.get();
    let trimmed = target_ms < window_start;
    let target_ms = target_ms.max(window_start);

    // The wake has to be one the pipeline publishes to, because the init spool
    // may still be filling; a closed media spool never parks, so this costs
    // nothing for the case that matters.
    let wake = ConsumerWake::new();
    wakes.register(&wake);
    let mut bytes = Vec::new();
    let mut init_bytes = Vec::new();
    for segment in window.iter().rev() {
        if segment.meta.start_ms.get() > target_ms || !segment.reader.is_closed() {
            continue;
        }
        bytes.clear();
        read_to_end(&segment.reader, &wake, &mut bytes).await;
        let Some(container) = Container::detect(&bytes) else {
            continue;
        };
        init_bytes.clear();
        let map = if container == Container::Fmp4 {
            let Some(init) = init else {
                continue;
            };
            read_to_end(init, &wake, &mut init_bytes).await;
            Some(init_bytes.as_slice())
        } else {
            None
        };
        let Ok(source) = SegmentSource::open(&bytes, map) else {
            continue;
        };
        if let Some(pts_ms) = source.seek_keyframe(segment.meta.start_ms.get(), target_ms) {
            return Some(StreamStarted {
                start_pts_ms: pts_ms,
                start_sequence: segment.meta.sequence,
                trimmed,
            });
        }
    }

    // Nothing retained could be demuxed: the window is a single segment that is
    // still arriving, or its bytes are unusable. Its start is the best answer,
    // and it is a clamp, so the client expects to jump.
    Some(StreamStarted {
        start_pts_ms: target_ms,
        start_sequence: oldest.meta.sequence,
        trimmed: true,
    })
}

/// Reads one spool to its end into `out`, reusing the buffer across segments.
async fn read_to_end(reader: &Reader, wake: &ConsumerWake, out: &mut Vec<u8>) {
    let mut reader = reader.clone();
    while let Some(view) = reader.next_view(wake).await {
        out.extend_from_slice(view.as_init());
    }
}

impl Registry {
    #[must_use]
    pub fn new(
        client: Rc<Client>,
        arena: Rc<ArenaSet>,
        downloaders: AsyncSender<ToDownloader>,
        downloader_metrics: Rc<DownloaderMetrics>,
        options: Options,
        bus: Rc<Bus>,
        jobs: kanal::Sender<Box<JobDone>>,
    ) -> Self {
        let Options {
            client_id,
            device_id,
            low_latency,
            recording,
            notify,
            keep_runs,
        } = options;
        Self {
            client,
            arena,
            downloaders,
            client_id,
            playback_token: RefCell::new(None),
            playback_device_id: RefCell::new(device_id),
            low_latency,
            notify,
            keep_runs,
            recording: RefCell::new(recording),
            bus,
            downloader_metrics,
            channels: RefCell::new(Vec::new()),
            streams: RefCell::new(HashMap::new()),
            gate: Gate::default(),
            jobs,
            #[cfg(all(test, not(miri)))]
            fixture: RefCell::new(None),
            #[cfg(all(test, not(miri)))]
            fixture_consumers: Rc::new(Cell::new(0)),
        }
    }

    /// Pushes the current TV access token (or `None` on logout/revoke):
    /// enrolled playback is user-bound under the TV client id, anything
    /// else stays anonymous under the configured web client id. The
    /// legacy web token is never used here.
    pub fn set_playback_auth(&self, token: Option<String>) {
        *self.playback_token.borrow_mut() = token;
    }

    /// Pushes the stable per-install device id once one exists.
    pub fn set_device_id(&self, device_id: u128) {
        *self.playback_device_id.borrow_mut() = Some(device_id);
    }

    /// The `(client_id, auth_token, device_id)` one playback resolve
    /// should present right now.
    fn playback_auth(&self) -> (String, Option<String>, Option<u128>) {
        let device_id = *self.playback_device_id.borrow();
        self.playback_token.borrow().clone().map_or_else(
            || {
                (
                    self.client_id
                        .clone()
                        .unwrap_or_else(|| crate::constants::DEFAULT_CLIENT_ID.to_owned()),
                    None,
                    device_id,
                )
            },
            |token| {
                (
                    crate::constants::TV_CLIENT_ID.to_owned(),
                    Some(token),
                    device_id,
                )
            },
        )
    }

    /// Test-only: the next pipeline spawned reads from `source` instead of the
    /// playlist, and reports how many consumers it is serving.
    ///
    /// This is the seam the media lane's end-to-end test uses: the registry,
    /// the app loop, the QUIC carrier and the lane are all real; only the
    /// segment source is a fixture, which is what a `--debug` run would be.
    #[cfg(all(test, not(miri)))]
    pub fn fixture_source(
        &self,
    ) -> (
        kanal::Sender<crate::scheduler::SegmentMessage>,
        Rc<Cell<usize>>,
    ) {
        let (tx, rx) = kanal::unbounded();
        *self.fixture.borrow_mut() = Some(rx.to_async());
        (tx, Rc::clone(&self.fixture_consumers))
    }

    /// Mirrors the persisted follow list onto the channel table. Called at
    /// startup and whenever the UI adds, removes or toggles a channel.
    pub fn sync_channels(&self, channels: &[siphon_shared::riffle::Channel]) {
        let mut rows = self.channels.borrow_mut();
        for row in &mut *rows {
            let Some(channel) = channels.iter().find(|c| c.login == row.login) else {
                row.followed = false;
                row.record = false;
                continue;
            };
            row.followed = true;
            row.record = channel.record;
            row.id = Some(channel.id);
            row.title = Some(
                channel
                    .display_name
                    .clone()
                    .unwrap_or_else(|| channel.login.clone()),
            );
        }
        for channel in channels {
            if rows.iter().any(|row| row.login == channel.login) {
                continue;
            }
            rows.push(Channel {
                login: channel.login.clone(),
                id: Some(channel.id),
                title: Some(
                    channel
                        .display_name
                        .clone()
                        .unwrap_or_else(|| channel.login.clone()),
                ),
                record: channel.record,
                stopped: None,
                followed: true,
                data: None,
            });
        }
    }

    /// Seeds the fetched half of a channel row, so a test can drive the
    /// lifecycle without GQL or usher.
    #[cfg(test)]
    pub fn seed_channel(
        &self,
        login: &str,
        id: u64,
        record: bool,
        variants: Vec<Variant>,
        broadcast_id: NonZeroU64,
    ) {
        self.ensure_row(login);
        self.update_row(login, |row| {
            row.id = Some(id);
            row.title = Some(login.to_owned());
            row.record = record;
            row.followed = true;
            row.data = Some(Rc::new(ChannelData {
                id,
                login: login.to_owned(),
                title: login.to_owned(),
                variants,
                broadcast_id,
                unavailable: Vec::new(),
            }));
        });
    }

    /// Performs one queued job. The app loop is the only caller: the registry
    /// cannot reach the reactor on its own, so it asks the loop to.
    pub async fn apply(&self, job: Job) {
        match job {
            Job::Activate(key) => self.activate(key).await,
            Job::ActivateOnce(key) => self.activate_once(key).await,
            Job::Finished(key) => self.finish_stream(&key),
        }
    }

    #[must_use]
    pub fn can_record(&self) -> bool {
        self.recording.borrow().output.is_some()
    }

    /// Point new recordings at another directory. A running recording keeps the
    /// directory it opened, so a change never splits one broadcast across two.
    pub fn set_output(&self, output: Option<PathBuf>) {
        self.recording.borrow_mut().output = output;
    }

    /// Record both orientations, applied to what is recording right now and to
    /// every later start. The primary recording is unaffected either way: a
    /// single-format broadcast is always recorded, whichever orientation it is.
    pub fn set_dual_format(&self, dual: bool) {
        {
            let mut recording = self.recording.borrow_mut();
            if recording.dual_format == dual {
                return;
            }
            recording.dual_format = dual;
        }
        let recording: Vec<Rc<StreamRuntime>> = self
            .streams
            .borrow()
            .values()
            .filter(|runtime| runtime.is_recording() && runtime.key.quality.is_none())
            .cloned()
            .collect();
        for runtime in recording {
            if dual {
                self.maybe_record_second_orientation(&runtime);
            } else {
                self.stop_second_orientation(&runtime);
            }
        }
    }

    /// Get or build the channel row. Followed channels already exist.
    fn ensure_row(&self, login: &str) -> bool {
        let mut rows = self.channels.borrow_mut();
        if rows.iter().any(|row| row.login == login) {
            return true;
        }
        rows.push(Channel {
            login: login.to_owned(),
            id: None,
            title: None,
            record: false,
            stopped: None,
            followed: false,
            data: None,
        });
        false
    }

    fn channel_row(&self, login: &str) -> Option<Channel> {
        self.channels
            .borrow()
            .iter()
            .find(|row| row.login == login)
            .cloned()
    }

    fn update_row(&self, login: &str, f: impl FnOnce(&mut Channel)) {
        if let Some(row) = self
            .channels
            .borrow_mut()
            .iter_mut()
            .find(|row| row.login == login)
        {
            f(row);
        }
    }

    /// The internal key for a wire key. The wire already carries the channel id.
    fn stream_id(key: &StreamKey) -> PipelineId {
        PipelineId::from(key)
    }

    /// The running pipeline for a wire key.
    fn runtime(&self, key: &StreamKey) -> Option<Rc<StreamRuntime>> {
        self.streams.borrow().get(&Self::stream_id(key)).cloned()
    }

    /// The running pipeline for a wire key, for a lane that has to start a
    /// producer against it.
    pub(crate) fn stream(&self, key: &StreamKey) -> Option<Rc<StreamRuntime>> {
        self.runtime(key)
    }

    /// Where a seek to `target_ms` begins behind `key`, GOP-aligned.
    ///
    /// `None` when the pipeline is gone or has retained nothing to aim at.
    pub(crate) async fn seek_point(&self, key: &StreamKey, target_ms: u64) -> Option<SeekPoint> {
        self.runtime(key)?.seek_point(target_ms).await
    }

    /// The login of the channel with this id, from the channel table.
    fn login_of(&self, channel: u64) -> Option<String> {
        self.channels
            .borrow()
            .iter()
            .find(|row| row.id == Some(channel))
            .map(|row| row.login.clone())
    }

    fn update_row_by_id(&self, channel: u64, f: impl FnOnce(&mut Channel)) {
        if let Some(row) = self
            .channels
            .borrow_mut()
            .iter_mut()
            .find(|row| row.id == Some(channel))
        {
            f(row);
        }
    }

    /// Get or build the fetched half of a channel entry. One GQL fetch per
    /// login, shared by every quality requested while the channel has streams.
    ///
    /// The caller holds this login's gate (every current caller does):
    /// acquiring it again here deadlocks when the caller's key is the
    /// quality-less one, because the gate is not reentrant and the guard
    /// that would release it is the very future parked acquiring it. That
    /// wedge froze the whole app loop on the first cold resolve for a
    /// recording or a default-quality lane.
    async fn channel_data(&self, login: &str) -> Result<Rc<ChannelData>, ResolveError> {
        self.ensure_row(login);
        if let Some(data) = self.channel_row(login).and_then(|row| row.data) {
            return Ok(data);
        }

        // The daemon owns the login to id mapping: a followed channel arrives
        // with its id through `sync_channels`. A login it was never told about
        // is not a channel this registry serves.
        let Some(row) = self.channel_row(login) else {
            return Err(ResolveError::NOT_FOUND);
        };
        let Some(id) = row.id else {
            debug!(
                login,
                "daemon: login is not followed, refusing to invent a stream"
            );
            return Err(ResolveError::NOT_FOUND);
        };
        let title = row.title.unwrap_or_else(|| login.to_owned());

        let (client_id, auth_token, device_id) = self.playback_auth();
        let resolved = resolve_variants(
            &self.client,
            Some(client_id.as_str()),
            auth_token.as_deref(),
            device_id,
            login,
            self.low_latency,
        )
        .await;
        let data = match resolved {
            Ok((variants, broadcast_id, unavailable)) => Rc::new(ChannelData {
                id,
                login: login.to_owned(),
                title,
                variants,
                broadcast_id,
                unavailable,
            }),
            Err(error) => {
                // Offline is a 404; anything else (GQL, TLS, usher) may be
                // transient, so tell the client to try again.
                let status = match &error {
                    VariantPlaylistError::NoVariants(_) => ResolveError::NOT_FOUND,
                    _ => ResolveError::UNAVAILABLE,
                };
                warn!(%error, login, status = status.status(), "daemon: channel resolution failed");
                return Err(status);
            }
        };

        self.update_row(login, |row| {
            row.title = Some(data.title.clone());
            row.data = Some(Rc::clone(&data));
        });
        Ok(data)
    }

    fn spawn_runtime(
        &self,
        key: &StreamKey,
        data: &ChannelData,
        variant: &Variant,
        record: bool,
    ) -> Rc<StreamRuntime> {
        let key = key.clone().with_stream(data.broadcast_id);
        let metrics = StreamMetrics::new(
            key.clone(),
            Some(variant.id.to_string()),
            Rc::clone(&self.bus),
        );

        let dvr = Dvr::new(mock_dvr_url(variant));
        dvr.set_live_variant(variant);

        let wakes = WakeSet::new();
        let live_window = Rc::new(RefCell::new(Vec::new()));
        let init = Rc::new(RefCell::new(None));
        // Structurally bounded: one registration per attached consumer (a lane
        // or a disk output), and a consumer is created by a connection that the
        // accept queue already bounds.
        let (registration, receive) = kanal::unbounded();
        let reader_wake = ConsumerWake::new();

        #[cfg(all(test, not(miri)))]
        let feed_receive = receive.clone();
        let scheduler = StreamScheduler::new(
            Rc::clone(&self.client),
            Rc::clone(&self.arena),
            Rc::clone(&wakes),
            variant.url.clone(),
            self.downloaders.clone(),
            receive,
            Rc::clone(&reader_wake),
        )
        .with_live_window(Rc::clone(&live_window))
        .with_init_window(Rc::clone(&init))
        .with_metrics(Rc::clone(&metrics));
        // The scheduler's own messages, and the fetch spans it creates, all
        // carry the stream identity in the JSON log without each site having
        // to repeat it. `.instrument`, never `enter()` held across an await.
        let span = info_span!(
            "stream",
            login = %data.login,
            channel = key.channel,
            stream_id = key.stream_id,
            quality = key.quality.as_ref().map_or_else(|| "-".to_owned(), ToString::to_string),
        );
        // A test can serve this pipeline's consumers from fixture segments
        // instead of the playlist, so the media lane is exercised end to end
        // without an HTTP edge.
        #[cfg(all(test, not(miri)))]
        let fixture = self.fixture.borrow_mut().take();
        #[cfg(all(test, not(miri)))]
        let fixture_consumers = Rc::clone(&self.fixture_consumers);
        #[cfg(all(test, not(miri)))]
        match fixture {
            Some(source) => {
                crate::media::lane::spawn_fixture_feed(
                    feed_receive,
                    source,
                    fixture_consumers,
                    Rc::clone(&live_window),
                );
            }
            None => compio::runtime::spawn(scheduler.main().instrument(span)).detach(),
        }
        #[cfg(not(all(test, not(miri))))]
        compio::runtime::spawn(scheduler.main().instrument(span)).detach();

        let runtime = Rc::new(StreamRuntime {
            key: key.clone(),
            login: data.login.clone(),
            title: data.title.clone(),
            dvr,
            client: Rc::clone(&self.client),
            wakes,
            live_window,
            init,
            registration: RefCell::new(Some(registration)),
            reader_wake,
            consumers: RefCell::new(Consumers::default()),
            dvr_spawned: Cell::new(false),
            broadcast_id: data.broadcast_id,
            variant: variant.id.clone(),
            variant_kind: variant.kind.clone(),
            metrics,
        });

        if record {
            self.start_recording(&runtime);
        }

        info!(
            login = %data.login,
            quality = key.quality.as_ref().map_or_else(|| "<first>".to_owned(), ToString::to_string),
            variant = %variant.id,
            recording = record,
            "daemon: stream started"
        );
        runtime
    }

    fn start_recording(&self, runtime: &Rc<StreamRuntime>) {
        if runtime.is_recording() {
            return;
        }
        let Some(output) = self.recording.borrow().output.clone() else {
            self.bus.publish(Update::Error(Some(
                "recording needs an output directory".to_owned(),
            )));
            return;
        };
        runtime.ensure_dvr();
        let Some(registration) = runtime.registration.borrow().clone() else {
            return;
        };
        let metrics = Rc::new(DiskMetrics::new());
        let disk = Rc::new(crate::disk::spawn_disk_output(
            DiskOptions {
                output,
                broadcast_id: runtime.broadcast_id.get(),
                variant: runtime.variant.clone(),
                keep_runs: self.keep_runs,
                notifier: self.notify.clone(),
                dvr: Rc::clone(&runtime.dvr),
                client: Rc::clone(&runtime.client),
                metrics: Rc::clone(&metrics),
                live: true,
            },
            &runtime.wakes,
            &self.downloaders,
            Some(&registration),
        ));

        let jobs = self.jobs.clone();
        let key = runtime.key.clone();
        let watcher = Rc::clone(&disk);
        compio::runtime::spawn(async move {
            if let Some(error) = watcher.wait().await {
                error!(%error, "daemon: fatal disk output error");
                std::process::exit(1);
            }
            enqueue(&jobs, Job::Finished(key));
        })
        .detach();

        runtime
            .consumers
            .borrow_mut()
            .set_recording(Recorder { disk, metrics });
        info!(
            login = %runtime.login,
            quality = runtime.key.quality.as_ref().map_or_else(|| "<first>".to_owned(), ToString::to_string),
            "daemon: recording started"
        );
        self.bus.log_channel(
            LogLevel::Info,
            "recording",
            format!(
                "recording started ({})",
                runtime
                    .key
                    .quality
                    .as_ref()
                    .map_or_else(|| "best".to_owned(), ToString::to_string)
            ),
            Some(runtime.login.clone()),
            Some(runtime.broadcast_id),
        );
        self.publish_pipeline(runtime);
        self.maybe_record_second_orientation(runtime);
    }

    /// A dual-format broadcast carries a second variant group, and a recorder
    /// consumes one variant's spool, so the other orientation needs its own
    /// pipeline. It is keyed by that variant id, which is also what stops this
    /// recursing: only a `quality: None` runtime ever asks for one.
    ///
    /// The other orientation is the *opposite* of the primary's, so a
    /// single-format broadcast (portrait included) has none and is simply
    /// recorded as its primary variant.
    fn maybe_record_second_orientation(&self, runtime: &Rc<StreamRuntime>) {
        if !self.recording.borrow().dual_format || runtime.key.quality.is_some() {
            return;
        }
        let Some(other_kind) = other_orientation(&runtime.variant_kind) else {
            return;
        };
        let Some((portrait, variant)) = self.orientation_variant(&runtime.login, &other_kind)
        else {
            return;
        };
        let Some(data) = self.channel_row(&runtime.login).and_then(|row| row.data) else {
            return;
        };
        let id = PipelineId::new(data.id, Some(&QualityRef::exact(portrait.as_str())));
        if let Some(existing) = self.streams.borrow().get(&id).cloned() {
            // Already serving that quality for a viewer; record it as well.
            self.start_recording(&existing);
            return;
        }
        let key = StreamKey::new(data.id, Some(QualityRef::exact(&portrait)));
        let sibling = self.spawn_runtime(&key, &data, &variant, true);
        self.streams.borrow_mut().insert(id, Rc::clone(&sibling));
        self.publish_pipeline(&sibling);
        info!(
            login = %runtime.login,
            quality = %key.quality.as_ref().map_or_else(|| "<first>".to_owned(), ToString::to_string),
            "daemon: second orientation started"
        );
    }

    /// The variant id and definition of `kind`, when this broadcast carries it.
    fn orientation_variant(&self, login: &str, kind: &VariantKind) -> Option<(String, Variant)> {
        let data = self.channel_row(login)?.data?;
        data.variants
            .iter()
            .find(|variant| &variant.kind == kind)
            .map(|variant| (variant.id.to_string(), variant.clone()))
    }

    fn stop_recording(&self, runtime: &Rc<StreamRuntime>) {
        let Some(recording) = runtime.consumers.borrow_mut().take_recording() else {
            return;
        };
        recording.disk.stop();
        self.bus.log_channel(
            LogLevel::Info,
            "recording",
            "recording stopped",
            Some(runtime.login.clone()),
            Some(runtime.broadcast_id),
        );
        self.publish_pipeline(runtime);
        self.stop_second_orientation(runtime);
    }

    /// The second orientation has no owner of its own: it lives as long as the
    /// primary recording, unless a viewer asked for that quality directly.
    fn stop_second_orientation(&self, runtime: &Rc<StreamRuntime>) {
        if runtime.key.quality.is_some() {
            return;
        }
        let Some(other_kind) = other_orientation(&runtime.variant_kind) else {
            return;
        };
        let Some((portrait, _)) = self.orientation_variant(&runtime.login, &other_kind) else {
            return;
        };
        let key = StreamKey::new(runtime.key.channel, Some(QualityRef::exact(&portrait)));
        if let Some(sibling) = self.runtime(&key) {
            self.stop_recording(&sibling);
            // The primary recording is the only owner of that quality, but a
            // lane watching it directly keeps its pipeline alive.
            if sibling.consumers.borrow().viewers() == 0 {
                self.remove_runtime(&key);
            }
        }
    }

    /// The user's persisted record preference for a followed channel.
    fn wanted(&self, login: &str) -> bool {
        self.channel_row(login).is_some_and(|row| row.record)
    }

    /// Record toggled for a channel. Turning it off keeps a watched pipeline.
    pub fn set_record(&self, login: &str, record: bool) {
        self.ensure_row(login);
        self.update_row(login, |row| row.record = record);
        if record {
            self.update_row(login, |row| row.stopped = None);
            self.monitor_live(login);
        } else {
            self.monitor_clear(login);
        }
    }

    /// A live broadcast of a wanted channel: attach recording now, or start the
    /// pipeline when it is not running yet.
    pub fn monitor_live(&self, login: &str) {
        if !self.wanted(login) {
            return;
        }
        if let Some(runtime) = self
            .streams
            .borrow()
            .values()
            .find(|runtime| runtime.login == login && runtime.key.quality.is_none())
            .cloned()
        {
            self.start_recording(&runtime);
            return;
        }
        let Some(channel) = self.channel_row(login).and_then(|row| row.id) else {
            return;
        };
        // Resolving the channel is a GQL + usher round trip, so the loop starts
        // it rather than this call.
        enqueue(&self.jobs, Job::Activate(StreamKey::new(channel, None)));
    }

    /// Record the broadcast that is live right now, without persisting
    /// anything. An offline channel is a `NotFound`.
    pub fn record_once(&self, key: StreamKey) {
        if let Some(runtime) = self.runtime(&key) {
            self.start_recording(&runtime);
            return;
        }
        enqueue(&self.jobs, Job::ActivateOnce(key));
    }

    /// Say, where a recording is about to settle for less than the top
    /// rendition the master withheld, that the cap is entitlement rather
    /// than choice: a bus log line for the UI's log tab, plus the webhook
    /// notifier when one is configured. The master parse already warns in
    /// the daemon log; this is the version a person recording source
    /// quality needs to see while it can still change (log in).
    fn note_withheld(&self, login: &str, data: &ChannelData, variant: &Variant) {
        let withheld = withheld_above(&data.unavailable, variant);
        if withheld.is_empty() {
            return;
        }
        let listed = withheld
            .iter()
            .map(|entry| {
                format!(
                    "{} ({} [{}])",
                    entry.id,
                    entry.resolution_label(),
                    entry.reasons
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let message = format!(
            "{login}: recording {} but the master withheld {listed}; \
             anonymous playback is capped — log in with the TV credential for full quality",
            variant.id
        );
        self.bus.log_channel(
            LogLevel::Error,
            "variant",
            message.clone(),
            Some(login.to_owned()),
            Some(data.broadcast_id),
        );
        if let Some(notify) = &self.notify {
            notify.notify(message);
        }
    }

    async fn activate(&self, key: StreamKey) {
        let Some(login) = self.login_of(key.channel) else {
            return;
        };
        let _guard = self
            .gate
            .acquire(gate_key(&login, key.quality.as_ref()))
            .await;
        if !self.wanted(&login) {
            return;
        }
        // `record` is persisted intent, not a request to record the broadcast
        // that is live right now: an offline channel is the expected state
        // the toggle sits in until Hermes reports stream-up (or the baseline
        // finds it live) and calls `monitor_live` again. Only a resolve that
        // failed for another reason is worth surfacing.
        let data = match self.channel_data(&login).await {
            Ok(data) => data,
            Err(ResolveError::NOT_FOUND) => return,
            Err(_) => {
                self.bus.publish(Update::Error(Some(format!(
                    "recording {login}: couldn't resolve channel"
                ))));
                return;
            }
        };
        let id = PipelineId::new(data.id, key.quality.as_ref());
        if self.streams.borrow().contains_key(&id) {
            return;
        }
        if self
            .channel_row(&login)
            .is_some_and(|row| row.stopped == Some(data.broadcast_id))
        {
            return;
        }
        let Some(variant) = best_variant(&data.variants) else {
            self.bus.publish(Update::Error(Some(format!(
                "recording {login}: no variant"
            ))));
            return;
        };
        self.note_withheld(&login, &data, variant);
        let runtime = self.spawn_runtime(&key, &data, variant, true);
        self.streams.borrow_mut().insert(id, Rc::clone(&runtime));
        self.publish_pipeline(&runtime);
    }

    async fn activate_once(&self, key: StreamKey) {
        let Some(login) = self.login_of(key.channel) else {
            return;
        };
        let _guard = self
            .gate
            .acquire(gate_key(&login, key.quality.as_ref()))
            .await;
        // A one-shot recording of the broadcast live right now: offline is a
        // failure of this request, unlike the persisted `record` intent.
        let data = match self.channel_data(&login).await {
            Ok(data) => data,
            Err(error) => {
                let message = if error == ResolveError::NOT_FOUND {
                    format!("recording {login}: channel is offline")
                } else {
                    format!("recording {login}: couldn't resolve channel")
                };
                self.bus.publish(Update::Error(Some(message)));
                return;
            }
        };
        let id = PipelineId::new(data.id, key.quality.as_ref());
        if let Some(runtime) = self.streams.borrow().get(&id).cloned() {
            self.start_recording(&runtime);
            return;
        }
        let Some(variant) = choose_variant(&data.variants, key.quality.as_ref()) else {
            self.bus.publish(Update::Error(Some(format!(
                "recording {login}: no such variant"
            ))));
            return;
        };
        self.note_withheld(&login, &data, variant);
        let runtime = self.spawn_runtime(&key, &data, variant, true);
        self.streams.borrow_mut().insert(id, Rc::clone(&runtime));
        self.publish_pipeline(&runtime);
    }

    /// Attaches one lane as a consumer of `key`'s pipeline, spawning it when it
    /// is not running.
    ///
    /// This is the consumer the old DESCRIBE used to be: a lane keeps a
    /// watch-only runtime alive, and [`Self::detach`] releases it. A key that is
    /// already attached takes a second claim rather than spawning a second
    /// pipeline; the lane set itself is per connection and the app only calls
    /// this for a lane it does not already hold.
    pub async fn attach(&self, key: &StreamKey) -> Result<Rc<StreamRuntime>, RpcError> {
        if let Some(runtime) = self.runtime(key) {
            runtime.consumers.borrow_mut().attach();
            return Ok(runtime);
        }
        let Some(login) = self.login_of(key.channel) else {
            return Err(RpcError::NotFound);
        };
        let _guard = self
            .gate
            .acquire(gate_key(&login, key.quality.as_ref()))
            .await;
        if let Some(runtime) = self.runtime(key) {
            runtime.consumers.borrow_mut().attach();
            return Ok(runtime);
        }
        // Offline is the channel's answer, not an unknown one: `login_of`
        // already established that this channel exists.
        let data = self
            .channel_data(&login)
            .await
            .map_err(|_| RpcError::Failed(format!("{login} is offline")))?;
        let Some(variant) = choose_variant(&data.variants, key.quality.as_ref()) else {
            return Err(RpcError::BadRequest(format!(
                "{login} has no {} variant",
                key.quality
                    .as_ref()
                    .map_or_else(|| "default".to_owned(), ToString::to_string)
            )));
        };
        let id = PipelineId::new(data.id, key.quality.as_ref());
        let runtime = self.spawn_runtime(key, &data, variant, false);
        runtime.consumers.borrow_mut().set_viewers(1);
        self.streams.borrow_mut().insert(id, Rc::clone(&runtime));
        self.publish_pipeline(&runtime);
        info!(
            login = %runtime.login,
            quality = key.quality.as_ref().map_or_else(|| "<first>".to_owned(), ToString::to_string),
            "daemon: lane attached"
        );
        Ok(runtime)
    }

    /// Releases one lane's claim on its pipeline.
    ///
    /// The runtime goes away when this was the last lane, nothing is recording
    /// and the channel's record preference is off — the same condition the old
    /// `release_stream` used. A runtime that is already gone (stopped, or the
    /// broadcast ended) is not an error.
    pub fn detach(&self, key: &StreamKey) {
        let Some(runtime) = self.runtime(key) else {
            return;
        };
        let released = {
            let mut consumers = runtime.consumers.borrow_mut();
            consumers.detach();
            consumers.empty()
        };
        if !released || self.wanted(&runtime.login) {
            return;
        }
        info!(
            login = %runtime.login,
            quality = key.quality.as_ref().map_or_else(|| "<first>".to_owned(), ToString::to_string),
            "daemon: lane detached, stream stopped"
        );
        self.remove_runtime(&runtime.key);
    }

    /// Where the pipeline behind `key` is right now, if it is running.
    #[must_use]
    pub fn place(&self, key: &StreamKey) -> Option<LanePlace> {
        self.runtime(key).map(|runtime| runtime.place())
    }

    /// The oldest position `key`'s pipeline can still serve; `0` when unknown.
    #[must_use]
    pub fn window_start_ms(&self, key: &StreamKey) -> u64 {
        self.place(key).map_or(0, |place| place.window_start_ms)
    }

    /// Recording was turned off for a channel: stop the disk, keep viewers.
    pub fn monitor_clear(&self, login: &str) {
        let entries: Vec<(PipelineId, Rc<StreamRuntime>)> = self
            .streams
            .borrow()
            .iter()
            .filter(|(_, runtime)| runtime.login == login)
            .map(|(id, runtime)| (id.clone(), Rc::clone(runtime)))
            .collect();
        for (id, runtime) in entries {
            self.stop_recording(&runtime);
            // The recording is what a monitor owns; a lane is another consumer
            // and keeps the runtime until it detaches.
            if !runtime.consumers.borrow().empty() {
                continue;
            }
            self.remove_runtime_id(&id, &runtime.key);
        }
    }

    /// Hermes `stream-down`. Recording runtimes stop through the scheduler's
    /// `ENDLIST` so the tail is not cut; watch-only runtimes stay for their
    /// viewers. The stop latch is per broadcast, so it is cleared here.
    pub fn stream_down(&self, login: &str) {
        self.update_row(login, |row| {
            row.stopped = None;
            // The broadcast is over; the variants and broadcast id are stale.
            row.data = None;
        });
        let entries: Vec<(PipelineId, Rc<StreamRuntime>)> = self
            .streams
            .borrow()
            .iter()
            .filter(|(_, runtime)| runtime.login == login)
            .map(|(id, runtime)| (id.clone(), Rc::clone(runtime)))
            .collect();
        for (id, runtime) in entries {
            // A recording is stopped through the scheduler's ENDLIST, and a
            // lane is the client's cue to close; either keeps the runtime.
            if !runtime.consumers.borrow().empty() {
                continue;
            }
            self.remove_runtime_id(&id, &runtime.key);
        }
    }

    /// Stops serving. Without `force` a watched pipeline keeps running and
    /// only its recording stops; with `force` it is torn down, which leaves its
    /// lanes [`LaneState::Starved`](siphon_shared::riffle::LaneState::Starved)
    /// until they close.
    pub fn stop_pipeline(&self, key: &StreamKey, force: bool) {
        let runtime = self.runtime(key);
        if let Some(runtime) = &runtime {
            let stopped = Some(runtime.broadcast_id);
            self.update_row_by_id(key.channel, |row| row.stopped = stopped);
        }
        let Some(runtime) = runtime else {
            return;
        };
        self.stop_recording(&runtime);
        if !force && runtime.consumers.borrow().viewers() > 0 {
            // A lane is watching: `force` is what disconnects viewers, so
            // without it the pipeline outlives its recording.
            return;
        }
        self.remove_runtime(key);
    }

    pub fn restart_pipeline(&self, key: &StreamKey) {
        self.update_row_by_id(key.channel, |row| row.stopped = None);
        self.remove_runtime(key);
        let wanted = self
            .login_of(key.channel)
            .is_some_and(|login| self.wanted(&login));
        if wanted {
            enqueue(&self.jobs, Job::Activate(key.clone()));
        }
    }

    pub const fn disconnect_viewers(&self, key: &StreamKey) {
        // Nothing can be watching until the Riffle media path exists, so there
        // is no viewer to disconnect. The intent stays accepted rather than
        // erroring on a surface the UI still offers.
        let _ = (self, key);
    }

    /// The disk recorder for `key` finished. Release the stream when nobody is
    /// watching it any more.
    fn finish_stream(&self, key: &StreamKey) {
        let Some(runtime) = self.runtime(key) else {
            return;
        };
        runtime.consumers.borrow_mut().take_recording();
        let (released, viewers) = {
            let consumers = runtime.consumers.borrow();
            (consumers.empty(), consumers.viewers())
        };
        info!(
            login = %runtime.login,
            quality = key.quality.as_ref().map_or_else(|| "<first>".to_owned(), ToString::to_string),
            viewers,
            "daemon: recording finished"
        );
        // The recording was one consumer; a lane is another.
        if !released {
            self.publish_pipeline(&runtime);
            return;
        }
        self.remove_runtime(key);
    }

    fn remove_runtime(&self, key: &StreamKey) {
        let id = Self::stream_id(key);
        self.remove_runtime_id(&id, key);
    }

    fn remove_runtime_id(&self, id: &PipelineId, key: &StreamKey) {
        let removed = self.streams.borrow_mut().remove(id);
        let Some(runtime) = removed else {
            return;
        };
        let login = runtime.login.clone();
        runtime.stop();
        // Publish the runtime's own key, not the caller's: a caller may hold an
        // unresolved one (stream id 0), and the UI keys its rows on what the
        // snapshot gave it.
        let _ = key;
        self.publish_removed(&runtime.key);
        self.prune_channel(&login);
    }

    fn prune_channel(&self, login: &str) {
        if self
            .streams
            .borrow()
            .values()
            .any(|runtime| runtime.login == login)
        {
            return;
        }
        let mut rows = self.channels.borrow_mut();
        let followed = rows.iter().any(|row| row.login == login && row.followed);
        if followed {
            // Keep the row, its preference and the fetched data: another
            // quality of the same broadcast may still need it.
            return;
        }
        if rows.iter().any(|row| row.login == login) {
            rows.retain(|row| row.login != login);
            debug!(login, "daemon: channel entry dropped");
        }
    }

    fn publish_pipeline(&self, runtime: &Rc<StreamRuntime>) {
        self.bus
            .publish(Update::PipelineUpsert(self.pipeline_view(runtime)));
    }

    fn publish_removed(&self, key: &StreamKey) {
        self.bus.publish(Update::PipelineRemove(key.clone()));
    }

    fn pipeline_view(&self, runtime: &Rc<StreamRuntime>) -> PipelineView {
        let metrics = &runtime.metrics;
        let last_error = metrics.last_error.borrow().clone();
        let live_edge_ms = runtime
            .live_window
            .borrow()
            .last()
            .map(|segment| segment.meta.end_ms().get());
        let state = if metrics.segment_tail.get() > 0 {
            PipelineState::Live
        } else if last_error.is_some() {
            PipelineState::Failed
        } else {
            PipelineState::Starting
        };
        let consumers = runtime.consumers.borrow();
        let recording = consumers.recording.as_ref();
        let disk = recording.map(|recording| DiskView::from(&*recording.metrics));
        PipelineView {
            key: runtime.key.clone(),
            title: runtime.title.clone(),
            variant: metrics.variant(),
            state,
            pinned: recording.is_some() || self.wanted(&runtime.login),
            recording: recording.is_some(),
            sessions: consumers.viewers(),
            position_ms: live_edge_ms,
            live_edge_ms,
            segment_tail: metrics.segment_tail.get(),
            prefetch_tail: metrics.prefetch_tail.get(),
            window: metrics.window.get(),
            polls: metrics.polls.get(),
            poll_failures: metrics.poll_failures.get(),
            last_error,
            disk,
        }
    }

    /// Pipeline rows for the snapshot.
    #[must_use]
    pub fn views(&self) -> Vec<PipelineView> {
        self.streams
            .borrow()
            .values()
            .map(|runtime| self.pipeline_view(runtime))
            .collect()
    }

    #[must_use]
    pub fn detail(&self, key: &StreamKey, limit: usize) -> Option<StreamDetail> {
        let runtime = self.runtime(key)?;
        Some(StreamDetail {
            pipeline: self.pipeline_view(&runtime),
            segments: runtime.metrics.recent(limit),
        })
    }

    #[must_use]
    pub fn segments(
        &self,
        key: &StreamKey,
        limit: usize,
    ) -> Option<Vec<siphon_shared::riffle::SegmentRecord>> {
        self.runtime(key)
            .map(|runtime| runtime.metrics.recent(limit))
    }

    #[must_use]
    pub fn disk_view(&self, key: &StreamKey) -> Option<DiskView> {
        let runtime = self.runtime(key)?;
        let consumers = runtime.consumers.borrow();
        let metrics = consumers
            .recording
            .as_ref()
            .map(|recording| &recording.metrics)?;
        Some(DiskView::from(&**metrics))
    }

    #[must_use]
    pub fn arena_summary(&self) -> ArenaSummary {
        ArenaSummary {
            live_slots: u32::try_from(self.arena.live_slots()).unwrap_or(u32::MAX),
            arenas: u32::try_from(self.arena.arena_count()).unwrap_or(u32::MAX),
            high_water: u32::try_from(self.arena.high_water()).unwrap_or(u32::MAX),
            alloc_failures: self.arena.alloc_failures(),
            spool_cap_failures: self.arena.spool_cap_failures(),
            backoffs: self.arena.backoffs(),
        }
    }

    #[must_use]
    pub fn downloader_summary(&self) -> DownloaderSummary {
        DownloaderSummary::from(&*self.downloader_metrics)
    }
}

/// Hands one job to the app loop.
///
/// The queue is unbounded and the loop drains it on every pass, so this neither
/// blocks nor drops a job. It is a free function because the disk watcher — a
/// spawned task, not the loop — is one of the callers.
fn enqueue(jobs: &kanal::Sender<Box<JobDone>>, job: Job) {
    let _ = jobs.send(Box::new(JobDone::Registry(job)));
}

/// The orientation the *other* recording would be, if the broadcast has one.
const fn other_orientation(kind: &VariantKind) -> Option<VariantKind> {
    match kind {
        VariantKind::Landscape => Some(VariantKind::Portrait),
        VariantKind::Portrait => Some(VariantKind::Landscape),
        VariantKind::Audio | VariantKind::ERmtp => None,
    }
}

/// A fixed DVR playlist for the mock edge, whose archive route is not Twitch's.
///
/// Keyed off the variant URL so there is no mode flag in the registry: anything
/// served by the edge `--debug` named gets the mock's DVR path, everything else
/// is probed the way a real broadcast is. Dev builds only.
#[cfg(debug_assertions)]
fn mock_dvr_url(variant: &Variant) -> Option<String> {
    let base = crate::constants::mock_base()?;
    variant.url.strip_prefix(base).map(|_| {
        let file = if variant.kind == VariantKind::Portrait {
            "portrait-dvr.m3u8"
        } else {
            "index-dvr.m3u8"
        };
        format!("{base}/{file}")
    })
}

#[cfg(not(debug_assertions))]
const fn mock_dvr_url(_: &Variant) -> Option<String> {
    None
}

/// One gate key: the `(login, quality)` pair itself. Resolution is rare,
/// so the owned key beats a hash the gate would have to trust never to
/// collide two different resolutions into one another.
type GateKey = (String, Option<QualityRef>);

fn gate_key(login: &str, quality: Option<&QualityRef>) -> GateKey {
    (login.to_owned(), quality.cloned())
}

/// One async mutex per key, without three dependency crates.
///
/// Resolution is rare (one DESCRIBE per stream, one GQL round trip per channel),
/// so a keyed gate is enough: waiters are woken all at once and re-check, which
/// happens at most twice per resolution.
#[derive(Default)]
struct Gate {
    busy: RefCell<HashSet<GateKey>>,
    waiters: RefCell<Vec<Waker>>,
}

struct GateGuard<'a> {
    gate: &'a Gate,
    key: GateKey,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        self.gate.busy.borrow_mut().remove(&self.key);
        for waker in self.gate.waiters.borrow_mut().drain(..) {
            waker.wake();
        }
    }
}

impl Gate {
    async fn acquire(&self, key: GateKey) -> GateGuard<'_> {
        loop {
            // Check-then-insert with no `.await` between: one reactor
            // thread, so nothing can take the key in between.
            if !self.busy.borrow().contains(&key) {
                self.busy.borrow_mut().insert(key.clone());
                return GateGuard { gate: self, key };
            }
            poll_fn(|context| {
                // Re-check before parking so a release cannot be lost.
                if !self.busy.borrow().contains(&key) {
                    return Poll::Ready(());
                }
                self.waiters.borrow_mut().push(context.waker().clone());
                Poll::Pending
            })
            .await;
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::future::Future;
    use std::time::Duration;

    use futures_util::future::Either;
    use futures_util::future::select;
    use futures_util::pin_mut;

    use super::*;
    use crate::media::SegmentMeta;
    use crate::variant::debug_portrait_variant;
    use crate::variant::debug_variant;

    fn run<F: Future>(future: F) -> F::Output {
        compio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(future)
    }

    /// The fixtures are gitignored, so a checkout without `captures/` skips.
    fn fixture(relative: &str) -> Option<PathBuf> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../captures")
            .join(relative);
        path.exists().then_some(path)
    }

    /// Writes one segment into a closed spool and hands back the reader the
    /// scheduler gives a consumer. A closed spool is a complete segment.
    fn spooled(arena: &Rc<ArenaSet>, wakes: &Rc<WakeSet>, bytes: &[u8]) -> Reader {
        let (mut writer, reader) = crate::spool::Spool::open(arena, wakes).expect("spool");
        let mut offset = 0;
        while offset < bytes.len() {
            let tail = writer.tail().expect("spool capacity");
            let len = tail.len().min(bytes.len() - offset);
            tail[..len].copy_from_slice(&bytes[offset..offset + len]);
            writer.commit(len);
            offset += len;
        }
        drop(writer);
        reader
    }

    const fn retained(
        reader: Reader,
        sequence: u64,
        timestamp_ms: u64,
        duration_ms: u64,
    ) -> LiveSegment {
        LiveSegment {
            meta: SegmentMeta {
                sequence,
                start_ms: crate::media::BroadcastMs::new(timestamp_ms),
                duration_ms,
                pdt_ms: None,
            },
            reader,
        }
    }

    /// A seek to a segment's first millisecond lands on that segment's own
    /// keyframe: the segment the target names is the one served.
    #[test]
    fn a_seek_to_a_ts_segment_boundary_returns_its_keyframe() {
        let (Some(first), Some(second)) = (
            fixture("servermock/live/000000.ts"),
            fixture("servermock/live/000001.ts"),
        ) else {
            println!("captures/ is absent; skipping the TS boundary seek test");
            return;
        };
        let first = std::fs::read(first).expect("fixture");
        let second = std::fs::read(second).expect("fixture");
        let arena = Rc::new(ArenaSet::new());
        let wakes = WakeSet::new();
        let window = [
            retained(spooled(&arena, &wakes, &first), 1, 0, 2_000),
            retained(spooled(&arena, &wakes, &second), 2, 2_000, 2_000),
        ];

        let point = run(seek_point(&window, None, 2_000, &wakes)).expect("the window answers");
        assert_eq!(point.start_sequence, 2);
        assert!(!point.trimmed);
        // Both fixtures open with an IDR, and the segment's first video access
        // unit is where the playlist says the segment starts.
        assert_eq!(
            point.start_pts_ms, 2_000,
            "the second segment's first keyframe"
        );
    }

    /// A target older than the retained window is clamped forward to its oldest
    /// segment and reported as trimmed, so the client knows it jumped.
    #[test]
    fn a_seek_before_the_window_clamps_to_its_oldest_keyframe() {
        let Some(first) = fixture("servermock/live/000000.ts") else {
            println!("captures/ is absent; skipping the seek clamp test");
            return;
        };
        let first = std::fs::read(first).expect("fixture");
        let arena = Rc::new(ArenaSet::new());
        let wakes = WakeSet::new();
        let window = [
            retained(spooled(&arena, &wakes, &first), 7, 10_000, 2_000),
            retained(spooled(&arena, &wakes, &first), 8, 12_000, 2_000),
        ];

        let point = run(seek_point(&window, None, 500, &wakes)).expect("the window answers");
        assert!(point.trimmed, "the request was not honored as asked");
        assert_eq!(point.start_sequence, 7, "the oldest retained segment");
        assert_eq!(point.start_pts_ms, 10_000, "its first keyframe");

        // The window's front itself is inside the window: no clamp.
        let point = run(seek_point(&window, None, 10_000, &wakes)).expect("the window answers");
        assert!(!point.trimmed);
        assert_eq!(point.start_sequence, 7);
        assert_eq!(point.start_pts_ms, 10_000);
    }

    /// An fMP4 seek reads the map and the segment through the demuxer, so the
    /// answer is on the broadcast timeline even though the container's clock is
    /// elsewhere.
    #[test]
    fn an_fmp4_seek_reads_the_init_and_the_segment() {
        let Some(dir) = fixture("servermock-fmp4/landscape") else {
            println!("captures/ is absent; skipping the fMP4 seek test");
            return;
        };
        let init = std::fs::read(dir.join("init.mp4")).expect("init fixture");
        let bytes = std::fs::read(dir.join("chunks/000.m4s")).expect("chunk fixture");
        let expected = SegmentSource::open(&bytes, Some(&init))
            .expect("the fMP4 chunk demuxes")
            .seek_keyframe(0, 3_000)
            .expect("the chunk has IRAPs");
        assert!(expected < 3_000, "no rounding up to the next GOP");

        let arena = Rc::new(ArenaSet::new());
        let wakes = WakeSet::new();
        let map = spooled(&arena, &wakes, &init);
        let window = [retained(spooled(&arena, &wakes, &bytes), 1, 0, 10_000)];
        let point =
            run(seek_point(&window, Some(&map), 3_000, &wakes)).expect("the window answers");
        assert_eq!(point.start_sequence, 1);
        assert_eq!(point.start_pts_ms, expected);
        assert!(!point.trimmed);
    }

    /// A seek that has nothing retained to aim at says so rather than naming a
    /// position it cannot start from.
    #[test]
    fn a_seek_with_an_empty_window_has_no_answer() {
        let wakes = WakeSet::new();
        assert!(run(seek_point(&[], None, 0, &wakes)).is_none());
    }

    #[test]
    fn the_gate_serializes_the_same_key_only() {
        let gate = Gate::default();
        run(async {
            let first = gate.acquire(gate_key("sunnys", None)).await;
            let other = gate.acquire(gate_key("shroud", None)).await;
            drop(other);

            // The same key must wait until the first guard is dropped.
            let wait = gate.acquire(gate_key("sunnys", None));
            let timeout = compio::time::sleep(Duration::from_millis(20));
            pin_mut!(wait, timeout);
            assert!(
                matches!(select(wait, timeout).await, Either::Right(_)),
                "a second resolution of the same key must wait"
            );

            drop(first);
            let second = gate.acquire(gate_key("sunnys", None)).await;
            drop(second);
        });
    }

    /// A registry plus the app loop's job queue, so a test can perform the work
    /// the real loop would.
    fn new_registry(bus: &Rc<Bus>) -> (Registry, kanal::AsyncReceiver<Box<JobDone>>) {
        let (downloaders, _rx) = kanal::bounded(4);
        let (jobs_tx, jobs_rx) = kanal::unbounded();
        let registry = Registry::new(
            Rc::new(Client::new()),
            Rc::new(ArenaSet::new()),
            downloaders.to_async(),
            Rc::new(DownloaderMetrics::new(4)),
            Options {
                client_id: None,
                device_id: None,
                low_latency: true,
                recording: Recording {
                    output: None,
                    dual_format: false,
                },
                notify: None,
                keep_runs: false,
            },
            Rc::clone(bus),
            jobs_tx,
        );
        (registry, jobs_rx.to_async())
    }

    #[test]
    fn set_record_starts_a_pipeline_and_publishes_it() {
        run(async {
            let bus = Bus::new();
            let (registry, jobs) = new_registry(&bus);
            registry.seed_channel(
                "sunnys",
                7,
                false,
                vec![debug_variant("mock")],
                NonZeroU64::new(42).unwrap(),
            );
            registry.set_record("sunnys", true);
            // The loop performs what the registry queues; here the test is it.
            let done = compio::time::timeout(Duration::from_secs(1), jobs.recv())
                .await
                .expect("activation queued")
                .expect("queue open");
            let JobDone::Registry(job) = *done else {
                panic!("the registry queues its own work");
            };
            registry.apply(job).await;
            let pending = bus.take_pending();
            assert!(
                pending.iter().any(|broadcast| matches!(
                    &broadcast.update,
                    Update::PipelineUpsert(view) if view.key.channel == 7
                )),
                "no pipeline update in {pending:?}"
            );
            assert_eq!(registry.views().len(), 1);
        });
    }

    /// The first cold resolve for a recording used to deadlock: `activate`
    /// held the quality-less gate while `channel_data` tried to acquire it
    /// again, parking the app loop (the only caller of `apply`) forever.
    /// `seed_channel` hid this by pre-populating the cache. The resolve
    /// itself may fail here (no usable network/token), but it must finish.
    #[test]
    fn activate_with_cold_channel_data_does_not_deadlock_on_the_gate() {
        run(async {
            let bus = Bus::new();
            let (registry, jobs) = new_registry(&bus);
            registry.ensure_row("sunnys");
            registry.update_row("sunnys", |row| {
                row.id = Some(7);
                row.title = Some("sunnys".to_owned());
                row.followed = true;
            });
            registry.set_record("sunnys", true);
            let done = compio::time::timeout(Duration::from_secs(1), jobs.recv())
                .await
                .expect("activation queued")
                .expect("queue open");
            let JobDone::Registry(job) = *done else {
                panic!("the registry queues its own work");
            };
            compio::time::timeout(Duration::from_secs(30), Box::pin(registry.apply(job)))
                .await
                .expect("activation must not deadlock on the gate");
        });
    }

    /// The `record` switch is persisted intent to record future broadcasts,
    /// so arming it while the channel cannot be recorded now must not
    /// surface "channel is offline" as an error. The resolve may fail as
    /// offline (`NOT_FOUND`, silent) or transiently (`UNAVAILABLE`, an
    /// honest "couldn't resolve channel") depending on the network this
    /// test runs on; either way the intent stays on for the next stream-up.
    #[test]
    fn recording_an_offline_channel_is_intent_not_an_error() {
        run(async {
            let bus = Bus::new();
            let (registry, jobs) = new_registry(&bus);
            registry.ensure_row("sunnys");
            registry.update_row("sunnys", |row| {
                row.id = Some(7);
                row.title = Some("sunnys".to_owned());
                row.followed = true;
            });
            registry.set_record("sunnys", true);
            let done = compio::time::timeout(Duration::from_secs(1), jobs.recv())
                .await
                .expect("activation queued")
                .expect("queue open");
            let JobDone::Registry(job) = *done else {
                panic!("the registry queues its own work");
            };
            compio::time::timeout(Duration::from_secs(30), Box::pin(registry.apply(job)))
                .await
                .expect("activation must finish");
            let pending = bus.take_pending();
            assert!(
                !pending.iter().any(|broadcast| matches!(
                    &broadcast.update,
                    Update::Error(Some(message)) if message.contains("offline")
                )),
                "offline is not an error for a persisted intent: {pending:?}"
            );
            assert!(registry.wanted("sunnys"), "the intent stays armed");
        });
    }

    /// A recording that starts below a withheld higher rendition says so on
    /// the bus (and would webhook): anonymous playback capped at 1080p
    /// while the master withheld 1440p is the operator's cue to log in.
    #[test]
    fn activation_logs_a_withheld_higher_rendition() {
        run(async {
            let bus = Bus::new();
            let (registry, jobs) = new_registry(&bus);
            registry.seed_channel(
                "sunnys",
                7,
                false,
                vec![debug_variant("mock")],
                NonZeroU64::new(42).unwrap(),
            );
            registry.update_row("sunnys", |row| {
                if let Some(data) = &mut row.data {
                    Rc::get_mut(data).expect("seeded").unavailable = vec![Unavailable {
                        id: "1440p60".to_owned(),
                        groups: "landscape".to_owned(),
                        resolution: Some((
                            std::num::NonZeroU16::new(2560).expect("width"),
                            std::num::NonZeroU16::new(1440).expect("height"),
                        )),
                        reasons: "FR_EXAMPLE".to_owned(),
                    }];
                }
            });
            registry.set_record("sunnys", true);
            let done = compio::time::timeout(Duration::from_secs(1), jobs.recv())
                .await
                .expect("activation queued")
                .expect("queue open");
            let JobDone::Registry(job) = *done else {
                panic!("the registry queues its own work");
            };
            registry.apply(job).await;
            let pending = bus.take_pending();
            assert!(
                pending.iter().any(|broadcast| matches!(
                    &broadcast.update,
                    Update::Log(entry) if entry.message.contains("1440p60")
                )),
                "no withheld-rendition log in {pending:?}"
            );
            assert_eq!(registry.views().len(), 1, "the recording still starts");
        });
    }

    #[test]
    fn attach_is_idempotent_and_the_last_detach_releases_the_pipeline() {
        run(async {
            let bus = Bus::new();
            let (registry, _jobs) = new_registry(&bus);
            registry.seed_channel(
                "sunnys",
                7,
                false,
                vec![debug_variant("mock")],
                NonZeroU64::new(42).unwrap(),
            );

            let key = StreamKey::new(7, None);
            let first = registry.attach(&key).await.expect("attach");
            assert_eq!(first.consumers.borrow().viewers(), 1);
            // A second lane takes a second claim on the same runtime.
            let second = registry.attach(&key).await.expect("attach");
            assert!(Rc::ptr_eq(&first, &second));
            assert_eq!(second.consumers.borrow().viewers(), 2);
            assert_eq!(registry.views().len(), 1);

            registry.detach(&key);
            assert_eq!(first.consumers.borrow().viewers(), 1);
            assert_eq!(registry.views().len(), 1);
            registry.detach(&key);
            assert!(registry.views().is_empty(), "the last lane releases it");
            // A lane whose pipeline is already gone is not an error.
            registry.detach(&key);

            assert!(matches!(
                registry.attach(&StreamKey::new(8, None)).await,
                Err(RpcError::NotFound)
            ));
        });
    }

    #[test]
    fn the_primary_recording_follows_the_broadcast_orientation() {
        // Dual format: the landscape source is the primary and portrait is the
        // second recording. Portrait only: portrait *is* the primary, and there
        // is no other orientation to add.
        let dual = vec![debug_variant("mock"), debug_portrait_variant("mock")];
        assert_eq!(
            best_variant(&dual).map(|variant| &variant.kind),
            Some(&VariantKind::Landscape)
        );
        let portrait_only = vec![debug_portrait_variant("mock")];
        assert_eq!(
            best_variant(&portrait_only).map(|variant| &variant.kind),
            Some(&VariantKind::Portrait)
        );
        assert!(
            other_orientation(&VariantKind::Portrait)
                .is_some_and(|kind| kind == VariantKind::Landscape)
        );
        assert!(other_orientation(&VariantKind::Audio).is_none());
    }

    #[test]
    fn quality_selects_the_variant_and_none_takes_the_first() {
        let variants = vec![
            debug_variant("mock"),
            Variant {
                id: "audio_only".into(),
                ..debug_variant("mock")
            },
        ];
        assert_eq!(
            choose_variant(&variants, Some(&QualityRef::exact("audio_only")))
                .map(|variant| variant.id.as_ref()),
            Some("audio_only")
        );
        assert_eq!(
            choose_variant(&variants, None).map(|variant| variant.id.as_ref()),
            Some("1080p")
        );
        assert!(choose_variant(&variants, Some(&QualityRef::exact("720p60"))).is_none());
    }
}
