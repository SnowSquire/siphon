# UI follow-ups: account login/logout, preferred quality, default size, points/streaks

Status: handoff spec (2026-12-14). The port of `16-manage-b2` landed in
`oqvuyozv`; this document records the corrections requested afterwards. Do
not mix it with the other agent's uncommitted Hermes live-refresh work in
`crates/daemon/src/{app,constants,gql,hermes}.rs`.

## What is actually implemented today

**Twitch TV login is not implemented.** Only the credential storage half is
in the tree:

- `crates/daemon/src/auth.rs` stores `tvRefresh` in `auth.json` v2 beside the
  legacy web `token`; `load_tv_refresh` and `save_tv_refresh` exist and are
  marked `#[allow(dead_code)] // ... not yet wired`.
- `validate`/OAuth validation and the legacy web-token path exist, but there
  is no device-flow start, no polling, no token refresh loop, and no logout.
- `crates/shared/src/riffle/protocol.rs` has no login, login-status, cancel
  or logout request/update, and `Account` carries only `login` and `user_id`.
- The UI's top-bar account and Settings account row are read-only from
  `config.account`; Settings has no Log out.

**Channel points and watch streaks are not implemented.** `notes/points-and-drops.md`
is a phase-1 design, not code. There is no `watchpoints` daemon module, no
`SendEvents`/`BatchGetWatchStreaks`/`ChannelPointsContext` GQL, no
`community-points-user-v1`/`viewer-milestones` Hermes topics, no bonus-claim
path, and no points/streak fields in the Riffle protocol. The UI's points bar
reads "Points are not tracked yet." and the channel meta lines omit points/
streak because there is no real data. The prototype's points, streaks, bonus
claim and chat numbers were mock data. Drops are explicitly deferred in the
design note.

**Chat is also still unbacked**: the chat dock is an in-flow shell with
"Chat is not connected yet." and a disabled composer. That is separate from
this document.

The uncommitted daemon edits currently in the working copy are the Hermes
`stream-up` live-refresh retry/dedup work, not auth or points. Treat them as
another agent's active change.

## 1. Default window size: 1280×720

In `crates/ui/src/app.rs` (`run`, the `app()` builder) change:

- `.with_size(1000.0, 760.0)` → `.with_size(1280.0, 720.0)`.
- Keep `.with_min_size(840.0, 560.0)`.
- Verify Manage and Watch at 1280×720 and at 840×560. At widths above 1020
  the channel rows use the unwrapped layout; the right rail stays 352px and
  the wall (with the 320px chat dock) has 960px of width at 1280.

## 2. Settings additions

### Log out / account state

The account row is the real Twitch account state, not a mock toggle.

- **Signed out**: "Not signed in"; the row offers **Log in**, which starts the
  TV device flow below (same flow as the top-bar account button).
- **Signed in**: shows the account login and avatar (if available) and
  **Signed out**-free copy `Signed in`; the button reads **Log out**.
- **Log out** sends a daemon intent that clears the stored TV refresh token
  (`auth::save_tv_refresh("")` or an explicit clear) and `config.account`,
  stops any pending device-flow poll, clears runtime access token, and
  publishes the resulting config/auth update on the Riffle bus. Also clear the
  legacy `auth.json` web token if present, so a logout from an upgraded install
  really signs out; no web-token prompt is ever shown. The top-bar account
  cluster and Settings row must flip to signed out automatically from the
  update, without a window restart.
- If the refresh token later stops working (revoked or rotated elsewhere), the
  state becomes signed out / "Log in again", features stay off, and at most one
  notice fires per transition (see `notes/points-and-drops.md`).
- Settings keeps the read-only account fallback if the daemon is unreachable,
  but a reachable daemon's auth state is authoritative over `config.account`.

The top-bar account area should follow the same states: signed out shows
"Log in" (click starts the flow); in progress shows the pending panel/code;
signed in shows login + avatar, and clicking opens the small account menu
(who is logged in, refresh/credential state, Log out) described in
`notes/points-and-drops.md`. Settings still has the explicit Log out button.

### Recording directory persistence

The Settings row must have a durable home; do not leave it as mock text. The
daemon side already exists and this port already calls it:

- **Where it is saved**: the daemon's `config.json` (in the daemon app config
  directory, key `recordDir`), as `Config::record_dir: Option<String>`. It is
  intentionally daemon config, not client `ui.json`: a remote UI must set a
  path on the daemon machine, and the recorder runs there.
- **How it is written**: UI Settings **Change** opens the inline path field;
  Save sends `Request::SetRecordDir(Some(path))`, Disable sends
  `Request::SetRecordDir(None)`. The daemon updates `config.record_dir`,
  calls `registry.set_output(...)`, publishes `Update::Config` (which updates
  `UiState.config` and the Settings row), and queues the config save, so the
  path survives a daemon/UI restart. `None` or an empty string disables
  recording and makes `RecordOnce` fail with "recording needs an output
  directory" until a path is set.
- **Default = `<OS Videos>/Siphon`**: the daemon resolves the OS's native
  Videos directory through the platform's own mechanism and appends `Siphon`
  (capitalized, matching the app name and the prototype; created on first
  use). It is Siphon, not Twitch: `/twitch` would collide with official Twitch
  tooling and misattribute recordings made by this app. Never assume
  `~/Videos` or `%USERPROFILE%\Videos` as the primary path: those
  are wrong when the Videos folder is relocated, localized, OneDrive-backed, or
  configured through XDG.
  - **Linux/BSD (XDG User Directories spec)**: read
    `$XDG_CONFIG_HOME/user-dirs.dirs` (default `$HOME/.config/user-dirs.dirs`)
    and parse `XDG_VIDEOS_DIR` as the spec defines it: either `$HOME/<relative>`
    with the spec's quoting/backslash escaping, or an absolute path. Do not
    shell out to `xdg-user-dir` from the reactor; parse the file directly (or
    match `xdg-user-dir VIDEOS` semantics). If that file or the variable is
    absent, fall back per the spec to the system default from
    `$XDG_CONFIG_DIRS/user-dirs.defaults` (normally `/etc/xdg/user-dirs.defaults`),
    and only then to a conventional path as a last-resort warning path.
  - **Windows (Known Folders API)**: call `SHGetKnownFolderPath` with
    `FOLDERID_Videos` (`windows-sys` `Win32::UI::Shell::SHGetKnownFolderPath` +
    `Win32::UI::Shell::FOLDERID_Videos`, freeing the result with
    `CoTaskMemFree`; the crate already enables `Win32_UI_Shell` and
    `Win32_System_Com`). Do not construct `%USERPROFILE%\Videos`; the Known
    Folder API returns the redirected/OneDrive/localized Videos location. Use
    a profile-based fallback only if the API fails, and log that fallback.
  - **macOS** (if ever built): `NSSearchPathForDirectoriesInDomains` with
    `NSMoviesDirectory`, not a hardcoded `~/Movies`.
  The daemon resolves the default (not the UI): a remote UI displays the path
  the daemon reports, and the daemon is the side that creates the directory and
  writes recordings there.
- **Config/migration**: resolve the default when creating a new daemon config
  (store the resolved path in `recordDir` so the file is explicit). For an
  existing file without `recordDir`, resolve the default on load; represent an
  explicit user **Disable** distinctly from "field absent" (for example keep
  `"recordDir": null` / a `recordDirDisabled` flag) so a user who clicked
  Disable does not get the default silently re-enabled on the next daemon
  start. The Settings row shows the resolved path by default; "Not set" is
  only the explicitly disabled or resolution-failed state, and `RecordOnce`
  reports the output-directory error only in that state.
- **Remote daemon**: the path is a path on the daemon's filesystem; a remote
  UI cannot browse or open it. A native folder picker on the UI machine would
  still only be usable for a local daemon; the plain path field works for both.
- **Verification**: on a fresh daemon config confirm the default shows the
  native Videos path (custom `XDG_CONFIG_HOME/user-dirs.dirs` with
  `XDG_VIDEOS_DIR` set to a non-default location on Linux; the Known Folders
  result on Windows), not a hardcoded profile path. Change the directory in
  Settings, confirm `config.json`'s `recordDir` is written, restart the
  daemon/UI and confirm the row shows the saved path; Disable persists as
  disabled across restart and Record once reports the directory requirement.

### Preferred quality

Add a persisted client preference, **Preferred quality**, under Settings
(main settings, alongside Recording directory):

