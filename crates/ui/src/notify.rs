//! OS notifications.
//!
//! Two threads reach this module, for different halves of one decision. The
//! daemon publishes stream transitions; [`decide`] turns one into a toast's
//! text (or nothing) from the client's switches, word filter and mute window,
//! and both consumers call it: the window pushes the result into its
//! notification center, and the worker spawned by [`spawn_worker`] raises the
//! OS toast. Daemon `impossible:` log entries toast through the same worker
//! ([`decide_impossible`]): a state Twitch is not supposed to produce is
//! worth interrupting for, on top of the log-panel entry it already gets.
//!
//! The toast cannot live on the window thread. A window hidden in the tray
//! draws no frames, and the reactive task that drains daemon events is only
//! polled by a frame's flush — so a toast raised there waits for the window to
//! be shown again, which is exactly when nobody needs one. The worker thread
//! above is fed clones of the same `StreamEvent`s by the RPC worker, before
//! the events queue can fill behind a hidden window.
//!
//! The image is a local file this client cached from the avatar's content id,
//! so nothing is downloaded here.

#[cfg(windows)]
use std::collections::HashMap;

use siphon_shared::riffle::LogEntry;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::StreamEvent;
use siphon_shared::riffle::StreamEventKind;
use siphon_shared::settings::ClientSettings;

/// How many undecided transitions the worker may hold. Live edges are rare
/// and a burst is a channel flapping, so a full queue drops the newest rather
/// than delaying the RPC worker: a toast is best-effort, the state update
/// behind it is not.
#[cfg(windows)]
const WORKER_QUEUE: usize = 64;

/// Whether the post-stream mute is still running at `now_ms`.
fn is_muted(muted_at: i64, now_ms: i64, secs: u64) -> bool {
    let window = i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000);
    now_ms.saturating_sub(muted_at) < window
}

/// The toast one transition becomes, or `None` when this client does not want
/// one for it: the per-channel switches, the global title switch, the word
/// filter and the mute window after a stream-down all live here, so the
/// window's notification center and the OS toast agree by construction.
///
/// `muted_at` is when the channel last went offline, as each consumer tracks
/// it from the same event stream; `None` has never been seen to go offline.
pub fn decide(
    settings: &ClientSettings,
    event: &StreamEvent,
    muted_at: Option<i64>,
) -> Option<(String, String)> {
    let prefs = settings.channel(event.view.id);
    let policy = &settings.notifications;
    match event.kind {
        StreamEventKind::Offline => None,
        StreamEventKind::Live => {
            if !prefs.notify_live {
                return None;
            }
            let body = match (event.view.game.as_deref(), event.view.title.as_deref()) {
                (Some(game), Some(title)) => format!("{title} · {game}"),
                (Some(game), None) => game.to_owned(),
                (None, Some(title)) => title.to_owned(),
                (None, None) => String::new(),
            };
            Some((format!("[{}] is LIVE", event.view.display_name), body))
        }
        StreamEventKind::Title | StreamEventKind::Game => {
            // Title churn mid-broadcast is noise, and so is the minutes
            // after a stream ends; a restream is a `Live` event and always
            // gets through.
            if !policy.title_changes || !prefs.notify_titles || event.view.live {
                return None;
            }
            if muted_at
                .is_some_and(|at| is_muted(at, event.at_ms, policy.mute_after_stream_down_secs))
            {
                return None;
            }
            let is_title = event.kind == StreamEventKind::Title;
            let (what, value) = if is_title {
                ("title", event.view.title.clone().unwrap_or_default())
            } else {
                ("game", event.view.game.clone().unwrap_or_default())
            };
            if is_title
                && !policy.filtered_words.is_empty()
                && crate::matcher::Matcher::new(&policy.filtered_words).is_match(&value)
            {
                return None;
            }
            let body = event
                .previous
                .clone()
                .filter(|old| !old.is_empty())
                .map_or_else(|| value.clone(), |old| format!("{old} → {value}"));
            Some((
                format!("[{}] {what} changed", event.view.display_name),
                body,
            ))
        }
    }
}

/// One thing the toast worker may raise an OS toast for: a stream
/// transition the window also records in its notification center, or a
/// daemon `impossible:` log entry, which the window only files in its log
/// panel — the toast is how it interrupts when the window is in the tray.
// The fields are read only by the Windows toast thread (`spawn_worker`);
// on other platforms the channel type exists but carries nothing.
#[allow(dead_code)]
pub enum NotifyEvent {
    Stream(StreamEvent),
    Impossible(LogEntry),
}

