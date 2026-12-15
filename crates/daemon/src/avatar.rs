//! Channel avatars, cached once per picture and named by its content.
//!
//! The UI's image element reads a local file, not a URL, and the client may
//! be on another machine, so the picture cannot cross the RPC as a path. The
//! daemon downloads each avatar once into the app's data directory under the
//! hash of its bytes and publishes that id in the row; the client fetches the
//! bytes by id and caches them itself.
//!
//! The cache itself is [`crate::picture`], shared with emote images; this
//! module is the avatar instance of it plus its tests.

use std::path::PathBuf;

use crate::http::Client;
use crate::picture::PictureCache;

const AVATAR_DIR: &str = "avatars";

/// The avatar cache: one [`PictureCache`] under `avatars/`.
pub static CACHE: PictureCache = PictureCache::new(AVATAR_DIR);

/// The content id of a picture, from its bytes.
#[must_use]
#[allow(
    dead_code,
    reason = "the cache's id helper; the tests pin it and picture.rs is the live path"
)]
pub fn id(bytes: &[u8]) -> u128 {
    crate::picture::id(bytes)
}

/// The file an avatar id is cached as.
#[must_use]
pub fn path_for(id: u128) -> Option<PathBuf> {
    CACHE.path_for(id)
}

/// Whether the picture named by `id` is actually in the cache.
#[must_use]
pub fn cached(id: u128) -> bool {
    CACHE.cached(id)
}

/// Returns the content id of a channel's picture, downloading it first when
/// the URL is not in the cache.
pub async fn ensure(client: &Client, url: &str) -> Option<u128> {
    // The same cap the RPC serves under: caching a picture that cannot be
    // framed would only report a failure later.
    CACHE
        .ensure(client, url, siphon_shared::riffle::MAX_AVATAR)
        .await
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
