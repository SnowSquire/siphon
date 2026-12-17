//! Channel points and watch streaks: the daemon-side credit loop.
//!
//! Design and measured constants live in `notes/points-and-drops.md`.
//! In short: Twitch credits at most two channels at once, a
//! `minute-watched` Spade heartbeat per credited channel (≥55 s apart,
//! slots held 60 s) is the whole earning mechanism for points and
//! streaks, and confirmation is always an authoritative read
//! (`BatchGetWatchStreaks`, `ChannelPointsContext`, Hermes pushes) —
//! never the transport's `204`. Everything here is gated on the TV
//! login (`tv_access` + account); signed out, the loop never runs and
//! the daemon behaves exactly as it did before this module existed.
//!
//! The 20 s cycle lives on the app loop like the baseline: state on
//! `App`, work as jobs, deadlines from the tick. Persisted state
//! (attempts, claimed ids, device id) rides the daemon config;
//! everything else here is runtime-only and rebuilds from reads.

use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write as _;
use std::num::NonZeroU64;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::StreakAttempt;
use siphon_shared::riffle::Update;
use sonic_rs::JsonContainerTrait as _;
use sonic_rs::JsonValueTrait as _;
use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::app::JobDone;
use crate::constants;
use crate::http::Client;
use crate::utils::Generation;

/// The `SmartTV` user agent measured working with the TV client: playback
/// tokens and points calls ride the user-bound TV identity.
pub const TV_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 7.1; Smart Box C1) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/108.0.0.0 Safari/537.36";
const SLOT_GATE_MS: i64 = 55_000;
const SLOT_HOLD_MS: i64 = 60_000;
const ROUND_EVENTS: u32 = 15;
const ROUND_REST_MS: i64 = 30 * 60 * 1_000;
const MAX_ROUNDS: u32 = 3;
const EXHAUSTED_REST_MS: i64 = 24 * 60 * 60 * 1_000;
const STREAK_READ_MS: i64 = 5 * 60 * 1_000;
const CONFIRM_READ_MS: i64 = 45_000;
const CONFIRM_AFTER_MS: i64 = 10 * 60 * 1_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// `ChannelPointsContext` persisted hash (measured working; the catalog
/// in twitch-gql-queries carries a newer one).
const CONTEXT_HASH: &str = "374314de591e69925fce3ddc2bcf085796f56ebb8cad67a0daa3165c03adc345";
/// `ClaimCommunityPoints` persisted hash from the queries catalog.
const CLAIM_HASH: &str = "n02c99afdf4fc97c7c0cba964124bf6b0af229395f1f6d1feed05b3d0";

/// One credited slot: when the channel last heartbeat and when the
/// reservation lapses (60 s of quiet frees it for another channel).
#[derive(Debug, Clone, Copy)]
struct Slot {
    last_event_ms: i64,
    expires_ms: i64,
}

/// One channel's last streak-list row, as Twitch reported it.
#[derive(Debug, Clone, Copy)]
pub struct StreakRow {
    pub value: u32,
    pub suspended: bool,
    pub achieved_at_ms: i64,
}

/// Runtime watchpoints state (the persisted half lives in
/// `Config.watchpoints`): balance, the last streak reads, credited
/// slots, farm stickiness and in-flight dedupe sets.
pub struct Watchpoints {
    balance: Option<u64>,
    rows: HashMap<u64, StreakRow>,
    due: HashSet<u64>,
    slots: HashMap<u64, Slot>,
    farm_order: Vec<u64>,
    claim_channels: HashSet<u64>,
    claim_in_flight: HashSet<String>,
    context_in_flight: HashSet<u64>,
    session_id: Option<u128>,
    last_streak_read_ms: i64,
    next_cycle: Instant,
}

impl Default for Watchpoints {
    fn default() -> Self {
        Self {
            balance: None,
            rows: HashMap::new(),
            due: HashSet::new(),
            slots: HashMap::new(),
            farm_order: Vec::new(),
            claim_channels: HashSet::new(),
            claim_in_flight: HashSet::new(),
            context_in_flight: HashSet::new(),
            session_id: None,
            last_streak_read_ms: 0,
            next_cycle: Instant::now() + Duration::from_secs(20),
        }
    }
}

impl Watchpoints {
    /// The account balance as last read or pushed.
    #[must_use]
    pub const fn balance(&self) -> Option<u64> {
        self.balance
    }

    /// When the next cycle is due, for the loop's deadline computation.
    #[must_use]
    pub const fn next_cycle(&self) -> Instant {
        self.next_cycle
    }
}

/// One streak-list row as parsed from `BatchGetWatchStreaks`.
#[derive(Debug, Clone)]
pub struct StreakListRow {
    pub channel_id: u64,
    pub value: u32,
    pub suspended: bool,
    pub achieved_at_ms: i64,
}

/// Both streak-list reads from one job: every streak, and the subset
/// Twitch says needs progress today.
#[derive(Debug, Clone)]
pub struct StreaksData {
    pub all: Vec<StreakListRow>,
    pub needs_progress: Vec<StreakListRow>,
}

/// `ChannelPointsContext` for one channel: the balance and the bonus
/// claim waiting on it, if any.
#[derive(Debug, Clone)]
pub struct PointsContext {
    pub balance: u64,
    pub claim_id: Option<String>,
}

/// A settled bonus claim.
#[derive(Debug, Clone)]
pub struct ClaimOutcome {
    pub earned: u64,
    pub current: u64,
}

/// The slot gate: may another heartbeat go out on this channel yet?
fn slot_gate_open(last_event_ms: Option<i64>, now_ms: i64) -> bool {
    last_event_ms.is_none_or(|last| now_ms.saturating_sub(last) >= SLOT_GATE_MS)
}

