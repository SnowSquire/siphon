# Channel points, watch streaks, and Drops

Status: design only — nothing here is implemented yet (2026-12-14). The rules
and constants are ported from measured behaviour
## Goal

The daemon already pulls streams (UI attach or recording) but earns nothing
from it: it sends no `minute-watched` heartbeat today, so watching or
recording through Siphon accrues no channel points, no watch streaks, and no
Drop progress. Add all three without disturbing the pipeline: points and
streaks from the heartbeat alone, Drops from segment traffic the pipeline
either already produces (genuine watching) or a headers-only HEAD watcher
produces on its own (farming).

## Do we need segment fetches to get the claims?

Split by reward. The claim *mutations* never need segments; two of the three
*earning* paths do not either, and the third does:

| Reward | Earn progress needs segment requests? | Claim needs segments? |
|---|---|---|
| Passive `WATCH` points | **No.** One GQL `sendSpadeEvents` `minute-watched` per minute with `player: "site"` and input `{data, repository: "twilight", encoding: "GZIP_B64"}`. Subtractive runs earned with no player and no segments; segment HEADs alone never earn points. | n/a (automatic) |
| Watch streaks | **No.** The same `minute-watched`. Counts after 3–5 events (~4 min, with the first `WATCH +10`); the first broadcast of a streak counts but pays nothing. | n/a (automatic) |
| Bonus chest (`ClaimCommunityPoints`) | n/a | **No.** It is a GQL mutation. Its gate is integrity/client identity (see Auth), not playback. |
| Timed Drops | **Yes.** Since ~Oct 2026 Twitch credits Drop minutes only while the account actually pulls the stream. A `HEAD` per new segment on a **user-bound** playback token is enough; no body is downloaded. Telemetry-only left progress flat (3→3 min in 5 min); playlist polling + deduplicated segment HEADs moved it 3→7 in the same window. | **No**, but there is nothing to claim until progress exists. |

So: points and streaks ship with **zero segment traffic**. The HEAD watcher
below exists only for Drops, and even there it is belt-and-braces for points
(miners pair one HEAD with the heartbeat; the measured requirement is only
for Drops). The design still pairs a HEAD touch with farm-mode heartbeats
where it is free, because Twitch already moved the goalposts once (Oct 2026)
and the next move would most plausibly extend the playback-session
requirement from Drops to points. Genuine pipeline watching satisfies the
playback side with real segment GETs either way — provided the playback
token is user-bound (it is, when the TV access token is sent:
`variant.rs` sends `Authorization` on `PlaybackAccessToken`).

Never trust a `204` (Spade, `sendSpadeEvents`, rufio all accept events they
discard) or a `200` from a HEAD as proof of credit. Confirmation is always
authoritative: Hermes `points-earned` pushes, `BatchGetWatchStreaks`, and
`CurrentDrop`/Inventory for Drops.

## Credit model (the constants)

From the measurements, all in `constants.rs` when implemented:

- **Two credited channels at most.** Twitch credits watch events on two
  channels at once; a third silently earns nothing (all requests still 204).
  Segment requests alone use no slot and do not slow Drop progress. A
  genuinely watched channel (UI pipeline or recording) consumes a slot.
- **Slot gate:** ≥55 s between events on one channel; a channel holds its
  slot 60 s after its last event; reservations lapse after 150 s.
- **Points:** `+10` in 5-minute steps per credited channel.
- **Streak attempts:** rounds of 15 events, 30 min rest between rounds, max
  3 rounds per broadcast, 24 h retry reset. Confirm window 10 min after the
  last event; confirmation normally arrives as a `viewer-milestones` push,
  with the streak list re-read every 45 s (instead of the ordinary 5 min)
  only as a fallback. Ordering: in-round attempts first,
  then highest streak count, then the user's channel order. One attempt is
  kept per channel; a new broadcast or a newer Twitch stamp restarts it.
