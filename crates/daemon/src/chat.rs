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

use siphon_shared::riffle::ChatBadge;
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
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;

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

pub mod bttv;
pub mod emote;
pub mod events;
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
    /// Chatters' 7TV personal emote sets (sender-scoped resolution).
    pub personal: emote::PersonalEmotes,
    /// The 7TV `EventAPI` socket and set-refresh bookkeeping.
    pub events: events::ChatEvents,
    /// The BTTV live-updates socket and channel-refresh bookkeeping.
    pub bttv: bttv::ChatBttv,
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
            personal: emote::PersonalEmotes::default(),
            events: events::ChatEvents::new(),
            bttv: bttv::ChatBttv::new(),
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
        personal: Option<&HashMap<String, emote::EmoteDef>>,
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
                personal,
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
                        self.chat.personal.for_owner(msg.sender.id),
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
                own_mod: room.own_mod,
                own_vip: room.own_vip,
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
            self.chat.personal.for_owner(msg.sender.id),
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
            own_mod: room.own_mod,
            own_vip: room.own_vip,
        });
    }

    /// Sets one connection's desired rooms. Rooms gaining their first
    /// watcher are created (and their join-side tasks started); rooms losing
    /// their last watcher are parted and dropped.
    pub(crate) async fn handle_chat_set_rooms(&mut self, conn_id: usize, channels: &[u64]) {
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
            if !over_limit {
                self.register_topic(crate::hermes::Topic::PinnedChatUpdates(*channel))
                    .await;
                self.register_topic(crate::hermes::Topic::PredictionsChannel(*channel))
                    .await;
                self.register_topic(crate::hermes::Topic::Polls(*channel))
                    .await;
                self.start_pin_snapshot(*channel);
                self.start_prediction_snapshot(*channel);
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
            self.unregister_topic(crate::hermes::Topic::PinnedChatUpdates(channel));
            self.unregister_topic(crate::hermes::Topic::PredictionsChannel(channel));
            self.unregister_topic(crate::hermes::Topic::Polls(channel));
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
    pub(crate) async fn chat_on_login(&mut self) {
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
        let rooms: Vec<u64> = self
            .chat
            .rooms
            .iter()
            .filter(|(_, room)| !matches!(room.status, ChatRoomStatus::Failed(_)))
            .map(|(&channel, _)| channel)
            .collect();
        for &channel in &rooms {
            if let Some(room) = self.chat.rooms.get_mut(&channel)
                && room.status == ChatRoomStatus::SignedOut
            {
                room.status = ChatRoomStatus::Joining;
            }
            self.publish_room_state(channel);
        }
        // Rooms that existed while signed out had no token to fetch their
        // pin/prediction snapshots with; fetch them now.
        if self.login_state.access.is_some() {
            for channel in rooms {
                self.start_pin_snapshot(channel);
                self.start_prediction_snapshot(channel);
            }
        }
        // Own-bet live events ride the OAuth-gated user topic.
        if self.chat.account_id != 0 {
            let account_id = self.chat.account_id;
            self.register_topic(crate::hermes::Topic::PredictionsUser(account_id))
                .await;
        }
        // Our own 7TV personal emote set (if the account has one) is public:
        // fetch it once rather than waiting for an entitlement event that
        // only a 7TV extension presence would trigger.
        self.discover_own_seven_tv_personal();
        // Our own BTTV personal emotes come from a `lookup_user` broadcast.
        if self.config.chat_third_party_emotes && self.chat.account_id != 0 {
            let owner = self.chat.account_id;
            let channels: Vec<u64> = self.chat.rooms.keys().copied().collect();
            for channel in channels {
                self.chat.bttv.request_lookup(channel, owner);
            }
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
        if self.chat.account_id != 0 {
            let account_id = self.chat.account_id;
            self.unregister_topic(crate::hermes::Topic::PredictionsUser(account_id));
        }
        if self.chat.account_id != 0 {
            let account_id = self.chat.account_id;
            self.chat.personal.remove_owner(account_id);
        }
        self.chat.account_login = None;
        self.chat.account_id = 0;
        self.chat.pending_parts.clear();
        // Queued sends belong to the signed-out session: drop them rather
        // than flush them on some later sign-in.
        self.chat.send_gate = SendGate::default();
        self.chat.events.set_loading.clear();
        self.chat.events.set_pending.clear();
        self.chat.bttv.reset_lookups();
        let rooms: Vec<u64> = self.chat.rooms.keys().copied().collect();
        for channel in rooms {
            let mut bet_cleared = false;
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                room.status = ChatRoomStatus::SignedOut;
                room.ring.clear();
                room.messages.clear();
                // Pins, predictions and polls come from public Hermes topics
                // and unauthenticated snapshots, so they stay visible while
                // signed out; only the own bet belongs to the signed-out
                // session.
                if let Some(prediction) = room.prediction.as_mut()
                    && prediction.your_bet.take().is_some()
                {
                    bet_cleared = true;
                }
                room.own_mod = false;
                room.own_vip = false;
            }
            self.publish_room_state(channel);
            if bet_cleared {
                self.publish_prediction(channel);
            }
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
        let personal = &self.chat.personal;
        let third_party_on = self.config.chat_third_party_emotes;
        let channels: Vec<u64> = self.chat.rooms.keys().copied().collect();
        for channel in channels {
            let ids: Vec<String> = self.chat.rooms.get(&channel).map_or_else(Vec::new, |room| {
                room.ring
                    .iter()
                    .filter(|message_id| {
                        room.messages.get(*message_id).is_some_and(|msg| {
                            let sender_personal = personal.for_owner(msg.sender.id);
                            msg.twitch.iter().any(|(_, _, emote_id)| {
                                emote::twitch_image_url(emote_id) == image_url
                            }) || (third_party_on
                                && msg.text.split_whitespace().any(|token| {
                                    emote::resolve_third_party(
                                        token,
                                        &room.emotes,
                                        globals,
                                        sender_personal,
                                    )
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
        // Every load bumps the room's generation: a reload (toggle, rejoin)
        // supersedes any in-flight one, and a parted-then-recreated room
        // never adopts a stale completion.
        let generation = if let Some(room) = self.chat.rooms.get_mut(&channel) {
            room.emote_gen.bump()
        } else {
            Generation::default()
        };
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let sets = emote::load_room_sets(&client, channel).await;
            JobDone::ChatEmotesLoaded(channel, generation, Box::new(sets))
        });
    }

    /// Kicks image downloads for every emote a room's ring messages use
    /// (third-party and personal; Twitch ones were kicked at ingest), then
    /// republishes those messages so landed sets/images become emote
    /// segments. `only_sender` restricts to one chatter's messages (personal
    /// set changes).
    fn republish_room_messages(&mut self, channel: u64, only_sender: Option<u64>) {
        let third_party_on = self.config.chat_third_party_emotes;
        if !third_party_on && only_sender.is_some() {
            return;
        }
        let mut urls: Vec<String> = Vec::new();
        let mut ids: Vec<String> = Vec::new();
        {
            let Some(room) = self.chat.rooms.get(&channel) else {
                return;
            };
            for id in &room.ring {
                let Some(msg) = room.messages.get(id) else {
                    continue;
                };
                if let Some(owner) = only_sender
                    && msg.sender.id != owner
                {
                    continue;
                }
                ids.push(id.clone());
                if third_party_on {
                    let sender_personal = self.chat.personal.for_owner(msg.sender.id);
                    for token in msg.text.split_whitespace() {
                        if let Some(def) = emote::resolve_third_party(
                            token,
                            &room.emotes,
                            &self.chat.globals,
                            sender_personal,
                        ) {
                            urls.push(def.url.clone());
                        }
                    }
                }
            }
        }
        for url in urls {
            self.kick_emote_image(&url);
        }
        for id in ids {
            self.publish_chat_message(channel, &id);
        }
    }

    fn republish_room_ring(&mut self, channel: u64) {
        self.republish_room_messages(channel, None);
    }

    /// Republishes one chatter's messages across every room (after their
    /// personal emote set loaded, changed or was revoked).
    fn republish_owner_messages(&mut self, owner: u64) {
        let channels: Vec<u64> = self.chat.rooms.keys().copied().collect();
        for channel in channels {
            self.republish_room_messages(channel, Some(owner));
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
            seven_tv_set_id,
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
                if let Some(set_id) = seven_tv_set_id {
                    room.emotes.seven_tv_set_id = Some(set_id);
                }
            }
            if let Some(map) = bttv {
                room.emotes.bttv_channel = map;
                room.emotes.bttv_loaded = true;
            }
            if let Some(map) = ffz {
                room.emotes.ffz_channel = map;
                room.emotes.ffz_loaded = true;
            }
            room.emotes.rebuild();
        }
        self.republish_room_ring(channel);
    }

    /// The global set load landed: adopt what arrived and enrich every ring.
    pub(crate) fn on_chat_global_emotes_loaded(&mut self, sets: emote::LoadedSets) {
        self.chat.globals_loading = false;
        let emote::LoadedSets {
            seven_tv,
            seven_tv_set_id: _,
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
        self.chat.globals.rebuild();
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
            self.discover_own_seven_tv_personal();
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
        // `/pin <text>` is the send-and-pin GQL mutation, not an IRC form;
        // the Hermes pin topic then drives the card like any other pin.
        if let Some(rest) = text.strip_prefix("/pin ") {
            let rest = rest.trim();
            if rest.is_empty() || rest.chars().count() > 500 {
                return Err(RpcError::BadRequest(
                    "pinned message text is invalid".to_owned(),
                ));
            }
            let query = format!(
                "mutation {{ sendPinnedChatMessage(input: {{channelID: {}, messageText: {}}}) {{ __typename }} }}",
                gql_quote(&channel.to_string()),
                gql_quote(rest),
            );
            self.spawn_pin_mutation(channel, "sendPinnedChatMessage", query);
            return Ok(Response::Ack);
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
            let sender_personal = self.chat.personal.for_owner(self.chat.account_id);
            let urls: Vec<String> = self.chat.rooms.get(&channel).map_or_else(Vec::new, |room| {
                msg_text
                    .split_whitespace()
                    .filter_map(|token| {
                        emote::resolve_third_party(
                            token,
                            &room.emotes,
                            &self.chat.globals,
                            sender_personal,
                        )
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
        if self.config.chat_third_party_emotes && self.chat.account_id != 0 {
            self.chat.bttv.request_lookup(channel, self.chat.account_id);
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

    fn publish_pinned(&self, channel: u64) {
        let pinned = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| room.pinned.clone());
        self.bus.publish(Update::ChatPin { channel, pinned });
    }

    /// One Hermes pin-topic payload: upsert the pin, re-time it, or clear
    /// it. The payload carries the whole object on `pin-message`.
    pub(crate) fn on_pinned_chat(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        use sonic_rs::JsonValueTrait as _;

        let data = &pubsub["data"];
        match pubsub["type"].as_str() {
            Some("pin-message") => {
                let Some(pinned) = pinned_from_hermes(data, channel) else {
                    return;
                };
                // Kick the pinned message's Twitch emote images, then let
                // the ring copy win the rendering when it is present.
                for range in fragment_twitch_ranges(&data["message"]["content"]) {
                    let image_url = emote::twitch_image_url(&range.2);
                    self.kick_emote_image(&image_url);
                }
                let enriched = {
                    let Some(room) = self.chat.rooms.get(&channel) else {
                        return;
                    };
                    let mut pinned = pinned;
                    if let Some(ring_msg) = room.messages.get(&pinned.message.id) {
                        pinned.message = ring_msg.view(
                            channel,
                            &self.chat.images,
                            &room.emotes,
                            &self.chat.globals,
                            self.chat.personal.for_owner(ring_msg.sender.id),
                            self.config.chat_third_party_emotes,
                        );
                    }
                    pinned
                };
                if let Some(room) = self.chat.rooms.get_mut(&channel) {
                    room.pinned = Some(enriched);
                }
                self.publish_pinned(channel);
            }
            Some("update-message") => {
                let pin_id = data["id"].as_str().unwrap_or_default().to_owned();
                let changed = if let Some(room) = self.chat.rooms.get_mut(&channel)
                    && let Some(pinned) = room.pinned.as_mut()
                    && pinned.pin_id == pin_id
                {
                    let updated = epoch_ms(&data["updated_at"]);
                    let ends = epoch_ms(&data["ends_at"]);
                    if let Some(updated) = updated {
                        pinned.updated_at_ms = updated;
                    }
                    if let Some(ends) = ends {
                        pinned.ends_at_ms = Some(ends);
                    }
                    updated.is_some() || ends.is_some()
                } else {
                    false
                };
                if changed {
                    self.publish_pinned(channel);
                }
            }
            Some("unpin-message") => {
                let changed = if let Some(room) = self.chat.rooms.get_mut(&channel)
                    && room.pinned.is_some()
                {
                    room.pinned = None;
                    true
                } else {
                    false
                };
                if changed {
                    self.publish_pinned(channel);
                }
            }
            _ => {}
        }
    }

    /// The signed-in TV identity for chat's GQL calls, when there is one.
    /// Snapshot reads work without it (web client id, no Authorization);
    /// only mutations and the own-bet snapshot need the TV token.
    fn chat_gql_auth(&mut self) -> Option<ChatGqlAuth> {
        let access = self.login_state.access.clone()?;
        let device_id = self.ensure_device_id();
        let session_id = self.ensure_session_id();
        Some(ChatGqlAuth {
            access,
            device_id,
            session_id,
        })
    }

    /// Starts the `GetPinnedChat` snapshot fetch for a newly gained room.
    fn start_pin_snapshot(&mut self, channel: u64) {
        let auth = self.chat_gql_auth();
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let pinned = fetch_pinned_snapshot(&client, auth.as_ref(), channel).await;
            JobDone::ChatPinSnapshot(channel, pinned)
        });
    }

    /// A pin snapshot landed: adopt it (ring-enriched) unless Hermes has
    /// already moved the pin past it.
    pub(crate) fn on_chat_pin_snapshot(
        &mut self,
        channel: u64,
        pinned: Option<Box<PinnedChatView>>,
    ) {
        let Some(pinned) = pinned else {
            return;
        };
        let enriched = {
            let Some(room) = self.chat.rooms.get(&channel) else {
                return;
            };
            if room.pinned.is_some() {
                // Hermes already told us the live pin; the snapshot is older.
                return;
            }
            let mut pinned = *pinned;
            if let Some(ring_msg) = room.messages.get(&pinned.message.id) {
                pinned.message = ring_msg.view(
                    channel,
                    &self.chat.images,
                    &room.emotes,
                    &self.chat.globals,
                    self.chat.personal.for_owner(ring_msg.sender.id),
                    self.config.chat_third_party_emotes,
                );
            }
            pinned
        };
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            room.pinned = Some(enriched);
        }
        self.publish_pinned(channel);
    }

    /// Runs one pin mutation job. The result lands as `JobDone` so the
    /// loop stays the only place state changes.
    fn spawn_pin_mutation(&mut self, channel: u64, field: &'static str, query: String) {
        let Some(access) = self.login_state.access.clone() else {
            return;
        };
        let device_id = self.ensure_device_id();
        let session_id = self.ensure_session_id();
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result =
                run_gql_mutation(&client, &access, device_id, session_id, field, &query).await;
            JobDone::ChatPinActionDone(channel, result)
        });
    }

    /// Pins one message in a room (server-enforced role checks).
    pub(crate) fn handle_chat_pin(
        &mut self,
        channel: u64,
        message_id: &str,
        duration_secs: Option<u32>,
    ) -> Result<siphon_shared::riffle::Response, siphon_shared::riffle::RpcError> {
        use siphon_shared::riffle::Response;
        use siphon_shared::riffle::RpcError;

        if self.login_state.access.is_none() {
            return Err(RpcError::BadRequest(
                "chat needs a sign-in first".to_owned(),
            ));
        }
        if !pin_duration_ok(duration_secs) {
            return Err(RpcError::BadRequest(
                "pin duration must be 30..=1800 seconds".to_owned(),
            ));
        }
        if !self.chat.rooms.contains_key(&channel) {
            return Err(RpcError::BadRequest("not in that chat room".to_owned()));
        }
        let duration =
            duration_secs.map_or_else(String::new, |secs| format!(", durationSeconds: {secs}"));
        let query = format!(
            "mutation {{ pinChatMessage(input: {{channelID: {}, messageID: {}, type: MOD{duration}}}) {{ __typename }} }}",
            gql_quote(&channel.to_string()),
            gql_quote(message_id),
        );
        self.spawn_pin_mutation(channel, "pinChatMessage", query);
        Ok(Response::Ack)
    }

    /// Re-times the room's current pin.
    pub(crate) fn handle_chat_pin_set_duration(
        &mut self,
        channel: u64,
        duration_secs: Option<u32>,
    ) -> Result<siphon_shared::riffle::Response, siphon_shared::riffle::RpcError> {
        use siphon_shared::riffle::Response;
        use siphon_shared::riffle::RpcError;

        if self.login_state.access.is_none() {
            return Err(RpcError::BadRequest(
                "chat needs a sign-in first".to_owned(),
            ));
        }
        if !pin_duration_ok(duration_secs) {
            return Err(RpcError::BadRequest(
                "pin duration must be 30..=1800 seconds".to_owned(),
            ));
        }
        let Some(pin_id) = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| room.pinned.as_ref().map(|pinned| pinned.pin_id.clone()))
        else {
            return Err(RpcError::BadRequest(
                "nothing is pinned in that room".to_owned(),
            ));
        };
        let duration =
            duration_secs.map_or_else(String::new, |secs| format!(", durationSeconds: {secs}"));
        let query = format!(
            "mutation {{ updatePinnedChatMessage(input: {{id: {}{duration}}}) {{ __typename }} }}",
            gql_quote(&pin_id),
        );
        self.spawn_pin_mutation(channel, "updatePinnedChatMessage", query);
        Ok(Response::Ack)
    }

    /// Unpins the room's current pinned message.
    pub(crate) fn handle_chat_unpin(
        &mut self,
        channel: u64,
    ) -> Result<siphon_shared::riffle::Response, siphon_shared::riffle::RpcError> {
        use siphon_shared::riffle::Response;
        use siphon_shared::riffle::RpcError;

        if self.login_state.access.is_none() {
            return Err(RpcError::BadRequest(
                "chat needs a sign-in first".to_owned(),
            ));
        }
        let Some(pin_id) = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| room.pinned.as_ref().map(|pinned| pinned.pin_id.clone()))
        else {
            return Err(RpcError::BadRequest(
                "nothing is pinned in that room".to_owned(),
            ));
        };
        let query = format!(
            "mutation {{ unpinChatMessage(input: {{id: {}, reason: UNPIN}}) {{ __typename }} }}",
            gql_quote(&pin_id),
        );
        self.spawn_pin_mutation(channel, "unpinChatMessage", query);
        Ok(Response::Ack)
    }

    fn publish_prediction(&self, channel: u64) {
        let prediction = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| room.prediction.clone());
        self.bus.publish(Update::ChatPrediction {
            channel,
            prediction,
        });
    }

    fn publish_poll(&self, channel: u64) {
        let poll = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| room.poll.clone());
        self.bus.publish(Update::ChatPoll { channel, poll });
    }

    /// One Hermes prediction-channel payload: whole-object upsert, keeping
    /// the own bet the user topic merged in.
    pub(crate) fn on_prediction_event(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        let Some(mut view) = prediction_from_hermes(&pubsub["data"]["event"]) else {
            return;
        };
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            if let Some(existing) = &room.prediction
                && existing.id == view.id
            {
                view.your_bet.clone_from(&existing.your_bet);
            }
            room.prediction = Some(view);
        }
        self.publish_prediction(channel);
    }

    /// One own-bet payload (`predictions-user-v1`): merge into the room's
    /// current prediction when it is the same event.
    pub(crate) fn on_prediction_user(&mut self, pubsub: &sonic_rs::Value) {
        use sonic_rs::JsonValueTrait as _;

        let prediction = &pubsub["data"]["prediction"];
        let Some(channel) = prediction["channel_id"]
            .as_str()
            .and_then(|text| text.parse::<u64>().ok())
            .or_else(|| prediction["channel_id"].as_u64())
        else {
            return;
        };
        let Some(event_id) = prediction["event_id"].as_str() else {
            return;
        };
        let result = &prediction["result"];
        let bet = siphon_shared::riffle::YourBet {
            outcome_id: prediction["outcome_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            points: prediction["points"].as_u64().unwrap_or(0),
            points_won: result["points_won"].as_u64(),
            result: result["type"].as_str().map(str::to_owned),
        };
        let changed = if let Some(room) = self.chat.rooms.get_mut(&channel)
            && room
                .prediction
                .as_ref()
                .is_some_and(|current| current.id == event_id)
        {
            if let Some(current) = room.prediction.as_mut() {
                current.your_bet = Some(bet);
            }
            true
        } else {
            false
        };
        if changed {
            self.publish_prediction(channel);
        }
    }

    /// One Hermes poll payload: whole-object upsert (display-only in v1).
    pub(crate) fn on_poll_event(&mut self, channel: u64, pubsub: &sonic_rs::Value) {
        let view = poll_from_value(&pubsub["poll"])
            .or_else(|| poll_from_value(&pubsub["data"]["poll"]))
            .or_else(|| poll_from_value(pubsub));
        let Some(view) = view else {
            return;
        };
        if let Some(room) = self.chat.rooms.get_mut(&channel) {
            room.poll = Some(view);
        }
        self.publish_poll(channel);
    }

    /// Starts the prediction snapshot fetch for a newly gained room (or a
    /// post-bet refresh).
    pub(crate) fn start_prediction_snapshot(&mut self, channel: u64) {
        let auth = self.chat_gql_auth();
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let prediction = fetch_prediction_snapshot(&client, auth.as_ref(), channel).await;
            JobDone::ChatPredictionSnapshot(channel, prediction)
        });
    }

    /// A prediction snapshot landed: adopt it unless Hermes already moved
    /// a prediction into the room.
    pub(crate) fn on_chat_prediction_snapshot(
        &mut self,
        channel: u64,
        prediction: Option<Box<PredictionView>>,
    ) {
        let Some(prediction) = prediction else {
            return;
        };
        let changed = if let Some(room) = self.chat.rooms.get_mut(&channel) {
            match room.prediction.as_mut() {
                None => {
                    room.prediction = Some(*prediction);
                    true
                }
                // Post-bet refresh: Hermes carries the live totals, but the
                // snapshot is where `self.prediction` lives, so merge the
                // own bet into the same prediction.
                Some(existing) if existing.id == prediction.id => {
                    if prediction.your_bet.is_some() && existing.your_bet != prediction.your_bet {
                        existing.your_bet.clone_from(&prediction.your_bet);
                        true
                    } else {
                        false
                    }
                }
                Some(_) => false,
            }
        } else {
            false
        };
        if changed {
            self.publish_prediction(channel);
        }
    }

    /// Places a channel-points bet (`makePrediction` on the TV identity;
    /// live-probed 2026-12-15). The user topic confirms it afterwards.
    pub(crate) fn handle_prediction_bet(
        &mut self,
        channel: u64,
        prediction_id: &str,
        outcome_id: &str,
        points: u64,
    ) -> Result<siphon_shared::riffle::Response, siphon_shared::riffle::RpcError> {
        use siphon_shared::riffle::PredictionStatus;
        use siphon_shared::riffle::Response;
        use siphon_shared::riffle::RpcError;

        if self.login_state.access.is_none() {
            return Err(RpcError::BadRequest(
                "chat needs a sign-in first".to_owned(),
            ));
        }
        if points == 0 {
            return Err(RpcError::BadRequest(
                "bet must be over zero points".to_owned(),
            ));
        }
        let live = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| room.prediction.as_ref())
            .is_some_and(|prediction| {
                prediction.id == prediction_id && prediction.status == PredictionStatus::Active
            });
        if !live {
            return Err(RpcError::BadRequest(
                "that prediction is not accepting bets".to_owned(),
            ));
        }
        let transaction_id = format!("{}-{}", self.rng.nano_id(), self.rng.nano_id());
        let query = format!(
            "mutation {{ makePrediction(input: {{eventID: {}, outcomeID: {}, points: {points}, transactionID: {}}}) {{ __typename error }} }}",
            gql_quote(prediction_id),
            gql_quote(outcome_id),
            gql_quote(&transaction_id),
        );
        let Some(access) = self.login_state.access.clone() else {
            return Err(RpcError::BadRequest(
                "chat needs a sign-in first".to_owned(),
            ));
        };
        let device_id = self.ensure_device_id();
        let session_id = self.ensure_session_id();
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result = run_gql_mutation(
                &client,
                &access,
                device_id,
                session_id,
                "makePrediction",
                &query,
            )
            .await;
            JobDone::ChatPredictionBetDone(channel, result)
        });
        Ok(Response::Ack)
    }

    /// The rooms the BTTV socket should be joined to.
    fn desired_bttv_channels(&self) -> HashSet<u64> {
        if !self.config.chat_third_party_emotes {
            return HashSet::new();
        }
        self.chat.rooms.keys().copied().collect()
    }

    /// Connects/reconnects the BTTV live-updates socket and keeps its joins
    /// in step with the desired rooms.
    pub(crate) async fn chat_bttv_maintain(&mut self) {
        let desired = self.desired_bttv_channels();
        if desired.is_empty() {
            if matches!(
                self.chat.bttv.socket,
                bttv::Socket::Open(_) | bttv::Socket::Connecting { .. }
            ) {
                self.chat_bttv_shutdown().await;
            }
            return;
        }
        let now = Instant::now();
        match &self.chat.bttv.socket {
            bttv::Socket::Down { retry_at, attempt } if now >= *retry_at => {
                let attempt = *attempt;
                self.start_chat_bttv_connect(attempt);
            }
            bttv::Socket::Open(_) => {
                self.chat_bttv_sync_joins().await;
                self.chat_bttv_flush_lookups().await;
            }
            _ => {}
        }
    }

    /// Sends one queued `broadcast_me` when the BTTV server's five-second
    /// budget allows, so `lookup_user` announces that chatter's personal
    /// emotes to us.
    async fn chat_bttv_flush_lookups(&mut self) {
        if let Some(last) = self.chat.bttv.last_broadcast
            && last.elapsed() < bttv::ChatBttv::BROADCAST_INTERVAL
        {
            return;
        }
        while let Some((channel, twitch_id)) = self.chat.bttv.lookup_queue.pop_front() {
            if !self.config.chat_third_party_emotes || !self.chat.rooms.contains_key(&channel) {
                continue;
            }
            let joined = matches!(
                &self.chat.bttv.socket,
                bttv::Socket::Open(open) if open.joined.contains(&channel)
            );
            if !joined {
                self.chat.bttv.lookup_queue.push_front((channel, twitch_id));
                return;
            }
            let frame = bttv::broadcast_frame(channel, twitch_id);
            let Some(socket) = self.chat.bttv.socket.socket_mut() else {
                return;
            };
            if let Err(error) = socket.send_text(&frame).await {
                tracing::info!(target: "chat", "BTTV broadcast_me send failed: {error}");
                self.chat.bttv.lookup_queue.push_front((channel, twitch_id));
                self.chat_bttv_disconnect("bttv-send-failed").await;
                return;
            }
            self.chat.bttv.last_broadcast = Some(Instant::now());
            return;
        }
    }

    fn start_chat_bttv_connect(&mut self, attempt: u32) {
        let generation = self.chat.bttv.epoch.bump();
        self.chat.bttv.socket = bttv::Socket::Connecting {
            generation,
            attempt,
        };
        let endpoint = bttv::url();
        self.spawn_job(async move {
            tracing::info!(target: "chat", "connecting to BTTV live updates at {endpoint}");
            let socket = match WsStream::connect(&endpoint).await {
                Ok(socket) => Some(socket),
                Err(error) => {
                    tracing::info!(target: "chat", "BTTV live updates connect failed: {error}");
                    None
                }
            };
            JobDone::ChatBttvConnectFinished(generation, Box::new(bttv::ConnectOutcome { socket }))
        });
    }

    pub(crate) fn complete_chat_bttv_connect(
        &mut self,
        generation: Generation,
        outcome: bttv::ConnectOutcome,
    ) {
        let current = matches!(
            &self.chat.bttv.socket,
            bttv::Socket::Connecting {
                generation: live,
                ..
            } if *live == generation
        );
        if !current {
            return;
        }
        let bttv::ConnectOutcome { socket } = outcome;
        match socket {
            Some(socket) => {
                let attempt = self.chat.bttv.socket.attempt();
                self.chat.bttv.socket = bttv::Socket::Open(Box::new(bttv::Open {
                    socket,
                    attempt,
                    joined: HashSet::new(),
                }));
                self.chat.bttv.last_broadcast = None;
                tracing::info!(target: "chat", "BTTV live updates connected");
                if attempt > 0 {
                    // The docs advise a refetch after a reconnect because
                    // events during the gap may have been missed.
                    let channels: Vec<u64> = self.desired_bttv_channels().into_iter().collect();
                    for channel in channels {
                        self.schedule_bttv_refresh(channel);
                    }
                }
            }
            None => self.chat_bttv_schedule_reconnect(),
        }
    }

    fn chat_bttv_schedule_reconnect(&mut self) {
        let attempt = self.chat.bttv.socket.attempt().saturating_add(1);
        let delay = Duration::from_millis(500)
            .saturating_mul(1u32 << (attempt.min(10) - 1))
            .min(Duration::from_secs(60));
        self.chat.bttv.socket = bttv::Socket::Down {
            retry_at: Instant::now() + delay,
            attempt,
        };
    }

    pub(crate) async fn chat_bttv_disconnect(&mut self, cause: &'static str) {
        tracing::info!(target: "chat", cause, "BTTV live updates disconnect");
        if let bttv::Socket::Open(open) = &mut self.chat.bttv.socket {
            let _ = open.socket.close(1000, "").await;
        }
        self.chat_bttv_schedule_reconnect();
    }

    async fn chat_bttv_shutdown(&mut self) {
        if let bttv::Socket::Open(open) = &mut self.chat.bttv.socket {
            let _ = open.socket.close(1000, "inactive").await;
        }
        self.chat.bttv.socket = bttv::Socket::Down {
            retry_at: Instant::now(),
            attempt: 0,
        };
        self.chat.bttv.loading.clear();
        self.chat.bttv.pending.clear();
    }

    async fn chat_bttv_sync_joins(&mut self) {
        let desired = self.desired_bttv_channels();
        let (to_join, to_part) = {
            let bttv::Socket::Open(open) = &self.chat.bttv.socket else {
                return;
            };
            let mut to_join: Vec<u64> = desired
                .iter()
                .filter(|channel| !open.joined.contains(channel))
                .copied()
                .collect();
            let mut to_part: Vec<u64> = open
                .joined
                .iter()
                .filter(|channel| !desired.contains(channel))
                .copied()
                .collect();
            to_join.sort_unstable();
            to_part.sort_unstable();
            (to_join, to_part)
        };
        for channel in to_part {
            let frame = bttv::part_frame(channel);
            let Some(socket) = self.chat.bttv.socket.socket_mut() else {
                return;
            };
            if let Err(error) = socket.send_text(&frame).await {
                tracing::info!(target: "chat", "BTTV part send failed: {error}");
                self.chat_bttv_disconnect("bttv-send-failed").await;
                return;
            }
            if let bttv::Socket::Open(open) = &mut self.chat.bttv.socket {
                open.joined.remove(&channel);
            }
        }
        let account_id = self.chat.account_id;
        for channel in to_join {
            let frame = bttv::join_frame(channel);
            let Some(socket) = self.chat.bttv.socket.socket_mut() else {
                return;
            };
            if let Err(error) = socket.send_text(&frame).await {
                tracing::info!(target: "chat", "BTTV join send failed: {error}");
                self.chat_bttv_disconnect("bttv-send-failed").await;
                return;
            }
            if let bttv::Socket::Open(open) = &mut self.chat.bttv.socket {
                open.joined.insert(channel);
            }
            if account_id != 0 {
                self.chat.bttv.request_lookup(channel, account_id);
            }
        }
    }

    pub(crate) fn handle_chat_bttv_text(&mut self, text: &str) {
        match bttv::parse_frame(text) {
            Some(bttv::Frame::ChannelChanged(channel)) => {
                if self.chat.rooms.contains_key(&channel) {
                    self.schedule_bttv_refresh(channel);
                }
            }
            Some(bttv::Frame::UserLookup {
                channel: _,
                twitch_id,
                emotes,
            }) => {
                tracing::info!(
                    target: "chat",
                    "BTTV user lookup for {twitch_id}: {} personal emote(s)",
                    emotes.len()
                );
                if self.chat.personal.set_bttv_personal(twitch_id, emotes) {
                    self.republish_owner_messages(twitch_id);
                }
            }
            Some(bttv::Frame::Other) => {}
            None => {
                tracing::info!(target: "chat", "unparseable BTTV frame: {text}");
            }
        }
    }

    fn schedule_bttv_refresh(&mut self, channel: u64) {
        if self.chat.bttv.loading.contains(&channel) {
            self.chat.bttv.pending.insert(channel);
            return;
        }
        self.chat.bttv.loading.insert(channel);
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let map = emote::refresh_bttv_channel_set(&client, channel).await;
            JobDone::ChatBttvSetRefreshed(channel, map)
        });
    }

    pub(crate) fn on_bttv_set_refreshed(
        &mut self,
        channel: u64,
        map: Option<HashMap<String, emote::EmoteDef>>,
    ) {
        self.chat.bttv.loading.remove(&channel);
        if let Some(map) = map {
            if let Some(room) = self.chat.rooms.get_mut(&channel) {
                room.emotes.bttv_channel = map;
                room.emotes.bttv_loaded = true;
                room.emotes.rebuild();
            }
            tracing::info!(target: "chat", "BTTV channel emote set {channel} refreshed");
            self.republish_room_messages(channel, None);
        }
        if self.chat.bttv.pending.remove(&channel) {
            self.schedule_bttv_refresh(channel);
        }
    }

    /// The 7TV `EventAPI` socket's desired subscriptions: entitlement events
    /// for each room plus `emote_set.update` for each known channel/personal
    /// set.
    fn desired_event_subs(&self) -> HashSet<events::EventSub> {
        let mut subs = HashSet::new();
        if !self.config.chat_third_party_emotes {
            return subs;
        }
        for (&channel, room) in &self.chat.rooms {
            subs.insert(events::EventSub::Entitlements(channel));
            if let Some(set_id) = &room.emotes.seven_tv_set_id {
                subs.insert(events::EventSub::Set(set_id.clone()));
            }
        }
        for set_id in self.chat.personal.by_set.keys() {
            subs.insert(events::EventSub::Set(set_id.clone()));
        }
        subs
    }

    /// Called on every loop pass: connect/reconnect the 7TV `EventAPI` socket,
    /// enforce its deadlines, and sync subscriptions to the desired set.
    pub(crate) async fn chat_events_maintain(&mut self) {
        let active = self.config.chat_third_party_emotes && !self.chat.rooms.is_empty();
        if !active {
            if matches!(
                self.chat.events.socket,
                events::EventsSocket::Open(_) | events::EventsSocket::Connecting { .. }
            ) {
                self.chat_events_shutdown().await;
            }
            return;
        }
        let now = Instant::now();
        match &self.chat.events.socket {
            events::EventsSocket::Down { retry_at, attempt } if now >= *retry_at => {
                let attempt = *attempt;
                self.start_chat_events_connect(attempt);
            }
            events::EventsSocket::Open(open)
                if !open.welcomed
                    && open.last_message.elapsed() > events::EVENTS_WELCOME_TIMEOUT =>
            {
                self.chat_events_disconnect("events-no-hello").await;
                return;
            }
            events::EventsSocket::Open(open)
                if open.welcomed
                    && open.last_message.elapsed() > open.heartbeat.saturating_mul(3) =>
            {
                self.chat_events_disconnect("events-idle").await;
                return;
            }
            _ => {}
        }
        if self.chat.events.socket.welcomed() {
            self.chat_events_sync_subs().await;
        }
    }

    fn start_chat_events_connect(&mut self, attempt: u32) {
        let generation = self.chat.events.epoch.bump();
        self.chat.events.socket = events::EventsSocket::Connecting {
            generation,
            attempt,
        };
        let endpoint = events::url();
        self.spawn_job(async move {
            tracing::info!(target: "chat", "connecting to 7TV EventAPI at {endpoint}");
            let socket = match WsStream::connect(&endpoint).await {
                Ok(socket) => Some(socket),
                Err(error) => {
                    tracing::info!(target: "chat", "7TV EventAPI connect failed: {error}");
                    None
                }
            };
            JobDone::ChatEventsConnectFinished(
                generation,
                Box::new(events::EventsConnectOutcome { socket }),
            )
        });
    }

    pub(crate) fn complete_chat_events_connect(
        &mut self,
        generation: Generation,
        outcome: events::EventsConnectOutcome,
    ) {
        let current = matches!(
            &self.chat.events.socket,
            events::EventsSocket::Connecting {
                generation: live,
                ..
            } if *live == generation
        );
        if !current {
            return;
        }
        let events::EventsConnectOutcome { socket } = outcome;
        match socket {
            Some(socket) => {
                let attempt = self.chat.events.socket.attempt();
                self.chat.events.socket =
                    events::EventsSocket::Open(Box::new(events::EventsOpen {
                        socket,
                        welcomed: false,
                        session_id: None,
                        heartbeat: events::EVENTS_DEFAULT_HEARTBEAT,
                        last_message: Instant::now(),
                        attempt,
                        subscribed: HashSet::new(),
                    }));
                tracing::info!(target: "chat", "7TV EventAPI connected, waiting for HELLO");
            }
            None => self.chat_events_schedule_reconnect(),
        }
    }

    fn chat_events_schedule_reconnect(&mut self) {
        let attempt = self.chat.events.socket.attempt().saturating_add(1);
        let delay = Duration::from_millis(500)
            .saturating_mul(1u32 << (attempt.min(10) - 1))
            .min(Duration::from_secs(60));
        self.chat.events.socket = events::EventsSocket::Down {
            retry_at: Instant::now() + delay,
            attempt,
        };
    }

    pub(crate) async fn chat_events_disconnect(&mut self, cause: &'static str) {
        tracing::info!(target: "chat", cause, "7TV EventAPI disconnect");
        if let events::EventsSocket::Open(open) = &mut self.chat.events.socket {
            let _ = open.socket.close(1000, "").await;
        }
        self.chat_events_schedule_reconnect();
    }

    async fn chat_events_shutdown(&mut self) {
        if let events::EventsSocket::Open(open) = &mut self.chat.events.socket {
            let _ = open.socket.close(1000, "inactive").await;
        }
        self.chat.events.socket = events::EventsSocket::Down {
            retry_at: Instant::now(),
            attempt: 0,
        };
        self.chat.events.set_loading.clear();
        self.chat.events.set_pending.clear();
    }

    async fn chat_events_sync_subs(&mut self) {
        let desired = self.desired_event_subs();
        let (to_sub, to_unsub) = {
            let events::EventsSocket::Open(open) = &self.chat.events.socket else {
                return;
            };
            let mut to_sub: Vec<events::EventSub> = desired
                .iter()
                .filter(|sub| !open.subscribed.contains(*sub))
                .cloned()
                .collect();
            let mut to_unsub: Vec<events::EventSub> = open
                .subscribed
                .iter()
                .filter(|sub| !desired.contains(*sub))
                .cloned()
                .collect();
            to_sub.sort();
            to_unsub.sort();
            (to_sub, to_unsub)
        };
        for sub in to_unsub {
            let frame = sub.unsubscribe_frame();
            let Some(socket) = self.chat.events.socket.socket_mut() else {
                return;
            };
            if let Err(error) = socket.send_text(&frame).await {
                tracing::info!(target: "chat", "7TV EventAPI unsubscribe send failed: {error}");
                self.chat_events_disconnect("events-send-failed").await;
                return;
            }
            if let events::EventsSocket::Open(open) = &mut self.chat.events.socket {
                open.subscribed.remove(&sub);
            }
        }
        for sub in to_sub {
            let frame = sub.subscribe_frame();
            let Some(socket) = self.chat.events.socket.socket_mut() else {
                return;
            };
            if let Err(error) = socket.send_text(&frame).await {
                tracing::info!(target: "chat", "7TV EventAPI subscribe send failed: {error}");
                self.chat_events_disconnect("events-send-failed").await;
                return;
            }
            if let events::EventsSocket::Open(open) = &mut self.chat.events.socket {
                open.subscribed.insert(sub);
            }
        }
    }

    /// Handles one 7TV `EventAPI` text frame.
    pub(crate) async fn handle_chat_events_text(&mut self, text: &str) {
        if let events::EventsSocket::Open(open) = &mut self.chat.events.socket {
            open.last_message = Instant::now();
        }
        let Some(frame) = events::parse_frame(text) else {
            tracing::info!(target: "chat", "unparseable 7TV EventAPI frame: {text}");
            return;
        };
        match frame {
            events::Frame::Hello {
                heartbeat,
                session_id,
            } => {
                if let events::EventsSocket::Open(open) = &mut self.chat.events.socket {
                    open.welcomed = true;
                    open.heartbeat = heartbeat;
                    open.session_id = Some(session_id);
                    open.subscribed.clear();
                }
                tracing::info!(
                    target: "chat",
                    "7TV EventAPI welcomed (heartbeat {:?})",
                    heartbeat
                );
                self.chat_events_sync_subs().await;
                self.refresh_all_seven_tv_sets();
            }
            events::Frame::Heartbeat | events::Frame::Ack | events::Frame::Other => {}
            events::Frame::Reconnect => self.chat_events_disconnect("events-reconnect").await,
            events::Frame::Error(message) => {
                tracing::info!(target: "chat", "7TV EventAPI error: {message}");
            }
            events::Frame::EndOfStream => self.chat_events_disconnect("events-eos").await,
            events::Frame::Dispatch(dispatch) => self.handle_seven_tv_dispatch(dispatch),
        }
    }

    /// Re-fetches every known 7TV channel and personal set (after a welcome:
    /// a fresh session may have missed dispatches while disconnected).
    fn refresh_all_seven_tv_sets(&mut self) {
        let mut set_ids: Vec<String> = Vec::new();
        for room in self.chat.rooms.values() {
            if let Some(set_id) = &room.emotes.seven_tv_set_id {
                set_ids.push(set_id.clone());
            }
        }
        for set_id in self.chat.personal.by_set.keys() {
            set_ids.push(set_id.clone());
        }
        set_ids.sort();
        set_ids.dedup();
        for set_id in set_ids {
            self.schedule_seven_tv_refresh(set_id);
        }
    }

    fn handle_seven_tv_dispatch(&mut self, dispatch: events::Dispatch) {
        match dispatch {
            events::Dispatch::EmoteSetUpdate { set_id } => {
                let tracked_channel = self.chat.rooms.iter().any(|(_, room)| {
                    room.emotes.seven_tv_set_id.as_deref() == Some(set_id.as_str())
                });
                if tracked_channel || self.chat.personal.has_set(&set_id) {
                    self.schedule_seven_tv_refresh(set_id);
                }
            }
            events::Dispatch::EntitlementCreated { set_id, twitch_ids } => {
                let mut affected = Vec::new();
                let mut needs_load = false;
                for owner in twitch_ids {
                    let (owners, load) = self.chat.personal.add_entitlement(owner, set_id.clone());
                    affected.extend(owners);
                    needs_load |= load;
                }
                affected.sort_unstable();
                affected.dedup();
                if !affected.is_empty() {
                    tracing::info!(
                        target: "chat",
                        "7TV personal emote set {set_id} entitled to {affected:?}"
                    );
                    for owner in affected {
                        self.republish_owner_messages(owner);
                    }
                }
                if needs_load {
                    self.schedule_seven_tv_refresh(set_id);
                }
            }
            events::Dispatch::EntitlementDeleted { set_id, twitch_ids } => {
                for owner in twitch_ids {
                    if let Some(owner) = self.chat.personal.remove_entitlement(owner, &set_id) {
                        tracing::info!(
                            target: "chat",
                            "7TV personal emote set {set_id} removed from {owner}"
                        );
                        self.republish_owner_messages(owner);
                    }
                }
            }
            events::Dispatch::Other(kind) => {
                tracing::debug!(target: "chat", "7TV EventAPI ignored dispatch {kind}");
            }
        }
    }

    /// Fetches one 7TV set by id (channel set when it names a room's active
    /// set, personal set when an entitlement owns it), deduped per set id.
    fn schedule_seven_tv_refresh(&mut self, set_id: String) {
        if set_id.is_empty() {
            return;
        }
        if self.chat.events.set_loading.contains(&set_id) {
            self.chat.events.set_pending.insert(set_id);
            return;
        }
        self.chat.events.set_loading.insert(set_id.clone());
        let channel = self
            .chat
            .rooms
            .iter()
            .find(|(_, room)| room.emotes.seven_tv_set_id.as_deref() == Some(set_id.as_str()))
            .map(|(&channel, _)| channel);
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let map = emote::refresh_seven_tv_set(&client, &set_id, channel).await;
            JobDone::ChatSevenTvSetRefreshed(set_id, map)
        });
    }

    /// One live 7TV set refresh landed: apply to the room's channel set or
    /// the personal owner's map and republish the affected messages.
    pub(crate) fn on_seven_tv_set_refreshed(
        &mut self,
        set_id: String,
        map: Option<HashMap<String, emote::EmoteDef>>,
    ) {
        self.chat.events.set_loading.remove(&set_id);
        if let Some(map) = map {
            let count = map.len();
            let channel = self
                .chat
                .rooms
                .iter()
                .find(|(_, room)| room.emotes.seven_tv_set_id.as_deref() == Some(set_id.as_str()))
                .map(|(&channel, _)| channel);
            if let Some(channel) = channel {
                if let Some(room) = self.chat.rooms.get_mut(&channel) {
                    room.emotes.seven_tv_channel = map;
                    room.emotes.seven_tv_loaded = true;
                    room.emotes.rebuild();
                }
                tracing::info!(
                    target: "chat",
                    "7TV channel emote set {set_id} refreshed ({count} emotes)"
                );
                self.republish_room_messages(channel, None);
            } else {
                let owners = self.chat.personal.set_loaded(&set_id, map);
                if !owners.is_empty() {
                    tracing::info!(
                        target: "chat",
                        "7TV personal emote set {set_id} for {owners:?} refreshed ({count} emotes)"
                    );
                    for owner in owners {
                        self.republish_owner_messages(owner);
                    }
                }
            }
        }
        if self.chat.events.set_pending.remove(&set_id) {
            self.schedule_seven_tv_refresh(set_id);
        }
    }

    /// Fetches our own 7TV account's personal emote set ids (if the account
    /// has a 7TV user with `flags & 4`).
    fn discover_own_seven_tv_personal(&self) {
        if !self.config.chat_third_party_emotes || self.chat.account_id == 0 {
            return;
        }
        let owner = self.chat.account_id;
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let ids = emote::fetch_seven_tv_personal_set_ids(&client, owner).await;
            JobDone::ChatSevenTvOwnSetsDiscovered(owner, ids)
        });
    }

    pub(crate) fn on_seven_tv_own_sets_discovered(&mut self, owner: u64, ids: Option<Vec<String>>) {
        let Some(ids) = ids else {
            return;
        };
        for set_id in ids {
            let (affected, needs_load) = self.chat.personal.add_entitlement(owner, set_id.clone());
            for affected_owner in affected {
                self.republish_owner_messages(affected_owner);
            }
            if needs_load {
                self.schedule_seven_tv_refresh(set_id);
            }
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

    /// Builds the sender view from a line's tags and prefix. `USERNOTICE`
    /// lines are prefixed by `tmi.twitch.tv`, not the sender, and carry the
    /// sender in the `login` tag; `PRIVMSG` has no `login` tag and is read
    /// from the prefix.
    fn irc_sender(line: &irc::IrcLine) -> ChatUserView {
        let login = line
            .tag("login")
            .filter(|login| !login.is_empty())
            .or_else(|| line.nick())
            .unwrap_or_default()
            .to_owned();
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
            let sender_personal = self.chat.personal.for_owner(msg.sender.id);
            let third_party_urls: Vec<String> =
                self.chat.rooms.get(&channel).map_or_else(Vec::new, |room| {
                    msg.text
                        .split_whitespace()
                        .filter_map(|token| {
                            emote::resolve_third_party(
                                token,
                                &room.emotes,
                                &self.chat.globals,
                                sender_personal,
                            )
                            .map(|def| def.url.clone())
                        })
                        .collect()
                });
            for image_url in third_party_urls {
                self.kick_emote_image(&image_url);
            }
        }
        if self.config.chat_third_party_emotes && msg.sender.id != 0 {
            self.chat.bttv.request_lookup(channel, msg.sender.id);
        }
        self.insert_chat_msg(channel, msg);
        self.publish_chat_message(channel, &id);
        // If this message is the pinned one, its card rendering now comes
        // from the full ring copy (badges, Twitch emote ranges).
        let pinned_hit = self
            .chat
            .rooms
            .get(&channel)
            .and_then(|room| room.pinned.as_ref())
            .is_some_and(|pinned| pinned.message.id == id);
        if pinned_hit {
            let ring_view = self.chat.rooms.get(&channel).and_then(|room| {
                room.messages.get(&id).map(|ring_msg| {
                    ring_msg.view(
                        channel,
                        &self.chat.images,
                        &room.emotes,
                        &self.chat.globals,
                        self.chat.personal.for_owner(ring_msg.sender.id),
                        self.config.chat_third_party_emotes,
                    )
                })
            });
            if let (Some(view), Some(room)) = (ring_view, self.chat.rooms.get_mut(&channel))
                && let Some(pinned) = room.pinned.as_mut()
            {
                pinned.message = view;
            }
            self.publish_pinned(channel);
        }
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
        self.publish_room_state(channel);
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

/// The `GetPinnedChat` snapshot query (raw text; the persisted hash works
/// too, but a raw query needs no catalog lookup). Answered unauthenticated
/// by Twitch, and under our TV identity when signed in.
const PIN_SNAPSHOT_QUERY: &str = "query GetPinnedChat($channelID: ID!, $count: Int!) { channel(id: $channelID) { pinnedChatMessages(first: $count) { edges { node { id type startsAt updatedAt endsAt pinnedMessage { id sentAt content { text fragments { text } } sender { id login displayName chatColor displayBadges { id version } } } pinnedBy { id login displayName } } } } } }";

/// Quotes one GraphQL string literal (mutations here use inline literals,
/// so no input-type names are needed).
fn gql_quote(value: &str) -> String {
    sonic_rs::to_string(&sonic_rs::json!(value)).unwrap_or_else(|_| "\"\"".to_owned())
}

/// An epoch timestamp (Hermes seconds, sometimes already ms) as ms.
fn epoch_ms(value: &sonic_rs::Value) -> Option<i64> {
    let raw = value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))?;
    Some(if raw < 10_000_000_000 {
        raw * 1000
    } else {
        raw
    })
}

