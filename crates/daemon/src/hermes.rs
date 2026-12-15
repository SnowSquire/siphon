//! Hermes pubsub: the batched baseline, the websocket lifecycle (welcome,
//! keepalives, reconnect backoff), subscription replay and the transitions the
//! client turns into notifications.
//!
//! The daemon decides nothing about notifications: it publishes `StreamEvent`s
//! (live, offline, title, game) with the row at that moment, and the client
//! applies its own switches and word filter.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::StreamEventKind;
use siphon_shared::riffle::Update;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::app::JobDone;
use crate::gql;
use crate::gql::Baseline;
use crate::gql::ChannelDetail;
use crate::gql::GqlError;
use crate::gql::StreamGame;
use crate::http::ws::WsStream;
use crate::time::now_iso;
use crate::utils::Generation;
use crate::utils::NanoId;

/// One channel's bounded GQL identity retry after a `stream-up` (see
/// `HERMES_LIVE_RETRY_DELAYS`): how many re-asks have been scheduled, and
/// the generation the pending one was armed with, so a superseded timer is
/// ignored when it wakes.
pub struct LiveRetry {
    pub attempts: usize,
    pub epoch: Generation,
}

/// The Hermes subsystem's state, owned by `App` as one field: the socket
/// lifecycle, the make-before-break candidate, session/resume identity,
/// subscription handles, and live-refresh retries. Its handlers are the
/// `impl App` blocks in this module.
pub struct HermesState {
    pub socket: Hermes,
    /// The make-before-break replacement socket, while one is being
    /// brought up alongside the current one.
    pub pending: Option<PendingConnection>,
    /// Epoch source for pending sockets: bumped per attempt, carried by
    /// the candidate and its jobs so a superseded one is recognizable.
    pub pending_epoch: Generation,
    /// The current session has answered `authenticate` ok, so OAuth
    /// topics may be subscribed. Reset on every fresh session.
    pub authenticated: bool,
    /// The session the current socket welcomed into, once it has
    /// welcomed. A replacement welcome reporting the same id resumes
    /// the session (subscriptions carry over server-side); a different
    /// one resets them.
    pub session_id: Option<String>,
    /// The welcome's session-resume URL, used verbatim (plus
    /// `lastMessageId`) when reconnecting inside the recovery window.
    /// A credential — never logged.
    pub recovery_url: Option<String>,
    /// When the current socket last went away; bounds the recovery window.
    pub socket_closed_at: Option<Instant>,
    /// The last server envelope id seen on any socket, for `lastMessageId`.
    pub last_message_id: Option<String>,
    /// Cross-socket envelope dedupe for the make-before-break overlap.
    pub envelopes: EnvelopeCache,
    /// Delayed GQL re-asks for channels announced live but not yet named
    /// by GQL, keyed by channel id.
    pub retries: HashMap<u64, LiveRetry>,
    pub sub_ids: HashMap<Topic, SubEntry>,
    pub sub_gen: Generation,
    /// Subscription handles the server told us already exist (SUB004),
    /// awaiting their unsubscribe acks before fresh subscribes.
    pub pending_unsubscribes: Vec<(NanoId, Topic)>,
    /// Whether the socket should connect (off in debug unless a stand-in
    /// endpoint is configured).
    pub enabled: bool,
}

/// The endpoint to connect to. `SIPHON_HERMES_URL` points the daemon at the mock
/// server (or any other stand-in) without a rebuild, which is how debug mode
/// reaches the mock's socket: it listens on its own port, not beside the HTTP
/// edge `--debug` names.
pub fn url() -> String {
    std::env::var("SIPHON_HERMES_URL").unwrap_or_else(|_| crate::constants::HERMES_URL.to_owned())
}
use crate::constants::HERMES_KEEPALIVE_MISSES as KEEPALIVE_MISSED_LIMIT;
use crate::constants::HERMES_MAX_RECONNECT_DELAY as MAX_RECONNECT_DELAY;
use crate::constants::HERMES_STABLE_UP as STABLE_UP;
use crate::constants::HERMES_WELCOME_TIMEOUT as WELCOME_TIMEOUT;

/// The Hermes socket's state.
///
/// These used to be separate fields (`socket`, `welcomed`, `connecting`,
/// `last_message`, `connected_at`, `keepalive_secs`, `reconnect_at`,
/// `reconnect_attempt`), and nothing stopped them from disagreeing. As one
/// value, "welcomed without a socket" and "connecting while connected" are not
/// representable.
pub enum Hermes {
    /// No socket: the next attempt is due at `retry_at`.
    Down { retry_at: Instant, attempt: u32 },
    /// The connect job is running.
    Connecting { attempt: u32 },
    /// A socket is up.
    Open(Open),
}

/// The state of one live Hermes socket.
pub struct Open {
    pub socket: WsStream,
    /// The welcome arrived, so keepalives rather than the welcome deadline
    /// apply.
    pub welcomed: bool,
    /// When the handshake finished. The reconnect backoff resets on how long a
    /// connection *stayed up*, never on `welcome`: a socket that dies just
    /// after the handshake is a flapping one.
    pub since: Instant,
    /// When the last frame of any kind arrived.
    pub last_message: Instant,
    pub keepalive: Duration,
    /// The backoff attempt that produced this socket.
    pub attempt: u32,
    /// Frames decoded on this socket.
    pub frames_received: u32,
    /// The `type` of the last frame seen, for disconnect diagnosis.
    pub last_frame_kind: &'static str,
}

impl Hermes {
    pub const fn attempt(&self) -> u32 {
        match self {
            Self::Down { attempt, .. } | Self::Connecting { attempt } => *attempt,
            Self::Open(open) => open.attempt,
        }
    }

    pub const fn open(&self) -> Option<&Open> {
        match self {
            Self::Open(open) => Some(open),
            Self::Down { .. } | Self::Connecting { .. } => None,
        }
    }

    pub const fn open_mut(&mut self) -> Option<&mut Open> {
        match self {
            Self::Open(open) => Some(open),
            Self::Down { .. } | Self::Connecting { .. } => None,
        }
    }

    pub fn socket_mut(&mut self) -> Option<&mut WsStream> {
        self.open_mut().map(|open| &mut open.socket)
    }

    pub const fn welcomed(&self) -> bool {
        matches!(self, Self::Open(Open { welcomed: true, .. }))
    }
}

/// Which socket a frame arrived on, for the make-before-break overlap: the
/// current socket, or the pending replacement identified by its epoch so a
/// superseded candidate's late frames are dropped by the epoch check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketSource {
    Active,
    Pending(Generation),
}

/// A replacement socket being brought up while the current one still serves
/// (the server's `reconnect` message): connecting, or connected and waiting
/// for its `welcome`. Living outside `Hermes` so the current socket's
/// lifecycle (including a disconnect that promotes this one) never has to
/// drop it on the floor.
pub enum PendingConnection {
    Connecting { epoch: Generation },
    Connected(Box<PendingSocket>),
}

impl PendingConnection {
    pub(crate) const fn epoch(&self) -> Generation {
        match self {
            Self::Connecting { epoch } => *epoch,
            Self::Connected(socket) => socket.epoch,
        }
    }

    pub(crate) fn socket_mut(&mut self) -> Option<&mut WsStream> {
        match self {
            Self::Connecting { .. } => None,
            Self::Connected(socket) => Some(&mut socket.socket),
        }
    }
}

/// The state of one pending Hermes socket, mirroring `Open` minus the
/// backoff attempt (the attempt belongs to the current socket: a promoted
/// pending inherits it, because promoting is not a fresh start).
pub struct PendingSocket {
    pub socket: WsStream,
    pub epoch: Generation,
    /// When the handshake finished; becomes the promoted socket's `since`.
    pub since: Instant,
    /// When the last frame of any kind arrived on this socket.
    pub last_message: Instant,
    /// The keepalive before this socket's welcome says what it actually is.
    pub keepalive: Duration,
    /// Frames decoded on this socket.
    pub frames_received: u32,
    /// The `type` of the last frame seen on this socket.
    pub last_frame_kind: &'static str,
}

/// Recent server envelope ids, for cross-socket dedupe during the
/// make-before-break overlap: the server may deliver the same notification
/// on both sockets while the session migrates, and the official client
/// drops the second copy by envelope id. FIFO-evicted at the cache size so
/// the set is one fixed-size ring of ids, allocated by the messages
/// themselves.
pub struct EnvelopeCache {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl EnvelopeCache {
    pub(crate) fn new() -> Self {
        Self {
            seen: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    /// Records `id`; false when it was already recorded (a duplicate).
    pub(crate) fn note(&mut self, id: &str) -> bool {
        if !self.seen.insert(id.to_owned()) {
            return false;
        }
        self.order.push_back(id.to_owned());
        if self.order.len() > crate::constants::HERMES_ENVELOPE_CACHE
            && let Some(evicted) = self.order.pop_front()
        {
            self.seen.remove(&evicted);
        }
        true
    }
}

/// The keepalive before the server's welcome says what it actually is.
pub const DEFAULT_KEEPALIVE: Duration = Duration::from_secs(15);

/// One Hermes pubsub subscription: title/game updates or live/viewer updates
/// for a channel. The subscription id stays in the app; every welcome replays
/// the whole map.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Topic {
    BroadcastSettingsUpdate(u64),
    VideoPlaybackById(u64),
    /// The signed-in account's points ledger (`community-points-user-v1`).
    CommunityPointsUser(u64),
    /// The signed-in account's streak milestones (`viewer-milestones`).
    ViewerMilestones(u64),
    /// A channel's pinned-chat updates (`pinned-chat-updates-v1`).
    PinnedChatUpdates(u64),
    /// A channel's prediction events (`predictions-channel-v1`).
    PredictionsChannel(u64),
    /// A channel's poll events (`polls`).
    Polls(u64),
    /// The signed-in account's own prediction bets (`predictions-user-v1`).
    PredictionsUser(u64),
}

impl Topic {
    pub const fn for_channel(id: u64) -> [Self; 2] {
        [
            Self::BroadcastSettingsUpdate(id),
            Self::VideoPlaybackById(id),
        ]
    }