/// Picks at most two credited channels by precedence: due streaks
/// (already ordered by the caller), then genuine pipelines, then farm
/// fillers — each list in its own priority order, first arrival wins.
fn pick_credited(due: &[u64], genuine: &[u64], farm: &[u64]) -> Vec<u64> {
    let mut picked: Vec<u64> = Vec::with_capacity(2);
    for candidate in due.iter().chain(genuine).chain(farm) {
        if picked.len() >= 2 {
            break;
        }
        if !picked.contains(candidate) {
            picked.push(*candidate);
        }
    }
    picked
}

/// What a streak-list read does to one live attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settle {
    /// Twitch's count moved past ours: the streak counted.
    Achieved,
    /// The row is suspended: the attempt is dead.
    Dead,
    /// A newer stamp than the one we settled against: restart counting.
    Restarted,
    Keep,
}

fn settle(attempt: &StreakAttempt, row: &StreakRow) -> Settle {
    if row.suspended {
        Settle::Dead
    } else if row.value > attempt.last_value {
        Settle::Achieved
    } else if row.achieved_at_ms > 0
        && attempt
            .last_achieved_ms
            .is_none_or(|last| row.achieved_at_ms > last)
    {
        Settle::Restarted
    } else {
        Settle::Keep
    }
}

/// Records one heartbeat on an attempt, advancing the round/rest
/// machine. Returns false while the channel is resting (the caller
/// never farms a resting channel; this is the guard, not the policy).
fn record_event(attempt: &mut StreakAttempt, broadcast_id: u64, now_ms: i64) -> bool {
    if attempt
        .broadcast_id
        .is_some_and(|live| live != broadcast_id)
    {
        // A new broadcast restarts the attempt from scratch.
        attempt.broadcast_id = Some(broadcast_id);
        attempt.events_in_round = 0;
        attempt.round = 0;
        attempt.rest_until_ms = None;
    }
    if attempt.rest_until_ms.is_some_and(|until| now_ms < until) {
        return false;
    }
    attempt.broadcast_id = Some(broadcast_id);
    attempt.events_in_round += 1;
    attempt.last_event_ms = Some(now_ms);
    if attempt.events_in_round >= ROUND_EVENTS {
        attempt.events_in_round = 0;
        attempt.round += 1;
        attempt.rest_until_ms = Some(
            now_ms
                + if attempt.round >= MAX_ROUNDS {
                    EXHAUSTED_REST_MS
                } else {
                    ROUND_REST_MS
                },
        );
    }
    true
}

/// One authed GQL POST for watchpoints: TV client id, the TV access
/// token, the stable device id and a per-install session id. Returns
/// `(status, json)`; transport failures are strings. No body or header
/// here ever carries a secret worth echoing into an error.
pub async fn post_authed(
    client: &Client,
    access_token: &str,
    device_id: u128,
    session_id: u128,
    body: &Value,
) -> Result<(u16, Value), String> {
    let authorization = format!("OAuth {access_token}");
    let device_header = format!("{device_id:032x}");
    let session_header = format!("{session_id:032x}");
    let headers: [(&str, &str); 5] = [
        ("Client-Id", constants::TV_CLIENT_ID),
        ("Authorization", authorization.as_str()),
        ("X-Device-Id", &device_header),
        ("User-Agent", TV_USER_AGENT),
        ("Client-Session-Id", &session_header),
    ];
    let bytes = sonic_rs::to_vec(body).map_err(|error| error.to_string())?;
    let mut response = crate::http::timeout(
        REQUEST_TIMEOUT,
        client.post(
            constants::gql_endpoint(),
            "application/json",
            &bytes,
            &headers,
        ),
    )
    .await
    .map_err(|_| "points request timed out".to_owned())?
    .map_err(|error| error.to_string())?;
    let status = response.status.as_u16();
    let raw = crate::http::timeout(
        REQUEST_TIMEOUT,
        response.body.read_to_end(constants::MAX_JSON),
    )
    .await
    .map_err(|_| "points response timed out".to_owned())?
    .map_err(|error| error.to_string())?;
    Ok((
        status,
        sonic_rs::from_slice::<Value>(&raw).unwrap_or_default(),
    ))
}

fn as_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn num_field(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        let field = &value[*key];
        field
            .as_u64()
            .or_else(|| field.as_str().and_then(|text| text.parse().ok()))
    })
}

fn str_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| value[*key].as_str())
}

fn parse_streak_rows(rows: &Value) -> Vec<StreakListRow> {
    let Some(rows) = rows.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            // The id lives on the nested channel object in the
            // BatchGetWatchStreaks shape; flat fields win when present.
            let channel_id = num_field(row, &["channel_id", "channelId"])
                .filter(|id| *id != 0)
                .or_else(|| num_field(&row["channel"], &["id"]))?;
            Some(StreakListRow {
                channel_id,
                value: as_u32(num_field(row, &["value"]).unwrap_or_default()),
                suspended: row["isSuspended"].as_bool().unwrap_or(false)
                    || row["state"].as_str() == Some("SUSPENDED"),
                achieved_at_ms: row["achievedAt"]
                    .as_str()
                    .and_then(crate::time::parse_iso_ms)
                    .unwrap_or(0),
            })
        })
        .collect()
}

