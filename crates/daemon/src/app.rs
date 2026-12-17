//! The Siphon backend: configuration, GQL, Hermes, the stream registry and the
//! admin connections.
//!
//! Everything that owns state runs in this one loop: admin connections, the
//! registry and the snapshot projection. Spawned components (schedulers, disk,
//! downloaders) publish through the [`Bus`], which the loop drains into every
//! connection. A snapshot is therefore a plain `&self` function, not a request.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use futures_util::FutureExt as _;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use siphon_shared::riffle::AuthView;
use siphon_shared::riffle::ChannelView;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::ConnHealth;
use siphon_shared::riffle::ConnStats;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LoginPhase;
use siphon_shared::riffle::MAX_AVATAR;
use siphon_shared::riffle::PlaybackPosition;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::Response;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::ServerMessage;
use siphon_shared::riffle::Snapshot;
use siphon_shared::riffle::StreamEvent;
use siphon_shared::riffle::StreamEventKind;
use siphon_shared::riffle::StreamKey;
use siphon_shared::riffle::StreamPlayback;
use siphon_shared::riffle::StreamStarted;
use siphon_shared::riffle::Update;
use siphon_shared::riffle::quic;
use siphon_shared::riffle::quic::PairingWindow;
use siphon_shared::riffle::quic::Peers;
use siphon_shared::riffle::quic::SharedTrust;
use siphon_shared::riffle::quic::Trust;
use tracing::info;
use tracing::warn;

use crate::bus::Bus;
use crate::config;
use crate::config::ConfigError;
use crate::gql;
use crate::gql::Baseline;
use crate::gql::GqlError;
use crate::hermes::BaselineOutcome;
use crate::hermes::ConnectOutcome;
use crate::hermes::SubState;
use crate::hermes::Topic;
use crate::http::Client;
use crate::http::ws::WsStream;
use crate::lane::Lanes;
use crate::lane::Start;
use crate::registry::Job;
use crate::registry::LanePlace;
use crate::registry::Registry;
use crate::riffle;
use crate::time::now_ms;
use crate::update;
use crate::utils::CheapRng;
use crate::utils::Generation;
use crate::utils::NanoId;
/// One Hermes socket read outcome, tagged with the socket it came from so
/// the make-before-break overlap can keep both serviced until the swap.
enum SocketRead {
    /// The current socket produced a text frame, closed cleanly, or failed.
    Active(Result<Option<String>, crate::http::Error>),
    /// The pending replacement (by epoch) did one of the same.
    Pending(Generation, Result<Option<String>, crate::http::Error>),
}

/// One thing the daemon loop wakes for.
enum Event {
    /// One admin connection produced input or finished a write.
    Conn(riffle::ConnEvent),
    /// Hermes produced a text frame, closed cleanly, or failed the read.
    Socket(SocketRead),
    /// The chat (IRC) socket produced a frame, closed, or failed the read.
    Chat(Result<Option<String>, crate::http::Error>),
    /// The 7TV `EventAPI` socket produced a frame, closed, or failed the read.
    ChatEvents(Result<Option<String>, crate::http::Error>),
    /// The BTTV live-updates socket did the same.
    ChatBttv(Result<Option<String>, crate::http::Error>),
    /// A background job finished.
    Job(Option<Box<JobDone>>),
    /// Something published on the bus.
    Bus,
    /// A pipe connection's media sender queued a frame: there is something to
    /// write.
    Media,
    /// The nearest deadline came due.
    Deadline,
}

/// A loop operation: connection I/O, jobs and the bus wake live in one set.
type Op = futures_util::future::LocalBoxFuture<'static, Event>;

fn accept_op(queue: &kanal::AsyncReceiver<riffle::AdminStream>) -> Op {
    let queue = queue.clone();
    Box::pin(async move { Event::Conn(riffle::accept(&queue).await) })
}

fn read_op(conn: usize, reader: riffle::AdminReader) -> Op {
    Box::pin(async move { Event::Conn(riffle::read(conn, reader).await) })
}

fn write_op(conn: usize, writer: riffle::AdminWriter, buf: Vec<u8>) -> Op {
    Box::pin(async move { Event::Conn(riffle::write(conn, writer, buf).await) })
}

fn bus_op(bus: Rc<Bus>) -> Op {
    Box::pin(async move {
        bus.wait().await;
        Event::Bus
    })
}

/// The smallest free slot, so a closed connection's index is reused.
fn insert_conn(conns: &mut Vec<Option<riffle::Conn>>, conn: riffle::Conn) -> usize {
    if let Some(index) = conns.iter().position(Option::is_none) {
        conns[index] = Some(conn);
        index
    } else {
        conns.push(Some(conn));
        conns.len() - 1
    }
}

/// Everything the app needs at startup.
pub struct AppInit {
    pub config: Config,
    pub config_path: PathBuf,
    pub client: Rc<Client>,
    pub registry: Registry,
    pub bus: Rc<Bus>,
    /// Accepted admin connections, from the listener task.
    pub accept: kanal::AsyncReceiver<riffle::AdminStream>,
    /// Finished background jobs.
    pub jobs: kanal::AsyncReceiver<Box<JobDone>>,
    pub jobs_tx: kanal::Sender<Box<JobDone>>,
    pub client_id: Option<String>,
    /// Where a pairing window and the client allowlist live. `None` when the
    /// daemon has no QUIC listener, so no pairing can be in progress.
    pub trust: Option<Trust>,
    /// The snapshot the QUIC verifier consults. The tick re-reads the files
    /// above into it; without a QUIC listener it is an empty snapshot nobody
    /// reads.
    pub trust_shared: SharedTrust,
}

/// One message for the loop's queue.
pub enum JobDone {
    AddResolved(String, Box<Result<gql::FetchedChannel, GqlError>>),
    LiveRefreshed(u64, Result<gql::FetchedChannels, GqlError>),
    /// A delayed re-ask for a broadcast `stream-up` announced but GQL had
    /// not caught up with yet; the generation is the scheduling token.
    LiveRefreshRetry(u64, Generation),
    /// A device-code request finished (the login flow's first step).
    LoginDeviceFinished(Generation, Result<crate::auth::DeviceCodeGrant, String>),
    /// A poll timer woke; the handler polls once if still current.
    LoginPollDue(Generation),
    /// One device-token poll answered.
    LoginPollFinished(
        Generation,
        Result<crate::auth::TokenGrant, crate::auth::LoginPollError>,
    ),
    /// The enrollment exchange (validate + avatar) finished.
    LoginExchangeFinished(Generation, Result<crate::login::Enrollment, String>),
    /// A TV refresh-token exchange finished.
    TvRefreshed(Result<crate::auth::TokenGrant, String>),
    /// The startup validation of the stored TV access token finished:
    /// the token it validated and the account it reports, or the failure.
    TvAccessValidated(String, Result<crate::auth::Validation, String>),
    /// The startup account-avatar backfill finished: the user id it was
    /// for and the picture's content id, if one resolved.
    AccountAvatarResolved(u64, Option<u128>),
    /// A streak-list read finished.
    StreaksFetched(Result<crate::watchpoints::StreaksData, String>),
    /// One heartbeat attempt finished (transport only; credit reads
    /// are authoritative, this just logs failures).
    HeartbeatDone(u64, bool),
    /// A points-context catch-up for one channel finished.
    PointsContextFetched(u64, Result<crate::watchpoints::PointsContext, String>),
    /// A bonus claim finished; the id rides along for the claimed set.
    ClaimFinished(
        u64,
        Option<String>,
        Result<crate::watchpoints::ClaimOutcome, String>,
    ),
    SaveFinished(Result<(), ConfigError>),
    UpdateCheckFinished(Result<update::Release, update::UpdateError>),
    UpdateDownloadFinished(Result<PathBuf, update::UpdateError>),
    SubscribeCheckDue(Topic, NanoId, Generation),
    ConnectFinished(Box<ConnectOutcome>),
    /// A make-before-break replacement socket finished connecting (or
    /// failed, `None`); the epoch says which attempt it belongs to.
    PendingConnectFinished(Generation, Option<WsStream>),
    /// The GQL baseline finished. Unlike the socket, it is retried on a minute
    /// clock until it succeeds.
    BaselineRefreshed(Box<BaselineOutcome>),
    /// A picture finished caching: the channel id and the avatar's content id,
    /// or `None` when the download failed.
    AvatarCached(u64, Option<u128>),
    /// Work the registry queued for the loop: it owns no reactor handle, so an
    /// activation or a recorder that ended comes back here to be performed.
    Registry(Job),
    /// A chat socket connect attempt finished (or failed, `socket: None`).
    ChatConnectFinished(Generation, Box<crate::chat::ChatConnectOutcome>),
    /// One emote image download finished: its URL and content id, if any.
    EmoteImageCached(String, Option<u128>),
    /// One room's third-party emote set load finished.
    ChatEmotesLoaded(u64, Generation, Box<crate::chat::emote::LoadedSets>),
    /// The global third-party emote set load finished.
    ChatGlobalEmotesLoaded(Box<crate::chat::emote::LoadedSets>),
    /// A room's pin snapshot fetch finished.
    ChatPinSnapshot(u64, Option<Box<siphon_shared::riffle::PinnedChatView>>),
    /// A pin mutation finished; the error rides along for the composer notice.
    ChatPinActionDone(u64, Result<(), String>),
    /// A prediction snapshot fetch finished.
    ChatPredictionSnapshot(u64, Option<Box<siphon_shared::riffle::PredictionView>>),
    /// A `makePrediction` bet finished.
    ChatPredictionBetDone(u64, Result<(), String>),
    /// A 7TV `EventAPI` connect attempt finished (or failed, `socket: None`).
    ChatEventsConnectFinished(Generation, Box<crate::chat::events::EventsConnectOutcome>),
    /// One 7TV emote-set refetch finished.
    ChatSevenTvSetRefreshed(
        String,
        Option<HashMap<String, crate::chat::emote::EmoteDef>>,
    ),
    /// Our own account's 7TV personal set ids lookup finished.
    ChatSevenTvOwnSetsDiscovered(u64, Option<Vec<String>>),
    /// A BTTV live-updates connect attempt finished.
    ChatBttvConnectFinished(Generation, Box<crate::chat::bttv::ConnectOutcome>),
    /// One channel's BTTV set refetch finished.
    ChatBttvSetRefreshed(u64, Option<HashMap<String, crate::chat::emote::EmoteDef>>),
}

/// One in-flight config save, or the want of one.
///
/// `Running { dirty }` means the write is in flight and `dirty` says whether a
/// change arrived after it started; that change starts the next write when this
/// one finishes. The old pair of booleans allowed "running and not running".
enum Save {
    Idle,
    Running { dirty: bool },
}

impl Save {
    /// Ask for a save. True when one must be spawned: none was running, or the
    /// previous one just finished with more changes owed.
    const fn queue(&mut self) -> bool {
        match self {
            Self::Idle => {
                *self = Self::Running { dirty: false };
                true
            }
            Self::Running { dirty } => {
                *dirty = true;
                false
            }
        }
    }

    /// The running save finished. True when changes arrived meanwhile, so a
    /// fresh save is owed.
    const fn finished(&mut self) -> bool {
        let dirty = matches!(self, Self::Running { dirty: true });
        *self = Self::Idle;
        dirty
    }
}

