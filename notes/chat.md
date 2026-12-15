# Chat

Status: design only — nothing here is implemented yet (2026-12-15). The Watch
dock already renders the shell (channel pills, points bar, "Chat is not
connected yet.", disabled composer in `crates/ui/src/app.rs`); this note is
the plan to fill it: live messages, replies and threads, pinned messages,
predictions (and polls), and Twitch/7TV/BTTV/FFZ emotes.

## Goal

Chat for the channels on the wall, from the daemon that already holds the
signed-in TV credential:

- read every message in the watched channels' rooms (normal, `/me`,
  announcements, subs/raids and other `USERNOTICE`s, deletions);
- send messages, including replies, from the dock composer;
- show the channel's pinned message card and, for moderators/the
  broadcaster, pin/unpin/re-time it;
- show the live prediction (and, later, poll) card with totals, countdown,
  top predictors, result — and the signed-in user's own bet when known;
- render Twitch emotes (from IRC tag ranges), cheers as plain text for now,
  and third-party emotes from 7TV, BTTV and FFZ, static first-frame in v1.

## Transport decisions

Three transports, each doing what it is good at. No second Hermes socket and
no EventSub socket in v1.

| What | Transport | Why |
|---|---|---|
| Chat messages, replies, deletions, room state | Twitch IRC over WebSocket (`irc-ws.chat.twitch.tv:443`), reusing `http/ws.rs` | One socket joins up to 100 rooms; `PRIVMSG` tags already carry badges, emote ranges, reply/thread parents, shared-chat source and bits. EventSub would mean a REST subscription lifecycle per channel (welcome-window subscribes, revocations, cost accounting) for the same data, and needs the `user:read:chat` scope the TV client may not issue (Phase 0 probe). The normalized message model below keeps an EventSub swap cheap later. |
| Pinned-message and prediction/poll events | Hermes topics on the existing socket | `pinned-chat-updates-v1.<channel>`, `predictions-channel-v1.<channel>` and `polls.<channel>` are public Hermes topics carrying the full pin/prediction/poll objects — no broadcaster token needed to *watch* them. Hermes owns the socket and subscription registry; chat owns interpretation (the established split). |
| Sending (maybe), pin/unpin/re-time, prediction management | Helix REST (`api.twitch.tv/helix/...`) | Pinning has no IRC form: `GET/PUT/PATCH/DELETE /helix/chat/pins` (GA since 2026-05). Helix send (`POST /helix/chat/messages`) returns the sent message id and a structured drop reason, which IRC cannot; whether v1 sends over IRC or Helix is the Phase 0 decision below. |

### Sending: Helix if the probe allows, IRC otherwise

- Helix send needs `user:write:chat` on a user token issued to the client id
  presented; it returns `data[0].message_id` (so own messages can be replied
  to and deduplicated) and `drop_reason` on refusal. It also has the
  send-and-pin form for `/pin <text>`.
- IRC `PRIVMSG` needs `chat:edit`. Twitch never echoes your own `PRIVMSG`
  back (you get `USERSTATE` instead), so an IRC-sent own message has no real
  id: the daemon would publish it under a synthetic `local:<nonce>` id and
  the UI must not offer Reply on it.
- Phase 0 probes both with the TV token and picks. The daemon code path is
  one `send_chat` function either way; the composer and protocol do not
  change.

### Auth and scopes

- `TV_SCOPES` (`constants.rs`) gains `chat:edit` and
  `moderator:manage:chat_messages`. `user:write:chat` joins the list only if
  the Phase 0 probe shows the Switch device endpoint will issue it.
- `auth::validate` currently returns only the `Account`; it must also return
  the granted scopes into `LoginState` (runtime-only, never persisted).
  Feature gates read it: read needs `chat:read` (already granted), send needs
  the send scope, pin actions need `moderator:manage:chat_messages` *and*
  moderator/broadcaster role in that room (from `USERSTATE`).
