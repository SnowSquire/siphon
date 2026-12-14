#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// The Vulkan WSI glue is FFI: one unsafe block per call site with one SAFETY
// comment covers the few calls it makes. API names are names, not code.
#![allow(
    clippy::multiple_unsafe_ops_per_block,
    clippy::doc_markdown,
    clippy::borrow_as_ptr,
    clippy::ptr_as_ptr,
    clippy::ptr_cast_constness,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_ptr_alignment,
    clippy::unnecessary_cast
)]

//! Siphon UI: a ZGUI window fed by the daemon RPC.
//!
//! Both platforms compose the interface into a wgpu texture and let libplacebo
//! draw it into the frame a chain acquired: a D3D12 flip chain imported into
//! Vulkan on Windows, a `VkSwapchainKHR` on ZGUI's Wayland surface on Linux.
//! Nothing above the renderer knows which chain is linked.

mod app;
mod avatar;
mod chain;
mod css;
mod decode;
mod format;
mod gpu;
mod hdr;
mod logging;
mod matcher;
mod media;
mod notify;
mod placebo;
mod renderer;
mod riffle;
mod service;
mod settings;

#[cfg(windows)]
mod tray;

#[cfg(windows)]
fn main() {
    use crate::riffle::EVENT_QUEUE_CAP;
    use crate::riffle::intent_channel;
    use crate::riffle::run;
    use crate::service::APP_ID;

    logging::init();

    // A scriptable process-level restart, used by the tray action and tests.
    if std::env::args().any(|argument| argument == "--restart-service") {
        service::restart();
        std::process::exit(0);
    }
    // Toasts are the window's job now; the AUMID is registered per user once.
    notify::register_aumid();

    // A second launch wakes the first instance and exits immediately.
    if app_single_instance::notify_if_running(APP_ID) {
        return;
    }

    // The tray first, so a second launch arriving from here on has something to
    // post its show request to.
    let tray = match tray::build() {
        Ok(tray) => Some(tray),
        Err(error) => {
            tracing::error!(target: "tray", "tray build failed: {error:?}");
            None
        }
    };
    // The primary handle must outlive the app; a second launch asks the window
    // to show itself, on the GUI thread that owns it.
    let primary = app_single_instance::start_primary(APP_ID, tray::show);

    // The tray app owns the service: if the daemon is not listening, start it.
    service::ensure_running();

    // Toasts are raised off the window thread, which a tray-hidden window
    // stops pumping: the RPC worker clones transitions to this thread instead.
    let notify = notify::spawn_worker();

    let (intents, intent_rx, wake) = intent_channel();
    let (event_tx, event_rx) = kanal::bounded(EVENT_QUEUE_CAP);
    std::thread::Builder::new()
        .name("rpc worker".to_owned())
        .spawn(move || {
            compio::runtime::Runtime::new()
                .expect("compio runtime")
                .block_on(run(intent_rx, wake, event_tx, notify));
        })
        .expect("rpc thread");

    let result = app::run(event_rx, intents);
    drop(tray);
    drop(primary);
    if let Err(error) = result {
        tracing::error!(target: "app", "{error:?}");
    }
}

/// The window is the whole program here: closing it ends the process, and there
/// is no tray, no single-instance hand-over and no notification output.
#[cfg(not(windows))]
fn main() {
    use crate::riffle::EVENT_QUEUE_CAP;
    use crate::riffle::intent_channel;
    use crate::riffle::run;

    logging::init();

    if std::env::args().any(|argument| argument == "--restart-service") {
        service::restart();
        std::process::exit(0);
    }
    // No toasts here, but the AUMID registration is a no-op rather than a
    // per-platform call site. The notification thread is Windows-only for the
    // same reason: there is no toast to raise on this platform yet.
    notify::register_aumid();

    // The UI owns the daemon it did not find listening.
    service::ensure_running();

    let (intents, intent_rx, wake) = intent_channel();
    let (event_tx, event_rx) = kanal::bounded(EVENT_QUEUE_CAP);
    std::thread::Builder::new()
        .name("rpc worker".to_owned())
        .spawn(move || {
            compio::runtime::Runtime::new()
                .expect("compio runtime")
                .block_on(run(intent_rx, wake, event_tx, None));
        })
        .expect("rpc thread");

    if let Err(error) = app::run(event_rx, intents) {
        tracing::error!(target: "app", "{error:?}");
    }
}