/// One in-flight job. `!Send` is fine: everything stays on the reactor thread.
#[allow(clippy::struct_excessive_bools)]
pub struct App {
    pub(crate) config: Config,
    pub(crate) config_path: PathBuf,
    pub(crate) client: Rc<Client>,
    pub(crate) registry: Registry,
    pub(crate) bus: Rc<Bus>,
    pub(crate) accept: kanal::AsyncReceiver<riffle::AdminStream>,
    pub(crate) jobs: kanal::AsyncReceiver<Box<JobDone>>,
    pub(crate) jobs_tx: kanal::Sender<Box<JobDone>>,
    /// One encoded frame reused for every connection.
    frame: Vec<u8>,
    /// When the next counter flush is due, while a UI is connected.
    telemetry_at: Instant,
    pub(crate) client_id: Option<String>,

    /// The channel-tracking state (resolved details, pending logins and
    /// avatar downloads, baseline clock); its handlers live across
    /// `gql.rs` and `hermes.rs`.
    pub(crate) channels_state: gql::Channels,
    pub(crate) conn: ConnHealth,
    pub(crate) error: Option<String>,

    /// The Hermes subsystem's state (socket lifecycle, session identity,
    /// subscriptions); its handlers live in `hermes.rs`.
    pub(crate) hermes_state: crate::hermes::HermesState,
    /// The login subsystem's state (flow, credentials, published view);
    /// its handlers live in `login.rs`.
    pub(crate) login_state: crate::login::LoginState,
    /// The chat subsystem's state (IRC socket, rooms, emote images); its
    /// handlers live in `chat.rs`.
    pub(crate) chat: crate::chat::ChatState,
    /// Runtime watchpoints state (slots, rows, balance); the persisted
    /// attempts/claims live in `config.watchpoints`.
    pub(crate) watchpoints: crate::watchpoints::Watchpoints,
    pub(crate) rng: CheapRng,

    /// The update subsystem's state (offer, job in flight, next check);
    /// its handlers live in `update.rs`.
    pub(crate) updates: update::Updates,

    /// Telemetry diff state: the last arena/downloader/pipeline views
    /// published, so unchanged summaries are not re-published per tick.
    last_published: crate::metrics::LastPublished,

    save: Save,
    /// The pairing-trust subsystem's state (allowlist, verifier
    /// snapshot, refresh due); its handlers live in `riffle.rs`.
    trust_state: riffle::TrustState,
    /// Set when a pipe connection's media sender has queued frames. The loop is
    /// the only writer of a connection's out buffer, so this is what arms the
    /// next write instead of leaving a picture to arrive at the next tick.
    media_wake: Rc<crate::media::lane::PipeSignal>,
}

