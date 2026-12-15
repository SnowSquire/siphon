//! Live chat smoke test, ignored by default: it needs the network, a
//! signed-in TV token at `~/.twitch-tv-token.json` (the probe token from
//! the device-flow session, chat:read is enough to read), and yugi2x live
//! (its chat is heavy with 7TV emotes, which is the point).
//!
//! Spawns the real daemon with a temp config following yugi2x, joins its
//! IRC room through the daemon's own chat subsystem, and asserts messages
//! — with resolved emote segments — flow over Riffle.
//!
//! Run: `cargo test -p daemon --test live_chat -- --ignored --nocapture`

use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use futures_util::FutureExt as _;
use siphon_shared::riffle::ChatSegment;
use siphon_shared::riffle::Client;
use siphon_shared::riffle::ClientEvent;
use siphon_shared::riffle::Request;
use siphon_shared::riffle::Update;
use sonic_rs::JsonValueTrait as _;

const APP_ID: &str = "com.iken.siphon.debug";
const YUGI2X: u64 = 936_171_791;

/// The probe token from `~/.twitch-tv-token.json`: `(access, refresh)`.
fn probe_token() -> Option<(String, String)> {
    let home = std::env::var_os("HOME")?;
    let path = std::path::PathBuf::from(home).join(".twitch-tv-token.json");
    let bytes = std::fs::read(path).ok()?;
    let value: sonic_rs::Value = sonic_rs::from_slice(&bytes).ok()?;
    Some((
        value["access_token"].as_str()?.to_owned(),
        value["refresh_token"].as_str()?.to_owned(),
    ))
}

struct DaemonGuard(Child);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "live: needs network, ~/.twitch-tv-token.json, and yugi2x live"]
fn live_yugi2x_chat_flows() {
    compio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(async {
            let Some((access, refresh)) = probe_token() else {
                println!("skip: no ~/.twitch-tv-token.json");
                return;
            };
            let root = std::env::temp_dir().join(format!(
                "siphon-live-chat-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            ));
            let config_dir = root.join("config");
            let state_dir = root.join("state");
            let data_dir = root.join("data");
            let runtime_dir = root.join("runtime");
            for dir in [&config_dir, &state_dir, &data_dir] {
                std::fs::create_dir_all(dir.join(APP_ID)).expect("temp dirs");
            }
            std::fs::create_dir_all(&runtime_dir).expect("runtime dir");
            let config = sonic_rs::json!({
                "version": 8,
                "channels": [{ "login": "yugi2x", "id": YUGI2X, "displayName": "Yugi2x", "record": false }],
                "account": { "login": "snyozeniken", "userId": 1_514_327_423 },
            });
            std::fs::write(
                config_dir.join(APP_ID).join("config.json"),
                sonic_rs::to_vec(&config).expect("config json"),
            )
            .expect("write config");
            let auth = sonic_rs::json!({
                "version": 2,
                "protection": "none",
                "token": "",
                "tvRefresh": refresh,
                "tvAccess": access,
            });
            std::fs::write(
                state_dir.join(APP_ID).join("auth.json"),
                sonic_rs::to_vec(&auth).expect("auth json"),
            )
            .expect("write auth");

            let endpoint = runtime_dir
                .join(format!("siphon-{APP_ID}.sock"))
                .to_string_lossy()
                .into_owned();
            let daemon = DaemonGuard(
                Command::new(env!("CARGO_BIN_EXE_siphon-daemon"))
                    .arg("daemon")
                    .env("XDG_CONFIG_HOME", &config_dir)
                    .env("XDG_STATE_HOME", &state_dir)
                    .env("XDG_DATA_HOME", &data_dir)
                    .env("XDG_RUNTIME_DIR", &runtime_dir)
                    .stdout(Stdio::null())
                    .stderr(Stdio::from(
                        std::fs::File::create(root.join("daemon-stderr.log")).expect("stderr file"),
                    ))
                    .spawn()
                    .expect("spawn daemon"),
            );

            // Wait for the admin socket, then connect and ask for the room.
            let listen_deadline = Instant::now() + Duration::from_secs(30);
            while !siphon_shared::riffle::endpoint::probe(&endpoint) {
                assert!(
                    Instant::now() < listen_deadline,
                    "daemon never listened at {endpoint}"
                );
                compio::time::sleep(Duration::from_millis(200)).await;
            }
            let connect = Client::connect(&endpoint, "live-chat-test").fuse();
            let connect_timeout = compio::time::sleep(Duration::from_secs(30)).fuse();
            futures_util::pin_mut!(connect, connect_timeout);
            let (client, _snapshot) = futures_util::select! {
                result = connect => result.expect("riffle connect"),
                () = connect_timeout => panic!("riffle connect timed out"),
            };
            client
                .send(Request::ChatSetRooms(vec![YUGI2X]))
                .expect("send ChatSetRooms");

            let mut messages = 0usize;
            let mut updates_seen = 0usize;
            let mut room_states = 0usize;
            let mut emotes_seen = false;
            let mut printed = 0usize;
            let deadline = Instant::now() + Duration::from_secs(90);
            while Instant::now() < deadline && !(messages >= 10 && emotes_seen) {
                let stderr = std::fs::read_to_string(root.join("daemon-stderr.log"))
                    .unwrap_or_default();
                let tail: String = stderr
                    .chars()
                    .skip(stderr.chars().count().saturating_sub(2000))
                    .collect();
                assert!(
                    siphon_shared::riffle::endpoint::probe(&endpoint),
                    "daemon died mid-test; stderr tail:\n{tail}"
                );
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(5));
                let recv = client.events().recv().fuse();
                let sleep = compio::time::sleep(remaining).fuse();
                futures_util::pin_mut!(recv, sleep);
                let event = futures_util::select! {
                    event = recv => match event {
                        Ok(event) => event,
                        Err(_) => break,
                    },
                    // A slice expiry just re-checks the deadline and the
                    // daemon's liveness; only the deadline ends the loop.
                    () = sleep => continue,
                };
                if let ClientEvent::Update(update) = &event {
                    updates_seen += 1;
                    if matches!(&**update, Update::ChatRoomState { .. }) {
                        room_states += 1;
                    }
                }
                if let ClientEvent::Update(update) = event
                    && let Update::ChatMessage(message) = *update
                    && message.channel == YUGI2X
                {
                    messages += 1;
                    let has_emote = message
                        .segments
                        .iter()
                        .any(|segment| matches!(segment, ChatSegment::Emote { .. }));
                    emotes_seen |= has_emote;
                    if printed < 5 {
                        println!(
                            "chat[{}] {}: {} [{} segments, emote={has_emote}]",
                            message.sender.display_name,
                            message.sender.login,
                            message.text.chars().take(80).collect::<String>(),
                            message.segments.len()
                        );
                        printed += 1;
                    }
                }
            }
            drop(daemon);
            println!("live chat: {messages} messages, emote segment seen: {emotes_seen}");
            println!(
                "updates: {updates_seen} total, {room_states} room states; daemon logs kept at {}",
                root.display()
            );
            if messages > 0 {
                let _ = std::fs::remove_dir_all(&root);
            }
            assert!(
                messages >= 8,
                "expected live chat messages, got {messages} ({updates_seen} updates, {room_states} room states)"
            );
            assert!(
                emotes_seen,
                "no resolved emote segment in {messages} messages (7TV set load or image fetch failed?)"
            );
        });
}