/// Whether a daemon log entry is an `impossible:` — an error-level line
/// carrying the prefix both impossible helpers (`hermes` and `gql`) stamp.
pub fn is_impossible(entry: &LogEntry) -> bool {
    entry.level == LogLevel::Error && entry.message.starts_with("impossible:")
}

/// The toast one impossible becomes, or `None` for any other log entry.
/// No settings gate: these are diagnostics about Twitch states nobody
/// opted into, and muting them per-channel would need an identity the
/// entry does not carry beyond its login.
// Only the Windows toast thread (and tests) consume this: see `NotifyEvent`.
#[allow(dead_code)]
pub fn decide_impossible(entry: &LogEntry) -> Option<(String, String)> {
    if !is_impossible(entry) {
        return None;
    }
    let summary = entry.login.as_ref().map_or_else(
        || "Siphon: impossible state".to_owned(),
        |login| format!("[{login}] impossible state"),
    );
    Some((summary, entry.message.clone()))
}

/// Starts the toast thread and returns the sender the RPC worker clones
/// transitions into. `None` when the thread could not start: the window's
/// notification center still records every transition, only the OS toast is
/// lost.
///
/// Settings are re-read from `ui.json` per transition rather than shared with
/// the window's signal: the file is written on every switch change, it is
/// small, and transitions are rare. The mute window is this thread's own,
/// fed by the same `Offline` events the window sees.
#[cfg(windows)]
pub fn spawn_worker() -> Option<kanal::Sender<NotifyEvent>> {
    let (tx, rx) = kanal::bounded::<NotifyEvent>(WORKER_QUEUE);
    let started = std::thread::Builder::new()
        .name("notify".to_owned())
        .spawn(move || {
            #[cfg(windows)]
            let apartment = init_apartment();
            let mut muted: HashMap<u64, i64> = HashMap::new();
            while let Ok(event) = rx.recv() {
                match event {
                    NotifyEvent::Stream(event) => {
                        if event.kind == StreamEventKind::Offline {
                            muted.insert(event.view.id, event.at_ms);
                            continue;
                        }
                        let settings = siphon_shared::settings::load(crate::service::APP_ID);
                        let Some((summary, body)) =
                            decide(&settings, &event, muted.get(&event.view.id).copied())
                        else {
                            continue;
                        };
                        let image = event.view.avatar.and_then(crate::avatar::cached);
                        show(
                            &summary,
                            &body,
                            settings.notifications.sound,
                            image.as_deref(),
                            Some(&event.view.login),
                        );
                    }
                    NotifyEvent::Impossible(entry) => {
                        let settings = siphon_shared::settings::load(crate::service::APP_ID);
                        let Some((summary, body)) = decide_impossible(&entry) else {
                            continue;
                        };
                        show(
                            &summary,
                            &body,
                            settings.notifications.sound,
                            None,
                            entry.login.as_deref(),
                        );
                    }
                }
            }
            #[cfg(windows)]
            if apartment {
                // SAFETY: paired with the successful `CoInitializeEx` above on
                // this thread; COM is uninitialized exactly once, here.
                unsafe {
                    windows_sys::Win32::System::Com::CoUninitialize();
                }
            }
        });
    match started {
        Ok(_) => Some(tx),
        Err(error) => {
            tracing::warn!(target: "notify", "could not start the notification thread: {error}");
            None
        }
    }
}

/// Puts this thread in an MTA so its WinRT calls can create their objects:
/// `tauri-winrt-notification` initializes no apartment of its own, and the
/// window thread's initialization does not carry to a thread this process
/// spawned itself. Returns whether the thread now owns an initialization the
/// caller must release.
#[cfg(windows)]
fn init_apartment() -> bool {
    use windows_sys::Win32::System::Com::COINIT_MULTITHREADED;
    use windows_sys::Win32::System::Com::CoInitializeEx;

    // SAFETY: a null reserved parameter and an MTA request are the documented
    // call; the result is checked before anything assumes an apartment.
    let result = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
    // S_OK (0) and S_FALSE (1, already initialized here) both leave this
    // thread owning one initialization. RPC_E_CHANGED_MODE (0x8001_0106) means
    // the thread already runs an incompatible apartment — impossible on a
    // thread spawned for this alone, but a toast beats a silent failure, so
    // the caller still tries and lets `show` report what happens.
    match result {
        0 | 1 => true,
        code => {
            tracing::warn!(target: "notify", "CoInitializeEx(MTA) returned {code:#010x}");
            false
        }
    }
}