    /// Whether subscribing needs an authenticated session first: the
    /// server rejects OAuth topics before `authenticate` answers ok.
    pub const fn is_oauth(&self) -> bool {
        matches!(
            self,
            Self::CommunityPointsUser(_) | Self::ViewerMilestones(_) | Self::PredictionsUser(_)
        )
    }
}

impl core::fmt::Display for Topic {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BroadcastSettingsUpdate(id) => write!(f, "broadcast-settings-update.{id}"),
            Self::VideoPlaybackById(id) => write!(f, "video-playback-by-id.{id}"),
            Self::CommunityPointsUser(id) => write!(f, "community-points-user-v1.{id}"),
            Self::ViewerMilestones(id) => write!(f, "viewer-milestones.{id}"),
            Self::PinnedChatUpdates(id) => write!(f, "pinned-chat-updates-v1.{id}"),
            Self::PredictionsChannel(id) => write!(f, "predictions-channel-v1.{id}"),
            Self::Polls(id) => write!(f, "polls.{id}"),
            Self::PredictionsUser(id) => write!(f, "predictions-user-v1.{id}"),
        }
    }
}

/// One Hermes pubsub registration: the server-issued id, which send attempt it
/// belongs to, and whether the server confirmed it. Attempt 0 means never
/// sent, which no timeout can match.
#[derive(Clone, Copy)]
pub struct SubEntry {
    pub sub_id: NanoId,
    pub attempt: Generation,
    pub state: SubState,
}

/// `SUB004`: the topic already has a subscription, named in
/// `existingSubscriptionId`. Adopting that id keeps its notifications mapped.
const SUBSCRIPTION_EXISTS: &str = "SUB004";