/// An ISO timestamp as ms epoch.
fn iso_ms(value: &sonic_rs::Value) -> Option<i64> {
    value.as_str().and_then(crate::time::parse_iso_ms)
}

/// Whether a pin duration is in the range Twitch accepts (or omitted).
fn pin_duration_ok(duration: Option<u32>) -> bool {
    duration.is_none_or(|secs| (30..=1800).contains(&secs))
}

/// Parses one sender object (either wire shape carries the same fields
/// except badges, which the caller decodes first).
fn pinned_user(value: &sonic_rs::Value, badges: Vec<ChatBadge>) -> ChatUserView {
    let login = value["login"].as_str().unwrap_or_default().to_owned();
    ChatUserView {
        id: value["id"]
            .as_str()
            .and_then(|text| text.parse().ok())
            .or_else(|| value["id"].as_u64())
            .unwrap_or(0),
        display_name: value["displayName"].as_str().unwrap_or(&login).to_owned(),
        login,
        color: value["chatColor"].as_str().and_then(irc::parse_color),
        badges,
    }
}

/// Hermes badges: `[{id: "moderator", version: "1"}]`.
fn hermes_badges(value: &sonic_rs::Value) -> Vec<ChatBadge> {
    value.as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|badge| {
                badge["id"].as_str().map(|set| ChatBadge {
                    set: set.to_owned(),
                    version: badge["version"].as_str().unwrap_or_default().to_owned(),
                })
            })
            .collect()
    })
}

