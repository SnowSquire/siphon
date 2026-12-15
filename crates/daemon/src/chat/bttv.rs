//! `BetterTTV` live emote updates (`wss://sockets.betterttv.net/ws`) wire
//! types and pure parsers. The socket lifecycle lives in `chat.rs` beside
//! the 7TV `EventAPI` socket.
//!
//! BTTV only announces channel emote changes; the docs say the events miss
//! some edits, so a channel event triggers a refetch of that channel's BTTV
//! set through the same disk-cached loader a room join uses.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::time::Instant;

use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use super::emote;
use super::emote::EmoteDef;
use crate::http::ws::WsStream;
use crate::utils::Generation;

pub const SOCKET_URL: &str = "wss://sockets.betterttv.net/ws";

pub fn url() -> String {
    std::env::var("SIPHON_BTTV_EVENT_URL").unwrap_or_else(|_| SOCKET_URL.to_owned())
}

/// One parsed server frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// An emote was added, updated or removed in this Twitch channel.
    ChannelChanged(u64),
    /// A user's BTTV features were announced: personal emotes keyed by code.
    UserLookup {
        channel: Option<u64>,
        twitch_id: u64,
        emotes: HashMap<String, EmoteDef>,
    },
    Other,
}

/// Parses one JSON text frame from the BTTV socket.
#[must_use]
pub fn parse_frame(text: &str) -> Option<Frame> {
    let value: Value = sonic_rs::from_str(text).ok()?;
    let name = value["name"].as_str()?;
    if name == "lookup_user" {
        let data = &value["data"];
        let twitch_id = data["providerId"]
            .as_str()
            .and_then(|id| id.parse::<u64>().ok())
            .or_else(|| data["providerId"].as_u64())?;
        let channel = data["channel"]
            .as_str()
            .and_then(|channel| channel.strip_prefix("twitch:"))
            .and_then(|channel| channel.parse::<u64>().ok());
        let emotes = emote::parse_bttv_list(&data["emotes"]);
        return Some(Frame::UserLookup {
            channel,
            twitch_id,
            emotes,
        });
    }
    if !matches!(name, "emote_create" | "emote_update" | "emote_delete") {
        return Some(Frame::Other);
    }
    let channel = value["data"]["channel"].as_str()?;
    let channel = channel.strip_prefix("twitch:")?.parse::<u64>().ok()?;
    Some(Frame::ChannelChanged(channel))
}

#[must_use]
pub fn join_frame(channel: u64) -> String {
    sonic_rs::to_string(&json!({
        "name": "join_channel",
        "data": { "name": format!("twitch:{channel}") },
    }))
    .unwrap_or_default()
}

/// Asks BTTV to announce one user's features (including personal emotes) to
/// everyone in `channel`; the server answers with `lookup_user`.
#[must_use]
pub fn broadcast_frame(channel: u64, twitch_id: u64) -> String {
    sonic_rs::to_string(&json!({
        "name": "broadcast_me",
        "data": {
            "provider": "twitch",
            "providerId": twitch_id.to_string(),
            "channel": format!("twitch:{channel}"),
        },
    }))
    .unwrap_or_default()
}

#[must_use]
pub fn part_frame(channel: u64) -> String {
    sonic_rs::to_string(&json!({
        "name": "part_channel",
        "data": { "name": format!("twitch:{channel}") },
    }))
    .unwrap_or_default()
}

pub enum Socket {
    Down {
        retry_at: Instant,
        attempt: u32,
    },
    Connecting {
        generation: Generation,
        attempt: u32,
    },
    Open(Box<Open>),
}

impl Socket {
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
}

pub struct Open {
    pub socket: WsStream,
    pub attempt: u32,
    pub joined: HashSet<u64>,
}

pub struct ChatBttv {
    pub socket: Socket,
    pub epoch: Generation,
    /// Channel set refetches in flight.
    pub loading: HashSet<u64>,
    /// A further event arrived while that channel was fetching.
    pub pending: HashSet<u64>,
    /// Queued `(channel, twitch user)` announcements waiting for the
    /// server's one-per-five-seconds `broadcast_me` budget.
    pub lookup_queue: VecDeque<(u64, u64)>,
    /// Users already announced (or queued) recently, bounded FIFO.
    pub lookup_known: HashSet<u64>,
    lookup_order: VecDeque<u64>,
    pub last_broadcast: Option<Instant>,
}

