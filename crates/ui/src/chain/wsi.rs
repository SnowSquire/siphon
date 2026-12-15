//! The Vulkan WSI chain: libplacebo owns a `VkSwapchainKHR` on ZGUI's surface.
//!
//! Both platforms use the same chain. The surface handle differs — Wayland
//! gives us a `wl_surface`, Win32 an `HWND` — but everything after that is the
//! same Vulkan instance, the same libplacebo swapchain and the same mailbox
//! present. The interface is drawn once into the acquired image; there is no
//! cross-API copy and no driver layering to synchronize with.

#![expect(
    clippy::unused_self,
    clippy::needless_pass_by_ref_mut,
    reason = "the chain interface is shared by both surface backends"
)]

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use ash::khr;
use ash::vk;
use ash::vk::Handle as _;
use eros::Context as _;
use libplacebo_sys as pl;
use raw_window_handle::HasDisplayHandle as _;
use raw_window_handle::HasWindowHandle as _;
use raw_window_handle::RawDisplayHandle;
use raw_window_handle::RawWindowHandle;
use tracing::info;
use tracing::warn;
use zgui::geom::Device;
use zgui::geom::Size;
use zgui::platform::GpuSurface;
use zgui::platform::Surface;
use zgui::surface::wgpu;
use zgui_render_wgpu::Gpu;

use super::Acquired;
use crate::placebo::Placebo;

/// The swapchain libplacebo presents with, and the handles it needs to live.
pub struct Chain {
    /// Keeps libvulkan loaded for the extension function pointers below.
    _entry: ash::Entry,
    surface: Arc<dyn Surface>,
    swapchain: pl::pl_swapchain,
    vk_surface: vk::SurfaceKHR,
    surface_ext: khr::surface::Instance,
    width: u32,
    height: u32,
    /// Whether the swapchain was last hinted for HDR; compared against the
    /// live setting in `apply_display` so a toggle recreates it in place.
    hdr: bool,
    /// The display settings, re-read per frame so an HDR change is followed
    /// without the renderer knowing settings exist.
    display: Rc<crate::settings::Display>,
    /// The Win32 window the display subscription is subclassed on; zero on
    /// other platforms, where there is no subscription to remove.
    #[cfg_attr(
        not(windows),
        expect(dead_code, reason = "the field exists only for Drop on Windows")
    )]
    hwnd: usize,
    /// The present sequence: unavailable, ready to acquire, or one frame
    /// acquired and awaiting submit.
    phase: Cell<PresentPhase>,
    /// The last swapchain surface colorspace this chain logged, so a
    /// recreation (or a format the driver swaps under us) is visible in
    /// the log exactly once instead of per frame.
    space_note: Cell<Option<String>>,
}

/// The present lifecycle of one swapchain.
///
/// `Ready -> Acquired -> Ready` is one frame. Keeping it as a value makes
/// `submit` without `acquire` (and a double acquire) a checked transition
/// rather than an implicit assumption about call order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentPhase {
    Ready,
    Acquired,
}

impl PresentPhase {
    /// `Ready -> Acquired`. False when there is nothing to acquire.
    const fn acquire(&mut self) -> bool {
        if matches!(self, Self::Ready) {
            *self = Self::Acquired;
            true
        } else {
            false
        }
    }

    /// `Acquired -> Ready`. False when no frame was acquired.
    const fn release(&mut self) -> bool {
        if matches!(self, Self::Acquired) {
            *self = Self::Ready;
            true
        } else {
            false
        }
    }
}

/// Hints the swapchain for an HDR (PQ / BT.2020) surface format.
fn hint_hdr(swapchain: pl::pl_swapchain) {
    let colorspace = pl::pl_color_space {
        primaries: pl::pl_color_primaries::PL_COLOR_PRIM_BT_2020,
        transfer: pl::pl_color_transfer::PL_COLOR_TRC_PQ,
        ..Default::default()
    };
    // SAFETY: the swapchain is live and the color space is a local.
    unsafe { pl::pl_swapchain_colorspace_hint(swapchain, &colorspace) };
}

/// Hints the swapchain back for an SDR (sRGB / BT.709) surface format.
fn hint_sdr(swapchain: pl::pl_swapchain) {
    let colorspace = pl::pl_color_space {
        primaries: pl::pl_color_primaries::PL_COLOR_PRIM_BT_709,
        transfer: pl::pl_color_transfer::PL_COLOR_TRC_SRGB,
        ..Default::default()
    };
    // SAFETY: the swapchain is live and the color space is a local.
    unsafe { pl::pl_swapchain_colorspace_hint(swapchain, &colorspace) };
}

