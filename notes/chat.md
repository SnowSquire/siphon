# Chat

Status: implemented 2026-12-15 (phases 1–7 below), driven over the daemon's
IRC socket, Hermes pin/prediction/poll topics, and GQL snapshots/actions.
The Watch dock renders live messages with badges/emotes, replies and
thread view, the pin card, prediction/poll cards with betting, and the
composer. Deviations from the plan as written:

- Twitch emote ranges count UTF-16 code units (astral characters count
  two), the indexing Twitch's web client slices with; `chat/irc.rs` pins
  it with a unit test rather than a live astral probe.
- Live emote updates are wired: the 7TV `EventAPI`
  (`wss://events.7tv.io/v3`) subscribes to each room's channel set
  (`emote_set.update` by object id) and to `entitlement.*` for chatters'
  personal sets; BTTV's live-updates socket
  (`wss://sockets.betterttv.net/ws`) joins every room and refetches its
  BTTV set on channel events. Both refetch whole on dispatch and
  republish the ring (incremental ChangeMap application is a later
  optimization). Sets still load on join with the 1 h disk cache.
- Badge images are not done: badges render as text chips (v1 as planned).
- Animated emotes render their first frame (static renditions are what
  the providers are asked for where they offer one).
- Polls are display-only and have no join snapshot (the accepted gap
  below); a running poll surfaces on its next Hermes update.
- Sending needs `chat:edit`: tokens enrolled before it was added get a
  "needs a fresh sign-in" composer notice, never a silent no-op. The
  composer is disabled when `AuthView.chat_edit` is false.