/// GQL snapshot badges: `[{id: <base64 "set;version">, version}]`.
fn snapshot_badges(value: &sonic_rs::Value) -> Vec<ChatBadge> {
    value.as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|badge| {
                let raw = badge["id"].as_str()?;
                let decoded = crate::utils::base64_decode(raw)
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                Some(
                    match decoded.and_then(|text| {
                        // The decoded form is `set;version;` — a trailing
                        // separator the split simply runs past.
                        let mut parts = text.split(';');
                        let set = parts.next()?;
                        let version = parts.next().unwrap_or_default();
                        Some((set.to_owned(), version.to_owned()))
                    }) {
                        Some((set, version)) => ChatBadge { set, version },
                        None => ChatBadge {
                            set: raw.to_owned(),
                            version: badge["version"].as_str().unwrap_or_default().to_owned(),
                        },
                    },
                )
            })
            .collect()
    })
}

/// Twitch emote ranges from a message content's fragments, by sequential
/// search (fragments arrive in text order; emote fragments carry the id
/// under one of a few spellings across surfaces).
fn fragment_twitch_ranges(content: &sonic_rs::Value) -> Vec<(usize, usize, String)> {
    let mut ranges = Vec::new();
    let Some(text) = content["text"].as_str() else {
        return ranges;
    };
    let Some(fragments) = content["fragments"].as_array() else {
        return ranges;
    };
    let mut cursor = 0usize;
    for fragment in fragments {
        let Some(fragment_text) = fragment["text"].as_str() else {
            continue;
        };
        let emote_id = fragment["emote"]["id"]
            .as_str()
            .or_else(|| fragment["emoteId"].as_str())
            .or_else(|| fragment["emoteID"].as_str())
            .or_else(|| fragment["emote_id"].as_str());
        let Some(emote_id) = emote_id else {
            if let Some(pos) = text[cursor..].find(fragment_text) {
                cursor += pos + fragment_text.len();
            }
            continue;
        };
        if let Some(pos) = text[cursor..].find(fragment_text) {
            let start = cursor + pos;
            ranges.push((start, start + fragment_text.len(), emote_id.to_owned()));
            cursor = start + fragment_text.len();
        }
    }
    ranges
}

