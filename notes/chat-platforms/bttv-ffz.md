# BTTV and FFZ chat features (surface inventory)

Researched 2026-12-15. Companion to `notes/chat.md`; this file inventories every
BetterTTV and FrankerFaceZ feature that touches chat or rendering and marks what
Siphon actually has. **Siphon status is read from the working tree, which carries
uncommitted BTTV-personal-emote and FFZ-modifier-effect changes** (on top of
`oqrruwpu`, "chat: merge third-party emote sets into dense per-room and global
priority tables"). Nothing here assumes those changes are published.

Verification legend used in the tables:

- **[live]** — fetched or probed on 2026-12-15 (provider JSON, CDN, or a repo
  `#[ignore]` live test's recorded result).
- **[docs]** — provider developer docs/subscribe/community pages.
- **[source]** — provider client source (FFZ `emotes.js` / `tokenizers.jsx`).
- **[code]** — read out of this checkout, current working tree.

Sources: <https://betterttv.com/developers/api>, <https://betterttv.com/developers/websocket>,
<https://community.nightdev.com/t/emote-limit-and-how-to-unlock-it/1534592568220848209>,
<https://api.frankerfacez.com/docs/>, <https://www.frankerfacez.com/developers>,
<https://www.frankerfacez.com/subscribe>,
<https://raw.githubusercontent.com/FrankerFaceZ/FrankerFaceZ/master/src/modules/chat/emotes.js>,
<https://raw.githubusercontent.com/FrankerFaceZ/FrankerFaceZ/master/src/modules/chat/tokenizers.jsx>,
<https://github.com/Chatterino/chatterino2/discussions/4444>,
<https://github.com/Chatterino/chatterino2/issues/2241>, and the repo files
`notes/chat.md`, `crates/daemon/src/chat/{emote,bttv}.rs`, `crates/daemon/src/chat.rs`,
`crates/shared/src/riffle/protocol.rs`, `crates/ui/src/{app,css,riffle}.rs`.

---

## 1. BTTV

### Plans, limits, gating

| Tier | What it unlocks | Siphon status | Gap/notes |
|---|---|---|---|
| Free | 30 channel + shared emote slots; global emotes; global modifier emotes (`c!`, `h!`, `l!`, …) | Implemented (global + channel/shared load) | Slots are a provider-side upload limit, not a client concern. |
| BetterTTV Pro ($4.99/mo) | 100 channel + shared slots, **5 personal emotes**, Pro badge, textured username effects, hover effects, username fonts | Partial | Only the personal *emotes* are consumed, via `lookup_user`. Badge/effects/font/hover are not rendered. |
| Legacy Night subscription | Night subscriber emotes (`restrictions: {"emoticonSet": "night"}`), `subscribed: true` in `lookup_user` | Missing | Siphon ignores `pro`, `subscribed` and `restrictions`. |
| Maximum | 200 channel + shared slots, 25 personal emotes | n/a | [docs] community post; no client-side enforcement needed. |
| WebSocket channel cap | >2 500 joined channels ⇒ server closes `1008` | Partial | Siphon's wall is ≤9 rooms, so unreachable in practice; the close code is not inspected. |

### REST and images

Base: `https://api.betterttv.net/3`; no key, any origin; `cached/*` responses
`max-age=300`, `stale-while-revalidate=600` ([docs]). Unknown/banned user ⇒
`404 {"message":"user not found"}`.

| Feature | Surface/API | Key wire fields/behavior | Limits/auth | Siphon status | Gap/notes |
|---|---|---|---|---|---|
| Global emotes | `GET /3/cached/emotes/global` | JSON **array** of Emote objects (65 live). No wrapper. | public; 8 MiB fetch cap in Siphon | Implemented | [code] `load_global_sets` → `parse_bttv_list`; 1 h disk cache. |
| Channel + shared emotes | `GET /3/cached/users/twitch/{id}` | `{id, bots[], avatar, channelEmotes[], sharedEmotes[]}`; id is BTTV's id, not Twitch's | public; 404 when no BTTV profile | Implemented | [code] `load_room_sets` merges `channelEmotes` then `sharedEmotes` (`extend`: shared wins a code collision). 344 emotes live on channel 22484632. |
| Personal emotes (REST path) | `GET /3/users/me/emotes` (auth) / `GET /3/cached/users/{provider}/{id}?include=badges` | Auth endpoint carries a BTTV OAuth bearer; cached endpoint does **not** expose personal emotes | BTTV login + bearer | Missing | Siphon has no BTTV OAuth; it discovers personal emotes over the socket instead (below). |
| Emote identity/alias | Emote `code`, `codeOriginal?`, `id` | `code` is what chat types — the **alias** when one is set; `codeOriginal` is the original code on shared/personal emotes only. Live sample: `{"code":"MegaLUL","codeOriginal":"MEGALUL",…}` | — | Partial | [code] `parse_bttv_list` keys on `code` only. Typing `MEGALUL` does not resolve the aliased `MegaLUL` (or vice versa). Applies to `lookup_user.emotes` too. |
| Emote flags/shape | Emote `animated`, `modifier?`, `modifiers?`, `imageType`, `width?`, `height?`, `userId`/`user{}`, `restrictions?` | `modifier` documented as global-emotes-only; [live] global modifiers `c!`/`h!`/`l!` carry `modifier:true`. `imageType` is deprecated ("gif"/"png", never "webp") | — | Partial | [code] uses `animated`, `modifier`, `modifiers`; ignores `imageType`, width/height, `restrictions`, uploader. |
| Static image | `https://cdn.betterttv.net/emote/{id}/{size}.webp` (1x/2x/3x) | Also `.png` (still frame) and `.gif` (animated) | public | Implemented | [code] 2x only. |
| Animated image, first frame | `https://cdn.betterttv.net/emote/{id}/static/{size}.webp` | Animated emotes get this still-WebP first frame; static emotes 404 on `/static/` | public | Implemented | [code] `parse_bttv_list` chooses `static/2x.webp` iff `animated`; verified against CDN in the repo's ignored live test. |
| BTTV badges | `GET /3/cached/badges/{provider}` | Array of `{id,name,displayName,providerId,badge:{description,svg,type}}`; `type` 1=dev, 2=support, 3=emote approver, 4=translator. **Pro badges are not here** — they ride `lookup_user.badge` | public | Missing | [docs] no BTTV badge images anywhere in Siphon; all badges are Twitch `badges`-tag text chips. |

Full Emote object as documented ([docs], fields marked `?` conditional):
`id`, `code`, `codeOriginal?`, `imageType`, `animated`, `modifier?`, `width?`,
`height?`, `restrictions?` (`{"emoticonSet":"night"}`), `userId?` **or**
`user?{id,name,displayName,providerId}`, and on socket events only the legacy
`channel?` (uploader username), `urlTemplate?` (`{{image}}` placeholder), `url?`
(1x URL).

### WebSocket — `wss://sockets.betterttv.net/ws`

JSON text frames with `name` + `data`; no join/part acknowledgements ([docs]).
`SIPHON_BTTV_EVENT_URL` overrides the endpoint in dev.

| Feature | Surface/API | Key wire fields/behavior | Limits/auth | Siphon status | Gap/notes |
|---|---|---|---|---|---|
| Join / part | SEND `join_channel` / `part_channel` | `{"name":"join_channel","data":{"name":"twitch:<channel id>"}}` (same shape for part) | no ack; channel name is `provider:providerId` | Implemented | [code] `bttv::{join,part}_frame`, `chat_bttv_sync_joins`; desired set = joined chat rooms, sorted; parted/joined tracked in `Open::joined`. |
| Channel emote added | RECV `emote_create` | `data.channel = "twitch:<id>"`, `data.emote{id,code,animated,…}` plus legacy `channel`,`urlTemplate`,`url` | docs note events miss some edits | Implemented | [code] `parse_frame` → `ChannelChanged(id)` → full REST refetch of that channel (not incremental). |
| Emote renamed / alias set | RECV `emote_update` | `data.emote{id,code}`, `data.channel` | Shared channels aren't told when the owner renames the original | Implemented | Same full-refetch path. |
| Emote removed | RECV `emote_delete` | `data.emoteId`, `data.channel` | Not sent for owner deletion of a shared original or expired point redemption | Implemented | Same full-refetch path. |
| Announce a user | SEND `broadcast_me` | `{"name":"broadcast_me","data":{"provider":"twitch","providerId":"<twitch id>","channel":"twitch:<id>"}}`; channel must be joined first | **1 per connection per 5 s**; extras silently dropped; nothing is sent for a user with no badge, username effect, hover, font, personal emotes or Night sub | Implemented | [code] 5 100 ms spacing (`BROADCAST_INTERVAL`), queue cap 256, known-users FIFO cap 2 048; requested on login, on each join and for every `PRIVMSG` sender. |
| User features / personal emotes | RECV `lookup_user` | `data{name,providerId,channel,pro,subscribed,emotes[],glow,usernameEffect,usernameHoverEffect,usernameFont,badge{url,startedAt?}}` | sent to everyone in the channel, sender included | Partial | [code] parses only `providerId` and `emotes` (via `parse_bttv_list`); sets `PersonalEmotes::bttv_personal[twitch_id]` and republishes that sender's ring messages. 7TV personal wins code collisions, BTTV next, then channel/global. |
| Username effects | `lookup_user.usernameEffect` | `flare`, `peach`, `glacier`, `arcane`, `phoenix`, `intergalactic`, `crimson`, `abyss`, `supernova`, `evergreen`, `sakura`, `midas`, `iridescence`, `onyx`, `glow`; textured ones clip a scrolling 96×96 tile to the glyph mask; `glow` is deprecated boolean mirror | Pro; flare with any Pro, monthly unlock peach→midas, annual for iridescence/onyx, glow after 10 years | Missing | [docs/source] no per-user username styling in Siphon. |
| Hover effects / font | `lookup_user.usernameHoverEffect`, `.usernameFont` | hover `wave`, `bounce`, `flip` (flip annual); font stacks `formal`, `typewriter`, `comic` | Pro | Missing | No hover or font state in the protocol. |
| Pro badge | `lookup_user.badge` | `{url, startedAt?}`, e.g. `https://cdn.betterttv.net/badges/pro/<uuid>.webp` | Pro | Missing | Ignored by `parse_frame`. |
| Ping / keepalive | server WebSocket pings | client answers automatically; unanswered connection closed after ~1 min | — | Implemented | [code] `WsStream::next_text` auto-pongs (`http/ws.rs`), same contract as Hermes. |
| Reconnect | any close | joins do **not** carry over; reconnect with backoff, rejoin and refetch every joined channel | close `1003` bad JSON/unsupported name (ping included), `1008` >2 500 channels, `1001` server restart | Partial | [code] generation/epoch guard, exponential backoff 500 ms→60 s, full refetch when `attempt > 0`. Close codes are not distinguished; all closes take the same reconnect path. |

Example `lookup_user` payload ([docs], trimmed) and how Siphon treats it:

```json
{"name":"lookup_user","data":{"name":"vasp","providerId":"38974721",
 "channel":"twitch:91067577","pro":true,"subscribed":false,
 "emotes":[{"id":"61f013ba06fd6a9f5be219f3","code":"COPIUM","imageType":"png",
            "animated":false,"user":{"id":"…","name":"dzurekk",
            "displayName":"Dzurekk","providerId":"447870355"},
            "channel":"dzurekk","urlTemplate":"…/{{image}}","url":"…/1x"}],
 "glow":false,"usernameEffect":"glacier","usernameHoverEffect":null,
 "usernameFont":null,
 "badge":{"url":"https://cdn.betterttv.net/badges/pro/…webp",
          "startedAt":"2020-12-01T00:00:00.000Z"}}}
```

Consumed: `providerId`, `emotes[].{id,code,animated,modifier,modifiers}`.
Ignored: everything else, including `codeOriginal` and Night `restrictions`.

---

## 2. FFZ

### REST, sets and images

Base: `https://api.frankerfacez.com/v1`; no auth supported ([docs]).
Room primary set is named by `room.set` and lives in the same response's `sets`
map; global sets are `/v1/set/global` (+ `/ids` variants).

| Feature | Surface/API | Key wire fields/behavior | Limits/auth | Siphon status | Gap/notes |
|---|---|---|---|---|---|
| Global emotes | `GET /v1/set/global` | `{default_sets:[ids], sets:{id:{emoticons:[…]}}, users:{setId:[twitch ids]}, user_ids:{…}}` | public | Implemented | [code] `parse_ffz_global` keeps **only** `default_sets`. [live 2026-12-15] `default_sets = [3, 1539687]`; set 3 "Global Emotes" (11), set 1539687 "Emote Effects" (4 modifiers: `ffzW`=9, `ffzX`=3, `ffzY`=5, `ffzCursed`=16385). Legacy `{set:{emoticons}}` fallback exists. |
| User-restricted global sets | same payload's `users` / `user_ids` map; `GET /v1/set/{id}` and `GET /v1/set/{id}/ids` | only listed Twitch users may use these sets. "Subwoofer Emote Effects" set **1532818** ([live] 8 modifiers: `ffzHyper`=12289, `ffzRainbow`=2049, `ffzBounce`=65537, `ffzJam`=32769, `ffzSlide`=17, `ffzLeave`=65, `ffzArrive`=33, `ffzSpin`=129) | paid FFZ Subwoofer | Implemented (as deliberate skip) | Docs explicitly say unsupported clients must omit these sets entirely. Consequence: most animated effect modifiers are **not available** to Siphon even though the UI can animate them. |
| Channel / room emotes | `GET /v1/room/id/{twitch id}` (also `/v1/room/{login}`, `/v1/room/yt/{id}`, `multi_room` variants) | `{room:{…,set:<id>,moderator_badge,vip_badge,mod_urls,user_badges{},user_badge_ids{}}, sets:{id:{emoticons:[…]}}}` | public; 404 for no room | Implemented | [code] `parse_ffz_room` merges **every** set in `sets` (not just `room.set`). [live] verified shape on room 22484632. |
| Single/bulk emote | `GET /v1/emote/{id}`, `GET /v1/emoticons`, `GET /v1/emoticon/{…}` | emote object, or paginated search (`high_dpi`, `page`, `q`, `sort`) | public | Missing | Not needed for message rendering; would help an emote picker/tooltips. |
| User lookup | `GET /v1/user/id/{twitch id}` / `/v1/user/{name}` (`_user` variants omit badges) | `{user:{badges[],emote_sets[],is_donor,twitch_id,…}, badges:{…}, sets:{…}}` | public | Missing | Needed to resolve user-restricted global sets and FFZ badges. |
| Static image | `emote.urls{"1","2","4"}` | URLs are absolute now (formerly `//…`); Siphon's `absolute_url` still prefixes `//` defensively | public | Implemented | [code] picks `urls["2"]`, falls back to `urls["1"]`; never 4x. |
| Animated image | `emote.animated{"1","2","4"}` (null when static) | WebP by default; append `.webp` or `.gif` to force format; docs ask clients to avoid GIF | public | Partial | [code] ignored entirely; only the static `urls` map is fetched, so animated FFZ emotes show frame 1 (v1 design). |
| Masks | `emote.mask`, `emote.mask_animated` (maps of scales) | presence alone means the modifier applies a mask; no flag; official client uses CSS `mask-image` | Subwoofer effect sets | Missing | No mask field in Siphon's `EmoteDef` or protocol. |

Live FFZ emote object ([live 2026-12-15], room 22484632):
```json
{"id":290052,"name":"forsenWall","height":32,"width":25,"public":true,
 "hidden":false,"modifier":false,"modifier_flags":0,"offset":null,
 "margins":null,"css":null,"owner":{"_id":178335,"name":"agenttud",
 "display_name":"agenttud"},"artist":null,
 "urls":{"1":"https://cdn.frankerfacez.com/emote/290052/1",
         "2":"https://cdn.frankerfacez.com/emote/290052/2",
         "4":"https://cdn.frankerfacez.com/emote/290052/4"},
 "status":1,"usage_count":45,"created_at":"2018-10-21T11:40:30.429Z",
 "last_updated":"2018-10-30T01:02:04.424Z"}
```
`animated` and `mask` maps appear only when they exist. Docs also list
`public`, `hidden` ("display `???` in menus" — not the modifier `Hidden` flag),
`css`, `offset`/`margins` (both deprecated), `owner`/`artist`, `status` (always 1
in API v1). [code] `parse_ffz_list` consumes `name`, `urls`, `animated`,
`modifier` **or** `is_modifier` (legacy), `modifier_flags`; ignores the rest.

### Modifier / effect flags

The authoritative bit values are the FFZ client enum in `src/modules/chat/emotes.js`
(`make_enum_flags('Hidden','FlipX',…)` — starts at 1, doubles each entry). The public
API docs table deliberately omits most values ("not yet implemented") and calls
`8192` *HyperShake*; the source calls it `Shake`. [live] modifier_flags observed in
`/v1/set/global` match the source bits exactly.

| Bit | Flag | Semantics / official CSS | Siphon status | Gap/notes |
|---|---|---|---|---|
| 1 | Hidden | Modifier's own image is not rendered; only its flags affect the target. `ffzX`=3 = Hidden\|FlipX. Docs ask every client to honour at least this bit. | Implemented | [code] `FFZ_EFFECT_HIDDEN` consumed by daemon; no extra emote segment. |
| 2 | FlipX | `scaleX(-1)` on the target | Implemented | `emote_effects_transform`: `sx = -sx`. |
| 4 | FlipY | `scaleY(-1)` | Implemented | `sy = -sy`. |
| 8 | GrowX | Double the target's width ("stretch horizontal") | Implemented | `sx *= 2`. |
| 16 | Slide | Scroll target horizontally as a repeating background: `ffz-effect-slide var(--ffz-speed-x) linear infinite`, `--ffz-width`; `as_background` | **Missing** | Constant exists (`FFZ_EFFECT_SLIDE`) but no transform/filter/class. `ffzSlide`=17 lives in the user-restricted set. |
| 32 | Appear | 3 s keyframes: target flies in from above, scaling 0.1→1; suppressed when Leave is also set | **Missing** | No CSS; `ffzArrive`=33 in restricted set. |
| 64 | Leave | 3 s keyframes: target flies out upward; suppressed when Appear is also set (both together ⇒ 6 s `ffz-effect-in-out`) | **Missing** | No CSS; `ffzLeave`=65 in restricted set. |
| 128 | Rotate | `ffz-effect-rotate 1.5s linear infinite`; `no_wide`; suppressed when Slide is set | Implemented | [code] `.fx-rotate` 1.5 s spin; duration matches source. |
| 256 | Rotate90 | Enum entry in FFZ source; no `EFFECT_STYLES` entry there | **Missing** | No protocol constant (`FFZ_EFFECT_*` jumps 128→512) and no renderer. |
| 512 | Greyscale | `grayscale(1)` (source's EFFECT_STYLES entry is commented out) | Implemented | [code] `emote_effects_filter` adds `grayscale(1)`. |
| 1024 | Sepia | `sepia(1)` (source entry also commented out) | Implemented | [code] filter chain adds `sepia(1)`. |
| 2048 | Rainbow | `hue-rotate(0→360deg)` over 2 s, composed after other filters | Implemented | [code] `.fx-rainbow` 2 s; filter composition in source (`--ffz-effect-filters hue-rotate(…)`) is simplified (CSS animation replaces `filter`). |
| 4096 | HyperRed | `brightness(0.2) sepia(1) brightness(2.2) contrast(3) saturate(8)` | Implemented | [code] exact filter string in `emote_effects_filter`. |
| 8192 | Shake / HyperShake | `ffz-effect-shake 0.1s linear infinite`, 10 translate keyframes | **Missing** | Constant exists (`FFZ_EFFECT_SHAKE`) but no CSS. `ffzHyper`=12289 = Hidden\|HyperRed\|Shake (docs quote 12 289) is in the restricted set. |
| 16384 | Cursed | `grayscale(1) brightness(0.7) contrast(2.5)` | Implemented | [code] exact filter string. |
| 32768 | Jam | `ffz-effect-jam 0.6s linear infinite`, headbang translate/rotate keyframes | Implemented (simplified) | [code] `.fx-jam` 0.6 s but only 5 keyframes vs source's 10. |
| 65536 | Bounce | `ffz-effect-bounce 0.5s linear infinite`, `transform-origin: bottom center`, squish + horizontal flip; combined with FlipY ⇒ `translateY(100%)` | Implemented (simplified) | [code] `.fx-bounce` 0.5 s with 5 keyframes vs source's 12; no Bounce\|FlipY special case. |
| 131072 | NoSpace | Remove the single text-space token immediately before the effected emote | **Missing** | No protocol constant. [code] `take_modifier_gap` always consumes the whitespace gap for every modifier, over-applying this behaviour to all modifiers. |

Stacking rules ([docs] + [source] `tokenizers.jsx`):

1. **Postfix (documented):** target emote, then one or more modifiers separated
   by spaces (`CatBag ffzX`). Anything other than whitespace between target and
   modifiers breaks the effect and the modifier renders as a normal emote.
   Modifiers are centered over the target inside a `position:relative` container
   sized to the target.
2. **Prefix (undocumented in v1 API docs):** an emote with a truthy
   `modifier_prefix` is a *prefix modifier*; the client scans tokens backwards,
   attaches it to the nearest following non-modifier emote (`mod`/`mod_prefix`)
   and splices out the modifier plus optional space. No `modifier_prefix` field
   is read by Siphon — **Missing**.
3. Multiple modifiers stack: `modifier_flags` are OR'ed onto the target
   (`last_token.modifier_flags |= emote.modifier_flags`), duplicates skipped by
   emote identity. [code] `apply_emote_effects` ORs all flags minus `Hidden`
   onto the base (or nearest zero-width target in a stack), and emits a
   zero-width overlay segment for each non-hidden modifier whose image landed.
4. **No target ⇒ normal emote:** with no preceding target (or a broken gap) the
   modifier renders at its natural size with `effects = 0`. [code] implemented
   (`push_text_run` fallback).
5. Hidden is consumed; the manager emits no segment for the modifier itself.
   [code] implemented, but only for modifiers that actually carry the `Hidden`
   bit — the API's separate `hidden` field (`???` in menus) is not consulted.
6. NoSpace strips the preceding space; [code] approximates by always consuming
   the gap (correct for the 4 default-set modifiers, which all include Hidden
   but not NoSpace — this also removes the gap for them, as FFZ does for any
   postfix modifier).

Protocol/UI plumbing: `ChatSegment::Emote { image, code, animated, zero_width,
effects: u32 }` with 18 `FFZ_EFFECT_*` constants minus Rotate90/NoSpace
(`crates/shared/src/riffle/protocol.rs`, `PROTOCOL_VERSION` 12→13 in the working
tree). `crates/ui/src/app.rs::{emote_effects_transform, emote_effects_filter,
ChatStackSegmentView, ChatSegmentView, group_segments}` and four CSS animation
blocks in `crates/ui/src/css.rs` (duplicated across the theme sheets). No live
FFZ channel: sets load on join and are only kept fresh for 1 h on disk
(`SET_TTL_MS`).

### FFZ badges

| Feature | Surface/API | Key wire fields/behavior | Limits/auth | Siphon status | Gap/notes |
|---|---|---|---|---|---|
| Global badge catalogue | `GET /v1/badges`, `/v1/_badges` (no users), `/v1/badges/ids` (user ids), `GET /v1/badge/{id\|name}`, `/v1/_badge/{…}` | badge `{id,name,title,image,alpha_image,color,css,replaces,slot}`; `replaces` names the Twitch badge it overrides (e.g. `moderator`); `users` maps badge id → usernames/twitch ids | public | Missing | All Siphon badges are Twitch-tag text chips (`notes/chat.md` phase 7 "badge images" gap). |
| FFZ Supporter / Subwoofer | badge `supporter` (permanent) and `Subwoofer` (active subscribers, extra colours for longer subs) | delivered through badge user maps / `/v1/user/…` | paid FFZ sub | Missing | [docs] `frankerfacez.com/subscribe`. |
| Custom mod / VIP badges | room `moderator_badge`, `vip_badge` (image URL), `mod_urls`, plus `user_badges`/`user_badge_ids` assignments | [live] all four fields present on room 22484632 (null/empty there) | Subwoofer; permanent once created | Missing | Would override Twitch mod/VIP badge images for that room. |
| Room-scoped bot badge assignments | room `user_badge_ids{"2":[twitch ids]}` / `user_badges{"2":[logins]}` | bot badge id 2; prefer Twitch ids over names after renames | per-room, any channel | Missing | [docs] Chatterino issue #2241. |
| FFZ emote-set entitlements | `/v1/user/…` → `user.emote_sets[]` | which user-restricted global sets a chatter may use | public | Missing | Needed for Subwoofer effect emotes. |

---

## 3. Cross-provider resolution (for context)

[code] `crates/daemon/src/chat/emote.rs`: token → sender's merged personal map
→ room table → global table. Within personal, BTTV entries are inserted first and
7TV second, so **7TV personal wins** a code collision. Within room and global,
tables are built 7TV → BTTV → FFZ so **FFZ > BTTV > 7TV**. BTTV personal emotes
are stored in the same `PersonalEmotes` map as 7TV personal ones and only resolve
in that sender's messages. Zero-width/modifier handling applies to all three
providers; FFZ effect flags only exist on FFZ definitions (`modifier_flags` is 0
for BTTV/7TV). Images are content-addressed by xxh3-128 in `emotes/img/`, fetched
by `Request::GetEmoteImage`; ZGUI decodes the first frame, so every animated
emote is static in v1.

---

## 4. Prioritized gaps

### BTTV

1. **P0 — `codeOriginal` aliases**: register both `code` and `codeOriginal` for
   shared/personal emotes; otherwise aliased codes typed by chatters never
   resolve (`parse_bttv_list`, `bttv::parse_frame`).
2. **P1 — `lookup_user` cosmetica**: `usernameEffect`, `usernameHoverEffect`,
   `usernameFont`, `badge`, `glow`; extend `ChatUserView`/protocol with per-user
   styling and render in the Watch dock. Also honour `pro`/`subscribed` and
   `restrictions.emoticonSet == "night"` before rendering Night emotes.
3. **P1 — BTTV badges**: `GET /3/cached/badges/{provider}` plus the Pro badge from
   `lookup_user`; extend the badge model beyond `{set,version}` text chips.
4. **P2 — socket close codes**: distinguish `1003` (bad frame/ping), `1008`
   (channel cap), `1001` (server restart); log/backoff accordingly.
5. **P2 — personal-emote discovery coverage**: the 5 s `broadcast_me` budget
   means only a few chatters are discovered on a busy wall; consider REST
   `/3/users/me/emotes` for our own account (needs a BTTV token) and a fairer
   queue than FIFO-known (currently 2 048 ids, 256 queued).

### FFZ

1. **P0 — reach the effect modifiers**: the animated effect set is
   user-restricted (`users["1532818"]`). Either fetch `/v1/user/id/<id>` for
   chatters and resolve restricted sets per sender, or at minimum document that
   only the 4 default "Emote Effects" modifiers work today.
2. **P0 — missing flags/constants**: add `Rotate90 = 256` and `NoSpace = 131072`
   to `protocol.rs`; wire `Slide`, `Appear`, `Leave`, `Shake` (and Rotate90) in
   `emote_effects_*` + CSS. Implement true NoSpace space removal rather than
   consuming every modifier gap.
3. **P1 — animation fidelity**: full FFZ keyframes for Jam (10 steps) and Bounce
   (12 steps, `transform-origin`, Bounce\|FlipY ⇒ `translateY(100%)`), and
   filter composition for Rainbow; Siphon's 5-step versions are approximations.
4. **P1 — prefix modifiers**: parse `modifier_prefix` from emote payloads and
   implement the backwards `mod`/`mod_prefix` attachment pass.
5. **P1 — FFZ badges**: global catalogue (`/v1/badges/ids`), user lookups,
   Supporter/Subwoofer and room custom mod/VIP (`moderator_badge`, `vip_badge`,
   bot `user_badge_ids`).
6. **P2 — masks and animated images**: honour `mask`/`mask_animated` and the
   `animated{1,2,4}` map (needs renderer animation support first, same blocker as
   Twitch/7TV/BTTV animated emotes).
7. **P2 — alias/metadata parity**: expose `hidden`, width/height, owner/artist,
   4x URLs for tooltips/emote picker; no current message-rendering impact.
8. **P2 — live updates**: FFZ has no documented emote event channel; keep the
   1 h stale-while-revalidate cache, optionally shorten it for rooms whose
   modifiers changed.