- Options match the prototype's select: **Source**, **1440p**, **1080p**,
  **720p**, **480p**; default **Source** (best available).
- Store it in `ClientSettings` (`crates/shared/src/settings.rs`, `ui.json`,
  serde default so existing files load unchanged). It is a client preference,
  not daemon config.
- Use it as:
  - the default for the Recordings rail's ad-hoc **Record once** form (the
    existing free-text quality field can remain as an override if useful, or
    the select can replace it);
  - the quality for future Watch lanes (`Request::StreamOpen { key, .. }`) and
    for per-channel recording monitors where the daemon supports it.
- Daemon caveat: `choose_variant` currently matches the exact Twitch variant
  id (`1080p60`, `720p60`, `chunked`, ...), while the preference is a
  human-facing resolution. Either add a daemon-side mapping ("Source"/best →
  `None`, resolution → best variant at or below that height, e.g. 1440p →
  highest ≤1440p) and apply it to `RecordOnce`/monitors, or persist the
  resolved variant id. Document the chosen rule and keep `None` = first
  variant for Source. Current monitor recordings use the default variant; the
  preferred quality should not be claimed to affect them until daemon support
  lands.

## 3. Twitch TV device-flow login ("pretend to be Twitch for TV")

Use the TV OAuth client (the one noted in `notes/points-and-drops.md`):
`client_id = ue6666qo983tsx6so1t0vnawi233wa`. This is the standard OAuth 2.0
device authorization grant, driven by the daemon, with the browser and code
UI on the UI machine.

### Flow

1. **Start** from the UI's **Log in** button (top bar account area or Settings
   account row). The UI sends a Riffle login-start intent. The daemon requests
   a device code from Twitch's OAuth device endpoint with the TV client id
   (and the scope set required for Hermes/points/playback; confirm the exact
   scopes against the TV client when implementing).
2. **Twitch answers** with a device code, a six-letter user code (the
   `user_code` Twitch issues; display it verbatim, uppercase with clear
   spacing), a verification URL, an expiry and a polling interval. The daemon
   publishes a login-pending state to the UI.
3. **UI opens the default browser** to the verification URL on the user's
   machine and displays the six-letter code (large/selectable, with copy
   affordance if cheap) plus a short "Waiting for approval" state and a
   **Cancel** button. Because a daemon may be remote, the daemon only returns
   the URL/code; the UI opens it locally:
   - Windows: `ShellExecuteW`/the existing `open_url` pattern in
     `crates/ui/src/notify.rs`;
   - Linux: `xdg-open <url>`;
   - macOS: `open <url>`.
   The browser is opened once on start; offer "Open browser again" if the user
   closed it.
4. **Poll acceptance** from the daemon about every 5 seconds: use the
   interval Twitch returned when present (5s as the default), with the OAuth
   device-flow token request (`grant_type=urn:ietf:params:oauth:grant-type:device_code`).
   Handle `authorization_pending` (keep waiting), `slow_down` (extend the
   interval), `expired_token` (fail as expired), `access_denied` (fail as
   declined). Polling runs as a daemon job on the one reactor loop, never
   blocking it; the UI does not poll Twitch itself.
5. **Sign in automatically** on success. The token response carries the
   access token and refresh token. Persist only the refresh token via
   `auth::save_tv_refresh`; keep the access token in memory and refresh it on
   expiry/failure. Validate/fetch the account under the TV access token and
   write `login`/`user_id` into `config.account` (and avatar content id if
   `Account` is extended per `notes/points-and-drops.md`), save config, and
   publish the new auth/config state. The top bar and Settings account row
   flip to signed in without user action.
6. **Cancel / fail** stops or drops the poll job, clears only pending state,
   leaves any existing valid credentials untouched, and returns the UI to
   signed out with a retryable message. Logout during pending cancels too.
7. **Refresh / revocation**: refresh the access token from the stored refresh
   token as needed; an invalid refresh token transitions to the
   "Log in again" signed-out state with one notice per transition. Once the TV
   token is available, wire it into Hermes `authenticate` and the points
   topics per `notes/points-and-drops.md`.

### Riffle protocol surface (shared, both sides together)

Add types in `crates/shared/src/riffle/protocol.rs`:

- Requests: `LoginStart`, `LoginCancel`, `Logout`.
- An auth/login view, for example:

  ```rust
  enum LoginPhase {
      Idle,
      Pending { user_code: String, verification_uri: String, expires_at_ms: i64 },
      Authorizing, // accepted, exchanging/storing token
      Failed(String),
  }
  ```

  plus the signed-in account (`Option<Account>`), or a single `AuthView`
  carrying both the credential state and the pending login. Carry it in
  `Snapshot` and publish it as a new `Update` variant (and keep
  `Update::Config` for `config.account`). A pending login is state, not a
  request/response pair, so a UI reconnecting mid-flow can resume showing the
  code and "Open browser again".

### Daemon work

- New device-flow module/jobs: request device code, poll token endpoint on
  the interval, exchange/store refresh token, validate account, refresh access
  token later, cancel on request/logout.
- Constants/edge support: add the OAuth device/token endpoints to
  `constants.rs` and `use_edge`/`--debug` so `servermock` can serve the whole
  flow offline (device response, pending polls, approval, token refresh,
  logout; include a deterministic six-letter code for tests).
- Persist config/account changes through the existing config save path and
  publish on the bus; emit a log entry on approval/logout/failure.
- Keep the daemon usable with no credential: points/streaks/login-gated
  features stay off, everything else works.

### UI work

- Top-bar account button states (Log in / pending code panel / signed in
  account + menu) and Settings account row states + Log out; reuse the
  existing Riffle worker/intent queue; no blocking CHTTP in the UI.
- Open-browser helper shared across platforms (promote the Windows
  `open_url` from `notify.rs` or put a small opener in the UI crate).
- Show the six-letter code clearly, allow Cancel, allow reopening the browser,
  and show timeout/denied/failed messages in plain copy without em dashes.

## 4. Channel points and watch streaks (what the UI expects next)

If the goal is for the ported UI to show real points/streaks rather than the
current placeholder:

1. Implement the phase-1 daemon work in `notes/points-and-drops.md` first:
   TV credential + stable `X-Device-Id` in config; `SendEvents` minute-watched
   heartbeat with slot gate (max two credited channels), `BatchGetWatchStreaks`
   confirmation, `ChannelPointsContext` balance/claim, bonus claim; Hermes
   `community-points-user-v1` / `viewer-milestones`; one reactor job loop;
   tests and servermock support. Drops stay deferred.
2. Add the phase-2 wire fields in `siphon-shared`: per-account points balance,
   per-channel watch-streak count/state, credited/earning status for the two
   slots, available bonus claim. Carry them in `Snapshot`/new `Update`s so the
   UI re-renders on `points-earned`/claim pushes.
3. Wire the existing UI surfaces:
   - Watch chat dock points bar: gem, comma-formatted balance, streak flame
     count, "Earning"/"Not earning" for the active channel or first two wall
     streams, bonus claim button; guest/unbacked message only when no account
     or no data.
   - Manage channel rows: `· ◆ N pts` and flame streak count segments in the
     live meta line when the channel has real data.
   - Notification/log entries for claims and streak confirmations.
4. Login (section 3) is the prerequisite: no TV credential, no account, every
   points/streak feature stays off and the UI shows the signed-out state.

## Verification checklist for the implementing agent

- `crates/ui/src/app.rs` opens at 1280×720, min 840×560; screenshots of
  Manage/Watch at both sizes, no page-level scroll in Manage.
- Settings shows Preferred quality (persisted in `ui.json`, survives restart)
  and Log out/Log in; logout clears credentials/config and updates both top
  bar and Settings without restart.
- Settings shows the recording directory from `config.json`'s `recordDir`;
  changing it writes that daemon config field, survives a daemon/UI restart,
  and Disable clears it (`SetRecordDir(None)`).
- Device flow against `servermock` (`--debug` + `SIPHON_HERMES_URL`):
  start → six-letter code + browser URL → pending polls at ~5s → approve →
  auto signed-in, refresh token in `auth.json`, account in `config.json`;
  cancel/expire/deny paths; logout.
- `cargo clippy -p siphon-ui --all-targets`, `cargo test -p siphon-ui`,
  daemon tests, `cargo +nightly fmt --all -- --check`.
- Keep the other agent's daemon edits separate; land shared protocol changes
  both-sides-together.