- **HLS watcher:** media playlist poll every 10 s, HEADs the newest ≤6
  unseen segments, successful-only dedup capped at 256 per broadcast, poll
  budget 8 s / per-request 3 s, playback-token failures back off 60 s
  doubling to 10 min. Segment 401/403 or playlist 401/403/404/410 means the
  playback session is spent: re-resolve next poll. Segment 404 alone is
  edge roll-off and does not invalidate the session.

## Auth: TV credential only, via the UI login

Decision (2026-12-14, superseding the earlier web-first draft): the
traditional web session token is **not needed at all** — not for this
subsystem, and not as a fallback. Every login goes through the TV
device-flow path, initiated from the UI (login button, below). One
credential to store and refresh, no Kasada anywhere, and every operation
below has now been exercised under the TV credential live. The web token
field remains in `auth.json` v2 only as legacy carry-over for installs that
already have one (see the migrated-schema paragraph); nothing new should
mint, prompt for, or depend on it.

- **Legacy web session token** (existing `auth.rs` `token` field, no refresh
  path): **not required by anything in this note.** It stays loadable only so
  installs that already stored one keep today's behaviour (Hermes OAuth
  topics, authed playback) until TV enrollment replaces it; the UI never
  prompts for one again. (It was measured accepted by Hermes,
  `BatchGetWatchStreaks`, `SendEvents`/Spade telemetry and
  `PlaybackAccessToken` with no `Client-Integrity` token — now superseded:
  the TV credential below has been probed live against the same surfaces.)
- **TV device-flow credential** (new; refresh token stored alongside the web
  token in the one `auth.json` — schema v2, see below): the primary credential
  for Hermes `authenticate`, all points/streak GQL (`BatchGetWatchStreaks`,
  `RewardList`, `ChannelPointsContext`, `SendEvents`), `PlaybackAccessToken`
  minting, and the claim mutations, under the TV client id
  `ue6666qo983tsx6so1t0vnawi233wa`, which has no integrity gate:
  `ClaimCommunityPoints` and `ClaimDropRewards`. Probed live 2026-12-14: the
  TV token also authenticates Hermes (web client id in the socket URL) and
  subscribes to `viewer-milestones`/`community-points-user-v1`, its validate
  shows `expires_in: 0` with a refresh token issued, and its heartbeat credits
  points — so Hermes authenticates with the TV credential: refresh once on
  auth failure, and on continued failure fall back to public topics only
  until the user logs in again. The access token itself is runtime-only
  (exchanged from the stored refresh token at daemon start and on expiry);
  only the refresh token persists, in `auth.json`.
  This is the route the vendor
  Channel Points Miner v2 and the current miners converged on after Kasada
  made web-client claims require a browser-minted token (minting from Node
  returns a flagged `is_bad_bot` token Twitch rejects). No
  `Client-Integrity` token is minted, captured or needed anywhere in this
  subsystem. **Live-verified 2026-12-14**: bonus claims under the TV token
  (persisted mutation `46aaeebe…`, payload
  `{claim {id pointsEarnedTotal} currentPoints error}` — there is no
  `status` field) succeeded on caedrel and notdianalim, +50 each, no
  integrity token. A real Drop claim under the TV token is still the
  outstanding acceptance test (see Testing).
- **Device id:** one stable `X-Device-Id` per install, stored in the points
  state file and sent on every authed GQL request and every playback-token
  request of a farm session. (Today `variant.rs` generates a random device
  id per fetch; that is fine for anonymous playback but farm sessions must
  keep one per session, and the heartbeat must use the configured one.)

**One file, migrated schema.** The TV refresh token lives in `auth.json` —
there is no second credential file, and no web token is ever written there
again. `auth.rs` schema v1 (`{version, protection, token}`) became v2 by
adding `tvRefresh` (additive: v1 files parse as v2 with it absent, next
save rewrites at v2; the legacy `token` field is retained in the format
only so v1 files load, and new saves write it empty). Each value keeps its
own DPAPI wrapping (0600 fallback) under the file-wide `protection` flag,
so one unreadable blob loses only its own credential, and saving the TV
token preserves whatever legacy web token an old file carried. This
storage half is implemented; the device-flow enrollment behind the UI
login button (below) is phase-1 work.

