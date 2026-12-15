//! Chat: rooms over Twitch IRC (WebSocket), harness-owned like Hermes —
//! `App.chat` is the state, handlers are `impl App` blocks here, and the app
//! loop arms one more read beside the Hermes ones. See `notes/chat.md`.
//!
//! The daemon owns the joins (the UI owns the wall and sends its desired
//! set); message rows are published as `Update::ChatMessage` keyed by
//! `(channel, id)`, so an enrich republish or a deletion replaces in place.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::ChatKind;
use siphon_shared::riffle::ChatMessageView;
use siphon_shared::riffle::ChatRoomStatus;
use siphon_shared::riffle::ChatRoomView;
use siphon_shared::riffle::ChatUserView;
use siphon_shared::riffle::PinnedChatView;
use siphon_shared::riffle::PollView;
use siphon_shared::riffle::PredictionView;
use siphon_shared::riffle::ReplyRef;
use siphon_shared::riffle::RoomModes;
use siphon_shared::riffle::SharedSource;
use siphon_shared::riffle::Update;

use crate::app::App;
use crate::app::JobDone;
use crate::constants::CHAT_IDLE_TIMEOUT;
use crate::constants::CHAT_RING_CAP;
use crate::constants::CHAT_ROOM_LIMIT;
use crate::constants::CHAT_SNAPSHOT_RECENT;
use crate::constants::CHAT_WELCOME_TIMEOUT;
use crate::http::ws::WsStream;
use crate::picture::PictureCache;
use crate::utils::Generation;

pub mod emote;
pub mod irc;

/// The emote image cache: downloaded once under `emotes/img/`, served by
/// content id like avatars.
pub static EMOTE_CACHE: PictureCache = PictureCache::new("emotes/img");

/// The chat endpoint to connect to. `SIPHON_CHAT_URL` points the daemon at
/// servermock (or any stand-in), like `SIPHON_HERMES_URL` for Hermes.
pub fn url() -> String {
    std::env::var("SIPHON_CHAT_URL").unwrap_or_else(|_| crate::constants::CHAT_URL.to_owned())
}

/// The chat subsystem's state, owned by `App` as one field.
pub struct ChatState {
    pub socket: ChatSocket,
    /// Superseded connect jobs are ignored by epoch.
    pub epoch: Generation,
    /// Desired rooms only, by channel id.
    pub rooms: HashMap<u64, Room>,
    /// Each connection's desired set (slot index -> channel ids).
    pub conn_rooms: HashMap<usize, HashSet<u64>>,
    /// Rooms that lost their last watcher: `PART` them on the live socket.
    pub pending_parts: Vec<u64>,
    /// Emote image URL -> content id, once downloaded.
    pub images: HashMap<String, u128>,
    /// Image downloads in flight, by URL.
    pub images_pending: HashSet<String>,
    /// The global third-party sets, loaded once for every room.
    pub globals: emote::GlobalEmotes,
    /// A global set load is in flight.
    pub globals_loading: bool,
    /// The signed-in account's login (the IRC `NICK`), from `config.account`.
    pub account_login: Option<String>,
    /// The signed-in account's user id, for `own` flags.
    pub account_id: u64,
    /// Outbound spacing + queue for `PRIVMSG` sends.
    pub send_gate: SendGate,
}

/// One queued outbound `PRIVMSG` line.
pub struct PendingSend {
    pub channel: u64,
    pub line: String,
}

/// The send gate: Twitch's rate limits (20 messages per 30 s globally,
/// plus per-channel spacing) enforced as plain spacing, with a bounded
/// queue. It never blocks the loop waiting: sends that are not due yet
/// sit in the queue and the maintain pass flushes them when they are.
#[derive(Default)]
pub struct SendGate {
    last_global: Option<Instant>,
    last_channel: HashMap<u64, Instant>,
    pub queue: VecDeque<PendingSend>,
}

impl SendGate {
    /// Whether a send to `channel` may go out now.
    fn due(&self, channel: u64, now: Instant) -> bool {
        let global_ok = self
            .last_global
            .is_none_or(|at| now.duration_since(at) >= crate::constants::CHAT_SEND_GLOBAL_SPACING);
        let channel_ok = self.last_channel.get(&channel).is_none_or(|at| {
            now.duration_since(*at) >= crate::constants::CHAT_SEND_CHANNEL_SPACING
        });
        global_ok && channel_ok
    }

    /// Records a send that just went out.
    fn note_sent(&mut self, channel: u64, now: Instant) {
        self.last_global = Some(now);
        self.last_channel.insert(channel, now);
    }

    /// When the queued head send comes due, for the loop deadline.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        let front = self.queue.front()?;
        let mut due = Instant::now();
        if let Some(at) = self.last_global {
            due = due.max(at + crate::constants::CHAT_SEND_GLOBAL_SPACING);
        }
        if let Some(at) = self.last_channel.get(&front.channel) {
            due = due.max(*at + crate::constants::CHAT_SEND_CHANNEL_SPACING);
        }
        Some(due)
    }
}

impl ChatState {
    pub fn new(account_login: Option<String>, account_id: u64) -> Self {
        Self {
            socket: ChatSocket::Down {
                retry_at: Instant::now(),
                attempt: 0,
            },
            epoch: Generation::default(),
            rooms: HashMap::new(),
            conn_rooms: HashMap::new(),
            pending_parts: Vec::new(),
            images: HashMap::new(),
            images_pending: HashSet::new(),
            globals: emote::GlobalEmotes::default(),
            globals_loading: false,
            account_login,
            account_id,
            send_gate: SendGate::default(),
        }
    }

    /// The union of every connection's desired set.
    fn desired(&self) -> HashSet<u64> {
        self.conn_rooms.values().flatten().copied().collect()
    }
}

/// The chat socket's state, mirroring `hermes::Hermes`.
pub enum ChatSocket {
    Down {
        retry_at: Instant,
        attempt: u32,
    },
    Connecting {
        generation: Generation,
        attempt: u32,
    },
    Open(Box<ChatOpen>),
}

impl ChatSocket {
    pub const fn attempt(&self) -> u32 {
        match self {
            Self::Down { attempt, .. } | Self::Connecting { attempt, .. } => *attempt,
            Self::Open(open) => open.attempt,
        }
    }

    pub fn socket_mut(&mut self) -> Option<&mut WsStream> {
        match self {
            Self::Open(open) => Some(&mut open.socket),
            Self::Down { .. } | Self::Connecting { .. } => None,
        }
    }

    pub const fn welcomed(&self) -> bool {
        matches!(self, Self::Open(open) if open.welcomed)
    }
}

