//! TV device-flow login: the daemon-side enrollment behind the UI's
//! Log in button.
//!
//! The flow is a small state machine on the app loop, like the GQL
//! baseline: jobs do the HTTP (device code request, one poll, the
//! exchange+validate), completions land as `JobDone`s, and every
//! generation is epoch-tagged so a cancel really cancels — a late
//! completion from a superseded attempt changes nothing. Both halves
//! of the TV credential are stored (in `auth.json`, via `auth`):
//! startup validates and reuses the stored access token, because this
//! client cannot be refreshed without its client secret (probed live:
//! the refresh grant answers `missing client secret`, the device-code
//! exchange does not). The refresh grant is attempted only when the
//! stored access token is definitively rejected, so a client that
//! gains a secret later still works (see `request_startup_tv_token`).

use std::rc::Rc;
use std::time::Duration;

use siphon_shared::riffle::Account;
use siphon_shared::riffle::AuthView;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LoginPhase;
use siphon_shared::riffle::Update;
use sonic_rs::json;

use crate::app::App;
use crate::app::JobDone;
use crate::auth;
use crate::gql;
use crate::time::now_iso;
use crate::utils::Generation;

/// One login attempt's state. `phase` is what the UI sees; the rest is
/// the polling machinery behind `Pending`.
#[derive(Debug, Clone)]
pub enum LoginFlow {
    Idle,
    /// The device-code request is in flight.
    Requesting {
        epoch: Generation,
    },
    /// Waiting for the user to approve the code; polls are scheduled.
    Polling {
        epoch: Generation,
        device_code: String,
        user_code: String,
        verification_uri: String,
        expires_at_ms: i64,
        interval: u64,
    },
    /// Approved; the exchange job is running.
    Authorizing {
        epoch: Generation,
    },
    Failed(String),
}

impl LoginFlow {
    const fn epoch(&self) -> Option<Generation> {
        match self {
            Self::Idle | Self::Failed(_) => None,
            Self::Requesting { epoch }
            | Self::Polling { epoch, .. }
            | Self::Authorizing { epoch } => Some(*epoch),
        }
    }

    fn phase(&self) -> LoginPhase {
        match self {
            Self::Idle => LoginPhase::Idle,
            // No code to show yet: from the UI's chair this is the same
            // "getting started" beat as exchanging the approved code.
            Self::Requesting { .. } | Self::Authorizing { .. } => LoginPhase::Authorizing,
            Self::Polling {
                user_code,
                verification_uri,
                expires_at_ms,
                ..
            } => LoginPhase::Pending {
                user_code: user_code.clone(),
                verification_uri: verification_uri.clone(),
                expires_at_ms: *expires_at_ms,
            },
            Self::Failed(message) => LoginPhase::Failed(message.clone()),
        }
    }
}

/// The login subsystem's state, owned by `App` as one field: the
/// device-flow attempt, both halves of the TV credential (runtime
/// mirrors of `auth.json`, seeded once at startup), the startup dues,
/// and the published auth view cached for snapshots.
#[derive(Debug, Clone)]
pub struct LoginState {
    /// The TV device-flow login attempt in progress, if any.
    pub flow: LoginFlow,
    /// Epoch source for login attempts: bumped per start/cancel so a
    /// superseded attempt's completions are ignored.
    pub epoch: Generation,
    /// The current TV access token. `None` until enrollment, startup
    /// validation, or a refresh mints one.
    pub access: Option<String>,
    /// The stored TV refresh token. Seeded with `access` at startup so
    /// no reactor path re-reads the file to refresh.
    pub refresh: Option<String>,
    /// A TV refresh/validation exchange is in flight.
    pub refreshing: bool,
    /// A stored TV credential is owed its startup validation; the loop
    /// spawns it on its first pass (spawning in `App::new` would panic
    /// outside a runtime, and tests construct `App` directly).
    pub refresh_due: bool,
    /// The stored account has no resolvable avatar picture yet; the loop
    /// resolves one on its first pass, like the startup validation.
    pub avatar_due: bool,
    /// The login state as published, cached for snapshots.
    pub view: AuthView,
    /// Scopes Twitch granted the current token, recorded at validation
    /// (runtime-only, never persisted): the chat send gate reads
    /// `chat:edit` here, so a pre-`chat:edit` token is told apart from a
    /// live one.
    pub scopes: Vec<String>,
}

