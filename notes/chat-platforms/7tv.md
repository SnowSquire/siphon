# 7TV (chat/rendering surface)

Research date 2026-12-15. Sources: the repo (`notes/chat.md`, `crates/daemon/src/chat/{emote,events}.rs`, `crates/daemon/src/chat.rs`, `crates/shared/src/riffle/protocol.rs`, `crates/ui/src/{app,css}.rs`, all read in the current working tree, which also carries uncommitted FFZ/BTTV work), the 7TV Extension source at `SevenTV/Extension@master` (fetched 2026-12-15), the archived EventAPI README (`SevenTV/EventAPI@dev`, archived 2024-02-22), the live OpenAPI document `GET https://7tv.io/v3/docs`, and live REST/SSE probes on 2026-12-15. "Verified" below means a live probe on that date; "docs" means official docs or extension source.

The v3 REST API is in maintenance mode (self-declared in `/v3/docs`); v4 (`https://api.7tv.app/v4/gql`) is the current cosmetic/emote GraphQL surface. EventAPI v3 is still the live-update transport for both. **Siphon now reads all emote data through v4 GQL** (global, channel active set, set by id, own personal-set ids); only EventAPI v3 remains, as the live-event transport with no v4 alternative. The tables below describe the pre-migration v3 status unless noted.

## 1. REST / GQL surfaces (exact shapes)