impl ChatBttv {
    /// The server accepts one `broadcast_me` per connection every 5 s and
    /// silently drops extras; keep a small margin.
    pub const BROADCAST_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5_100);
    pub const MAX_KNOWN: usize = 2_048;
    /// Queue and known-user caps so a busy wall cannot grow them unbounded.
    pub const MAX_QUEUE: usize = 256;

    #[must_use]
    pub fn new() -> Self {
        Self {
            socket: Socket::Down {
                retry_at: Instant::now(),
                attempt: 0,
            },
            epoch: Generation::default(),
            loading: HashSet::new(),
            pending: HashSet::new(),
            lookup_queue: VecDeque::new(),
            lookup_known: HashSet::new(),
            lookup_order: VecDeque::new(),
            last_broadcast: None,
        }
    }

    /// Queues a user announcement if this user has not been looked up yet.
    pub fn request_lookup(&mut self, channel: u64, twitch_id: u64) {
        if twitch_id == 0
            || self.lookup_known.contains(&twitch_id)
            || self.lookup_queue.len() >= Self::MAX_QUEUE
        {
            return;
        }
        self.lookup_known.insert(twitch_id);
        self.lookup_order.push_back(twitch_id);
        while self.lookup_order.len() > Self::MAX_KNOWN {
            if let Some(old) = self.lookup_order.pop_front() {
                self.lookup_known.remove(&old);
            }
        }
        self.lookup_queue.push_back((channel, twitch_id));
    }

    /// Clears the announcement history (sign-out/sign-in): personal emotes
    /// are re-discovered for the new session.
    pub fn reset_lookups(&mut self) {
        self.lookup_queue.clear();
        self.lookup_known.clear();
        self.lookup_order.clear();
        self.last_broadcast = None;
    }
}

/// Outcome of one BTTV socket connect attempt.
pub struct ConnectOutcome {
    pub socket: Option<WsStream>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_channel_emote_events() {
        for name in ["emote_create", "emote_update", "emote_delete"] {
            let frame = parse_frame(&format!(
                r#"{{"name":"{name}","data":{{"channel":"twitch:936171791","emote":{{"id":"x","code":"y"}}}}}}"#
            ));
            assert_eq!(frame, Some(Frame::ChannelChanged(936_171_791)));
        }
        let lookup = parse_frame(
            r#"{"name":"lookup_user","data":{"name":"vasp","providerId":"38974721",
                "channel":"twitch:91067577","pro":true,"emotes":[
                    {"id":"61f013ba06fd6a9f5be219f3","code":"COPIUM",
                     "imageType":"png","animated":false}
                ]}}"#,
        )
        .expect("lookup frame");
        let Frame::UserLookup {
            channel,
            twitch_id,
            emotes,
        } = lookup
        else {
            panic!("expected lookup_user, got {lookup:?}");
        };
        assert_eq!(channel, Some(91_067_577));
        assert_eq!(twitch_id, 38_974_721);
        assert_eq!(
            emotes["COPIUM"].url,
            "https://cdn.betterttv.net/emote/61f013ba06fd6a9f5be219f3/2x.webp"
        );
        assert_eq!(
            parse_frame(r#"{"name":"lookup_user","data":{"providerId":"1","channel":"twitch:2"}}"#)
                .map(|frame| matches!(frame, Frame::UserLookup { .. })),
            Some(true)
        );
        assert_eq!(
            parse_frame(r#"{"name":"user_update","data":{"providerId":"1"}}"#),
            Some(Frame::Other)
        );
        assert_eq!(
            parse_frame(r#"{"name":"emote_create","data":{"channel":"kick:1"}}"#),
            None
        );
    }

    #[test]
    fn join_and_part_frames_match_the_wire_shape() {
        let frame: Value = sonic_rs::from_str(&join_frame(42)).expect("json");
        assert_eq!(frame["name"].as_str(), Some("join_channel"));
        assert_eq!(frame["data"]["name"].as_str(), Some("twitch:42"));
        let frame: Value = sonic_rs::from_str(&part_frame(42)).expect("json");
        assert_eq!(frame["name"].as_str(), Some("part_channel"));
        assert_eq!(frame["data"]["name"].as_str(), Some("twitch:42"));

        let frame: Value = sonic_rs::from_str(&broadcast_frame(42, 99)).expect("json");
        assert_eq!(frame["name"].as_str(), Some("broadcast_me"));
        assert_eq!(frame["data"]["provider"].as_str(), Some("twitch"));
        assert_eq!(frame["data"]["providerId"].as_str(), Some("99"));
        assert_eq!(frame["data"]["channel"].as_str(), Some("twitch:42"));
    }
}
