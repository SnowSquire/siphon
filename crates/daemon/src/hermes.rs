//! Hermes pubsub: the batched baseline, the websocket lifecycle (welcome,
//! keepalives, reconnect backoff), subscription replay and the transitions the
//! client turns into notifications.
//!
//! The daemon decides nothing about notifications: it publishes `StreamEvent`s
//! (live, offline, title, game) with the row at that moment, and the client
//! applies its own switches and word filter.

use std::collections::HashSet;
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
use crate::gql::ChannelDetail;
use crate::gql::GqlError;
use crate::gql::StreamGame;
use crate::http::ws::WsStream;
use crate::time::now_iso;
use crate::utils::NanoId;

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

/// The keepalive before the server's welcome says what it actually is.
pub const DEFAULT_KEEPALIVE: Duration = Duration::from_secs(15);

/// One Hermes pubsub subscription: title/game updates or live/viewer updates
/// for a channel. The subscription id stays in the app; every welcome replays
/// the whole map.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Topic {
    BroadcastSettingsUpdate(u64),
    VideoPlaybackById(u64),
}

impl Topic {
    pub const fn for_channel(id: u64) -> [Self; 2] {
        [
            Self::BroadcastSettingsUpdate(id),
            Self::VideoPlaybackById(id),
        ]
    }
}

impl core::fmt::Display for Topic {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BroadcastSettingsUpdate(id) => write!(f, "broadcast-settings-update.{id}"),
            Self::VideoPlaybackById(id) => write!(f, "video-playback-by-id.{id}"),
        }
    }
}

/// One Hermes pubsub registration: the server-issued id, which send attempt it
/// belongs to, and whether the server confirmed it. Attempt 0 means never
/// sent, which no timeout can match.
#[derive(Clone, Copy)]
pub struct SubEntry {
    pub sub_id: NanoId,
    pub attempt: u64,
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
    pub result: Result<Vec<ChannelDetail>, GqlError>,
}