/// Reads both streak lists (the heartbeat loop's authoritative input).
async fn fetch_streaks(
    client: &Client,
    access: &str,
    device_id: u128,
    session_id: u128,
) -> Result<StreaksData, String> {
    let mut lists = Vec::with_capacity(2);
    for filter in ["ALL", "NEEDS_PROGRESS"] {
        let body = json!({
            "operationName": "BatchGetWatchStreaks",
            "variables": { "filter": filter },
            "query": "query BatchGetWatchStreaks($filter: WatchStreakFilter) { batchGetWatchStreaks(filter: $filter) { channel { id owner { login } stream { id createdAt } } value achievedAt isSuspended state expiresAt } }",
        });
        let (status, value) = post_authed(client, access, device_id, session_id, &body).await?;
        if status != 200 {
            return Err(format!("streak read returned {status}"));
        }
        lists.push(parse_streak_rows(&value["data"]["batchGetWatchStreaks"]));
    }
    let mut lists = lists.into_iter();
    Ok(StreaksData {
        all: lists.next().unwrap_or_default(),
        needs_progress: lists.next().unwrap_or_default(),
    })
}

/// The fields one `minute-watched` event needs, snapshotted off the
/// channel row at spawn time (the job never borrows app state).
struct HeartbeatInput {
    channel_id: NonZeroU64,
    login: String,
    broadcast_id: NonZeroU64,
    game: String,
    game_id: Option<NonZeroU64>,
    user_id: Option<NonZeroU64>,
}

/// Sends one Spade `minute-watched` heartbeat and reports the status
/// code Twitch answered with. The code proves nothing about credit —
/// confirmation is always a later authoritative read.
async fn send_minute_watched(
    client: &Client,
    access: &str,
    device_id: u128,
    session_id: u128,
    event: &HeartbeatInput,
) -> Result<u16, String> {
    let payload = json!([{
        "event": "minute-watched",
        "properties": {
            "broadcast_id": event.broadcast_id.get().to_string(),
            "channel_id": event.channel_id.get().to_string(),
            "channel": event.login,
            "client_time": crate::time::now_iso(),
            "game": event.game,
            "game_id": event.game_id.map_or_else(String::new, |id| id.get().to_string()),
            "hidden": false,
            "is_live": true,
            "live": true,
            "logged_in": true,
            "minutes_logged": 1,
            "muted": false,
            "player": "site",
            "user_id": event.user_id.map_or_else(String::new, |id| id.get().to_string()),
        },
    }]);
    let raw = sonic_rs::to_vec(&payload).map_err(|error| error.to_string())?;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&raw).map_err(|error| error.to_string())?;
    let gzipped = encoder.finish().map_err(|error| error.to_string())?;
    let body = json!({
        "operationName": "SendEvents",
        "variables": {
            "input": {
                "data": crate::utils::base64_encode(&gzipped),
                "repository": "twilight",
                "encoding": "GZIP_B64",
            }
        },
        "query": "mutation SendEvents($input: SendSpadeEventsInput!) { sendSpadeEvents(input: $input) { statusCode } }",
    });
    let (status, value) = post_authed(client, access, device_id, session_id, &body).await?;
    if status != 200 {
        return Err(format!("heartbeat returned {status}"));
    }
    Ok(
        u16::try_from(num_field(&value["data"]["sendSpadeEvents"], &["statusCode"]).unwrap_or(0))
            .unwrap_or(u16::MAX),
    )
}

/// Reads one channel's points context: balance plus any bonus claim
/// waiting on it.
async fn fetch_points_context(
    client: &Client,
    access: &str,
    device_id: u128,
    session_id: u128,
    channel_login: &str,
) -> Result<PointsContext, String> {
    let body = json!({
        "operationName": "ChannelPointsContext",
        "variables": { "channelLogin": channel_login },
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": CONTEXT_HASH } },
    });
    let (status, value) = post_authed(client, access, device_id, session_id, &body).await?;
    if status != 200 {
        return Err(format!("points context returned {status}"));
    }
    let points = &value["data"]["community"]["channel"]["self"]["communityPoints"];
    Ok(PointsContext {
        balance: num_field(points, &["balance"]).unwrap_or_default(),
        claim_id: str_field(&points["availableClaim"], &["id"]).map(str::to_owned),
    })
}

/// Claims one bonus chest by id. The response shape is
/// `{claim {id pointsEarnedTotal} currentPoints error}` — there is no
/// `status` field (a selection asking for one fails validation).
async fn claim_community_points(
    client: &Client,
    access: &str,
    device_id: u128,
    session_id: u128,
    claim_id: &str,
) -> Result<ClaimOutcome, String> {
    let body = json!({
        "operationName": "ClaimCommunityPoints",
        "variables": { "input": { "claimID": claim_id } },
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": CLAIM_HASH } },
    });
    let (status, value) = post_authed(client, access, device_id, session_id, &body).await?;
    if status != 200 {
        return Err(format!("claim returned {status}"));
    }
    let settled = &value["data"]["claimCommunityPoints"];
    if !settled["error"].is_null() {
        return Err("the claim was rejected".to_owned());
    }
    let claim = &settled["claim"];
    let earned = if claim.is_array() {
        claim
            .as_array()
            .and_then(|claims| claims.first())
            .map_or(0, |first| {
                num_field(first, &["pointsEarnedTotal"]).unwrap_or_default()
            })
    } else {
        num_field(claim, &["pointsEarnedTotal"]).unwrap_or_default()
    };
    Ok(ClaimOutcome {
        earned,
        current: num_field(settled, &["currentPoints"]).unwrap_or_default(),
    })
}

impl App {
    /// Whether the credit loop may run: a TV access token in hand and
    /// an account to credit. Signed out, watchpoints is inert.
    const fn watchpoints_ready(&self) -> bool {
        self.login_state.access.is_some() && self.config.account.is_some()
    }

    /// Whether active earning and claiming are enabled on top of a signed-in
    /// account. Reads (streak list, points balance) keep running when off.
    const fn watchpoints_active(&self) -> bool {
        self.config.watchpoints_active && self.watchpoints_ready()
    }

