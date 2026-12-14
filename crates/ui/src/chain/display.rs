//! The display's HDR state, as Windows reports it through WinRT.
//!
//! `AdvancedColorInfo` carries the SDR white level and the peak luminance in
//! nits — the same quantities the old DisplayConfig/DXGI path read — and
//! `AdvancedColorInfoChanged` fires when either moves, including for the SDR
//! content brightness slider in Windows Settings. That event is the whole
//! mechanism: no polling. The subscription lives on a dedicated
//! `DispatcherQueue` thread, because WinRT events are delivered there; the
//! values are published through atomics and the surface is asked for a redraw,
//! so the next presented frame grades against them.
//!
//! Until the first event lands (and everywhere WinRT has nothing to say) the
//! defaults stand: 200 nits of SDR white, no known peak, HDR assumed — what
//! the chain presented before this module existed.

#![allow(non_snake_case, reason = "WinRT method names")]

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use tracing::warn;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Display::AdvancedColorInfo;
use windows::Graphics::Display::AdvancedColorKind;
use windows::Graphics::Display::DisplayInformation;
use windows::System::DispatcherQueue;
use windows::System::DispatcherQueueController;
use windows::System::DispatcherQueueHandler;
use windows::Win32::Foundation::HWND;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::Foundation::LRESULT;
use windows::Win32::Foundation::WPARAM;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST;
use windows::Win32::Graphics::Gdi::MonitorFromWindow;
use windows::Win32::System::WinRT::RoGetActivationFactory;
use windows::Win32::UI::Shell::DefSubclassProc;
use windows::Win32::UI::Shell::RemoveWindowSubclass;
use windows::Win32::UI::Shell::SetWindowSubclass;
use windows::Win32::UI::WindowsAndMessaging::WM_MOVE;
use windows::core::GUID;
use windows::core::HSTRING;
use windows::core::Interface as _;
use zgui::platform::Surface;

/// The SDR white level in nits, or the standing default before WinRT speaks.
#[must_use]
pub fn sdr_white() -> f32 {
    f32::from_bits(SDR_WHITE_BITS.load(Ordering::Relaxed))
}

/// The display's peak luminance in nits, or zero when it did not say.
#[must_use]
pub fn max_nits() -> f32 {
    f32::from_bits(MAX_NITS_BITS.load(Ordering::Relaxed))
}

/// Whether the display currently reports an HDR advanced colour kind.
#[must_use]
pub fn display_hdr() -> bool {
    DISPLAY_HDR.load(Ordering::Relaxed)
}

static SDR_WHITE_BITS: AtomicU32 = AtomicU32::new(200.0f32.to_bits());
static MAX_NITS_BITS: AtomicU32 = AtomicU32::new(0);
static DISPLAY_HDR: AtomicBool = AtomicBool::new(true);
/// The monitor the subscription is bound to, so events from a monitor the
/// window has left can be dropped.
static MONITOR: AtomicUsize = AtomicUsize::new(0);
/// The surface to wake when values change. One window, so one slot.
static SURFACE: Mutex<Option<Arc<dyn Surface>>> = Mutex::new(None);
static QUEUE: OnceLock<Option<DispatcherQueue>> = OnceLock::new();
static CONTROLLER: OnceLock<Option<DispatcherQueueController>> = OnceLock::new();

/// The subclass slot this module owns on the window.
const SUBCLASS_ID: usize = 0x5151;