- Existing stored tokens predate the new scopes. When scopes are missing the
  dock says chat sending/pinning needs a fresh sign-in (the existing
  login-again surfacing), never a silent no-op.
- Signed out, chat does not connect in v1: the dock shows the sign-in prompt.
  (Anonymous `justinf` reads are a possible later stretch, not v1.)

## Daemon design

A new subsystem in the established shape: `App.chat: ChatState`, handlers as
`impl App` blocks in `crates/daemon/src/chat.rs`, completions through the
central `JobDone`. Direct same-turn calls into Hermes/login/gql — no
message passing between subsystems.

```
crates/daemon/src/chat.rs          ChatState, rooms, lifecycle, publish, send/pin dispatch
crates/daemon/src/chat/irc.rs      IRC line parser + tag decoding (pure, unit-tested)
crates/daemon/src/chat/emote.rs    provider structs, set loading/caching, resolution
crates/daemon/src/chat/hermes.rs   pin/prediction/poll payload decoding (or in chat.rs if small)
```

### `ChatState`

```rust
pub struct ChatState {
    socket: ChatSocket,            // Down{retry_at,attempt} | Connecting{generation} | Open{...}
    epoch: Generation,             // superseded connect/IRC jobs are ignored
    rooms: HashMap<u64, Room>,     // by channel id; only desired rooms exist
    conn_rooms: HashMap<usize, HashSet<u64>>,  // per-connection desired sets (slot index)
    send_gate: SendGate,           // 20/30 s global + 1 s/channel spacing (conservative)
    account_login: Option<String>, // NICK, from login_state/config.account
}
```

`ChatSocket::Open` mirrors `hermes::Open`: the `WsStream`, `welcomed` (001
seen), `joined: HashSet<u64>`, last-message instant for liveness. The app
loop arms one more read future beside the Hermes ones (`Event::ChatSocket`),
biased after Hermes; handlers run in the loop turn, so sends are awaited
there like Hermes subscribes. `WsStream::send` cancels the armed read by
design — the same contract Hermes already lives with.

Connect flow: `WsStream::connect(CHAT_URL)` → send `PASS oauth:<tv access>`
then `NICK <login>` (order matters) → `CAP REQ :twitch.tv/commands
twitch.tv/tags` (no membership: `JOIN`/`PART` floods are useless at our
scale and Twitch suppresses them above 1000-user rooms) → on `001` +
`GLOBALUSERSTATE`, `JOIN` every desired room (batched, respecting the
20-joins/10 s limit — desired is the wall, ≤9 per client).

`SIPHON_CHAT_URL` overrides the endpoint in dev builds, exactly like
`SIPHON_HERMES_URL`, so servermock can stand in.

### Rooms and the desired set

- The UI owns the wall; the daemon owns the joins. The UI sends
  `Request::ChatSetRooms { channels }` with **that connection's** desired
  set (its wall members) whenever membership or the snapshot changes.
  Idempotent and self-healing on reconnect.
- The daemon unions `conn_rooms` into the desired set. A room joins on
  0→1 watchers and parts on 1→0. `close_conn` (which becomes `&mut self`)
  drops the slot's set.
- Cap: Twitch allows 100 concurrent rooms per account. The wall caps at 9,
  but the daemon still guards: past 100 the extras stay
  `ChatRoomStatus::Failed("chat room limit")` and it logs.
- A room's login comes from `channels_state.by_id` at join time; rejoins
  after reconnect re-read it (renames then just work).
- Hermes chat topics register on the same 0→1 / 1→0 edges:
  `Topic::PinnedChatUpdates(id)`, `Topic::PredictionsChannel(id)`,
  `Topic::Polls(id)` added to `hermes::Topic` (public, not OAuth-gated),
  registered/unregistered through the existing `sub_ids` /
  `pending_unsubscribes` machinery. `Topic::PredictionsUser(account_id)` is
  OAuth-gated like the points topics and registers on login.
