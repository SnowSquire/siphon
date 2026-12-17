//! Persisted configuration: Siphon's JSON schema, migrated to the current
//! version on load and written asynchronously on the work thread.
//!
//! The type itself lives in `siphon-shared` because the UI receives it in the
//! snapshot; this module owns the file.

use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use siphon_shared::riffle::Account;
use siphon_shared::riffle::Channel;
use siphon_shared::riffle::Config;
use siphon_shared::riffle::Network;
use siphon_shared::riffle::WatchpointsState;
use siphon_shared::store;
use siphon_shared::store::StoreError;
use thiserror::Error;

/// Config directory name. Debug builds use a separate id so a debug daemon
/// runs alongside the installed app without sharing channels.
#[cfg(debug_assertions)]
pub const APP_ID: &str = "com.iken.siphon.debug";
#[cfg(not(debug_assertions))]
pub const APP_ID: &str = "com.iken.siphon";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{0}")]
    Invalid(String),
}

/// The `recordDir` field as a file states it, in the three forms it can
/// take: never written (a file that predates the default), an explicit
/// disable (`"recordDir": null`, which must not silently re-enable the
/// default on the next load), or a path.
#[derive(Debug, Default)]
enum RecordDirField {
    #[default]
    Absent,
    Disabled,
    Path(String),
}

impl<'de> Deserialize<'de> for RecordDirField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer)
            .map(|value| value.map_or(Self::Disabled, Self::Path))
    }
}

/// Mirror used only while migrating: every field is optional so a missing
/// field can be told apart from an empty list (a cleared filter list is data).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawConfig {
    version: Option<u64>,
    channels: Option<Vec<Channel>>,
    record_dir: RecordDirField,
    record_dual_format: Option<bool>,
    chat_third_party_emotes: Option<bool>,
    account: Option<Account>,
    network: Option<Network>,
    device_id: Option<String>,
    watchpoints: Option<WatchpointsState>,
    watchpoints_active: Option<bool>,
}

/// The config path under the platform config directory.
#[must_use]
pub fn default_path(app_id: &str) -> PathBuf {
    store::path(app_id, "config.json")
}

/// Loads and migrates a config. Any failure starts from a fresh default: a
/// corrupt file must never keep the daemon from running.
#[must_use]
pub fn load(path: &Path) -> Config {
    match load_versioned(path) {
        Ok(config) => config,
        Err(error) => {
            tracing::info!(target: "config", "starting with fresh config: {error}");
            fresh_config()
        }
    }
}

/// A brand-new config (no file, or an unreadable one): recording defaults
/// to the OS Videos folder, so a fresh install can record without ever
/// opening Settings. The resolved path is stored explicitly on the next
/// save, so the file always says where recordings go.
#[must_use]
fn fresh_config() -> Config {
    Config {
        record_dir: default_record_dir(),
        ..Config::default()
    }
}

/// `<OS Videos>/Siphon`, resolved through the platform's own mechanism
/// (`dirs::video_dir`: XDG user dirs on Linux, Known Folders on Windows).
/// Falls back to `~/Videos/Siphon`, logged, and to `None` — recording
/// disabled until the user sets a directory — when there is no home.
#[must_use]
pub fn default_record_dir() -> Option<String> {
    if let Some(videos) = dirs::video_dir() {
        return Some(videos.join("Siphon").to_string_lossy().into_owned());
    }
    dirs::home_dir().map_or_else(
        || {
            tracing::info!(
                target: "config",
                "no Videos directory or home; recording starts unset"
            );
            None
        },
        |home| {
            let fallback = home.join("Videos").join("Siphon");
            tracing::info!(
                target: "config",
                "no OS Videos directory; recording default falls back to {}",
                fallback.display()
            );
            Some(fallback.to_string_lossy().into_owned())
        },
    )
}