No TV credential, no account (`config.account` unset): every feature in this
note stays off and the daemon behaves exactly as today. That degradation
rule already exists in `auth.rs`; keep it.

## Hermes changes (`hermes.rs`)

1. New `Topic::CommunityPointsUser(user_id)` and
   `Topic::ViewerMilestones(user_id)` (`viewer-milestones.<user_id>`, OAuth),
   subscribed only when a TV credential and account user id are present.
2. `authenticate` on `welcome`, before subscribing the OAuth topics, and gate
   those subscribes on `authenticateResponse: ok`. Public topics keep
   today's immediate-subscribe behaviour. (Protocol reference:
   `../twitch-hermes-docs/docs/protocol.md`.)
3. `handle_notification` arms for the new topics:
   - `community-points-user-v1`: `points-earned` (`WATCH` = ledger + slot
     evidence; `WATCH_STREAK` = confirm the attempt immediately),
     `points-spent` (ledger), `claim-available` (enqueue a claim job;
     idempotent by claim id, persisted like the TS CLI's `claim_events`).
   - `viewer-milestones`: this is what updates the web client's streak list
     live (verified in the client bundle, `useViewerWatchStreaks`):
     `viewer-milestones-update` with `event_type: "achieved"`, `channel_id`,
     `watch_streak_value` — remove the channel from `NEEDS_PROGRESS`, or set
     its row to `{value: watch_streak_value, achievedAt: now, state: ACTIVE,
     isSuspended: false, expiresAt: null}` in `ALL`; and `streak-recovered`
     with the same value fields after a break. Subscribing here makes streak
     confirmation a push, so the 45 s confirm re-reads of the list are only a
     fallback for a dead socket, not the normal path.
   Skip `onsite-notifications` in v1: the streak list supersedes break
   notices, and the TS CLI's notice-regex path was the brittle part.

## GQL additions (`gql.rs`)

Generalise `post()` into an authed variant (headers: TV `Client-ID`,
`Authorization: OAuth <TV access token>`, `X-Device-Id` — no
`Client-Integrity` header anywhere). Operations, all raw query strings except where a persisted
hash already exists in-tree:

- `BatchGetWatchStreaks($filter)` — filters `ALL` and `NEEDS_PROGRESS`.
  `NEEDS_PROGRESS` can name a channel that just went offline; cross-check
  `ChannelDetail.live`/`stream_id` before farming it. `expiresAt` was empty
  on every streak in the reference account sample, due or not — do not build
  deadlines on it; due-ness is the filter.
- Spade telemetry. Primary: direct POST to the `spade.twitch.tv/track` URL
  scraped from the channel page's settings script (base64 JSON array, no
  compression dependency — the daemon has no gzip today), the path the vendor
  miner and Cyex use. Fallback if that stops crediting: GQL `SendEvents`
  with `input {data, repository: "twilight", encoding: "GZIP_B64"}`
  (gzipped base64; needs a flate2 decision) — the path the spike proved and
  the TS CLI uses. Either way the event needs `player: "site"`, `user_id`,
  `channel_id`, `broadcast_id`, `channel`, `game`/`game_id`, `logged_in`.
- `PlaybackAccessToken` — reuse `variant.rs` (persisted hash already there).
  Farm sessions must check the token JSON actually carries a non-null
  `user_id`; an anonymous token earns no Drops and must not count as healthy.
- `ChannelPointsContext` (persisted hash already in the TS CLI) for balance
  and `availableClaim` catch-up on `stream-up`/baseline.
- Drops (phase 2+): `CurrentDrop` for authoritative progress and
  `ClaimDropRewards` for claiming. Campaign discovery (`Inventory`) hashes
  live in the sibling `../twitch-gql-queries` catalog; verify each live
  before use rather than trusting the catalog blindly.