impl App {
    #[must_use]
    pub fn new(init: AppInit) -> Self {
        let AppInit {
            config,
            config_path,
            client,
            registry,
            bus,
            accept,
            jobs,
            jobs_tx,
            client_id,
            trust,
            trust_shared,
        } = init;
        // Hermes is wanted whenever there is a channel to watch; the endpoint is
        // whatever the edge is (Twitch, or the mock under `--debug`).
        let hermes_enabled = !config.channels.is_empty();
        let conn = if config.channels.is_empty() {
            ConnHealth::NoChannels
        } else {
            ConnHealth::Connecting
        };
        // Due when no picture was ever resolved, or when the resolved
        // picture file is no longer in the cache: the stored id alone
        // cannot be re-downloaded, but the account's user id can.
        let account_avatar_due = config.account.as_ref().is_some_and(|account| {
            account
                .avatar
                .as_ref()
                .is_none_or(|id| !crate::avatar::cached(*id))
        });
        // Seed the signed-in identity from the config cache only when a
        // credential is actually stored to validate at startup. With
        // neither half stored (an older build cleared it, or a logout
        // that kept the cache), seeding it would show "signed in" with
        // no live credential behind it — no Hermes authentication, no
        // points crediting. The cached account stays in config as the
        // fallback name behind "log in again".
        // The one synchronous credential read: startup, before the loop
        // runs (tests construct App directly, outside a runtime). Both
        // halves seed runtime fields from it; reactor paths never
        // re-read the file afterward.
        let (seed_access, seed_refresh) = crate::auth::load_tv();
        let has_tv_credential = seed_access.is_some() || seed_refresh.is_some();
        let auth = AuthView {
            account: has_tv_credential.then(|| config.account.clone()).flatten(),
            phase: LoginPhase::Idle,
            login_again: false,
            chat_edit: false,
        };
        // Chat seeds its identity from the config cache before the move.
        let chat_account_login = config.account.as_ref().map(|account| account.login.clone());
        let chat_account_id = config.account.as_ref().map_or(0, |account| account.user_id);
        let app = Self {
            config,
            config_path,
            client,
            registry,
            bus,
            accept,
            jobs,
            jobs_tx,
            frame: Vec::new(),
            telemetry_at: Instant::now() + crate::constants::TELEMETRY_INTERVAL,
            client_id,
            // Due at startup: the first tick fetches the baseline before the
            // socket has anything to subscribe to.
            channels_state: gql::Channels {
                by_id: HashMap::new(),
                avatars_pending: HashSet::new(),
                pending: Vec::new(),
                baseline: Baseline::Due { at: Instant::now() },
            },
            conn,
            error: None,
            hermes_state: crate::hermes::HermesState {
                socket: crate::hermes::Hermes::Down {
                    retry_at: Instant::now(),
                    attempt: 0,
                },
                pending: None,
                pending_epoch: Generation::default(),
                authenticated: false,
                session_id: None,
                recovery_url: None,
                socket_closed_at: None,
                last_message_id: None,
                envelopes: crate::hermes::EnvelopeCache::new(),
                retries: HashMap::new(),
                sub_ids: HashMap::new(),
                sub_gen: Generation::default(),
                pending_unsubscribes: Vec::new(),
                enabled: hermes_enabled,
            },
            login_state: crate::login::LoginState {
                flow: crate::login::LoginFlow::Idle,
                epoch: Generation::default(),
                access: seed_access,
                refresh: seed_refresh,
                refreshing: false,
                refresh_due: has_tv_credential,
                avatar_due: account_avatar_due,
                view: auth,
                scopes: Vec::new(),
            },
            chat: crate::chat::ChatState::new(chat_account_login, chat_account_id),
            watchpoints: crate::watchpoints::Watchpoints::default(),
            rng: CheapRng::new(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0x853c_49e6_748f_ea9b, |elapsed| {
                        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
                    }),
            ),
            updates: update::Updates::default(),
            last_published: crate::metrics::LastPublished::default(),
            save: Save::Idle,
            trust_state: riffle::TrustState {
                trust,
                shared: trust_shared,
                refresh_at: Instant::now(),
            },
            media_wake: Rc::new(crate::media::lane::PipeSignal::default()),
        };
        // A stored TV credential is validated once at startup (the
        // loop's first pass spawns it, via `tv_refresh_due`), so the
        // socket authenticates and points can credit from the first
        // cycle; a definitively dead one transitions to "log in again"
        // exactly once.
        app
    }

    pub async fn run(mut self) {
        let mut conns: Vec<Option<riffle::Conn>> = Vec::new();
        let mut ops: FuturesUnordered<Op> = FuturesUnordered::new();
        ops.push(accept_op(&self.accept));
        ops.push(bus_op(Rc::clone(&self.bus)));

        loop {
            if self.login_state.refresh_due {
                self.login_state.refresh_due = false;
                self.request_startup_tv_token();
            }
            if self.login_state.avatar_due {
                self.login_state.avatar_due = false;
                self.request_account_avatar_backfill();
            }
            self.maybe_reconnect();
            if Instant::now() >= self.updates.check_at {
                self.push_update_check();
            }

            let deadline = self.next_deadline(&conns);
            // An owned clone, so the select does not borrow `self` twice.
            let media_wake = Rc::clone(&self.media_wake);
            let event = {
                // Biased, socket first: a completed read is never dropped for a
                // connection event. The socket cannot move into the op set,
                // because one `WsStream` serves both directions and a send must
                // not queue behind a read.
                // Disjoint field borrows, so both socket reads can be armed
                // in one select: the pending replacement, when one is
                // connected, is read alongside the current socket for the
                // whole overlap — both are serviced every pass, so no frame
                // waits for the swap. Its epoch rides along so a superseded
                // candidate's late completion is recognizable in the handler.
                let hermes = &mut self.hermes_state.socket;
                let chat_socket = &mut self.chat.socket;
                let chat_events_socket = &mut self.chat.events.socket;
                let chat_bttv_socket = &mut self.chat.bttv.socket;
                let pending_hermes = &mut self.hermes_state.pending;
                let pending_epoch = match &*pending_hermes {
                    Some(pending @ crate::hermes::PendingConnection::Connected(_)) => {
                        Some(pending.epoch())
                    }
                    _ => None,
                };
                let socket_fut = async {
                    match hermes.socket_mut() {
                        Some(socket) => SocketRead::Active(socket.next_text().await),
                        None => std::future::pending().await,
                    }
                }
                .fuse();
                let pending_fut = async {
                    match pending_epoch {
                        Some(epoch) => {
                            let socket = match pending_hermes {
                                Some(pending) if pending.epoch() == epoch => pending.socket_mut(),
                                _ => None,
                            };
                            match socket {
                                Some(socket) => {
                                    SocketRead::Pending(epoch, socket.next_text().await)
                                }
                                None => std::future::pending().await,
                            }
                        }
                        None => std::future::pending().await,
                    }
                }
                .fuse();
                let chat_fut = async {
                    match chat_socket.socket_mut() {
                        Some(socket) => socket.next_text().await,
                        None => std::future::pending().await,
                    }
                }
                .fuse();
                let chat_events_fut = async {
                    match chat_events_socket.socket_mut() {
                        Some(socket) => socket.next_text().await,
                        None => std::future::pending().await,
                    }
                }
                .fuse();
                let chat_bttv_fut = async {
                    match chat_bttv_socket.socket_mut() {
                        Some(socket) => socket.next_text().await,
                        None => std::future::pending().await,
                    }
                }
                .fuse();
                let ops_fut = ops.next().fuse();
                let jobs = self.jobs.clone();
                let job_fut = jobs.recv().fuse();
                let media_fut = media_wake.wait().fuse();
                let timer = compio::time::sleep(deadline).fuse();

                futures_util::pin_mut!(
                    socket_fut,
                    pending_fut,
                    chat_fut,
                    chat_events_fut,
                    chat_bttv_fut,
                    ops_fut,
                    job_fut,
                    media_fut,
                    timer
                );
                futures_util::select_biased! {
                    message = socket_fut => Event::Socket(message),
                    message = pending_fut => Event::Socket(message),
                    message = chat_fut => Event::Chat(message),
                    message = chat_events_fut => Event::ChatEvents(message),
                    message = chat_bttv_fut => Event::ChatBttv(message),
                    some = ops_fut => match some {
                        Some(event) => event,
                        None => break,
                    },
                    job = job_fut => Event::Job(job.ok()),
                    () = media_fut => Event::Media,
                    () = timer => Event::Deadline,
                }
            };

            match event {
                Event::Conn(event) => self.handle_conn(event, &mut conns, &ops).await,
                Event::Socket(SocketRead::Active(Ok(Some(text)))) => {
                    self.handle_message(&text, crate::hermes::SocketSource::Active)
                        .await;
                }
                Event::Socket(SocketRead::Active(Ok(None))) => {
                    tracing::info!(target: "hermes", "connection closed by peer");
                    self.on_disconnect("peer-closed").await;
                }
                Event::Socket(SocketRead::Active(Err(error))) => {
                    tracing::info!(target: "hermes", "socket read failed: {error}");
                    self.on_disconnect("read-error").await;
                }
                Event::Socket(SocketRead::Pending(epoch, Ok(Some(text)))) => {
                    self.handle_message(&text, crate::hermes::SocketSource::Pending(epoch))
                        .await;
                }
                Event::Socket(SocketRead::Pending(epoch, Ok(None))) => {
                    tracing::info!(
                        target: "hermes",
                        "replacement socket closed by peer before the swap"
                    );
                    self.drop_pending(epoch);
                }
                Event::Socket(SocketRead::Pending(epoch, Err(error))) => {
                    tracing::info!(
                        target: "hermes",
                        "replacement socket read failed: {error}"
                    );
                    self.drop_pending(epoch);
                }
                Event::Chat(Ok(Some(text))) => {
                    self.handle_chat_text(&text).await;
                }
                Event::Chat(Ok(None)) => {
                    tracing::info!(target: "chat", "connection closed by peer");
                    self.chat_disconnect("chat-peer-closed").await;
                }
                Event::Chat(Err(error)) => {
                    tracing::info!(target: "chat", "socket read failed: {error}");
                    self.chat_disconnect("chat-read-error").await;
                }
                Event::ChatEvents(Ok(Some(text))) => {
                    self.handle_chat_events_text(&text).await;
                }
                Event::ChatEvents(Ok(None)) => {
                    tracing::info!(target: "chat", "7TV EventAPI closed by peer");
                    self.chat_events_disconnect("events-peer-closed").await;
                }
                Event::ChatEvents(Err(error)) => {
                    tracing::info!(target: "chat", "7TV EventAPI read failed: {error}");
                    self.chat_events_disconnect("events-read-error").await;
                }
                Event::ChatBttv(Ok(Some(text))) => {
                    self.handle_chat_bttv_text(&text);
                }
                Event::ChatBttv(Ok(None)) => {
                    tracing::info!(target: "chat", "BTTV live updates closed by peer");
                    self.chat_bttv_disconnect("bttv-peer-closed").await;
                }
                Event::ChatBttv(Err(error)) => {
                    tracing::info!(target: "chat", "BTTV live updates read failed: {error}");
                    self.chat_bttv_disconnect("bttv-read-error").await;
                }
                Event::Job(None) => break,
                Event::Job(Some(done)) => self.handle_job(*done).await,
                Event::Bus => ops.push(bus_op(Rc::clone(&self.bus))),
                // The frames are already queued: `flush_bus` below arms the
                // write that carries them.
                Event::Media => {}
                Event::Deadline => {
                    self.on_tick().await;
                    // A provisional connection that has not confirmed by the
                    // window's end is dropped; the tick is what wakes the loop
                    // for it.
                    self.expire_provisional(&mut conns);
                }
            }

            self.chat_maintain().await;
            self.chat_events_maintain().await;
            self.chat_bttv_maintain().await;
            self.flush_bus(&mut conns, &ops);
            self.flush_unsubscribes().await;
        }
    }

    /// Starts a Hermes connection if one is due. Called once per loop pass; it
    /// is cheap and makes the reconnect deadline a plain deadline.
    fn maybe_reconnect(&mut self) {
        // A pending make-before-break candidate is already the reconnect in
        // flight; starting a plain one beside it would race its completion.
        if self.hermes_state.enabled
            && self.hermes_state.pending.is_none()
            && !self.config.channels.is_empty()
            && let crate::hermes::Hermes::Down { retry_at, .. } = &self.hermes_state.socket
            && Instant::now() >= *retry_at
        {
            self.start_connect();
        }
    }

    fn next_deadline(&self, conns: &[Option<riffle::Conn>]) -> Duration {
        let now = Instant::now();
        let mut at = now + Duration::from_mins(1);
        if let Baseline::Due { at: due } = self.channels_state.baseline
            && !matches!(
                self.hermes_state.socket,
                crate::hermes::Hermes::Connecting { .. }
            )
        {
            at = at.min(due);
        }
        match &self.hermes_state.socket {
            crate::hermes::Hermes::Down { retry_at, .. }
                if self.hermes_state.enabled && !self.config.channels.is_empty() =>
            {
                at = at.min(*retry_at);
            }
            crate::hermes::Hermes::Open(open) => {
                let alive = if open.welcomed {
                    Duration::from_secs(
                        open.keepalive
                            .as_secs()
                            .saturating_mul(crate::constants::HERMES_KEEPALIVE_MISSES),
                    )
                } else {
                    crate::constants::HERMES_WELCOME_TIMEOUT
                };
                at = at.min(open.last_message + alive);
            }
            crate::hermes::Hermes::Connecting { .. } | crate::hermes::Hermes::Down { .. } => {}
        }
        if self.login_state.access.is_some() {
            at = at.min(self.watchpoints.next_cycle());
        }
        // The chat socket's reconnect, welcome and idle deadlines ride the
        // same tick the maintain pass above enforces.
        match &self.chat.socket {
            crate::chat::ChatSocket::Down { retry_at, .. }
                if self.chat_ready() && !self.chat.rooms.is_empty() =>
            {
                at = at.min(*retry_at);
            }
            crate::chat::ChatSocket::Open(open) => {
                let limit = if open.welcomed {
                    crate::constants::CHAT_IDLE_TIMEOUT
                } else {
                    crate::constants::CHAT_WELCOME_TIMEOUT
                };
                at = at.min(open.last_message + limit);
            }
            crate::chat::ChatSocket::Down { .. } | crate::chat::ChatSocket::Connecting { .. } => {}
        }
        // The 7TV EventAPI socket's reconnect, hello and idle deadlines.
        match &self.chat.events.socket {
            crate::chat::events::EventsSocket::Down { retry_at, .. }
                if self.config.chat_third_party_emotes && !self.chat.rooms.is_empty() =>
            {
                at = at.min(*retry_at);
            }
            crate::chat::events::EventsSocket::Open(open) => {
                let limit = if open.welcomed {
                    open.heartbeat.saturating_mul(3)
                } else {
                    crate::chat::events::EVENTS_WELCOME_TIMEOUT
                };
                at = at.min(open.last_message + limit);
            }
            crate::chat::events::EventsSocket::Down { .. }
            | crate::chat::events::EventsSocket::Connecting { .. } => {}
        }
        // The BTTV live-updates reconnect deadline, and the next queued
        // user announcement while the socket is open.
        match &self.chat.bttv.socket {
            crate::chat::bttv::Socket::Down { retry_at, .. }
                if self.config.chat_third_party_emotes && !self.chat.rooms.is_empty() =>
            {
                at = at.min(*retry_at);
            }
            crate::chat::bttv::Socket::Open(_) if !self.chat.bttv.lookup_queue.is_empty() => {
                let due = self.chat.bttv.last_broadcast.map_or(now, |last| {
                    last + crate::chat::bttv::ChatBttv::BROADCAST_INTERVAL
                });
                at = at.min(due);
            }
            _ => {}
        }
        // Only a live socket can flush queued sends; on a down socket the
        // queue waits for the reconnect deadline instead of waking the
        // loop every pass.
        if self.chat.socket.welcomed()
            && let Some(due) = self.chat.send_gate.next_due()
        {
            at = at.min(due);
        }
        // A connected replacement waiting on its welcome gets the same
        // deadline the tick enforces for it.
        if let Some(crate::hermes::PendingConnection::Connected(pending)) =
            &self.hermes_state.pending
        {
            at = at.min(pending.last_message + crate::constants::HERMES_WELCOME_TIMEOUT);
        }
        at = at.min(self.updates.check_at);
        if conns.iter().flatten().any(riffle::Conn::is_ready) {
            at = at.min(self.telemetry_at);
        }
        // The verifier reads a snapshot, so somebody has to keep it in step
        // with the files: once a second while this daemon has a QUIC listener.
        if self.trust_state.trust.is_some() {
            at = at.min(self.trust_state.refresh_at);
        }
        // A pairing attempt has a real deadline of its own, shorter than the
        // minute the loop would otherwise sleep for.
        for provisional in conns.iter().flatten().filter_map(|conn| conn.provisional()) {
            at = at.min(
                now + Duration::from_millis(
                    provisional
                        .expires_ms
                        .saturating_sub(quic::now_ms())
                        .saturating_add(1),
                ),
            );
        }
        at.saturating_duration_since(now)
            .max(Duration::from_millis(10))
    }

    async fn handle_conn(
        &mut self,
        event: riffle::ConnEvent,
        conns: &mut Vec<Option<riffle::Conn>>,
        ops: &FuturesUnordered<Op>,
    ) {
        match event {
            riffle::ConnEvent::Accepted(Ok(stream)) => {
                let id = insert_conn(conns, riffle::Conn::new(stream));
                if let Some(reader) = conns[id].as_mut().and_then(riffle::Conn::take_reader) {
                    ops.push(read_op(id, reader));
                }
                ops.push(accept_op(&self.accept));
            }
            // The listener is gone; do not re-arm into a spin.
            riffle::ConnEvent::Accepted(Err(_)) => {}
            riffle::ConnEvent::Read {
                conn: id,
                result,
                buf,
                reader,
            } => {
                match result {
                    Ok(0) | Err(_) => {
                        self.close_conn(conns, id);
                        return;
                    }
                    Ok(read) => {
                        let Some(conn) = conns[id].as_mut() else {
                            return;
                        };
                        // The read half is back for the next read.
                        conn.reader = Some(reader);
                        conn.decoder.push(&buf[..read]);
                    }
                }
                self.handle_frames(id, conns).await;
                if let Some(reader) = conns[id].as_mut().and_then(riffle::Conn::take_reader) {
                    ops.push(read_op(id, reader));
                }
            }
            riffle::ConnEvent::Write {
                conn: id,
                result,
                mut buf,
                writer,
            } => {
                let Some(conn) = conns[id].as_mut() else {
                    return;
                };
                conn.writer = riffle::Writer::Idle(writer);
                if result.is_err() {
                    self.close_conn(conns, id);
                    return;
                }
                // `write_all` hands the buffer back untouched. It is the
                // *spare*, never `out`: bytes queued while the write was in
                // flight are still there and must not be replaced.
                buf.clear();
                conn.spare = buf;
            }
        }
    }

    /// Drops one connection and releases every pipeline its lanes claimed.
    ///
    /// Lanes are per connection, so a UI that goes away must not leave a
    /// watch-only runtime running: the claim is the only thing keeping it up.
    fn close_conn(&mut self, conns: &mut [Option<riffle::Conn>], id: usize) {
        let Some(mut conn) = conns[id].take() else {
            return;
        };
        // The connection's desired chat rooms go with it.
        self.chat_conn_closed(id);
        // The pair of `rpc: client connected`: without it a log cannot say
        // whether a UI that stopped updating went away or was dropped here.
        info!("rpc: client disconnected");
        // Collect first: stopping a producer mutates the connection while the
        // lane set is borrowed.
        let keys: Vec<StreamKey> = conn.lanes.iter().cloned().collect();
        for key in &keys {
            conn.stop_lane(key);
            self.registry.detach(key);
        }
    }

    /// Decodes and answers every complete frame already buffered.
    async fn handle_frames(&mut self, id: usize, conns: &mut [Option<riffle::Conn>]) {
        let mut close = false;
        loop {
            let Some(conn) = conns[id].as_mut() else {
                return;
            };
            let frame = match conn.decoder.next_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(_) => {
                    close = true;
                    break;
                }
            };
            // Media is the daemon's direction. A client that sends a class-1
            // frame is not speaking this protocol, and the frame is not a
            // message to guess at.
            if frame.class() != siphon_shared::riffle::FrameClass::Control {
                warn!(target: "rpc", class = %frame.class(), "rpc: a client sent a media frame");
                close = true;
                break;
            }
            match siphon_shared::riffle::codec::decode::<siphon_shared::riffle::ClientMessage>(
                frame.payload(),
            ) {
                // Sent instead of `Hello`, and only on a provisional connection.
                Ok(siphon_shared::riffle::ClientMessage::PairConfirm { sas, name }) => {
                    if !self.confirm_pairing(conn, &sas, &name).await {
                        close = true;
                        break;
                    }
                }
                // A provisional connection may send that one message and
                // nothing else; the daemon serves it no state until the code
                // matches.
                Ok(_) if conn.provisional().is_some() => {
                    warn!(target: "rpc", "quic: a provisional connection sent something else");
                    close = true;
                    break;
                }
                Ok(siphon_shared::riffle::ClientMessage::Hello {
                    magic,
                    protocol,
                    app_version,
                }) => {
                    if magic != siphon_shared::riffle::MAGIC
                        || protocol != siphon_shared::riffle::PROTOCOL_VERSION
                    {
                        let reason = format!(
                            "protocol {protocol} (backend speaks {})",
                            siphon_shared::riffle::PROTOCOL_VERSION
                        );
                        close = !conn.push(&ServerMessage::Rejected(reason));
                        break;
                    }
                    info!(%app_version, "rpc: client connected");
                    // A fresh connection starts with no lanes; this only ever
                    // carries the snapshot's own (empty) set.
                    let snapshot = self.snapshot(&conn.lanes, conn.stats(Instant::now()));
                    let queued = conn.push(&ServerMessage::Welcome {
                        protocol: siphon_shared::riffle::PROTOCOL_VERSION,
                        server_version: env!("CARGO_PKG_VERSION").to_owned(),
                    }) && conn.push(&ServerMessage::Snapshot(Box::new(snapshot)));
                    if !queued {
                        close = true;
                        break;
                    }
                    conn.mark_ready();
                }
                Ok(siphon_shared::riffle::ClientMessage::Request {
                    id: request_id,
                    request,
                }) => {
                    // The request handler owns the connection it arrived on:
                    // lanes are per connection, and a lane update must be
                    // written to that connection's queue rather than broadcast.
                    let result = self.handle_request(request, conn, id).await;
                    if !conn.push(&ServerMessage::Response {
                        id: request_id,
                        result,
                    }) {
                        close = true;
                        break;
                    }
                }
                Err(_) => {
                    close = true;
                    break;
                }
            }
        }
        if close {
            self.close_conn(conns, id);
        }
    }

    /// Answers one `PairConfirm`. `false` closes the connection.
    ///
    /// Three things must hold: the connection is provisional, the code repeats
    /// the one the daemon derived for this handshake, and the operator approved
    /// that code with `siphon-daemon pair`. The code is what rules out a man in
    /// the middle; the approval is what rules out a client the operator never
    /// looked at. Only then is the key written to `peers.json`, and the
    /// connection becomes an ordinary one.
    ///
    /// Both files are touched with `compio::fs`, because this runs on the
    /// reactor. Pairing happens once, on a human's keystroke, but a blocking
    /// read there would stall every other task all the same.
    async fn confirm_pairing(&self, conn: &mut riffle::Conn, sas: &quic::Sas, name: &str) -> bool {
        let Some(provisional) = conn.provisional() else {
            warn!(target: "rpc", "rpc: PairConfirm on a connection that was not pairing");
            return false;
        };
        if *sas != provisional.sas {
            warn!(target: "rpc", "quic: the pairing code did not match");
            return false;
        }
        let Some(trust) = self.trust_state.trust.as_ref() else {
            warn!(target: "rpc", "quic: pairing is not configured on this daemon");
            return false;
        };
        let Some(pairing) = PairingWindow::read_async(trust.pairing()).await else {
            warn!(target: "rpc", "quic: no pairing window is open");
            return false;
        };
        if !pairing.is_open() {
            warn!(target: "rpc", "quic: the pairing window has expired");
            return false;
        }
        if !pairing.approved(&provisional.sas) {
            warn!(target: "rpc", "quic: the pairing code was not approved by an operator");
            return false;
        }
        let spki = provisional.spki;
        let mut peers = match Peers::load_async(trust.peers()).await {
            Ok(peers) => peers,
            Err(error) => {
                warn!(target: "rpc", %error, "quic: could not read peers.json to pair a client");
                return false;
            }
        };
        if let Err(error) = peers.add_async(name, &spki).await {
            warn!(target: "rpc", %error, "quic: could not write peers.json");
            return false;
        }
        info!(target: "rpc", %name, %spki, "quic: paired a new client");

        conn.clear_provisional();
        let snapshot = self.snapshot(&conn.lanes, conn.stats(Instant::now()));
        let queued = conn.push(&ServerMessage::Welcome {
            protocol: siphon_shared::riffle::PROTOCOL_VERSION,
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
        }) && conn.push(&ServerMessage::Snapshot(Box::new(snapshot)));
        if queued {
            conn.mark_ready();
            // The window has done its job: nothing else may be admitted with an
            // unknown key.
            if let Err(error) = PairingWindow::close_async(trust.pairing()).await {
                warn!(target: "rpc", %error, "quic: could not close the pairing window");
            }
            // Publish both changes now rather than at the next tick: the new
            // key is allowed from here on, and the closed window must stop
            // admitting unknown ones immediately.
            if let Err(error) = trust.refresh(&self.trust_state.shared).await {
                warn!(target: "rpc", %error, "quic: could not refresh the trust snapshot");
            }
        }
        queued
    }

    /// Drops provisional connections whose window has ended.
    fn expire_provisional(&mut self, conns: &mut [Option<riffle::Conn>]) {
        let now_ms = quic::now_ms();
        let expired: Vec<usize> = conns
            .iter()
            .enumerate()
            .filter(|(_, slot)| {
                slot.as_ref()
                    .and_then(|conn| conn.provisional())
                    .is_some_and(|provisional| provisional.expires_ms <= now_ms)
            })
            .map(|(id, _)| id)
            .collect();
        for id in expired {
            info!(target: "rpc", "quic: a pairing attempt timed out");
            self.close_conn(conns, id);
        }
    }

    /// Encodes each queued update once and hands the bytes to every connection.
    fn flush_bus(&mut self, conns: &mut [Option<riffle::Conn>], ops: &FuturesUnordered<Op>) {
        let mut overflowed: Vec<usize> = Vec::new();
        for broadcast in self.bus.take_pending() {
            self.frame.clear();
            if siphon_shared::riffle::codec::encode(
                &ServerMessage::Update(broadcast.update),
                &mut self.frame,
            )
            .is_err()
            {
                continue;
            }
            for conn in conns.iter_mut().flatten() {
                if conn.is_ready() {
                    conn.out.borrow_mut().extend_from_slice(&self.frame);
                }
            }
        }
        for (id, slot) in conns.iter_mut().enumerate() {
            let Some(conn) = slot.as_mut() else {
                continue;
            };
            let out_len = conn.out.borrow().len();
            if out_len > riffle::MAX_OUT {
                // Closed after this loop: `close_conn` needs all of `conns`, and
                // this loop holds one connection at a time.
                overflowed.push(id);
                continue;
            }
            if conn.is_ready()
                && out_len > 0
                && let Some(writer) = conn.take_writer()
            {
                std::mem::swap(&mut *conn.out.borrow_mut(), &mut conn.spare);
                let buf = std::mem::take(&mut conn.spare);
                // The out buffer is empty again, so a pipe lane that stopped for
                // room may fill it. The write below carries what was there.
                conn.resume_media();
                ops.push(write_op(id, writer, buf));
            }
        }
        for id in overflowed {
            self.close_conn(conns, id);
        }
    }

    /// Runs one background future and delivers its result through the app
    /// queue, so no select ever polls a job future and drops a completed one.
    pub fn spawn_job<F: Future<Output = JobDone> + 'static>(&self, future: F) {
        let tx = self.jobs_tx.clone();
        compio::runtime::spawn(async move {
            let done = future.await;
            let _ = tx.send(Box::new(done));
        })
        .detach();
    }

    async fn handle_job(&mut self, done: JobDone) {
        match done {
            JobDone::AddResolved(login, result) => {
                self.complete_add_login(login, *result).await;
            }
            JobDone::LiveRefreshed(id, result) => {
                self.complete_live_refresh(id, result);
            }
            JobDone::LiveRefreshRetry(id, epoch) => {
                self.on_live_refresh_retry(id, epoch);
            }
            JobDone::LoginDeviceFinished(epoch, result) => {
                self.on_login_device_finished(epoch, result);
            }
            JobDone::LoginPollDue(epoch) => {
                self.on_login_poll_due(epoch);
            }
            JobDone::LoginPollFinished(epoch, result) => {
                self.on_login_poll_finished(epoch, result);
            }
            JobDone::LoginExchangeFinished(epoch, result) => {
                self.on_login_exchange_finished(epoch, result).await;
            }
            JobDone::TvRefreshed(result) => {
                self.on_tv_refreshed(result).await;
            }
            JobDone::TvAccessValidated(access, result) => {
                self.on_tv_access_validated(access, result).await;
            }
            JobDone::AccountAvatarResolved(user_id, avatar) => {
                self.on_account_avatar_resolved(user_id, avatar);
            }
            JobDone::StreaksFetched(result) => {
                self.on_streaks_fetched(result);
            }
            JobDone::HeartbeatDone(channel_id, ok) => {
                if !ok {
                    tracing::info!(
                        target: "watchpoints",
                        "heartbeat for channel {channel_id} failed to send"
                    );
                }
            }
            JobDone::PointsContextFetched(channel_id, result) => {
                self.on_points_context_fetched(channel_id, result);
            }
            JobDone::ClaimFinished(channel_id, claim_id, result) => {
                self.on_claim_finished(channel_id, claim_id, result);
            }
            JobDone::SaveFinished(result) => {
                let owed = self.save.finished();
                if let Err(error) = result {
                    self.set_error(format!("config save failed: {error}"));
                }
                if owed {
                    self.queue_save();
                }
            }
            JobDone::UpdateCheckFinished(result) => self.on_update_check_finished(result),
            JobDone::UpdateDownloadFinished(result) => self.finish_update_download(result),
            JobDone::SubscribeCheckDue(topic, sub_id, attempt) => {
                let unconfirmed = matches!(
                    self.hermes_state.sub_ids.get(&topic),
                    Some(entry)
                        if entry.sub_id == sub_id
                            && entry.attempt == attempt
                            && entry.state == SubState::Pending
                );
                if unconfirmed {
                    // A live socket with a dead topic never heals on its own:
                    // run it through the socket reconnect so backoff and the
                    // welcome replay retry the topic.
                    tracing::info!(
                        target: "hermes",
                        "subscription to {topic} not confirmed, reconnecting"
                    );
                    if self.hermes_state.socket.open().is_some() {
                        self.on_disconnect("subscription-unconfirmed").await;
                    }
                }
            }
            JobDone::ConnectFinished(outcome) => {
                self.complete_connect(*outcome).await;
            }
            JobDone::PendingConnectFinished(epoch, socket) => {
                self.complete_pending_connect(epoch, socket).await;
            }
            JobDone::BaselineRefreshed(outcome) => {
                self.complete_baseline(*outcome).await;
            }
            JobDone::AvatarCached(id, avatar) => {
                self.channels_state.avatars_pending.remove(&id);
                let Some(avatar) = avatar else {
                    return;
                };
                let flags = self
                    .config
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
                    .cloned();
                if let Some(user) = self.channels_state.by_id.get_mut(&id) {
                    user.avatar = Some(avatar);
                    let view = user.view(flags.as_ref());
                    self.bus.publish(Update::ChannelUpsert(Box::new(view)));
                }
            }
            JobDone::Registry(job) => self.registry.apply(job).await,
            JobDone::ChatConnectFinished(generation, outcome) => {
                self.complete_chat_connect(generation, *outcome);
            }
            JobDone::EmoteImageCached(image_url, cached) => {
                self.on_emote_image_cached(&image_url, cached);
            }
            JobDone::ChatEmotesLoaded(channel, generation, sets) => {
                self.on_chat_emotes_loaded(channel, generation, *sets);
            }
            JobDone::ChatGlobalEmotesLoaded(sets) => {
                self.on_chat_global_emotes_loaded(*sets);
            }
            JobDone::ChatPinSnapshot(channel, pinned) => {
                self.on_chat_pin_snapshot(channel, pinned);
            }
            JobDone::ChatPredictionSnapshot(channel, prediction) => {
                self.on_chat_prediction_snapshot(channel, prediction);
            }
            JobDone::ChatPredictionBetDone(channel, result) => match result {
                Ok(()) => {
                    // Refresh the snapshot so the card shows the own bet
                    // even if the user-topic event has not arrived yet.
                    self.start_prediction_snapshot(channel);
                }
                Err(error) => {
                    tracing::info!(target: "chat", "bet in {channel}: {error}");
                    self.bus.publish(Update::ChatNotice {
                        channel,
                        message: error,
                    });
                }
            },
            JobDone::ChatPinActionDone(channel, result) => {
                if let Err(error) = result {
                    tracing::info!(target: "chat", "pin action in {channel}: {error}");
                    self.bus.publish(Update::ChatNotice {
                        channel,
                        message: error,
                    });
                }
            }
            JobDone::ChatEventsConnectFinished(generation, outcome) => {
                self.complete_chat_events_connect(generation, *outcome);
            }
            JobDone::ChatSevenTvSetRefreshed(set_id, map) => {
                self.on_seven_tv_set_refreshed(set_id, map);
            }
            JobDone::ChatSevenTvOwnSetsDiscovered(owner, ids) => {
                self.on_seven_tv_own_sets_discovered(owner, ids);
            }
            JobDone::ChatBttvConnectFinished(generation, outcome) => {
                self.complete_chat_bttv_connect(generation, *outcome);
            }
            JobDone::ChatBttvSetRefreshed(channel, map) => {
                self.on_bttv_set_refreshed(channel, map);
            }
        }
    }

    async fn handle_request(
        &mut self,
        request: Request,
        conn: &mut riffle::Conn,
        conn_id: usize,
    ) -> Result<Response, RpcError> {
        match request {
            Request::AddLogin { login } => {
                self.request_add_login(&login);
                Ok(Response::Ack)
            }
            Request::RemoveChannel(channel) => self.apply_remove_channel(channel),
            Request::SetRecordDir(dir) => {
                // An empty path is how a settings field clears itself.
                let dir = dir.filter(|dir| !dir.trim().is_empty());
                self.config.record_dir.clone_from(&dir);
                self.registry.set_output(dir.map(PathBuf::from));
                self.publish_config();
                self.queue_save();
                Ok(Response::Ack)
            }
            Request::SetRecordDualFormat(value) => {
                self.config.record_dual_format = value;
                self.registry.set_dual_format(value);
                self.publish_config();
                self.queue_save();
                Ok(Response::Ack)
            }
            Request::SetRecord { channel, record } => self.apply_set_record(channel, record),
            Request::LoginStart => {
                self.start_login();
                Ok(Response::Ack)
            }
            Request::LoginCancel => {
                self.cancel_login();
                Ok(Response::Ack)
            }
            Request::Logout => {
                self.logout().await;
                Ok(Response::Ack)
            }
            Request::ClaimPoints { channel } => {
                if self.config.watchpoints_active {
                    self.spawn_points_context(channel);
                }
                Ok(Response::Ack)
            }
            Request::ClearError => {
                self.clear_error();
                Ok(Response::Ack)
            }
            Request::ApplyUpdate => {
                self.handle_apply_update();
                Ok(Response::Ack)
            }
            Request::PipelineStop { key, force } => {
                self.registry.stop_pipeline(&key, force);
                Ok(Response::Ack)
            }
            Request::PipelineRestart(key) => {
                self.registry.restart_pipeline(&key);
                Ok(Response::Ack)
            }
            Request::DisconnectViewers(key) => {
                self.registry.disconnect_viewers(&key);
                Ok(Response::Ack)
            }
            Request::RecordOnce { login, quality } => self.apply_record_once(&login, quality),
            Request::StreamOpen { key, playback } => self.stream_open(conn, key, playback).await,
            Request::StreamUpdate { key, playback } => self.stream_update(conn, &key, playback),
            Request::StreamClose { key } => self.stream_close(conn, key),
            Request::StreamSeek { key, target } => self.stream_seek(conn, &key, target).await,
            Request::GetSnapshot => Ok(Response::Snapshot(Box::new(
                self.snapshot(&conn.lanes, conn.stats(Instant::now())),
            ))),
            Request::GetStreamDetail(key) => self
                .registry
                .detail(&key, 256)
                .map_or(Err(RpcError::NotFound), |detail| {
                    Ok(Response::StreamDetail(Box::new(detail)))
                }),
            Request::ListSegments { key, limit } => self
                .registry
                .segments(&key, usize::try_from(limit).unwrap_or(usize::MAX))
                .map_or(Err(RpcError::NotFound), |segments| {
                    Ok(Response::Segments(segments))
                }),
            Request::GetArena => Ok(Response::Arena(self.registry.arena_summary())),
            Request::GetDownloader => Ok(Response::Downloader(self.registry.downloader_summary())),
            Request::GetDisk(key) => self
                .registry
                .disk_view(&key)
                .map_or(Err(RpcError::NotFound), |view| Ok(Response::Disk(view))),
            Request::GetAvatar { id } => get_avatar(id).await,
            Request::GetEmoteImage { id } => crate::chat::get_emote_image(id).await,
            Request::ChatSetRooms(channels) => {
                self.handle_chat_set_rooms(conn_id, &channels).await;
                Ok(Response::Ack)
            }
            Request::ChatSend {
                channel,
                text,
                reply_to,
            } => {
                self.handle_chat_send(channel, &text, reply_to.as_deref())
                    .await
            }
            Request::ChatPin {
                channel,
                message_id,
                duration_secs,
            } => self.handle_chat_pin(channel, &message_id, duration_secs),
            Request::ChatPinSetDuration {
                channel,
                duration_secs,
            } => self.handle_chat_pin_set_duration(channel, duration_secs),
            Request::ChatUnpin { channel } => self.handle_chat_unpin(channel),
            Request::PredictionPlaceBet {
                channel,
                prediction_id,
                outcome_id,
                points,
            } => self.handle_prediction_bet(channel, &prediction_id, &outcome_id, points),
            Request::SetThirdPartyEmotes(on) => {
                self.config.chat_third_party_emotes = on;
                self.publish_config();
                self.queue_save();
                self.chat_third_party_toggled(on);
                Ok(Response::Ack)
            }
            Request::SetWatchpointsActive(on) => {
                self.set_watchpoints_active(on);
                self.publish_config();
                self.queue_save();
                Ok(Response::Ack)
            }
        }
    }

    /// Attaches a lane, or updates one already attached on this connection,
    /// and starts the task that feeds it.
    ///
    /// Re-opening is idempotent: the lane set is checked before `attach`,
    /// because the registry counts claims on a pipeline and knows nothing about
    /// lanes, so a second `attach` would be a second claim that no close would
    /// ever release.
    ///
    /// `PlaybackPosition::Live` starts at the next published segment: there is
    /// nothing to align, because that segment has not arrived yet. An absolute
    /// position is a seek with no reply, so it is GOP-aligned exactly like one —
    /// the lane starts at the keyframe at or before the target, in the segment
    /// that holds it, and its producer is (re)started there.
    ///
    /// A connection whose carrier cannot send media at all is a typed refusal
    /// *before* the pipeline is attached: a lane that attached and then fed
    /// nothing would look like a live stream that produces no picture. Only a
    /// QUIC peer without DATAGRAM is that; the pipe carries class-1 frames on
    /// the connection the control plane is already using.
    async fn stream_open(
        &self,
        conn: &mut riffle::Conn,
        key: StreamKey,
        playback: StreamPlayback,
    ) -> Result<Response, RpcError> {
        let Some(media) = conn.media(Rc::clone(&self.media_wake)) else {
            return Err(quic_without_datagrams());
        };
        let now = Instant::now();
        let opened = !conn.lanes.contains(&key);
        let (place, runtime) = if opened {
            let runtime = self.registry.attach(&key).await?;
            (Some(runtime.place()), Some(runtime))
        } else {
            (self.registry.place(&key), None)
        };
        let current_ms = conn
            .lanes
            .handle(&key)
            .map(|handle| handle.playhead_ms(now));
        let buffer_ms = u64::from(
            playback
                .buffer_ms
                .clamp(crate::lane::MIN_BUFFER_MS, crate::lane::MAX_BUFFER_MS),
        );
        let target_ms = position_of(playback.position, place, current_ms, buffer_ms);
        let point = match playback.position {
            PlaybackPosition::Live => None,
            PlaybackPosition::Absolute { .. } => self.registry.seek_point(&key, target_ms).await,
        };
        let live_edge_ms = place.map(|place| place.position_ms);
        // The estimate starts where the daemon will actually serve, so a starved
        // check and the push rule agree with the first access unit.
        let position_ms = point.map_or(target_ms, |point| point.start_pts_ms);
        conn.lanes.open(
            key.clone(),
            playback,
            position_ms,
            live_edge_ms,
            now,
            wall_ms(),
        );
        if let Some(point) = point {
            conn.lanes.begin_at(
                &key,
                Start {
                    sequence: point.start_sequence,
                    pts_ms: point.start_pts_ms,
                },
                live_edge_ms,
                now,
            );
        }
        // A fresh lane needs a producer; so does one re-opened at an absolute
        // position, because where it starts moved.
        if opened || point.is_some() {
            let Some(runtime) = runtime.or_else(|| self.registry.stream(&key)) else {
                conn.lanes.remove(&key);
                self.registry.detach(&key);
                return Err(RpcError::Failed(
                    "the pipeline stopped before the lane could start".to_owned(),
                ));
            };
            let Some(handle) = conn.lanes.handle(&key) else {
                return Err(RpcError::NotFound);
            };
            let Some(consumer) = runtime.lane_consumer() else {
                conn.lanes.remove(&key);
                self.registry.detach(&key);
                return Err(RpcError::Failed(
                    "the pipeline has no scheduler left".to_owned(),
                ));
            };
            if !conn.start_lane(
                key.clone(),
                handle,
                consumer,
                Rc::new(media),
                Rc::clone(&self.media_wake),
            ) {
                conn.lanes.remove(&key);
                self.registry.detach(&key);
                return Err(RpcError::Failed(
                    "the pipeline stopped before the lane could register".to_owned(),
                ));
            }
        }
        if !Self::push_lane(conn, &key, now, place) {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::Ack)
    }

    /// The periodic correction. A key this connection never opened is
    /// `NotFound`: an update states where a lane is, it does not attach one.
    fn stream_update(
        &self,
        conn: &mut riffle::Conn,
        key: &StreamKey,
        playback: StreamPlayback,
    ) -> Result<Response, RpcError> {
        if !conn.lanes.contains(key) {
            return Err(RpcError::NotFound);
        }
        let now = Instant::now();
        let place = self.registry.place(key);
        let current_ms = conn.lanes.handle(key).map(|handle| handle.playhead_ms(now));
        let buffer_ms = u64::from(
            playback
                .buffer_ms
                .clamp(crate::lane::MIN_BUFFER_MS, crate::lane::MAX_BUFFER_MS),
        );
        // A live lane's estimate also trails the producer's own sent
        // frontier by one buffer: the window's edge can lag what the
        // producer already sent (segments dispatch to consumers before
        // the window publishes them), and anchoring to the lagging edge
        // balloons `ahead` and pauses the producer for the whole lag.
        // `position_of` already never moves the estimate backward, so
        // seeding `current` with the sent frontier keeps the estimate
        // glued to `sent - buffer` whenever the window lags behind it.
        let current_ms = match playback.position {
            PlaybackPosition::Live => {
                let sent_ms = conn.lanes.handle(key).map_or(0, |handle| handle.sent_ms());
                Some(
                    current_ms
                        .unwrap_or(0)
                        .max(sent_ms.saturating_sub(buffer_ms)),
                )
            }
            PlaybackPosition::Absolute { .. } => current_ms,
        };
        let position_ms = position_of(playback.position, place, current_ms, buffer_ms);
        let live_edge_ms = place.map(|place| place.position_ms);
        let (dropped_video, dropped_audio, sent_ms, ahead_ms) =
            conn.lanes.handle(key).map_or((0, 0, 0, 0), |handle| {
                (
                    handle.dropped_video(),
                    handle.dropped_audio(),
                    handle.sent_ms(),
                    handle.buffered_ahead_ms(now),
                )
            });
        tracing::debug!(
            target: "media",
            channel = key.channel,
            position_ms,
            live_edge_ms,
            dropped_video,
            dropped_audio,
            sent_ms,
            ahead_ms,
            media_failed = conn.stats(now).lost,
            "stream update"
        );
        conn.lanes.open(
            key.clone(),
            playback,
            position_ms,
            live_edge_ms,
            now,
            wall_ms(),
        );
        if !Self::push_lane(conn, key, now, place) {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::Ack)
    }

    /// Closes a lane, stops its producer and releases its claim. Closing twice
    /// is an ack, not an error: the lane is simply not there any more.
    fn stream_close(&self, conn: &mut riffle::Conn, key: StreamKey) -> Result<Response, RpcError> {
        if conn.lanes.remove(&key) {
            conn.stop_lane(&key);
            self.registry.detach(&key);
            if !conn.push(&ServerMessage::Update(Update::LaneRemove(key))) {
                return Err(RpcError::Disconnected);
            }
        }
        Ok(Response::Ack)
    }

    /// Answers where the daemon will start serving, and moves the lane there.
    ///
    /// The answer is a keyframe, not the target: the last video keyframe at or
    /// before the target in the retained window, plus the playlist sequence of
    /// the segment that holds it. The lane's estimate moves to that keyframe and
    /// its producer is restarted from that segment, so the first access unit the
    /// client receives is the one the answer named.
    ///
    /// A target older than the window is clamped forward to the window's oldest
    /// segment and reported as `trimmed`, because the daemon cannot serve what it
    /// no longer retains. A gap between the served start and the target is the
    /// client's to discard, exactly as on a forward seek.
    ///
    /// [`LaneState::Starved`]: siphon_shared::riffle::LaneState::Starved
    async fn stream_seek(
        &self,
        conn: &mut riffle::Conn,
        key: &StreamKey,
        target: PlaybackPosition,
    ) -> Result<Response, RpcError> {
        if !conn.lanes.contains(key) {
            return Err(RpcError::NotFound);
        }
        let Some(media) = conn.media(Rc::clone(&self.media_wake)) else {
            return Err(quic_without_datagrams());
        };
        let now = Instant::now();
        let place = self.registry.place(key);
        // A seek to live means the edge itself, not a buffer behind it.
        let target_ms = position_of(target, place, None, 0);
        // A pipeline that retains nothing yet has no keyframe to name. The
        // answer is where it will start, and it is a clamp: the target was not
        // honored as asked.
        let started = self
            .registry
            .seek_point(key, target_ms)
            .await
            .unwrap_or_else(|| StreamStarted {
                start_pts_ms: target_ms,
                start_sequence: place.map_or(0, |place| place.sequence),
                trimmed: true,
            });
        let start = Start {
            sequence: started.start_sequence,
            pts_ms: started.start_pts_ms,
        };
        let live_edge_ms = place.map(|place| place.position_ms);
        if !conn.lanes.begin_at(key, start, live_edge_ms, now) {
            return Err(RpcError::NotFound);
        }
        let Some(runtime) = self.registry.stream(key) else {
            return Err(RpcError::Failed(
                "the pipeline stopped before the seek could be served".to_owned(),
            ));
        };
        let Some(handle) = conn.lanes.handle(key) else {
            return Err(RpcError::NotFound);
        };
        let Some(consumer) = runtime.lane_consumer() else {
            return Err(RpcError::Failed(
                "the pipeline has no scheduler left".to_owned(),
            ));
        };
        if !conn.start_lane(
            key.clone(),
            handle,
            consumer,
            Rc::new(media),
            Rc::clone(&self.media_wake),
        ) {
            return Err(RpcError::Failed(
                "the pipeline stopped before the lane could register".to_owned(),
            ));
        }
        if !Self::push_lane(conn, key, now, place) {
            return Err(RpcError::Disconnected);
        }
        Ok(Response::StreamStarted(started))
    }

    /// Writes one lane row straight to the owning connection's queue.
    ///
    /// The update bus broadcasts the same encoded bytes to every client, so a
    /// lane update must never be published there: it would leak this
    /// connection's lanes into every other UI. Everything the bus carries is
    /// daemon-wide and identical for every connection; a lane is neither.
    fn push_lane(
        conn: &riffle::Conn,
        key: &StreamKey,
        now: Instant,
        place: Option<LanePlace>,
    ) -> bool {
        let window_start_ms = place.map_or(0, |place| place.window_start_ms);
        let Some(view) = conn.lanes.view(key, now, window_start_ms) else {
            return true;
        };
        conn.push(&ServerMessage::Update(Update::Lane(view)))
    }

    /// Snapshot built on demand from app state, the registry and metrics.
    ///
    /// `lanes` is the asking connection's own set: lanes are per connection, so
    /// there is no global list to read here.
    #[must_use]
    pub fn snapshot(&self, lanes: &Lanes, stats: ConnStats) -> Snapshot {
        let mut channels = Vec::with_capacity(self.config.channels.len());
        for channel in &self.config.channels {
            let view = self.channels_state.by_id.get(&channel.id).map_or_else(
                || ChannelView {
                    id: channel.id,
                    login: channel.login.clone(),
                    display_name: channel
                        .display_name
                        .clone()
                        .unwrap_or_else(|| channel.login.clone()),
                    chat_color: gql::fallback_color(channel.id),
                    avatar: None,
                    live: false,
                    title: None,
                    game: None,
                    game_id: None,
                    viewers: None,
                    collaboration_viewers: None,
                    stream_start_ms: None,
                    last_live_ms: None,
                    stream_id: None,
                    error: None,
                    record: channel.record,
                    points: None,
                },
                |detail| detail.view(Some(channel)),
            );
            channels.push(view);
        }
        Snapshot {
            config: self.config.clone(),
            conn: self.conn,
            conn_stats: stats,
            channels,
            pending: self.channels_state.pending.clone(),
            pipelines: self.registry.views(),
            lanes: lanes.views(Instant::now(), |key| self.registry.window_start_ms(key)),
            arena: self.registry.arena_summary(),
            downloader: self.registry.downloader_summary(),
            logs: self.bus.logs(),
            error: self.error.clone(),
            update: self.updates.offer.as_ref().map(update::update_view),
            auth: self.login_state.view.clone(),
            points_balance: self.watchpoints.balance(),
            chat_rooms: self.chat_snapshot_rooms(),
        }
    }

    pub fn publish_config(&self) {
        self.bus.publish(Update::Config(self.config.clone()));
    }

    pub fn publish_pending(&self) {
        self.bus
            .publish(Update::Pending(self.channels_state.pending.clone()));
    }

    pub fn set_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        tracing::info!(target: "app", "{message}");
        self.bus.log(LogLevel::Error, "app", message.clone());
        self.error = Some(message.clone());
        self.bus.publish(Update::Error(Some(message)));
    }

    pub fn clear_error(&mut self) {
        // Always publish the clear: the registry and other spawned tasks
        // publish `Error` straight onto the bus without going through
        // `set_error`, so `self.error` can be `None` while the banner is up
        // — and a Dismiss that publishes nothing leaves it undismissible.
        self.error = None;
        self.bus.publish(Update::Error(None));
        // A channel's own resolve failure is not the global banner: a failed
        // refresh writes it on the row, and only the next success or this
        // explicit clear takes it off. Publishing the view without clearing
        // would leave a warning stuck on an otherwise healthy channel.
        let stale: Vec<u64> = self
            .channels_state
            .by_id
            .iter()
            .filter(|(_, detail)| detail.error.is_some())
            .map(|(&id, _)| id)
            .collect();
        for id in stale {
            let config = self.channel_config(id);
            if let Some(detail) = self.channels_state.by_id.get_mut(&id) {
                detail.error = None;
                self.bus.publish(Update::ChannelUpsert(Box::new(
                    detail.view(config.as_ref()),
                )));
            }
        }
    }

    /// Re-reads `peers.json` and `pairing.json` into the verifier's snapshot.
    ///
    /// The verifier cannot read a file — rustls calls it synchronously on this
    /// thread — so this tick is what makes the files live: an operator's edit to
    /// `peers.json` takes effect within a second, and revoking a device no
    /// longer needs a restart. `compio::fs`, never `std::fs`: this is the
    /// reactor.
    ///
    /// A file that does not parse keeps the previous snapshot. An edit in
    /// progress must not revoke every client, and a malformed allowlist is
    /// already an error at startup, where the operator is looking.
    pub(crate) async fn refresh_trust(&mut self) {
        // The tick can be much faster than a second (a live connection's
        // keepalive and telemetry deadlines are shorter), so the snapshot has
        // its own due time rather than being re-read on every deadline.
        if self.trust_state.trust.is_none() || Instant::now() < self.trust_state.refresh_at {
            return;
        }
        self.trust_state.refresh_at = Instant::now() + crate::constants::TRUST_REFRESH;
        let Some(trust) = self.trust_state.trust.as_ref() else {
            return;
        };
        match trust.refresh(&self.trust_state.shared).await {
            Ok(true) => info!(target: "rpc", "quic: the trust snapshot changed"),
            Ok(false) => {}
            Err(error) => warn!(
                target: "rpc",
                %error,
                "quic: keeping the last trust snapshot, the files did not parse"
            ),
        }
    }

    /// Publishes telemetry, so a UI showing live counters updates without polling.
    pub(crate) fn publish_telemetry(&mut self) {
        self.telemetry_at = Instant::now() + crate::constants::TELEMETRY_INTERVAL;
        let arena = self.registry.arena_summary();
        if arena != self.last_published.arena {
            self.last_published.arena = arena;
            self.bus.publish(Update::Arena(arena));
        }
        let downloader = self.registry.downloader_summary();
        if downloader != self.last_published.downloader {
            self.last_published.downloader = downloader;
            self.bus.publish(Update::Downloader(downloader));
        }
        let views = self.registry.views();
        let mut seen = Vec::with_capacity(views.len());
        for view in views {
            let changed = self
                .last_published
                .pipelines
                .get(&view.key)
                .is_none_or(|old| old != &view);
            if changed {
                self.bus.publish(Update::PipelineUpsert(view.clone()));
            }
            seen.push(view.key.clone());
            self.last_published.pipelines.insert(view.key.clone(), view);
        }
        let removed: Vec<StreamKey> = self
            .last_published
            .pipelines
            .keys()
            .filter(|key| !seen.contains(key))
            .cloned()
            .collect();
        for key in removed {
            self.last_published.pipelines.remove(&key);
            self.bus.publish(Update::PipelineRemove(key));
        }
    }

    pub fn publish_conn_health(&mut self) {
        let conn = if self.hermes_state.socket.welcomed() {
            ConnHealth::Connected
        } else {
            ConnHealth::Connecting
        };
        self.conn = conn;
        self.bus.publish(Update::Conn(conn));
    }

    pub fn publish_no_channels(&mut self) {
        self.conn = ConnHealth::NoChannels;
        self.bus.publish(Update::Conn(ConnHealth::NoChannels));
    }

    pub(crate) fn queue_save(&mut self) {
        if self.save.queue() {
            self.spawn_save();
        }
    }

    fn spawn_save(&self) {
        let config = self.config.clone();
        let path = self.config_path.clone();
        self.spawn_job(async move { JobDone::SaveFinished(config::save(&config, &path).await) });
    }

    /// Publishes one transition, with the row as it stands.
    ///
    /// A notification is an edge, and `ChannelUpsert` is coalesced per channel,
    /// so the event carries the whole view rather than relying on the update
    /// that accompanies it. The client applies its own switches and word filter.
    pub(crate) fn publish_event(
        &self,
        kind: StreamEventKind,
        previous: Option<String>,
        view: ChannelView,
    ) {
        self.bus.publish(Update::StreamEvent(Box::new(StreamEvent {
            kind,
            at_ms: now_ms(),
            previous,
            view: Box::new(view),
        })));
    }

    /// Validates an add request and queues the single resolve. Duplicates,
    /// in-flight resolves and empty input are ignored without touching disk.
    pub fn request_add_login(&mut self, login: &str) -> Option<String> {
        let login = login.trim().to_lowercase();
        if login.chars().count() > 25 {
            self.set_error("a Twitch login is at most 25 characters");
            return None;
        }
        if login.is_empty()
            || self
                .config
                .channels
                .iter()
                .any(|channel| channel.login.eq_ignore_ascii_case(&login))
            || self
                .channels_state
                .pending
                .iter()
                .any(|pending| pending.eq_ignore_ascii_case(&login))
        {
            return None;
        }
        self.channels_state.pending.push(login.clone());
        self.clear_error();
        self.publish_pending();
        let client = Rc::clone(&self.client);
        let client_id = self.client_id.clone();
        let job_login = login.clone();
        self.spawn_job(async move {
            let result = gql::fetch_channel(&client, client_id.as_deref(), &job_login).await;
            JobDone::AddResolved(job_login, Box::new(result))
        });
        Some(login)
    }

    pub(crate) async fn complete_add_login(
        &mut self,
        login: String,
        result: Result<gql::FetchedChannel, GqlError>,
    ) {
        if !self
            .channels_state
            .pending
            .iter()
            .any(|pending| pending.eq_ignore_ascii_case(&login))
        {
            return;
        }
        self.channels_state
            .pending
            .retain(|pending| !pending.eq_ignore_ascii_case(&login));
        self.publish_pending();
        match result {
            Ok(fetched) => {
                let gql::FetchedChannel { user, impossibles } = fetched;
                self.report_impossibles(impossibles);
                if let Some(user) = user {
                    tracing::info!(
                        target: "config",
                        "resolved {} to id {} ({})",
                        login,
                        user.id,
                        user.display_name
                    );
                    if self
                        .config
                        .channels
                        .iter()
                        .any(|existing| existing.id == user.id)
                    {
                        return;
                    }
                    let id = user.id;
                    self.bus.log(
                        LogLevel::Info,
                        "channel",
                        format!("added {} ({})", user.login, id),
                    );
                    self.config.channels.push(siphon_shared::riffle::Channel {
                        login: user.login.clone(),
                        id,
                        display_name: Some(user.display_name.clone()),
                        record: false,
                    });
                    self.publish_config();
                    self.track_channel(user);
                    self.queue_save();
                    self.ensure_subs(id);
                    self.sync_channels();
                    if self.hermes_state.socket.welcomed() {
                        self.subscribe_channel(id).await;
                    }
                } else {
                    tracing::info!(
                        target: "config",
                        "gql returned no channel named {login}, is it a typo?"
                    );
                    self.set_error(format!("channel {login} not found"));
                }
            }
            Err(error) => {
                tracing::info!(target: "config", "channel resolution failed: {error}");
                self.set_error(format!("failed to resolve {login}: {error}"));
            }
        }
    }

    fn apply_remove_channel(&mut self, channel: u64) -> Result<Response, RpcError> {
        let Some(index) = self
            .config
            .channels
            .iter()
            .position(|candidate| candidate.id == channel)
        else {
            return Err(RpcError::NotFound);
        };
        let removed = self.config.channels.remove(index);
        self.registry.set_record(&removed.login, false);
        self.sync_channels();
        self.bus.log(
            LogLevel::Info,
            "channel",
            format!("removed {} ({})", removed.login, removed.id),
        );
        let removed = self.drop_channel(channel);
        self.hermes_state.pending_unsubscribes.extend(removed);
        self.publish_config();
        self.bus.publish(Update::ChannelRemove(channel));
        self.queue_save();
        Ok(Response::Ack)
    }

    /// Drops ids that no longer resolve (deleted/renamed): they disappear from
    /// the persisted list with an error instead of lingering.
    pub fn apply_prune_ids(&mut self, ids: &[u64]) {
        let pruned: Vec<String> = self
            .config
            .channels
            .iter()
            .filter(|channel| ids.contains(&channel.id))
            .map(|channel| {
                channel
                    .display_name
                    .clone()
                    .unwrap_or_else(|| channel.login.clone())
            })
            .collect();
        if pruned.is_empty() {
            return;
        }
        for id in ids {
            self.drop_channel(*id);
        }
        self.config
            .channels
            .retain(|channel| !ids.contains(&channel.id));
        self.publish_config();
        self.queue_save();
        let names = pruned.join(", ");
        if pruned.len() == 1 {
            self.set_error(format!("{names} no longer resolves and was removed"));
        } else {
            self.set_error(format!("{names} no longer resolve and were removed"));
        }
    }

    fn apply_record_once(
        &self,
        login: &str,
        quality: Option<siphon_shared::riffle::QualityRef>,
    ) -> Result<Response, RpcError> {
        if !self.registry.can_record() {
            return Err(RpcError::Failed(
                "recording needs an output directory".to_owned(),
            ));
        }
        let login = login.trim().to_lowercase();
        if login.is_empty() {
            return Err(RpcError::BadRequest("empty login".to_owned()));
        }
        let Some(channel) = self.config.channels.iter().find(|c| c.login == login) else {
            return Err(RpcError::NotFound);
        };
        self.registry
            .record_once(StreamKey::new(channel.id, quality));
        Ok(Response::Ack)
    }

    /// Mirrors the persisted follow list onto the registry's channel table.
    fn sync_channels(&self) {
        self.registry.sync_channels(&self.config.channels);
    }

    fn apply_set_record(&mut self, channel: u64, record: bool) -> Result<Response, RpcError> {
        let Some(entry) = self
            .config
            .channels
            .iter_mut()
            .find(|candidate| candidate.id == channel)
        else {
            return Err(RpcError::NotFound);
        };
        entry.record = record;
        let flags = entry.clone();
        let login = flags.login.clone();
        self.publish_config();
        self.publish_channel_flags(&flags);
        self.queue_save();
        self.bus.log(
            LogLevel::Info,
            "channel",
            format!(
                "recording {} for {login}",
                if record { "enabled" } else { "disabled" }
            ),
        );
        if record {
            if self.registry.can_record() {
                self.registry.set_record(&login, true);
            } else {
                self.set_error("recording needs an output directory");
            }
        } else {
            self.registry.set_record(&login, false);
        }
        Ok(Response::Ack)
    }

    /// Re-sends one channel row after a switch moved, so a controlled toggle
    /// in the UI follows the backend rather than snapping back.
    fn publish_channel_flags(&self, flags: &siphon_shared::riffle::Channel) {
        if let Some(detail) = self.channels_state.by_id.get(&flags.id) {
            self.bus
                .publish(Update::ChannelUpsert(Box::new(detail.view(Some(flags)))));
        }
    }
}