/// `AppUserModelId` the toasts are shown under; registered per user on startup
/// so the banner shows this app instead of the PowerShell fallback.
#[cfg(windows)]
const AUMID: &str = "twitch-siphon";
#[cfg(windows)]
const DISPLAY_NAME: &str = "Siphon";

/// The tray's icon, written to disk for the toast registration.
#[cfg(windows)]
static ICON_PNG: &[u8] = include_bytes!("../icons/icon.png");

/// Registers the per-user AUMID so Windows attributes the toast to us.
#[cfg_attr(
    not(windows),
    expect(
        clippy::missing_const_for_fn,
        reason = "the Windows body writes a file, so both definitions share one signature"
    )
)]
pub fn register_aumid() {
    #[cfg(windows)]
    {
        let icon_path = std::env::temp_dir().join("twitch-siphon-icon.png");
        if let Err(error) = std::fs::write(&icon_path, ICON_PNG) {
            tracing::info!(target: "notify", "failed to write notification icon: {error}");
            return;
        }
        let result = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
            .create_subkey(format!("Software\\Classes\\AppUserModelId\\{AUMID}"))
            .and_then(|(key, _)| {
                key.set_value("DisplayName", &DISPLAY_NAME)?;
                key.set_value("IconUri", &icon_path.as_os_str())
            });
        if let Err(error) = result {
            tracing::info!(target: "notify", "failed to register aumid: {error}");
        }
    }
}

/// Shows one toast. `image` is a local path, `login` opens the channel.
#[cfg(windows)]
pub fn show(summary: &str, body: &str, sound: bool, image: Option<&str>, login: Option<&str>) {
    tracing::info!(target: "notify", "showing notification: {summary} | {body}");
    show_toast(summary, body, sound, image, login.map(str::to_owned));
}

