//! 7TV `EventAPI` (`wss://events.7tv.io/v3`) wire types and pure parsers.
//!
//! The socket lifecycle and dispatch handling live in `chat.rs` beside the
//! IRC socket; this module owns the protocol shapes: opcodes, subscription
//! frames, and the dispatches chat cares about (`emote_set.update` for live
//! channel/personal emote changes, `entitlement.create/delete` for chatters'
//! personal emote sets).

use std::collections::HashSet;
use std::time::Duration;
use std::time::Instant;

use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use crate::http::ws::WsStream;
use crate::utils::Generation;

/// 7TV's public `EventAPI` WebSocket. `SIPHON_7TV_EVENT_URL` overrides it in
/// dev, like the other endpoint overrides.
pub const EVENT_API_URL: &str = "wss://events.7tv.io/v3";

pub fn url() -> String {
    std::env::var("SIPHON_7TV_EVENT_URL").unwrap_or_else(|_| EVENT_API_URL.to_owned())
}

/// How long the socket may take to send its HELLO after connecting.
pub const EVENTS_WELCOME_TIMEOUT: Duration = Duration::from_secs(10);
/// Before HELLO names the real interval, use this heartbeat assumption.
pub const EVENTS_DEFAULT_HEARTBEAT: Duration = Duration::from_secs(15);

/// One `EventAPI` subscription key; the socket's subscribed set is diffed
/// against the desired set on every maintain pass.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventSub {
    /// `entitlement.*` conditioned on a Twitch channel: chatters' personal
    /// emote entitlements arrive on presence updates.
    Entitlements(u64),
    /// `emote_set.update` by object id: a channel's active 7TV set or a
    /// personal emote set.
    Set(String),
}

impl EventSub {
    fn type_and_condition(&self) -> (&'static str, Value) {
        match self {
            Self::Entitlements(channel) => (
                "entitlement.*",
                json!({
                    "ctx": "channel",
                    "platform": "TWITCH",
                    "id": channel.to_string(),
                }),
            ),
            Self::Set(set_id) => ("emote_set.update", json!({ "object_id": set_id })),
        }
    }

    fn frame(&self, op: u16) -> String {
        let (kind, condition) = self.type_and_condition();
        sonic_rs::to_string(&json!({
            "op": op,
            "d": { "type": kind, "condition": condition },
        }))
        .unwrap_or_default()
    }

    #[must_use]
    pub fn subscribe_frame(&self) -> String {
        self.frame(35)
    }

    #[must_use]
    pub fn unsubscribe_frame(&self) -> String {
        self.frame(36)
    }
}

/// The `EventAPI` socket's state, mirroring `hermes::Hermes` / `ChatSocket`.
pub enum EventsSocket {
    Down {
        retry_at: Instant,
        attempt: u32,
    },
    Connecting {
        generation: Generation,
        attempt: u32,
    },
    Open(Box<EventsOpen>),
}

impl EventsSocket {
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

/// One live `EventAPI` socket.
pub struct EventsOpen {
    pub socket: WsStream,
    pub welcomed: bool,
    pub session_id: Option<String>,
    pub heartbeat: Duration,
    pub last_message: Instant,
    pub attempt: u32,
    pub subscribed: HashSet<EventSub>,
}

/// The 7TV `EventAPI` subsystem state on `ChatState`.
pub struct ChatEvents {
    pub socket: EventsSocket,
    pub epoch: Generation,
    /// Set fetches in flight (REST `/v3/emote-sets/{id}`), by set id.
    pub set_loading: HashSet<String>,
    /// A further update arrived while that set was fetching; fetch once more.
    pub set_pending: HashSet<String>,
}

impl ChatEvents {
    #[must_use]
    pub fn new() -> Self {
        Self {
            socket: EventsSocket::Down {
                retry_at: Instant::now(),
                attempt: 0,
            },
            epoch: Generation::default(),
            set_loading: HashSet::new(),
            set_pending: HashSet::new(),
        }
    }
}

/// Outcome of one `EventAPI` connect attempt.
pub struct EventsConnectOutcome {
    pub socket: Option<WsStream>,
}

/// One parsed server frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Hello {
        heartbeat: Duration,
        session_id: String,
    },
    Heartbeat,
    Reconnect,
    Ack,
    Error(String),
    EndOfStream,
    Dispatch(Dispatch),
    Other,
}