/// The position a lane is at from what it reported.
///
/// `Live` is the pipeline's edge at that moment: the client cannot name a
/// number it does not have, so the daemon resolves it. When the pipeline
/// has no place yet — nothing published, or parked with its window
/// dropped while this lane's producer is paused — `Live` keeps the
/// lane's current estimate instead of zeroing it: zero would strand the
/// producer Paused against a playhead that then takes the whole
/// broadcast to catch up. (A producer anchoring at its first access unit
/// is what establishes the estimate a cold open starts from.)
fn position_of(
    position: PlaybackPosition,
    place: Option<LanePlace>,
    current_ms: Option<u64>,
    buffer_ms: u64,
) -> u64 {
    match position {
        // A live client consumes from the tail of its buffer, not at the
        // edge: anchoring at the edge itself makes every heartbeat jump
        // the playhead to the newest segment end, past access units the
        // producer has not sent yet — which then read as superseded and
        // drop whole (measured: 540 video AUs at the first heartbeat).
        // Anchoring one buffer behind the edge keeps the estimate
        // continuous while the push rule still forwards on arrival.
        PlaybackPosition::Live => match place {
            Some(place) if place.position_ms > 0 => place
                .position_ms
                .saturating_sub(buffer_ms)
                // Never move the estimate backward: the window's edge can
                // lag what the producer already sent (segments dispatch
                // to consumers before the window publishes them), and a
                // backward re-anchor balloons `ahead` and pauses the
                // producer for the whole regression (measured: 20 s).
                .max(current_ms.unwrap_or(0)),
            _ => current_ms.unwrap_or(0),
        },
        PlaybackPosition::Absolute { pts_ms } => pts_ms,
    }
}