/// Starts following the display under `hwnd`, waking `surface` on changes.
///
/// Called once when the chain is created. A failure anywhere along the way
/// (no queue, no factory, no window subclass) leaves the standing defaults in
/// place rather than failing the chain: the brightness is grading metadata,
/// not a condition for presenting at all.
pub fn watch(hwnd: usize, surface: Arc<dyn Surface>) {
    if let Ok(mut slot) = SURFACE.lock() {
        *slot = Some(surface);
    }
    let Some(queue) = queue() else {
        return;
    };
    let monitor = monitor_of(hwnd);
    MONITOR.store(monitor, Ordering::Release);
    subscribe(queue, monitor);

    let window = HWND(hwnd as *mut c_void);
    // SAFETY: `hwnd` is the live ZGUI window and `monitor_proc` is a plain
    // `extern "system"` fn; the id is unique to this module.
    let installed = unsafe { SetWindowSubclass(window, Some(monitor_proc), SUBCLASS_ID, 0) };
    if !installed.as_bool() {
        warn!(target: "ui", "display: could not subclass the window for monitor moves");
    }
}

/// Stops following `hwnd`. Called when its chain is dropped.
pub fn unwatch(hwnd: usize) {
    let window = HWND(hwnd as *mut c_void);
    // SAFETY: `hwnd` is the window `watch` subclassed, with the same id.
    let _ = unsafe { RemoveWindowSubclass(window, Some(monitor_proc), SUBCLASS_ID) };
    if let Ok(mut slot) = SURFACE.lock() {
        *slot = None;
    }
}

/// The dispatcher queue events are delivered on, created once. The controller
/// is kept for the life of the process: dropping it would stop the queue.
fn queue() -> Option<&'static DispatcherQueue> {
    QUEUE
        .get_or_init(
            || match DispatcherQueueController::CreateOnDedicatedThread() {
                Ok(controller) => {
                    let queue = controller.DispatcherQueue().ok();
                    let _ = CONTROLLER.set(Some(controller));
                    queue
                }
                Err(error) => {
                    warn!(target: "ui", "display: no dispatcher queue: {error}");
                    None
                }
            },
        )
        .as_ref()
}

fn monitor_of(hwnd: usize) -> usize {
    // SAFETY: `hwnd` is a live window handle.
    unsafe { MonitorFromWindow(HWND(hwnd as *mut c_void), MONITOR_DEFAULTTONEAREST).0 as usize }
}

/// Re-reads the display state when the window moves to a different monitor.
unsafe extern "system" fn monitor_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == WM_MOVE {
        let monitor = monitor_of(hwnd.0 as usize);
        if monitor != 0
            && MONITOR.swap(monitor, Ordering::AcqRel) != monitor
            && let Some(queue) = QUEUE.get().and_then(Option::as_ref)
        {
            subscribe(queue, monitor);
        }
    }
    // SAFETY: chained to the next procedure in the subclass chain, which owns
    // the window and the rest of its messages.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

/// Enqueues a (re)subscription for `monitor` on the dispatcher thread.
fn subscribe(queue: &DispatcherQueue, monitor: usize) {
    let handler = DispatcherQueueHandler::new(move || {
        subscribe_inner(monitor);
        Ok(())
    });
    if let Err(error) = queue.TryEnqueue(&handler) {
        warn!(target: "ui", "display: could not enqueue subscription: {error}");
    }
}

thread_local! {
    /// The live subscription, touched only on the dispatcher thread:
    /// the `DisplayInformation` it is bound to and its event token.
    static SUB: RefCell<Option<(DisplayInformation, i64)>> = const { RefCell::new(None) };
}

