//! `BetterTTV` live emote updates (`wss://sockets.betterttv.net/ws`) wire
//! types and pure parsers. The socket lifecycle lives in `chat.rs` beside
//! the 7TV `EventAPI` socket.
//!
//! BTTV only announces channel emote changes; the docs say the events miss
//! some edits, so a channel event triggers a refetch of that channel's BTTV
//! set through the same disk-cached loader a room join uses.

use std::collections::HashSet;
use std::time::Instant;

use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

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
    Other,
}

/// Parses one JSON text frame from the BTTV socket.
#[must_use]
pub fn parse_frame(text: &str) -> Option<Frame> {
    let value: Value = sonic_rs::from_str(text).ok()?;
    let name = value["name"].as_str()?;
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
}

impl ChatBttv {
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
        }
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
        assert_eq!(
            parse_frame(r#"{"name":"lookup_user","data":{"providerId":"1"}}"#),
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
    }
}