/// Wall-clock milliseconds for [`siphon_shared::riffle::LaneView::started_ms`],
/// which is unsigned while [`now_ms`] is signed for the channel rows.
fn wall_ms() -> u64 {
    u64::try_from(now_ms()).unwrap_or_default()
}

/// The refusal a QUIC connection that never negotiated DATAGRAM gets.
fn quic_without_datagrams() -> RpcError {
    RpcError::NoMediaCarrier("this connection did not negotiate QUIC DATAGRAM".to_owned())
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::arena::ArenaSet;
    use crate::gql::ChannelDetail;
    use crate::metrics::DownloaderMetrics;
    use crate::registry::Options as RegistryOptions;
    use crate::registry::Recording;

    fn app() -> App {
        let (downloaders, _downloaders_rx) = kanal::bounded(1);
        let (_accept, accept_rx) = kanal::unbounded();
        let (jobs_tx, jobs_rx) = kanal::unbounded();
        App::new(AppInit {
            config: Config::default(),
            config_path: PathBuf::from("config.json"),
            client: Rc::new(Client::new()),
            registry: Registry::new(
                Rc::new(Client::new()),
                Rc::new(ArenaSet::new()),
                downloaders.to_async(),
                Rc::new(DownloaderMetrics::new(1)),
                RegistryOptions {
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
                Bus::new(),
                jobs_tx.clone(),
            ),
            bus: Bus::new(),
            accept: accept_rx.to_async(),
            jobs: jobs_rx.to_async(),
            jobs_tx,
            client_id: None,
            trust: None,
            trust_shared: SharedTrust::default(),
        })
    }

    fn channel(id: u64, login: &str) -> ChannelDetail {
        ChannelDetail {
            id,
            login: login.to_owned(),
            display_name: login.to_owned(),
            chat_color: siphon_shared::riffle::ChatColor::Twitch(0x00ff_0000),
            profile_image_url: String::new(),
            avatar: None,
            stream_id: None,
            last_stream_id: None,
            live_announced: false,
            announced_stream_id: None,
            stream_title: None,
            stream_start: None,
            last_live: None,
            viewers: None,
            collaboration_viewers: None,
            game: None,
            live: false,
            error: None,
            points_streak: None,
            points_due: false,
            points_credited: false,
            points_claim: false,
        }
    }

    /// The main select rebuilds its receive branches every pass, so dropping a
    /// pending receive must not drop a job queued afterwards.
    #[test]
    fn a_canceled_job_receive_keeps_the_job() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            let (tx, rx) = kanal::unbounded();
            let rx = rx.to_async();
            assert!(
                futures_util::future::poll_immediate(rx.recv())
                    .await
                    .is_none(),
                "nothing queued yet"
            );
            tx.send(7).expect("send");
            assert_eq!(rx.recv().await.expect("job"), 7);
        });
    }

    /// A change that arrives mid-write does not start a second write; it marks
    /// the running one dirty and the completion starts exactly one more.
    #[test]
    fn a_save_queued_while_running_is_coalesced() {
        let mut save = Save::Idle;
        assert!(save.queue(), "an idle save starts");
        assert!(matches!(save, Save::Running { dirty: false }));
        assert!(!save.queue(), "a second request only marks dirty");
        assert!(matches!(save, Save::Running { dirty: true }));

        assert!(save.finished(), "the dirty request is still owed");
        assert!(matches!(save, Save::Idle));
        assert!(save.queue(), "so exactly one more save starts");
        assert!(!save.finished(), "a clean finish owes nothing");
        assert!(matches!(save, Save::Idle));
    }

    /// The phase is one value, so the whole walk is one test: down, connecting,
    /// open, and back down with the attempt advanced.
    #[test]
    fn the_hermes_phase_walks_down_connecting_open_down() {
        compio::runtime::Runtime::new().unwrap().block_on(async {
            use crate::hermes::ConnectOutcome;
            use crate::hermes::Hermes;

            let mut app = app();
            app.channels_state.by_id.insert(1, channel(1, "one"));
            assert!(matches!(app.hermes_state.socket, Hermes::Down { .. }));

            app.hermes_state.socket = Hermes::Connecting { attempt: 2 };
            let (socket, _server) = crate::http::ws::test_loopback().await;
            app.complete_connect(ConnectOutcome {
                socket: Some(socket),
            })
            .await;
            let Hermes::Open(open) = &app.hermes_state.socket else {
                panic!("a live socket opens the phase");
            };
            assert_eq!(open.attempt, 2);
            assert!(!open.welcomed, "the welcome has not arrived yet");

            app.on_disconnect("test").await;
            let Hermes::Down { attempt, .. } = app.hermes_state.socket else {
                panic!("a disconnect backs off");
            };
            assert_eq!(attempt, 3, "a short-lived socket advances the attempt");
        });
    }

    const fn playback() -> StreamPlayback {
        StreamPlayback {
            position: PlaybackPosition::Absolute { pts_ms: 1_000 },
            rate: 1.0,
            buffer_ms: 30_000,
        }
    }

    /// Only a `Due` baseline runs, and only with no connect in flight and the
    /// clock reached: the other two states have no deadline to compare.
    #[test]
    fn the_baseline_clock_is_due_only_for_a_required_fetch() {
        let now = Instant::now();
        assert!(!Baseline::Idle.due(false, now));
        assert!(!Baseline::Fetching.due(false, now));
        let due = Baseline::Due { at: now };
        assert!(!due.due(true, now), "a connect carries the baseline");
        assert!(!due.due(false, now.checked_sub(Duration::from_millis(1)).unwrap()));
        assert!(due.due(false, now));
    }

    #[test]
    fn a_failed_baseline_retries_on_a_minute_clock() {
        let mut app = app();
        app.schedule_baseline_retry();
        let Baseline::Due { at } = app.channels_state.baseline else {
            panic!("a failure arms a retry");
        };
        assert!(at >= Instant::now() + Duration::from_secs(59));
        assert!(at <= Instant::now() + Duration::from_secs(61));
        // A failure does not discharge the owe: the retry must end in a
        // successful fetch, even while a Hermes socket is up.
        assert!(!matches!(app.channels_state.baseline, Baseline::Idle));
    }

    /// Spawned tasks publish `Error` straight onto the bus without setting
    /// `App::error`, so Dismiss must publish a clear even when the tracked
    /// field is already `None` — otherwise that banner can never be dismissed.
    #[test]
    fn clear_error_publishes_a_clear_for_a_bus_only_error() {
        let mut app = app();
        app.bus.publish(Update::Error(Some(
            "recording sm1: channel is offline".to_owned(),
        )));
        let _ = app.bus.take_pending();
        app.clear_error();
        let pending = app.bus.take_pending();
        assert!(
            pending
                .iter()
                .any(|broadcast| matches!(&broadcast.update, Update::Error(None))),
            "dismiss must publish Error(None): {pending:?}"
        );
        assert!(app.error.is_none());
    }

    /// A `Live` report against a pipeline with no place yet (parked, its
    /// window dropped) keeps the lane's current estimate instead of
    /// zeroing it — zero strands the producer Paused (see `position_of`).
    #[test]
    fn a_live_report_without_a_place_keeps_the_current_estimate() {
        let place = |position_ms: u64| {
            Some(LanePlace {
                position_ms,
                window_start_ms: 0,
                sequence: 0,
            })
        };
        assert_eq!(
            position_of(PlaybackPosition::Live, place(0), Some(131_461), 0),
            131_461
        );
        // A live report anchors one buffer behind the edge, so a heartbeat
        // re-anchor cannot jump the playhead past unsent access units.
        assert_eq!(
            position_of(
                PlaybackPosition::Live,
                place(200_000),
                Some(131_461),
                10_000
            ),
            190_000
        );
        assert_eq!(
            position_of(PlaybackPosition::Live, place(200_000), Some(131_461), 0),
            200_000
        );
        // A lagging window edge never pulls the estimate backward.
        assert_eq!(
            position_of(
                PlaybackPosition::Live,
                place(200_000),
                Some(195_000),
                10_000
            ),
            195_000
        );
        assert_eq!(
            position_of(PlaybackPosition::Live, None, Some(131_461), 0),
            131_461
        );
        assert_eq!(position_of(PlaybackPosition::Live, None, None, 0), 0);
        assert_eq!(
            position_of(
                PlaybackPosition::Absolute { pts_ms: 42 },
                place(0),
                Some(131_461),
                999
            ),
            42
        );
    }

    /// Lanes are per connection, so the snapshot is built from the asking
    /// connection's set and never from a daemon-wide one.
    #[test]
    fn a_snapshot_carries_only_the_asking_connections_lanes() {
        let app = app();
        let mut mine = Lanes::default();
        mine.open(
            StreamKey::new(1, None),
            playback(),
            1_000,
            None,
            Instant::now(),
            0,
        );
        let mut theirs = Lanes::default();
        theirs.open(
            StreamKey::new(2, None),
            playback(),
            1_000,
            None,
            Instant::now(),
            0,
        );

        let mine_view = app.snapshot(&mine, ConnStats::default()).lanes;
        assert_eq!(mine_view.len(), 1);
        assert_eq!(mine_view[0].key.channel, 1);

        let theirs_view = app.snapshot(&theirs, ConnStats::default()).lanes;
        assert_eq!(theirs_view.len(), 1);
        assert_eq!(theirs_view[0].key.channel, 2);

        assert_eq!(
            app.snapshot(&Lanes::default(), ConnStats::default())
                .lanes
                .len(),
            0
        );
    }
}

/// Reads one cached avatar for a client.
///
/// The read is asynchronous, like every other file the daemon touches: the app
/// loop is the reactor's own task, and a picture is a disk read rather than a
/// `memcpy`. The id is checked against [`crate::avatar::path_for`] first, because
/// it arrives from the client and becomes a path.
///
/// Nothing is re-encoded or resized: the daemon has no image encoder, so the
/// bytes are the ones it downloaded and the client scales them where it draws.
async fn get_avatar(id: u128) -> Result<Response, RpcError> {
    let path = crate::avatar::path_for(id).ok_or(RpcError::NotFound)?;
    let metadata = compio::fs::metadata(&path)
        .await
        .map_err(|_| RpcError::NotFound)?;
    let cap = u64::try_from(MAX_AVATAR).unwrap_or(u64::MAX);
    if metadata.len() > cap {
        return Err(RpcError::Failed(format!(
            "avatar is {} bytes, over the {MAX_AVATAR} byte cap",
            metadata.len()
        )));
    }
    compio::fs::read(&path)
        .await
        .map(Response::Avatar)
        .map_err(|error| RpcError::Failed(format!("avatar read failed: {error}")))
}