/// One live chat socket.
pub struct ChatOpen {
    pub socket: WsStream,
    /// `001` arrived, so `JOIN`s may go out.
    pub welcomed: bool,
    /// Rooms a `JOIN` has been sent for on this socket.
    pub joined: HashSet<u64>,
    pub last_message: Instant,
    pub attempt: u32,
}

/// One room's daemon-side state. `ChatMsg` keeps the raw text and Twitch
/// ranges verbatim so a late-arriving emote set can re-segment the ring.
pub struct Room {
    pub status: ChatRoomStatus,
    pub ring: VecDeque<String>,
    pub messages: HashMap<String, ChatMsg>,
    pub modes: RoomModes,
    /// Own role in this room, from `USERSTATE` (pin-menu gating).
    pub own_mod: bool,
    pub own_vip: bool,
    pub pinned: Option<PinnedChatView>,
    pub prediction: Option<PredictionView>,
    pub poll: Option<PollView>,
    pub emotes: emote::RoomEmotes,
    pub emote_gen: Generation,
}

impl Room {
    fn new(status: ChatRoomStatus) -> Self {
        Self {
            status,
            ring: VecDeque::new(),
            messages: HashMap::new(),
            modes: RoomModes::default(),
            own_mod: false,
            own_vip: false,
            pinned: None,
            prediction: None,
            poll: None,
            emotes: emote::RoomEmotes::default(),
            emote_gen: Generation::default(),
        }
    }
}

/// The daemon-internal form of one message.
#[derive(Debug, Clone)]
pub struct ChatMsg {
    pub id: String,
    pub sender: ChatUserView,
    pub sent_at_ms: i64,
    pub kind: ChatKind,
    pub text: String,
    /// Twitch emote ranges as `(byte_start, byte_end, emote_id)`.
    pub twitch: Vec<(usize, usize, String)>,
    pub reply: Option<ReplyRef>,
    pub bits: Option<u32>,
    pub first_msg: bool,
    pub deleted: bool,
    pub own: bool,
    pub source: Option<SharedSource>,
}

impl ChatMsg {
    /// The protocol view, segments resolved against the image ids that have
    /// landed so far.
    #[must_use]
    pub fn view(
        &self,
        channel: u64,
        images: &HashMap<String, u128>,
        room: &emote::RoomEmotes,
        global: &emote::GlobalEmotes,
        third_party_on: bool,
    ) -> ChatMessageView {
        ChatMessageView {
            channel,
            id: self.id.clone(),
            sender: self.sender.clone(),
            sent_at_ms: self.sent_at_ms,
            kind: self.kind.clone(),
            text: self.text.clone(),
            segments: emote::build_segments(
                &self.text,
                &self.twitch,
                self.reply
                    .as_ref()
                    .map(|reply| reply.sender_display_name.as_str()),
                images,
                room,
                global,
                third_party_on,
            ),
            reply: self.reply.clone(),
            bits: self.bits,
            first_msg: self.first_msg,
            deleted: self.deleted,
            own: self.own,
            source: self.source.clone(),
        }
    }
}

/// The outcome of one chat socket connect attempt.
pub struct ChatConnectOutcome {
    pub socket: Option<WsStream>,
}

impl App {
    /// Whether chat may connect: a TV access token and an account to `NICK`
    /// as. Signed out, chat does not connect in v1.
    pub(crate) const fn chat_ready(&self) -> bool {
        self.login_state.access.is_some() && self.chat.account_login.is_some()
    }

    /// One channel's login, from the config or the tracked detail.
    fn room_login(&self, channel: u64) -> Option<String> {
        self.config
            .channels
            .iter()
            .find(|candidate| candidate.id == channel)
            .map(|candidate| candidate.login.clone())
            .or_else(|| {
                self.channels_state
                    .by_id
                    .get(&channel)
                    .map(|detail| detail.login.clone())
            })
    }

    /// The channel id a `#login` names, from the same two sources.
    fn channel_id_for_login(&self, login: &str) -> Option<u64> {
        let login = login.trim_start_matches('#');
        self.config
            .channels
            .iter()
            .find(|candidate| candidate.login.eq_ignore_ascii_case(login))
            .map(|candidate| candidate.id)
            .or_else(|| {
                self.channels_state
                    .by_id
                    .values()
                    .find(|detail| detail.login.eq_ignore_ascii_case(login))
                    .map(|detail| detail.id)
            })
    }

    /// The snapshot's chat rooms: every desired room, recent ring last 100.
    pub(crate) fn chat_snapshot_rooms(&self) -> Vec<ChatRoomView> {
        let mut rooms: Vec<ChatRoomView> = Vec::with_capacity(self.chat.rooms.len());
        for (&channel, room) in &self.chat.rooms {
            let recent: Vec<ChatMessageView> = room
                .ring
                .iter()
                .rev()
                .take(CHAT_SNAPSHOT_RECENT)
                .filter_map(|id| room.messages.get(id))
                .map(|msg| {
                    msg.view(
                        channel,
                        &self.chat.images,
                        &room.emotes,
                        &self.chat.globals,
                        self.config.chat_third_party_emotes,
                    )
                })
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            rooms.push(ChatRoomView {
                channel,
                status: room.status.clone(),
                room_state: room.modes,
                pinned: room.pinned.clone(),
                prediction: room.prediction.clone(),
                poll: room.poll.clone(),
                recent,
            });
        }
        rooms.sort_by_key(|view| view.channel);
        rooms
    }