- `drop_channel` (Hermes) and logout both call into chat teardown: part the
  room, drop topics, or full teardown on logout (socket closes, rooms
  clear, statuses publish `SignedOut`).

### Room state

```rust
struct Room {
    status: ChatRoomStatus,        // Joining | Joined | Failed(String) | SignedOut
    ring: VecDeque<String>,        // message ids, oldest first, cap 200
    messages: HashMap<String, ChatMsg>,  // by message id
    room_state: RoomStateView,     // slow/emote-only/followers/sub-only/r9k from ROOMSTATE
    own: OwnState,                 // mod/vip/subscriber from USERSTATE (pin menu gating)
    pinned: Option<PinnedChat>,
    prediction: Option<Prediction>,
    poll: Option<Poll>,
    emotes: RoomEmotes,            // provider sets + load generations (emote.rs)
    emote_gen: Generation,
}
```

`ChatMsg` is the daemon-internal form (raw text + Twitch emote ranges kept
verbatim); `ChatMsg::view(&self, emotes)` builds the protocol
`ChatMessageView` with segments resolved. Keeping the raw form is what lets
a late-arriving emote set re-segment the ring and republish enriched
messages (below).

### IRC handling (`chat/irc.rs`)

One text frame can carry many CRLF-delimited lines (and one line can only
arrive whole — `WsStream` reassembles frames; split on `\r\n`, tolerate
bare `\n`, cap line length). Parser: `@tags` (IRCv3 unescaping: `\:` `\;`
`\s` `\\` `\r` `\n`), `:prefix`, command, params, trailing. Unknown tags and
commands are ignored, never errors.

Commands handled:

- `PING` → `PONG` with the same argument, immediately.
- `PRIVMSG` → build `ChatMsg`; publish `Update::ChatMessage`. `/me` arrives
  as `\x01ACTION …\x01`: strip the wrapper, `kind = Action`, and emote
  ranges are offset past the `\001ACTION ` prefix (per Twitch docs).
- `USERNOTICE` → system/notice rows: `msg-id` (`sub`, `resub`, `subgift`,
  `raid`, `announcement`, `viewermilestone`, `sharedchatnotice`, …) with
  `system-msg` and any trailing custom text; `msg-param-*` kept in a capped
  map. Shared-chat copies carry `source-*` tags.
- `CLEARMSG` (`target-msg-id`) → mark that ring message deleted, republish.
- `CLEARCHAT` (optional trailing user + `target-user-id`, `ban-duration`) →
  room clear, or tombstone that user's messages; republish the room state.
- `ROOMSTATE` → modes into `RoomStateView`, republish room status.
- `USERSTATE` → own role flags for the room (enables the pin menu);
  `GLOBALUSERSTATE` → own emote-set ids (informational in v1).
- `NOTICE` → send failures by `msg-id` (`msg_ratelimit`, `msg_duplicate`,
  `msg_slowmode`, `msg_banned`, `msg_requires_verified_phone_number`, …)
  become `Update::ChatNotice` for the composer plus a log line. Never
  compare message strings, only `msg-id`s.
- `RECONNECT` → reconnect (rejoin desired rooms on the new socket).
- `001`/`366`/`USERSTATE`+`ROOMSTATE` after a `JOIN` mark the room
  `Joined`; the ordering is not guaranteed, so any of them counts.

`PRIVMSG` tags read: `id`, `user-id`, `display-name`, `color`, `badges`,
`badge-info`, `emotes` (ranges), `bits`, `first-msg`, `returning-chatter`,
`mod`, `subscriber`, `vip`, `turbo`, `user-type`, `room-id` (sanity-check
against the room), `tmi-sent-ts`, `client-nonce` (own-send correlation, see
Sending), and the reply set: `reply-parent-msg-id/-user-id/-user-login/
-display-name/-msg-body` (direct parent; body may be truncated by Twitch)
and `reply-thread-parent-msg-id/-user-login` (thread root). Shared chat:
`source-id/-room-id/-badges/-badge-info/-only` — the message is stored per
room under its room-local `id` with a `source` attribution; replies use the
room-local id of the copy being answered.