/// Builds the pin view from one Hermes `pin-message` payload's `data`.
fn pinned_from_hermes(data: &sonic_rs::Value, channel: u64) -> Option<PinnedChatView> {
    let message = &data["message"];
    let content = &message["content"];
    let text = content["text"].as_str()?.to_owned();
    let sender = pinned_user(
        &message["sender"],
        hermes_badges(&message["sender"]["badges"]),
    );
    let own = false;
    let msg = ChatMsg {
        id: message["id"].as_str()?.to_owned(),
        sender,
        sent_at_ms: epoch_ms(&message["sent_at"]).unwrap_or(0),
        kind: ChatKind::Normal,
        text,
        twitch: fragment_twitch_ranges(content),
        reply: None,
        bits: None,
        first_msg: false,
        deleted: false,
        own,
        source: None,
    };
    // The pin's timestamps ride on the message object in this payload.
    let starts = epoch_ms(&message["starts_at"])
        .or_else(|| epoch_ms(&data["starts_at"]))
        .unwrap_or(0);
    Some(PinnedChatView {
        pin_id: data["id"].as_str()?.to_owned(),
        message: msg.view(
            channel,
            &HashMap::new(),
            &emote::RoomEmotes::default(),
            &emote::GlobalEmotes::default(),
            None,
            false,
        ),
        pinned_by_login: data["pinned_by"]["login"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        pinned_by_display_name: data["pinned_by"]["display_name"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        starts_at_ms: starts,
        ends_at_ms: epoch_ms(&message["ends_at"]).or_else(|| epoch_ms(&data["ends_at"])),
        updated_at_ms: epoch_ms(&message["updated_at"])
            .or_else(|| epoch_ms(&data["updated_at"]))
            .unwrap_or(starts),
    })
}

/// The TV identity chat's GQL calls use when signed in.
struct ChatGqlAuth {
    access: String,
    device_id: u128,
    session_id: u128,
}

/// One chat GQL POST: authed with the TV identity when there is one, else
/// anonymous on the web client id (the snapshots work both ways; the pinned
/// and prediction cards must show while signed out).
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn post_chat_gql(
    client: &crate::http::Client,
    auth: Option<&ChatGqlAuth>,
    body: &sonic_rs::Value,
) -> Result<(u16, sonic_rs::Value), String> {
    if let Some(auth) = auth {
        return crate::watchpoints::post_authed(
            client,
            &auth.access,
            auth.device_id,
            auth.session_id,
            body,
        )
        .await;
    }
    let headers: [(&str, &str); 3] = [
        ("Client-Id", crate::constants::DEFAULT_CLIENT_ID),
        ("Content-Type", "application/json"),
        (
            "User-Agent",
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/108.0.0.0 Safari/537.36",
        ),
    ];
    let bytes = sonic_rs::to_vec(body).map_err(|error| error.to_string())?;
    let timeout = Duration::from_secs(10);
    let mut response = crate::http::timeout(
        timeout,
        client.post(
            crate::constants::gql_endpoint(),
            "application/json",
            &bytes,
            &headers,
        ),
    )
    .await
    .map_err(|_| "chat gql request timed out".to_owned())?
    .map_err(|error| error.to_string())?;
    let status = response.status.as_u16();
    let raw = crate::http::timeout(
        timeout,
        response.body.read_to_end(crate::constants::MAX_JSON),
    )
    .await
    .map_err(|_| "chat gql response timed out".to_owned())?
    .map_err(|error| error.to_string())?;
    Ok((
        status,
        sonic_rs::from_slice::<sonic_rs::Value>(&raw).unwrap_or_default(),
    ))
}

/// Fetches the channel's current pin (the join snapshot).
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn fetch_pinned_snapshot(
    client: &crate::http::Client,
    auth: Option<&ChatGqlAuth>,
    channel: u64,
) -> Option<Box<PinnedChatView>> {
    let body = sonic_rs::json!({
        "operationName": "GetPinnedChat",
        "variables": { "channelID": channel.to_string(), "count": 1 },
        "query": PIN_SNAPSHOT_QUERY,
    });
    let (status, value) = post_chat_gql(client, auth, &body).await.ok()?;
    if status != 200 {
        tracing::info!(target: "chat", "pin snapshot for {channel} returned {status}");
        return None;
    }
    let edges = value["data"]["channel"]["pinnedChatMessages"]["edges"].as_array()?;
    let node = &edges.first()?["node"];
    if node.is_null() {
        return None;
    }
    let message = &node["pinnedMessage"];
    let content = &message["content"];
    let text = content["text"].as_str()?.to_owned();
    let sender = pinned_user(
        &message["sender"],
        snapshot_badges(&message["sender"]["displayBadges"]),
    );
    let msg = ChatMsg {
        id: message["id"].as_str()?.to_owned(),
        sender,
        sent_at_ms: iso_ms(&message["sentAt"]).unwrap_or(0),
        kind: ChatKind::Normal,
        text,
        twitch: fragment_twitch_ranges(content),
        reply: None,
        bits: None,
        first_msg: false,
        deleted: false,
        own: false,
        source: None,
    };
    let starts = iso_ms(&node["startsAt"]).unwrap_or(0);
    Some(Box::new(PinnedChatView {
        pin_id: node["id"].as_str()?.to_owned(),
        message: msg.view(
            channel,
            &HashMap::new(),
            &emote::RoomEmotes::default(),
            &emote::GlobalEmotes::default(),
            None,
            false,
        ),
        pinned_by_login: node["pinnedBy"]["login"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        pinned_by_display_name: node["pinnedBy"]["displayName"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        starts_at_ms: starts,
        ends_at_ms: iso_ms(&node["endsAt"]),
        updated_at_ms: iso_ms(&node["updatedAt"]).unwrap_or(starts),
    }))
}

/// Runs one GQL mutation and reports its typed refusal, if any.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn run_gql_mutation(
    client: &crate::http::Client,
    access: &str,
    device_id: u128,
    session_id: u128,
    field: &str,
    query: &str,
) -> Result<(), String> {
    let body = sonic_rs::json!({ "query": query });
    let (status, value) =
        crate::watchpoints::post_authed(client, access, device_id, session_id, &body).await?;
    if status != 200 {
        return Err(format!("{field} returned {status}"));
    }
    if let Some(errors) = value["errors"].as_array()
        && let Some(first) = errors.first()
    {
        let detail = first["message"].as_str().unwrap_or("refused");
        return Err(format!("{field}: {detail}"));
    }
    let payload = &value["data"][field];
    if payload.is_null() {
        return Err(format!("{field} was refused"));
    }
    if !payload["error"].is_null() {
        let detail = payload["error"]
            .as_str()
            .or_else(|| payload["error"]["code"].as_str())
            .or_else(|| payload["error"]["message"].as_str())
            .unwrap_or("refused");
        return Err(format!("{field}: {detail}"));
    }
    Ok(())
}

/// One numeric field under any of its spellings (snake/camel), as `u64`.
fn num_any(value: &sonic_rs::Value, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|key| {
            value[*key]
                .as_u64()
                .or_else(|| value[*key].as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(0)
}

/// One timestamp field as ms epoch (Hermes seconds or GQL ISO, either key).
fn ts_any(value: &sonic_rs::Value, snake: &str, camel: &str) -> Option<i64> {
    epoch_ms(&value[snake])
        .or_else(|| epoch_ms(&value[camel]))
        .or_else(|| iso_ms(&value[snake]))
        .or_else(|| iso_ms(&value[camel]))
}

fn prediction_status(text: &str) -> siphon_shared::riffle::PredictionStatus {
    use siphon_shared::riffle::PredictionStatus;

    match text {
        "LOCKED" => PredictionStatus::Locked,
        "RESOLVE_PENDING" => PredictionStatus::ResolvePending,
        "RESOLVED" => PredictionStatus::Resolved,
        "CANCEL_PENDING" => PredictionStatus::CancelPending,
        "CANCELED" => PredictionStatus::Canceled,
        _ => PredictionStatus::Active,
    }
}

const fn outcome_color(text: &str) -> siphon_shared::riffle::OutcomeColor {
    use siphon_shared::riffle::OutcomeColor;

    if text.eq_ignore_ascii_case("blue") {
        OutcomeColor::Blue
    } else if text.eq_ignore_ascii_case("pink") {
        OutcomeColor::Pink
    } else {
        OutcomeColor::Other
    }
}

/// Builds a prediction view from one Hermes event object (`snake_case`, the
/// shape captured live 2026-12-15). `your_bet` is merged by the caller.
fn prediction_from_hermes(event: &sonic_rs::Value) -> Option<PredictionView> {
    use siphon_shared::riffle::PredictionOutcomeView;
    use siphon_shared::riffle::PredictionView;
    use siphon_shared::riffle::TopPredictor;

    let started = ts_any(event, "created_at", "createdAt").unwrap_or(0);
    let window = num_any(
        event,
        &["prediction_window_seconds", "predictionWindowSeconds"],
    );
    let locked = ts_any(event, "locked_at", "lockedAt");
    let locks_at = locked.or_else(|| {
        (window > 0 && started > 0).then(|| started + i64::try_from(window).unwrap_or(0) * 1000)
    });
    let outcomes = event["outcomes"].as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|outcome| {
                let top_predictors =
                    outcome["top_predictors"]
                        .as_array()
                        .map_or_else(Vec::new, |predictors| {
                            predictors
                                .iter()
                                .map(|predictor| TopPredictor {
                                    display_name: predictor["user_display_name"]
                                        .as_str()
                                        .unwrap_or_default()
                                        .to_owned(),
                                    points: predictor["points"].as_u64().unwrap_or(0),
                                    points_won: predictor["result"]["points_won"].as_u64(),
                                })
                                .collect()
                        });
                Some(PredictionOutcomeView {
                    id: outcome["id"].as_str()?.to_owned(),
                    title: outcome["title"].as_str().unwrap_or_default().to_owned(),
                    color: outcome_color(outcome["color"].as_str().unwrap_or_default()),
                    points: num_any(outcome, &["total_points", "totalPoints"]),
                    users: num_any(outcome, &["total_users", "totalUsers"]),
                    top_predictors,
                })
            })
            .collect()
    });
    Some(PredictionView {
        id: event["id"].as_str()?.to_owned(),
        title: event["title"].as_str().unwrap_or_default().to_owned(),
        status: prediction_status(event["status"].as_str().unwrap_or_default()),
        outcomes,
        winning_outcome_id: event["winning_outcome_id"].as_str().map(str::to_owned),
        started_at_ms: started,
        locks_at_ms: locks_at,
        ended_at_ms: ts_any(event, "ended_at", "endedAt"),
        window_seconds: u32::try_from(window).unwrap_or(u32::MAX),
        your_bet: None,
    })
}

/// Builds a prediction view from one GQL snapshot node (`camelCase`),
/// including the snapshot's own-bet (`self.prediction`).
fn prediction_from_gql(node: &sonic_rs::Value) -> Option<PredictionView> {
    use siphon_shared::riffle::PredictionOutcomeView;
    use siphon_shared::riffle::PredictionView;
    use siphon_shared::riffle::TopPredictor;
    use siphon_shared::riffle::YourBet;

    let started = ts_any(node, "created_at", "createdAt").unwrap_or(0);
    let window = num_any(
        node,
        &["prediction_window_seconds", "predictionWindowSeconds"],
    );
    let locked = ts_any(node, "locked_at", "lockedAt");
    let locks_at = locked.or_else(|| {
        (window > 0 && started > 0).then(|| started + i64::try_from(window).unwrap_or(0) * 1000)
    });
    let outcomes = node["outcomes"].as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|outcome| {
                let top_predictors =
                    outcome["topPredictors"]
                        .as_array()
                        .map_or_else(Vec::new, |predictors| {
                            predictors
                                .iter()
                                .map(|predictor| TopPredictor {
                                    display_name: predictor["user"]["displayName"]
                                        .as_str()
                                        .unwrap_or_default()
                                        .to_owned(),
                                    points: predictor["points"].as_u64().unwrap_or(0),
                                    points_won: predictor["pointsWon"].as_u64(),
                                })
                                .collect()
                        });
                Some(PredictionOutcomeView {
                    id: outcome["id"].as_str()?.to_owned(),
                    title: outcome["title"].as_str().unwrap_or_default().to_owned(),
                    color: outcome_color(outcome["color"].as_str().unwrap_or_default()),
                    points: num_any(outcome, &["total_points", "totalPoints"]),
                    users: num_any(outcome, &["total_users", "totalUsers"]),
                    top_predictors,
                })
            })
            .collect()
    });
    let self_prediction = &node["self"]["prediction"];
    let your_bet = if self_prediction.is_null() {
        None
    } else {
        let result = &self_prediction["result"];
        Some(YourBet {
            outcome_id: self_prediction["outcome"]["id"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            points: self_prediction["points"].as_u64().unwrap_or(0),
            points_won: self_prediction["pointsWon"].as_u64(),
            result: result
                .as_str()
                .map(str::to_owned)
                .or_else(|| result["type"].as_str().map(str::to_owned)),
        })
    };
    Some(PredictionView {
        id: node["id"].as_str()?.to_owned(),
        title: node["title"].as_str().unwrap_or_default().to_owned(),
        status: prediction_status(node["status"].as_str().unwrap_or_default()),
        outcomes,
        winning_outcome_id: node["winningOutcome"]["id"].as_str().map(str::to_owned),
        started_at_ms: started,
        locks_at_ms: locks_at,
        ended_at_ms: ts_any(node, "ended_at", "endedAt"),
        window_seconds: u32::try_from(window).unwrap_or(u32::MAX),
        your_bet,
    })
}

