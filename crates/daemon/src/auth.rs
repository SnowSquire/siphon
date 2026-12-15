//! The Twitch tokens on disk: `auth.json` in the state directory. One file
//! holds both credentials the daemon can hold:
//!
//! - `token`: the Twitch website's session bearer, sent as `OAuth <token>`.
//!   Long-lived, no refresh path. Used for Hermes `authenticate`, streak
//!   reads, telemetry and playback-token requests.
//! - `tvRefresh`: the TV device-flow refresh token, added in schema v2 for
//!   the claim mutations the web client now gates behind an integrity token
//!   (`notes/points-and-drops.md`). Absent in every v1 file.
//! - `tvAccess`: the TV device-flow access token itself, stored because
//!   this client cannot be refreshed without its client secret (the token
//!   endpoint answers `missing client secret` to the refresh grant, while
//!   the device-code exchange needs none) and these access tokens are
//!   long-lived (`expires_in` 0 at validate). Startup validates and reuses
//!   it; the refresh grant is only attempted when it is definitively dead.
//!
//! The login and user id that go with the web token are cached in
//! `config.json` (`account`) because they are not secret and a few queries
//! need the id.
//!
//! On Windows each value is wrapped with DPAPI individually (under the one
//! file-wide `protection` flag), so a copy of the file taken to another
//! machine is inert, and one unreadable blob degrades only its own
//! credential to "absent". The v1 to v2 migration is additive: v1 files
//! parse as v2 with `tvRefresh` absent, and the next save of either
//! credential rewrites the file at v2.

use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::config::APP_ID;

/// The file under the state directory.
pub const FILE: &str = "auth.json";

/// Current on-disk schema. v1 held only `token`; v2 adds `tvRefresh`.
/// The migration is additive (the new field defaults absent on read), so a
/// v1 file loads as v2 and is rewritten at v2 on the next save.
const VERSION: u64 = 2;

/// How the credentials are wrapped in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Protection {
    /// Base64 of a `CryptProtectData` blob.
    Dpapi,
    /// The value itself, in a file the platform keeps at 0600.
    None,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    version: u64,
    protection: Protection,
    /// The web session token. Empty in a TV-only file this build wrote.
    token: String,
    /// The TV device-flow refresh token (v2). Wrapped independently of
    /// `token` under the same file-wide `protection`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tv_refresh: Option<String>,
    /// The TV device-flow access token. Wrapped like `tv_refresh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tv_access: Option<String>,
}

/// Where the token lives: per-machine state, never a roaming config directory.
#[must_use]
pub fn path() -> PathBuf {
    siphon_shared::riffle::state_dir(APP_ID).join(FILE)
}

/// Reads both credentials, each `None` when there is no usable one.
///
/// Missing, unreadable, unparseable, or newer than this build are the same
/// answer for both: ask for new credentials. A blob DPAPI refuses loses
/// only its own credential. The daemon still starts and serves everything
/// that does not need Twitch.
fn load_both() -> (Option<String>, Option<String>, Option<String>) {
    let path = path();
    let stored: Stored = match siphon_shared::store::read(&path) {
        Ok(Some(stored)) => stored,
        Ok(None) => return (None, None, None),
        Err(error) => {
            tracing::info!(target: "auth", "no token: {error}");
            return (None, None, None);
        }
    };
    unseal(stored)
}

/// The reactor's `load_both`: the file read goes through compio; the
/// DPAPI unseal itself is a synchronous Win32 call with no async form,
/// but it is microseconds on a few hundred bytes.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn load_both_async() -> (Option<String>, Option<String>, Option<String>) {
    let path = path();
    let stored: Stored = match siphon_shared::store::read_async(&path).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return (None, None, None),
        Err(error) => {
            tracing::info!(target: "auth", "no token: {error}");
            return (None, None, None);
        }
    };
    unseal(stored)
}

fn unseal(stored: Stored) -> (Option<String>, Option<String>, Option<String>) {
    if stored.version > VERSION {
        tracing::info!(target: "auth", "ignoring token file version {}", stored.version);
        return (None, None, None);
    }
    let protection = stored.protection;
    let tv_refresh = stored
        .tv_refresh
        .and_then(|value| unwrap(protection, value));
    let tv_access = stored.tv_access.and_then(|value| unwrap(protection, value));
    (unwrap(protection, stored.token), tv_refresh, tv_access)
}