/// The dispatches chat acts on; everything else is ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatch {
    /// `emote_set.update`: refetch that set whole.
    EmoteSetUpdate {
        set_id: String,
    },
    /// `entitlement.create` of kind `EMOTE_SET`.
    EntitlementCreated {
        set_id: String,
        twitch_ids: Vec<u64>,
    },
    /// `entitlement.delete` of kind `EMOTE_SET`.
    EntitlementDeleted {
        set_id: String,
        twitch_ids: Vec<u64>,
    },
    Other(String),
}

/// Parses one JSON text frame from the `EventAPI` socket.
#[must_use]
pub fn parse_frame(text: &str) -> Option<Frame> {
    let value: Value = sonic_rs::from_str(text).ok()?;
    let op = value["op"].as_u64()?;
    let data = &value["d"];
    Some(match op {
        0 => {
            let kind = data["type"].as_str().unwrap_or_default();
            Frame::Dispatch(parse_dispatch(kind, &data["body"]))
        }
        1 => {
            let heartbeat_ms = data["heartbeat_interval"].as_u64().unwrap_or(15_000);
            Frame::Hello {
                heartbeat: Duration::from_millis(heartbeat_ms.max(1_000)),
                session_id: data["session_id"].as_str().unwrap_or_default().to_owned(),
            }
        }
        2 => Frame::Heartbeat,
        4 => Frame::Reconnect,
        5 => Frame::Ack,
        6 => Frame::Error(
            data["message"]
                .as_str()
                .unwrap_or("unspecified EventAPI error")
                .to_owned(),
        ),
        7 => Frame::EndOfStream,
        _ => Frame::Other,
    })
}