Emote range indices index the message text; whether they count Unicode
scalar values or UTF-16 units (astral emoji is the discriminating test) is a
Phase 0 probe — the parser encodes the answer in one helper and the unit
tests pin it.

### Sending and replies

`Request::ChatSend { channel, text, reply_to }`:

- Validate: signed in, room joined, scope present, 1..=500 chars, no CR/LF
  (`/me …` text passes through as the action form). Synchronous failures are
  `RpcError::BadRequest`; rate-limit queueing is internal (the send gate
  spaces or briefly queues, then sends; it never blocks the loop waiting).
- Helix path (if chosen): `POST /helix/chat/messages` with
  `broadcaster_id`, `sender_id` = account id, `message`,
  `reply_parent_message_id`. On success the returned message id builds the
  `ChatMsg` (sender = own account from `USERSTATE`) and publishes it like
  any other. On refusal, `drop_reason` becomes the composer notice.
- IRC path: `@client-nonce=<nonce>` + `reply-parent-msg-id=<id>` when
  replying, then `PRIVMSG #login :text`. The own message is published under
  id `local:<nonce>` with `own = true`; if a later `USERSTATE` carries the
  nonce (probe), swap in nothing — the id stays local and Reply stays
  disabled on it.
- Replies render from the tag snapshot, enriched from the ring when the
  parent is present: protocol carries both `parent_id` and the resolved
  parent summary (sender + body), so a quote renders even when the parent
  scrolled out of the 200-ring. Thread root id groups replies for the
  thread view.

### Pins

Display comes from Hermes `pinned-chat-updates-v1.<channel>` (public):

- `pin-message` → `PinnedChat { message id, sender, content fragments,
  pinned_by, starts/ends/updated }`. If the pinned message is in the ring,
  the segment rendering is enriched from the ring copy (full badges/emotes);
  otherwise the Hermes fragments build a segments-only view (Twitch emotes
  in fragments resolve by id range the same way).
- `update-message` → new `ends_at`. `unpin-message` → clear.
- Paid cheer pins arrive as ordinary `PRIVMSG`s with `pinned-chat-paid-*`
  tags; v1 renders them as messages with a bits chip (the Hermes topic is
  for moderator pins). Whether the topic also carries cheer pins is a probe.

Actions (Helix, job-run, result lands as `JobDone::ChatPinDone`):

- `PUT /helix/chat/pins?broadcaster_id&moderator_id&message_id
  [&duration_seconds=30..1800]` — pin (replaces any current pin).
- `PATCH …/pins` — re-time the current pin from now.
- `DELETE …/pins` — unpin.
- `GET …/pins` — current pin; only usable when the account is the
  broadcaster or a moderator with `moderator:read/manage:chat_messages`.
  Used on room join when `USERSTATE` says we can, so a pin made before we
  joined still shows for moderators. For ordinary viewers there is no
  snapshot source in v1 — the card appears on the next pin/update event.
  (A GQL snapshot probe is listed under Open questions.)
- `/pin <text>` in the composer sends-and-pins in one Helix call
  (send with the pin option, duration from `/pin --for 5m` style args or
  the pin-menu default); without the Helix send path it degrades to
  send-then-pin-by-returned-id, which needs Helix send anyway — so `/pin`
  is gated on the same Phase 0 decision. Hide-for-yourself is client-local
  UI state (below), never a daemon request.

### Predictions and polls

Display comes from Hermes (`predictions-channel-v1`, `polls`), whose payloads
carry the whole object on every update — interpretation is upsert-whole,
exactly like a channel row:

- Prediction: `id`, `title`, `status`
  (`ACTIVE|LOCKED|RESOLVE_PENDING|RESOLVED|CANCEL_PENDING|CANCELED`),
  `created_at`, `prediction_window_seconds`, `locked_at`, `ended_at`,
  `winning_outcome_id`, outcomes `{id, title, color(Blue/Pink/Other),
  total_points, total_users, top_predictors[]}`. One active prediction per
  channel; the room keeps the latest, resolved/cancelled included until the
  next begins or the room parts.
- Own bet: `predictions-user-v1.<account>` (OAuth topic) emits
  `prediction-made/updated/result` (payload unmodelled upstream — Phase 0
  capture). Merged into the room's prediction as `your_bet {outcome_id,
  points, points_won}` so the card can mark "your pick".
- Placing a bet has **no Helix endpoint** (Helix predictions are
  broadcaster-side create/get/end). The web client bets through a GQL
  `makePrediction` mutation; Phase 0 probes whether that operation is
  drivable with the TV token (persisted hash + headers), and betting ships
  only if it is. A failed probe means display + own-bet-known-from-Hermes,
  no bet button.
- Management (create/lock/resolve/cancel via Helix `POST/PATCH
  /helix/predictions`, scope `channel:manage:predictions`, token user must
  be the broadcaster) is out of v1 scope unless Phase 0 shows the TV token
  can carry it for the user's own channel; the card reserves the action
  area but renders no create form in v1.
- Polls: same card treatment, display-only in v1 (voting endpoint/probe
  deferred with betting).

### Emotes

Resolution happens in the daemon (one provider implementation serves local
and remote UIs); the UI only draws segments and image files, fetched like
avatars.

Message → segments (`ChatMsg::view`):

1. Twitch emote ranges from the tag are authoritative and positional.
2. Text runs between them are tokenized on whitespace for third-party
   codes, resolved in priority order: 7TV personal (skipped in v1) → FFZ
   channel → BTTV channel → 7TV channel → FFZ global → BTTV global → 7TV
   global.
3. Zero-width/modifier emotes (7TV `ZeroWidth` flag, BTTV `modifier`, FFZ
   modifiers) stack onto the previous emote segment instead of standing
   alone.

Providers (concrete structs, no trait — the established chat design):

- **Twitch**: no fetch for ranges; images at
  `static-cdn.jtvnw.net/emoticons/v2/{id}/static/light/2.0` (static format
  = first frame for animated emotes). Cheermotes (`bits` tag + `cheer100`
  tokens) render as text in v1.
- **7TV**: `GET 7tv.io/v3/emote-sets/global` once;
  `GET 7tv.io/v3/users/twitch/{channel_id}` for the channel (inline set or
  `emote_set_id` → `GET /v3/emote-sets/{id}`). Images: CDN host files,
  2x WebP. Live updates: EventAPI `wss://events.7tv.io/v3`, subscribe
  `emote_set.update` by `object_id`; on dispatch, refetch that set (REST
  job) and republish the enriched ring tail — incremental ChangeMap
  application is a later optimization.
- **BTTV**: `GET api.betterttv.net/3/cached/emotes/global` and
  `…/cached/users/twitch/{id}` (channel + shared). Images
  `cdn.betterttv.net/emote/{id}/2x.webp` (animated) or `/static/2x.webp`.
  Live updates via BTTV's WebSocket are phase 2; v1 refetches on join and
  on reconnect-staleness.
- **FFZ**: `GET api.frankerfacez.com/v1/room/id/{channel_id}` (all sets for
  the room) and `/v1/set/global`. Images `cdn.frankerfacez.com/emote/{id}/2`.
  No live channel; refetch on join.

Set loading is a background job per room (`JobDone::ChatEmotesLoaded`) with
a generation token so a parted room's late completion is dropped. Sets are
cached on disk (data dir `emotes/sets/*.json` with a fetched-at stamp;
stale-while-revalidate: load disk → resolve → background refresh →
republish changed messages). A provider failure never blocks chat: the room
just renders fewer emotes, and one info log line says which provider failed.