    fn publish_chat_message(&self, channel: u64, id: &str) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        let Some(msg) = room.messages.get(id) else {
            return;
        };
        let view = msg.view(
            channel,
            &self.chat.images,
            &room.emotes,
            &self.chat.globals,
            self.config.chat_third_party_emotes,
        );
        self.bus.publish(Update::ChatMessage(Box::new(view)));
    }

    fn publish_room_state(&self, channel: u64) {
        let Some(room) = self.chat.rooms.get(&channel) else {
            return;
        };
        self.bus.publish(Update::ChatRoomState {
            channel,
            status: room.status.clone(),
            room_state: room.modes,
        });
    }

    /// Sets one connection's desired rooms. Rooms gaining their first
    /// watcher are created (and their join-side tasks started); rooms losing
    /// their last watcher are parted and dropped.
    pub(crate) fn handle_chat_set_rooms(&mut self, conn_id: usize, channels: &[u64]) {
        let before = self.chat.desired();
        let wanted: HashSet<u64> = channels.iter().copied().collect();
        if wanted.is_empty() {
            self.chat.conn_rooms.remove(&conn_id);
        } else {
            self.chat.conn_rooms.insert(conn_id, wanted);
        }
        let after = self.chat.desired();
        // Sorted so the room-limit cut is deterministic.
        let mut gained: Vec<u64> = after.difference(&before).copied().collect();
        gained.sort_unstable();
        let mut index = 0usize;
        for channel in &gained {
            index += 1;
            if self.room_login(*channel).is_none() {
                tracing::info!(target: "chat", "room {channel} has no known login, not joining");
                continue;
            }
            let over_limit = after.len() > CHAT_ROOM_LIMIT && index > CHAT_ROOM_LIMIT;
            let status = if over_limit {
                tracing::info!(target: "chat", "room {channel} is past the {CHAT_ROOM_LIMIT}-room limit");
                ChatRoomStatus::Failed("chat room limit".to_owned())
            } else if self.chat_ready() {
                ChatRoomStatus::Joining
            } else {
                ChatRoomStatus::SignedOut
            };
            self.chat.rooms.insert(*channel, Room::new(status));
            self.publish_room_state(*channel);
            if self.config.chat_third_party_emotes && !over_limit {
                self.start_room_emote_loads(*channel);
            }
        }
        let mut lost: Vec<u64> = before.difference(&after).copied().collect();
        lost.sort_unstable();
        for channel in lost {
            self.chat_drop_room(channel);
        }
    }

    /// Drops one connection's desired set (its slot is going away).
    pub(crate) fn chat_conn_closed(&mut self, conn_id: usize) {
        let Some(wanted) = self.chat.conn_rooms.remove(&conn_id) else {
            return;
        };
        let still = self.chat.desired();
        for channel in wanted {
            if !still.contains(&channel) {
                self.chat_drop_room(channel);
            }
        }
    }

    /// Parts a room locally: queue the `PART`, drop its state.
    fn chat_drop_room(&mut self, channel: u64) {
        if self.chat.rooms.remove(&channel).is_some() {
            self.chat.pending_parts.push(channel);
        }
    }

    /// Called on every loop pass: connect when due, join/part to match the
    /// desired set, and enforce the welcome/idle deadlines.
    pub(crate) async fn chat_maintain(&mut self) {
        if !self.chat_ready() || self.chat.desired().is_empty() {
            return;
        }
        match &self.chat.socket {
            ChatSocket::Down { retry_at, attempt } if Instant::now() >= *retry_at => {
                let attempt = *attempt;
                self.start_chat_connect(attempt);
            }
            ChatSocket::Open(open)
                if !open.welcomed && open.last_message.elapsed() > CHAT_WELCOME_TIMEOUT =>
            {
                self.chat_disconnect("chat-no-welcome").await;
            }
            ChatSocket::Open(open)
                if open.welcomed && open.last_message.elapsed() > CHAT_IDLE_TIMEOUT =>
            {
                self.chat_disconnect("chat-idle").await;
            }
            ChatSocket::Open(_) => self.chat_sync_joins().await,
            _ => {}
        }
        self.chat_flush_sends().await;
    }

    /// Sends the `PART`s and `JOIN`s that bring the live socket to the
    /// desired set.
    async fn chat_sync_joins(&mut self) {
        if !self.chat.socket.welcomed() {
            return;
        }
        let desired = self.chat.desired();
        let mut lines: Vec<String> = Vec::new();
        let mut parted: Vec<u64> = Vec::new();
        let mut joined: Vec<u64> = Vec::new();
        if let ChatSocket::Open(open) = &self.chat.socket {
            for channel in &self.chat.pending_parts {
                if open.joined.contains(channel)
                    && let Some(login) = self.room_login(*channel)
                {
                    lines.push(format!("PART #{login}"));
                    parted.push(*channel);
                }
            }
            let mut wanted: Vec<u64> = desired.iter().copied().collect();
            wanted.sort_unstable();
            for channel in wanted.into_iter().take(CHAT_ROOM_LIMIT) {
                if !open.joined.contains(&channel)
                    && let Some(login) = self.room_login(channel)
                {
                    lines.push(format!("JOIN #{login}"));
                    joined.push(channel);
                }
            }
        }
        if lines.is_empty() {
            self.chat
                .pending_parts
                .retain(|channel| !parted.contains(channel));
            return;
        }
        for line in &lines {
            if let Some(socket) = self.chat.socket.socket_mut()
                && let Err(error) = socket.send_text(line).await
            {
                tracing::info!(target: "chat", "join/part send failed: {error}");
                self.chat_disconnect("chat-join-send-failed").await;
                return;
            }
        }
        self.chat
            .pending_parts
            .retain(|channel| !parted.contains(channel));
        if let ChatSocket::Open(open) = &mut self.chat.socket {
            for channel in &parted {
                open.joined.remove(channel);
            }
            for channel in joined {
                open.joined.insert(channel);
            }
        }
    }

    /// Starts one IRC connect: handshake, then `PASS`/`NICK`/`CAP REQ` on
    /// the live socket (inside the job, so a slow greeting never stalls the
    /// loop's read arm).
    fn start_chat_connect(&mut self, attempt: u32) {
        let generation = self.chat.epoch.bump();
        self.chat.socket = ChatSocket::Connecting {
            generation,
            attempt,
        };
        let Some(token) = self.login_state.access.clone() else {
            return;
        };
        let Some(nick) = self.chat.account_login.clone() else {
            return;
        };
        let endpoint = url();
        self.spawn_job(async move {
            tracing::info!(target: "chat", "connecting to {endpoint}");
            let mut socket = match WsStream::connect(&endpoint).await {
                Ok(socket) => socket,
                Err(error) => {
                    tracing::info!(target: "chat", "connect failed: {error}");
                    return JobDone::ChatConnectFinished(
                        generation,
                        Box::new(ChatConnectOutcome { socket: None }),
                    );
                }
            };
            for line in [
                format!("PASS oauth:{token}"),
                format!("NICK {nick}"),
                "CAP REQ :twitch.tv/commands twitch.tv/tags".to_owned(),
            ] {
                if let Err(error) = socket.send_text(&line).await {
                    tracing::info!(target: "chat", "greeting send failed: {error}");
                    return JobDone::ChatConnectFinished(
                        generation,
                        Box::new(ChatConnectOutcome { socket: None }),
                    );
                }
            }
            JobDone::ChatConnectFinished(
                generation,
                Box::new(ChatConnectOutcome {
                    socket: Some(socket),
                }),
            )
        });
        let _ = attempt;
    }

    /// Applies a finished connect attempt.
    pub(crate) fn complete_chat_connect(
        &mut self,
        generation: Generation,
        outcome: ChatConnectOutcome,
    ) {
        let current = matches!(
            &self.chat.socket,
            ChatSocket::Connecting { generation: live, .. } if *live == generation
        );
        if !current {
            return;
        }
        let ChatConnectOutcome { socket } = outcome;
        match socket {
            Some(socket) => {
                let now = Instant::now();
                let attempt = self.chat.socket.attempt();
                self.chat.socket = ChatSocket::Open(Box::new(ChatOpen {
                    socket,
                    welcomed: false,
                    joined: HashSet::new(),
                    last_message: now,
                    attempt,
                }));
                tracing::info!(target: "chat", "connected, waiting for 001");
            }
            None => self.chat_schedule_reconnect(),
        }
    }

    fn chat_schedule_reconnect(&mut self) {
        let attempt = self.chat.socket.attempt().saturating_add(1);
        let delay = Duration::from_millis(500)
            .saturating_mul(1u32 << (attempt.min(10) - 1))
            .min(Duration::from_secs(15));
        self.chat.socket = ChatSocket::Down {
            retry_at: Instant::now() + delay,
            attempt,
        };
    }

    /// Drops the chat socket and backs off; joined rooms fall back to
    /// `Joining` (they rejoin on the next welcome).
    pub(crate) async fn chat_disconnect(&mut self, cause: &'static str) {
        tracing::info!(target: "chat", cause, "chat disconnect");
        if let ChatSocket::Open(open) = &mut self.chat.socket {
            let _ = open.socket.close(1000, "").await;
        }
        self.chat_schedule_reconnect();
        let joined: Vec<u64> = self
            .chat
            .rooms
            .iter()
            .filter(|(_, room)| room.status == ChatRoomStatus::Joined)
            .map(|(&channel, _)| channel)
            .collect();
        for channel in joined {
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                room.status = ChatRoomStatus::Joining;
            }
            self.publish_room_state(channel);
        }
    }

    /// A sign-in landed: adopt the login, and reconnect the socket so the
    /// new token is the one `PASS` carries.
    pub(crate) fn chat_on_login(&mut self) {
        self.chat.account_login = self
            .config
            .account
            .as_ref()
            .map(|account| account.login.clone());
        self.chat.account_id = self
            .config
            .account
            .as_ref()
            .map_or(0, |account| account.user_id);
        self.chat.epoch.bump();
        if matches!(
            self.chat.socket,
            ChatSocket::Open(_) | ChatSocket::Connecting { .. }
        ) {
            self.chat.socket = ChatSocket::Down {
                retry_at: Instant::now(),
                attempt: 0,
            };
        }
        let rooms: Vec<u64> = self.chat.rooms.keys().copied().collect();
        for channel in rooms {
            if let Some(room) = self.chat.rooms.get_mut(&channel)
                && room.status == ChatRoomStatus::SignedOut
            {
                room.status = ChatRoomStatus::Joining;
            }
            self.publish_room_state(channel);
        }
    }

    /// Sign-out teardown: the socket closes, rooms clear to `SignedOut`.
    pub(crate) async fn chat_on_logout(&mut self) {
        self.chat.epoch.bump();
        if let ChatSocket::Open(open) = &mut self.chat.socket {
            let _ = open.socket.close(1000, "").await;
        }
        self.chat.socket = ChatSocket::Down {
            retry_at: Instant::now() + Duration::from_secs(3600),
            attempt: 0,
        };
        self.chat.account_login = None;
        self.chat.account_id = 0;
        self.chat.pending_parts.clear();
        let rooms: Vec<u64> = self.chat.rooms.keys().copied().collect();
        for channel in rooms {
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                room.status = ChatRoomStatus::SignedOut;
                room.ring.clear();
                room.messages.clear();
                room.pinned = None;
                room.prediction = None;
                room.poll = None;
                room.own_mod = false;
                room.own_vip = false;
            }
            self.publish_room_state(channel);
        }
    }

    /// Kicks one emote image download (deduped against the landed map and
    /// the in-flight set).
    fn kick_emote_image(&mut self, image_url: &str) {
        if self.chat.images.contains_key(image_url)
            || !self.chat.images_pending.insert(image_url.to_owned())
        {
            return;
        }
        let client = Rc::clone(&self.client);
        let image_url = image_url.to_owned();
        self.spawn_job(async move {
            let cached = EMOTE_CACHE
                .ensure(&client, &image_url, siphon_shared::riffle::MAX_EMOTE_IMAGE)
                .await;
            JobDone::EmoteImageCached(image_url, cached)
        });
    }

    /// An emote image landed: record it and republish every ring message
    /// that references it, so the text fallback becomes the image segment.
    pub(crate) fn on_emote_image_cached(&mut self, image_url: &str, cached: Option<u128>) {
        self.chat.images_pending.remove(image_url);
        let Some(id) = cached else {
            return;
        };
        self.chat.images.insert(image_url.to_owned(), id);
        let globals = &self.chat.globals;
        let third_party_on = self.config.chat_third_party_emotes;
        let channels: Vec<u64> = self.chat.rooms.keys().copied().collect();
        for channel in channels {
            let ids: Vec<String> = self.chat.rooms.get(&channel).map_or_else(Vec::new, |room| {
                room.ring
                    .iter()
                    .filter(|message_id| {
                        room.messages.get(*message_id).is_some_and(|msg| {
                            msg.twitch.iter().any(|(_, _, emote_id)| {
                                emote::twitch_image_url(emote_id) == image_url
                            }) || (third_party_on
                                && msg.text.split_whitespace().any(|token| {
                                    emote::resolve_third_party(token, &room.emotes, globals)
                                        .is_some_and(|def| def.url == image_url)
                                }))
                        })
                    })
                    .cloned()
                    .collect()
            });
            for message_id in ids {
                self.publish_chat_message(channel, &message_id);
            }
        }
    }

    /// Starts the global set load if one is not already running or landed.
    #[allow(
        clippy::large_futures,
        reason = "a cold set-loading job; the future is awaited once in a detached job"
    )]
    fn ensure_global_emotes(&mut self) {
        if self.chat.globals_loading
            || (self.chat.globals.seven_tv_loaded
                && self.chat.globals.bttv_loaded
                && self.chat.globals.ffz_loaded)
        {
            return;
        }
        self.chat.globals_loading = true;
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let sets = emote::load_global_sets(&client).await;
            JobDone::ChatGlobalEmotesLoaded(Box::new(sets))
        });
    }

    /// Starts one room's set loads, generation-tagged so a parted room's
    /// late completion is dropped.
    #[allow(
        clippy::large_futures,
        reason = "a cold set-loading job; the future is awaited once in a detached job"
    )]
    fn start_room_emote_loads(&mut self, channel: u64) {
        self.ensure_global_emotes();
        let generation = self
            .chat
            .rooms
            .get(&channel)
            .map_or_else(Generation::default, |room| room.emote_gen);
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let sets = emote::load_room_sets(&client, channel).await;
            JobDone::ChatEmotesLoaded(channel, generation, Box::new(sets))
        });
    }

    /// Kicks image downloads for every emote a room's ring messages use
    /// (third-party ones; Twitch ones were kicked at ingest), then
    /// republishes the ring so landed sets become image segments.
    fn republish_room_ring(&mut self, channel: u64) {
        let urls: Vec<String> = {
            let Some(room) = self.chat.rooms.get(&channel) else {
                return;
            };
            if self.config.chat_third_party_emotes {
                let mut urls = Vec::new();
                for id in &room.ring {
                    if let Some(msg) = room.messages.get(id) {
                        for token in msg.text.split_whitespace() {
                            if let Some(def) =
                                emote::resolve_third_party(token, &room.emotes, &self.chat.globals)
                            {
                                urls.push(def.url.clone());
                            }
                        }
                    }
                }
                urls
            } else {
                Vec::new()
            }
        };
        for url in urls {
            self.kick_emote_image(&url);
        }
        let ids: Vec<String> = self
            .chat
            .rooms
            .get(&channel)
            .map_or_else(Vec::new, |room| room.ring.iter().cloned().collect());
        for id in ids {
            self.publish_chat_message(channel, &id);
        }
    }

    /// One room's set load landed: adopt what arrived and enrich the ring.
    pub(crate) fn on_chat_emotes_loaded(
        &mut self,
        channel: u64,
        generation: Generation,
        sets: emote::LoadedSets,
    ) {
        let emote::LoadedSets {
            seven_tv,
            bttv,
            ffz,
        } = sets;
        {
            let Some(room) = self.chat.rooms.get_mut(&channel) else {
                return;
            };
            if room.emote_gen != generation {
                return;
            }
            if let Some(map) = seven_tv {
                room.emotes.seven_tv_channel = map;
                room.emotes.seven_tv_loaded = true;
            }
            if let Some(map) = bttv {
                room.emotes.bttv_channel = map;
                room.emotes.bttv_loaded = true;
            }
            if let Some(map) = ffz {
                room.emotes.ffz_channel = map;
                room.emotes.ffz_loaded = true;
            }
        }
        self.republish_room_ring(channel);
    }

    /// The global set load landed: adopt what arrived and enrich every ring.
    pub(crate) fn on_chat_global_emotes_loaded(&mut self, sets: emote::LoadedSets) {
        self.chat.globals_loading = false;
        let emote::LoadedSets {
            seven_tv,
            bttv,
            ffz,
        } = sets;
        if let Some(map) = seven_tv {
            self.chat.globals.seven_tv = map;
            self.chat.globals.seven_tv_loaded = true;
        }
        if let Some(map) = bttv {
            self.chat.globals.bttv = map;
            self.chat.globals.bttv_loaded = true;
        }
        if let Some(map) = ffz {
            self.chat.globals.ffz = map;
            self.chat.globals.ffz_loaded = true;
        }
        let channels: Vec<u64> = self.chat.rooms.keys().copied().collect();
        for channel in channels {
            self.republish_room_ring(channel);
        }
    }

    /// The third-party toggle moved (config already updated by the caller):
    /// turning on starts the loads; either way the rings re-segment.
    pub(crate) fn chat_third_party_toggled(&mut self, on: bool) {
        if on {
            self.ensure_global_emotes();
            let channels: Vec<u64> = self.chat.rooms.keys().copied().collect();
            for channel in channels {
                self.start_room_emote_loads(channel);
            }
        }
        let channels: Vec<u64> = self.chat.rooms.keys().copied().collect();
        for channel in channels {
            self.republish_room_ring(channel);
        }
    }

    /// Inserts one message into a room ring (evicting past the cap).
    fn insert_chat_msg(&mut self, channel: u64, msg: ChatMsg) {
        let id = msg.id.clone();
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            if !room.messages.contains_key(&id) {
                room.ring.push_back(id.clone());
                while room.ring.len() > CHAT_RING_CAP {
                    if let Some(evicted) = room.ring.pop_front() {
                        room.messages.remove(&evicted);
                    }
                }
            }
            room.messages.insert(id, msg);
        }
    }

    /// Whether the current token was granted `chat:edit` (sending needs it;
    /// a token minted before it existed must be told to log in again).
    pub(crate) fn chat_can_send(&self) -> bool {
        self.login_state
            .scopes
            .iter()
            .any(|scope| scope == "chat:edit")
    }

    /// Sends one chat message (or queues it behind the gate). Synchronous
    /// validation failures are `BadRequest`; rate-limit queueing is
    /// internal. The own message is published under a synthetic
    /// `local:<nonce>` id — Twitch never echoes our own `PRIVMSG`, so
    /// there is no server id to reply to.
    pub(crate) async fn handle_chat_send(
        &mut self,
        channel: u64,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<siphon_shared::riffle::Response, siphon_shared::riffle::RpcError> {
        use siphon_shared::riffle::Response;
        use siphon_shared::riffle::RpcError;

        if !self.chat_ready() {
            return Err(RpcError::BadRequest(
                "chat needs a sign-in first".to_owned(),
            ));
        }
        if !self.chat_can_send() {
            return Err(RpcError::BadRequest(
                "chat sending needs a fresh sign-in (the chat:edit scope)".to_owned(),
            ));
        }
        let text = text.trim();
        if text.is_empty() {
            return Err(RpcError::BadRequest("empty message".to_owned()));
        }
        if text.chars().count() > 500 {
            return Err(RpcError::BadRequest(
                "message is over 500 characters".to_owned(),
            ));
        }
        if text.contains('\r') || text.contains('\n') {
            return Err(RpcError::BadRequest(
                "message contains a line break".to_owned(),
            ));
        }
        let Some(room) = self.chat.rooms.get(&channel) else {
            return Err(RpcError::BadRequest("not in that chat room".to_owned()));
        };
        if room.status != ChatRoomStatus::Joined {
            return Err(RpcError::BadRequest(
                "chat room is not joined yet".to_owned(),
            ));
        }
        // The reply target is the direct parent's room-local id — never a
        // thread root, never a synthetic `local:` id, never a
        // shared-chat `source-id`.
        let reply = match reply_to {
            Some(parent_id) => {
                if parent_id.starts_with("local:") {
                    return Err(RpcError::BadRequest(
                        "cannot reply to a message sent from here".to_owned(),
                    ));
                }
                let Some(parent) = room.messages.get(parent_id) else {
                    return Err(RpcError::BadRequest(
                        "that message is no longer in the room".to_owned(),
                    ));
                };
                if parent.deleted {
                    return Err(RpcError::BadRequest("that message was deleted".to_owned()));
                }
                let thread_root_id = parent
                    .reply
                    .as_ref()
                    .and_then(|parent_reply| parent_reply.thread_root_id.clone())
                    .or_else(|| Some(parent.id.clone()));
                Some(ReplyRef {
                    parent_id: parent_id.to_owned(),
                    thread_root_id,
                    sender_login: parent.sender.login.clone(),
                    sender_display_name: parent.sender.display_name.clone(),
                    body: parent.text.clone(),
                })
            }
            None => None,
        };
        let Some(login) = self.room_login(channel) else {
            return Err(RpcError::BadRequest("not in that chat room".to_owned()));
        };
        let (body, kind, msg_text) = match text.strip_prefix("/me ") {
            Some(rest) if !rest.trim().is_empty() => (
                format!("\u{1}ACTION {rest}\u{1}"),
                ChatKind::Action,
                rest.to_owned(),
            ),
            _ => (text.to_owned(), ChatKind::Normal, text.to_owned()),
        };
        let nonce = self.rng.nano_id().to_string();
        let line = build_send_line(&nonce, &login, &body, reply_to);
        let own = ChatMsg {
            id: format!("local:{nonce}"),
            sender: ChatUserView {
                id: self.chat.account_id,
                login: self.chat.account_login.clone().unwrap_or_default(),
                display_name: self.chat.account_login.clone().unwrap_or_default(),
                color: None,
                badges: Vec::new(),
            },
            sent_at_ms: crate::time::now_ms(),
            kind,
            text: msg_text.clone(),
            twitch: Vec::new(),
            reply: reply.clone(),
            bits: None,
            first_msg: false,
            deleted: false,
            own: true,
            source: None,
        };
        // Kick third-party image downloads for the codes in this message so
        // the local echo can segment like any other.
        if self.config.chat_third_party_emotes {
            let urls: Vec<String> = self.chat.rooms.get(&channel).map_or_else(Vec::new, |room| {
                msg_text
                    .split_whitespace()
                    .filter_map(|token| {
                        emote::resolve_third_party(token, &room.emotes, &self.chat.globals)
                            .map(|def| def.url.clone())
                    })
                    .collect()
            });
            for url in urls {
                self.kick_emote_image(&url);
            }
        }
        let now = Instant::now();
        if self.chat.socket.welcomed() && self.chat.send_gate.due(channel, now) {
            if let Some(socket) = self.chat.socket.socket_mut()
                && let Err(error) = socket.send_text(&line).await
            {
                tracing::info!(target: "chat", "send failed: {error}");
                self.chat_disconnect("chat-send-failed").await;
                return Err(RpcError::Failed("chat socket send failed".to_owned()));
            }
            self.chat.send_gate.note_sent(channel, now);
        } else {
            if self.chat.send_gate.queue.len() >= crate::constants::CHAT_SEND_QUEUE_CAP {
                return Err(RpcError::BadRequest(
                    "too many messages queued; wait a moment".to_owned(),
                ));
            }
            self.chat
                .send_gate
                .queue
                .push_back(PendingSend { channel, line });
        }
        let own_id = own.id.clone();
        self.insert_chat_msg(channel, own);
        self.publish_chat_message(channel, &own_id);
        Ok(Response::Ack)
    }

    /// Flushes gated sends that have come due.
    async fn chat_flush_sends(&mut self) {
        loop {
            let Some(front) = self.chat.send_gate.queue.front() else {
                return;
            };
            let (channel, line) = (front.channel, front.line.clone());
            if !self.chat.send_gate.due(channel, Instant::now()) || !self.chat.socket.welcomed() {
                return;
            }
            if let Some(socket) = self.chat.socket.socket_mut()
                && let Err(error) = socket.send_text(&line).await
            {
                tracing::info!(target: "chat", "queued send failed: {error}");
                self.chat.send_gate.queue.pop_front();
                self.chat_disconnect("chat-send-failed").await;
                return;
            }
            self.chat.send_gate.queue.pop_front();
            self.chat.send_gate.note_sent(channel, Instant::now());
        }
    }

    /// Handles one text frame: many CRLF lines, in order.
    pub(crate) async fn handle_chat_text(&mut self, text: &str) {
        if let ChatSocket::Open(open) = &mut self.chat.socket {
            open.last_message = Instant::now();
        }
        for line in irc::split_frames(text) {
            let Some(parsed) = irc::parse_line(line) else {
                continue;
            };
            self.handle_irc_line(&parsed).await;
        }
    }

    async fn handle_irc_line(&mut self, line: &irc::IrcLine) {
        match line.command.as_str() {
            "PING" => {
                let arg = line.trailing.as_deref().unwrap_or("tmi.twitch.tv");
                let pong = format!("PONG :{arg}");
                if let Some(socket) = self.chat.socket.socket_mut()
                    && let Err(error) = socket.send_text(&pong).await
                {
                    tracing::info!(target: "chat", "pong send failed: {error}");
                    self.chat_disconnect("chat-pong-failed").await;
                }
            }
            "001" => {
                if let ChatSocket::Open(open) = &mut self.chat.socket {
                    open.welcomed = true;
                    open.joined.clear();
                }
                tracing::info!(target: "chat", "welcomed; joining rooms");
            }
            "PRIVMSG" => self.on_privmsg(line, false),
            "USERNOTICE" => self.on_privmsg(line, true),
            "CLEARMSG" => self.on_clearmsg(line),
            "CLEARCHAT" => self.on_clearchat(line),
            "ROOMSTATE" => self.on_roomstate(line),
            "USERSTATE" => self.on_userstate(line),
            "NOTICE" => self.on_notice(line),
            "RECONNECT" => {
                tracing::info!(target: "chat", "server asked for a reconnect");
                self.chat_disconnect("chat-reconnect").await;
            }
            "JOIN" => {
                if let Some(channel) = self.irc_channel(line) {
                    self.mark_joined(channel);
                }
            }
            "366" => {
                // `366 <nick> <#channel> :End of /NAMES list`.
                if let Some(raw) = line.params.get(1)
                    && let Some(channel) = self.channel_id_for_login(raw)
                {
                    self.mark_joined(channel);
                }
            }
            _ => {}
        }
    }

    /// The `#channel` a line names, resolved to a room id.
    fn irc_channel(&self, line: &irc::IrcLine) -> Option<u64> {
        line.params
            .first()
            .and_then(|raw| self.channel_id_for_login(raw))
    }

    fn mark_joined(&mut self, channel: u64) {
        let changed = self
            .chat
            .rooms
            .get(&channel)
            .is_some_and(|room| room.status != ChatRoomStatus::Joined);
        if changed {
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                room.status = ChatRoomStatus::Joined;
            }
            self.publish_room_state(channel);
        }
    }

    /// Builds the sender view from a line's tags and prefix.
    fn irc_sender(line: &irc::IrcLine) -> ChatUserView {
        let login = line.nick().unwrap_or_default().to_owned();
        let display_name = line
            .tag("display-name")
            .filter(|name| !name.is_empty())
            .unwrap_or(&login)
            .to_owned();
        ChatUserView {
            id: line
                .tag("user-id")
                .and_then(|raw| raw.parse().ok())
                .unwrap_or(0),
            login,
            display_name,
            color: line.tag("color").and_then(irc::parse_color),
            badges: line.tag("badges").map_or_else(Vec::new, irc::parse_badges),
        }
    }

    fn on_privmsg(&mut self, line: &irc::IrcLine, notice: bool) {
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        if !self.chat.rooms.contains_key(&channel) {
            return;
        }
        let id = line.tag("id").unwrap_or_default().to_owned();
        if id.is_empty() {
            return;
        }
        let raw_text = line.trailing.clone().unwrap_or_default();
        let (text, kind, shift) = if notice {
            let msg_id = line.tag("msg-id").unwrap_or_default().to_owned();
            let kind = if msg_id == "announcement" {
                ChatKind::Announcement
            } else {
                ChatKind::Notice(msg_id)
            };
            let text = if raw_text.is_empty() {
                line.tag("system-msg").unwrap_or_default().to_owned()
            } else {
                raw_text.clone()
            };
            (text, kind, 0usize)
        } else if raw_text.starts_with("\u{1}ACTION ") && raw_text.ends_with('\u{1}') {
            let inner = raw_text[8..raw_text.len() - 1].to_owned();
            (inner, ChatKind::Action, 8usize)
        } else {
            (raw_text.clone(), ChatKind::Normal, 0usize)
        };
        // Emote ranges index the received text (the `ACTION` wrapper
        // included); shift them into the stripped body.
        let mut twitch: Vec<(usize, usize, String)> = Vec::new();
        if let Some(tag) = line.tag("emotes") {
            for emote_range in irc::parse_emotes(tag) {
                if let Some((start, end)) =
                    irc::utf16_range(&raw_text, emote_range.start, emote_range.end)
                    && start >= shift
                {
                    twitch.push((start - shift, end - shift, emote_range.id));
                }
            }
            twitch.sort_by_key(|(start, _, _)| *start);
        }
        let sender = Self::irc_sender(line);
        let own = sender.id != 0 && sender.id == self.chat.account_id;
        let reply = line.tag("reply-parent-msg-id").map(|parent_id| {
            let (sender_login, sender_display_name, body) = self
                .chat
                .rooms
                .get(&channel)
                .and_then(|room| room.messages.get(parent_id))
                .map_or_else(
                    || {
                        (
                            line.tag("reply-parent-user-login")
                                .unwrap_or_default()
                                .to_owned(),
                            line.tag("reply-parent-display-name")
                                .unwrap_or_default()
                                .to_owned(),
                            line.tag("reply-parent-msg-body")
                                .unwrap_or_default()
                                .to_owned(),
                        )
                    },
                    |parent| {
                        (
                            parent.sender.login.clone(),
                            parent.sender.display_name.clone(),
                            parent.text.clone(),
                        )
                    },
                );
            ReplyRef {
                parent_id: parent_id.to_owned(),
                thread_root_id: line.tag("reply-thread-parent-msg-id").map(str::to_owned),
                sender_login,
                sender_display_name,
                body,
            }
        });
        let source = line
            .tag("source-room")
            .map(|login| SharedSource {
                channel_login: login.to_owned(),
            })
            .or_else(|| {
                line.tag("source-room-id")
                    .and_then(|raw| raw.parse::<u64>().ok())
                    .and_then(|source_id| self.room_login(source_id))
                    .map(|channel_login| SharedSource { channel_login })
            });
        let msg = ChatMsg {
            id: id.clone(),
            sender,
            sent_at_ms: line
                .tag("tmi-sent-ts")
                .and_then(|raw| raw.parse().ok())
                .unwrap_or_else(crate::time::now_ms),
            kind,
            text,
            twitch: twitch.clone(),
            reply,
            bits: line.tag("bits").and_then(|raw| raw.parse().ok()),
            first_msg: line.tag("first-msg") == Some("1"),
            deleted: false,
            own,
            source,
        };
        for (_, _, emote_id) in &twitch {
            let image_url = emote::twitch_image_url(emote_id);
            self.kick_emote_image(&image_url);
        }
        if self.config.chat_third_party_emotes {
            let third_party_urls: Vec<String> =
                self.chat.rooms.get(&channel).map_or_else(Vec::new, |room| {
                    msg.text
                        .split_whitespace()
                        .filter_map(|token| {
                            emote::resolve_third_party(token, &room.emotes, &self.chat.globals)
                                .map(|def| def.url.clone())
                        })
                        .collect()
                });
            for image_url in third_party_urls {
                self.kick_emote_image(&image_url);
            }
        }
        self.insert_chat_msg(channel, msg);
        self.publish_chat_message(channel, &id);
    }

    fn on_clearmsg(&mut self, line: &irc::IrcLine) {
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        let Some(target) = line.tag("target-msg-id") else {
            return;
        };
        let target = target.to_owned();
        if let Some(room) = self.chat.rooms.get_mut(&channel)
            && let Some(msg) = room.messages.get_mut(&target)
        {
            msg.deleted = true;
        }
        self.publish_chat_message(channel, &target);
    }

    fn on_clearchat(&mut self, line: &irc::IrcLine) {
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        let ids: Vec<String> = match self.chat.rooms.get_mut(&channel) {
            Some(room) => {
                match line
                    .tag("target-user-id")
                    .and_then(|raw| raw.parse::<u64>().ok())
                {
                    Some(user_id) => {
                        for msg in room.messages.values_mut() {
                            if user_id != 0 && msg.sender.id == user_id {
                                msg.deleted = true;
                            }
                        }
                    }
                    None => {
                        for msg in room.messages.values_mut() {
                            msg.deleted = true;
                        }
                    }
                }
                room.ring.iter().cloned().collect()
            }
            None => return,
        };
        for id in ids {
            self.publish_chat_message(channel, &id);
        }
    }

    fn on_roomstate(&mut self, line: &irc::IrcLine) {
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        {
            let Some(room) = self.chat.rooms.get_mut(&channel) else {
                return;
            };
            if let Some(raw) = line.tag("slow") {
                room.modes.slow_seconds = raw.parse::<u32>().ok().filter(|secs| *secs > 0);
            }
            if let Some(raw) = line.tag("followers-only") {
                room.modes.followers_only = raw.parse::<u32>().ok().filter(|secs| *secs > 0);
            }
            if line.tag("emote-only").is_some() {
                room.modes.emote_only = line.tag("emote-only") == Some("1");
            }
            if line.tag("subs-only").is_some() {
                room.modes.subs_only = line.tag("subs-only") == Some("1");
            }
            if line.tag("r9k").is_some() || line.tag("r9k-v2").is_some() {
                room.modes.r9k = line.tag("r9k") == Some("1") || line.tag("r9k-v2") == Some("1");
            }
        }
        self.publish_room_state(channel);
        self.mark_joined(channel);
    }

    fn on_userstate(&mut self, line: &irc::IrcLine) {
        let Some(channel) = self.irc_channel(line) else {
            return;
        };
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            room.own_mod = line.tag("mod") == Some("1");
            room.own_vip = line.tag("vip") == Some("1");
        }
        self.mark_joined(channel);
    }

    fn on_notice(&self, line: &irc::IrcLine) {
        let msg_id = line.tag("msg-id").unwrap_or_default();
        let text = line
            .trailing
            .clone()
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| notice_text(msg_id));
        tracing::info!(target: "chat", "notice {msg_id}: {text}");
        if let Some(channel) = self.irc_channel(line) {
            self.bus.publish(Update::ChatNotice {
                channel,
                message: text,
            });
        }
    }
}