/// A finished enrollment: the credential pair plus the resolved account
/// (avatar included when the cache accepted one).
pub struct Enrollment {
    pub(crate) access: String,
    pub(crate) refresh: String,
    pub(crate) account: Account,
    pub(crate) scopes: Vec<String>,
}

/// Exchanges an approved device code's grant for the account: validate
/// the access token, then best-effort resolve the avatar through the
/// existing GQL user fetch and avatar cache. Any failure before the
/// account resolves fails the enrollment — the device code is spent
/// either way, so signing in half-way helps nobody.
/// Best-effort: resolves the account's profile picture through the GQL
/// user fetch and caches it. Leaves `avatar` untouched on any failure.
async fn resolve_account_avatar(client: &crate::http::Client, account: &mut Account) {
    if let Ok(fetched) = gql::fetch_channels(
        client,
        Some(crate::constants::DEFAULT_CLIENT_ID),
        &[account.user_id],
    )
    .await
        && let Some(user) = fetched
            .users
            .into_iter()
            .find(|user| user.id == account.user_id)
        && !user.profile_image_url.is_empty()
    {
        account.avatar = crate::avatar::ensure(client, &user.profile_image_url).await;
    }
}

async fn enroll(
    client: &crate::http::Client,
    grant: auth::TokenGrant,
) -> Result<Enrollment, String> {
    let validated = auth::validate(client, &grant.access_token).await?;
    let mut account = validated.account;
    resolve_account_avatar(client, &mut account).await;
    let refresh = grant
        .refresh_token
        .ok_or_else(|| "token response has no refresh token".to_owned())?;
    Ok(Enrollment {
        access: grant.access_token,
        refresh,
        account,
        scopes: validated.scopes,
    })
}

impl App {
    /// Publishes the current auth view (phase synced from the flow) and
    /// caches it for snapshots. Callers set `auth.account` /
    /// `auth.login_again` at the transition before calling.
    pub(crate) fn publish_auth(&mut self) {
        self.login_state.view.phase = self.login_state.flow.phase();
        self.login_state.view.chat_edit = self.chat_can_send();
        self.bus
            .publish(Update::Auth(self.login_state.view.clone()));
    }

    /// Starts a device-flow login. A no-op while one is already running.
    pub(crate) fn start_login(&mut self) {
        if self.login_state.flow.epoch().is_some() {
            return;
        }
        let epoch = self.login_state.epoch.bump();
        self.login_state.flow = LoginFlow::Requesting { epoch };
        self.login_state.view.login_again = false;
        self.publish_auth();
        let client = Rc::clone(&self.client);
        let device_id = self.ensure_device_id();
        self.spawn_job(async move {
            let result = auth::request_device_code(
                &client,
                crate::constants::TV_CLIENT_ID,
                device_id,
                crate::constants::TV_SCOPES,
            )
            .await;
            JobDone::LoginDeviceFinished(epoch, result)
        });
    }

    /// Abandons a login in progress. Bumping the epoch is the cancel:
    /// the poll timer, the poll itself and every completion keyed to
    /// the old epoch become no-ops. Stored credentials are untouched.
    pub(crate) fn cancel_login(&mut self) {
        self.login_state.epoch.bump();
        self.login_state.flow = LoginFlow::Idle;
        self.publish_auth();
    }

    /// Signs out: cancels any enrollment, drops the runtime credential
    /// and the cached account, clears both stored credentials, and
    /// drops the Hermes socket so the server-side authenticated
    /// session ends with it (the reconnect that follows is public-only
    /// until the next login).
    pub(crate) async fn logout(&mut self) {
        self.login_state.epoch.bump();
        self.login_state.flow = LoginFlow::Idle;
        self.login_state.access = None;
        self.login_state.refresh = None;
        self.registry.set_playback_auth(None);
        self.login_state.refreshing = false;
        self.login_state.view.login_again = false;
        self.login_state.view.account = None;
        self.login_state.scopes.clear();
        self.config.account = None;
        self.chat_on_logout().await;
        self.drop_oauth_subs();
        if let Err(error) = auth::clear_async().await {
            tracing::error!(target: "auth", "could not clear stored credentials: {error}");
        }
        self.publish_auth();
        self.publish_config();
        self.queue_save();
        self.bus.log(LogLevel::Info, "auth", "signed out");
        if self.hermes_state.socket.open().is_some() {
            self.on_disconnect("logout").await;
        }
    }

