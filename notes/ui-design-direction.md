# UI design direction

Status: the `16-manage-b2` design is ported to the ZGUI window
(`crates/ui/src/app.rs`, `crates/ui/src/css.rs`). Manage is the notifier desk;
Watch is the viewing stage. The video decoder/player, Twitch chat and channel
points are not wired yet, so Watch is a shell over live channels with honest
empty states for those three. The follow-ups requested after the port
(TV device-flow login/logout, Preferred quality, 1280x720 default size, real
points/streaks) are specified in `notes/ui-settings-login-points.md`.

The target is a dense desktop tool: square panels, rounded controls and chips,
color where it carries meaning, and functional first. No em dashes in UI copy;
plain tool labels, no explanatory narration.

## System approach

- Keep ZGUI's token system (`ThemeProvider`, `Theme::with_css`). `THEME_CSS`
  themes zgui-ui controls (inputs, selects, switches, tooltips, context menus,
  toasts); `SHEET` styles the hand-written classes. Every color in both is
  OKLCH. No hex literals.
- The palette follows the Twitch desktop surfaces measured live:
  - body / paper / top bar / video surround: hinted grey 1
    `oklch(0.165 0.004 285.9)`;
  - panels / chat dock: hinted grey 2 `oklch(0.210 0.006 285.9)`;
  - inputs: hinted grey 3 `oklch(0.241 0.008 285.8)`;
  - raised controls, hover and points bar: hinted grey 4
    `oklch(0.271 0.011 285.6)`;
  - borders: hinted grey 6 `oklch(0.356 0.015 285.6)`; hairlines grey 4;
  - text: grey 14 `oklch(0.953 0.003 286.3)`, grey 11
    `oklch(0.869 0.008 286.2)`, dim grey 9 `oklch(0.751 0.016 286.0)`.
- Semantic hues stay distinct: live red, recording violet, error amber, synced
  green, focus blue, channel hues for avatars/edges/swatches/switches. Channel
  display names stay neutral; color lives in the avatar, edge bar and swatch.
- Square cards, rows, panels, inputs? Cards and panels are square (radius 0);
  switches, buttons, chips and the chat box use rounded radii. Switches are
  rebuilt as 37×21 pills with a 16px round thumb; checked track is grey 14 with
  a paper thumb.
- Chrome is drawn client-side (`Decorations::None`): the top bar is the drag
  handle with eight resize grips, custom minimize/maximize/close buttons, and
  the close button replicates the Windows tray-hide veto rather than calling
  `window.close()` there. ZGUI does not expose Snap Layouts.

## Typography

- **Archivo** variable (`UIFont`) for UI text: axes `wght` 100–900 and `wdth`
  62–125, set through `font-variation-settings` because `font-weight` alone
  does not drive the axes. Root is `wght` 400, `wdth` 92; dense metadata uses
  `wdth` 85. Primary Emoji faces are prepended to the fallback stack at runtime
  (see `emoji_family`).
- **Chillax** variable (`BrandFont`, ITF Free Font License 2.0) for the brand
  wordmark, Manage/Watch segmented control, right-rail tabs and channel names.
  `crates/ui/build.rs` downloads it into `OUT_DIR`; `SIPHON_CHILLAX_TTF`
  overrides; it is never committed.

## Top bar

- 44px, paper background, one hairline bottom border. Left: logo (embedded
  `icons/icon.png` through `ImageBytes`), "Siphon" wordmark, divider, daemon
  status (pulsing green dot when connected, amber while connecting, pipeline
  and recording counts — hidden below 900px). Center: Manage / Watch segmented
  pill in a grey-4 track with the active segment paper-on-ink. Right: account
  login/avatar from `config.account` (dim grey avatar when signed out), then
  46px minimize / maximize-restore / close caption buttons. The logo/window
  icon source stays in `crates/ui/icons/`.
- Below the bar: the dismissible error strip (`Update::Error`) and update
  banner (`UpdateView`) when present; both run in either mode.

## Manage

- Two bounded columns inside a 1440px max-width wrap: channels panel grows,
  right rail is fixed 352px; both scroll internally, never the page. At
  ≤1020px channel rows wrap (name block first, switches/actions second line).
- Channels panel: head ("Channels", `N live · M total`), toolbar (filter input
  — login/display-name match only, Escape clears; add-login field capped at 25
  chars and Enter submits; `Add channel`), then the keyed channel list.
- One channel row:
  - 3px left edge in the channel hue; 32px avatar (cached Twitch picture, else
    initials on a muted hue circle);
  - one status ball: solid amber error (resolve or pipeline/disk failure),
    pulsing violet recording, pulsing red live, solid grey offline; title
    "Resolve failed" only for a channel resolve error, otherwise the stream
    title or "No title";
  - meta line: game · viewers · `Collab X` · uptime while live, or game · last
    live while offline; error text in amber when the row has an error;
  - `Notify LIVE`, `Notify TITLE`, `Record` pill switches (per-channel prefs in
    `ui.json`; `Record` is `Request::SetRecord`);
  - live rows show `▶ Watch` (promotes the stream to the Watch anchor and
    switches mode); offline/error rows show the status word; `×` removes with
    an 8s Undo toast (a real re-add; pref switches are kept);
  - pin control on hover/focus (amber when pinned, adds a `Pinned` tag) plus a
    right-click ContextMenu accelerator for Pin/Remove.