/// Builds a poll view from any of the spellings the polls topic uses.
/// Display-only in v1 (no join snapshot exists for polls).
fn poll_from_value(value: &sonic_rs::Value) -> Option<PollView> {
    use siphon_shared::riffle::PollChoiceView;
    use siphon_shared::riffle::PollView;

    let choices = value["choices"].as_array()?;
    let choices: Vec<PollChoiceView> = choices
        .iter()
        .filter_map(|choice| {
            let id = choice["id"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| choice["id"].as_i64().map(|n| n.to_string()))?;
            Some(PollChoiceView {
                id,
                title: choice["title"].as_str().unwrap_or_default().to_owned(),
                votes_total: num_any(choice, &["total_votes", "totalVotes", "votes"]),
                votes_bits: num_any(choice, &["votes_bits", "votesBits", "bit_votes"]),
                votes_channel_points: num_any(
                    choice,
                    &[
                        "votes_channel_points",
                        "votesChannelPoints",
                        "channel_points_votes",
                    ],
                ),
                voters: num_any(choice, &["voters", "total_voters", "totalVoters"]),
            })
        })
        .collect();
    let summed: u64 = choices.iter().map(|choice| choice.votes_total).sum();
    let total = num_any(value, &["total_votes", "totalVotes"]);
    Some(PollView {
        id: value["id"].as_str()?.to_owned(),
        title: value["title"].as_str().unwrap_or_default().to_owned(),
        status: value["status"]
            .as_str()
            .or_else(|| value["state"].as_str())
            .unwrap_or_default()
            .to_owned(),
        choices,
        total_votes: if total > 0 { total } else { summed },
        started_at_ms: ts_any(value, "started_at", "startedAt")
            .or_else(|| ts_any(value, "created_at", "createdAt"))
            .unwrap_or(0),
        ended_at_ms: ts_any(value, "ended_at", "endedAt"),
        duration_seconds: u32::try_from(num_any(
            value,
            &["duration_seconds", "durationSeconds", "duration"],
        ))
        .unwrap_or(u32::MAX),
        multi_choice: value["multi_choice"].as_bool().unwrap_or(false)
            || value["multiChoice"].as_bool().unwrap_or(false),
    })
}