Images go through a picture cache mirroring avatars: daemon downloads once
into `emotes/img/` named by xxh3-128 of the bytes (URL marker beside it),
protocol carries the `u128` id, UI fetches with `Request::GetEmoteImage`
(cap 256 KiB, `Response::EmoteImage`) and caches locally like avatars.
Extract the shared cache core from `avatar.rs` into `picture.rs` rather
than copying it. ZGUI's image decoder takes the first frame of GIF/WebP, so
v1 emotes are static by construction — the segmented model carries an
`animated` flag so a future animation-capable renderer needs no protocol
change.

Badges: v1 parses the `badges` tag into typed `{set, version}` pairs and the
UI renders known sets as small text chips (broadcaster/moderator/vip/
subscriber/…), unknown sets omitted. Badge *images* (Helix global/channel
badge APIs cached like emote images) are phase 7 polish.

## Protocol (`crates/shared`, `PROTOCOL_VERSION` 11 → 12)

New types in `protocol.rs`, all ids typed (channel `u64`, message UUID
`String`, image ids `u128`):

```rust
pub struct ChatBadge { pub set: String, pub version: String }
pub struct ChatUserView { id, login, display_name, color: Option<ChatColor>,
                          badges: Vec<ChatBadge>, is_mod/vip/subscriber derived }
pub enum ChatSegment { Text(String),
                       Emote { image: u128, code: String, animated: bool, zero_width: bool },
                       Mention { login: String, display_name: String },
                       Link { host: String } }   // link/mention detection from text runs
pub struct ReplyRef { parent_id: String, thread_root_id: Option<String>,
                      sender_login, sender_display_name, body: String }
pub struct ChatMessageView { channel, id, sender, sent_at_ms, kind: ChatKind
                             (Normal|Action|Announcement|Notice{..}), text: String (raw, for search/copy),
                             segments, reply: Option<ReplyRef>, bits: Option<u32>,
                             first_msg: bool, deleted: bool, own: bool,
                             source: Option<SharedSource{channel_login}> }
pub struct PinnedChatView { message: ChatMessageView, pinned_by: ChatUserView-ish,
                            starts_at_ms, ends_at_ms: Option<i64>, updated_at_ms }
pub enum PredictionStatus { Active, Locked, ResolvePending, Resolved, CancelPending, Canceled }
pub struct PredictionOutcomeView { id, title, color: OutcomeColor, points: u64, users: u64,
                                   top_predictors: Vec<TopPredictor{display_name, points, won: Option<u64>}> }
pub struct PredictionView { id, title, status, outcomes, winning_outcome_id: Option<String>,
                            started_at_ms, locks_at_ms: Option<i64>, ended_at_ms: Option<i64>,
                            window_seconds, your_bet: Option<YourBet{outcome_id, points, won}> }
pub struct PollView { id, title, status, choices: Vec<PollChoiceView{id,title,
                             votes_total, votes_bits, votes_channel_points, voters}>,
                      total_votes, started_at_ms, ended_at_ms: Option<i64>,
                      duration_seconds, multi_choice: bool }
pub enum ChatRoomStatus { Joining, Joined, Failed(String), SignedOut }
pub struct ChatRoomView { channel, status, room_state: RoomModes, pinned, prediction, poll,
                          recent: Vec<ChatMessageView> }   // snapshot only
```

Updates (entity-level, coalescing keys in `bus.rs`): `ChatMessage` keyed by
`(channel, id)` so enrich/delete republishes replace in place;
`ChatPin(channel, Option<PinnedChatView>)`, `ChatPrediction(channel,
Option<PredictionView>)`, `ChatPoll(channel, Option<PollView>)`,
`ChatRoomState(channel, ChatRoomStatus + modes)` — all keyed by channel.
Everything is broadcast to every ready connection (the bus already
broadcasts composite frames to all; per-connection filtering is a later
optimization if fast chats ever make it matter — the wall is ≤9 rooms).