/// Server-side subscription failures worth retrying. `SUB007` is auth, and the
/// other `SUB00x` codes are client bugs, so replaying the socket would only
/// repeat them.
fn retryable_subscription_error(code: &str) -> bool {
    matches!(code, "ERR001" | "ERR002" | "SUB006")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SubState {
    Pending,
    Accepted,
    Rejected,
}

/// Outcome of one socket attempt. The GQL baseline is deliberately not part of
/// it: a failed fetch must retry on its own minute clock instead of being
/// repeated at the socket reconnect's 500 ms–15 s backoff.
pub struct ConnectOutcome {
    pub socket: Option<WsStream>,
}

/// Outcome of one GQL baseline attempt.
pub struct BaselineOutcome {
    pub ids: Vec<u64>,
    pub result: Result<gql::FetchedChannels, GqlError>,
}

impl App {
    /// Opens the Hermes socket using the channels already known. A baseline
    /// that has not landed yet is a separate job; the socket can welcome and
    /// subscribe as soon as the details arrive.
    pub fn start_connect(&mut self) {
        let attempt = self.hermes_state.socket.attempt();
        self.hermes_state.socket = Hermes::Connecting { attempt };
        let (url, resumed) = self.connect_url();
        self.spawn_job(async move {
            if resumed {
                // The recovery URL carries a session-resume credential in
                // its query: never log it.
                tracing::info!(target: "hermes", "connecting to hermes (session recovery)");
            } else {
                tracing::info!(target: "hermes", "connecting to {url}");
            }
            let socket = match WsStream::connect(&url).await {
                Ok(socket) => {
                    tracing::info!(target: "hermes", "connected, waiting for welcome");
                    Some(socket)
                }
                Err(error) => {
                    tracing::info!(target: "hermes", "connect failed: {error}");
                    None
                }
            };
            JobDone::ConnectFinished(Box::new(ConnectOutcome { socket }))
        });
    }

    /// Starts one GQL baseline fetch, at most one at a time. A baseline is
    /// owed at startup and at every welcome; a failed one retries every minute
    /// until it succeeds, even across a healthy socket. Once it succeeds the
    /// clock parks, so a stable connection is never polled.
    pub(crate) fn start_baseline_refresh(&mut self) {
        if matches!(self.channels_state.baseline, Baseline::Fetching) {
            return;
        }
        let mut ids: Vec<u64> = self
            .config
            .channels
            .iter()
            .map(|channel| channel.id)
            .collect();
        for id in self.channels_state.by_id.keys() {
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        if ids.is_empty() {
            self.channels_state.baseline = Baseline::Idle;
            return;
        }
        self.channels_state.baseline = Baseline::Fetching;
        let client = std::rc::Rc::clone(&self.client);
        let client_id = self.client_id.clone();
        self.spawn_job(async move {
            let result = gql::fetch_channels(&client, client_id.as_deref(), &ids).await;
            JobDone::BaselineRefreshed(Box::new(BaselineOutcome { ids, result }))
        });
    }

    pub(crate) fn schedule_baseline_retry(&mut self) {
        self.channels_state.baseline = Baseline::Due {
            at: Instant::now() + crate::constants::HERMES_BASELINE_RETRY,
        };
        tracing::info!(
            target: "hermes",
            "retrying the GQL baseline in {:?}",
            crate::constants::HERMES_BASELINE_RETRY
        );
    }

    /// Called from the loop's tick: a required baseline is retried on its
    /// minute deadline until one fetch succeeds.
    pub(crate) fn maybe_baseline_refresh(&mut self) {
        if self.channels_state.baseline.due(
            matches!(self.hermes_state.socket, Hermes::Connecting { .. }),
            Instant::now(),
        ) {
            self.start_baseline_refresh();
        }
    }

    /// Applies a finished socket attempt. Channel details are owned by the
    /// baseline job, so reconnecting never waits on a GQL round trip that may
    /// be the very thing failing.
    pub(crate) async fn complete_connect(&mut self, outcome: ConnectOutcome) {
        let Hermes::Connecting { attempt } = self.hermes_state.socket else {
            tracing::warn!(target: "hermes", "a connect finished while no connect was running");
            return;
        };
        let ConnectOutcome { socket } = outcome;
        let mut socket = socket;
        if self.channels_state.by_id.is_empty() {
            if let Some(mut stray) = socket.take() {
                let _ = stray.close(1000, "").await;
            }
            tracing::info!(
                target: "hermes",
                "no channels resolved yet, waiting for the GQL baseline"
            );
            self.schedule_reconnect(None, attempt);
            self.publish_no_channels();
            return;
        }
        let ids: Vec<u64> = self.channels_state.by_id.keys().copied().collect();
        for id in ids {
            self.ensure_subs(id);
        }
        let Some(live) = socket else {
            self.schedule_reconnect(None, attempt);
            self.publish_conn_health();
            return;
        };
        let now = Instant::now();
        self.hermes_state.socket = Hermes::Open(Open {
            socket: live,
            welcomed: false,
            since: now,
            last_message: now,
            keepalive: DEFAULT_KEEPALIVE,
            attempt,
            frames_received: 0,
            last_frame_kind: "none",
        });
        self.monitor_live_channels();
    }

    /// Applies a finished GQL baseline. This is the only path that replaces a
    /// cached title/game/live wholesale, so a failed one is retried on its own
    /// minute deadline rather than at the socket reconnect's backoff.
    pub(crate) async fn complete_baseline(&mut self, outcome: BaselineOutcome) {
        let BaselineOutcome { ids, result } = outcome;
        self.channels_state.baseline = Baseline::Idle;
        match result {
            Ok(fetched) => {
                let gql::FetchedChannels {
                    users: channels,
                    impossibles,
                } = fetched;
                self.report_impossibles(impossibles);
                if channels.is_empty() {
                    self.impossible("GQL returned no channels for the baseline", None, None);
                    self.schedule_baseline_retry();
                    return;
                }
                let wanted: HashSet<u64> = self
                    .config
                    .channels
                    .iter()
                    .map(|channel| channel.id)
                    .collect();
                let fresh: Vec<ChannelDetail> = channels
                    .into_iter()
                    .filter(|channel| wanted.contains(&channel.id))
                    .collect();
                let seen: HashSet<u64> = fresh.iter().map(|channel| channel.id).collect();
                for channel in fresh {
                    let id = channel.id;
                    let live = channel.live;
                    self.track_channel(channel);
                    self.ensure_subs(id);
                    // A baseline that lands after `welcome` must send its own
                    // subscribes, or the topics would sit Pending forever.
                    if self.hermes_state.socket.welcomed() {
                        self.subscribe_channel(id).await;
                    }
                    if live {
                        self.spawn_points_context(id);
                    }
                }
                let missing: Vec<u64> = ids
                    .into_iter()
                    .filter(|id| wanted.contains(id) && !seen.contains(id))
                    .collect();
                if !missing.is_empty() {
                    self.apply_prune_ids(&missing);
                }
                self.monitor_live_channels();
            }
            Err(error) => {
                self.bus.log(
                    LogLevel::Error,
                    "hermes",
                    format!("GQL baseline failed: {error}"),
                );
                tracing::error!(target: "hermes", "GQL baseline failed: {error}");
                self.schedule_baseline_retry();
            }
        }
    }

    /// Hermes will not replay `stream-up` for a channel that was already live
    /// when the baseline landed, so its recorder starts here. Idempotent.
    fn monitor_live_channels(&self) {
        let live_logins: Vec<String> = self
            .config
            .channels
            .iter()
            .filter(|channel| channel.record)
            .filter(|channel| {
                self.channels_state
                    .by_id
                    .get(&channel.id)
                    .is_some_and(|detail| detail.live)
            })
            .map(|channel| channel.login.clone())
            .collect();
        for login in live_logins {
            self.registry.monitor_live(&login);
        }
    }

    /// Logs a state Twitch is not supposed to produce and that we cannot
    /// assert on here: we have no access to its backend to verify the premise.
    /// The log is the evidence when the row later looks impossible.
    fn impossible(&self, what: &str, login: Option<String>, stream_id: Option<NonZeroU64>) {
        let message = format!("impossible: {what}");
        tracing::error!(target: "hermes", "{message}");
        self.bus
            .log_channel(LogLevel::Error, "hermes", message, login, stream_id);
    }

    /// Surfaces GQL parse impossibilities the same way `impossible` surfaces
    /// Hermes ones: a bus log entry the UI shows (the parse already logged
    /// them to the daemon log at fetch time). Every `impossible:` gets a
    /// notification, whichever layer found it.
    pub(crate) fn report_impossibles(&self, notes: Vec<gql::ImpossibleNote>) {
        for note in notes {
            self.bus
                .log_channel(LogLevel::Error, "gql", note.message, note.login, None);
        }
    }

    /// The persisted follow entry for one channel, if there is one.
    ///
    /// Cloned because callers hold a mutable borrow of `channels` when they
    /// build the view, and a view needs both sides.
    pub(crate) fn channel_config(&self, id: u64) -> Option<siphon_shared::riffle::Channel> {
        self.config
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .cloned()
    }

    /// Starts one avatar download, if this channel does not have one.
    fn ensure_avatar(&mut self, id: u64, url: &str) {
        if url.is_empty() || !self.channels_state.avatars_pending.insert(id) {
            return;
        }
        let client = std::rc::Rc::clone(&self.client);
        let url = url.to_owned();
        self.spawn_job(async move {
            JobDone::AvatarCached(id, crate::avatar::ensure(&client, &url).await)
        });
    }

    /// Tracks a fresh resolve, logging stream identity when it moved.
    pub fn track_channel(&mut self, mut user: ChannelDetail) {
        let id = user.id;
        let old = self.channels_state.by_id.get(&id);
        let last_seen = old.and_then(|detail| detail.last_stream_id);
        let was_announced = old.is_some_and(|detail| detail.live_announced);
        let old_announced_id = old.and_then(|detail| detail.announced_stream_id);
        // A GQL fetch naming a broadcast we have not announced is a live
        // transition even when the row already reads live: Twitch need not send
        // a fresh `stream-up` for a restream or one we missed while offline.
        // The already-announced cases are carved out in `live_announcement`:
        // `stream-up` publishes before GQL knows the id, so the first fetch to
        // name this broadcast adopts it silently instead of announcing twice.
        let announce =
            live_announcement(was_announced, old_announced_id, last_seen, user.stream_id);
        // A refresh replaces the whole detail; the cached picture is still the
        // same person, so do not make the row fall back to initials for it.
        if user.avatar.is_none() {
            user.avatar = old.and_then(|old| old.avatar);
        }
        if should_log_stream(old, &user) {
            let started = user
                .stream_start
                .map_or_else(|| "an unknown time".to_owned(), crate::time::format_iso_ms);
            tracing::info!(
                target: "hermes",
                "stream {}({}): stream_id={} started={started}",
                user.login,
                user.id,
                stream_id_label(user.stream_id),
            );
            self.bus.log_channel(
                LogLevel::Info,
                "hermes",
                format!(
                    "{} stream {} started at {started}",
                    user.login,
                    stream_id_label(user.stream_id)
                ),
                Some(user.login.clone()),
                user.stream_id,
            );
        }
        // Keep the last id even when this fetch says offline: `stream-down`
        // clears the current one, and that must not erase what we announced.
        user.last_stream_id = user.stream_id.or(last_seen);
        // Carry the announcement across this wholesale replace: a lagging
        // offline fetch must not reset it, or the next fetch to name the
        // broadcast would announce the same stream a second time. When this
        // fetch is the first to name the announced broadcast, adopt its id.
        user.live_announced = was_announced || announce;
        user.announced_stream_id = if announce {
            user.stream_id
        } else if was_announced {
            user.stream_id.or(old_announced_id)
        } else {
            old_announced_id
        };
        let config = self.channel_config(id);
        let avatar_url = user.profile_image_url.clone();
        let needs_avatar = user.avatar.is_none();
        let view = user.view(config.as_ref());
        self.bus
            .publish(Update::ChannelUpsert(Box::new(view.clone())));
        self.channels_state.by_id.insert(id, user);
        if announce {
            self.publish_event(StreamEventKind::Live, None, view);
        }
        if needs_avatar {
            self.ensure_avatar(id, &avatar_url);
        }
    }

    /// Registers a channel's two topics if not registered already.
    pub fn ensure_subs(&mut self, id: u64) {
        for topic in Topic::for_channel(id) {
            if !self.hermes_state.sub_ids.contains_key(&topic) {
                self.hermes_state.sub_ids.insert(
                    topic,
                    SubEntry {
                        sub_id: self.rng.nano_id(),
                        attempt: Generation::default(),
                        state: SubState::Pending,
                    },
                );
            }
        }
    }

    /// Drops one id's row and topics, returning the removed subscriptions for
    /// unsubscribing.
    pub fn drop_channel(&mut self, id: u64) -> Vec<(NanoId, Topic)> {
        let mut removed = Vec::new();
        for topic in Topic::for_channel(id) {
            if let Some(entry) = self.hermes_state.sub_ids.remove(&topic) {
                removed.push((entry.sub_id, topic));
            }
        }
        self.channels_state.by_id.remove(&id);
        removed
    }

    /// Drops the socket and backs off, recording why — unless a connected
    /// make-before-break candidate is waiting, which is promoted instead
    /// and whose welcome decides whether subscriptions replay.
    pub(crate) async fn on_disconnect(&mut self, cause: &'static str) {
        let (up, since_last, last_frame, frames, attempt) = match &self.hermes_state.socket {
            Hermes::Open(open) => (
                Some(open.since.elapsed()),
                open.last_message.elapsed(),
                open.last_frame_kind,
                open.frames_received,
                open.attempt,
            ),
            Hermes::Connecting { attempt } | Hermes::Down { attempt, .. } => {
                (None, Duration::ZERO, "none", 0, *attempt)
            }
        };
        if let Hermes::Open(open) = &mut self.hermes_state.socket {
            let _ = open.socket.close(1000, "").await;
        }
        // The one line that says why a socket went away: `since_last_ms` is the
        // gap to the previous frame, `last_frame` what that frame was, `frames`
        // how much arrived at all. Together they separate "never spoke" from
        // "spoke, then went quiet" from "died mid-conversation".
        tracing::info!(
            target: "hermes",
            cause,
            attempt,
            up_ms = up.map_or(0, |up| u64::try_from(up.as_millis()).unwrap_or(u64::MAX)),
            since_last_ms = u64::try_from(since_last.as_millis()).unwrap_or(u64::MAX),
            last_frame,
            frames,
            "hermes disconnect"
        );
        // Make-before-break: a connected replacement takes over instead of
        // a reconnect gap. A merely-connecting candidate stays queued in
        // `pending_hermes` and is adopted (or fails) on its own completion.
        if let Some(pending) = self.take_pending_connected() {
            tracing::info!(
                target: "hermes",
                cause,
                "promoted pending hermes socket; no reconnect gap"
            );
            self.adopt_pending(*pending);
            return;
        }
        self.hermes_state.authenticated = false;
        self.schedule_reconnect(up, attempt);
        self.bus.log(
            LogLevel::Error,
            "hermes",
            "disconnected from Twitch, reconnecting",
        );
        self.publish_conn_health();
    }

    /// `up` is how long the socket that just went away had been up, or `None`
    /// when the attempt failed before there was a socket.
    fn schedule_reconnect(&mut self, up: Option<Duration>, attempt: u32) {
        // A connection that stayed up long enough is not a flapping one, so the
        // next failure starts from the floor again. Resetting on `welcome`
        // instead made a socket that dies just after the handshake reconnect
        // every 500 ms, forever.
        let attempt = if up.is_some_and(|up| up >= STABLE_UP) {
            1
        } else {
            attempt.saturating_add(1)
        };
        let delay = Duration::from_millis(500)
            .saturating_mul(1 << (attempt.min(10) - 1))
            .min(MAX_RECONNECT_DELAY);
        tracing::info!(
            target: "hermes",
            "disconnected, reconnecting in {delay:?} (attempt {attempt})"
        );
        self.hermes_state.socket = Hermes::Down {
            retry_at: Instant::now() + delay,
            attempt,
        };
        // Bounds the recovery window: a reconnect inside it resumes the
        // session from the last welcome's recovery URL instead of starting
        // a fresh one.
        self.hermes_state.socket_closed_at = Some(Instant::now());
    }

    /// The URL the next fresh connect should use: the last welcome's
    /// recovery URL (plus `lastMessageId`, so the server can replay what
    /// was missed) while inside the recovery window, else the plain
    /// endpoint. The bool marks a credential-bearing URL that must not be
    /// logged.
    fn connect_url(&self) -> (String, bool) {
        let fresh = self
            .hermes_state
            .socket_closed_at
            .is_some_and(|closed| closed.elapsed() <= crate::constants::HERMES_RECOVERY_WINDOW);
        if fresh && let Some(recovery) = &self.hermes_state.recovery_url {
            let separator = if recovery.contains('?') { "&" } else { "?" };
            return self.hermes_state.last_message_id.as_ref().map_or_else(
                || (recovery.clone(), true),
                |id| {
                    (
                        format!("{recovery}{separator}lastMessageId={}", percent_encode(id)),
                        true,
                    )
                },
            );
        }
        (url(), false)
    }

    /// Starts a make-before-break replacement connect to a server-supplied
    /// reconnect URL, used verbatim. False when a candidate is already in
    /// flight. The URL carries a session credential: it is never logged.
    fn start_pending_connect(&mut self, url: String) -> bool {
        if self.hermes_state.pending.is_some() {
            return false;
        }
        let epoch = self.hermes_state.pending_epoch.bump();
        self.hermes_state.pending = Some(PendingConnection::Connecting { epoch });
        self.spawn_job(async move {
            tracing::info!(target: "hermes", "connecting replacement hermes socket");
            let socket = match WsStream::connect(&url).await {
                Ok(socket) => {
                    tracing::info!(target: "hermes", "replacement connected, waiting for welcome");
                    Some(socket)
                }
                Err(error) => {
                    tracing::info!(target: "hermes", "replacement connect failed: {error}");
                    None
                }
            };
            JobDone::PendingConnectFinished(epoch, socket)
        });
        true
    }

    /// Applies a finished replacement connect. A stale epoch (superseded or
    /// already dropped) closes its socket and changes nothing; a live one
    /// is stored, and adopted at once if the current socket has already
    /// gone away (its welcome then drives the normal welcome path).
    pub(crate) async fn complete_pending_connect(
        &mut self,
        epoch: Generation,
        socket: Option<WsStream>,
    ) {
        let current = matches!(
            &self.hermes_state.pending,
            Some(PendingConnection::Connecting { epoch: live }) if *live == epoch
        );
        if !current {
            if let Some(mut stray) = socket {
                let _ = stray.close(1000, "").await;
            }
            return;
        }
        let Some(socket) = socket else {
            self.hermes_state.pending = None;
            tracing::info!(
                target: "hermes",
                "replacement socket failed to connect; keeping the current one"
            );
            return;
        };
        let now = Instant::now();
        self.hermes_state.pending = Some(PendingConnection::Connected(Box::new(PendingSocket {
            socket,
            epoch,
            since: now,
            last_message: now,
            keepalive: DEFAULT_KEEPALIVE,
            frames_received: 0,
            last_frame_kind: "none",
        })));
        if !matches!(self.hermes_state.socket, Hermes::Open(_))
            && let Some(pending) = self.take_pending_connected()
        {
            self.adopt_pending(*pending);
        }
    }

    /// Takes the connected candidate out, leaving a connecting one in place.
    fn take_pending_connected(&mut self) -> Option<Box<PendingSocket>> {
        match self.hermes_state.pending.take() {
            Some(PendingConnection::Connected(socket)) => Some(socket),
            other => {
                self.hermes_state.pending = other;
                None
            }
        }
    }

    /// Drops the candidate with this epoch, if it is still the live one.
    pub(crate) fn drop_pending(&mut self, epoch: Generation) {
        if matches!(&self.hermes_state.pending, Some(p) if p.epoch() == epoch) {
            self.hermes_state.pending = None;
        }
    }

    /// Makes a connected candidate the current socket (unwelcomed: its
    /// welcome is still owed), inheriting the current backoff attempt.
    fn adopt_pending(&mut self, pending: PendingSocket) {
        let PendingSocket {
            socket,
            epoch: _,
            since,
            last_message,
            keepalive,
            frames_received,
            last_frame_kind,
        } = pending;
        let attempt = self.hermes_state.socket.attempt();
        self.hermes_state.socket = Hermes::Open(Open {
            socket,
            welcomed: false,
            since,
            last_message,
            keepalive,
            attempt,
            frames_received,
            last_frame_kind,
        });
        self.publish_conn_health();
    }

    /// Fires once a second: re-reads the client-trust files for the QUIC
    /// verifier, enforces the welcome timeout and drops the connection after
    /// missed keepalives.
    pub(crate) async fn on_tick(&mut self) {
        // The verifier only reads a snapshot, so the tick is the one place the
        // files become visible to it. This runs even when Hermes is down: a
        // remote client must be able to connect (or be revoked) regardless.
        self.refresh_trust().await;
        // Once a second, and before the socket check: a UI watching recordings
        // must keep getting fresh counters even while Hermes is reconnecting.
        self.publish_telemetry();
        // Retry the baseline while there is no good socket to carry changes.
        // Once Hermes is welcomed the deadline stays parked, however long the
        // socket lives.
        self.maybe_baseline_refresh();
        self.watchpoints_tick();
        let keepalive_misses = match &self.hermes_state.socket {
            Hermes::Open(open) if !open.welcomed => {
                (open.last_message.elapsed() > WELCOME_TIMEOUT).then_some(None)
            }
            Hermes::Open(open) => {
                let misses = Duration::from_secs(
                    open.keepalive
                        .as_secs()
                        .saturating_mul(KEEPALIVE_MISSED_LIMIT),
                );
                (open.last_message.elapsed() > misses).then_some(Some(misses))
            }
            Hermes::Down { .. } | Hermes::Connecting { .. } => None,
        };
        match keepalive_misses {
            Some(None) => {
                tracing::info!(target: "hermes", "no welcome within 10s, dropping connection");
                self.on_disconnect("no-welcome").await;
            }
            Some(Some(misses)) => {
                tracing::info!(
                    target: "hermes",
                    "no keepalive for {}s, dropping connection",
                    misses.as_secs()
                );
                self.on_disconnect("no-keepalive").await;
            }
            None => {}
        }
        // A replacement socket that never welcomes is no use to anyone and
        // must not linger beside a healthy current one: drop it on the same
        // welcome deadline the current socket lives by. (A welcomed
        // candidate swaps synchronously in its welcome handler, so a stored
        // one is always still owed its welcome.)
        let pending_expired = matches!(
            &self.hermes_state.pending,
            Some(PendingConnection::Connected(pending))
                if pending.last_message.elapsed() > WELCOME_TIMEOUT
        );
        if pending_expired && let Some(pending) = self.take_pending_connected() {
            let PendingSocket { socket, .. } = *pending;
            let mut socket = socket;
            let _ = socket.close(1000, "").await;
            tracing::info!(
                target: "hermes",
                "replacement socket sent no welcome, dropped it (current socket kept)"
            );
        }
    }

    pub(crate) async fn handle_message(&mut self, text: &str, source: SocketSource) {
        // A superseded candidate's late frames are stale by definition: the
        // epoch is checked before anything they carry can act.
        if let SocketSource::Pending(epoch) = source
            && !matches!(&self.hermes_state.pending, Some(p) if p.epoch() == epoch)
        {
            return;
        }
        // Any frame at all is proof the connection is alive, even a blank one.
        if text.trim().is_empty() {
            self.note_frame(source, "blank");
            return;
        }
        let Ok(message) = sonic_rs::from_str::<Value>(text) else {
            self.note_frame(source, "unparseable");
            tracing::info!(target: "hermes", "unparseable message: {text}");
            return;
        };
        let kind = message["type"].as_str();
        let frame_kind = match kind {
            Some("welcome") => "welcome",
            Some("keepalive") => "keepalive",
            Some("PING") => "PING",
            Some("reconnect") => "reconnect",
            Some("subscribeResponse") => "subscribeResponse",
            Some("unsubscribeResponse") => "unsubscribeResponse",
            Some("notification") => "notification",
            Some(_) => "other",
            None => "no-type",
        };
        self.note_frame(source, frame_kind);
        // Envelope bookkeeping: the newest id is the recovery replay cursor,
        // and an id already seen (the same message delivered on both sockets
        // during a make-before-break overlap) is dropped before it can act
        // twice.
        if let Some(id) = message["id"].as_str() {
            self.hermes_state.last_message_id = Some(id.to_owned());
            if !self.hermes_state.envelopes.note(id) {
                tracing::debug!(target: "hermes", "duplicate envelope {id} dropped");
                return;
            }
        }
        match kind {
            // Twitch's pubsub sends an application-level `{"type":"PING"}` and
            // expects a `{"type":"PONG"}` back. An unanswered one gets the
            // socket closed on us. This is not RFC 6455 ping/pong, which
            // `ws.rs` answers itself and never surfaces here.
            Some("PING") => {
                // The pong goes back on the socket that was pinged: during
                // the overlap a candidate must answer for itself.
                let sent = self.send_on(source, r#"{"type":"PONG"}"#).await;
                if let Err(error) = sent {
                    tracing::info!(target: "hermes", "pong send failed: {error}");
                    match source {
                        SocketSource::Active => self.on_disconnect("pong-send-failed").await,
                        SocketSource::Pending(epoch) => self.drop_pending(epoch),
                    }
                }
            }
            Some("welcome") => match source {
                SocketSource::Active => self.complete_active_welcome(&message).await,
                SocketSource::Pending(epoch) => {
                    self.complete_pending_welcome(epoch, &message).await;
                }
            },
            Some("reconnect") => {
                // The server is rotating this socket away and hands us the
                // replacement URL (a session credential — never logged).
                // Connect it now, alongside the current socket, and let its
                // welcome decide the swap; the current socket keeps serving
                // until then. A reconnect addressed to the replacement
                // itself supersedes it with the newest URL.
                let url = message["reconnect"]["url"]
                    .as_str()
                    .filter(|url| !url.is_empty())
                    .map(str::to_owned);
                match (source, url) {
                    (SocketSource::Active, Some(url)) => {
                        if self.start_pending_connect(url) {
                            tracing::info!(
                                target: "hermes",
                                "server requested reconnect; replacement socket connecting"
                            );
                        } else {
                            tracing::debug!(
                                target: "hermes",
                                "reconnect requested; a replacement is already in flight"
                            );
                        }
                    }
                    (SocketSource::Pending(epoch), Some(url)) => {
                        self.drop_pending(epoch);
                        self.start_pending_connect(url);
                    }
                    (_, None) => {
                        self.impossible("reconnect message without a url", None, None);
                    }
                }
            }
            Some("authenticateResponse") => {
                let result = message["authenticateResponse"]["result"].as_str();
                if result == Some("ok") {
                    tracing::info!(
                        target: "hermes",
                        "authenticated with the TV access token"
                    );
                    self.hermes_state.authenticated = true;
                    self.subscribe_oauth_pending().await;
                } else {
                    tracing::warn!(
                        target: "hermes",
                        "authenticateResponse result={result:?}"
                    );
                    // The credential we just authenticated with was
                    // rejected: it is dead for Hermes purposes, so take
                    // the one-way transition to "log in again" (which
                    // also drops this socket back to public-only).
                    self.mark_login_again("Hermes authentication was rejected", false)
                        .await;
                }
            }
            Some("keepalive") => {}
            Some("subscribeResponse") => {
                let response = &message["subscribeResponse"];
                let Some(target) = response["subscription"]["id"]
                    .as_str()
                    .and_then(NanoId::parse)
                else {
                    return;
                };
                let Some(topic) = self
                    .hermes_state
                    .sub_ids
                    .iter()
                    .find_map(|(topic, entry)| (entry.sub_id == target).then_some(*topic))
                else {
                    self.impossible(
                        "subscribeResponse named an unknown subscription id",
                        None,
                        None,
                    );
                    return;
                };
                let code = response["errorCode"].as_str();
                if response["result"].as_str() == Some("ok") {
                    if let Some(entry) = self.hermes_state.sub_ids.get_mut(&topic) {
                        entry.state = SubState::Accepted;
                    }
                    tracing::info!(target: "hermes", "subscription to {topic} accepted");
                    self.publish_conn_health();
                    return;
                }
                let detail = code.unwrap_or("no errorCode");
                if code.is_some_and(retryable_subscription_error) {
                    // Keep it Pending: the confirmation deadline armed when it
                    // was sent reconnects the socket, and the welcome replay
                    // resubscribes every topic.
                    tracing::info!(
                        target: "hermes",
                        "subscription to {topic} rejected ({detail}), retrying"
                    );
                    self.bus.log(
                        LogLevel::Info,
                        "hermes",
                        format!("subscription to {topic} rejected ({detail}), retrying"),
                    );
                } else if code == Some(SUBSCRIPTION_EXISTS) {
                    // Already subscribed under a surviving handle. The
                    // official client unsubscribes that handle and
                    // resubscribes under a fresh one, rather than adopting
                    // it — so the handle this side routes by is always one
                    // this socket created.
                    let existing = response["SUB004"]["existingSubscriptionId"]
                        .as_str()
                        .and_then(NanoId::parse);
                    match existing {
                        Some(existing_id) => {
                            let fresh = self.rng.nano_id();
                            if let Some(entry) = self.hermes_state.sub_ids.get_mut(&topic) {
                                entry.sub_id = fresh;
                                entry.state = SubState::Pending;
                            }
                            let message = json!({
                                "type": "unsubscribe",
                                "id": self.rng.nano_id(),
                                "unsubscribe": { "id": existing_id },
                                "timestamp": now_iso(),
                            });
                            self.send_message(&message).await;
                            self.subscribe(&[(fresh, topic)]).await;
                            tracing::info!(
                                target: "hermes",
                                "subscription to {topic} already existed ({detail}), \
                                 unsubscribed the surviving handle and resubscribed"
                            );
                        }
                        None => {
                            self.impossible("SUB004 without an existingSubscriptionId", None, None);
                        }
                    }
                } else {
                    if let Some(entry) = self.hermes_state.sub_ids.get_mut(&topic) {
                        entry.state = SubState::Rejected;
                    }
                    self.impossible(
                        &format!("subscription to {topic} rejected ({detail})"),
                        None,
                        None,
                    );
                    self.set_error(format!("subscription to {topic} rejected ({detail})"));
                }
                self.publish_conn_health();
            }
            Some("unsubscribeResponse") => {
                tracing::info!(target: "hermes", "unsubscribe response: {text}");
            }
            Some("notification") => self.handle_notification(&message),
            _ => tracing::info!(target: "hermes", "unknown message: {text}"),
        }
    }

    /// Records one received frame against its socket's liveness stats.
    fn note_frame(&mut self, source: SocketSource, kind: &'static str) {
        let now = Instant::now();
        match source {
            SocketSource::Active => {
                if let Some(open) = self.hermes_state.socket.open_mut() {
                    open.last_message = now;
                    open.frames_received = open.frames_received.saturating_add(1);
                    open.last_frame_kind = kind;
                }
            }
            SocketSource::Pending(epoch) => {
                if let Some(PendingConnection::Connected(pending)) =
                    self.hermes_state.pending.as_mut()
                    && pending.epoch == epoch
                {
                    pending.last_message = now;
                    pending.frames_received = pending.frames_received.saturating_add(1);
                    pending.last_frame_kind = kind;
                }
            }
        }
    }

    /// The pending socket with this epoch, if it is still the candidate.
    pub(crate) fn pending_socket_mut(&mut self, epoch: Generation) -> Option<&mut WsStream> {
        match self.hermes_state.pending.as_mut() {
            Some(pending) if pending.epoch() == epoch => pending.socket_mut(),
            _ => None,
        }
    }

    /// Sends raw text on the socket a frame arrived on (a candidate answers
    /// its own PINGs; everything else goes to the current socket).
    async fn send_on(
        &mut self,
        source: SocketSource,
        text: &str,
    ) -> Result<(), crate::http::Error> {
        let socket = match source {
            SocketSource::Active => self.hermes_state.socket.socket_mut(),
            SocketSource::Pending(epoch) => self.pending_socket_mut(epoch),
        };
        match socket {
            Some(socket) => socket.send_text(text).await,
            None => Ok(()),
        }
    }

    /// Takes the connected candidate with this epoch out.
    fn take_pending_connected_epoch(&mut self, epoch: Generation) -> Option<Box<PendingSocket>> {
        match self.hermes_state.pending.take() {
            Some(PendingConnection::Connected(socket)) if socket.epoch == epoch => Some(socket),
            other => {
                self.hermes_state.pending = other;
                None
            }
        }
    }

    /// Drops every subscription handle for a fresh session: new ids, no
    /// send confirmed on this socket yet. The server-side session this
    /// follows is a different one, so the old handles mean nothing on it.
    fn reset_subscription_ids(&mut self) {
        for entry in self.hermes_state.sub_ids.values_mut() {
            entry.sub_id = self.rng.nano_id();
            entry.attempt = Generation::default();
            entry.state = SubState::Pending;
        }
    }

    /// Session identity for a welcome: whether it resumes the session the
    /// previous welcome established (`Some` and equal). A welcome with no
    /// session id (a stand-in server) never counts as a resume.
    fn session_resumed(&self, session_new: Option<&str>) -> bool {
        session_new.is_some_and(|new| self.hermes_state.session_id.as_deref() == Some(new))
    }

    /// Applies the current socket's welcome: captures the session identity
    /// and recovery URL, then either trusts the resumed session (same id:
    /// subscriptions and auth carried over server-side, nothing to replay
    /// and no baseline owed) or resets onto the new session (fresh handles
    /// when the id changed, replay, baseline).
    async fn complete_active_welcome(&mut self, message: &Value) {
        let welcome = &message["welcome"];
        let keepalive = welcome["keepaliveSec"].as_u64().unwrap_or(15);
        let (session_new, recovery_new) = welcome_session_fields(welcome);
        let resumed = self.session_resumed(session_new.as_deref());
        let changed = self.hermes_state.session_id.is_some() && !resumed;
        self.hermes_state.session_id = session_new;
        self.hermes_state.recovery_url = recovery_new;
        let summary = match self.hermes_state.socket.open_mut() {
            Some(open) if open.attempt == 0 => {
                open.welcomed = true;
                open.keepalive = Duration::from_secs(keepalive);
                "Hermes connected"
            }
            Some(open) => {
                open.welcomed = true;
                open.keepalive = Duration::from_secs(keepalive);
                "Hermes reconnected"
            }
            None => "Hermes reconnected",
        };
        tracing::info!(target: "hermes", "welcome: keepalive={keepalive}s");
        self.publish_conn_health();
        tracing::info!(
            target: "hermes",
            "{summary}, watching {} channel(s)",
            self.channels_state.by_id.len()
        );
        if resumed {
            tracing::info!(
                target: "hermes",
                "session resumed; subscriptions carried over"
            );
            return;
        }
        if changed {
            self.reset_subscription_ids();
        }
        // Authenticate before the subscription batch (the protocol's
        // order): a fresh session is not authenticated yet, and the
        // OAuth topics gate on this.
        self.hermes_state.authenticated = false;
        self.send_authenticate().await;
        self.resubscribe_all().await;
        // A fresh session owes a successful GQL baseline: live events alone
        // cannot refresh a title that went stale while we were away, and a
        // resumed session's replay has no equivalent here. The minute clock
        // stays armed until one fetch succeeds, even on a healthy socket.
        self.channels_state.baseline = Baseline::Due { at: Instant::now() };
        self.maybe_baseline_refresh();
    }

    /// Applies the replacement socket's welcome — the make-before-break
    /// swap, atomically between loop iterations: the candidate's socket
    /// becomes current, and the replaced socket is closed once the swap is
    /// fully dressed (resumed: nothing owed; changed: replayed onto the
    /// new socket first). Unlike the web client we do not orphan the old
    /// socket for the server to retire; we close it ourselves.
    async fn complete_pending_welcome(&mut self, epoch: Generation, message: &Value) {
        let welcome = &message["welcome"];
        let keepalive = welcome["keepaliveSec"].as_u64().unwrap_or(15);
        let (session_new, recovery_new) = welcome_session_fields(welcome);
        let resumed = self.session_resumed(session_new.as_deref());
        let changed = self.hermes_state.session_id.is_some() && !resumed;
        let Some(pending) = self.take_pending_connected_epoch(epoch) else {
            return;
        };
        let PendingSocket {
            socket: new_socket,
            epoch: _,
            since,
            last_message,
            keepalive: _pending_keepalive,
            frames_received,
            last_frame_kind,
        } = *pending;
        let mut new_socket = Some(new_socket);
        let old_socket = match &mut self.hermes_state.socket {
            Hermes::Open(open) => {
                open.welcomed = true;
                open.keepalive = Duration::from_secs(keepalive);
                open.since = since;
                open.last_message = last_message;
                open.frames_received = frames_received;
                open.last_frame_kind = last_frame_kind;
                new_socket
                    .take()
                    .map(|socket| std::mem::replace(&mut open.socket, socket))
            }
            _ => None,
        };
        if let Some(socket) = new_socket {
            // No current socket to replace (the candidate was adopted
            // defensively elsewhere): it simply becomes current, welcomed.
            let attempt = self.hermes_state.socket.attempt();
            self.hermes_state.socket = Hermes::Open(Open {
                socket,
                welcomed: true,
                since,
                last_message,
                keepalive: Duration::from_secs(keepalive),
                attempt,
                frames_received,
                last_frame_kind,
            });
        }
        self.hermes_state.session_id = session_new;
        self.hermes_state.recovery_url = recovery_new;
        tracing::info!(target: "hermes", "welcome: keepalive={keepalive}s");
        tracing::info!(
            target: "hermes",
            "replacement socket welcomed; swapped over ({}), watching {} channel(s)",
            if resumed { "session resumed" } else { "new session" },
            self.channels_state.by_id.len()
        );
        self.publish_conn_health();
        if !resumed {
            if changed {
                self.reset_subscription_ids();
            }
            self.hermes_state.authenticated = false;
            self.send_authenticate().await;
            self.resubscribe_all().await;
            self.channels_state.baseline = Baseline::Due { at: Instant::now() };
            self.maybe_baseline_refresh();
        }
        if let Some(mut old) = old_socket {
            let _ = old.close(1000, "").await;
            tracing::info!(target: "hermes", "closed replaced hermes socket");
        }
        self.publish_conn_health();
    }

    async fn resubscribe_all(&mut self) {
        // OAuth topics wait for the authenticate response; everything
        // else replays immediately, as before.
        let pairs: Vec<(NanoId, Topic)> = self
            .hermes_state
            .sub_ids
            .iter()
            .filter(|(topic, _)| !topic.is_oauth() || self.hermes_state.authenticated)
            .map(|(topic, entry)| (entry.sub_id, *topic))
            .collect();
        self.subscribe(&pairs).await;
    }

    /// Subscribes a single channel's topics; used when a channel is added to an
    /// already-live session. Topics already sent on this socket are skipped: a
    /// baseline landing after `welcome` must not duplicate the replay's
    /// subscribes (the server answers the duplicate with `SUB004`).
    pub(crate) async fn subscribe_channel(&mut self, id: u64) {
        self.subscribe_topics(&Topic::for_channel(id)).await;
    }

    /// Sends subscribes for registered topics never yet sent on this socket.
    pub(crate) async fn subscribe_topics(&mut self, topics: &[Topic]) {
        let pairs: Vec<(NanoId, Topic)> = topics
            .iter()
            .filter_map(|topic| {
                self.hermes_state
                    .sub_ids
                    .get(topic)
                    .filter(|entry| entry.attempt == Generation::default())
                    .map(|entry| (entry.sub_id, *topic))
            })
            .collect();
        self.subscribe(&pairs).await;
    }

    /// Registers one topic if absent and subscribes it when the live socket
    /// may carry it now (public topics immediately, OAuth after `ok`).
    pub(crate) async fn register_topic(&mut self, topic: Topic) {
        if !self.hermes_state.sub_ids.contains_key(&topic) {
            self.hermes_state.sub_ids.insert(
                topic,
                SubEntry {
                    sub_id: self.rng.nano_id(),
                    attempt: Generation::default(),
                    state: SubState::Pending,
                },
            );
        }
        if self.hermes_state.socket.welcomed()
            && (!topic.is_oauth() || self.hermes_state.authenticated)
        {
            self.subscribe_topics(&[topic]).await;
        }
    }

    /// Drops one topic registration, queuing its unsubscribe for the flush.
    pub(crate) fn unregister_topic(&mut self, topic: Topic) {
        if let Some(entry) = self.hermes_state.sub_ids.remove(&topic) {
            self.hermes_state
                .pending_unsubscribes
                .push((entry.sub_id, topic));
        }
    }

    /// Sends subscribes for already-registered topics and arms one confirmation
    /// deadline per topic.
    pub(crate) async fn subscribe(&mut self, pairs: &[(NanoId, Topic)]) {
        if !pairs.is_empty() {
            tracing::info!(
                target: "hermes",
                "subscribing to {} topic(s)",
                pairs.len()
            );
        }
        for &(sub_id, topic) in pairs {
            let attempt = self.hermes_state.sub_gen.bump();
            if let Some(entry) = self.hermes_state.sub_ids.get_mut(&topic) {
                entry.attempt = attempt;
                entry.state = SubState::Pending;
            }
            self.send_subscribe(sub_id, topic).await;
            let timeout = async move {
                compio::time::sleep(WELCOME_TIMEOUT).await;
                JobDone::SubscribeCheckDue(topic, sub_id, attempt)
            };
            self.spawn_job(timeout);
        }
    }

    async fn send_subscribe(&mut self, subscription_id: NanoId, topic: Topic) {
        tracing::info!(target: "hermes", "subscribing to {topic}");
        let id = self.rng.nano_id();
        let timestamp = now_iso();
        let message = json!({
            "type": "subscribe",
            "id": id,
            "subscribe": {
                "id": subscription_id,
                "type": "pubsub",
                "pubsub": { "topic": topic.to_string() },
            },
            "timestamp": timestamp,
        });
        self.send_message(&message).await;
    }

    pub(crate) async fn send_message(&mut self, message: &Value) {
        let Some(socket) = self.hermes_state.socket.socket_mut() else {
            return;
        };
        let text = sonic_rs::to_string(message).unwrap_or_default();
        if let Err(error) = socket.send_text(&text).await {
            tracing::info!(target: "hermes", "send failed: {error}");
            self.on_disconnect("send-failed").await;
        }
    }

    /// Sends the queued unsubscribe frames now that a socket is available.
    pub(crate) async fn flush_unsubscribes(&mut self) {
        if self.hermes_state.socket.open().is_none()
            || self.hermes_state.pending_unsubscribes.is_empty()
        {
            return;
        }
        let pending = std::mem::take(&mut self.hermes_state.pending_unsubscribes);
        for (sub_id, topic) in pending {
            tracing::info!(target: "hermes", "unsubscribing from {topic}");
            let id = self.rng.nano_id();
            let timestamp = now_iso();
            let message = json!({
                "type": "unsubscribe",
                "id": id,
                "unsubscribe": { "id": sub_id },
                "timestamp": timestamp,
            });
            self.send_message(&message).await;
        }
    }

    fn handle_notification(&mut self, message: &Value) {
        let Some(target) = message["notification"]["subscription"]["id"]
            .as_str()
            .and_then(NanoId::parse)
        else {
            return;
        };
        let Some(topic) = self
            .hermes_state
            .sub_ids
            .iter()
            .find_map(|(topic, entry)| (entry.sub_id == target).then_some(*topic))
        else {
            self.impossible("notification named an unknown subscription id", None, None);
            return;
        };
        // Only confirmed subscriptions notify: welcomes replay everything, and
        // confirmations arrive after. Dropping one is intentional, but silent
        // loss is not: the log is how a missing title change is explained.
        let confirmed = matches!(
            self.hermes_state.sub_ids.get(&topic),
            Some(entry) if entry.state == SubState::Accepted
        );
        if !confirmed {
            self.impossible(
                &format!("notification on {topic} arrived before confirmation"),
                None,
                None,
            );
            return;
        }
        let Ok(pubsub) =
            sonic_rs::from_str::<Value>(message["notification"]["pubsub"].as_str().unwrap_or(""))
        else {
            self.impossible(
                &format!("notification on {topic} carried no parseable payload"),
                None,
                None,
            );
            return;
        };
        tracing::info!(
            target: "hermes",
            "notification on {topic}: {}",
            sonic_rs::to_string(&pubsub).unwrap_or_default()
        );
        match topic {
            Topic::BroadcastSettingsUpdate(id) => {
                self.on_broadcast_settings_update(id, &pubsub);
            }
            Topic::VideoPlaybackById(id) => {
                self.on_video_playback(id, &pubsub);
            }
            Topic::CommunityPointsUser(_) => {
                self.on_points_notification(&pubsub);
            }
            Topic::ViewerMilestones(_) => {
                self.on_milestones_notification(&pubsub);
            }
            Topic::PinnedChatUpdates(id) => {
                self.on_pinned_chat(id, &pubsub);
            }
            Topic::PredictionsChannel(id) => {
                self.on_prediction_event(id, &pubsub);
            }
            Topic::Polls(id) => {
                self.on_poll_event(id, &pubsub);
            }
            Topic::PredictionsUser(_) => {
                self.on_prediction_user(&pubsub);
            }
        }
    }

    fn on_broadcast_settings_update(&mut self, id: u64, pubsub: &Value) {
        let status = pubsub["status"].as_str().unwrap_or_default().to_owned();
        let old_status = pubsub["old_status"].as_str().unwrap_or_default().to_owned();
        let game = pubsub["game"]
            .as_str()
            .filter(|game| !game.is_empty())
            .map(str::to_owned);
        let old_game = pubsub["old_game"].as_str().unwrap_or_default().to_owned();
        let channel = self.channel_config(id);
        let Some(user) = self.channels_state.by_id.get(&id) else {
            self.impossible(
                "broadcast settings update for an untracked channel",
                None,
                None,
            );
            return;
        };
        let title_changed = user.stream_title.as_deref() != Some(status.as_str());
        let game_changed = game.as_deref() != user.game.as_ref().map(|game| game.name.as_str());
        let game_id = pubsub["game_id"].as_u64();
        let login = user.login.clone();
        let stream_id = user.stream_id;
        if game_changed && game_id.is_none() {
            self.impossible(
                "game changed without a game_id",
                Some(login.clone()),
                stream_id,
            );
        }
        // The notification names the new game but carries no display name.
        // Taking the old one shows the old game under the new one's id.
        let old_display_name = user
            .game
            .as_ref()
            .map_or_else(String::new, |game| game.display_name.clone());
        let game_display_name =
            game_display_name(pubsub, game_changed, game.as_deref(), &old_display_name);
        let mut changes = Vec::new();
        if title_changed {
            changes.push(format!("title → {status}"));
        }
        if game_changed {
            changes.push(format!("game → {}", game.as_deref().unwrap_or("none")));
        }
        let Some(user) = self.channels_state.by_id.get_mut(&id) else {
            return;
        };
        user.stream_title = Some(status).filter(|title| !title.is_empty());
        user.game = game.zip(game_id).map(|(name, game_id)| StreamGame {
            id: game_id,
            name,
            display_name: game_display_name,
        });
        let view = user.view(channel.as_ref());
        self.bus
            .publish(Update::ChannelUpsert(Box::new(view.clone())));
        if !changes.is_empty() {
            self.bus.log_channel(
                LogLevel::Info,
                "hermes",
                changes.join(", "),
                Some(login),
                stream_id,
            );
        }
        // One event per moved value, each carrying the old one: the client
        // decides whether either is worth a toast.
        if title_changed {
            self.publish_event(
                StreamEventKind::Title,
                Some(old_status).filter(|old| !old.is_empty()),
                view.clone(),
            );
        }
        if game_changed {
            self.publish_event(
                StreamEventKind::Game,
                Some(old_game).filter(|old| !old.is_empty()),
                view,
            );
        }
    }

    /// `video-playback-by-id`: stream-up/down, viewcounts and collaborations.
    fn on_video_playback(&mut self, id: u64, pubsub: &Value) {
        match pubsub["type"].as_str() {
            Some("viewcount") => {
                let channel = self.channel_config(id);
                let Some(user) = self.channels_state.by_id.get_mut(&id) else {
                    self.impossible("viewcount for an untracked channel", None, None);
                    return;
                };
                user.viewers = pubsub["viewers"]
                    .as_u64()
                    .and_then(|count| u32::try_from(count).ok());
                user.collaboration_viewers = None;
                if pubsub["collaboration_status"].as_str() == Some("in_collaboration") {
                    user.collaboration_viewers = pubsub["collaboration_viewers"]
                        .as_u64()
                        .and_then(|count| u32::try_from(count).ok());
                }
                let view = user.view(channel.as_ref());
                self.bus.publish(Update::ChannelUpsert(Box::new(view)));
            }
            Some("stream-up") => {
                let channel = self.channel_config(id);
                let Some(user) = self.channels_state.by_id.get(&id) else {
                    self.impossible("stream-up for an untracked channel", None, None);
                    return;
                };
                let login = user.login.clone();
                let stream_id = user.stream_id;
                if user.live {
                    self.impossible(
                        "stream-up for a channel already marked live",
                        Some(login.clone()),
                        stream_id,
                    );
                }
                let Some(user) = self.channels_state.by_id.get_mut(&id) else {
                    return;
                };
                // This broadcast was already announced — by an earlier
                // `stream-up` whose identity GQL has not caught up with, or
                // for the very id the cached row carries — so announcing it
                // again would toast twice for one go-live. A cached id that
                // differs from the announced one is a restream whose
                // `stream-down` was missed, and still announces.
                let already_announced = user.live_announced
                    && (user.announced_stream_id.is_none()
                        || user.announced_stream_id == user.stream_id);
                user.live = true;
                user.live_announced = true;
                user.announced_stream_id = user.announced_stream_id.or(user.stream_id);
                user.last_stream_id = user.stream_id.or(user.last_stream_id);
                let view = user.view(channel.as_ref());
                self.bus
                    .publish(Update::ChannelUpsert(Box::new(view.clone())));
                if !already_announced {
                    self.publish_event(StreamEventKind::Live, None, view);
                }
                self.publish_conn_health();
                self.bus.log_channel(
                    LogLevel::Info,
                    "hermes",
                    "is live",
                    Some(login.clone()),
                    stream_id,
                );
                if channel.as_ref().is_some_and(|channel| channel.record) {
                    self.registry.monitor_live(&login);
                }
                self.spawn_live_refresh(id);
            }
            Some("stream-down") => {
                let channel = self.channel_config(id);
                let Some(user) = self.channels_state.by_id.get(&id) else {
                    self.impossible("stream-down for an untracked channel", None, None);
                    return;
                };
                let login = user.login.clone();
                let stream_id = user.stream_id;
                if !user.live {
                    self.impossible(
                        "stream-down for a channel already marked offline",
                        Some(login.clone()),
                        stream_id,
                    );
                }
                if let Some(user) = self.channels_state.by_id.get_mut(&id) {
                    user.live = false;
                    // The episode is over: the next broadcast must announce
                    // again, and any delayed identity retry still pending
                    // for this one is moot.
                    user.live_announced = false;
                    user.announced_stream_id = None;
                    user.collaboration_viewers = None;
                    user.viewers = None;
                    // The contract says these belong to the active broadcast:
                    // leaving the old ones behind makes an offline row claim a
                    // stream id and an uptime for a broadcast that has ended.
                    user.stream_id = None;
                    user.stream_start = None;
                    // `last_stream_id` stays: it is the last broadcast we
                    // announced, not the active one, and is how the next GQL
                    // fetch recognises a restream.
                    // Provisional, and within seconds of right: Twitch's
                    // `lastBroadcast.startedAt` for an offline channel is the
                    // end of the broadcast, but the detail still carries the
                    // *start* of the one that just ended until the next poll.
                    // Writing the end now keeps the row from reading "last
                    // live 6h ago" for a stream that just stopped.
                    user.last_live = Some(crate::time::now_ms());
                    let view = user.view(channel.as_ref());
                    self.bus
                        .publish(Update::ChannelUpsert(Box::new(view.clone())));
                    self.publish_event(StreamEventKind::Offline, None, view);
                }
                self.bus.log_channel(
                    LogLevel::Info,
                    "hermes",
                    "went offline",
                    Some(login.clone()),
                    stream_id,
                );
                self.hermes_state.retries.remove(&id);
                self.registry.stream_down(&login);
            }
            _ => {}
        }
    }

    /// Starts one GQL fetch for a channel `stream-up` just announced (or a
    /// delayed retry re-asking for its identity).
    fn spawn_live_refresh(&self, id: u64) {
        let client = std::rc::Rc::clone(&self.client);
        let client_id = self.client_id.clone();
        self.spawn_job(async move {
            let result = gql::fetch_channels(&client, client_id.as_deref(), &[id]).await;
            JobDone::LiveRefreshed(id, result)
        });
    }

    /// Schedules the next delayed re-ask for a broadcast that was announced
    /// live but GQL has not named yet, bounded by
    /// `HERMES_LIVE_RETRY_DELAYS`. Each schedule bumps the generation, so
    /// only the latest timer may fire a fetch.
    fn schedule_live_refresh_retry(&mut self, id: u64) {
        let unidentified = self.channels_state.by_id.get(&id).is_some_and(|detail| {
            detail.live_announced
                && detail.announced_stream_id.is_none()
                && detail.stream_id.is_none()
        });
        if !unidentified {
            self.hermes_state.retries.remove(&id);
            return;
        }
        let retry = self
            .hermes_state
            .retries
            .entry(id)
            .or_insert_with(|| LiveRetry {
                attempts: 0,
                epoch: Generation::default(),
            });
        let Some(delay) = crate::constants::HERMES_LIVE_RETRY_DELAYS
            .get(retry.attempts)
            .copied()
        else {
            let attempts = retry.attempts;
            self.hermes_state.retries.remove(&id);
            tracing::info!(
                target: "hermes",
                "channel {id}: GQL still has no broadcast after {attempts} retries, giving up"
            );
            return;
        };
        retry.attempts += 1;
        let epoch = retry.epoch.bump();
        let attempt = retry.attempts;
        self.spawn_job(async move {
            compio::time::sleep(delay).await;
            JobDone::LiveRefreshRetry(id, epoch)
        });
        tracing::info!(
            target: "hermes",
            "channel {id}: re-asking GQL for the announced broadcast in {delay:?} (attempt {attempt})"
        );
    }

    /// A delayed identity retry woke: re-ask only if it is still the current
    /// timer and the broadcast is still unnamed.
    pub(crate) fn on_live_refresh_retry(&mut self, id: u64, epoch: Generation) {
        let current = matches!(
            self.hermes_state.retries.get(&id),
            Some(retry) if retry.epoch == epoch
        );
        if !current {
            return;
        }
        let unidentified = self.channels_state.by_id.get(&id).is_some_and(|detail| {
            detail.live_announced
                && detail.announced_stream_id.is_none()
                && detail.stream_id.is_none()
        });
        if unidentified {
            self.spawn_live_refresh(id);
        } else {
            self.hermes_state.retries.remove(&id);
        }
    }

    /// Applies a finished `stream-up` refresh: the fresh user replaces the
    /// optimistic baseline.
    pub fn complete_live_refresh(
        &mut self,
        id: u64,
        result: Result<gql::FetchedChannels, GqlError>,
    ) {
        let wanted = self.channels_state.by_id.contains_key(&id)
            || self.config.channels.iter().any(|channel| channel.id == id);
        if !wanted {
            return;
        }
        match result {
            Ok(fetched) => {
                let gql::FetchedChannels { users, impossibles } = fetched;
                self.report_impossibles(impossibles);
                let Some(mut user) = users.into_iter().find(|user| user.id == id) else {
                    self.impossible("stream-up refresh omitted the channel", None, None);
                    self.schedule_live_refresh_retry(id);
                    return;
                };
                let lagged = !user.live;
                if lagged {
                    // Not impossible, however often it was first logged as
                    // one: GQL metadata lags `stream-up` by seconds on
                    // essentially every go-live, and the caller schedules a
                    // delayed identity retry below. An expected, handled
                    // transient gets an info line, not a notification.
                    tracing::info!(
                        target: "hermes",
                        "GQL has not caught up with {} going live yet; identity retry scheduled",
                        user.login
                    );
                }
                if user.stream_id.is_some() {
                    // GQL has named the broadcast; no identity retry is owed.
                    self.hermes_state.retries.remove(&id);
                }
                user.live = true;
                let record = self
                    .channel_config(id)
                    .is_some_and(|channel| channel.record);
                let login = user.login.clone();
                // `track_channel` publishes the Live event when this fetch
                // carries a broadcast id we have not announced yet, including
                // first sight of a channel that was already live at startup.
                self.track_channel(user);
                self.spawn_points_context(id);
                if lagged {
                    // GQL lagged `stream-up` again: the row keeps the
                    // announcement (ID-less) and gains a delayed re-ask so
                    // the identity lands without waiting for a reconnect
                    // baseline.
                    self.schedule_live_refresh_retry(id);
                }
                if record {
                    // StreamMetadata lags `stream-up` by seconds, so the monitor
                    // the notification started may have found the channel still
                    // offline and given up. The detail is in hand now; trying
                    // again is idempotent and is what makes a fresh broadcast
                    // record from its first segment.
                    self.registry.monitor_live(&login);
                }
            }
            Err(error) => {
                tracing::info!(target: "hermes", "stream-up refresh failed: {error}");
                // The row keeps the previous detail and gains a warning; the
                // next successful refresh clears it (the GQL detail carries
                // no error of its own).
                let config = self.channel_config(id);
                if let Some(user) = self.channels_state.by_id.get_mut(&id) {
                    user.error = Some(format!("refresh failed: {error}"));
                    let view = user.view(config.as_ref());
                    self.bus.publish(Update::ChannelUpsert(Box::new(view)));
                }
                self.schedule_live_refresh_retry(id);
            }
        }
    }
}

/// The display name for a game move. Twitch's notification carries the game's
/// `name` but not its `displayName`; taking the cached one would label the new
/// game with the old one's name. An explicit field wins, then the new name.
/// An unchanged game keeps the localized name GQL gave us.
fn game_display_name(
    pubsub: &Value,
    game_changed: bool,
    new_game: Option<&str>,
    old_display_name: &str,
) -> String {
    if !game_changed {
        return old_display_name.to_owned();
    }
    pubsub["game_display_name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .map_or_else(|| new_game.unwrap_or_default().to_owned(), str::to_owned)
}

/// The session id and recovery URL a welcome carries, either of which a
/// stand-in server may omit. The recovery URL is a credential: callers keep
/// it out of logs.
fn welcome_session_fields(welcome: &Value) -> (Option<String>, Option<String>) {
    (
        welcome["sessionId"].as_str().map(str::to_owned),
        welcome["recoveryUrl"].as_str().map(str::to_owned),
    )
}

/// Percent-encodes everything outside the RFC 3986 unreserved set, for the
/// `lastMessageId` query value (envelope ids are already tame, but the
/// encoding is the contract).
pub fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(char::from(HEX[usize::from(byte >> 4)]));
                out.push(char::from(HEX[usize::from(byte & 0xF)]));
            }
        }
    }
    out
}