impl App {
    /// Opens the Hermes socket using the channels already known. A baseline
    /// that has not landed yet is a separate job; the socket can welcome and
    /// subscribe as soon as the details arrive.
    pub fn start_connect(&mut self) {
        let attempt = self.hermes.attempt();
        self.hermes = Hermes::Connecting { attempt };
        let url = url();
        self.spawn_job(async move {
            tracing::info!(target: "hermes", "connecting to {url}");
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
        if self.baseline_fetching {
            return;
        }
        let mut ids: Vec<u64> = self
            .config
            .channels
            .iter()
            .map(|channel| channel.id)
            .collect();
        for id in self.channels.keys() {
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        if ids.is_empty() {
            self.baseline_at = None;
            self.baseline_required = false;
            return;
        }
        self.baseline_fetching = true;
        self.baseline_at = None;
        let client = std::rc::Rc::clone(&self.client);
        let client_id = self.client_id.clone();
        self.spawn_job(async move {
            let result = gql::fetch_channels(&client, client_id.as_deref(), &ids).await;
            JobDone::BaselineRefreshed(Box::new(BaselineOutcome { ids, result }))
        });
    }

    pub(crate) fn schedule_baseline_retry(&mut self) {
        self.baseline_at = Some(Instant::now() + crate::constants::HERMES_BASELINE_RETRY);
        tracing::info!(
            target: "hermes",
            "retrying the GQL baseline in {:?}",
            crate::constants::HERMES_BASELINE_RETRY
        );
    }

    /// Called from the loop's tick: a required baseline is retried on its
    /// minute deadline until one fetch succeeds.
    pub(crate) fn maybe_baseline_refresh(&mut self) {
        if baseline_due(
            self.baseline_at,
            self.baseline_fetching,
            matches!(self.hermes, Hermes::Connecting { .. }),
            self.baseline_required,
            Instant::now(),
        ) {
            self.start_baseline_refresh();
        }
    }

    /// Applies a finished socket attempt. Channel details are owned by the
    /// baseline job, so reconnecting never waits on a GQL round trip that may
    /// be the very thing failing.
    pub(crate) async fn complete_connect(&mut self, outcome: ConnectOutcome) {
        let Hermes::Connecting { attempt } = self.hermes else {
            tracing::warn!(target: "hermes", "a connect finished while no connect was running");
            return;
        };
        let ConnectOutcome { socket } = outcome;
        let mut socket = socket;
        if self.channels.is_empty() {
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
        let ids: Vec<u64> = self.channels.keys().copied().collect();
        for id in ids {
            self.ensure_subs(id);
        }
        let Some(live) = socket else {
            self.schedule_reconnect(None, attempt);
            self.publish_conn_health();
            return;
        };
        let now = Instant::now();
        self.hermes = Hermes::Open(Open {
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
        self.baseline_fetching = false;
        match result {
            Ok(channels) => {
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
                    self.track_channel(channel);
                    self.ensure_subs(id);
                    // A baseline that lands after `welcome` must send its own
                    // subscribes, or the topics would sit Pending forever.
                    if self.hermes.welcomed() {
                        self.subscribe_channel(id).await;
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
                self.baseline_at = None;
                self.baseline_required = false;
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
                self.channels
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
        if url.is_empty() || !self.avatars_pending.insert(id) {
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
        let old = self.channels.get(&id);
        let last_seen = old.and_then(|detail| detail.last_stream_id);
        // A GQL fetch naming a broadcast we have not seen before is a live
        // transition even when the row already reads live: Twitch need not send
        // a fresh `stream-up` for a restream or one we missed while offline.
        let announce = new_broadcast(last_seen, user.stream_id);
        // A refresh replaces the whole detail; the cached picture is still the
        // same person, so do not make the row fall back to initials for it.
        if user.avatar.is_none() {
            user.avatar = old.and_then(|old| old.avatar.clone());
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
        let config = self.channel_config(id);
        let avatar_url = user.profile_image_url.clone();
        let needs_avatar = user.avatar.is_none();
        let view = user.view(config.as_ref());
        self.bus
            .publish(Update::ChannelUpsert(Box::new(view.clone())));
        self.channels.insert(id, user);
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
            if !self.sub_ids.contains_key(&topic) {
                self.sub_ids.insert(
                    topic,
                    SubEntry {
                        sub_id: self.rng.nano_id(),
                        attempt: 0,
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
            if let Some(entry) = self.sub_ids.remove(&topic) {
                removed.push((entry.sub_id, topic));
            }
        }
        self.channels.remove(&id);
        removed
    }

    /// Drops the socket and backs off, recording why. Reconnects always start
    /// fresh and replay all subscriptions.
    pub(crate) async fn on_disconnect(&mut self, cause: &'static str) {
        let (up, since_last, last_frame, frames, attempt) = match &self.hermes {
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
        if let Hermes::Open(open) = &mut self.hermes {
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
        self.hermes = Hermes::Down {
            retry_at: Instant::now() + delay,
            attempt,
        };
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
        let keepalive_misses = match &self.hermes {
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
    }

    pub(crate) async fn handle_message(&mut self, text: &str) {
        let Some(open) = self.hermes.open_mut() else {
            return;
        };
        // Any frame at all is proof the connection is alive, even a blank one.
        open.last_message = Instant::now();
        open.frames_received = open.frames_received.saturating_add(1);
        if text.trim().is_empty() {
            open.last_frame_kind = "blank";
            return;
        }
        let Ok(message) = sonic_rs::from_str::<Value>(text) else {
            open.last_frame_kind = "unparseable";
            tracing::info!(target: "hermes", "unparseable message: {text}");
            return;
        };
        let kind = message["type"].as_str();
        open.last_frame_kind = match kind {
            Some("welcome") => "welcome",
            Some("keepalive") => "keepalive",
            Some("PING") => "PING",
            Some("subscribeResponse") => "subscribeResponse",
            Some("unsubscribeResponse") => "unsubscribeResponse",
            Some("notification") => "notification",
            Some(_) => "other",
            None => "no-type",
        };
        match kind {
            // Twitch's pubsub sends an application-level `{"type":"PING"}` and
            // expects a `{"type":"PONG"}` back. An unanswered one gets the
            // socket closed on us. This is not RFC 6455 ping/pong, which
            // `ws.rs` answers itself and never surfaces here.
            Some("PING") => {
                let sent = match self.hermes.socket_mut() {
                    Some(socket) => socket.send_text(r#"{"type":"PONG"}"#).await,
                    None => Ok(()),
                };
                if let Err(error) = sent {
                    tracing::info!(target: "hermes", "pong send failed: {error}");
                    self.on_disconnect("pong-send-failed").await;
                }
            }
            Some("welcome") => {
                let keepalive = message["welcome"]["keepaliveSec"].as_u64().unwrap_or(15);
                let summary = match self.hermes.open_mut() {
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
                tracing::info!(
                    target: "hermes",
                    "welcome: keepalive={keepalive}s"
                );
                self.publish_conn_health();
                tracing::info!(
                    target: "hermes",
                    "{summary}, watching {} channel(s)",
                    self.channels.len()
                );
                self.resubscribe_all().await;
                // Every welcome owes a successful GQL baseline: live events
                // alone cannot refresh a title that went stale while we were
                // away. The minute clock stays armed until one fetch succeeds,
                // even though the socket is healthy in the meantime.
                self.baseline_required = true;
                self.baseline_at = Some(Instant::now());
                self.maybe_baseline_refresh();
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
                    if let Some(entry) = self.sub_ids.get_mut(&topic) {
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
                    // Already subscribed: adopt the surviving subscription so
                    // its notifications keep mapping to this topic.
                    if let Some(existing) = response["SUB004"]["existingSubscriptionId"]
                        .as_str()
                        .and_then(NanoId::parse)
                        && let Some(entry) = self.sub_ids.get_mut(&topic)
                    {
                        entry.sub_id = existing;
                    }
                    if let Some(entry) = self.sub_ids.get_mut(&topic) {
                        entry.state = SubState::Accepted;
                    }
                    tracing::info!(
                        target: "hermes",
                        "subscription to {topic} already existed ({detail}), adopted it"
                    );
                } else {
                    if let Some(entry) = self.sub_ids.get_mut(&topic) {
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

    async fn resubscribe_all(&mut self) {
        let pairs: Vec<(NanoId, Topic)> = self
            .sub_ids
            .iter()
            .map(|(topic, entry)| (entry.sub_id, *topic))
            .collect();
        self.subscribe(&pairs).await;
    }

    /// Subscribes a single channel's topics; used when a channel is added to an
    /// already-live session. Topics already sent on this socket are skipped: a
    /// baseline landing after `welcome` must not duplicate the replay's
    /// subscribes (the server answers the duplicate with `SUB004`).
    pub(crate) async fn subscribe_channel(&mut self, id: u64) {
        let pairs: Vec<(NanoId, Topic)> = Topic::for_channel(id)
            .into_iter()
            .filter_map(|topic| {
                self.sub_ids
                    .get(&topic)
                    .filter(|entry| entry.attempt == 0)
                    .map(|entry| (entry.sub_id, topic))
            })
            .collect();
        self.subscribe(&pairs).await;
    }

    /// Sends subscribes for already-registered topics and arms one confirmation
    /// deadline per topic.
    async fn subscribe(&mut self, pairs: &[(NanoId, Topic)]) {
        if !pairs.is_empty() {
            tracing::info!(
                target: "hermes",
                "subscribing to {} topic(s)",
                pairs.len()
            );
        }
        for &(sub_id, topic) in pairs {
            self.sub_gen += 1;
            let attempt = self.sub_gen;
            if let Some(entry) = self.sub_ids.get_mut(&topic) {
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
        let Some(socket) = self.hermes.socket_mut() else {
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
        if self.hermes.open().is_none() || self.pending_unsubscribes.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_unsubscribes);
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
            self.sub_ids.get(&topic),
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
        let Some(user) = self.channels.get(&id) else {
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
        let Some(user) = self.channels.get_mut(&id) else {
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
                let Some(user) = self.channels.get_mut(&id) else {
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
                let Some(user) = self.channels.get(&id) else {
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
                let Some(user) = self.channels.get_mut(&id) else {
                    return;
                };
                user.live = true;
                // Mark this broadcast as announced when we know its id. If a
                // later GQL fetch names a different one, `track_channel` still
                // publishes a Live event with the fresh title.
                user.last_stream_id = user.stream_id.or(user.last_stream_id);
                let view = user.view(channel.as_ref());
                self.bus
                    .publish(Update::ChannelUpsert(Box::new(view.clone())));
                self.publish_event(StreamEventKind::Live, None, view);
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
                let client = std::rc::Rc::clone(&self.client);
                let client_id = self.client_id.clone();
                self.spawn_job(async move {
                    let result = gql::fetch_channels(&client, client_id.as_deref(), &[id]).await;
                    JobDone::LiveRefreshed(id, result)
                });
            }
            Some("stream-down") => {
                let channel = self.channel_config(id);
                let Some(user) = self.channels.get(&id) else {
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
                if let Some(user) = self.channels.get_mut(&id) {
                    user.live = false;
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
                self.registry.stream_down(&login);
            }
            _ => {}
        }
    }

    /// Applies a finished `stream-up` refresh: the fresh user replaces the
    /// optimistic baseline.
    pub fn complete_live_refresh(&mut self, id: u64, result: Result<Vec<ChannelDetail>, GqlError>) {
        let wanted = self.channels.contains_key(&id)
            || self.config.channels.iter().any(|channel| channel.id == id);
        if !wanted {
            return;
        }
        match result {
            Ok(users) => {
                let Some(mut user) = users.into_iter().find(|user| user.id == id) else {
                    self.impossible("stream-up refresh omitted the channel", None, None);
                    return;
                };
                if !user.live {
                    self.impossible(
                        "GQL reported a channel offline in a stream-up refresh",
                        Some(user.login.clone()),
                        user.stream_id,
                    );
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
                if let Some(user) = self.channels.get_mut(&id) {
                    user.error = Some(format!("refresh failed: {error}"));
                    let view = user.view(config.as_ref());
                    self.bus.publish(Update::ChannelUpsert(Box::new(view)));
                }
            }
        }
    }
}

/// Whether the minute clock is due. Kept pure so the decision can be tested
/// without a reactor or a live GQL request.
fn baseline_due(
    baseline_at: Option<Instant>,
    fetching: bool,
    connecting: bool,
    required: bool,
    now: Instant,
) -> bool {
    !fetching && !connecting && required && baseline_at.is_some_and(|at| now >= at)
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

/// A GQL result carries a broadcast we have not announced before. Offline
/// results (`None`) are never transitions; a repeated id is not either.
fn new_broadcast(last_seen: Option<NonZeroU64>, current: Option<NonZeroU64>) -> bool {
    current.is_some() && current != last_seen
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
    fn the_baseline_clock_runs_only_for_a_required_fetch() {
        let now = Instant::now();
        assert!(baseline_due(Some(now), false, false, true, now));
        assert!(!baseline_due(None, false, false, true, now));
        assert!(!baseline_due(Some(now), true, false, true, now));
        assert!(!baseline_due(Some(now), false, true, true, now));
        assert!(!baseline_due(Some(now), false, false, false, now));
        assert!(!baseline_due(
            Some(now + Duration::from_secs(1)),
            false,
            false,
            true,
            now
        ));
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
}