fn unwrap(protection: Protection, value: String) -> Option<String> {
    let token = match protection {
        Protection::None => value,
        Protection::Dpapi => decode(&value)
            .and_then(|blob| unprotect(&blob))
            .and_then(|bytes| String::from_utf8(bytes).map_err(|_| StoreError::Undecodable))
            .inspect_err(|error| {
                tracing::info!(target: "auth", "a stored credential cannot be read: {error}");
            })
            .ok()?,
    };
    (!token.trim().is_empty()).then_some(token)
}

/// Reads the web session token, or `None` when there is no usable one.
#[must_use]
pub fn load() -> Option<String> {
    load_both().0
}

/// Both TV credentials in one read (access first): the startup seed
/// reads the file once and the app owns the pair from there.
#[must_use]
pub fn load_tv() -> (Option<String>, Option<String>) {
    let (_, refresh, access) = load_both();
    (access, refresh)
}

/// Writes both credentials, wrapping each with DPAPI where that exists.
/// An empty web token stores an empty field (a TV-only file); an absent
/// TV refresh stays absent.
///
/// A failure is returned so the caller can say so; a daemon that cannot write
/// a credential still runs with the one it was given.
fn stored(web: &str, tv_refresh: Option<&str>, tv_access: Option<&str>) -> Stored {
    // Sealing is DPAPI — a synchronous Win32 call with no async form.
    // It runs inline wherever this is called; on a few hundred bytes it
    // is far below a frame's budget, unlike the file IO around it.
    let seal = |value: &str| match protect(value.as_bytes()) {
        Ok(blob) => (Protection::Dpapi, encode(&blob)),
        Err(error) => {
            tracing::info!(target: "auth", "storing a credential unwrapped: {error}");
            (Protection::None, value.to_owned())
        }
    };
    let (protection, token) = seal(web);
    Stored {
        version: VERSION,
        protection,
        token,
        tv_refresh: tv_refresh.map(|value| seal(value).1),
        tv_access: tv_access.map(|value| seal(value).1),
    }
}

fn write(web: &str, tv_refresh: Option<&str>, tv_access: Option<&str>) -> Result<(), StoreError> {
    let stored = stored(web, tv_refresh, tv_access);
    let path = path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(StoreError::Io)?;
    }
    siphon_shared::store::write(&path, &stored)?;
    #[cfg(unix)]
    restrict(&path).map_err(StoreError::Io)?;
    tracing::info!(target: "auth", "stored credentials at {}", path.display());
    Ok(())
}

/// The reactor's persist: sealing inline (see `stored`), the read-modify
/// and the write through compio so the file IO never blocks the loop.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
async fn write_stored_async(stored: &Stored) -> Result<(), StoreError> {
    let path = path();
    siphon_shared::store::write_async(&path, stored).await?;
    #[cfg(unix)]
    restrict(&path).map_err(StoreError::Io)?;
    tracing::info!(target: "auth", "stored credentials at {}", path.display());
    Ok(())
}

/// Writes the web session token, preserving any stored TV credentials.
pub fn save(token: &str) -> Result<(), StoreError> {
    let (_, tv_refresh, tv_access) = load_both();
    write(token, tv_refresh.as_deref(), tv_access.as_deref())
}

/// Writes both halves of a TV enrollment at once, preserving the web
/// session token. An empty refresh token stores no refresh credential.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
pub async fn save_tv_async(access: &str, refresh: &str) -> Result<(), StoreError> {
    let (web, _, _) = load_both_async().await;
    let tv_refresh = (!refresh.trim().is_empty()).then_some(refresh);
    let tv_access = (!access.trim().is_empty()).then_some(access);
    let stored = stored(web.as_deref().unwrap_or(""), tv_refresh, tv_access);
    write_stored_async(&stored).await
}

/// Writes the TV access token, preserving the refresh token.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
pub async fn save_tv_access_async(access: &str) -> Result<(), StoreError> {
    let (web, tv_refresh, _) = load_both_async().await;
    let tv_access = (!access.trim().is_empty()).then_some(access);
    let stored = stored(
        web.as_deref().unwrap_or(""),
        tv_refresh.as_deref(),
        tv_access,
    );
    write_stored_async(&stored).await
}