    /// The device code arrived (or the request failed): arm the poll
    /// loop or fail the attempt.
    pub(crate) fn on_login_device_finished(
        &mut self,
        epoch: Generation,
        result: Result<auth::DeviceCodeGrant, String>,
    ) {
        if !matches!(&self.login_state.flow, LoginFlow::Requesting { epoch: live } if *live == epoch)
        {
            return;
        }
        match result {
            Ok(grant) => {
                let expires_at_ms = crate::time::now_ms().saturating_add(
                    grant
                        .expires_in
                        .checked_mul(1000)
                        .and_then(|ms| i64::try_from(ms).ok())
                        .unwrap_or(i64::MAX),
                );
                let interval = grant.interval.max(1);
                self.login_state.flow = LoginFlow::Polling {
                    epoch,
                    device_code: grant.device_code,
                    user_code: grant.user_code,
                    verification_uri: grant.verification_uri,
                    expires_at_ms,
                    interval,
                };
                self.publish_auth();
                self.schedule_login_poll(epoch, interval);
            }
            Err(error) => self.fail_login(format!("could not start login: {error}")),
        }
    }

    /// One poll timer woke: if the attempt is still live and unexpired,
    /// poll the token endpoint once.
    pub(crate) fn on_login_poll_due(&mut self, epoch: Generation) {
        let LoginFlow::Polling {
            device_code,
            expires_at_ms,
            ..
        } = &self.login_state.flow
        else {
            return;
        };
        if self.login_state.flow.epoch() != Some(epoch) {
            return;
        }
        if crate::time::now_ms() > *expires_at_ms {
            self.fail_login("login code expired; start again".to_owned());
            return;
        }
        let device_code = device_code.clone();
        let client = Rc::clone(&self.client);
        let device_id = self.ensure_device_id();
        self.spawn_job(async move {
            let result = auth::poll_device_token(
                &client,
                crate::constants::TV_CLIENT_ID,
                device_id,
                &device_code,
            )
            .await;
            JobDone::LoginPollFinished(epoch, result)
        });
    }

    /// One poll answered: pending keeps the loop turning, slow-down
    /// widens it, success moves to the exchange, anything else ends it.
    pub(crate) fn on_login_poll_finished(
        &mut self,
        epoch: Generation,
        result: Result<auth::TokenGrant, auth::LoginPollError>,
    ) {
        let interval = match &self.login_state.flow {
            LoginFlow::Polling {
                epoch: live,
                interval,
                ..
            } if *live == epoch => *interval,
            _ => return,
        };
        match result {
            Ok(grant) => {
                self.login_state.flow = LoginFlow::Authorizing { epoch };
                self.publish_auth();
                let client = Rc::clone(&self.client);
                self.spawn_job(async move {
                    let result = enroll(&client, grant).await;
                    JobDone::LoginExchangeFinished(epoch, result)
                });
            }
            Err(auth::LoginPollError::Pending) => {
                self.schedule_login_poll(epoch, interval);
            }
            Err(auth::LoginPollError::SlowDown) => {
                let widened = interval.saturating_add(5);
                if let LoginFlow::Polling { interval: slot, .. } = &mut self.login_state.flow {
                    *slot = widened;
                }
                self.schedule_login_poll(epoch, widened);
            }
            Err(auth::LoginPollError::Denied) => {
                self.fail_login("login was declined".to_owned());
            }
            Err(auth::LoginPollError::Expired) => {
                self.fail_login("login code expired; start again".to_owned());
            }
            Err(auth::LoginPollError::Other(error)) => {
                // A transport failure ends nothing: the code is still
                // alive until its deadline, and the due handler is what
                // enforces that. Keep polling on the normal interval.
                tracing::info!(target: "auth", "login poll failed, retrying: {error}");
                self.schedule_login_poll(epoch, interval);
            }
        }
    }