- Right rail pills: **Recordings**, **Notifications**, **Settings**.
  - Recordings: live `PipelineView` rows (channel avatar/edge, title, variant
    or quality, position, bytes, segments, progress bar, `16:9` plus `9:16`
    when `config.record_dual_format` is on, status Recording now / Complete /
    Failed, Stop), empty row, and the pinned ad hoc form at the bottom:
    `Record once` login, free-text quality (Twitch variant id, optional; left
    empty for the default), `Portrait also` bound to `SetRecordDualFormat`, and
    Record. The form shows the daemon's config directory requirement error
    through the normal error strip.
  - Notifications: the client's live notices (newest first, sorted with
    relative time; icons for live/title changes) and the daemon log ring as
    `[target] message` monospace lines (error lines amber), with connection,
    pipeline and writing counts in the Logs subhead.
  - Settings: notification-filter chips with add/remove; recording directory
    with inline edit + Save/Disable (`SetRecordDir`, persisted in the daemon's
    `config.json` as `recordDir`); HDR Off/Auto/On and VRR
    (`Display::set`); Title/game changes, Silent notifications (inverse of the
    sound switch), Capture portrait also (`SetRecordDualFormat`); Remote daemon
    pairing (endpoint, daemon key, XXX-XXX code, two-step Pair/Confirm and status
    — the real Riffle pairing flow, no fake local/remote toggle); read-only
    Twitch account row from `config.account`. Preferred quality and Log out are
    pending the protocol/daemon work specified in
    `notes/ui-settings-login-points.md`.

## Watch

- Fullscreen-first stage: video column (flex) plus 320px chat dock (in-flow,
  never an overlay), bottom functional strip, and a 36px fullscreen button at
  the wall's top right. The wall is flex rows (no CSS grid): 1 stream 1×1,
  2 streams 2×1, 3–4 2×2, 5–6 2×3, 7–9 3×3; exact 16:9 tiles sized from the
  wall-wrap border observation, max 9 streams, centered and top-aligned.
- Each tile is a placeholder video surface (channel-hue radial/linear gradient
  with initials — the honest stand-in until the decoder exists), 1px
  channel-hue underline, or a 14px group-color segment plus channel hue when
  the stream belongs to a sync group. Clicking a tile promotes it to anchor.
  The first live channel is the fallback anchor.
- Local wall state (`Wall` in `app.rs`): anchor + selected live channels, sync
  groups (multiple independent groups, each with a color, members, synced and
  syncing flags, shift table; `Sync as group` / `Update group` / `Sync` /
  `Unsync` / delete / load group, 900ms `Listening. Comparing audio.` pass,
  then `Group synced. X shifted by N seconds.`), selection for grouping,
  per-stream mute override (non-anchor streams mute by default), last action
  status, active chat pill.
- Functional strip rows: Row A sync groups/empty hint; Row B status text, wall
  chips (swatch, neutral name, selection check, group dot, speaker mute toggle,
  remove ×), `Sync as group`/`Update group`, Clear, progress bar while
  listening; then the horizontal candidate strip of live off-wall channels
  (`Add` video card + `+ Add`), disabled at 9 with `Wall full. 9 streams max.`.
  The guest-login form from the prototype is omitted: the daemon has no
  watch-without-following API.
- Chat dock: header + numbered wall-channel pill switcher (active follows the
  anchor unless chosen), points bar with the honest "Points are not tracked
  yet." state, messages area with "Chat is not connected yet.", disabled
  composer. No mock messages/points ship.
- Fullscreen uses `window.set_fullscreen(Some(FullscreenMode::Borderless))`
  and observes `window.fullscreen()` to drive the `immersive` class:
  top bar/chat/strip hide; the strip is translated below the bottom edge and
  peeks up when the pointer enters the 24px hover zone; an edge button appears
  on wall hover to reopen the chat dock in flow (shrinking the wall); the
  fullscreen and edge buttons fade after 2.5s without pointer movement.
  Escape closes the chat first, then exits fullscreen; exiting fullscreen
  resets chat/peek/idle state. The hover strip auto-hides with no pin control.

## ZGUI notes for this window

- `vector` elements with `prop:svg` need explicit width/height (for example
  `.icon { width:14px; height:14px }`); unstyled vectors collapse to nothing.
- `row`/`column` are flex; `text` defaults inline, so width/ellipsis rules
  belong on a block/box wrapper (strip label and action status do this).
- `:has()` is out of reach in this revision; keep the hover-strip behaviour in
  signals (`strip_peek`). `background-position` animation is unread, so the
  recording bar is a solid amber fill rather than a moving stripe.
- Do not animate `scale()` on glyphs; status pulses are on drawn boxes, and
  title motion is translation-only. The old hover-scroll title marquee is not
  part of this port.
- The channel row status ball, settings switches, selects, tooltips and
  context menus come from zgui-ui; their overrides are scoped with `.app ...`
  and the toast overrides use the portal's class directly.

## Iteration loop

Visual changes do not need a rebuild. `app::run` reads `SIPHON_SHEET` and
`SIPHON_THEME_CSS` at startup as replacement CSS text, and `SIPHON_FONT_UI` /
`SIPHON_FONT_BRAND` register local font files. A checkpoint is: edit the dev
CSS (extract `SHEET` from `css.rs`), restart the binary, screenshot. Only
view-structure, Rust state or data-model changes need a compile.

## Open

- Real video decode/player in Watch tiles (see `video-decode.md`); real audio
  sync for sync groups; Twitch chat and points/streak data in the chat dock
  (see `points-and-drops.md` and `ui-settings-login-points.md`); a
  guest/watch-without-following API; account TV device-flow login/logout and
  Preferred quality (see `ui-settings-login-points.md`); the 1280x720 default
  window size; any texture/pattern pass is still not started.