/// Clears both TV credentials, preserving the web session token. Only for
/// a credential Twitch itself definitively rejected — clearing on a
/// transient or client-configuration failure would destroy a login a
/// relaunch could still have reused.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
pub async fn clear_tv_async() -> Result<(), StoreError> {
    let (web, _, _) = load_both_async().await;
    let stored = stored(web.as_deref().unwrap_or(""), None, None);
    write_stored_async(&stored).await
}

/// The token an ad-hoc run (`play`, `record`) should use: the flag wins and is
/// written to the store, so a later daemon start does not need it; otherwise
/// the file is the source.
///
/// Only those two subcommands have the flag. `daemon` never takes a token on
/// the command line — a startup entry would carry it — so it calls [`load`].
/// An unreadable or missing file is `None`, not an error: the daemon serves
/// everything that does not need Twitch, and the UI says the token is absent.
#[must_use]
pub fn resolve(flag: Option<String>) -> Option<String> {
    let Some(token) = flag else {
        return load();
    };
    let token = token.trim().to_owned();
    if token.is_empty() {
        return load();
    }
    if let Err(error) = save(&token) {
        tracing::info!(target: "auth", "could not persist the token: {error}");
    }
    Some(token)
}

/// What `/oauth2/validate` answered: who the token belongs to, and the
/// scopes Twitch actually granted it (an older enrollment predates
/// `chat:edit`, and only this answer says so).
pub struct Validation {
    pub account: siphon_shared::riffle::Account,
    pub scopes: Vec<String>,
}

