# Twitch chat platform surfaces — inventory and Siphon gap map

Status: survey compiled **2026-12-15**. Scope is **Twitch's own chat surfaces only** — IRC,
Helix, EventSub, the web client's GQL/Hermes private surfaces, and the channel-points/stream
reward objects that appear in chat. Third-party emote providers (7TV/BTTV/FFZ) are out of scope;
they are mentioned only where they share a code path with a Twitch feature.

Siphon status is read from the **working tree** on 2026-12-15 (which includes uncommitted
BTTV-personal-emote and FFZ-effect work in `chat/emote.rs`, `chat/bttv.rs`, `protocol.rs` and
`crates/ui/src/app.rs`). "Notes say X but code does Y" is called out explicitly where the
implementation is narrower than `notes/chat.md`.

## How to read this document

- Status legend: **I** = implemented in the files; **P** = partial / narrower than the surface;
  **M** = missing; **O** = out of scope.
- Evidence tags: **[LIVE 2026-12-15]** = a live probe *recorded by the maintainer* in
  `notes/chat.md` or `notes/points-and-drops.md` (I did not re-run these probes); **[DOCS
  2026-12-15]** = current Twitch developer documentation; **[COMMUNITY]** = forum/client-source
  evidence, not guaranteed by Twitch. All source URLs are in [Sources](#sources).

## Feature inventory

| Feature | Surface / API | Key wire fields / behaviour | Auth / limits | Siphon | Gap / notes |
|---|---|---|---|---|---|
| IRC over WebSocket endpoint | `wss://irc-ws.chat.twitch.tv:443` (non-SSL WS decommissioned 2025-08-15) [S1][S15] | Multiple CRLF-delimited lines per text frame; server may reorder and duplicate lines | `chat:read` | **I** | `CHAT_URL` in `constants.rs`; `SIPHON_CHAT_URL` dev override. `irc::split_frames` tolerates bare LF. |
| IRC handshake | `PASS oauth:<token>` then `NICK <login>` (order matters); `001` welcome; numerics 002/003/004/375/372/376 [S1] | `GLOBALUSERSTATE` follows welcome; wrong order → `NOTICE * :Improperly formatted auth` | user token + login name | **I** (handshake), **M** (auth-failure notice) | `start_chat_connect` sends PASS/NICK blind; `NOTICE *` has no channel so `on_notice` only logs it — no "login failed" state. |
| IRC capabilities (CAP REQ) | `twitch.tv/tags`, `twitch.tv/commands`, `twitch.tv/membership` [S1] | `CAP * ACK` / `CAP * NAK` reply | — | **P** | Requests commands+tags; deliberately skips membership (JOIN/PART floods, suppressed above 1000 users). ACK/NAK not parsed; CAP REQ and PASS/NICK are sent as three lines in one batch without waiting for negotiation. |
| `PING` / `PONG` | IRC | `PING :tmi.twitch.tv` → identical `PONG` | — | **I** | `handle_irc_line("PING")`, immediate send. |
| `RECONNECT` | IRC | Server asks client to reconnect and rejoin rooms | — | **I** | `chat_disconnect("chat-reconnect")` + backoff; rooms fall back to `Joining`. |
| `001` welcome / join completion | IRC | `001`, `353`, `366`, `JOIN`, `USERSTATE`, `ROOMSTATE`; order not guaranteed [S1] | — | **I** | `001` sets `welcomed`; `JOIN`/`366` mark room `Joined`; `USERSTATE`/`ROOMSTATE` also mark joined. |
| Room join / part | `JOIN #login[,#login…]`, `PART #login` [S1] | 100 concurrent rooms per account; 20 join attempts / 10 s; 20 auth attempts / 10 s [S3] | above | **P** | `CHAT_ROOM_LIMIT = 100`; union of per-connection desired sets; 0→1 join, 1→0 part. **Join-rate limit not enforced** (all JOINs sent in one pass; the wall is ≤9 so safe in practice; auth backoff 0.5–15 s is not a 20/10 s token bucket). |
| `PRIVMSG` inbound | IRC tags [S2] | `id`, `user-id`, `display-name`, `color`, `badges`, `badge-info`, `emotes`, `bits`, `first-msg`, `returning-chatter`, `flags`, `tmi-sent-ts`, `room-id`, `client-nonce`, reply tags, shared-chat tags | `chat:read` | **I** (core), **P** (tags) | Reads id/user/display/color/badges/emotes/bits/first-msg/ts/reply/source. **Ignores** `returning-chatter`, `flags` (AutoMod/mod flags), `badge-info`, `client-nonce` (no own-send correlation), and does not sanity-check `room-id` against the room. |
| `/me` action | `PRIVMSG` body `\x01ACTION …\x01`; emote ranges relative to the wrapper [S1][S2] | `ChatKind::Action`, wrapper stripped, emote ranges shifted by 8 | `chat:edit` to send | **I** | Inbound `on_privmsg`; outbound `handle_chat_send` for `/me `. |
| Twitch emote ranges | `emotes=25:0-4,12-16/1902:6-10` (id → inclusive ranges) [S2][S17] | Ranges index the message; astral emoji count 2 units — UTF-16 indexing is the practical answer [S16][COMMUNITY]; docs do not specify the unit | — | **I** | `irc::parse_emotes` + `utf16_range`, unit-tested with an astral character (`notes/chat.md` records the probe decision). End index is converted to exclusive byte range. |
| Emote images | `https://static-cdn.jtvnw.net/emoticons/v2/{id}/{format}/{theme}/{scale}` [S9] | global / channel / subscriber / bits / prime / turbo / channel-points / hype-train emotes all arrive as ranges; `format` = static or animated; scales 1.0/2.0/3.0 | public image CDN | **P** | `twitch_image_url` hardcodes `static/light/2.0` — every Twitch emote (including animated and dark-theme variants) renders as its first light frame. Helix emote APIs are not called; no need for reading ranges, but no picker/composer emote list. |
| Animated emotes | Helix `format: ["static","animated"]` [S9] / EventSub `emote.format` [S11] | Animated GIF/WebP rendition per emote | — | **P** | Protocol carries `animated: bool`; ZGUI renderer only draws first frame. |
| Cheermotes / Bits | `bits` tag + `cheer100` tokens; Helix `GET /helix/bits/cheermotes` [S2][S10] | `prefix`, tier `min_bits/id/color`, animated+static images keyed by dark/light and size; `type` global/channel_custom/sponsored | public endpoint (app or user token) | **P** | `bits: Option<u32>` is parsed and shown as a `◆N` text chip; no cheermote images, no tier selection. |
| Chat badges (sets + versions) | `badges=moderator/1,subscriber/12,bits/1000` + `badge-info` [S2] | `{set_id, version, info}`; Helix `GET /helix/chat/badges[/global]` maps set/version to 18/36/72 px image URLs [S9] | public endpoint | **P** | `parse_badges` → `ChatBadge{set,version}`; UI renders known sets as **text chips**, unknown sets dropped. `badge-info` (subscriber months) ignored. |
| Badge images / click actions | Helix Get Global/Channel Chat Badges [S9] | `image_url_1x/2x/4x`, `title`, `description`, `click_action`, `click_url` | app/user token | **M** | No badge fetch, cache, or image rendering. |
| Username colors | `color=#RRGGBB` tag; Helix `GET/PUT /helix/chat/color` [S2][S9] | Empty when never set; named colors for non-Turbo/Prime; hex for Turbo/Prime | `user:manage:chat_color` to change | **I** (display), **M** (change) | `parse_color` → `ChatColor::Twitch(u32)`; UI falls back to dim grey. Helix color endpoints unused. |
| First-time chatter | `first-msg=1` [S2] | Per-message flag | — | **I** | `ChatMsg.first_msg`; UI highlights row. |
| Returning chatter | `returning-chatter=1` [S2] | Per-message flag | — | **M** | Tag is parsed generically but never read into the model. |
| Moderation / AutoMod flags | `flags=0-6:S.7` [S2] | Per-character flag codes (AutoMod hold, etc.) | mod-only details | **M** | Not read. Siphon's `matcher.rs` is a local word filter, not Twitch AutoMod. |
| Replies | `reply-parent-msg-id/-user-id/-user-login/-display-name/-msg-body`, `reply-thread-parent-msg-id/-user-login` [S2] | Direct parent + thread root; body may be truncated by Twitch; web client prepends `@ParentName ` to text, which clients strip for display | — | **I** | `ReplyRef` with both levels; parent resolved from ring or tag snapshot; composer sends `reply-parent-msg-id` only; thread panel groups by root. |
| Sending a reply | `@reply-parent-msg-id=<id> PRIVMSG #chan :body` [S1] | Body sent as typed — no `@Name` prefix (that would double-notify) | `chat:edit` | **I** | `build_send_line`; replies to `local:` synthetic ids and deleted parents are refused. |
| Mentions in message text | EventSub `fragments[].mention{user_id,user_name,user_login}` [S11]; IRC has no mention tag | `@login` in text | — | **P** | `ChatSegment::Mention` is produced by textual token detection, not Twitch's id-bearing mention fragments; no mention notification semantics. |
| Shared chat (source attribution) | IRC `source-id`, `source-room-id`, `source-badges`, `source-badge-info`, `source-only`; EventSub `source_broadcaster_user_*`, `source_message_id`, `source_badges`, `is_source_only` [S1][S11] | Each room gets a **copy with its own `id`**; `source-id` is the original; extra rooms do not count against the 100-room join limit [S3] | — | **P** | Reads `source-room`/`source-room-id` into `SharedSource` and shows `(login)` in the sender line. Ignores `source-id`, `source-badges/-info`, `source-only`. Replies always use the room-local copy id (correct). |
| Shared chat session lifecycle | EventSub `channel.shared_chat.begin/update/end`, Helix `GET /helix/chat/shared_chat_session` [S11][S15] | Session participants; session changes | `moderator:read:chatters` or broadcaster | **M** | No session awareness; only per-message source tags. |
| GIF messages | IRC `gifs=0-33\|id\|url` tag (added 2026-07-17); EventSub `fragments[].type = "gif"` with full URL that must not be modified [S15][S11] | URL + id + position | — | **M** | Not parsed; a GIF message renders as its plain-text bracket body. |
| `USERNOTICE` — sub / resub | `msg-id=sub\|resub`, `msg-param-cumulative-months`, `streak-months`, `should-share-streak`, `sub-plan`, `is-free-trial` (2026-12-11) [S2][S15] | `system-msg` + optional trailing text | — | **P** | Renders a generic `ChatKind::Notice("sub"/"resub")` row from `system-msg`/trailing; **`msg-param-*` are not kept**, so months/tier/streak are lost. |
| `USERNOTICE` — subgift / gift events | `subgift`, `submysterygift`, `giftpaidupgrade`, `anongiftpaidupgrade`, `rewardgift`, `communitypayforward`, `standardpayforward` [S2] | `msg-param-recipient-*`, `promo-*`, `sender-*`, `gift-months` | — | **P** | Same generic Notice row; no per-type structured rendering. ("payforward" ids are community/older-client values; EventSub uses `pay_it_forward`.) |
| `USERNOTICE` — raid / unraid | `raid` + `msg-param-displayName/-login/-viewerCount`; `unraid` [S2] | Raid size and source broadcaster | — | **P** | Generic row; no raid card, no viewer count. |
| `USERNOTICE` — announcement | `msg-id=announcement`, trailing text (`system-msg` empty), `msg-param-color` (EventSub `announcement.color` blue/green/orange/purple/primary) [S2][S11] | Highlighted banner in web chat | moderator/broadcaster to send | **P** | Recognised as `ChatKind::Announcement` (UI label "Announcement") but no color/banner treatment. |
| `USERNOTICE` — viewermilestone (Watch Streak) | `msg-param-category=watch-streak`, `-id`, `-value` [S2][S15] | Streak count in chat | — | **P** | Generic Notice row; the daemon's streak engine gets authoritative confirmation from Hermes instead (see Watch streaks). |
| `USERNOTICE` — bitsbadgetier | `msg-param-threshold` (100/1000/…) [S2] | Bits badge earned | — | **P** | Generic row; threshold not parsed. |
| `USERNOTICE` — modiversary | `msg-param-months` (2026-06-18) [S2][S15] | Mod-anniversary notice | — | **P** | Generic row. |
| `USERNOTICE` — sharedchatnotice | `msg-id=sharedchatnotice`, `source-msg-id` [S2][S15] | Shared-chat system notice | — | **P** | Generic row; `source-msg-id` ignored. |
| `USERNOTICE` — charity / gifted drops | EventSub `charity_donation`, `gifted_drops_summary`, `shared_chat_gifted_drops_summary` (2026-10-01) [S15][S11] | Donation amount/currency; drops summary | — | **M** | No IRC msg-id mapping implemented. |
| `CLEARCHAT` (room clear / user clear / timeout) | `target-user-id`, `ban-duration`, `room-id`, trailing login [S2] | Full clear, or tombstone all messages of one user; `ban-duration` means timeout | — | **P** | Tombstones by user id or whole ring; **`ban-duration` ignored**, no timeout/ban state exposed to UI. |
| `CLEARMSG` (single delete) | `target-msg-id`, `login` [S2] | Tombstone one message | — | **I** | Deleted flag + dimmed placeholder; republish replaces row by `(channel,id)`. |
| Room modes via `ROOMSTATE` | `slow`, `followers-only` (minutes, −1 = off), `emote-only`, `subs-only`, `r9k`/`r9k-v2` [S2] | Emitted on join and on every setting change; EventSub sends one event per changed setting [S11] | — | **I** | `RoomModes{slow_seconds, followers_only, emote_only, subs_only, r9k}`; header hints in composer. |
| Chat settings (authoritative / mod-only) | Helix `GET/PUT /helix/chat/settings`: `slow_mode_wait_time`, `follower_mode_duration`, `subscriber_mode`, `emote_mode`, `unique_chat_mode`, `non_moderator_chat_delay(_duration)` [S7][S9] | Unique-chat requires messages to be unique and >9 chars [S5] | `moderator:read:chat_settings` / `moderator:manage:chat_settings` | **P** | ROOMSTATE covers the five viewer-visible modes; no Helix read/update, no non-moderator delay. |
| `USERSTATE` (own roles) | `mod`, `vip`, `subscriber`, `turbo`, `emote-sets`, `badges`, `color` [S2] | Sent on join and after own PRIVMSG | — | **P** | Only `mod`/`vip` read (pin menu gating); subscriber/turbo/emote-sets ignored. |
| `GLOBALUSERSTATE` | `emote-sets=0,33,…`, `badges`, `user-id`, `user-type` [S2] | Post-auth global identity | — | **M** | No handler arm — parsed generically then ignored. Own Twitch emote-set ids unused (ranges do not need them for display). |
| `NOTICE` send failures | `msg-id` only — `msg_ratelimit`, `msg_duplicate`, `msg_slowmode`, `msg_banned`, `msg_emoteonly`, `msg_followersonly*`, `msg_subsonly`, `msg_r9k`, `msg_requires_verified_phone_number`, `msg_verified_email`, `msg_timedout`, `msg_rejected*`, `msg_bad_characters`, `msg_channel_blocked`, `msg_channel_suspended`, `tos_ban`, `unrecognized_cmd`, plus room-state on/off ids [S2] | Compare `msg-id`, never the human text | — | **P** | `notice_text()` maps 10 ids; everything else is a generic "Chat notice (id)" line in the composer; channel-less notices (auth failures) are only logged. |
| Send message (IRC) | `@client-nonce=<n> PRIVMSG #chan :body` [S1] | 500-char cap, no CR/LF; Twitch never echoes own PRIVMSG back (only USERSTATE) [S1]; id-less own messages are unavoidable | `chat:edit` | **I** | Synthetic `local:<nonce>` id, `own=true`, Reply disabled on it. |
| Send message (Helix) | `POST /helix/chat/messages` with `broadcaster_id`, `sender_id`, `message`, `reply_parent_message_id`, `for_source_only`, `pin` [S9] | Returns `message_id`, `is_sent`, typed `drop_reason` (19 codes); app token needs `user:write:chat`+`user:bot`+`channel:bot` or mod status | `user:write:chat` | **M** | Siphon uses IRC (the web client's own path) instead. |
| Send-and-pin | IRC has no `/pin`; GQL `sendPinnedChatMessage` (web client) or Helix send with `pin: true` (20-minute pins) [S9] | Moderator/broadcaster only; cannot combine with reply | `moderator:manage:chat_messages` on Helix | **I** (GQL), **M** (Helix) | Composer `/pin <text>` calls the GQL mutation. |
| Outbound rate limits | 20 msg/30 s regular; 100/30 s for broadcaster/mod/VIP; 1 msg/s/channel; verified bots 7500/30 s; exceeding → ignored for 1 h [S3] | Per user, not per app instance | — | **I** | `SendGate`: conservative 1.5 s global + 1 s/channel spacing, bounded queue (10); stricter than Twitch's normal bucket, no 100/30 s fast path. |
| Join/auth rate limits | 20 joins/10 s, 20 auth attempts/10 s; verified bots 2000/200 (200 auth) [S3] | — | — | **M** | Not enforced; safe at ≤9 rooms but worth a bucket if the wall grows. |
| Scopes for IRC | `chat:read` (receive), `chat:edit` (send) [S8] | Older names (`channel_read`, `user_read`, …) still present in `TV_SCOPES` | — | **I** | `TV_SCOPES = "channel_read chat:edit chat:read …"`; `LoginState.scopes` gates the composer and explains "needs a fresh sign-in" for pre-`chat:edit` tokens. |
| Opt-in scopes for Chat-on-EventSub | `user:read:chat`, `user:write:chat`, `user:bot`, `channel:bot` [S7][S8] | User token needs only `user:read:chat`/`user:write:chat`; app token additionally needs `user:bot` for the chatter and `channel:bot` from the broadcaster (not needed for broadcaster/mod) | — | **M** | No EventSub socket or bot scopes; no migration path yet. |
| Anonymous read (`justinfan…`) | IRC allows anonymous login without scopes [COMMUNITY] | Read-only, no USERSTATE | none | **M** | Signed out, chat does not connect in v1 (`chat_ready()`); public cards still render from Hermes/GQL. |
| Pinned message display | Hermes `pinned-chat-updates-v1.<channel>` (`pin-message`/`update-message`/`unpin-message`) + GQL `GetPinnedChat` snapshot on join [S18] | Full pin object: `id`, message content fragments, `pinned_by`, `starts_at/updated_at/ends_at` | public topic + unauthenticated snapshot | **I** | **[LIVE 2026-12-15]** snapshot answered unauthenticated with a real mod pin; full lifecycle (pin → update → unpin → re-pin) captured; default pin = 20 min. Card enrichment from ring copy where available. |
| Pin actions | GQL `pinChatMessage`, `updatePinnedChatMessage`, `unpinChatMessage` (web client shape) [S18] | 30..=1800 s durations; server-side role checks; pin id distinct from message id | TV identity, no Helix scopes needed | **I** | **[LIVE 2026-12-15]** shapes recovered by schema probing; end-to-end on a mod channel is still an open consent probe. |
| Pinned Chat Helix APIs | `GET/PIN/UPDATE/UNPIN /helix/chat/pinned_chat_messages` / `POST /helix/chat/messages{pin:true}` [S9][S15] | GA since 2026-05-29; `channel:bot`/`user:bot`/`moderator:manage:chat_messages` | — | **M** | GQL path works but is private/undocumented; Helix is the supported surface. |
| Cheer pins | `pinned-chat-paid-*` tags on PRIVMSG (community/observed) | Paid cheer pin appears as a message with a paid-pin tag | — | **P** | Rendered as an ordinary message with a bits chip; whether Hermes also carries cheer pins is an open probe in `notes/chat.md`. |
| Predictions display | Hermes `predictions-channel-v1.<channel>` + GQL `channel(id){activePredictionEvents,lockedPredictionEvents}` [S18] | `id/title/status/outcomes{total_points,total_users,top_predictors}`, window/lock/end timestamps, `winning_outcome_id`; one active per channel | public topic + unauthenticated snapshot | **I** | **[LIVE 2026-12-15]** snapshot verified against a real locked prediction, signed in and out. |
| Own prediction bet / result | Hermes `predictions-user-v1.<account>` (OAuth-gated) + snapshot `self.prediction` [S18] | `outcome_id`, `points`, `result{type,points_won,is_acknowledged}` | TV identity + OAuth topic | **I** | Card marks "your pick" and shows win/refund. `acknowledgePredictionResult` mutation is **not** sent. |
| Place a prediction bet | GQL `makePrediction` (web client) [S18] | `{eventID, outcomeID, points, transactionID}`; typed errors incl. `MUST_ACCEPT_TOS`, `NOT_ENOUGH_POINTS`, `EVENT_NOT_ACTIVE`, `RATE_LIMITED` | TV identity | **I** | **[LIVE 2026-12-15]** 10-point bet succeeded after the account accepted prediction TOS on web; full create → lock → cancel → refund lifecycle captured on Hermes. |
| Prediction management | GQL `createPredictionEvent`/`lockPredictionEvent`/`resolvePredictionEvent`/`cancelPredictionEvent`; Helix `GET/POST/PATCH /helix/predictions`; EventSub `channel.prediction.begin/progress/lock/end` [S9][S13] | Outcomes blue/pink (>2 → all blue), `top_predictors{channel_points_used,won}` | `channel:manage:predictions` | **M** | Viewer-only feature by design; no card action area for create/lock/resolve/cancel and no documented EventSub path. |
| Polls display | Hermes `polls.<channel>` [S18] | `title`, choices, `votes/bits_votes/channel_points_votes`, status, duration, multi-choice | public topic | **P** | Display-only card. |
| Poll snapshot / vote | `Query.poll(id)` (raw GQL, authed); `voteInPoll` mutation; Helix `GET/POST/PATCH /helix/polls`; EventSub `channel.poll.begin/progress/end` [S9][S12] | No `Channel`/`Stream` active-poll field exists; poll `end` fires twice (completed/terminated then archived) — dedupe by `id` | `channel:read:polls` / `channel:manage:polls` | **P** | Accepted gap: a poll already running at join appears only on its next Hermes update; no voting. |
| Channel points balance / earnings | Hermes `community-points-user-v1.<account>` (`points-earned`, `points-spent`, `claim-available`) + GQL `ChannelPointsContext`, `SendEvents` (`minute-watched`) [S18][notes/points-and-drops.md] | TV credential + Switch client id, no Kasada/Client-Integrity; ≤2 credited channels; `+10` per 5 min; confirm via Hermes, never transport status | TV token | **I** | **[LIVE 2026-12-14/15]** implemented in `watchpoints.rs` (the "design only" line in `notes/points-and-drops.md` is stale). Balance is on the Riffle snapshot. |
| Bonus claim | GQL `ClaimCommunityPoints` [notes/points-and-drops.md] | TV token; +50 observed | TV token | **I** | `[LIVE 2026-12-14]`. |
| Watch streaks | Hermes `viewer-milestones.<account>` + GQL `BatchGetWatchStreaks` + IRC `viewermilestone` USERNOTICE [S2][notes/points-and-drops.md] | `event_type: achieved`/`streak-recovered`, `watch_streak_value`; rounds of 15 events, 30 min rest, max 3/broadcast | TV token | **I** | `viewer-milestones` is OAuth-gated; `achieved` confirms attempts immediately. |
| Drops progress / claim | GQL `CurrentDrop`, `ClaimDropRewards`, `Inventory`; HLS segment HEAD watcher [notes/points-and-drops.md] | Since ~Oct 2026, minutes credited only while the account pulls segments | TV token | **M** | Deferred/unscheduled; no HLS farm watcher, no drop UI. A real claim under the TV token is still the outstanding acceptance test. |
| Hype Train | EventSub `channel.hype_train.begin/progress/end` **v2**, Helix `GET /helix/hype_train/status` [S14][S15] | `total/progress/goal/level`, `top_contributions{bits,subscription}`, `type` regular/golden_kappa/mythic/treasure, shared participants | `channel:read:hype_train` | **M** | No IRC command carries a hype train; would need EventSub or a Helix poll. Legacy event/API versions were withdrawn 2026-02-05. |
| Whispers | IRC `WHISPER` (community), Helix `POST /helix/whispers`, EventSub `user.whisper.message` [S6] | 500 chars first contact / 10 000 thereafter; verified phone; 40 recipients/day, 3/s, 100/min; may be silently dropped | `user:read:whispers` / `user:manage:whispers` | **M** | No WHISPER handler, no send, no EventSub subscription. Explicitly out of the v1 plan in `notes/chat.md`. |
| Moderation actions (ban/timeout/delete/clear) | Helix `/helix/moderation/bans`, `/chat`, `/automod/message`; EventSub `channel.moderate(v2)`, `channel.ban/unban`, `channel.chat.message_delete`, `channel.chat.clear*` [S5][S11] | Receive side is CLEARCHAT/CLEARMSG; acting needs moderator scopes (`moderator:manage:banned_users`, `moderator:manage:chat_messages`, …) | moderator/broadcaster | **P** | Read/tombstone only; no ban/timeout/delete UI actions. Explicitly out of the v1 plan. |
| AutoMod hold / allow / deny | EventSub `automod.message.hold(v2)` / `update(v2)`, Helix `POST /helix/moderation/automod/message` [S5] | Held messages are invisible to ordinary viewers; private blocked terms produce no notification | `moderator:manage:automod` | **M** | No hold queue. |
| Chatters list | Helix `GET /helix/chat/chatters` [S9] | Only broadcaster/mod can read; paginated, delayed | `moderator:read:chatters` | **M** | No membership cap requested, so no chatter list. |
| Chat Bot Badge / bot identity | Helix Send Chat Message with **app** token + `user:bot` + `channel:bot` or mod status [S3] | Bot badge replaces global vanity badge; appears under "Chat Bots" in Users in Chat | app token + opt-in scopes | **M** | Siphon sends as the signed-in user over IRC, so it cannot earn the bot badge/classification. |
| Own-message echo handling | IRC never echoes own PRIVMSG; USERSTATE has no body [S1] | Synthetic id, no server id to reply to | — | **I** | Documented and enforced (`local:` ids cannot be replied to). Helix send would return a real `message_id` — one reason to migrate later. |
| Message ring / reconnect snapshot | Siphon-specific | 200-message ring, last 100 in `Snapshot.chat_rooms`; updates keyed `(channel,id)` | — | **I** | Enrich/delete republishes replace in place; UI dedupes by id. |

## Transport, auth and limits in detail

Twitch now explicitly recommends **EventSub + Helix** over IRC: "IRC has limited features" and
is "more complicated to parse"; the IRC Concepts docs still describe the wire protocol in full
[S1][S7]. Siphon deliberately uses IRC because one socket can watch the whole wall (≤9 rooms)
without a subscription per channel and without the `user:read:chat` opt-in the TV device-flow
credential may not carry. The trade-off is that every newer chat surface (chat settings,
AutoMod holds, shared-chat session lifecycle, bot identity, typed send drop reasons, message
fragments with mentions/cheermotes/GIFs) lives on EventSub/Helix and is unreachable from the
current socket.

`TV_SCOPES` (`constants.rs`) is `"channel_read chat:edit chat:read user_blocks_edit
user_blocks_read user_follows_edit user_read"`. `chat:read`/`chat:edit` are the only IRC scopes
[S8]. The newer opt-in scopes for Chat-on-EventSub are `user:read:chat` (subscribe),
`user:write:chat` (send), `user:bot` (act as a user from an app token) and `channel:bot`
(broadcaster's grant) [S7][S8]; Siphon requests none of them.

Rate limits [S3]: 20 messages/30 s (100 for broadcaster/mod/VIP, 7500 for verified bots), 1
message/s/channel, 20 joins per 10 s, 20 authentication attempts per 10 s, 100 concurrent rooms
(broadcaster/mod joins and extra shared-chat rooms do not count). Exceeding the message limit
gets the account ignored for one hour except in channels where it is broadcaster/mod/VIP.
Siphon's `SendGate` is intentionally stricter on spacing (1.5 s global, 1 s per channel) and
caps the queue at 10, so it never approaches the 20/30 s bucket in normal use; the join and
auth limits are not explicitly metered.

## IRC tags the code reads vs. ignores

`chat/irc.rs` is a pure parser: `parse_line` handles `@tags :prefix COMMAND params :trailing`
and IRCv3 unescaping (`\:`, `\;`, `\s`, `\\`, `\r`, `\n`); unknown tags/commands are ignored.
`chat.rs::handle_irc_line` handles `PING`, `001`, `PRIVMSG`, `USERNOTICE`, `CLEARMSG`,
`CLEARCHAT`, `ROOMSTATE`, `USERSTATE`, `NOTICE`, `RECONNECT`, `JOIN` and `366`. Notably
**absent**: `GLOBALUSERSTATE`, `CAP`, `WHISPER`, `PART` (from others), numerics `002/003/004/
375/372/376`, and `353`.

Read from `PRIVMSG`: `id`, `user-id`, `display-name`, `color`, `badges`, `emotes`, `bits`,
`first-msg`, `tmi-sent-ts`, `reply-parent-msg-id`, `reply-parent-display-name`,
`reply-parent-user-login` (fallback), `reply-parent-msg-body` (fallback),
`reply-thread-parent-msg-id`, `source-room`, `source-room-id`. Ignored: `returning-chatter`,
`flags`, `badge-info`, `client-nonce`, `room-id`, `user-type`, `turbo`, `mod`/`subscriber`/`vip`
(roles come from badges / USERSTATE instead), `source-id`, `source-badges`, `source-badge-info`,
`source-only`, `gifs`.

`USERNOTICE` is deliberately flattened to a row: `msg-id=announcement` → `Announcement`,
anything else → `Notice(msg-id)`, with the trailing body or `system-msg`. The `msg-param-*`
family (months, tier, streak, recipient, viewer count, milestone category/value, bits threshold,
free-trial flag) is **not** retained. This is a deliberate v1 simplification, but it means
subs/raids/announcements are visually indistinguishable from a labelled system line.

The `emotes` tag uses inclusive ranges; [S17] records the docs correction from "comma-delimited
list" to "slash-delimited list of emote ids with comma-delimited ranges". The unit (code points
vs UTF-16 code units) is not specified by Twitch; the forum consensus and the web-client slicing
behaviour are UTF-16/code-unit based [S16][COMMUNITY], and `irc::utf16_range` pins that choice
with an astral-character unit test.

## GQL and Hermes (the web client's own surfaces)

These are private/undocumented Twitch surfaces recovered from the web bundle and live probes.
Twitch's public legacy PubSub documentation was replaced by a migration guide in 2025 and the
guide itself was removed in 2026 [S15]; Hermes (the site's internal pubsub over
`pubsub-edge.twitch.tv`) remains a private protocol. That makes these paths powerful but
fragile; the documented alternatives are listed in the next section.

| Surface | Topic / operation | Public or gated? | Siphon |
|---|---|---|---|
| `pinned-chat-updates-v1.<channel>` | `pin-message`, `update-message`, `unpin-message`, whole object per event | public | Subscribed on 0→1 watcher; drives pin card |
| `GetPinnedChat` | `channel.pinnedChatMessages.edges[].node{id,type,startsAt,updatedAt,endsAt,pinnedMessage{…content.fragments,sender{displayBadges}},pinnedBy{…}}` | public ([LIVE 2026-12-15] unauthenticated) | Join snapshot, seeded before Hermes moves the pin |
| `pinChatMessage` / `updatePinnedChatMessage` / `unpinChatMessage` / `sendPinnedChatMessage` | GQL mutations, inline literals on `post_authed` | account + role checked server-side; no Helix scopes | UI pin/unpin/re-time/`/pin` |
| `predictions-channel-v1.<channel>` | `event-created`, `event-updated` (whole event) | public | Drives prediction card |
| `predictions-user-v1.<account>` | `prediction-made/updated/result` | **OAuth-gated** (`Topic::is_oauth`); must `authenticate` first | Own bet + result |
| `PredictionSnapshot` (raw GQL) | `channel(id){activePredictionEvents,lockedPredictionEvents{… self{prediction{…}}}}` | public; `self.prediction` only meaningful with a token | Join snapshot + own-bet snapshot |
| `makePrediction` | `{eventID,outcomeID,points,transactionID}` | TV identity; `MUST_ACCEPT_TOS` gate precedes all others ([LIVE 2026-12-15]) | Bet placement |
| `polls.<channel>` | whole poll object per update | public | Display-only card |
| `Query.poll(id)` | raw authed GQL | auth required | Not used (no poll snapshot) |
| `community-points-user-v1.<account>` | `points-earned`, `points-spent`, `claim-available` | **OAuth-gated** | Balance, earnings, claims |
| `viewer-milestones.<account>` | `viewer-milestones-update`, `streak-recovered` | **OAuth-gated** | Streak confirmation |
| `ChannelPointsContext`, `BatchGetWatchStreaks`, `ClaimCommunityPoints`, `SendEvents`/Spade heartbeat | GQL on TV identity + stable `X-Device-Id`; no `Client-Integrity` | TV token | Implemented in `watchpoints.rs` |
| `CurrentDrop`, `ClaimDropRewards`, `Inventory` | GQL | TV token | Deferred |

Hermes subscriptions are registered on the same 0→1 / 1→0 watcher edges as IRC rooms; logout
unregisters the OAuth topics but keeps the public cards ("only the own bet belongs to the
signed-out session"). Predictions carry full objects so updates are upserts; pins have three
distinct event types; polls carry whole objects too. The own-bet topic is the only prediction
source that needs `authenticate`, which is why it gates on login while the channel topic does
not.

## Documented alternatives (migration targets)

- **Chat messages / room state / deletes / notifications / AutoMod holds**: EventSub `channel.chat.message`, `channel.chat.message_delete`, `channel.chat.clear`, `channel.chat.clear_user_messages`, `channel.chat_settings.update`, `channel.chat.notification`, `channel.chat.user_message_hold`, `channel.chat.user_message_update`; shared-chat `channel.shared_chat.begin/update/end` [S11]. These carry structured `fragments` (text/emote/cheermote/mention/gif), `badges[{set_id,id,info}]`, `reply{parent_*,thread_*}`, `source_*` and a typed `notice_type` list (sub, resub, sub_gift, community_sub_gift, gift_paid_upgrade, prime_paid_upgrade, raid, unraid, pay_it_forward, announcement, bits_badge_tier, charity_donation, watch_streak, modiversary, gifted_drops_summary and shared-chat variants, `unknown`) [S11].
- **Send**: `POST /helix/chat/messages` returns a real `message_id` and typed `drop_reason`, which would remove the synthetic `local:` id workaround [S9][S7]. Announcements use `POST /helix/chat/announcements` (2 s limit, 500 chars, colors) [S9].
- **Pins**: Helix pinned-chat CRUD, GA 2026-05-29 [S9][S15].
- **Predictions / polls / hype train**: Helix `GET/POST/PATCH` + EventSub `channel.prediction.*`, `channel.poll.*`, `channel.hype_train.*` v2 [S13][S12][S14].
- **Whispers / moderation / chatters / chat settings / emotes / colors**: see the feature table.
- The normalized `ChatMessageView`/bus model in `crates/shared/src/riffle/protocol.rs` is the seam
  that makes an EventSub swap possible without changing the UI; `notes/chat.md` already states
  this as the migration trigger.

## Siphon implementation map

- `crates/daemon/src/chat.rs` — socket lifecycle, rooms, send gate, message ingest, GQL/Hermes actions.
- `crates/daemon/src/chat/irc.rs` — pure line/tag/badge/color/emote-range parser.
- `crates/daemon/src/chat/emote.rs` — **Twitch** image URL helper + resolution of Twitch ranges into segments; the rest of the file is third-party providers (out of scope here). The uncommitted work adds `EmoteDef.modifier_flags`, `PersonalEmotes.bttv_personal` and FFZ effect application — all third-party.
- `crates/daemon/src/hermes.rs` — `Topic` enum including the four public chat topics and `PredictionsUser`.
- `crates/daemon/src/watchpoints.rs` — points, streaks, balance, claims.
- `crates/shared/src/riffle/protocol.rs` — `Chat*View` types, `FFZ_EFFECT_*`, `Update::{ChatMessage,ChatPin,ChatPrediction,ChatPoll,ChatRoomState,ChatNotice}`, `Request::{ChatSetRooms,ChatSend,ChatPin,…}`.
- `crates/ui/src/app.rs` / `css.rs` / `riffle.rs` — Watch dock, composer, pin/prediction/poll cards, thread panel, message rows, badge chips, emote effects.

## Prioritized gap list

1. **Trusted send surface & typed failures.** Move sending to Helix `POST /helix/chat/messages`
   (or add it as a fallback): real `message_id` instead of `local:<nonce>`, typed `drop_reason`,
   `pin: true`, `for_source_only`, and the documented `user:write:chat`/`user:bot`/`channel:bot`
   scopes. Keep IRC for reading. This also removes the "reply disabled on own message" wart.
2. **Structured USERNOTICE payloads.** Retain `msg-param-*` in a capped map and render sub/resub,
   subgift, gift upgrade, raid/unraid, announcement color, bits badge tier, modiversary,
   watch-streak and shared-chat notices as distinct rows/cards. Currently they are one generic
   labelled line.
3. **Badge images.** Fetch Helix global + per-channel badges into the existing `PictureCache`
   pattern (same as emotes/avatars) and replace text chips; surface `badge-info` months and
   click actions. Small, high-visible polish.
4. **Shared chat completeness.** Read `source-id`, `source-badges/-info` and `source-only`; label
   copied messages with the source room's badges; consider EventSub shared-chat session topics
   for session state. Keep the "reply to the room-local id" rule.
5. **Completeness of the small tags.** `returning-chatter`, `flags`, `GLOBALUSERSTATE`,
   `client-nonce` correlation, and `room-id` sanity-check. Cheap parser work, no protocol change.
6. **GIF messages (new 2026-07 surface).** Parse the IRC `gifs` tag / EventSub `gif` fragment,
   fetch the **unmodified** URL (Twitch requires this) and render via the picture cache.
7. **Poll voting + join snapshot.** GQL `voteInPoll` and `Query.poll(id)` refetch by id once
   Hermes has named a poll; Helix read/vote is the supported equivalent.
8. **Prediction result acknowledgement.** Send `acknowledgePredictionResult` (web clients jitter
   0–60 s) so results stop showing as unacknowledged. Prediction management (create/lock/resolve/
   cancel) can stay viewer-side-out-of-scope.
9. **Moderation receive-path fidelity.** Expose `ban-duration`/timeout state from `CLEARCHAT`,
   and add delete/timeout/ban actions via Helix for mod/broadcaster accounts if the Watch dock
   ever offers them; consider `channel.moderate` events.
10. **Room-state and auth signalling.** Parse CAP ACK/NAK and `NOTICE *` login failures into real
    room/auth status; enforce the 20 joins/10 s and 20 auth/10 s buckets if the wall grows past 9.
11. **EventSub migration track.** Keep the normalized message model, add an EventSub WebSocket
    client with `user:read:chat`/`user:write:chat` opt-in, and swap transport behind `chat/irc.rs`.
    Layer in AutoMod holds, channel.chat.notification typed notices, chatters list and bot badge
    once that exists.
12. **Points-adjacent chat surfaces.** Hype Train (EventSub v2 + `GET /helix/hype_train/status`)
    and Drops (`CurrentDrop`/`ClaimDropRewards` + HLS watcher) are the remaining point/reward
    features with no chat-visible card today. Whispers are explicitly out of the v1 plan.

## Sources

- [S1] [Twitch IRC Concepts](https://dev.twitch.tv/docs/chat/irc/) — endpoint, CAPs, auth, framing, keepalive, join/part, shared chat, command reference.
- [S2] [Twitch IRC Concepts — full tag/NOTICE/USERNOTICE reference (markdown)](https://dev.twitch.tv/docs/chat/irc.md) — all PRIVMSG/ROOMSTATE/USERSTATE/USERNOTICE/CLEARCHAT/CLEARMSG tags and NOTICE ids.
- [S3] [Chat & Chatbots overview / rate limits](https://dev.twitch.tv/docs/chat/) — 20/100/7500 per 30 s, 1/s/channel, 100 rooms, 20 joins/10 s, bot badge identity.
- [S4] [Sending and Receiving Chat Messages](https://dev.twitch.tv/docs/chat/send-receive-messages/) — Helix send, `drop_reason`, EventSub message payload, fragments, badges, chat-notification types.
- [S5] [Chat Moderation](https://dev.twitch.tv/docs/chat/moderation/) — bans/timeouts, delete/clear, AutoMod, blocked terms, suspicious users, unban requests.
- [S6] [Whispers](https://dev.twitch.tv/docs/chat/whispers/) — `user.whisper.message`, Helix send, 40/3/100 limits, 500/10 000 chars.
- [S7] [Migrating from Twitch IRC](https://dev.twitch.tv/docs/chat/irc-migration/) — IRC→EventSub/Helix field mapping and `user:read:chat`/`user:write:chat`/`user:bot`/`channel:bot` scopes.
- [S8] [Twitch Access Token Scopes](https://dev.twitch.tv/docs/authentication/scopes/) — IRC scopes and the full chat/moderation/whispers scope set.
- [S9] [Helix Chat API reference](https://dev.twitch.tv/docs/api/reference/chat/) — send, badges, chatters, colors, channel/global/user emotes, pinned chat CRUD, chat settings, shared chat session.
- [S10] [Helix Bits API reference](https://dev.twitch.tv/docs/api/reference/bits/) — `Get Cheermotes` tiers/images.
- [S11] [EventSub Chat reference](https://dev.twitch.tv/docs/eventsub/reference/chat/) — 11 subscription types, `message_type`, `notice_type`, `source_*`, user hold/update events.
- [S12] [EventSub Poll reference](https://dev.twitch.tv/docs/eventsub/reference/poll/) — begin/progress/end, duplicate archived end notification.
- [S13] [EventSub Prediction reference](https://dev.twitch.tv/docs/eventsub/reference/prediction/) — begin/progress/lock/end fields.
- [S14] [EventSub Hype Train reference](https://dev.twitch.tv/docs/eventsub/reference/hype-train/) — v2 begin/progress/end, types regular/golden_kappa/mythic/treasure.
- [S15] [Twitch documentation changelog](https://dev.twitch.tv/docs/change-log/) — PubSub guide removal (2026-06-12), pin API GA (2026-05-29), GIF tag (2026-07-17), `viewermilestone`/`modiversary` (2026-06-18), free-trial flag (2026-12-11), gifted-drops notices (2026-10-01), non-SSL WS decommission (2025-08-15).
- [S16] [Twitch forum: emote offsets with emoji](https://discuss.dev.twitch.com/t/cant-calculate-offset-from-the-emotes-tag-if-the-message-contains-emojis/28414) — community UTF-16/code-unit indexing evidence [COMMUNITY].
- [S17] [twitchdev/issues#1055 — IRC `emotes` tag description corrected](https://github.com/twitchdev/issues/issues/1055) — slash-delimited ids, comma-delimited ranges; `/me` range note.
- [S18] Repo notes: `notes/chat.md`, `notes/points-and-drops.md`, plus the files listed in [Siphon implementation map](#siphon-implementation-map). Live probes recorded there are dated 2026-12-14/15.
- [S19] [twitch-irc source (community client)](https://docs.rs/twitch-irc/latest/src/twitch_irc/message/twitch.rs.html) — emote `char_range` and channel-point-modified emote ids such as `301512758_TK` [COMMUNITY].