impl Chain {
    pub fn new(
        gpu: &Arc<Gpu>,
        placebo: &Placebo,
        surface: &Arc<dyn Surface>,
        gpu_surface: &Arc<dyn GpuSurface>,
        width: u32,
        height: u32,
        display: &Rc<crate::settings::Display>,
    ) -> eros::Result<Self> {
        // SAFETY: `ash::Entry::load` only resolves the Vulkan loader's symbols;
        // the resulting entry is owned by the chain and outlives every use.
        let entry = unsafe { ash::Entry::load() }.context("load the Vulkan loader")?;
        // SAFETY: `as_hal` only asks that the adapter stay alive while borrowed.
        let hal_adapter = unsafe { gpu.adapter().as_hal::<wgpu::hal::api::Vulkan>() }
            .context("the UI device is not Vulkan")?;
        let instance = hal_adapter.shared_instance().raw_instance();
        let physical = hal_adapter.raw_physical_device();

        let raw_display = gpu_surface
            .display_handle()
            .map_err(|error| eros::error!("display handle: {error}"))?;
        let window = gpu_surface
            .window_handle()
            .map_err(|error| eros::error!("window handle: {error}"))?;
        let surface_ext = khr::surface::Instance::new(&entry, instance);
        // The Win32 handle, kept for the display subscription below; the
        // Wayland side has no display to follow.
        let mut hwnd_raw = 0usize;
        let vk_surface = match (raw_display.as_raw(), window.as_raw()) {
            (RawDisplayHandle::Wayland(raw), RawWindowHandle::Wayland(window)) => {
                let wayland_ext = khr::wayland_surface::Instance::new(&entry, instance);
                let create = vk::WaylandSurfaceCreateInfoKHR::default()
                    .display(raw.display.as_ptr())
                    .surface(window.surface.as_ptr());
                // SAFETY: both pointers belong to the live ZGUI surface and the
                // instance is wgpu's, which enables VK_KHR_wayland_surface.
                unsafe { wayland_ext.create_wayland_surface(&create, None) }
                    .context("vkCreateWaylandSurfaceKHR")?
            }
            (RawDisplayHandle::Windows(_), RawWindowHandle::Win32(window)) => {
                let win32_ext = khr::win32_surface::Instance::new(&entry, instance);
                let hwnd = window.hwnd.get();
                hwnd_raw = hwnd as usize;
                let hinstance = window.hinstance.map_or_else(
                    || {
                        #[cfg(windows)]
                        {
                            use std::ffi::c_void;

                            use windows::Win32::Foundation::HWND;
                            use windows::Win32::UI::WindowsAndMessaging::GWLP_HINSTANCE;
                            use windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW;
                            // SAFETY: `hwnd` is the live window ZGUI handed us.
                            unsafe { GetWindowLongPtrW(HWND(hwnd as *mut c_void), GWLP_HINSTANCE) }
                        }
                        #[cfg(not(windows))]
                        unreachable!("a Win32 handle cannot be used on another platform")
                    },
                    std::num::NonZeroIsize::get,
                );
                let create = vk::Win32SurfaceCreateInfoKHR::default()
                    .hinstance(hinstance)
                    .hwnd(hwnd);
                // SAFETY: the handles belong to the live ZGUI window and wgpu
                // enables VK_KHR_win32_surface on every Windows instance.
                unsafe { win32_ext.create_win32_surface(&create, None) }
                    .context("vkCreateWin32SurfaceKHR")?
            }
            other => return Err(eros::error!("unsupported WSI surface: {other:?}")),
        };

        // SAFETY: the physical device and the surface just created are live.
        let modes =
            unsafe { surface_ext.get_physical_device_surface_present_modes(physical, vk_surface) }
                .context("vkGetPhysicalDeviceSurfacePresentModesKHR")?;
        // Mailbox is latest-frame-wins with no queue and no tearing, which is
        // the latency behaviour the old DXGI flip path was trying to buy.
        let present_mode = [
            vk::PresentModeKHR::MAILBOX,
            vk::PresentModeKHR::FIFO_RELAXED,
            vk::PresentModeKHR::FIFO,
        ]
        .into_iter()
        .find(|mode| modes.contains(mode))
        .unwrap_or(vk::PresentModeKHR::FIFO);
        if present_mode != vk::PresentModeKHR::MAILBOX {
            warn!(target: "ui", "WSI: mailbox unavailable; presenting in {present_mode:?} mode");
        }

        let params = pl::pl_vulkan_swapchain_params {
            surface: vk_surface.as_raw() as usize as *mut pl::VkSurfaceKHR_T,
            // SAFETY: `VkPresentModeKHR` is the same Vulkan enum in both bindings.
            present_mode: unsafe {
                std::mem::transmute::<i32, pl::VkPresentModeKHR>(present_mode.as_raw())
            },
            // Two frames in flight: libplacebo asks for `depth + 1` images, so
            // there is one displayed, one in the mailbox and one being drawn.
            swapchain_depth: 2,
            allow_suboptimal: true,
            ..Default::default()
        };
        // SAFETY: the surface was created on this instance and libplacebo owns
        // the imported device, which has VK_KHR_swapchain enabled by wgpu.
        let swapchain = unsafe { pl::pl_vulkan_create_swapchain(placebo.vulkan(), &params) };
        if swapchain.is_null() {
            // SAFETY: the surface was made above and is destroyed exactly once.
            unsafe { surface_ext.destroy_surface(vk_surface, None) };
            return Err(eros::error!(
                "libplacebo refused to create the WSI swapchain"
            ));
        }

        // HDR is a surface-format hint: libplacebo picks a PQ/BT.2020 format
        // when the display advertises one and stays SDR when it does not.
        let hdr = cfg!(windows) && display.present().hdr != siphon_shared::settings::HdrMode::Off;
        if hdr {
            hint_hdr(swapchain);
        }

        // Follow the display's SDR white and peak from here on; the values
        // begin at the standing defaults until WinRT answers.
        #[cfg(windows)]
        if hwnd_raw != 0 {
            super::display::watch(hwnd_raw, Arc::clone(surface));
        }

        let mut this = Self {
            _entry: entry,
            surface: Arc::clone(surface),
            swapchain,
            vk_surface,
            surface_ext,
            width,
            height,
            hdr,
            display: Rc::clone(display),
            hwnd: hwnd_raw,
            phase: Cell::new(PresentPhase::Ready),
            space_note: Cell::new(None),
        };
        this.resize(width, height);
        Ok(this)
    }