/// Asks Twitch who the token belongs to, for the `account` cache in the config.
///
/// `GET /oauth2/validate` with `Authorization: OAuth <token>`; it answers with
/// the login and the user id. Failure is not fatal: the id is a convenience,
/// and the token itself is untouched.
pub async fn validate(client: &crate::http::Client, token: &str) -> Result<Validation, String> {
    use sonic_rs::JsonContainerTrait as _;
    use sonic_rs::JsonValueTrait as _;

    const MAX_BODY: usize = 8 * 1024;
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    let authorization = format!("OAuth {token}");
    let mut response = crate::http::timeout(
        TIMEOUT,
        client.get_with(
            crate::constants::public_endpoint(),
            &[("Authorization", authorization.as_str())],
        ),
    )
    .await
    .map_err(|_| "validate timed out".to_owned())?
    .map_err(|error| error.to_string())?;
    if !response.status.is_success() {
        return Err(format!("validate returned {}", response.status));
    }
    let body = crate::http::timeout(TIMEOUT, response.body.read_to_end(MAX_BODY))
        .await
        .map_err(|_| "validate body timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    let value: sonic_rs::Value = sonic_rs::from_slice(&body).map_err(|error| error.to_string())?;
    let login = value["login"]
        .as_str()
        .ok_or("validate has no login")?
        .to_owned();
    let user_id = value["user_id"]
        .as_u64()
        .or_else(|| value["user_id"].as_str().and_then(|text| text.parse().ok()))
        .ok_or("validate has no user id")?;
    let scopes = value["scopes"].as_array().map_or_else(Vec::new, |list| {
        list.iter()
            .filter_map(|scope| scope.as_str().map(str::to_owned))
            .collect()
    });
    Ok(Validation {
        account: siphon_shared::riffle::Account {
            login,
            user_id,
            avatar: None,
        },
        scopes,
    })
}

/// Clears both stored credentials: logout, or a TV refresh token Twitch
/// has rejected for good. The file stays, holding two empty values.
#[allow(clippy::future_not_send, reason = "compio tasks are !Send by design")]
pub async fn clear_async() -> Result<(), StoreError> {
    let stored = stored("", None, None);
    write_stored_async(&stored).await
}

/// What the device endpoint answered: the code to poll with and the code
/// to show the user.
#[derive(Debug, Clone)]
pub struct DeviceCodeGrant {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// One token endpoint answer: the access token, its rotated refresh
/// token when Twitch issued a new one, and the validity window.
#[derive(Debug, Clone)]
pub struct TokenGrant {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Seconds until the access token expires (0 when Twitch says so —
    /// TV tokens report `expires_in: 0` at validate; refresh is driven
    /// by rejection, not this clock, until points scheduling reads it).
    #[allow(dead_code)]
    pub expires_in: u64,
    /// Scopes the grant carries when the endpoint lists them (`scope` as a
    /// space-delimited string or array). `None` when absent: callers keep
    /// the scopes they already recorded.
    pub scopes: Option<Vec<String>>,
}

/// Why a device-code poll did not produce a token yet. `Pending` and
/// `SlowDown` are the normal loop; the rest end the attempt.
#[derive(Debug, Clone)]
pub enum LoginPollError {
    Pending,
    SlowDown,
    Denied,
    Expired,
    Other(String),
}

const TOKEN_BODY_MAX: usize = 8 * 1024;
const TOKEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The browser user agent the known-working device-flow clients send:
/// the token endpoint classifies a poll by its session headers, and this
/// is the shape the miners use (probed live 2026-12-14).
const DEVICE_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/108.0.0.0 Safari/537.36";

/// One form POST to an OAuth endpoint, answered as `(status, json)`.
/// The body may carry secrets (refresh tokens): errors describe the
/// failure without ever echoing it. `device_id` rides along as the
/// `X-Device-Id` session header the working clients send.
async fn post_form(
    client: &crate::http::Client,
    url: &str,
    fields: &[(&str, &str)],
    device_id: u128,
) -> Result<(u16, sonic_rs::Value), String> {
    let mut body = String::new();
    for (index, (key, value)) in fields.iter().enumerate() {
        if index > 0 {
            body.push('&');
        }
        body.push_str(&crate::hermes::percent_encode(key));
        body.push('=');
        body.push_str(&crate::hermes::percent_encode(value));
    }
    let device_header = format!("{device_id:032x}");
    let headers: [(&str, &str); 3] = [
        ("Client-ID", crate::constants::TV_CLIENT_ID),
        ("X-Device-Id", &device_header),
        ("User-Agent", DEVICE_USER_AGENT),
    ];
    let mut response = crate::http::timeout(
        TOKEN_TIMEOUT,
        client.post(
            url,
            "application/x-www-form-urlencoded",
            body.as_bytes(),
            &headers,
        ),
    )
    .await
    .map_err(|_| "oauth request timed out".to_owned())?
    .map_err(|error| error.to_string())?;
    let status = response.status.as_u16();
    let bytes = crate::http::timeout(TOKEN_TIMEOUT, response.body.read_to_end(TOKEN_BODY_MAX))
        .await
        .map_err(|_| "oauth response timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    let value = sonic_rs::from_slice::<sonic_rs::Value>(&bytes).unwrap_or_default();
    Ok((status, value))
}

fn token_grant(value: &sonic_rs::Value) -> Result<TokenGrant, String> {
    use sonic_rs::JsonContainerTrait as _;
    use sonic_rs::JsonValueTrait as _;

    let access_token = value["access_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or("token response has no access token")?
        .to_owned();
    let scopes = ["scope", "scopes"].into_iter().find_map(|key| {
        let field = &value[key];
        field
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|scope| scope.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .or_else(|| {
                field.as_str().map(|text| {
                    text.split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
            })
    });
    Ok(TokenGrant {
        access_token,
        refresh_token: value["refresh_token"].as_str().map(str::to_owned),
        expires_in: value["expires_in"].as_u64().unwrap_or(0),
        scopes,
    })
}

fn poll_error(status: u16, value: &sonic_rs::Value) -> LoginPollError {
    use sonic_rs::JsonValueTrait as _;

    let detail = [value["error"].as_str(), value["message"].as_str()]
        .into_iter()
        .flatten()
        .next()
        .unwrap_or_default();
    let lowered = detail.to_ascii_lowercase();
    if lowered.contains("authorization_pending") || lowered.contains("not yet authorized") {
        LoginPollError::Pending
    } else if lowered.contains("slow_down") {
        LoginPollError::SlowDown
    } else if lowered.contains("access_denied") || lowered.contains("denied") {
        LoginPollError::Denied
    } else if lowered.contains("expired") {
        LoginPollError::Expired
    } else if detail.is_empty() {
        LoginPollError::Other(format!("token endpoint returned {status}"))
    } else {
        LoginPollError::Other(detail.to_owned())
    }
}

/// Starts a device-flow login: asks the device endpoint for a code pair.
/// No client secret: this is a public-client flow, like the miners'.
pub async fn request_device_code(
    client: &crate::http::Client,
    client_id: &str,
    device_id: u128,
    scopes: &str,
) -> Result<DeviceCodeGrant, String> {
    use sonic_rs::JsonValueTrait as _;

    let mut fields: Vec<(&str, &str)> = vec![("client_id", client_id)];
    if !scopes.is_empty() {
        fields.push(("scopes", scopes));
    }
    let (status, value) = post_form(
        client,
        crate::constants::device_endpoint(),
        &fields,
        device_id,
    )
    .await?;
    if status != 200 {
        let detail = value["message"]
            .as_str()
            .or_else(|| value["error"].as_str())
            .unwrap_or("device request rejected");
        return Err(detail.to_owned());
    }
    let text = |key: &str| {
        value[key]
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("device response has no {key}"))
            .map(str::to_owned)
    };
    Ok(DeviceCodeGrant {
        device_code: text("device_code")?,
        user_code: text("user_code")?,
        verification_uri: text("verification_uri").or_else(|_| text("verification_url"))?,
        expires_in: value["expires_in"].as_u64().unwrap_or(1800),
        interval: value["interval"].as_u64().filter(|n| *n > 0).unwrap_or(5),
    })
}

/// Polls the token endpoint once for a device code. `Pending`/`SlowDown`
/// are the loop's normal answers; anything else ends the attempt.
pub async fn poll_device_token(
    client: &crate::http::Client,
    client_id: &str,
    device_id: u128,
    device_code: &str,
) -> Result<TokenGrant, LoginPollError> {
    let fields: Vec<(&str, &str)> = vec![
        ("client_id", client_id),
        ("device_code", device_code),
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
    ];
    match post_form(
        client,
        crate::constants::token_endpoint(),
        &fields,
        device_id,
    )
    .await
    {
        Ok((200, value)) => token_grant(&value).map_err(LoginPollError::Other),
        Ok((status, value)) => Err(poll_error(status, &value)),
        Err(error) => Err(LoginPollError::Other(error)),
    }
}

/// Exchanges a stored refresh token for a fresh access token (and the
/// rotated refresh token, when Twitch issues one). The refresh token
/// itself is a secret: it never appears in errors.
pub async fn refresh_tv_token(
    client: &crate::http::Client,
    client_id: &str,
    device_id: u128,
    refresh_token: &str,
) -> Result<TokenGrant, String> {
    let fields: Vec<(&str, &str)> = vec![
        ("client_id", client_id),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ];
    let (status, value) = post_form(
        client,
        crate::constants::token_endpoint(),
        &fields,
        device_id,
    )
    .await?;
    if status != 200 {
        use sonic_rs::JsonValueTrait as _;

        let detail = value["message"]
            .as_str()
            .or_else(|| value["error"].as_str())
            .unwrap_or("refresh rejected");
        return Err(detail.to_owned());
    }
    token_grant(&value)
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Store(#[from] siphon_shared::store::StoreError),
    #[error("the stored token cannot be decoded")]
    Undecodable,
}

/// Owner-only permissions on the platforms that have them.
///
/// Windows has no mode bits to narrow: the token is wrapped with DPAPI there
/// (`protect`) and the profile's ACLs are the outer layer. The function is
/// `cfg(unix)` rather than a no-op `Ok(())` so that callers are not handed a
/// result that cannot fail.
#[cfg(unix)]
fn restrict(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(windows)]
fn protect(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB;
    use windows_sys::Win32::Security::Cryptography::CRYPTPROTECT_UI_FORBIDDEN;
    use windows_sys::Win32::Security::Cryptography::CryptProtectData;

    let mut input = bytes.to_vec();
    let mut blob_in = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input.len()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "token is too long")
        })?,
        pbData: input.as_mut_ptr(),
    };
    let mut blob_out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: both blobs describe live buffers; the call reads the input and
    // returns a freshly allocated output, freed below.
    let ok = unsafe {
        CryptProtectData(
            &raw mut blob_in,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut blob_out,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: DPAPI filled the output with `cbData` readable bytes.
    let out =
        unsafe { std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize).to_vec() };
    // SAFETY: the pointer came from DPAPI's allocator, which uses LocalAlloc.
    unsafe { LocalFree(blob_out.pbData.cast()) };
    Ok(out)
}

#[cfg(not(windows))]
fn protect(_bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no DPAPI on this platform",
    ))
}

#[cfg(windows)]
fn unprotect(blob: &[u8]) -> Result<Vec<u8>, StoreError> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB;
    use windows_sys::Win32::Security::Cryptography::CRYPTPROTECT_UI_FORBIDDEN;
    use windows_sys::Win32::Security::Cryptography::CryptUnprotectData;

    let mut input = blob.to_vec();
    let mut blob_in = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input.len()).map_err(|_| StoreError::Undecodable)?,
        pbData: input.as_mut_ptr(),
    };
    let mut blob_out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: as in `protect`; the description out-parameter is not requested.
    let ok = unsafe {
        CryptUnprotectData(
            &raw mut blob_in,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut blob_out,
        )
    };
    if ok == 0 {
        return Err(StoreError::Io(std::io::Error::last_os_error()));
    }
    // SAFETY: DPAPI filled the output with `cbData` readable bytes.
    let out =
        unsafe { std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize).to_vec() };
    // SAFETY: the pointer came from DPAPI's allocator.
    unsafe { LocalFree(blob_out.pbData.cast()) };
    Ok(out)
}