/// A GQL result carries a broadcast we have not announced before. Offline
/// results (`None`) are never transitions; a repeated id is not either.
fn new_broadcast(last_seen: Option<NonZeroU64>, current: Option<NonZeroU64>) -> bool {
    current.is_some() && current != last_seen
}

/// Whether a GQL fetch should publish the Live event for `current`.
///
/// `announced`/`announced_id` are the cached row's announcement state:
/// `stream-up` announces before GQL names the broadcast, so announced with
/// no id yet means this fetch is the first identification of a broadcast
/// the user has already been told about — adopt it silently. Announced
/// with an id means only a *different* id (a restream whose `stream-down`
/// was missed) announces again. Never announced falls back to the
/// new-broadcast test against the last id GQL itself saw.
fn live_announcement(
    announced: bool,
    announced_id: Option<NonZeroU64>,
    last_seen: Option<NonZeroU64>,
    current: Option<NonZeroU64>,
) -> bool {
    let Some(current) = current else {
        return false;
    };
    if announced && announced_id.is_none() {
        return false;
    }
    if let Some(id) = announced_id {
        return id != current;
    }
    new_broadcast(last_seen, Some(current))
}

/// Whether a fresh resolve deserves a stream log: first sight logs only when
/// the request carried stream data, later resolves log only when the stream
/// identity moved.
fn should_log_stream(old: Option<&ChannelDetail>, new: &ChannelDetail) -> bool {
    old.map_or_else(
        || new.stream_start.is_some(),
        |prev| prev.stream_id != new.stream_id || prev.stream_start != new.stream_start,
    )
}