/// The prediction snapshot fields, asked for both lists.
const PREDICTION_FIELDS: &str = "id title status predictionWindowSeconds createdAt lockedAt endedAt winningOutcome { id } outcomes { id title color totalPoints totalUsers topPredictors { points pointsWon predictedAt user { id displayName } outcome { id } } } self { prediction { id points pointsWon result predictedAt outcome { id } isResultAcknowledged } }";

/// Fetches the channel's active (else locked) prediction: the join
/// snapshot, whose `self.prediction` is the own-bet snapshot too.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn fetch_prediction_snapshot(
    client: &crate::http::Client,
    auth: Option<&ChatGqlAuth>,
    channel: u64,
) -> Option<Box<PredictionView>> {
    let query = format!(
        "query PredictionSnapshot($id: ID!) {{ channel(id: $id) {{ activePredictionEvents {{ {PREDICTION_FIELDS} }} lockedPredictionEvents {{ {PREDICTION_FIELDS} }} }} }}"
    );
    let body = sonic_rs::json!({
        "operationName": "PredictionSnapshot",
        "variables": { "id": channel.to_string() },
        "query": query,
    });
    let (status, value) = post_chat_gql(client, auth, &body).await.ok()?;
    if status != 200 {
        tracing::info!(target: "chat", "prediction snapshot for {channel} returned {status}");
        return None;
    }
    let channel_value = &value["data"]["channel"];
    let node = channel_value["activePredictionEvents"]
        .as_array()
        .and_then(|list| list.first())
        .or_else(|| {
            channel_value["lockedPredictionEvents"]
                .as_array()
                .and_then(|list| list.first())
        })?;
    prediction_from_gql(node).map(Box::new)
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
    fn a_hermes_pin_payload_builds_the_card() {
        // The shape captured live on pooshy1k (2026-12-15).
        let data: sonic_rs::Value = sonic_rs::from_str(
            r##"{"id":"5e8a453c-285f-4a84-a152-142e35bb8e28",
                "pinned_by":{"id":"112206400","login":"ozeniken","display_name":"ozeniken"},
                "message":{"id":"033d267c-203a-4345-8c31-2f14271814a4",
                  "sender":{"id":"237719657","login":"fossabot","display_name":"Fossabot",
                    "badges":[{"id":"moderator","version":"1"}],"chat_color":"#1976D2"},
                  "content":{"text":"Check Out Pooshy's Spotify - https://open.spotify.com/artist/7J3hNDwvWAxyRFp4AMagf7",
                    "fragments":[{"text":"Check Out Pooshy's Spotify - "},{"text":"https://open.spotify.com/artist/7J3hNDwvWAxyRFp4AMagf7","link":{"host":"open.spotify.com"}}]},
                  "type":"MOD","starts_at":1797320086,"updated_at":1797320086,"ends_at":1797321286,"sent_at":1797320047}}"##,
        )
        .expect("fixture");
        let pinned = pinned_from_hermes(&data, 906_639_435).expect("pin");
        assert_eq!(pinned.pin_id, "5e8a453c-285f-4a84-a152-142e35bb8e28");
        assert_eq!(pinned.message.id, "033d267c-203a-4345-8c31-2f14271814a4");
        assert_eq!(pinned.message.sender.login, "fossabot");
        assert!(pinned.message.sender.is_mod());
        assert_eq!(pinned.pinned_by_login, "ozeniken");
        // Hermes timestamps are seconds; the protocol carries ms.
        assert_eq!(pinned.starts_at_ms, 1_797_320_086_000);
        assert_eq!(pinned.ends_at_ms, Some(1_797_321_286_000));
    }

    #[test]
    fn snapshot_badges_decode_their_base64_set() {
        let value: sonic_rs::Value =
            sonic_rs::from_str(r#"[{"id":"cGFydG5lcjsxOw==","version":"1"}]"#).expect("fixture");
        let badges = snapshot_badges(&value);
        assert_eq!(
            badges,
            [ChatBadge {
                set: "partner".to_owned(),
                version: "1".to_owned()
            }]
        );
    }

    #[test]
    fn fragment_ranges_find_emote_fragments_in_order() {
        let content: sonic_rs::Value = sonic_rs::from_str(
            r#"{"text":"a Kappa b PogU c","fragments":[{"text":"a "},{"text":"Kappa","emote":{"id":"25"}},{"text":" b "},{"text":"PogU","emoteId":"303"}]}"#,
        )
        .expect("fixture");
        assert_eq!(
            fragment_twitch_ranges(&content),
            [(2, 7, "25".to_owned()), (10, 14, "303".to_owned())]
        );
    }

    #[test]
    fn a_hermes_prediction_event_builds_the_card() {
        // Trimmed from the live capture on pooshy1k (2026-12-15), LOCKED.
        let event: sonic_rs::Value = sonic_rs::from_str(
            r#"{"id":"5215da76-edfc-4051-9873-35634bc62a84","channel_id":"906639435",
              "created_at":"2026-12-15T07:30:42.036186233Z","locked_at":"2026-12-15T07:35:42.163060805Z",
              "ended_at":null,"winning_outcome_id":null,"prediction_window_seconds":300,
              "status":"LOCKED","title":"test 2",
              "outcomes":[
                {"id":"8ead6df5-12c6-4fdd-ad3e-d1b6c1f66406","color":"BLUE","title":"yes","total_points":10,"total_users":1,
                 "top_predictors":[{"points":10,"result":{"type":"REFUND","points_won":null,"is_acknowledged":false},"user_display_name":"snyozeniken"}]},
                {"id":"918f3c03-0c2a-4d44-b0ae-d175c244201c","color":"PINK","title":"no","total_points":0,"total_users":0,"top_predictors":[]}
              ]}"#,
        )
        .expect("fixture");
        let view = prediction_from_hermes(&event).expect("prediction");
        assert_eq!(view.title, "test 2");
        assert_eq!(view.status, siphon_shared::riffle::PredictionStatus::Locked);
        assert_eq!(view.outcomes.len(), 2);
        assert_eq!(
            view.outcomes[0].color,
            siphon_shared::riffle::OutcomeColor::Blue
        );
        assert_eq!(view.outcomes[0].points, 10);
        assert_eq!(view.outcomes[0].top_predictors.len(), 1);
        assert_eq!(
            view.outcomes[0].top_predictors[0].display_name,
            "snyozeniken"
        );
        assert!(view.locks_at_ms.is_some());
        assert!(view.your_bet.is_none(), "the user topic owns that merge");
    }

    #[test]
    fn a_poll_payload_builds_display_only() {
        let poll: sonic_rs::Value = sonic_rs::from_str(
            r#"{"id":"p1","title":"this or that","status":"ACTIVE","duration_seconds":60,"multi_choice":false,
              "choices":[{"id":"c1","title":"this","total_votes":7,"votes_bits":2,"votes_channel_points":5,"voters":4},
                          {"id":"c2","title":"that","total_votes":3,"votes_bits":0,"votes_channel_points":3,"voters":3}]}"#,
        )
        .expect("fixture");
        let view = poll_from_value(&poll).expect("poll");
        assert_eq!(view.choices.len(), 2);
        assert_eq!(view.total_votes, 10);
        assert_eq!(view.choices[0].votes_channel_points, 5);
    }

    #[test]
    fn usernotice_sender_comes_from_the_login_tag() {
        // Real USERNOTICE lines are prefixed by `tmi.twitch.tv` and name the
        // sender only in the `login` tag.
        let line = irc::parse_line(
            "@login=mocksub;display-name=MockSub;user-id=777;badges=subscriber/12;msg-id=sub :tmi.twitch.tv USERNOTICE #room :thanks",
        )
        .expect("line");
        let sender = App::irc_sender(&line);
        assert_eq!(sender.login, "mocksub");
        assert_eq!(sender.display_name, "MockSub");
        assert_eq!(sender.id, 777);
        assert!(sender.is_subscriber());
    }

    #[test]
    fn room_modes_default_to_off() {
        let room = Room::new(ChatRoomStatus::Joining);
        assert_eq!(room.modes, RoomModes::default());
        assert!(room.ring.is_empty());
    }
}