Requests: `ChatSetRooms(Vec<u64>)`, `ChatSend { channel, text,
reply_to: Option<String> }`, `ChatPin { channel, message_id,
duration_secs: Option<u32> }`, `ChatUnpin { channel }`,
`ChatPinSetDuration { channel, duration_secs: Option<u32> }`,
`PredictionPlaceBet { channel, prediction_id, outcome_id, points }`
(only if the Phase 0 bet probe passes), `GetEmoteImage { id: u128 }` →
`Response::EmoteImage(Vec<u8>)`.

Snapshot gains `chat_rooms: Vec<ChatRoomView>` with `#[serde(default)]`
(like `auth`): recent = last 100 ring messages, so a reconnected UI resyncs
without replays. Append-only messages that raced the snapshot dedupe by id
in the UI.

## UI design

State in `crates/ui/src/riffle.rs` (`UiState`): one
`chat_rooms: Rows<ChatRoomView>` keyed by channel (the channels/pipelines
pattern), plus `emote_images` + in-flight set mirroring `avatars`
(`ensure_emote(id)` called whenever a `ChatMessage` upsert lands; the
existing avatar self-heal semantics — forget failed ids, retry on next
publish — apply verbatim). Wall-local state stays on `Wall` in `app.rs`:
`reply_draft`, `open_thread`, per-channel unread counts, hidden pin id.

Rendering (Watch dock, `app.rs` + `css.rs` SHEET additions):

- **Messages**: `ScrollArea` (existing `.chat-messages` becomes one) with a
  keyed `for` over the room's messages. Row: optional timestamp, badge
  chips, colored sender name (the `color` tag → existing `ChatColor`
  `Twitch(u32)`; empty → dim grey), `:`, then segments. Mixed text/image
  flow is the main rendering probe (ZGUI inline flow vs flex-wrapping
  runs); the fallback is wrapping flex runs, accepting that a long text run
  wraps as one block. Stick-to-bottom: track whether the scroll offset is
  at the end (via the scrollport observation the wall already uses for
  layout); only auto-scroll when stuck, else unread accumulates. Deleted
  messages render a dimmed placeholder, never vanish silently.
  Highlights (own mention, reply-to-you, first-message) get a tinted row.
- **Composer**: the existing `Input` becomes controlled (draft signal);
  Enter sends, button mirrors it. A reply strip above the composer shows
  the reply target (sender + truncated body) with a clear button. Failure
  notices (`Update::ChatNotice`) render as a status line in the input row
  for a few seconds. `/me ` prefix sends an action; `/pin <text>` uses the
  send-and-pin path when available. Room-mode hints (slow/emote-only) show
  in the dock header from `RoomModes`.
- **Replies/threads**: right-click (or hover action) on a message →
  ContextMenu: Reply, View thread (when the message has replies or is a
  reply), Pin/Unpin (when allowed). Thread view is an overlay panel in the
  dock listing root + replies (ring-filtered by thread root id), live
  appending while open, composer replies into the thread.
- **Pin card**: fixed block under the points bar: "Pinned by X", sender +
  text (segments, clamped), expiry countdown, hide button (client-local,
  keyed by pin message id; a new pin un-hides), and for moderators the
  Unpin / Unpin-after menu. The pinned message also stays in the scrollback
  where it was sent.
- **Prediction/poll card**: block under the pin card: title, countdown to
  lock, outcome rows (name, % bar from points, users/points counts, your
  pick marked), top predictors after lock, winner highlight + points won
  when resolved. Resolved/cancelled cards stay until dismissed or the next
  event. Bet placement (if probed viable): outcome click opens an inline
  amount field with quick amounts, validated against the channel points
  balance the daemon already tracks.
- **Pills**: unread count dot when messages land in a non-active channel.