#[cfg(not(windows))]
const fn unprotect(_blob: &[u8]) -> Result<Vec<u8>, StoreError> {
    Err(StoreError::Undecodable)
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        let packed = (u32::from(chunk[0]) << 16) | (u32::from(second) << 8) | u32::from(third);
        out.push(char::from(ALPHABET[((packed >> 18) & 63) as usize]));
        out.push(char::from(ALPHABET[((packed >> 12) & 63) as usize]));
        out.push(if chunk.len() > 1 {
            char::from(ALPHABET[((packed >> 6) & 63) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(ALPHABET[(packed & 63) as usize])
        } else {
            '='
        });
    }
    out
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "the shift leaves at most seven bits, so the cast is the low byte"
)]
fn decode(text: &str) -> Result<Vec<u8>, StoreError> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut accumulator = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return Err(StoreError::Undecodable),
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips_every_length() {
        for length in 0..=32u8 {
            let bytes: Vec<u8> = (0..length).map(|value| value.wrapping_mul(7)).collect();
            let text = encode(&bytes);
            assert_eq!(decode(&text).expect("decode"), bytes, "length {length}");
        }
    }

    #[test]
    fn base64_rejects_a_foreign_byte() {
        assert!(decode("AAAA*").is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn unwrapped_round_trips_through_the_file_format() {
        let stored = Stored {
            version: VERSION,
            protection: Protection::None,
            token: "abc123".to_owned(),
            tv_refresh: Some("tv456".to_owned()),
            tv_access: Some("tv789".to_owned()),
        };
        let json = siphon_shared::store::to_json(&stored).expect("serialize");
        let read_back: Stored = sonic_rs::from_slice(json.as_bytes()).expect("parse");
        assert_eq!(read_back.token, "abc123");
        assert_eq!(read_back.tv_refresh.as_deref(), Some("tv456"));
        assert_eq!(read_back.tv_access.as_deref(), Some("tv789"));
        assert_eq!(read_back.protection, Protection::None);
        assert_eq!(
            unwrap(read_back.protection, read_back.token),
            Some("abc123".to_owned())
        );
    }

    /// The v1→v2 migration is additive: a v1 file (no `tvRefresh` field)
    /// parses under the v2 shape with the web token intact.
    #[test]
    fn a_v1_file_loads_as_v2_without_a_tv_credential() {
        let v1 = br#"{"version":1,"protection":"none","token":"abc123"}"#;
        let stored: Stored = sonic_rs::from_slice(v1).expect("parse v1");
        assert_eq!(stored.tv_refresh, None);
        assert_eq!(stored.tv_access, None);
        assert_eq!(
            unwrap(stored.protection, stored.token),
            Some("abc123".to_owned())
        );
    }
}