## The watchpoints module (new `crates/daemon/src/watchpoints.rs`)

Owned by the app loop like `Baseline` and the registry: state on `App`,
work as `spawn_job`s returning new `JobDone` variants, deadlines checked from
the loop tick. One 20 s cycle:

1. Maybe refresh the streak list (5 min ordinary, 45 s while an attempt
   awaits confirmation). Settle attempts against it; persist changes.
2. Compute due streak channels (list-driven; local credit-age fallback only
   when the list read fails). Reserve their slots.
3. Pick credited channels (≤2): due first — they preempt — then sticky
   fillers in config order, rotating after the slot interval in
   `constants.rs`. A pipeline-active channel (UI attach or recording, via a
   new registry query) is always a credited candidate and consumes its slot
   like any other; this is what makes genuine watching earn points.
4. Per credited channel: HLS `poll_if_due` (below; skipped entirely when a
   pipeline is already pulling that channel's segments — the scheduler's
   segment dispatch is stronger evidence), then claim a slot and send the
   Spade heartbeat ≤1/min. If the channel is streak-due, record the event
   on its attempt and persist.

Segment-dispatch evidence: the scheduler already dispatches live segments
for pipeline channels; the watcher only needs "segments flowed for this
channel since the last heartbeat" from the registry/scheduler counters, not a
new polling path. Farm mode (no pipeline) is driven by the tick alone.

Persistence: one `points.json` in the state dir (`siphon_shared::store`),
holding the stable device id, per-channel attempts, and claim ids. Writes are
low-frequency (per event/round/claim) and go through the existing async
save pattern. No secrets live there: the TV refresh token is in `auth.json`
(v2, above; legacy web-token field aside), and `points.json` holds only the
device id, attempts and claim ids.

## The HLS farm watcher (`hlsWatch` equivalent, inside `watchpoints.rs`)

For credited channels with no pipeline:

- Resolve once per broadcast: `PlaybackAccessToken` (authed) → usher v2
  master with `variant.rs`'s full web-player parameter set
  (`supported_codecs`, `transcode_mode=cbr_v1`, `include_unavailable`, … —
  a bare `sig`/`token` URL can hide renditions) → lowest-bandwidth.
  Quality entitlement rides on the user-bound playback token and is
  preserved under the TV credential: tested 2026-12-14, a Turbo/Prime-class
  account's TV token returns the `1440p60` variant on recrent and caedrel
  where anonymous returns capped at `1080p60`, with identical lists
  otherwise. Do not "simplify" the usher URL or drop the auth header.
  *video* variant. `Variant` has no bandwidth field today; add one to the
  parse (or choose by kind/resolution) — do not take the last line, usher's
  order is not by quality.
- Every 10 s: GET the media playlist through the existing `http::Client`
  (it already has `head_with` and timeouts), parse segment URIs with a
  strict little parser beside `playlist.rs` (tag-paired URIs only, CDN host
  allowlist `*.ttvnw.net`/`*.jtvnw.net`/`*.twitch.tv`, signed URLs never
  logged), HEAD the newest ≤6 unseen segments. No spool, no arena, no
  downloader involvement.
- Budgets are checked *between* requests against an 8 s deadline so the
  single reactor thread is never stalled; per-request timeouts reuse the
  existing `http::timeout` helper. All of this runs as a job, never inline
  in the tick.