fn subscribe_inner(monitor: usize) {
    SUB.with(|slot| {
        if let Some((old, token)) = slot.borrow_mut().take() {
            let _ = old.RemoveAdvancedColorInfoChanged(token);
        }
    });
    // SAFETY: the class name is a static literal; the returned factory is
    // owned and used only here, on the dispatcher thread.
    let factory: IDisplayInformationStaticsInterop = match unsafe {
        RoGetActivationFactory(&HSTRING::from(
            "Windows.Graphics.Display.DisplayInformation",
        ))
    } {
        Ok(factory) => factory,
        Err(error) => {
            warn!(target: "ui", "display: no DisplayInformation factory: {error}");
            return;
        }
    };
    let mut raw: *mut c_void = std::ptr::null_mut();
    // SAFETY: `raw` names a live out-pointer; the factory is the
    // DisplayInformation statics, whose interop slot 7 is GetForMonitor.
    let result = unsafe {
        factory
            .GetForMonitor(
                HMONITOR(monitor as *mut c_void),
                &DisplayInformation::IID,
                &mut raw,
            )
            .ok()
    };
    if let Err(error) = result {
        warn!(target: "ui", "display: GetForMonitor failed: {error}");
        return;
    }
    // SAFETY: GetForMonitor handed back an owned DisplayInformation.
    let info_source = unsafe { DisplayInformation::from_raw(raw) };
    if let Ok(info) = info_source.GetAdvancedColorInfo() {
        publish(&info);
    }
    let handler = TypedEventHandler::<DisplayInformation, windows::core::IInspectable>::new(
        move |sender, _| {
            // A stale subscription from the monitor we just left can still
            // raise an event; drop it.
            if MONITOR.load(Ordering::Acquire) != monitor {
                return Ok(());
            }
            if let Some(sender) = sender.as_ref()
                && let Ok(info) = sender.GetAdvancedColorInfo()
            {
                publish(&info);
            }
            Ok(())
        },
    );
    match info_source.AdvancedColorInfoChanged(&handler) {
        Ok(token) => SUB.with(|slot| *slot.borrow_mut() = Some((info_source, token))),
        Err(error) => warn!(target: "ui", "display: AdvancedColorInfoChanged failed: {error}"),
    }
}

/// Stores one report from WinRT and asks the surface for a frame, so the new
/// values grade the next presented frame instead of waiting for damage.
fn publish(info: &AdvancedColorInfo) {
    let white = info
        .SdrWhiteLevelInNits()
        .unwrap_or_else(|_| sdr_white())
        .max(1.0);
    let peak = info.MaxLuminanceInNits().unwrap_or(white).max(white);
    let hdr = matches!(
        info.CurrentAdvancedColorKind(),
        Ok(AdvancedColorKind::HighDynamicRange)
    );
    let (old_white, old_peak, old_hdr) = (sdr_white(), max_nits(), display_hdr());
    SDR_WHITE_BITS.store(white.to_bits(), Ordering::Relaxed);
    MAX_NITS_BITS.store(peak.to_bits(), Ordering::Relaxed);
    DISPLAY_HDR.store(hdr, Ordering::Relaxed);
    if (white - old_white).abs() > 0.5 || (peak - old_peak).abs() > 0.5 || hdr != old_hdr {
        tracing::info!(
            target: "ui",
            "display: SDR white {white:.0} nits, peak {peak:.0} nits, HDR {hdr}"
        );
    }
    let surface = SURFACE.lock().ok().and_then(|slot| slot.clone());
    if let Some(surface) = surface {
        surface.request_redraw();
    }
}

/// `IDisplayInformationStaticsInterop`, so `GetForMonitor` lands on slot 7:
/// the generated bindings expose `GetForWindow` only. The vtable is the
/// documented interop layout of the DisplayInformation statics.
#[windows::core::interface("7449121C-382B-4705-8DA7-A795BA482013")]
unsafe trait IDisplayInformationStaticsInterop: windows::core::IUnknown {
    fn GetIids(&self, iid_count: *mut u32, iids: *mut *mut GUID) -> windows::core::HRESULT;
    fn GetRuntimeClassName(&self, class_name: *mut *mut c_void) -> windows::core::HRESULT;
    fn GetTrustLevel(&self, trust_level: *mut i32) -> windows::core::HRESULT;
    fn GetForWindow(
        &self,
        window: HWND,
        riid: *const GUID,
        display_info: *mut *mut c_void,
    ) -> windows::core::HRESULT;
    fn GetForMonitor(
        &self,
        monitor: HMONITOR,
        riid: *const GUID,
        display_info: *mut *mut c_void,
    ) -> windows::core::HRESULT;
}