fn load_versioned(path: &Path) -> Result<Config, ConfigError> {
    let raw: RawConfig = store::read(path)?
        .ok_or_else(|| ConfigError::Invalid(format!("no config at {}", path.display())))?;
    let from = raw.version.unwrap_or(0);
    if from > Config::VERSION {
        return Err(ConfigError::Invalid(format!(
            "ignoring config version {from}"
        )));
    }
    // v2 -> v3: `Channel::record` is missing from older files and serde
    // defaults it to false. v4 -> v5: `recordDir` and `recordDualFormat` are
    // new; recording stays off until a directory is set, and the second
    // orientation is opt-in. v5 -> v6: the notification switches, the word
    // filter and the per-channel notify switches move to the client's settings
    // file, and `account` and `network` are new. v6 -> v7: `deviceId` and
    // `watchpoints` are new; the device id is generated once here and
    // stored explicitly on the next save. v7 -> v8: `chatThirdPartyEmotes`
    // is new, defaulting on. v8 -> v9: `watchpointsActive` is new,
    // defaulting on. Nothing here reads the old
    // fields: serde ignores what it is not told to keep, and a client's first
    // run after the move starts with the defaults.
    // The recording directory: a stored path wins, an explicit null (or an
    // empty string from a hand-edited file) stays disabled, and a file
    // that never had the field gets the resolved default.
    let record_dir = match raw.record_dir {
        RecordDirField::Path(dir) if !dir.trim().is_empty() => Some(dir),
        RecordDirField::Path(_) | RecordDirField::Disabled => None,
        RecordDirField::Absent => default_record_dir(),
    };
    let config = Config {
        version: Config::VERSION,
        channels: raw.channels.unwrap_or_default(),
        record_dir,
        record_dual_format: raw.record_dual_format.unwrap_or(false),
        chat_third_party_emotes: raw.chat_third_party_emotes.unwrap_or(true),
        account: raw.account,
        network: raw.network.unwrap_or_default(),
        // The persisted form is the legacy hex string (see RawConfig);
        // anything unparseable mints a fresh id rather than failing the
        // whole config over one field.
        device_id: Some(
            raw.device_id
                .as_deref()
                .and_then(|id| {
                    let trimmed = id.trim();
                    u128::from_str_radix(trimmed.strip_prefix("0x").unwrap_or(trimmed), 16).ok()
                })
                .unwrap_or_else(generate_device_id),
        ),
        watchpoints: raw.watchpoints.unwrap_or_default(),
        watchpoints_active: raw.watchpoints_active.unwrap_or(true),
    };
    if from < Config::VERSION {
        tracing::info!(
            target: "config",
            "migrated config version {from} to {}",
            Config::VERSION
        );
    }
    Ok(config)
}

/// A fresh stable device id for `X-Device-Id`: time-and-pid mixed into
/// 128 bits. Generated once per install (then stored); uniqueness
/// across installs only needs to be overwhelmingly likely, not proven.
/// Rendered as zero-padded hex only at the header boundary.
pub fn generate_device_id() -> u128 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    nanos ^ (u128::from(std::process::id()) << 64) ^ (nanos >> 64)
}