All v3 endpoints are on `https://7tv.io` (the extension's `VITE_APP_API`); v4 GraphQL is `POST https://api.7tv.app/v4/gql`. No auth is needed for public emote/user reads. The extension sends `X-7tv-Missing-EmoteSet-Aware: 1` on user lookups (`worker.http.ts`), which Siphon does not send.

| Endpoint | Use | Verified/documented shape |
|---|---|---|
| `GET /v3/emote-sets/global` | global set | `{id:"01JH0VF0VXCK1WM83GC8WFMCDR", name:"Christmas Global Emotes", flags:0, capacity:1000, emote_count:45, emotes:[…]}` (verified 2026-12-15; 45 emotes). |
| `GET /v3/emote-sets/{id}` | channel set, personal set, live-refetch | `{id,name,flags,tags,immutable,privileged,capacity,emote_count,emotes:[ActiveEmote]}`. Verified channel set for 936171791 (yugi2x): id `01M8E9ZXBA0TTTRWXEMW6HM2F7`, name `christmas`, flags 0, capacity 1000, emote_count 1000. Personal set `01JFXQJRJZ0WCCY3P9QKGR1XR6`: flags 4, capacity 5. |
| `GET /v3/users/twitch/{channel_id}` | channel's active set, own personal set ids | `{user:{id,username,display_name,style:{color,paint_id,badge_id},emote_sets:[{id,name,flags,capacity,emote_count}]}, emote_set_id, emote_set:{…}, connections:[{id,platform,emote_set_id,emote_capacity,linked_at,…}]}`. Verified for 936171791: `emote_set_id` present and embedded `emote_set` present; `user.emote_sets` includes a `flags:4, capacity:5` personal set; `style:{color:-5635841,paint_id:"01JT1KJ447G4S5MWH0G0V9J7DQ",badge_id:"01KTVDT23P164PT41896M1SFM2"}`. Siphon falls back to `connections[0].emote_set_id` (emote.rs:684–686). |
| `GET /v3/emotes/{id}` | emote metadata/renditions | `{id,name,flags,tags,lifecycle,state,listed,animated,owner:{…,style:{color,paint_id,badge_id},connections:[…]},host:{url,files:[…]}}`. Verified WIDEALERT `01GD0BSJMG000FR6FMGA73Z2C6`: flags 256, tags `[noway,clickbait,wide,arrow]`, lifecycle 3, state `[PERSONAL,LISTED]`, listed/animated true; files for 1x–4x in WEBP/AVIF/GIF with `static_name` (`1x_static.webp`, …), `frame_count`, `size`, `width`, `height`, `format`. |
| `POST /v3/users/{id}/presences` | publish entitlements/cosmetics via EventAPI | From extension source: body `{kind:1, passive:<bool>, session_id:<only when passive>, data:{platform:"TWITCH", id:<channel id>}}`. `passive:true` = self-only (used on join), otherwise broadcast to the channel; requires a 7TV account. `/v3/docs` defines `PresenceKind` 0/1/2 and response `{ok, presence:{id,user_id,timestamp,ttl,kind}}`. Extension rate-limits one presence per channel per 10 s. Not probed live here (would mutate production state). |
| `GET /v3/entitlements`, `POST /v3/entitlements` | entitlement read/create | Listed in `/v3/docs`; `EntitlementKind` enum `BADGE`, `PAINT`, `EMOTE_SET`. Extension uses EventAPI + `POST /v3/bridge/event-api` (`{identifiers:["id:<id>","username:<name>"]}` → array of EventAPI dispatch bodies) to fetch other users' cosmetics on demand. |
| `GET /v3/config/{name}` | extension config | Extension asks `config/extension[-nightly]`. |
| `POST /v4/gql` | current cosmetics/emote API | Introspected 2026-12-15. `User.style: UserStyle {activeBadgeId, activePaintId, activeEmoteSetId, activeProfilePictureId, activeProfilePicture, pendingProfilePictureId, activePaint, activeBadge, activeEmoteSet}`. `Paint {id,name,description,tags,data:PaintData{layers,shadows}}`; `Badge {id,name,description,tags,images}`; `Emote {id,defaultName,tags,images,flags:EmoteFlags{publicListed,private,nsfw,defaultZeroWidth,approvedPersonal,deniedPersonal,animated},aspectRatio,…}`; `EmoteSet {id,name,description,tags,capacity,ownerId,kind:EmoteSetKind,emotes,owner}` with `EmoteSetKind` `NORMAL|PERSONAL|GLOBAL|SPECIAL`. User lookup by Twitch id: `users{userByConnection(platform:TWITCH,platformId:"<id>"){style{activePaintId activePaint{id name data{…}}}}}`; works unauthenticated. |

### Emote-set flags and emote state (verified/docs)

- `EmoteSet.flags` in v3 (extension `common/Flags.ts`): `Immutable = 1<<0`, `Privileged = 1<<1`, `Personal = 1<<2 (=4)`, `Commercial = 1<<3`. The extension uses `flags & 4` to classify a set as `PERSONAL` and gives it no channel priority (`worker.http.ts:283–285`, `emote-set.handler.ts:14`). Siphon also uses `user.emote_sets[].flags & 4` for the signed-in account (`emote.rs:919`).
- `Emote.flags` (extension `types/app.d.ts`): `PRIVATE=1`, `AUTHENTIC=2`, `ZERO_WIDTH=1<<8=256`. Verified WIDEALERT is `flags:256`. Siphon pins `SEVEN_TV_ZERO_WIDTH = 1<<8` at emote.rs:586, with an extra tag fallback (`zero-width`/`zerowidth`) that is Siphon-only.
- `ActiveEmote.data.state` / `EmoteVersionState` (OpenAPI): `LISTED | PERSONAL | NO_PERSONAL`. The extension includes only `state.includes("PERSONAL")` when building a user's local emote map (`useCosmetics.ts:342–350`); Siphon keeps entries with `PERSONAL` and entries with no state list, skipping `LISTED`-only entries (`emote.rs:801–817`). `NO_PERSONAL` is not specially handled by Siphon.
- Capacities: channel/global sets and connection `emote_capacity` observed at 1000 (the free-tier "1000 Emote Slots" from 7tv.app/store); personal set observed at 5. These are account-plan values, not hard-coded protocol limits. Siphon does not enforce or surface capacities.
- Emote name rules (extension `Constant.ts`): `^[-_A-Za-z():0-9]{2,100}$` — 2–100 chars.

### Renditions and image selection

- v3 `host.url` is CDN-relative (`//cdn.7tv.app/emote/<id>`); `files[]` names `1x.webp`, `2x.webp`, `3x.webp`, `4x.webp`, matching AVIF/GIF and `static_name` first-frame variants. The extension builds a srcset and selects by `WorkerHttp.imageFormat` (default `WEBP`).
- Siphon picks `2x.webp` (or a name ending in `2x.webp`, then any WEBP, then the first file), prefixes `https:`, and sets `animated` from `data.animated` (emote.rs:822–857). It draws only that first frame; ZGUI's decoder is static. AVIF, 3x/4x, srcset, format negotiation and CSS animation are absent.

### Priority order (official vs Siphon)

- Official extension (`worker.http.ts:18–26`): `BTTV_GLOBAL=0, FFZ_GLOBAL=1, SEVENTV_GLOBAL=2, BTTV=3, FFZ=4, SEVENTV=5, TWITCH=6`. `ChatData.vue:37–79` queries sets sorted by `priority` ascending and assigns `active[name] = emote`, so later/higher wins: channel `SEVENTV > FFZ > BTTV > globals (7TV > FFZ > BTTV)`. `UserMessage.vue:161–179` passes `localEmoteMap: {...cosmetics.emotes, ...msg.nativeEmotes}`; `Tokenizer.ts:26–34` checks that local map (the sender's 7TV personal emotes plus Twitch-native emotes) **before** the channel/global map. Zero-width emotes overlay the previous emote when `data.flags & 256` (Tokenizer.ts:59–66), using a `VOID` token to hide the typed text; `chat.show_emote_modifiers` can hide BTTV/FFZ modifiers.
- Siphon (`emote.rs:110–124`, `notes/chat.md` Emotes): `personal(7TV) → BTTV personal → FFZ channel → BTTV channel → 7TV channel → FFZ global → BTTV global → 7TV global`, implemented as per-sender personal map → dense room table → dense global table. Twitch ranges are authoritative and positional; no Twitch-native emotes in the fallback map. Gap: provider order within channel/global differs from the extension (7TV channel is lowest there), no config for modifier display, no emote picker.

## 2. EventAPI v3 (`wss://events.7tv.io/v3`)

Base `https://events.7tv.io`; v3 supported, v2 skipped, v1 deprecated (archived README). SSE endpoint `https://events.7tv.io/v3` is documented as the recommended transport; Siphon uses WebSocket (`events.rs:23`; dev override `SIPHON_7TV_EVENT_URL`). Verified live SSE hello on 2026-12-15:

```
event: hello
data: {"heartbeat_interval":46664,"session_id":"01M9WRYH2RKE01Q2RZA5X9SEDH","subscription_limit":500,"instance":{"name":"event-api-4","population":66395}}
event: heartbeat
data: {"count":0}
```

### Frames (JSON: root `op`, `t` unix-ms, `d`)

| Op | Name | Direction | `d` |
|---|---|---|---|
| 0 | Dispatch | ↓ | `{type:<event type>, body:<ChangeMap>}`; extension also expects `matches:[<subscription ids>]` |
| 1 | Hello | ↓ | `{heartbeat_interval:u32 ms, session_id:string, subscription_limit:i32, instance?:{name,population}}` |
| 2 | Heartbeat | ↓ | `{count:u64}` |
| 4 | Reconnect | ↓ | (none) |
| 5 | Ack | ↓ | `{command:"SUBSCRIBE"|"UNSUBSCRIBE"|"RESUME"|…, data:…}`; subscribe data includes `{id:number,type,condition}`; resume data `{success, dispatches_replayed, subscriptions_restored}` |
| 6 | Error | ↓ | `{code:number, message:string}` |
| 7 | EndOfStream | ↓ | `{code:u16, message:string}` |
| 33 | Identify | ↑ | auth payload (extension enum defines it though the worker does not send it) |
| 34 | Resume | ↑ | `{session_id:string}` |
| 35 | Subscribe | ↑ | `{type:string, condition:{…string map}}` |
| 36 | Unsubscribe | ↑ | `{type:string, condition?:{…}}` (empty condition unsubscribes a whole type) |
| 37 | Signal | ↑ | (docs only; no payload documented) |

`ChangeMap` (docs + extension `worker/index.ts`): `{id:ObjectID, kind:ObjectKind, contextual?, actor:User, added?:ChangeField[], updated?:ChangeField[], removed?:ChangeField[], pushed?:ChangeField[], pulled?:ChangeField[], object?:<full object on create>}`. `ChangeField = {key:string, index?:int|null, nested?:bool, type?:string, old_value?:object|null, value:object|[ChangeField]|null}`; when `nested:true`, `value` is `[]ChangeField`. The emote-set handler walks `pushed/pulled/updated` for key `emotes` and emits `{id,user:actor,emotes_added,emotes_updated:[old,new][],emotes_removed}` (`emote-set.handler.ts`). Siphon ignores the ChangeMap entirely and refetches the whole set (`events.rs:174–189`, `chat.rs:2363–2430`).

Event types (docs): `system.announcement`, `emote.create|update|delete`, `emote_set.create|update|delete`, `user.create|update|delete`, `user.add_connection|update_connection|delete_connection`, `cosmetic.create|update|delete`, `entitlement.create|update|delete`; `*` wildcards (`emote.*`, `entitlement.*`) are allowed. The extension additionally handles `entitlement.reset` (`handler.ts:16`) even though the README table omits it.

### Conditions and what Siphon subscribes to

- `object_id` — used for `emote_set.*` (`emote_set.update`) and `user.*`; docs note "in most cases except creations, object_id is acceptable". Siphon: `{"object_id": set_id}` for each room's 7TV set and every known personal set (`events.rs:57`, `chat.rs:2059–2073`).
- Context condition — extension uses `{"ctx":"channel","platform":"TWITCH","id:<channel id>"}` for `entitlement.*`, `cosmetic.*` and `emote_set.*` (`worker.http.ts:192–201`). Siphon uses exactly this for `entitlement.*` per room (`events.rs:49–56`).
- Docs' SSE examples use legacy-ish `host_id`/`connection_id` conditions (`entitlement.*<host_id=60867b015e01df61570ab900;connection_id=1234>`, `cosmetic.*…`), and inline URL syntax `GET https://events.7tv.io/v3@emote_set.update<object_id=…>`. Siphon uses neither SSE nor inline subscriptions.
- Subscription cap: Hello's `subscription_limit` was 500 live; `MAX_SETS` is 256 personal sets plus per-room entitlement + set subscriptions (`emote.rs:161`), so the cap is respected in practice but is not read from Hello and has no backpressure/`Ack` verification.

### Entitlement payload used by Siphon

`entitlement.create/delete` dispatch body: `{object:{id:"01ENT",kind:"EMOTE_SET",ref_id:"01SET",user:{id:"01USER",connections:[{platform:"DISCORD",id:"123"},{platform:"TWITCH",id:"936171791",username:"yugi2x"}]}}}`. Siphon accepts only `kind == "EMOTE_SET"`, collects `connections[].id` where `platform == "TWITCH"`, sorts/dedupes, and adds/removes owner↔set pairs (`events.rs:225–275`, `chat.rs:2313–2361`). `BADGE`, `PAINT` and `entitlement.reset` are ignored (`Dispatch::Other`). Extension writes IDs as `<platform_id>:<kind>:<ref_id>` into IndexedDB and broadcasts `ENTITLEMENT_CREATED/DELETED`, with `onEntitlementReset` deleting every entitlement for a user.

### Reconnect / resume

- Docs: unexpected close → send op34 with previous `session_id`; on success the server ACKs and restores subscriptions and replays missed dispatches; missed heartbeats for 3 cycles ⇒ dead; close codes 4000/4006/4007/4008 reconnect (4007 with ≥5 min + jitter), 4001/4002/4003/4004/4009/4010 are client bugs (log and fix), 4005/4011 reconnect only on user action.
- Extension: `shouldResume` set on `onclose`, sends `RESUME`; on ACK failure calls `syncSubscriptions()`; reconnect jitter `backoff += 1000..5000`, capped 120000 ms; `syncSubscriptions` on Hello if a session id already exists.
- Siphon: Hello stores `session_id` but never sends op33/34; on reconnect it clears subscriptions and refetches every known set (`chat.rs:2281–2283`, `2294–2311`), with exponential backoff 500ms·2^(attempt−1) capped 60s and no jitter (`chat.rs:2174–2183`). No `Ack` handling, no replayed events, no close-code inspection, no Identify/auth. Functional but coarser than the extension.

## 3. Cosmetics (paints, badges, name colors/avatars)

Covered in detail in `notes/chat.md` §7TV Paints; summary with the extra v4 facts probed here:

- A Paint colors the **username** (not an emote); assignment is a user-style field (`style.paint_id` in v3, `User.style.activePaintId`/`activePaint` in v4). There is no `Paint` field on v3 Emote/ActiveEmote/EmoteSet.
- v4 `PaintData {layers:[PaintLayer!]!, shadows:[PaintShadow!]!}`; `PaintLayer {id, opacity, ty}` with linear-gradient (`angle`, `repeating`, `stops[{at,color:{hex,r,g,b,a}}]`), radial-gradient and image (`images[{url}]`) variants; image-backed paints animate. `PaintShadow {color, offsetX, offsetY, blur}`. v3 flat signed-int32 RGBA fields are deprecated in favor of `layers`. The old docs' `paints` query no longer exists (use v4).
- Rendering is gradient/image clipped to the glyph mask (CSS `background-clip:text` + transparent fill) with drop shadows; no dark/light variants.
- v3 `style.badge_id` and v4 `User.style.activeBadge` (`Badge{id,name,description,tags,images}`) are account cosmetics distinct from Twitch IRC badges. Extension loads static badges from FFZ when that extension is installed; 7TV badges are delivered as `BADGE` entitlements and `cosmetic.*` events. `activeProfilePictureId/activeProfilePicture/pendingProfilePictureId` are v4 avatar cosmetics; "username effects" beyond paint/color are not exposed by `UserStyle`. v3 `style.color` is a signed int32 RGBA; Siphon uses only Twitch's IRC `color` tag (`ChatUserView.color: Option<ChatColor>`).
- Live cosmetic updates require the 7TV extension's presence POST; a third-party client without a 7TV session sees no `cosmetic.*`/`PAINT` entitlements. A TTL cache of `activePaintId` per Twitch id is the documented cheap approach for a third-party client.

## 4. Siphon feature table

Status is against the current working tree. "Implemented" means the path exists and is wired end-to-end; "Partial" means a subset or a deliberate simplification; "Missing" means no code.

| Feature | Surface/API | Key wire fields/behavior | Limits/auth | Siphon status | Gap/notes |
|---|---|---|---|---|---|
| Global emote set | v4 GQL `emoteSets.global.id` → `emoteSets.emoteSet(id)` | `emotes(page,perPage) { totalCount items { alias flags { zeroWidth } emote { defaultName flags { animated defaultZeroWidth } images { url mime scale } } } }` | public; normalized cache `7tv4-global`, 1 h TTL | Implemented (migrated) | Pagination loops by `totalCount`; capacity not surfaced. |
| Channel emote set | v4 GQL `users.userByConnection.style.activeEmoteSetId` → `emoteSets.emoteSet(id)` | set id + all emote pages normalized to `{name,url,animated,zero_width}` | public; per-room load generation, cache `7tv4-{channel}` | Implemented (migrated) | Falls back from `activeEmoteSetId` to `activeEmoteSet.id`; no v3 REST calls remain. |
| Emote parsing/renditions | `data.host.url`, `files[].name`, `data.animated`, `data.flags`, `data.tags`, `data.state` | picks `2x.webp`; `animated` flag | static first frame only | Partial | AVIF/GIF/3x/4x, `static_name`, srcset and animation missing. |
| Zero-width emote | `flags & 256`, tags `zero-width`/`zerowidth` | `ChatSegment{zero_width:true}`; UI stacks overlay onto base | 7TV official bit 256 verified live | Implemented | Tag fallback is nonstandard but harmless; no modifier-visibility toggle. |
| Set flags / personal classification | `EmoteSet.flags & 4`, `EmoteVersionState` `[PERSONAL,LISTED,NO_PERSONAL]` | `flags&4` for own account; `state` for entries | public | Partial | `NO_PERSONAL` not handled; `LISTED`-only entries skipped as extension does. |
| Personal emotes (entitlements) | EventAPI `emote_set.update`, `entitlement.create/delete`, v4 GQL `emoteSets.emoteSet(id)` | `object.kind=="EMOTE_SET"`, `ref_id`, `user.connections[].id` | public EventAPI + v4 GQL, no 7TV login | Implemented (migrated) | `MAX_SETS=256`, FIFO eviction, sender-scoped map; v4 has no `state` field, so all entries in an entitled set are used; no `entitlement.reset` or `user.update` changes. |
| Own account personal set | v4 GQL `users.userByConnection { emoteSets { id kind } personalEmoteSet { id kind } }` | filter `kind == PERSONAL`, dedupe with `personalEmoteSet` | public | Implemented (migrated) | One-time discovery; not re-fetched on 7TV-side changes without an EventAPI dispatch. |
| EventAPI transport | `wss://events.7tv.io/v3`; ops 0/1/2/4/5/6/7, ↑35/36 | Hello `{heartbeat_interval,session_id,subscription_limit}`; `{op:35,d:{type,condition}}` | `subscription_limit=500` live | Partial | No Identify(33), Resume(34), Signal(37), Ack confirmation, close-code handling, or subscription-limit enforcement. |
| `emote_set.update` live refresh | Dispatch `{d:{type,body:{id,…}}}` | refetch whole set; dedupe in-flight with `set_pending` | public | Implemented | Does not apply `added/updated/removed/pushed/pulled` ChangeMaps incrementally. |
| `entitlement.*` live refresh | Dispatch body `object.kind/ref_id/user.connections` | add/remove owner pairs, republish owner's ring messages | public | Implemented | Only TWITCH connections; only EMOTE_SET kind. |
| Reconnect behavior | op34 Resume + Ack, or full resync | extension resumes session and replays dispatches | session_id from Hello | Partial | Siphon always reconnects fresh and refetches every set; no replay/resume. |
| Presence / broadcast entitlements | `POST /v3/users/{id}/presences` | `{kind:1,passive,session_id?,data:{platform,id}}` | 7TV account auth; 10 s/channel throttle | Missing | Third-party clients never trigger other chatters' entitlement broadcasts; current personal set coverage relies on extension presence. |
| Badges (7TV cosmetics) | `BADGE` entitlements, `cosmetic.*`, `style.badge_id/activeBadge` | `Badge{id,name,images}` | EventAPI + presence | Missing | UI badge chips come from Twitch IRC `{set,version}` text only (`app.rs:3724–3735,4724–4726`). |
| Paints / username effects | `PAINT` entitlements, v3 `style.paint_id`, v4 `User.style.activePaint/data` | `PaintData.layers/shadows` clipped to glyph mask | public read, live via presence | Missing | No fetch, protocol field, or CSS mask. `notes/chat.md` §7TV Paints is the design. |
| Username color / avatar cosmetics | v3 `style.color`; v4 `activeProfilePicture*` | signed int32 RGBA; image variants | public read | Missing | Siphon draws only Twitch IRC `color` and Twitch profile images. |
| Emote picker / menu | extension emote menu, personal emotes promo | local + channel + global sets, sorted by name length | n/a | Missing | Phase 7 in `notes/chat.md`; composer sends text only. |
| Emote images over Riffle | `Request::GetEmoteImage{id:u128}` | daemon `PictureCache` in `emotes/img`, 256 KiB cap | local cache | Implemented | UI fetches by content id, first frame shown; transparent/zero-width stacks implemented in `app.rs:4803–4993`, `css.rs:2261–2357`. |
| Third-party toggle | daemon config `chatThirdPartyEmotes` | disables all provider sets and EventAPI/BTTV sockets | config | Implemented | Twitch ranges unaffected. |

## 5. Prioritized gap list

1. **Paints (username cosmetics)** — no v3/v4 fetch, no protocol field, no glyph-mask rendering; `notes/chat.md` §7TV Paints sketches a daemon-side pre-rendered painted-name image or first-stop fallback.
2. **7TV badges and other cosmetics** — no `cosmetic.*` subscription, no `BADGE`/`PAINT` entitlement handling, no `style.badge_id`/v4 `activeBadge`, no avatar cosmetics; chat badges remain Twitch text chips.
3. **Own-account presence and entitlements** — no `POST /v3/users/{id}/presences` (passive/broadcast), so own 7TV cosmetics and other chatters' personal sets are not published; requires a 7TV session and 10 s/channel throttle.
4. **Incremental `emote_set.update`** — ChangeMap (`added/updated/removed/pushed/pulled`) is ignored in favor of a full REST refetch; correctness is fine, bandwidth and latency are not.
5. **EventAPI session handling** — no op34 Resume/Ack/close-code logic; misses events during a disconnect and refetches everything after Hello. Honor `subscription_limit` (500 live) and add jittered backoff.
6. **`entitlement.reset` / `user.update` connection changes** — extension handles both; Siphon only handles create/delete, so a reset or a switched channel set can leave stale personal emotes.
7. **Priority parity** — official `SEVENTV > FFZ > BTTV` channel and `7TV > FFZ > BTTV` global, with sender-local first; Siphon uses FFZ > BTTV > 7TV. Decide whether to match the extension or document the divergence; add an emote picker and a modifier-visibility toggle.
8. **Renditions/animation** — AVIF/GIF and `static_name` selection, srcset/scale, animated rendering; the protocol already carries `animated`, so this is mostly UI/cache work.
9. **Minor** — send `X-7tv-Missing-EmoteSet-Aware: 1`, handle `NO_PERSONAL`, surface set capacity/`emote_count`, and consider SSE (the docs' recommended transport) if the WebSocket becomes unreliable.

## 6. Sources

- Official EventAPI README: <https://github.com/SevenTV/EventAPI> (archived 2024-02-22; points to <https://github.com/seventv/seventv>).
- 7TV API docs (v3 OpenAPI + EventAPI): <https://7tv.app/api/docs>, raw spec <https://7tv.io/v3/docs> (fetched 2026-12-15).
- 7TV Extension source (master, fetched 2026-12-15): <https://github.com/SevenTV/Extension> — especially `src/worker/worker.http.ts`, `src/worker/worker.events.ts`, `src/worker/event-handlers/{entitlement,emote-set,cosmetic,user,handler}.*`, `src/composable/useCosmetics.ts`, `src/app/chat/{ChatData,UserMessage}.vue`, `src/common/chat/Tokenizer.ts`, `src/common/Flags.ts`, `src/types/app.d.ts`.
- Live probes 2026-12-15: `https://7tv.io/v3/emote-sets/global`, `/v3/users/twitch/936171791`, `/v3/emotes/01GD0BSJMG000FR6FMGA73Z2C6`, SSE `https://events.7tv.io/v3`, and v4 GQL introspection at `https://api.7tv.app/v4/gql`.
- In-repo: `notes/chat.md`, `crates/daemon/src/chat/emote.rs`, `crates/daemon/src/chat/events.rs`, `crates/daemon/src/chat.rs`, `crates/shared/src/riffle/protocol.rs`, `crates/ui/src/app.rs`, `crates/ui/src/css.rs`.