/// Builds one outbound `PRIVMSG` line. A reply names the direct parent's
/// room-local id in `reply-parent-msg-id` and nothing else — the body goes
/// as typed (no `@Name` prefix; the tag alone makes it a reply, and a
/// prepended mention would double-notify).
fn build_send_line(nonce: &str, login: &str, body: &str, reply_to: Option<&str>) -> String {
    reply_to.map_or_else(
        || format!("@client-nonce={nonce} PRIVMSG #{login} :{body}"),
        |parent_id| {
            format!(
                "@client-nonce={nonce} reply-parent-msg-id={parent_id} PRIVMSG #{login} :{body}"
            )
        },
    )
}

/// A friendly line for a send-refusal `NOTICE` whose trailing text Twitch
/// did not supply: keyed by `msg-id` only, never by message string.
fn notice_text(msg_id: &str) -> String {
    match msg_id {
        "msg_ratelimit" => "Rate limited — wait a moment and retry.".to_owned(),
        "msg_duplicate" => "That message was just sent.".to_owned(),
        "msg_slowmode" => "Slow mode is on — wait before sending again.".to_owned(),
        "msg_banned" => "You are banned from this room.".to_owned(),
        "msg_emoteonly" => "This room is emote-only right now.".to_owned(),
        "msg_followersonly" => "Followers-only chat is on here.".to_owned(),
        "msg_subsonly" => "Subscribers-only chat is on here.".to_owned(),
        "msg_requires_verified_phone_number" => {
            "Your account needs a verified phone number to chat here.".to_owned()
        }
        "msg_verified_email" => "Your account needs a verified email to chat here.".to_owned(),
        "msg_room_not_found" => "That room does not exist.".to_owned(),
        "" => "Chat notice.".to_owned(),
        other => format!("Chat notice ({other})."),
    }
}