#[cfg(windows)]
fn show_toast(summary: &str, body: &str, sound: bool, image: Option<&str>, login: Option<String>) {
    #[cfg(windows)]
    {
        use tauri_winrt_notification::Duration;
        use tauri_winrt_notification::Sound;
        use tauri_winrt_notification::Toast;

        let mut toast = Toast::new(AUMID)
            .title(summary)
            .text2(body)
            .duration(Duration::Long)
            .sound(if sound { Some(Sound::Default) } else { None });
        if login.is_some() {
            toast = toast.add_button("Watch", "open");
        }
        if let Some(image) = image {
            toast = toast.image(std::path::Path::new(image), "");
        }
        if let Some(login) = login {
            toast = toast.on_activated(move |_| {
                open_url(&format!("https://www.twitch.tv/{login}"));
                Ok(())
            });
        }
        if let Err(error) = toast.show() {
            tracing::warn!(target: "notify", "failed to show notification: {error}");
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (summary, body, sound, image, login);
    }
}

#[cfg(windows)]
fn open_url(url: &str) {
    // ShellExecute, not `cmd /C start`: spawning cmd allocates a console
    // that flashes on screen for a beat (conhost), and cmd would also
    // split a URL containing `&`. The shell resolves the http(s)
    // association itself, with no process of ours in between.
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let wide = |text: &str| {
        text.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let operation = wide("open");
    let file = wide(url);
    // SAFETY: both strings are nul-terminated and outlive the call; the
    // shell resolves `open` itself and needs no owning window.
    let result = unsafe {
        ShellExecuteW(
            core::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            core::ptr::null(),
            core::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute returns a value <= 32 when it fails.
    if result as isize <= 32 {
        tracing::warn!(target: "notify", "the shell could not open the browser");
    }
}

/// Opens a page in the default browser: the login verification URI, shown
/// on this machine even when the daemon enrolling it is remote. Best
/// effort — the pending panel also shows the address to open by hand.
pub fn open_browser(url: &str) {
    #[cfg(windows)]
    open_url(url);
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let _ = url;
    tracing::info!(target: "notify", "opening browser for sign-in");
}

#[cfg(test)]
mod tests {
    use siphon_shared::riffle::ChannelView;
    use siphon_shared::settings::ChannelPrefs;

    use super::*;

    fn view(live: bool) -> Box<ChannelView> {
        Box::new(ChannelView {
            id: 7,
            login: "someone".to_owned(),
            display_name: "Someone".to_owned(),
            chat_color: siphon_shared::riffle::ChatColor::Twitch(0x00ff_ffff),
            avatar: None,
            live,
            title: Some("new title".to_owned()),
            game: Some("Some Game".to_owned()),
            game_id: None,
            viewers: None,
            collaboration_viewers: None,
            stream_start_ms: None,
            last_live_ms: None,
            stream_id: None,
            error: None,
            record: false,
            points: None,
        })
    }

    fn event(kind: StreamEventKind, live: bool) -> StreamEvent {
        StreamEvent {
            kind,
            at_ms: 1_000_000,
            previous: Some("old title".to_owned()),
            view: view(live),
        }
    }

    #[test]
    fn a_live_edge_notifies_unless_the_channel_opted_out() {
        let settings = ClientSettings::default();
        let shown = decide(&settings, &event(StreamEventKind::Live, true), None)
            .expect("a live edge with defaults on");
        assert_eq!(shown.0, "[Someone] is LIVE");
        assert_eq!(shown.1, "new title · Some Game");

        let mut opted_out = ClientSettings::default();
        opted_out.set_channel(
            7,
            ChannelPrefs {
                notify_live: false,
                ..ChannelPrefs::default()
            },
        );
        assert!(
            decide(&opted_out, &event(StreamEventKind::Live, true), None).is_none(),
            "the per-channel live switch silences the edge"
        );
    }

    #[test]
    fn a_title_change_while_live_is_not_a_toast() {
        let settings = ClientSettings::default();
        assert!(
            decide(&settings, &event(StreamEventKind::Title, true), None).is_none(),
            "mid-broadcast title churn stays quiet by policy"
        );
        let shown = decide(&settings, &event(StreamEventKind::Title, false), None)
            .expect("an offline retitle with defaults on");
        assert_eq!(shown.0, "[Someone] title changed");
        assert_eq!(shown.1, "old title → new title");
    }

    #[test]
    fn the_mute_window_and_the_word_filter_hold_title_toasts_back() {
        let settings = ClientSettings::default();
        let retitle = event(StreamEventKind::Title, false);
        assert!(
            decide(&settings, &retitle, Some(retitle.at_ms - 1_000)).is_none(),
            "one second after stream-down is inside the mute window"
        );
        assert!(
            decide(&settings, &retitle, Some(retitle.at_ms - 3_600_000)).is_some(),
            "an hour after stream-down the mute has expired"
        );

        let mut filtered = ClientSettings::default();
        filtered.notifications.filtered_words = vec!["new title".to_owned()];
        assert!(
            decide(&filtered, &retitle, None).is_none(),
            "a title carrying a filtered word is not notified"
        );
    }

    #[test]
    fn offline_is_never_a_toast() {
        let settings = ClientSettings::default();
        assert!(decide(&settings, &event(StreamEventKind::Offline, false), None).is_none());
    }

    fn log_entry(level: LogLevel, message: &str, login: Option<&str>) -> LogEntry {
        LogEntry {
            seq: 1,
            at_ms: 1_000_000,
            level,
            target: "hermes".to_owned(),
            message: message.to_owned(),
            login: login.map(str::to_owned),
            stream_id: None,
        }
    }

    #[test]
    fn every_impossible_toasts_but_nothing_else_does() {
        let with_login = log_entry(
            LogLevel::Error,
            "impossible: GQL user without id (someone)",
            Some("someone"),
        );
        assert!(is_impossible(&with_login));
        assert_eq!(
            decide_impossible(&with_login),
            Some((
                "[someone] impossible state".to_owned(),
                "impossible: GQL user without id (someone)".to_owned(),
            ))
        );

        let anonymous = log_entry(
            LogLevel::Error,
            "impossible: reconnect message without a url",
            None,
        );
        assert_eq!(
            decide_impossible(&anonymous),
            Some((
                "Siphon: impossible state".to_owned(),
                "impossible: reconnect message without a url".to_owned(),
            ))
        );

        // The prefix alone is not enough, nor is the level alone: both
        // daemon impossible helpers stamp error + prefix together.
        let info = log_entry(LogLevel::Info, "impossible: not an error", None);
        assert!(!is_impossible(&info));
        assert!(decide_impossible(&info).is_none());
        let other_error = log_entry(LogLevel::Error, "disconnected from Twitch", None);
        assert!(!is_impossible(&other_error));
        assert!(decide_impossible(&other_error).is_none());
    }
}