/// Writes the config atomically enough for this app: one async write on the
/// work thread, never on the reactor's blocking path.
pub async fn save(config: &Config, path: &Path) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        compio::fs::create_dir_all(parent)
            .await
            .map_err(ConfigError::Io)?;
    }
    let json = store::to_json(config)?;
    compio::fs::write(path, json)
        .await
        .0
        .map_err(ConfigError::Io)?;
    Ok(())
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;

    fn scratch_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("siphon-config-{name}-{}.json", std::process::id()))
    }

    #[test]
    fn load_migrates_older_versions_preserving_channels() {
        for (name, version) in [("v1", 1), ("unversioned", 0)] {
            let path = scratch_path(name);
            std::fs::write(
                &path,
                format!(r#"{{"version":{version},"channels":[{{"login":"alice","id":7}}]}}"#),
            )
            .unwrap();
            let config = load(&path);
            assert_eq!(config.version, Config::VERSION, "{name}");
            assert_eq!(
                config
                    .channels
                    .iter()
                    .map(|channel| channel.login.as_str())
                    .collect::<Vec<_>>(),
                ["alice"],
                "{name}"
            );
            assert!(!config.channels[0].record, "{name}");
            assert!(config.account.is_none(), "{name}");
            assert!(config.network.listen.is_empty(), "{name}");
            std::fs::remove_file(&path).ok();
        }
    }

    #[test]
    fn load_discards_newer_version_for_fresh_default() {
        let path = scratch_path("newer");
        std::fs::write(
            &path,
            format!(
                r#"{{"version":{},"channels":[{{"login":"alice","id":7}}]}}"#,
                Config::VERSION + 1
            ),
        )
        .unwrap();
        let config = load(&path);
        assert_eq!(config.version, Config::VERSION);
        assert!(config.channels.is_empty());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_v5_file_loses_its_notification_fields_without_losing_channels() {
        let path = scratch_path("v5");
        std::fs::write(
            &path,
            r#"{"version":5,"channels":[{"login":"alice","id":7,"notifyLive":false,
                "notifyTitles":false,"record":true}],
                "notifyTitleChanges":false,"sound":false,"filteredWords":["brb"]}"#,
        )
        .unwrap();
        let config = load(&path);
        assert_eq!(config.version, Config::VERSION);
        assert_eq!(config.channels.len(), 1);
        assert!(config.channels[0].record);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn v2_channels_default_to_not_recording_and_keep_record_when_present() {
        let path = scratch_path("record");
        std::fs::write(
            &path,
            r#"{"version":2,"channels":[
                {"login":"alice","id":7},
                {"login":"bob","id":8,"record":true}
            ]}"#,
        )
        .unwrap();
        let config = load(&path);
        assert!(!config.channels[0].record);
        assert!(config.channels[1].record);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_missing_record_dir_resolves_the_default_but_an_explicit_null_stays_disabled() {
        // Absent (a file that predates the default): resolved, under Siphon.
        let absent = scratch_path("record-absent");
        std::fs::write(&absent, r#"{"version":6,"channels":[]}"#).unwrap();
        let config = load(&absent);
        let dir = config.record_dir.expect("default resolved");
        assert!(
            Path::new(&dir)
                .file_name()
                .is_some_and(|name| name == "Siphon"),
            "default is the Siphon folder: {dir}"
        );
        std::fs::remove_file(&absent).ok();

        // Explicit null (the user clicked Disable): stays disabled across
        // loads instead of silently re-enabling the default.
        let disabled = scratch_path("record-disabled");
        std::fs::write(&disabled, r#"{"version":6,"channels":[],"recordDir":null}"#).unwrap();
        assert_eq!(load(&disabled).record_dir, None);
        std::fs::remove_file(&disabled).ok();

        // An empty string is a disable too (a hand-edited file), and a
        // stored path is preserved verbatim.
        let empty = scratch_path("record-empty");
        std::fs::write(&empty, r#"{"version":6,"channels":[],"recordDir":""}"#).unwrap();
        assert_eq!(load(&empty).record_dir, None);
        std::fs::remove_file(&empty).ok();

        let stored = scratch_path("record-stored");
        std::fs::write(
            &stored,
            r#"{"version":6,"channels":[],"recordDir":"/data/records"}"#,
        )
        .unwrap();
        assert_eq!(load(&stored).record_dir.as_deref(), Some("/data/records"));
        std::fs::remove_file(&stored).ok();

        // No file at all: a fresh config carries the resolved default.
        let missing = scratch_path("record-missing");
        let _ = std::fs::remove_file(&missing);
        assert!(
            load(&missing)
                .record_dir
                .is_some_and(|dir| dir.ends_with("Siphon"))
        );
    }

    #[test]
    fn watchpoints_active_defaults_on_and_can_be_turned_off() {
        let path = scratch_path("watchpoints-active");
        std::fs::write(&path, r#"{"version":8,"channels":[]}"#).unwrap();
        assert!(load(&path).watchpoints_active);
        std::fs::write(
            &path,
            r#"{"version":9,"channels":[],"watchpointsActive":false}"#,
        )
        .unwrap();
        assert!(!load(&path).watchpoints_active);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_device_id_is_generated_once_and_then_stable() {
        let path = scratch_path("device-id");
        std::fs::write(&path, r#"{"version":6,"channels":[]}"#).unwrap();
        let first = load(&path);
        let generated = first.device_id.expect("device id generated");
        assert_ne!(generated, 0);
        // Saving stores it explicitly; the next load keeps the same id
        // instead of minting a new one per start.
        compio::runtime::Runtime::new().unwrap().block_on(async {
            save(&first, &path).await.unwrap();
        });
        assert_eq!(load(&path).device_id, Some(generated));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn save_round_trips_through_the_migrating_loader() {
        let path = scratch_path("roundtrip");
        let config = Config {
            channels: vec![Channel {
                login: "alice".to_owned(),
                id: 7,
                display_name: Some("Alice".to_owned()),
                record: true,
            }],
            account: Some(Account {
                login: "alice".to_owned(),
                user_id: 7,
                avatar: Some(0x4d66_c2cf_3c53_83c8_341a_f79f_3052_9c3a),
            }),
            ..Config::default()
        };
        compio::runtime::Runtime::new().unwrap().block_on(async {
            save(&config, &path).await.unwrap();
        });
        let loaded = load(&path);
        assert_eq!(loaded.channels.len(), 1);
        assert!(loaded.channels[0].record);
        assert_eq!(loaded.account.expect("account").user_id, 7);
        std::fs::remove_file(&path).ok();
    }
}