/// Renders a broadcast id for a log line; an offline channel has none.
fn stream_id_label(stream_id: Option<NonZeroU64>) -> String {
    stream_id.map_or_else(|| "none".to_owned(), |id| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_phase_carries_one_attempt_and_no_socket_until_open() {
        let mut hermes = Hermes::Down {
            retry_at: Instant::now(),
            attempt: 3,
        };
        assert_eq!(hermes.attempt(), 3);
        assert!(!hermes.welcomed());
        assert!(hermes.open().is_none());

        hermes = Hermes::Connecting { attempt: 4 };
        assert_eq!(hermes.attempt(), 4);
        assert!(hermes.open().is_none());
    }

    #[test]
    fn the_baseline_clock_runs_only_for_a_required_fetch() {
        let now = Instant::now();
        let due = Baseline::Due { at: now };
        assert!(due.due(false, now));
        assert!(!Baseline::Idle.due(false, now));
        assert!(!due.due(true, now), "a connect is already in flight");
        assert!(!Baseline::Fetching.due(false, now));
        assert!(
            !Baseline::Due {
                at: now + Duration::from_secs(1)
            }
            .due(false, now)
        );
    }

    #[test]
    fn a_gql_fetch_with_a_new_broadcast_id_announces_live_again() {
        let first = NonZeroU64::new(11).expect("nonzero");
        let second = NonZeroU64::new(12).expect("nonzero");
        assert!(new_broadcast(None, Some(first)));
        assert!(new_broadcast(Some(first), Some(second)));
        assert!(!new_broadcast(Some(first), Some(first)));
        // An offline fetch is not a transition, and it must not erase the id.
        assert!(!new_broadcast(Some(first), None));
    }

    #[test]
    fn a_game_change_does_not_inherit_the_old_display_name() {
        let pubsub = json!({ "game": "New Game", "game_id": 42 });
        assert_eq!(
            game_display_name(&pubsub, true, Some("New Game"), "Old Game"),
            "New Game"
        );
        let with_display = json!({ "game_display_name": "Localized Name" });
        assert_eq!(
            game_display_name(&with_display, true, Some("New Game"), "Old Game"),
            "Localized Name"
        );
    }

    #[test]
    fn only_server_side_subscription_errors_are_retried() {
        for code in ["ERR001", "ERR002", "SUB006"] {
            assert!(retryable_subscription_error(code), "{code}");
        }
        for code in [
            "SUB001", "SUB002", "SUB003", "SUB004", "SUB007", "UNSUB001", "REV003",
        ] {
            assert!(!retryable_subscription_error(code), "{code}");
        }
    }

    #[test]
    fn an_unchanged_game_keeps_the_localized_display_name() {
        let pubsub = json!({ "game_display_name": "Should Be Ignored" });
        assert_eq!(
            game_display_name(&pubsub, false, Some("Same Game"), "Localized Name"),
            "Localized Name"
        );
    }

    #[test]
    fn a_broadcast_already_announced_by_stream_up_is_not_announced_again() {
        let first = NonZeroU64::new(11).expect("nonzero");
        let second = NonZeroU64::new(12).expect("nonzero");
        // Announced ID-less by `stream-up`: the first GQL fetch to name the
        // broadcast adopts it silently, whichever id it carries.
        assert!(!live_announcement(true, None, None, Some(first)));
        assert!(!live_announcement(true, None, Some(first), Some(second)));
        // Once identified, the same id stays quiet and a different one — a
        // restream whose `stream-down` was missed — announces again.
        assert!(!live_announcement(
            true,
            Some(first),
            Some(first),
            Some(first)
        ));
        assert!(live_announcement(
            true,
            Some(first),
            Some(first),
            Some(second)
        ));
        // Never announced: the new-broadcast test against the last GQL id.
        assert!(live_announcement(false, None, None, Some(first)));
        assert!(live_announcement(false, None, Some(first), Some(second)));
        assert!(!live_announcement(false, None, Some(first), Some(first)));
        // Offline fetches never announce.
        assert!(!live_announcement(false, None, None, None));
        assert!(!live_announcement(true, None, None, None));
    }

    #[test]
    fn envelope_ids_dedupe_and_evict_oldest_first() {
        let mut cache = EnvelopeCache::new();
        assert!(cache.note("a"));
        assert!(!cache.note("a"), "a redelivery on the other socket");
        assert!(cache.note("b"));
        for i in 0..crate::constants::HERMES_ENVELOPE_CACHE {
            assert!(cache.note(&format!("id-{i}")));
        }
        // The cache held a and b plus the first CACHE-1 newcomers; the
        // oldest entries have been evicted, the newest are still known.
        assert!(cache.note("a"), "evicted ids are forgotten");
        assert!(cache.note("b"), "evicted ids are forgotten");
        assert!(!cache.note(&format!(
            "id-{}",
            crate::constants::HERMES_ENVELOPE_CACHE - 1
        )));
    }

    #[test]
    fn percent_encoding_only_escapes_non_unreserved_bytes() {
        assert_eq!(percent_encode("abc-123_X.Y~z"), "abc-123_X.Y~z");
        assert_eq!(percent_encode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(percent_encode(""), "");
    }
}