    /// The SDR white point in nits: live from the display on Windows (see
    /// `display`), the standing 200 nits everywhere else.
    #[allow(
        clippy::missing_const_for_fn,
        reason = "const only where the Windows branch is compiled out"
    )]
    pub fn sdr_white(&self) -> f32 {
        #[cfg(windows)]
        {
            super::display::sdr_white()
        }
        #[cfg(not(windows))]
        {
            200.0
        }
    }

    /// Whether this presentation is HDR: the surface was created for it and,
    /// on Windows, the display still reports an HDR advanced colour kind.
    #[allow(
        clippy::missing_const_for_fn,
        reason = "const only where the Windows branch is compiled out"
    )]
    pub fn hdr(&self) -> bool {
        #[cfg(windows)]
        {
            self.hdr && super::display::display_hdr()
        }
        #[cfg(not(windows))]
        {
            self.hdr
        }
    }

    /// The display's peak luminance in nits, or zero when it did not say.
    /// Windows reports it through WinRT (`display`); other platforms have no
    /// source, and libplacebo can still infer it from the surface's HDR
    /// metadata when it has any.
    #[allow(
        clippy::missing_const_for_fn,
        reason = "const only where the Windows branch is compiled out"
    )]
    pub fn peak(&self) -> f32 {
        #[cfg(windows)]
        {
            super::display::max_nits()
        }
        #[cfg(not(windows))]
        {
            0.0
        }
    }

    /// Presentation is paced by the Vulkan mailbox, not by ZGUI's surface
    /// callbacks. Do not call `Surface::present_now()` here: besides answering
    /// whether a callback is owed, it marks the frame as held in ZGUI's pacer,
    /// which only a renderer that finishes held frames can release.
    pub const fn request_frame(&self) {}

    /// Follows the HDR setting: when it flips, the swapchain is re-hinted
    /// and resized, which makes libplacebo recreate the underlying
    /// `VkSwapchainKHR` with the new surface format now — without this the
    /// creation-time format stuck until the window was restarted. Called
    /// before a frame is acquired, so no frame is in flight across it.
    pub fn apply_display(&mut self) {
        let want =
            cfg!(windows) && self.display.present().hdr != siphon_shared::settings::HdrMode::Off;
        if want == self.hdr {
            return;
        }
        self.hdr = want;
        if want {
            hint_hdr(self.swapchain);
        } else {
            hint_sdr(self.swapchain);
        }
        // The hint only marks the swapchain for recreation when the picked
        // format actually changes; resizing at the same extent is what
        // performs it (and is a no-op when the format stayed the same).
        self.resize(self.width, self.height);
        info!(
            target: "ui",
            "display: HDR hint {} (sdrWhite {:.0} nits, peak {:.0} nits)",
            if want { "on" } else { "off" },
            self.sdr_white(),
            self.peak()
        );
    }

    pub const fn wait_for_frame(&self, _timeout_ms: u32) -> bool {
        true
    }

    /// Declares the window extent before the swapchain has followed a resize.
    pub fn declare(&self, width: u32, height: u32, scale: f32) {
        self.surface.pre_present_frame(
            Size::<i32, Device>::new(width as i32, height as i32),
            f64::from(scale),
        );
    }

    pub fn configure(&mut self, ui: (u32, u32)) -> (u32, u32) {
        if (self.width, self.height) != ui {
            self.resize(ui.0, ui.1);
        }
        (self.width, self.height)
    }

    pub const fn settle(&mut self, _ui: (u32, u32)) {}

    pub fn resize(&mut self, width: u32, height: u32) -> bool {
        let mut width = i32::try_from(width.max(1)).unwrap_or(i32::MAX);
        let mut height = i32::try_from(height.max(1)).unwrap_or(i32::MAX);
        // SAFETY: the swapchain is live; libplacebo writes back the extent it
        // actually created, which can differ from the request by surface caps.
        if !unsafe { pl::pl_swapchain_resize(self.swapchain, &mut width, &mut height) } {
            warn!(target: "ui", "WSI: swapchain resize failed");
            return false;
        }
        self.width = u32::try_from(width).unwrap_or(1);
        self.height = u32::try_from(height).unwrap_or(1);
        true
    }

    pub fn begin(&self, _ui: (u32, u32)) -> Option<Acquired> {
        let mut phase = self.phase.get();
        if !phase.acquire() {
            return None;
        }
        self.phase.set(phase);
        let mut sc_frame = pl::pl_swapchain_frame::default();
        // SAFETY: the swapchain is live and the out-parameter is a local.
        if !unsafe { pl::pl_swapchain_start_frame(self.swapchain, &mut sc_frame) } {
            let mut phase = self.phase.get();
            phase.release();
            self.phase.set(phase);
            return None;
        }
        // Log the container the driver actually picked for this
        // swapchain, once per change: the colors here are the difference
        // between the SDR container grading like Windows G22 (piecewise
        // sRGB) and it grading like something else entirely.
        let space = sc_frame.color_space;
        // SAFETY: `sc_frame.fbo` is the live image just acquired.
        let format = unsafe { (*sc_frame.fbo).params.format };
        let note = format!(
            "format {format:?} primaries {:?} transfer {:?} max_luma {:.0} max_cll {:.0}",
            space.primaries, space.transfer, space.hdr.max_luma, space.hdr.max_cll
        );
        if self.space_note.take().as_ref() != Some(&note) {
            info!(target: "ui", "swapchain surface: {note}");
        }
        self.space_note.set(Some(note));
        let mut frame = pl::pl_frame::default();
        // SAFETY: `sc_frame` describes a live image from this swapchain, and
        // the frame borrows only its color metadata and texture handle.
        unsafe { pl::pl_frame_from_swapchain(&mut frame, &sc_frame) };
        Some(Acquired {
            frame,
            width: self.width,
            height: self.height,
        })
    }

    pub fn end(&self, width: u32, height: u32, scale: f64) -> bool {
        let mut phase = self.phase.get();
        if !phase.release() {
            warn!(target: "ui", "WSI: submit with no acquired frame");
            return false;
        }
        self.phase.set(phase);
        // SAFETY: a frame was acquired and rendered before this call.
        if !unsafe { pl::pl_swapchain_submit_frame(self.swapchain) } {
            warn!(target: "ui", "WSI: swapchain submit failed");
            return false;
        }
        self.surface
            .pre_present_frame(Size::<i32, Device>::new(width as i32, height as i32), scale);
        // SAFETY: the submitted image is the one acquired by `begin`.
        unsafe { pl::pl_swapchain_swap_buffers(self.swapchain) };
        true
    }

    pub fn present_failed(&self) {
        self.phase.set(PresentPhase::Ready);
        warn!(target: "ui", "WSI: present failed");
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.hwnd != 0 {
            super::display::unwatch(self.hwnd);
        }
        // SAFETY: the swapchain, instance and surface all came from the calls
        // above and are destroyed once, in reverse order of creation.
        unsafe {
            pl::pl_swapchain_destroy(&raw mut self.swapchain);
            self.surface_ext.destroy_surface(self.vk_surface, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PresentPhase;

    #[test]
    fn the_present_phase_moves_one_frame_at_a_time() {
        let mut phase = PresentPhase::Ready;
        assert!(phase.acquire());
        assert_eq!(phase, PresentPhase::Acquired);
        assert!(!phase.acquire(), "no second acquire before submit");
        assert!(phase.release());
        assert_eq!(phase, PresentPhase::Ready);
        assert!(!phase.release(), "nothing was acquired");
    }
}