    /// The exchange landed: store the refresh token, adopt the account,
    /// and authenticate the live Hermes socket with the new credential.
    pub(crate) async fn on_login_exchange_finished(
        &mut self,
        epoch: Generation,
        result: Result<Enrollment, String>,
    ) {
        if !matches!(&self.login_state.flow, LoginFlow::Authorizing { epoch: live } if *live == epoch)
        {
            return;
        }
        match result {
            Ok(enrollment) => {
                if let Err(error) =
                    auth::save_tv_async(&enrollment.access, &enrollment.refresh).await
                {
                    self.fail_login(format!("could not store the login credential: {error}"));
                    return;
                }
                self.login_state.access = Some(enrollment.access.clone());
                self.login_state.refresh = Some(enrollment.refresh);
                self.login_state.scopes = enrollment.scopes;
                self.registry.set_playback_auth(Some(enrollment.access));
                let login = enrollment.account.login.clone();
                self.config.account = Some(enrollment.account.clone());
                self.login_state.view.account = Some(enrollment.account);
                self.login_state.view.login_again = false;
                self.login_state.flow = LoginFlow::Idle;
                self.publish_auth();
                self.publish_config();
                self.queue_save();
                self.bus
                    .log(LogLevel::Info, "auth", format!("signed in as {login}"));
                self.chat_on_login().await;
                self.ensure_oauth_subs();
                self.send_authenticate().await;
            }
            Err(error) => self.fail_login(format!("login failed: {error}")),
        }
    }