- Reset on broadcast change or `stream-down`; token backoff state lives in
  the session, exactly as measured (a suppressed poll must not re-arm the
  backoff — bug found and fixed in the TS port's tests).

## Drops collector (phased)

- **Phase 1 (this note's core):** points + streaks + bonus claims. No segment
  traffic except genuine pipeline watching.
- **Phase 2:** the HLS farm watcher above + `CurrentDrop` progress reads +
  `ClaimDropRewards` for a config-selected channel/game. Switch away when
  the channel goes offline or progress stays flat while polls succeed
  (the reference miners' "not crediting" fast-switch): rotate channel
  before rotating transport.
- **Phase 3:** campaign discovery/selection (`Inventory`), priority rules,
  and the points/Drops UI (streaks, balance, next-claim). This is a product
  feature, not a transport one; keep it out of the watchpoints module's
  first cut. (The login button is phase 1, above — it is the prerequisite
  for the credential, not part of this UI.)

## Config, settings, UI

Daemon-side toggles live with the other persisted state; per-channel opt-out
belongs in `points.json`, not a `Channel` schema migration. UI exposure
(streak count/due, balance, next-claim) is phase 2: new `ChannelView` fields
in `siphon-shared`'s riffle protocol, both sides together, plus settings
switches. Phase 1 surfaces only channel log lines through the existing bus,
like every other per-channel event.

**Login button (phase 1 — it is the prerequisite, not phase-2 UI).** Top
right of the header. Signed out it reads "Log in" and starts TV device-flow
enrollment: a daemon intent returns the device code and verification URL,
the button/panel displays the code and polls status over the existing
update bus, and completion caches `config.account` (validate under the new
access token) and stores the refresh token in `auth.json`. Signed in it
shows the account's display name (avatar when cached — the snapshot
already carries `config.account`, so display needs no protocol change);
clicking opens a small account menu: who is logged in, credential
presence/refresh state, and Log out, which clears `tvRefresh` and
`config.account`. Login start/status/logout intents are new Riffle protocol
surface, landed both-sides-together in `siphon-shared` when implemented.
No web-token prompt exists anywhere in the UI.

## Testing

- Pure unit tests beside the module, mirroring the TS CLI's suites: slot
  gate timing, streak attempt transitions (rounds/rest/max, settle on count
  move, payout-less first count), playlist parsing (malformed/off-host
  rejection), HLS session behaviour against a fake transport (dedup, poll
  budget, token backoff timing).
- `servermock/`: extend the mock edge with the points GQL operations, a
  Hermes points topic pushing `points-earned`/`claim-available`, and
  usher/playlist/segment routes, so the offline dev loop
  (`--debug`, `SIPHON_HERMES_URL`) exercises the whole path without Twitch.
- Live smoke checklist, in order, each against authoritative reads:
  1. Spade-only: `WATCH +10` push within ~5 min on one credited channel.
  2. Streak: `BatchGetWatchStreaks` count moves after 3–5 events on a due
     channel; a second channel credited concurrently; a third earns nothing.
  3. Bonus claim: `+50 CLAIM` under the TV credential, no integrity token.
  4. Drops A/B: `CurrentDrop` minutes flat with telemetry only, advancing
     with the HEAD watcher on; then a real claim lands in Inventory.
  5. Genuine watch: watch/record a channel in Siphon, confirm points accrue
     and no extra farm channel is credited beyond the two slots.

## Risks and open questions

- Twitch changes this server-side without notice (the Oct 2026 Drops change
  is the precedent). Every loop here therefore confirms against
  authoritative reads and treats transport success as a hint, never proof.
- `BatchGetWatchStreaks.expiresAt` semantics for an at-risk streak are
  unknown; due-ness from the filter is the only reliable signal today.
- The TV-credential claim path is proven by other miners, not yet by this
  codebase; phase 1 is not done until checklist item 3 passes live.
- Multi-view genuine watching: if the UI pulls 3+ channels, only two can be
  credited. Decide the precedence (attach order is the obvious default) and
  make the slot gate own it, so the farm lane never double-sends.
- `Variant` needs a bandwidth field for lowest-variant selection (see
  above); `get_variants`' authed token path already exists for genuine
  watching.
- Account safety: this is the same grey area as every miner referenced
  above. Everything is gated on the user having logged in via the TV
  device flow at all, and bonus/Drops claims stay behind the TV credential
  only — never a minted-from-Rust Kasada token, and no web-token or
  manual-integrity fallback path to retain.