/// Serves one emote image by content id, from the emote cache.
pub async fn get_emote_image(
    id: u128,
) -> Result<siphon_shared::riffle::Response, siphon_shared::riffle::RpcError> {
    use siphon_shared::riffle::Response;
    use siphon_shared::riffle::RpcError;

    let path = EMOTE_CACHE.path_for(id).ok_or(RpcError::NotFound)?;
    let metadata = compio::fs::metadata(&path)
        .await
        .map_err(|_| RpcError::NotFound)?;
    let cap = u64::try_from(siphon_shared::riffle::MAX_EMOTE_IMAGE).unwrap_or(u64::MAX);
    if metadata.len() > cap {
        return Err(RpcError::Failed(format!(
            "emote image is {} bytes, over the {} byte cap",
            metadata.len(),
            siphon_shared::riffle::MAX_EMOTE_IMAGE
        )));
    }
    compio::fs::read(&path)
        .await
        .map(Response::EmoteImage)
        .map_err(|error| RpcError::Failed(format!("emote image read failed: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_lines_are_keyed_by_msg_id() {
        assert!(notice_text("msg_slowmode").contains("Slow mode"));
        assert!(notice_text("msg_banned").contains("banned"));
        assert_eq!(notice_text("something_new"), "Chat notice (something_new).");
    }

    #[test]
    fn the_send_gate_spaces_globally_and_per_channel() {
        let mut gate = SendGate::default();
        let now = Instant::now();
        assert!(gate.due(1, now));
        gate.note_sent(1, now);
        // Same instant: both spacings block.
        assert!(!gate.due(1, now));
        assert!(!gate.due(2, now), "the global spacing blocks every room");
        // Past the channel spacing but inside the global one: still blocked.
        let later = now + crate::constants::CHAT_SEND_CHANNEL_SPACING;
        assert!(!gate.due(1, later));
        // Past both: due again, and an unqueued gate has no deadline.
        let due = now + crate::constants::CHAT_SEND_GLOBAL_SPACING;
        assert!(gate.due(1, due) && gate.due(2, due));
        assert_eq!(gate.next_due(), None);
        gate.queue.push_back(PendingSend {
            channel: 1,
            line: "PRIVMSG #x :hi".to_owned(),
        });
        assert_eq!(
            gate.next_due(),
            Some(now + crate::constants::CHAT_SEND_GLOBAL_SPACING)
        );
    }

    #[test]
    fn send_lines_carry_the_nonce_and_direct_parent_only() {
        assert_eq!(
            build_send_line("n1", "sunnys", "hello", None),
            "@client-nonce=n1 PRIVMSG #sunnys :hello"
        );
        assert_eq!(
            build_send_line("n1", "sunnys", "hello", Some("parent-9")),
            "@client-nonce=n1 reply-parent-msg-id=parent-9 PRIVMSG #sunnys :hello"
        );
    }

    #[test]
    fn room_modes_default_to_off() {
        let room = Room::new(ChatRoomStatus::Joining);
        assert_eq!(room.modes, RoomModes::default());
        assert!(room.ring.is_empty());
    }
}