    /// Accounts stored before enrollment resolved a picture (or whose
    /// enrollment-time fetch failed) have no avatar id for the UI to ask
    /// for, and accounts whose cached picture file has gone have an id
    /// the UI can only fail on: resolve (or re-resolve) one in the
    /// background, once at startup. `resolve_account_avatar` re-downloads
    /// when the marker's picture is missing, landing on the same
    /// content id.
    pub(crate) fn request_account_avatar_backfill(&self) {
        let Some(account) = &self.config.account else {
            return;
        };
        if account
            .avatar
            .as_ref()
            .is_some_and(|id| crate::avatar::cached(*id))
        {
            return;
        }
        let user_id = account.user_id;
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let mut probe = Account {
                login: String::new(),
                user_id,
                avatar: None,
            };
            resolve_account_avatar(&client, &mut probe).await;
            JobDone::AccountAvatarResolved(user_id, probe.avatar)
        });
    }

    /// The backfill landed: adopt the picture id on both cached accounts
    /// and publish, so a connected UI fetches it through the usual avatar
    /// path instead of showing the initial.
    pub(crate) fn on_account_avatar_resolved(&mut self, user_id: u64, avatar: Option<u128>) {
        if self
            .config
            .account
            .as_ref()
            .is_none_or(|account| account.user_id != user_id)
        {
            return;
        }
        let Some(avatar) = avatar else {
            // Still no picture: drop a stored id whose file is gone so
            // the account stops advertising a picture that cannot be
            // served. The next startup retries the resolution.
            let stale = self.config.account.as_ref().is_some_and(|account| {
                account
                    .avatar
                    .as_ref()
                    .is_some_and(|id| !crate::avatar::cached(*id))
            });
            if stale {
                if let Some(account) = self.config.account.as_mut() {
                    account.avatar = None;
                }
                self.login_state.view.account = self.config.account.clone();
                self.publish_auth();
                self.publish_config();
                self.queue_save();
            }
            return;
        };
        if let Some(account) = self.config.account.as_mut() {
            account.avatar = Some(avatar);
        }
        if self
            .login_state
            .view
            .account
            .as_ref()
            .is_some_and(|account| account.user_id == user_id)
        {
            if let Some(account) = self.login_state.view.account.as_mut() {
                account.avatar = Some(avatar);
            }
        } else {
            self.login_state.view.account = self.config.account.clone();
        }
        self.publish_auth();
        self.publish_config();
        self.queue_save();
    }

    /// Startup credential: validate and reuse the stored access token.
    /// These tokens are long-lived and this client cannot be refreshed
    /// without its client secret (see the module doc), so the refresh
    /// grant is the fallback for a definitively rejected access token,
    /// not the normal path. Installs from before access tokens were
    /// stored have only a refresh token and go straight there.
    pub(crate) fn request_startup_tv_token(&mut self) {
        if self.login_state.refreshing {
            return;
        }
        if let Some(access) = self.login_state.access.clone() {
            self.login_state.refreshing = true;
            let client = Rc::clone(&self.client);
            self.spawn_job(async move {
                let result = auth::validate(&client, &access).await;
                JobDone::TvAccessValidated(access, result)
            });
        } else {
            self.request_tv_refresh();
        }
    }

    /// The startup validation landed. Success adopts the token (and the
    /// identity validate reports, merging any cached avatar) exactly as
    /// an enrollment would. A 401 means the stored access token is dead:
    /// try the refresh grant when one is stored, else sign out and clear.
    /// Any other failure (transport, 5xx) keeps the stored credentials —
    /// the next relaunch retries from the same place.
    pub(crate) async fn on_tv_access_validated(
        &mut self,
        access: String,
        result: Result<auth::Validation, String>,
    ) {
        self.login_state.refreshing = false;
        match result {
            Ok(validated) => {
                self.login_state.scopes = validated.scopes;
                let mut account = validated.account;
                if self
                    .config
                    .account
                    .as_ref()
                    .is_some_and(|cached| cached.user_id == account.user_id)
                {
                    account.avatar = self
                        .config
                        .account
                        .as_ref()
                        .and_then(|cached| cached.avatar);
                }
                let changed = self.config.account.as_ref() != Some(&account);
                self.config.account = Some(account.clone());
                self.login_state.access = Some(access.clone());
                self.registry.set_playback_auth(Some(access));
                self.login_state.view.login_again = false;
                self.login_state.view.account = Some(account);
                self.publish_auth();
                if changed {
                    self.publish_config();
                    self.queue_save();
                }
                self.chat_on_login().await;
                self.ensure_oauth_subs();
                self.send_authenticate().await;
                self.request_account_avatar_backfill();
            }
            Err(error) => {
                if error.contains("401") {
                    if self.login_state.refresh.is_some() {
                        self.request_tv_refresh();
                    } else {
                        self.mark_login_again("the stored TV access token was rejected", true)
                            .await;
                    }
                } else {
                    tracing::warn!(
                        target: "auth",
                        "stored TV access token could not be validated ({error}); \
                         keeping the stored credentials for the next relaunch"
                    );
                }
            }
        }
    }

    /// Whether a token-endpoint failure definitively kills the stored
    /// credential (Twitch saying the refresh token itself is invalid),
    /// as opposed to a client-configuration answer like `missing client
    /// secret` or a transport failure, after which the stored login may
    /// still be usable by a fixed client or on a healthier network.
    fn definitive_tv_rejection(error: &str) -> bool {
        error.to_ascii_lowercase().contains("invalid")
    }

    /// Refreshes the TV access token from the stored refresh token.
    /// Deduped: concurrent callers (startup, auth rejection mid-flight)
    /// share the one exchange in flight.
    pub(crate) fn request_tv_refresh(&mut self) {
        if self.login_state.refreshing {
            return;
        }
        let Some(refresh) = self.login_state.refresh.clone() else {
            return;
        };
        self.login_state.refreshing = true;
        let client = Rc::clone(&self.client);
        let device_id = self.ensure_device_id();
        self.spawn_job(async move {
            let result = auth::refresh_tv_token(
                &client,
                crate::constants::TV_CLIENT_ID,
                device_id,
                &refresh,
            )
            .await;
            JobDone::TvRefreshed(result)
        });
    }

    /// The refresh exchange landed. Success rotates the stored token
    /// when Twitch issued a new one and re-authenticates Hermes;
    /// failure is the one-way transition into "log in again".
    pub(crate) async fn on_tv_refreshed(&mut self, result: Result<auth::TokenGrant, String>) {
        self.login_state.refreshing = false;
        match result {
            Ok(grant) => {
                // Persist the minted pair either way: the access token is
                // what startup reuses, and a rotated refresh replaces the
                // stored one when Twitch issues it.
                let stored = match &grant.refresh_token {
                    Some(rotated) => auth::save_tv_async(&grant.access_token, rotated).await,
                    None => auth::save_tv_access_async(&grant.access_token).await,
                };
                if let Err(error) = stored {
                    tracing::error!(
                        target: "auth",
                        "could not store the refreshed TV token: {error}"
                    );
                }
                if let Some(rotated) = &grant.refresh_token {
                    self.login_state.refresh = Some(rotated.clone());
                }
                if let Some(scopes) = grant.scopes {
                    self.login_state.scopes = scopes;
                }
                self.login_state.access = Some(grant.access_token.clone());
                self.registry.set_playback_auth(Some(grant.access_token));
                self.login_state.view.login_again = false;
                self.login_state
                    .view
                    .account
                    .clone_from(&self.config.account);
                self.publish_auth();
                // The rotated token is the one chat's `PASS` must carry.
                self.chat_on_login().await;
                self.ensure_oauth_subs();
                self.send_authenticate().await;
            }
            Err(error) => {
                let dead = Self::definitive_tv_rejection(&error);
                self.mark_login_again(&error, dead).await;
            }
        }
    }

    /// The stored credential stopped working: signed out until the user
    /// logs in again, with exactly one notice per transition. The stored
    /// TV tokens are cleared only when Twitch definitively rejected them
    /// (`clear_tokens`): a client-configuration or transport failure must
    /// not destroy a login the next relaunch (or a fixed build) could
    /// still reuse — relaunching used to clear the token and then ask
    /// for a fresh login forever. The notice goes to both the tracing
    /// file and the UI log bus: living only in the bus made this failure
    /// invisible in `daemon.log`, where it was debugged from.
    pub(crate) async fn mark_login_again(&mut self, reason: &str, clear_tokens: bool) {
        self.login_state.access = None;
        self.registry.set_playback_auth(None);
        if self.login_state.view.login_again {
            return;
        }
        self.login_state.view.login_again = true;
        self.login_state.view.account = None;
        self.login_state.scopes.clear();
        self.chat_on_logout().await;
        self.drop_oauth_subs();
        if clear_tokens {
            self.login_state.refresh = None;
        }
        if clear_tokens && let Err(error) = auth::clear_tv_async().await {
            tracing::error!(target: "auth", "could not clear the dead TV token: {error}");
        }
        self.publish_auth();
        let message = format!("TV login no longer works ({reason}); log in again");
        tracing::error!(target: "auth", "{message}");
        self.bus.log(LogLevel::Error, "auth", message);
        if self.hermes_state.socket.open().is_some() {
            self.on_disconnect("tv-revoked").await;
        }
    }

    /// Sends the Hermes `authenticate` frame for the current TV access
    /// token, when a socket is welcomed and a token is held. The server
    /// answers `authenticateResponse`; a resumed session is already
    /// authenticated server-side, so callers gate on a fresh session.
    pub(crate) async fn send_authenticate(&mut self) {
        let Some(token) = self.login_state.access.clone() else {
            return;
        };
        if !self.hermes_state.socket.welcomed() {
            return;
        }
        let message = json!({
            "id": self.rng.nano_id(),
            "type": "authenticate",
            "authenticate": { "token": token },
            "timestamp": now_iso(),
        });
        self.send_message(&message).await;
    }

    fn schedule_login_poll(&self, epoch: Generation, interval_secs: u64) {
        self.spawn_job(async move {
            compio::time::sleep(Duration::from_secs(interval_secs)).await;
            JobDone::LoginPollDue(epoch)
        });
    }

    fn fail_login(&mut self, message: String) {
        self.bus.log(LogLevel::Error, "auth", message.clone());
        self.login_state.flow = LoginFlow::Failed(message);
        self.publish_auth();
    }
}