/// Parses one dispatch payload (`d.type` + `d.body`).
#[must_use]
pub fn parse_dispatch(kind: &str, body: &Value) -> Dispatch {
    match kind {
        "emote_set.update" => match body["id"].as_str() {
            Some(set_id) if !set_id.is_empty() => Dispatch::EmoteSetUpdate {
                set_id: set_id.to_owned(),
            },
            _ => Dispatch::Other(kind.to_owned()),
        },
        "entitlement.create" | "entitlement.delete" => {
            let object = &body["object"];
            if object["kind"].as_str() != Some("EMOTE_SET") {
                return Dispatch::Other(kind.to_owned());
            }
            let Some(set_id) = object["ref_id"].as_str().filter(|id| !id.is_empty()) else {
                return Dispatch::Other(kind.to_owned());
            };
            let mut twitch_ids: Vec<u64> =
                object["user"]["connections"]
                    .as_array()
                    .map_or_else(Vec::new, |connections| {
                        connections
                            .iter()
                            .filter(|conn| conn["platform"].as_str() == Some("TWITCH"))
                            .filter_map(|conn| {
                                conn["id"]
                                    .as_str()
                                    .and_then(|id| id.parse::<u64>().ok())
                                    .or_else(|| conn["id"].as_u64())
                            })
                            .collect()
                    });
            twitch_ids.sort_unstable();
            twitch_ids.dedup();
            if twitch_ids.is_empty() {
                return Dispatch::Other(kind.to_owned());
            }
            if kind == "entitlement.create" {
                Dispatch::EntitlementCreated {
                    set_id: set_id.to_owned(),
                    twitch_ids,
                }
            } else {
                Dispatch::EntitlementDeleted {
                    set_id: set_id.to_owned(),
                    twitch_ids,
                }
            }
        }
        _ => Dispatch::Other(kind.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hello_and_heartbeat() {
        let hello = parse_frame(
            r#"{"op":1,"d":{"heartbeat_interval":48275,"session_id":"01ABC","subscription_limit":500},"t":1,"s":0}"#,
        )
        .expect("hello");
        assert_eq!(
            hello,
            Frame::Hello {
                heartbeat: Duration::from_millis(48_275),
                session_id: "01ABC".to_owned()
            }
        );
        assert_eq!(
            parse_frame(r#"{"op":2,"d":{"count":0},"t":1,"s":1}"#),
            Some(Frame::Heartbeat)
        );
        assert_eq!(parse_frame(r#"{"op":4}"#), Some(Frame::Reconnect));
        assert_eq!(
            parse_frame(r#"{"op":5,"d":{"command":"SUBSCRIBE"}}"#),
            Some(Frame::Ack)
        );
    }

    #[test]
    fn parses_entitlement_create_for_personal_sets() {
        // Shape from the 7TV EventAPI docs / extension handler: body.object
        // with kind EMOTE_SET, ref_id = personal set id, user connections.
        let frame = parse_frame(
            r#"{"op":0,"d":{"type":"entitlement.create","body":{"object":{
                "id":"01ENT","kind":"EMOTE_SET","ref_id":"01SET",
                "user":{"id":"01USER","connections":[
                    {"platform":"DISCORD","id":"123"},
                    {"platform":"TWITCH","id":"936171791","username":"yugi2x"}
                ]}}}},"t":1,"s":2}"#,
        )
        .expect("frame");
        assert_eq!(
            frame,
            Frame::Dispatch(Dispatch::EntitlementCreated {
                set_id: "01SET".to_owned(),
                twitch_ids: vec![936_171_791],
            })
        );

        let delete = parse_dispatch(
            "entitlement.delete",
            &sonic_rs::from_str(
                r#"{"object":{"kind":"EMOTE_SET","ref_id":"01SET",
                    "user":{"connections":[{"platform":"TWITCH","id":"42"}]}}}"#,
            )
            .expect("json"),
        );
        assert_eq!(
            delete,
            Dispatch::EntitlementDeleted {
                set_id: "01SET".to_owned(),
                twitch_ids: vec![42],
            }
        );

        // Non-EMOTE_SET entitlements (PAINT, BADGE) are ignored.
        let paint = parse_dispatch(
            "entitlement.create",
            &sonic_rs::from_str(
                r#"{"object":{"kind":"PAINT","ref_id":"01PAINT",
                    "user":{"connections":[{"platform":"TWITCH","id":"42"}]}}}"#,
            )
            .expect("json"),
        );
        assert!(matches!(paint, Dispatch::Other(_)));
    }

    #[test]
    fn parses_emote_set_update_by_id() {
        let frame = parse_frame(
            r#"{"op":0,"d":{"type":"emote_set.update","body":{"id":"01SET",
                "pushed":[{"key":"emotes","value":{"id":"E1","name":"x"}}]}},"t":1,"s":3}"#,
        )
        .expect("frame");
        assert_eq!(
            frame,
            Frame::Dispatch(Dispatch::EmoteSetUpdate {
                set_id: "01SET".to_owned(),
            })
        );
    }

    #[test]
    fn subscription_frames_match_the_wire_shape() {
        let sub = EventSub::Entitlements(936_171_791);
        let frame: Value = sonic_rs::from_str(&sub.subscribe_frame()).expect("json");
        assert_eq!(frame["op"].as_u64(), Some(35));
        assert_eq!(frame["d"]["type"].as_str(), Some("entitlement.*"));
        assert_eq!(frame["d"]["condition"]["ctx"].as_str(), Some("channel"));
        assert_eq!(frame["d"]["condition"]["platform"].as_str(), Some("TWITCH"));
        assert_eq!(frame["d"]["condition"]["id"].as_str(), Some("936171791"));

        let set = EventSub::Set("01SET".to_owned());
        let frame: Value = sonic_rs::from_str(&set.unsubscribe_frame()).expect("json");
        assert_eq!(frame["op"].as_u64(), Some(36));
        assert_eq!(frame["d"]["type"].as_str(), Some("emote_set.update"));
        assert_eq!(frame["d"]["condition"]["object_id"].as_str(), Some("01SET"));
    }
}