    /// Applies the active-earning switch: turning it off drops the slot and
    /// attempt bookkeeping and updates the standing rows immediately.
    pub(crate) fn set_watchpoints_active(&mut self, on: bool) {
        self.config.watchpoints_active = on;
        if !on {
            self.watchpoints.slots.clear();
            self.watchpoints.farm_order.clear();
            self.config.watchpoints.attempts.clear();
            self.sync_all_points();
        }
    }

    /// The stable per-install device id, generated (and queued for
    /// saving) on first use after a config that predates one.
    pub(crate) fn ensure_device_id(&mut self) -> u128 {
        if self.config.device_id.is_none() {
            self.config.device_id = Some(crate::config::generate_device_id());
            self.queue_save();
        }
        let device_id = self.config.device_id.unwrap_or_default();
        if device_id != 0 {
            self.registry.set_device_id(device_id);
        }
        device_id
    }

    /// The per-install client session id, generated on first use.
    pub(crate) fn ensure_session_id(&mut self) -> u128 {
        if self.watchpoints.session_id.is_none() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            self.watchpoints.session_id = Some(nanos);
        }
        self.watchpoints.session_id.unwrap_or_default()
    }

    /// Credentials snapshot for one job: access token, device id and
    /// session id, cloned off the app so the job owns them.
    fn authed_parts(&mut self) -> Option<(String, u128, u128)> {
        if !self.watchpoints_ready() {
            return None;
        }
        let access = self.login_state.access.clone()?;
        let device_id = self.ensure_device_id();
        let session_id = self.ensure_session_id();
        Some((access, device_id, session_id))
    }

    /// The 20 s credit cycle, driven from the loop tick. Reads streaks
    /// on their cadence, recomputes credited slots by precedence
    /// (due > genuine > farm), and heartbeats whatever holds a slot
    /// whose gate is open, recording streak events as it goes.
    pub(crate) fn watchpoints_tick(&mut self) {
        if !self.watchpoints_ready() {
            return;
        }
        let now = Instant::now();
        if now < self.watchpoints.next_cycle {
            return;
        }
        self.watchpoints.next_cycle = now + Duration::from_secs(20);
        let now_ms = crate::time::now_ms();

        // Streak-list cadence: 5 min ordinary, 45 s while an attempt is
        // awaiting confirmation (events sent, channel since gone quiet).
        let active = self.watchpoints_active();
        let awaiting = active
            && self.config.watchpoints.attempts.iter().any(|attempt| {
                attempt.events_in_round > 0
                    && attempt
                        .last_event_ms
                        .is_some_and(|last| now_ms.saturating_sub(last) >= CONFIRM_AFTER_MS)
            });
        let read_interval = if awaiting {
            CONFIRM_READ_MS
        } else {
            STREAK_READ_MS
        };
        if now_ms.saturating_sub(self.watchpoints.last_streak_read_ms) >= read_interval {
            self.watchpoints.last_streak_read_ms = now_ms;
            self.spawn_streaks_fetch();
        }
        if !active {
            return;
        }

        // Expire slots, then pick credited channels by precedence.
        self.watchpoints
            .slots
            .retain(|_, slot| slot.expires_ms > now_ms);
        let desired = self.pick_credited();
        self.watchpoints
            .slots
            .retain(|channel, _| desired.contains(channel));
        // Farm stickiness: keep holders in the order they were picked,
        // drop channels that left, append new farm picks in config order.
        let genuine = self.genuine_channels();
        let farm_order = &mut self.watchpoints.farm_order;
        farm_order.retain(|channel| desired.contains(channel));
        for channel in &desired {
            if !farm_order.contains(channel)
                && !self.watchpoints.due.contains(channel)
                && !genuine.contains(channel)
            {
                farm_order.push(*channel);
            }
        }

        // Snapshot heartbeat inputs off the rows, then mutate state and
        // spawn. Recording the event at spawn is the local count the
        // design settles attempts against later authoritative reads.
        let account_id = self
            .config
            .account
            .as_ref()
            .and_then(|account| NonZeroU64::new(account.user_id));
        let mut heartbeats: Vec<HeartbeatInput> = Vec::new();
        let mut attempts_changed = false;
        for channel_id in &desired {
            let slot_last = self
                .watchpoints
                .slots
                .get(channel_id)
                .map(|slot| slot.last_event_ms);
            if !slot_gate_open(slot_last, now_ms) {
                continue;
            }
            let Some(detail) = self.channels_state.by_id.get(channel_id) else {
                continue;
            };
            let (Some(broadcast_id), true) = (detail.stream_id, detail.live) else {
                continue;
            };
            let Some(channel) = NonZeroU64::new(*channel_id) else {
                continue;
            };
            heartbeats.push(HeartbeatInput {
                channel_id: channel,
                login: detail.login.clone(),
                broadcast_id,
                game: detail
                    .game
                    .as_ref()
                    .map_or_else(String::new, |game| game.name.clone()),
                game_id: detail
                    .game
                    .as_ref()
                    .and_then(|game| NonZeroU64::new(game.id)),
                user_id: account_id,
            });
            self.watchpoints.slots.insert(
                *channel_id,
                Slot {
                    last_event_ms: now_ms,
                    expires_ms: now_ms + SLOT_HOLD_MS,
                },
            );
            if self.watchpoints.due.contains(channel_id)
                && self.record_streak_event(*channel_id, broadcast_id.get(), now_ms)
            {
                attempts_changed = true;
            }
        }
        if attempts_changed {
            self.queue_save();
        }
        for event in &heartbeats {
            self.spawn_heartbeat(event);
        }
        self.sync_all_points();
    }

    /// Due channels, best first: attempts in flight before mere due-ness,
    /// then highest confirmed streak, then config order.
    fn due_order(&self) -> Vec<u64> {
        let order: HashMap<u64, usize> = self
            .config
            .channels
            .iter()
            .enumerate()
            .map(|(index, channel)| (channel.id, index))
            .collect();
        let live = |id: u64| {
            self.channels_state
                .by_id
                .get(&id)
                .is_some_and(|detail| detail.live && detail.stream_id.is_some())
        };
        let mut due: Vec<u64> = self
            .watchpoints
            .due
            .iter()
            .copied()
            .filter(|id| live(*id))
            .collect();
        due.sort_by_key(|id| {
            let attempted = self
                .config
                .watchpoints
                .attempts
                .iter()
                .any(|attempt| attempt.channel_id == *id);
            let value = self.watchpoints.rows.get(id).map_or(0, |row| row.value);
            (
                !attempted,
                std::cmp::Reverse(value),
                order.get(id).copied().unwrap_or(usize::MAX),
            )
        });
        due
    }

    /// Channels with a live pipeline right now (watching or recording
    /// through Siphon), in registry order.
    fn genuine_channels(&self) -> Vec<u64> {
        let mut genuine: Vec<u64> = Vec::new();
        for pipeline in self.registry.views() {
            let channel = pipeline.key.channel;
            if !genuine.contains(&channel) {
                genuine.push(channel);
            }
        }
        genuine
    }

    /// The credited set for this cycle: due first, genuine next, farm
    /// fillers (sticky holders, then config order) last — at most two,
    /// because Twitch credits two channels at most.
    fn pick_credited(&self) -> Vec<u64> {
        let due = self.due_order();
        let genuine: Vec<u64> = self
            .genuine_channels()
            .into_iter()
            .filter(|id| {
                self.channels_state
                    .by_id
                    .get(id)
                    .is_some_and(|detail| detail.live && detail.stream_id.is_some())
            })
            .collect();
        let mut farm: Vec<u64> = self
            .watchpoints
            .farm_order
            .iter()
            .copied()
            .filter(|id| {
                self.channels_state
                    .by_id
                    .get(id)
                    .is_some_and(|detail| detail.live && detail.stream_id.is_some())
            })
            .collect();
        for channel in &self.config.channels {
            let live = self
                .channels_state
                .by_id
                .get(&channel.id)
                .is_some_and(|detail| detail.live && detail.stream_id.is_some());
            if live && !farm.contains(&channel.id) {
                farm.push(channel.id);
            }
        }
        pick_credited(&due, &genuine, &farm)
    }

    /// Records one heartbeat on a channel's attempt (creating it on
    /// first sight). True when the persisted attempt actually changed.
    fn record_streak_event(&mut self, channel_id: u64, broadcast_id: u64, now_ms: i64) -> bool {
        let attempts = &mut self.config.watchpoints.attempts;
        let Some(attempt) = attempts
            .iter_mut()
            .find(|attempt| attempt.channel_id == channel_id)
        else {
            attempts.push(StreakAttempt {
                channel_id,
                broadcast_id: Some(broadcast_id),
                events_in_round: 1,
                last_event_ms: Some(now_ms),
                ..StreakAttempt::default()
            });
            return true;
        };
        record_event(attempt, broadcast_id, now_ms)
    }

    fn spawn_streaks_fetch(&mut self) {
        let Some((access, device_id, session_id)) = self.authed_parts() else {
            return;
        };
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result = fetch_streaks(&client, &access, device_id, session_id).await;
            JobDone::StreaksFetched(result)
        });
    }

    fn spawn_heartbeat(&mut self, event: &HeartbeatInput) {
        let Some((access, device_id, session_id)) = self.authed_parts() else {
            return;
        };
        let client = Rc::clone(&self.client);
        let input = HeartbeatInput {
            channel_id: event.channel_id,
            login: event.login.clone(),
            broadcast_id: event.broadcast_id,
            game: event.game.clone(),
            game_id: event.game_id,
            user_id: event.user_id,
        };
        self.spawn_job(async move {
            let ok = send_minute_watched(&client, &access, device_id, session_id, &input)
                .await
                .inspect_err(|error| {
                    tracing::info!(
                        target: "watchpoints",
                        "heartbeat for {} failed: {error}",
                        input.login
                    );
                })
                .is_ok();
            JobDone::HeartbeatDone(input.channel_id.get(), ok)
        });
    }

    /// Applies a streak-list read: refreshes rows and due-ness, settles
    /// attempts against the stamps (achieved/dead/restarted), persists
    /// any attempt change, and re-syncs the rows.
    pub(crate) fn on_streaks_fetched(&mut self, result: Result<StreaksData, String>) {
        let data = match result {
            Ok(data) => data,
            Err(error) => {
                // Reads failing settle nothing — attempts keep counting
                // locally and never expire on a timer (see the design).
                tracing::info!(target: "watchpoints", "streak read failed: {error}");
                return;
            }
        };
        self.watchpoints.due = data
            .needs_progress
            .iter()
            .map(|row| row.channel_id)
            .collect();
        for row in data.all.iter().chain(&data.needs_progress) {
            self.watchpoints.rows.insert(
                row.channel_id,
                StreakRow {
                    value: row.value,
                    suspended: row.suspended,
                    achieved_at_ms: row.achieved_at_ms,
                },
            );
        }
        let logins: HashMap<u64, String> = self
            .channels_state
            .by_id
            .iter()
            .map(|(id, detail)| (*id, detail.login.clone()))
            .collect();
        let mut attempts_changed = false;
        let mut settled: Vec<u64> = Vec::new();
        let mut achieved_logins: Vec<String> = Vec::new();
        for attempt in &mut self.config.watchpoints.attempts {
            let Some(row) = self.watchpoints.rows.get(&attempt.channel_id).copied() else {
                continue;
            };
            match settle(attempt, &row) {
                Settle::Achieved => {
                    settled.push(attempt.channel_id);
                    achieved_logins.push(
                        logins
                            .get(&attempt.channel_id)
                            .cloned()
                            .unwrap_or_else(|| attempt.channel_id.to_string()),
                    );
                }
                Settle::Dead => settled.push(attempt.channel_id),
                Settle::Restarted => {
                    attempt.last_value = row.value;
                    attempt.last_achieved_ms = Some(row.achieved_at_ms);
                    attempt.events_in_round = 0;
                    attempt.round = 0;
                    attempt.rest_until_ms = None;
                    attempt.broadcast_id = None;
                    attempts_changed = true;
                }
                Settle::Keep => {}
            }
        }
        if !settled.is_empty() {
            self.config
                .watchpoints
                .attempts
                .retain(|attempt| !settled.contains(&attempt.channel_id));
            attempts_changed = true;
        }
        if attempts_changed {
            self.queue_save();
        }
        for login in achieved_logins {
            self.bus.log(
                LogLevel::Info,
                "watchpoints",
                format!("watch streak counted on {login}"),
            );
        }
        self.sync_all_points();
    }

    /// Sends one `ChannelPointsContext` catch-up for a channel (stream-up
    /// and baseline drive these; the in-flight set dedupes bursts).
    pub(crate) fn spawn_points_context(&mut self, channel_id: u64) {
        if !self.watchpoints_ready() || !self.watchpoints.context_in_flight.insert(channel_id) {
            return;
        }
        let Some(login) = self
            .channels_state
            .by_id
            .get(&channel_id)
            .map(|detail| detail.login.clone())
        else {
            self.watchpoints.context_in_flight.remove(&channel_id);
            return;
        };
        let Some((access, device_id, session_id)) = self.authed_parts() else {
            self.watchpoints.context_in_flight.remove(&channel_id);
            return;
        };
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result =
                fetch_points_context(&client, &access, device_id, session_id, &login).await;
            JobDone::PointsContextFetched(channel_id, result)
        });
    }

    /// Applies a context read: balance moves publish, an available claim
    /// enqueues its claim job, and the row re-syncs.
    pub(crate) fn on_points_context_fetched(
        &mut self,
        channel_id: u64,
        result: Result<PointsContext, String>,
    ) {
        self.watchpoints.context_in_flight.remove(&channel_id);
        let context = match result {
            Ok(context) => context,
            Err(error) => {
                tracing::info!(
                    target: "watchpoints",
                    "points context for channel {channel_id} failed: {error}"
                );
                return;
            }
        };
        self.set_balance(context.balance);
        match &context.claim_id {
            Some(claim_id) => {
                self.watchpoints.claim_channels.insert(channel_id);
                self.enqueue_claim(channel_id, Some(claim_id.clone()));
            }
            None => {
                self.watchpoints.claim_channels.remove(&channel_id);
            }
        }
        self.sync_points_detail(channel_id);
    }

    /// Claims a bonus chest now (by id when known; a context catch-up
    /// resolves the id when not). Idempotent: the persisted claimed set
    /// and the in-flight set both refuse a second claim on the same id.
    pub(crate) fn enqueue_claim(&mut self, channel_id: u64, claim_id: Option<String>) {
        if !self.watchpoints_active() {
            return;
        }
        let Some(claim_id) = claim_id else {
            self.spawn_points_context(channel_id);
            return;
        };
        if self.config.watchpoints.claimed.contains(&claim_id)
            || !self.watchpoints.claim_in_flight.insert(claim_id.clone())
        {
            return;
        }
        let Some((access, device_id, session_id)) = self.authed_parts() else {
            self.watchpoints.claim_in_flight.remove(&claim_id);
            return;
        };
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let result =
                claim_community_points(&client, &access, device_id, session_id, &claim_id).await;
            JobDone::ClaimFinished(channel_id, Some(claim_id), result)
        });
    }

    /// Applies a claim outcome: balance moves publish, the claim id is
    /// persisted redeemed, and the outcome logs where the user can see it.
    pub(crate) fn on_claim_finished(
        &mut self,
        channel_id: u64,
        claim_id: Option<String>,
        result: Result<ClaimOutcome, String>,
    ) {
        if let Some(claim_id) = &claim_id {
            self.watchpoints.claim_in_flight.remove(claim_id);
        }
        let login = self
            .channels_state
            .by_id
            .get(&channel_id)
            .map_or_else(|| channel_id.to_string(), |detail| detail.login.clone());
        match result {
            Ok(outcome) => {
                self.set_balance(outcome.current);
                if let Some(claim_id) = claim_id {
                    let claimed = &mut self.config.watchpoints.claimed;
                    if !claimed.contains(&claim_id) {
                        claimed.push(claim_id);
                        if claimed.len() > 512 {
                            claimed.drain(..claimed.len() - 512);
                        }
                    }
                    self.queue_save();
                }
                self.watchpoints.claim_channels.remove(&channel_id);
                self.bus.log(
                    LogLevel::Info,
                    "watchpoints",
                    format!("claimed +{} points on {login}", outcome.earned),
                );
            }
            Err(error) => {
                self.bus.log(
                    LogLevel::Error,
                    "watchpoints",
                    format!("claim on {login} failed: {error}"),
                );
            }
        }
        self.sync_points_detail(channel_id);
    }

    /// A `community-points-user-v1` push: points-earned is ledger and
    /// slot evidence (a `WATCH_STREAK` reason confirms the attempt at
    /// once), points-spent moves the balance when it carries one, and
    /// claim-available enqueues the claim.
    pub(crate) fn on_points_notification(&mut self, pubsub: &Value) {
        let kind = str_field(pubsub, &["type"]).unwrap_or_default();
        let channel_id = num_field(pubsub, &["channel_id", "channelId", "channelID"])
            .or_else(|| num_field(&pubsub["channel"], &["id"]));
        match kind {
            "points-earned" => {
                if let Some(balance) = num_field(pubsub, &["balance", "currentPoints"]) {
                    self.set_balance(balance);
                }
                let reason =
                    str_field(pubsub, &["reason", "eventType", "event_type"]).unwrap_or_default();
                if reason.contains("WATCH_STREAK") {
                    if let Some(channel_id) = channel_id {
                        self.confirm_attempt(channel_id, "points-earned push");
                    }
                } else if let Some(channel_id) = channel_id
                    && self.config.watchpoints_active
                {
                    // Slot evidence: the channel is being credited, so
                    // hold its slot from the push rather than the send.
                    let now_ms = crate::time::now_ms();
                    self.watchpoints.slots.insert(
                        channel_id,
                        Slot {
                            last_event_ms: now_ms,
                            expires_ms: now_ms + SLOT_HOLD_MS,
                        },
                    );
                    self.sync_points_detail(channel_id);
                }
            }
            "claim-available" => {
                let claim_id = str_field(pubsub, &["claim_id", "claimId", "id"])
                    .or_else(|| str_field(&pubsub["claim"], &["id"]))
                    .map(str::to_owned);
                if let Some(channel_id) = channel_id {
                    self.watchpoints.claim_channels.insert(channel_id);
                    self.enqueue_claim(channel_id, claim_id);
                    self.sync_points_detail(channel_id);
                } else {
                    // No channel named: a context catch-up on every
                    // live channel finds the waiting claim.
                    let live: Vec<u64> = self
                        .channels_state
                        .by_id
                        .iter()
                        .filter(|(_, detail)| detail.live)
                        .map(|(id, _)| *id)
                        .collect();
                    for channel_id in live {
                        self.spawn_points_context(channel_id);
                    }
                }
            }
            _ => {}
        }
    }

    /// A `viewer-milestones` push: the streak list updating live.
    /// `achieved` confirms the attempt immediately; `streak-recovered`
    /// after a break records the same row.
    pub(crate) fn on_milestones_notification(&mut self, pubsub: &Value) {
        let event_type = str_field(pubsub, &["event_type", "eventType"]).unwrap_or_default();
        let Some(channel_id) = num_field(pubsub, &["channel_id", "channelId", "channelID"]) else {
            return;
        };
        let value = as_u32(
            num_field(pubsub, &["watch_streak_value", "watchStreakValue", "value"])
                .unwrap_or_default(),
        );
        let now_ms = crate::time::now_ms();
        self.watchpoints.rows.insert(
            channel_id,
            StreakRow {
                value,
                suspended: false,
                achieved_at_ms: now_ms,
            },
        );
        if event_type.contains("achieved") || event_type.contains("recovered") {
            self.confirm_attempt(channel_id, "viewer-milestones push");
        }
        self.sync_points_detail(channel_id);
    }

    /// Settles one channel's attempt as counted: drops it, persists,
    /// logs, and re-syncs the row. Shared by both push confirmations.
    fn confirm_attempt(&mut self, channel_id: u64, source: &str) {
        let before = self.config.watchpoints.attempts.len();
        self.config
            .watchpoints
            .attempts
            .retain(|attempt| attempt.channel_id != channel_id);
        if self.config.watchpoints.attempts.len() != before {
            self.queue_save();
            let login = self
                .channels_state
                .by_id
                .get(&channel_id)
                .map_or_else(|| channel_id.to_string(), |detail| detail.login.clone());
            self.bus.log(
                LogLevel::Info,
                "watchpoints",
                format!("watch streak counted on {login} ({source})"),
            );
        }
        self.sync_points_detail(channel_id);
    }

    fn set_balance(&mut self, balance: u64) {
        if self.watchpoints.balance != Some(balance) {
            self.watchpoints.balance = Some(balance);
            self.bus.publish(Update::PointsBalance(Some(balance)));
        }
    }

    /// Recomputes one channel's points standing onto its detail row and
    /// publishes the upsert when anything actually changed.
    pub(crate) fn sync_points_detail(&mut self, channel_id: u64) {
        let row = self.watchpoints.rows.get(&channel_id);
        let streak = row.map(|row| row.value);
        let due = self.watchpoints.due.contains(&channel_id);
        let credited = self.watchpoints.slots.contains_key(&channel_id);
        let claim = self.watchpoints.claim_channels.contains(&channel_id);
        let config = self.channel_config(channel_id);
        let Some(detail) = self.channels_state.by_id.get_mut(&channel_id) else {
            return;
        };
        if detail.points_streak == streak
            && detail.points_due == due
            && detail.points_credited == credited
            && detail.points_claim == claim
        {
            return;
        }
        detail.points_streak = streak;
        detail.points_due = due;
        detail.points_credited = credited;
        detail.points_claim = claim;
        let view = detail.view(config.as_ref());
        self.bus.publish(Update::ChannelUpsert(Box::new(view)));
    }

    fn sync_all_points(&mut self) {
        let ids: Vec<u64> = self.config.channels.iter().map(|c| c.id).collect();
        for channel_id in ids {
            self.sync_points_detail(channel_id);
        }
    }

    /// Registers the two OAuth topics for the signed-in account (once,
    /// under fresh handles). Subscribing waits for `authenticateResponse`
    /// ok — `subscribe_oauth_pending` on that path — because the server
    /// rejects OAuth topics before authentication.
    pub(crate) fn ensure_oauth_subs(&mut self) {
        let Some(user_id) = self.config.account.as_ref().map(|a| a.user_id) else {
            return;
        };
        for topic in [
            crate::hermes::Topic::CommunityPointsUser(user_id),
            crate::hermes::Topic::ViewerMilestones(user_id),
        ] {
            if !self.hermes_state.sub_ids.contains_key(&topic) {
                self.hermes_state.sub_ids.insert(
                    topic,
                    crate::hermes::SubEntry {
                        sub_id: self.rng.nano_id(),
                        attempt: Generation::default(),
                        state: crate::hermes::SubState::Pending,
                    },
                );
            }
        }
    }

    /// Sends the registered OAuth subscriptions that have not been sent
    /// on this session yet (auth gate opened).
    pub(crate) async fn subscribe_oauth_pending(&mut self) {
        let Some(user_id) = self.config.account.as_ref().map(|a| a.user_id) else {
            return;
        };
        let pairs: Vec<(crate::utils::NanoId, crate::hermes::Topic)> = self
            .hermes_state
            .sub_ids
            .iter()
            .filter(|(topic, entry)| {
                entry.attempt == Generation::default()
                    && matches!(
                        topic,
                        crate::hermes::Topic::CommunityPointsUser(id)
                            | crate::hermes::Topic::ViewerMilestones(id)
                            if *id == user_id
                    )
            })
            .map(|(topic, entry)| (entry.sub_id, *topic))
            .collect();
        self.subscribe(&pairs).await;
    }

    /// Drops one account's OAuth subscriptions (logout/revoke): the
    /// topics name that user, and keeping them would resubscribe
    /// another account's feeds after the next login.
    pub(crate) fn drop_oauth_subs(&mut self) {
        self.hermes_state.sub_ids.retain(|topic, _| {
            !matches!(
                topic,
                crate::hermes::Topic::CommunityPointsUser(_)
                    | crate::hermes::Topic::ViewerMilestones(_)
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(events_in_round: u32, round: u32) -> StreakAttempt {
        StreakAttempt {
            channel_id: 7,
            broadcast_id: Some(99),
            events_in_round,
            round,
            ..StreakAttempt::default()
        }
    }

    #[test]
    fn the_slot_gate_waits_for_the_full_window() {
        assert!(slot_gate_open(None, 1_000_000));
        assert!(!slot_gate_open(
            Some(1_000_000),
            1_000_000 + SLOT_GATE_MS - 1
        ));
        assert!(slot_gate_open(Some(1_000_000), 1_000_000 + SLOT_GATE_MS));
    }

    #[test]
    fn credited_picks_prefer_due_then_genuine_then_farm() {
        // Due preempts a genuine holder; farm only fills what is left.
        assert_eq!(pick_credited(&[3], &[1, 2], &[4, 5]), vec![3, 1]);
        assert_eq!(pick_credited(&[], &[1, 2], &[3]), vec![1, 2]);
        assert_eq!(pick_credited(&[], &[], &[4, 5, 6]), vec![4, 5]);
        // A channel in several lists is credited once, at its best rank.
        assert_eq!(pick_credited(&[2], &[2, 1], &[2, 3]), vec![2, 1]);
    }

    #[test]
    fn events_advance_rounds_then_rest_then_exhaust() {
        let mut att = attempt(0, 0);
        for i in 1..ROUND_EVENTS {
            assert!(record_event(&mut att, 99, i64::from(i) * 60_000));
            assert_eq!(att.events_in_round, i);
            assert_eq!(att.round, 0);
        }
        assert!(record_event(&mut att, 99, 15 * 60_000));
        assert_eq!(att.events_in_round, 0);
        assert_eq!(att.round, 1);
        assert_eq!(att.rest_until_ms, Some(15 * 60_000 + ROUND_REST_MS));
        // Resting: events refused until the rest lapses.
        let resting_until = att.rest_until_ms.expect("resting");
        assert!(!record_event(&mut att, 99, resting_until - 1));
        // Three completed rounds exhaust the broadcast (24 h rest).
        att.events_in_round = ROUND_EVENTS - 1;
        att.round = 2;
        att.rest_until_ms = None;
        assert!(record_event(&mut att, 99, 10_000_000));
        assert_eq!(att.round, MAX_ROUNDS);
        assert_eq!(att.rest_until_ms, Some(10_000_000 + EXHAUSTED_REST_MS));
    }

    #[test]
    fn a_new_broadcast_restarts_the_attempt() {
        let mut att = attempt(9, 1);
        att.rest_until_ms = Some(i64::MAX);
        assert!(record_event(&mut att, 100, 5_000_000));
        assert_eq!(att.broadcast_id, Some(100));
        assert_eq!(att.events_in_round, 1);
        assert_eq!(att.round, 0);
        assert_eq!(att.rest_until_ms, None);
    }

    #[test]
    fn settlement_follows_the_stamps() {
        let row = |value, achieved_at_ms, suspended| StreakRow {
            value,
            suspended,
            achieved_at_ms,
        };
        let att = StreakAttempt {
            last_value: 3,
            last_achieved_ms: Some(1_000),
            ..attempt(4, 0)
        };
        assert_eq!(settle(&att, &row(4, 2_000, false)), Settle::Achieved);
        assert_eq!(settle(&att, &row(3, 2_000, false)), Settle::Restarted);
        assert_eq!(settle(&att, &row(3, 1_000, false)), Settle::Keep);
        assert_eq!(settle(&att, &row(4, 2_000, true)), Settle::Dead);
    }
}