- Signed out, IRC messages stay disconnected, but the visible public
  surfaces work: pins/predictions/polls come from the public Hermes topics
  and unauthenticated GQL snapshots (web client id), so the cards still
  render while signed out; betting/sending are gated (UI shows "Sign in to
  bet" and disables the actions; the daemon rejects the requests too).
  Logout keeps the public cards and clears only the own bet.
- Live smoke test: `crates/daemon/tests/live_chat.rs` (ignored) joins
  yugi2x's real chat through a spawned daemon and asserts messages with
  resolved emote segments.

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
| Pin/prediction/poll actions and join snapshots | Twitch GQL (`gql.twitch.tv/gql`), the web client's own surface, on the existing `post_authed` shape | Everything viewer/moderator-side in the web client is GQL: `makePrediction`, the pin mutations, poll voting, and the `GetPinnedChat` / `activePredictionEvents` snapshot queries (all verified live 2026-12-15, below). Helix is not used anywhere in this design: its pin/prediction endpoints are broadcaster-token-shaped and the web client never calls them for these features. |

### Sending: IRC `PRIVMSG` (the web client's own path)

- IRC is how twitch.tv itself sends chat. It needs `chat:edit` on the token.
- Twitch never echoes your own `PRIVMSG` back (you get `USERSTATE`
  instead), so an IRC-sent own message has no real id: the daemon publishes
  it under a synthetic `local:<nonce>` id and the UI must not offer Reply on
  it. (If a Phase 0 probe shows `USERSTATE` carries our `client-nonce` back
  with a server id attached, revisit; the docs say it does not.)
- Send-and-pin for `/pin <text>` is the GQL `sendPinnedChatMessage`
  mutation (below), not an IRC form.

### Auth and scopes

- `TV_SCOPES` (`constants.rs`) gains `chat:edit` only. The GQL actions need
  no Helix-style scopes at all — GQL checks account + role server-side,
  exactly like the points mutations that already work on this identity
  (live-probed 2026-12-15: `makePrediction` and the pin mutations pass the
  authenticated TV identity; see Predictions/Pins).
- `auth::validate` currently returns only the `Account`; it must also return
  the granted scopes into `LoginState` (runtime-only, never persisted) so
  the send gate can tell a pre-`chat:edit` token from a live one.
- Existing stored tokens predate `chat:edit`. When it is missing the dock
  says chat sending needs a fresh sign-in (the existing login-again
  surfacing), never a silent no-op. Reading needs `chat:read`, which the
  current token already has.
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
- IRC send: `@client-nonce=<nonce>` + `reply-parent-msg-id=<id>` when
  replying, then `PRIVMSG #login :text`. The id is the **direct parent's**
  room-local id (in shared chat, the copy in the room being answered — ids
  differ per room; never a `source-id`, never a synthetic `local:` id).
  Replying to a reply still names that reply as parent; Twitch derives the
  thread root server-side. The body is sent as typed — no `@Name` prefix
  added (the tag alone makes it a reply, per Twitch's own example; a
  prepended mention would double-notify). The own message is published
  under id `local:<nonce>` with `own = true`; Reply stays disabled on it
  (no server id exists to reply to). `NOTICE` `msg-id`s for refused sends
  become the composer notice.
- Replies render from the tag snapshot, enriched from the ring when the
  parent is present: protocol carries both `parent_id` and the resolved
  parent summary (sender + body), so a quote renders even when the parent
  scrolled out of the 200-ring (tag bodies may be truncated by Twitch).
  Thread root id groups replies for the thread view. Web clients prepend
  `@ParentDisplayName ` to the body text itself; segment building strips
  that one leading mention for display (raw text stays in `text` for
  search), the same courtesy Chatterino's strip-reply-mention makes.

### Pins

Display comes from Hermes `pinned-chat-updates-v1.<channel>` (public):

- `pin-message` → `PinnedChat { message id, sender, content fragments,
  pinned_by, starts/ends/updated }`. If the pinned message is in the ring,
  the segment rendering is enriched from the ring copy (full badges/emotes);
  otherwise the Hermes fragments build a segments-only view (Twitch emotes
  in fragments resolve by id range the same way).
- `update-message` → new `ends_at`. `unpin-message` → clear. (Live cycle
  captured 2026-12-15 on pooshy1k: pin → update → unpin by the broadcaster
  with `reason: "UNPIN"` → re-pin of the same message under a new pin id;
  `ends_at` was `starts_at + 1200` for the default 20-minute pin.)
- Paid cheer pins arrive as ordinary `PRIVMSG`s with `pinned-chat-paid-*`
  tags; v1 renders them as messages with a bits chip (the Hermes topic is
  for moderator pins). Whether the topic also carries cheer pins is a probe.

Snapshot on join (solved — probed live 2026-12-15): the web client's
persisted GQL query `GetPinnedChat`
(`sha256 2d099d4c…08d5`, variables `{channelID, count}`) answered
**unauthenticated** with a real moderator pin, so every joiner seeds the
card from `data.channel.pinnedChatMessages.edges[].node { id, type,
startsAt, updatedAt, endsAt, pinnedMessage { id, sentAt, content { text,
fragments }, parentMessage, threadParentMessage, sender { id, displayName,
chatColor, displayBadges } }, pinnedBy { id, displayName } }`. No
moderator rights needed. Hermes then carries live changes.

Actions are GQL mutations on the `post_authed` shape (job-run, result lands
as `JobDone::ChatPinDone`); names/shapes recovered from the live schema by
validation probing, 2026-12-15:

- `pinChatMessage(input: {channelID!, messageID!, type: MOD,
  durationSeconds?})` — pin (replaces any current pin; 30..1800 or omit
  for until-stream-end server-side rules apply as on web).
- `updatePinnedChatMessage(input: {id!, durationSeconds?})` — re-time the
  pinned message (id is the pin's, from the snapshot/Hermes payload).
- `unpinChatMessage(input: {id!, reason: UNPIN})`.
- `sendPinnedChatMessage(input: {channelID!, messageText!, …})` — the
  `/pin <text>` send-and-pin form. Unauthenticated it fails an integrity
  check before anything else; under the TV identity that gate was not hit
  (bogus channel still only earned a generic service error), but a real
  success proof needs a moderator/broadcaster channel — Phase 0 with user
  consent (see Open questions). Server-side role checks (broadcaster, or
  moderator where the channel allows mod pins) are the web client's
  enforcement too; the UI mirrors eligibility from `USERSTATE` and surfaces
  typed errors when the server refuses.

Hide-for-yourself is client-local UI state (below), never a daemon request.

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
- Snapshot on join (solved — probed live 2026-12-15): a raw GQL query on
  the `post_authed` shape (no persisted hash needed; watchpoints already
  sends raw queries on this identity):
  `channel(id) { activePredictionEvents { … } lockedPredictionEvents { … } }`
  with `id, title, status, predictionWindowSeconds, createdAt, lockedAt,
  endedAt, winningOutcome{id}, outcomes{id,title,color,totalPoints,
  totalUsers,topPredictors{points,pointsWon,predictedAt,user{id,
  displayName},outcome{id}}}, self { prediction { id, points, pointsWon,
  result, predictedAt, outcome{id}, isResultAcknowledged } }`. Verified
  populated against a real locked prediction (ludwig), unauthenticated and
  with the TV token. `self.prediction` *is* the own-bet snapshot.
- Own bet live: `predictions-user-v1.<account>` (OAuth topic) emits
  `prediction-made/updated/result`. Captured 2026-12-15: `prediction-result`
  carries `data.prediction {id, event_id, outcome_id, channel_id, points,
  predicted_at, updated_at, user_id, result {type: WIN|LOSE|REFUND-ish,
  points_won, is_acknowledged}, user_display_name}`. Merged into the room's
  prediction as `your_bet {outcome_id, points, points_won}` so the card can
  mark "your pick". Displaying a result should ack it via the
  `acknowledgePredictionResult` GQL mutation (web clients jitter 0–60 s;
  schema-documented, not yet probed).
- Placing a bet: the web client's GQL `makePrediction` mutation (persisted
  `sha256 b44682ec…881d8`, input `{eventID!, outcomeID!, points!,
  transactionID!}`). The reference points-miner drives it with the TV
  client id by default — the same `ue6666…` identity and header shape as
  `post_authed`, no `Client-Integrity` header (matches our claim-mutation
  experience). Live probe 2026-12-15 with our TV token: the mutation
  executes and answers typed domain errors — specifically
  `MUST_ACCEPT_TOS` before any other validation. That is account-level
  prediction-terms state (accepted once on twitch.tv), not an
  auth/integrity rejection; every other outcome (`NOT_FOUND`,
  `EVENT_NOT_ACTIVE`, `NOT_ENOUGH_POINTS`, `MULTIPLE_OUTCOMES`,
  `REGION_LOCKED`, `RATE_LIMITED`, `DUPLICATE_TRANSACTION`, …) is behind
  it in precedence. **Confirmed 2026-12-15**: after the account accepted
  the TOS on web, a 10-point bet on a live test prediction (`test 2` on
  pooshy1k, outcome `yes`) returned `error: null`, and the snapshot query's
  `self.prediction` showed the bet (10 points on the chosen outcome).
  Betting on the TV identity works; the error mapping above is the
  failure surface. Full lifecycle captured on Hermes the same day:
  `event-created` (ACTIVE) → bet → `event-updated` LOCKED at window expiry
  (top_predictors includes the bet) → broadcaster delete → `CANCEL_PENDING`
  → user-topic `prediction-result` REFUND → channel `event-updated`
  CANCELED. Cancelled events leave both snapshot lists.
- Management (create/lock/resolve/cancel) exists as GQL mutations too
  (`createPredictionEvent`, `lockPredictionEvent`, `resolvePredictionEvent`,
  `cancelPredictionEvent`) and is broadcaster-gated server-side. Out of v1
  scope; the card reserves the action area but renders no create form.
- Polls: same card treatment from the Hermes `polls` topic. Snapshot is
  the one gap: `Channel`/`Stream` expose no active-poll field (probed);
  `Query.poll(id)` exists and requires auth (TV token accepted), so a poll
  seen on Hermes can be refetched by id, but a poll already running at join
  only surfaces on its next Hermes update. Voting is the GQL `voteInPoll`
  mutation; display-only in v1, voting rides the same probe as betting.

### Emotes

Resolution happens in the daemon (one provider implementation serves local
and remote UIs); the UI only draws segments and image files, fetched like
avatars.

Message → segments (`ChatMsg::view`):

1. Twitch emote ranges from the tag are authoritative and positional.
2. Text runs between them are tokenized on whitespace for third-party
   codes, resolved in priority order: the sender's 7TV personal emotes →
   BTTV personal emotes → FFZ channel → BTTV channel → 7TV channel → FFZ
   global → BTTV global → 7TV global.
3. Zero-width/modifier emotes (7TV `ZeroWidth` flag, BTTV `modifier`, FFZ
   modifiers) stack onto the previous emote segment instead of standing
   alone. FFZ modifier effects (`modifier_flags`: `ffzX`, `ffzY`, `ffzW`,
   `ffzCursed`, …) attach their bitmask to the previous base emote's
   `effects` field and hidden ones (`Hidden` bit) emit no segment; with no
   target emote they render as ordinary emotes, matching the FFZ docs. The
   UI maps flips/grow to an initial `transform`, filters to `filter`, and
   animation flags to CSS animations.

The channel provider sets are merged into one dense priority table per room
(FFZ > BTTV > 7TV), and the globals into one table with the same order;
both rebuild whenever a set loads or a live update lands. Resolution is thus
personal map → room table → global table instead of probing every provider
per token.

Providers (concrete structs, no trait — the established chat design):

- **Twitch**: no fetch for ranges; images at
  `static-cdn.jtvnw.net/emoticons/v2/{id}/static/light/2.0` (static format
  = first frame for animated emotes). Cheermotes (`bits` tag + `cheer100`
  tokens) render as text in v1.
- **7TV**: all REST reads use the current v4 GraphQL API
  (`POST https://api.7tv.app/v4/gql`, no auth; the v3 REST API is
  maintenance mode). `emoteSets.global` for the global set;
  `users.userByConnection(platform:TWITCH, platformId:<twitch id>)
  .style.activeEmoteSetId` for a channel; `emoteSets.emoteSet(id)` for a
  set (all pages, normalized to `{id, emotes:[{name,url,animated,
  zero_width}]}`, cached under `7tv4-*` keys). Images select the 2x static
  WebP (falling back to 2x WebP / 1x / any WebP); zero-width is the OR of
  `EmoteSetEmote.flags.zeroWidth` and `Emote.flags.defaultZeroWidth`;
  the chat code is `alias` or `emote.defaultName`. Own personal set ids
  come from `userByConnection.emoteSets[] {id kind}` filtered to
  `kind == PERSONAL` (plus `personalEmoteSet`). Live updates stay on
  EventAPI v3 (`wss://events.7tv.io/v3`) — it remains 7TV's live transport
  and has no v4 equivalent: subscribe `emote_set.update` by `object_id`
  for each room's active channel set and every known personal set, and
  `entitlement.*` with `{ctx:"channel",platform:"TWITCH",id:<channel>}`
  for personal entitlements (`entitlement.create/delete` with
  `object.kind == "EMOTE_SET"`, `ref_id` the set id, user connections the
  owners). Sets are merged per owning Twitch id (many-to-many, FIFO cap
  256 sets) and only resolve codes in that owner's messages. On any
  dispatch refetch that set through v4 GQL and republish the affected
  ring messages.
- **BTTV**: `GET api.betterttv.net/3/cached/emotes/global` and
  `…/cached/users/twitch/{id}` (channel + shared). Images
  `cdn.betterttv.net/emote/{id}/2x.webp` (animated) or `/static/2x.webp`.
  Live updates: `wss://sockets.betterttv.net/ws` with `join_channel` /
  `part_channel` per room (`twitch:<channel id>`); `emote_create` /
  `emote_update` / `emote_delete` for a room refetch that channel's BTTV
  set (the docs say events miss some edits) and republish; reconnect
  refetches every joined room. WebSocket pings ride `WsStream`.
  Personal emotes come from `lookup_user` events (the user's `emotes`
  array; verified live 2026-12-15 with a `broadcast_me` probe). The client
  queues `broadcast_me` for active chatters and our own account in joined
  rooms, one per 5.1 s per socket (the server's budget), and stores the
  result per owning Twitch id in the same sender-scoped map as 7TV
  personal emotes (7TV wins a code collision, BTTV next, then channel).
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
subscriber/…), unknown sets omitted. Badge *images* (the web client's GQL
badge queries — `ChatList_Badges`/`GlobalBadges` in the public persisted-query
catalog — cached like emote images) are phase 7 polish.

### 7TV Paints (investigated 2026-12-15; not implemented)

A 7TV **Paint** is a *user nametag cosmetic* — it recolors a chatter's
**username**, never an emote image or message body. Assignment is a
user-style field (`style.paint_id` in v3 REST, `User.style.activePaintId`
+ `activePaint` in v4 GQL); the emote-author paint shown in the 7TV
extension is still the author's username paint. No `Paint` field exists on
`Emote`/`ActiveEmote`/`EmoteSet`.

Definition (v4 GQL `POST https://api.7tv.app/v4/gql`, works
unauthenticated):

- `PaintData { layers: [PaintLayer!]!, shadows: [PaintShadow!]! }`
- `PaintLayer { id, opacity: Float, ty: union }` where `ty` is
  `PaintLayerTypeLinearGradient { angle, repeating, stops: [{ at: Float,
  color: { hex, r, g, b, a } }] }` (most), `PaintLayerTypeRadialGradient`
  (~25%), or `PaintLayerTypeImage { images: [{ url }] }` (animated
  GIF/WebP variants exist). `PaintShadow { color, offsetX, offsetY,
  blur }`. 1,090 paints live at probe time, mostly one layer.
- User lookup by Twitch id, batched/aliased:
  `users { userByConnection(platform: TWITCH, platformId: "<id>") { style
  { activePaintId activePaint { id name data { ... } } } } }`.
  the legacy v3 user lookup also carries `style.paint_id`, but Siphon
  reads cosmetics through v4 GQL only.
- Rendering: gradient/image **clipped to the glyph mask** (CSS
  `background-clip: text` + transparent fill) with drop shadows; no
  dark/light variants; "animated" paints are image-backed. Chatterino7
  rasterizes the username to a pixmap; Siphon's cheap fit would be a
  daemon-side pre-rendered painted username image texture (matching the
  emote-segment image model) or a solid first-stop color fallback.
- Live updates need a 7TV login (presence post); a TTL cache of
  per-user `activePaintId` is adequate for a third-party client.
- v3 flat fields use signed int32 RGBA colors and are deprecated in favor
  of `layers`; the v3 docs' `paints` query no longer exists (use v4).

## Protocol (`crates/shared`, `PROTOCOL_VERSION` 11 → 13)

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
(ships once the TOS-confirmation probe passes), `GetEmoteImage { id: u128 }` →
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
  event. Bet placement (once the TOS probe passes): outcome click opens an inline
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

0. **Probes** (no shipped code; outcomes appended to this note). Done
   2026-12-15: GQL snapshot + mutation shapes above (pin snapshot, prediction
   snapshot, `makePrediction` reachability). Still open: device-flow grant
   with `chat:edit` added; IRC handshake + own-send echo behaviour;
   emote-range indexing on astral text; Hermes pin/prediction/poll payload
   captures; the remaining consent-gated live confirmation (pin/unpin on
   pooshy1k, where the user moderates — the bet probe completed
   2026-12-15, see Predictions); ZGUI inline-flow + scroll-stickiness probe.
1. **Protocol**: types above, `PROTOCOL_VERSION` 13, bus keys, snapshot
   field, codec round-trip tests. No behaviour change.
2. **IRC read path**: `chat.rs` + `irc.rs` parser with recorded-line unit
   tests, socket lifecycle, rooms from `ChatSetRooms`, snapshot seeding,
   delete/clear/roomstate handling, servermock IRC replay
   (`SIPHON_CHAT_URL`). Composer still disabled.
3. **Emotes**: picture-cache extraction, Twitch ranges + images, 7TV/BTTV/
   FFZ set loading with disk cache, priority resolution, zero-width,
   enrich-republish, `GetEmoteImage` end to end. 7TV EventAPI live updates
   and personal emotes landed after the phases.
4. **Sending + replies**: send path per Phase 0, send gate, `NOTICE`
   surfacing, composer, reply strip + thread view, highlights.
5. **Pins**: GQL snapshot on join + Hermes topic → card, GQL
   pin/unpin/re-time actions, `/pin`, hide-for-self.
6. **Predictions**: GQL snapshot on join + Hermes topic → card, own-bet
   topic, countdowns; betting when the TOS probe passes; polls display
   riding the same card code.
7. **Polish**: badge images, cheermote rendering, emote picker, room-mode
   composer hints, shared-chat source labels in the sender line. (BTTV
   live updates landed early with the emote-live-updates work.) Whispers and moderation actions (delete/timeout) are
   explicitly *not* in this plan — separate notes if wanted.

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

- ~~`makePrediction` end-to-end~~ **Resolved 2026-12-15**: after TOS
  acceptance on web, a 10-point TV-identity bet on a live test prediction
  succeeded (`error: null`, verified in snapshot `self.prediction`).
- Pin actions end-to-end: shapes recovered and auth/integrity gates pass
  under the TV identity, but bogus ids only earn generic service errors.
  Confirming pin/unpin/re-time needs a channel the user moderates (or
  their own) — same Phase 0 consent probe.
- Poll snapshot for a late joiner: no `Channel`/`Stream` field exists;
  `Query.poll(id)` (authed) refetches by id once Hermes has named one. A
  poll already running at join surfaces on its next Hermes update
  (votes drive `POLL_UPDATE`s, so usually soon; a voteless poll may not
  surface until someone votes). Accepted for v1.
- Animated emotes need renderer support ZGUI doesn't have (first frame
  only today); protocol already carries `animated` for when it lands.
- EventSub migration trigger: if Twitch deprecates IRC login for
  third-party clients, the message model swaps transport behind
  `chat/irc.rs`'s seam — the protocol and UI do not change.