Settings split by who acts on the preference: third-party emotes are the
daemon's to resolve, so `chatThirdPartyEmotes: bool = true` lives in the
daemon config (surfaced in the Settings panel like Record dir; off still
resolves Twitch ranges, it only drops the third-party segments).
Timestamps are purely presentational and stay client-local:
`ClientSettings.chat.show_timestamps: bool = true` in `ui.json`, switched
in the same panel.

## Phases (each lands as its own commit stack, pushed)

0. **Probes** (no shipped code; outcomes appended to this note):
   device-flow scope grant with the expanded list; IRC handshake + own-send
   echo/`client-nonce` behaviour; emote-range indexing on astral text;
   Hermes pin/prediction/poll payload captures; bet-mutation probe;
   ZGUI inline-flow + scroll-stickiness probe. Decisions recorded here.
1. **Protocol**: types above, `PROTOCOL_VERSION` 12, bus keys, snapshot
   field, codec round-trip tests. No behaviour change.
2. **IRC read path**: `chat.rs` + `irc.rs` parser with recorded-line unit
   tests, socket lifecycle, rooms from `ChatSetRooms`, snapshot seeding,
   delete/clear/roomstate handling, servermock IRC replay
   (`SIPHON_CHAT_URL`). Composer still disabled.
3. **Emotes**: picture-cache extraction, Twitch ranges + images, 7TV/BTTV/
   FFZ set loading with disk cache, priority resolution, zero-width,
   enrich-republish, `GetEmoteImage` end to end. 7TV EventAPI live updates
   in this phase if the refetch-on-dispatch path is as small as expected.
4. **Sending + replies**: send path per Phase 0, send gate, `NOTICE`
   surfacing, composer, reply strip + thread view, highlights.
5. **Pins**: Hermes topic → card, Helix GET-on-join when allowed,
   pin/unpin/re-time actions, `/pin`, hide-for-self.
6. **Predictions**: Hermes topic → card, own-bet topic, countdowns;
   betting if probed viable; polls display riding the same card code.
7. **Polish**: badge images, cheermote rendering, BTTV live updates,
   emote picker, room-mode composer hints, shared-chat source labels in
   the sender line. Whispers and moderation actions (delete/timeout via
   Helix) are explicitly *not* in this plan — separate notes if wanted.

## Testing

- Pure unit tests with recorded fixtures: IRC lines (tags, replies,
  shared-chat source tags, `ACTION`, astral-plane emote ranges), Hermes
  pin/prediction/poll payloads, segment resolution priority and zero-width
  stacking, send-gate spacing, protocol round-trips, bus coalescing keys.
- Loop integration over the existing loopback `WsStream` test helper and
  servermock: join → `PRIVMSG` in → `ChatMessage` update out; `ChatSend`
  → captured `PRIVMSG`; Hermes pin event → `ChatPin` update.
- UI state tests in `riffle.rs` style: message upsert/dedupe, deleted
  tombstone, pin replace/clear, snapshot ring reset, emote ensure-once.
- Live probes (Phase 0 and per-phase): real channel with replies, a reply
  thread, a moderator pin/unpin, a running prediction, each provider's
  emotes incl. a zero-width stack. Log lines are the evidence, as with the
  points work.

## Open questions

- Send transport (Helix vs IRC) and pin-set scope grantability — Phase 0.
- Initial pin/prediction state for a late joiner without moderator rights:
  Hermes topics don't snapshot. Options if it matters: a web GQL query for
  the viewer card (probe), or accept "appears on next event".
- Bet placement viability (GQL `makePrediction` with the TV token). If it
  needs the web client's Kasada/integrity headers, betting stays out.
- Animated emotes need renderer support ZGUI doesn't have (first frame
  only today); protocol already carries `animated` for when it lands.
- EventSub migration trigger: if Twitch deprecates IRC login for
  third-party clients, the message model swaps transport behind
  `chat/irc.rs`'s seam — the protocol and UI do not change.
