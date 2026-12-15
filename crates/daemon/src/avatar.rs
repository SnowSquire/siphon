//! Channel avatars, cached once per picture and named by its content.
//!
//! The UI's image element reads a local file, not a URL, and the client may be
//! on another machine, so the picture cannot cross the RPC as a path. The
//! daemon downloads each avatar once into the app's data directory under the
//! hash of its bytes and publishes that id in the row; the client fetches the
//! bytes by id and caches them itself.
//!
//! Content naming is what makes that cheap on both sides: the same picture is
//! one file however many channels show it, and a repaint never depends on which
//! URL the older row came from. A URL marker beside the picture records which
//! id its profile URL produced, so a restart is a couple of metadata checks and
//! no network.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use crate::http::Client;

const AVATAR_DIR: &str = "avatars";

/// Suffix of the file recording which id a profile URL produced.
const URL_MARKER: &str = ".url";

/// Delays before the retry attempts of one avatar whose first download failed.
///
/// A connect can lose a race with a slow DNS answer or a CDN edge — a 5s
/// connect timeout on one attempt reports `http: timed out: io`, and the same
/// URL answers in 40ms a moment later. Without this a channel keeps its initials
/// for the whole session, because the only other attempt is the next Hermes
/// reconnect.
const AVATAR_RETRIES: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// The content id of a picture, from its bytes.
///
/// xxh3-128, the hash the recorder already uses for the same job (noticing that
/// bytes changed). It is an identity within this cache, not a signature:
/// nothing trusts it enough for collision resistance to matter. The id is
/// the `u128` itself everywhere except at the filename boundary, where it
/// is rendered as zero-padded hex.
#[must_use]
pub fn id(bytes: &[u8]) -> u128 {
    xxhash_rust::xxh3::xxh3_128(bytes)
}

/// The directory avatars are cached in.
fn dir() -> Option<PathBuf> {
    Some(
        dirs::data_local_dir()?
            .join(crate::config::APP_ID)
            .join(AVATAR_DIR),
    )
}

/// The file an avatar id is cached as.
///
/// The id arrives from a client and becomes a path, but as a `u128` it can
/// only render to hex digits: no separator, no dot, no way out of the
/// directory, whatever value was sent.
#[must_use]
pub fn path_for(id: u128) -> Option<PathBuf> {
    Some(dir()?.join(format!("{id:032x}")))
}

/// Whether the picture named by `id` is actually in the cache. A stored
/// id whose file has gone (cache cleared, install moved) is useless to
/// the client — `GetAvatar` answers `NotFound` — so callers that hold an
/// id from persisted state check this before trusting it.
#[must_use]
pub fn cached(id: u128) -> bool {
    path_for(id).is_some_and(|path| path.exists())
}

/// The marker recording which id a profile URL produced.
fn url_marker(url: &str) -> Option<PathBuf> {
    let key = xxhash_rust::xxh3::xxh3_128(url.as_bytes());
    Some(dir()?.join(format!("{key:032x}{URL_MARKER}")))
}

/// Reads a marker, but only when the picture it names is still there.
async fn read_marker(marker: &Path) -> Option<u128> {
    let bytes = compio::fs::read(marker).await.ok()?;
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    let id = u128::from_str_radix(text, 16).ok()?;
    let path = path_for(id)?;
    compio::fs::metadata(&path).await.ok()?;
    Some(id)
}

/// Writes the picture under its content id and records the URL, returning the id.
///
/// The file first and the marker second: a marker without its picture would
/// claim a picture for a URL that then has none. Both writes are idempotent, so
/// two channels sharing a picture may race without harm.
async fn store(marker: &Path, bytes: Vec<u8>) -> std::io::Result<u128> {
    let id = id(&bytes);
    let path = path_for(id).ok_or_else(|| {
        std::io::Error::other(format!("avatar id {id:032x} has no cache directory"))
    })?;
    for file in [&path, marker] {
        if let Some(dir) = file.parent() {
            compio::fs::create_dir_all(dir).await?;
        }
    }
    if compio::fs::metadata(&path).await.is_err() {
        compio::fs::write(&path, bytes).await.0?;
    }
    compio::fs::write(marker, format!("{id:032x}").into_bytes())
        .await
        .0?;
    Ok(id)
}

/// Returns the content id of a channel's picture, downloading it first when the
/// URL is not in the cache.
///
/// `None` is a failed or impossible download; the client then keeps the initials
/// its avatar draws behind the picture.
pub async fn ensure(client: &Client, url: &str) -> Option<u128> {
    let marker = url_marker(url)?;
    if let Some(id) = read_marker(&marker).await {
        return Some(id);
    }
    for attempt in 0..=AVATAR_RETRIES.len() {
        if attempt > 0 {
            compio::time::sleep(AVATAR_RETRIES[attempt - 1]).await;
        }
        // The same cap the RPC serves under: caching a picture that cannot be
        // framed would only report a failure later.
        match crate::gql::fetch_bytes(client, url, siphon_shared::riffle::MAX_AVATAR).await {
            Ok(bytes) => match store(&marker, bytes).await {
                Ok(id) => {
                    if attempt > 0 {
                        tracing::info!(
                            target: "avatar",
                            "cached {url} on attempt {}",
                            attempt + 1
                        );
                    }
                    return Some(id);
                }
                Err(error) => {
                    tracing::info!(target: "avatar", "could not cache {url}: {error}");
                    return None;
                }
            },
            Err(error) => {
                if attempt == AVATAR_RETRIES.len() {
                    tracing::info!(target: "avatar", "could not cache {url}: {error}");
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Any `u128` a client sends renders to a plain hex file name: no
    /// separator, no dot, nothing that can walk out of the directory.
    #[test]
    fn any_id_names_a_plain_cache_file() {
        for value in [0u128, 1, u128::MAX, id(b"a picture")] {
            let path = path_for(value).expect("cache directory");
            let name = path.file_name().expect("file name").to_string_lossy();
            assert_eq!(name.len(), 32, "{name}");
            assert!(
                name.bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                "{name}"
            );
            assert_eq!(name, format!("{value:032x}"));
        }
    }

    #[test]
    fn an_absent_id_is_never_cached() {
        assert!(!cached(u128::MAX));
    }

    /// What `id` produces has to be what `path_for` accepts, or a picture would
    /// be cached under a name it cannot be served from.
    #[test]
    fn an_id_is_the_bytes_hash_and_can_name_its_file() {
        let hash = id(b"a picture");
        assert!(path_for(hash).is_some());
        assert_eq!(hash, id(b"a picture"));
        assert_ne!(hash, id(b"another picture"));
    }
}
