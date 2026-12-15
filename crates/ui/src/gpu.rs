//! The one Vulkan device the UI, libplacebo and FFmpeg share.
//!
//! wgpu creates it, because wgpu cannot adopt an externally created device.
//! The hal callback adds what wgpu never asks for:
//!
//! * the Vulkan 1.2 features libplacebo requires (`hostQueryReset`,
//!   `timelineSemaphore`);
//! * the dmabuf import extensions (`VK_EXT_external_memory_dma_buf`,
//!   `VK_EXT_image_drm_format_modifier`) VA-API frames reach libplacebo
//!   through (`notes/video-decode.md`). They can only be enabled at device
//!   creation, so whether to enable them is decided here, from what the
//!   driver advertises, and reported back: a device without them can
//!   present the UI but cannot import a decoded frame.

#![allow(dead_code)]
use std::ffi::CStr;
use std::sync::Arc;

use ash::vk;
use eros::Context as _;
use zgui::surface::wgpu;
use zgui_render_wgpu::Gpu;

/// The device extensions libplacebo needs to import a VA-API surface as a
/// dmabuf: the memory import itself, and the format-modifier list it uses
/// to describe the surface's tiling. Both or neither — one without the
/// other does not make `PL_HANDLE_DMA_BUF` appear.
const DMA_BUF_EXTENSIONS: [&CStr; 2] = [
    c"VK_EXT_external_memory_dma_buf",
    c"VK_EXT_image_drm_format_modifier",
];

/// Whether this device can import dmabuf-backed images (decoded frames),
/// per extension, so a failure names the missing half.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmabufImport {
    pub external_memory_dma_buf: bool,
    pub image_drm_format_modifier: bool,
}

impl DmabufImport {
    /// Both halves present: libplacebo will advertise dmabuf import.
    #[must_use]
    pub const fn supported(self) -> bool {
        self.external_memory_dma_buf && self.image_drm_format_modifier
    }
}

/// Creates the shared device, enabling the dmabuf import extensions the
/// driver advertises and reporting which of them it had.
pub fn create() -> eros::Result<(Arc<Gpu>, DmabufImport)> {
    let mut instance_descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    instance_descriptor.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(instance_descriptor);
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
        apply_limit_buckets: false,
    }))
    .context("no Vulkan adapter")?;

    let descriptor = wgpu::DeviceDescriptor {
        label: Some("video.device"),
        required_features: wgpu::Features::empty(),
        required_limits: adapter.limits(),
        // `Performance`, the default, has gpu-allocator carve 128 MiB device
        // and 64 MiB host blocks for a UI whose resources are megabytes: the
        // same window commits 418 MB with it and 228 MB with blocks of this
        // size, and holds 363 MB of VRAM instead of 474 MB.
        memory_hints: wgpu::MemoryHints::Manual {
            suballocated_device_memory_block_size: 4 * 1024 * 1024..8 * 1024 * 1024,
        },
        ..Default::default()
    };

    let (device, queue, imported) = {
        // SAFETY: `as_hal` requires the resource behind the guard not to be
        // destroyed while borrowed. Nothing here destroys it.
        let hal_adapter = unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }
            .context("the adapter is not Vulkan")?;
        let imported = dmabuf_support(&hal_adapter);
        let mut extensions: Vec<&'static CStr> = Vec::new();
        if imported.external_memory_dma_buf {
            extensions.push(DMA_BUF_EXTENSIONS[0]);
        }
        if imported.image_drm_format_modifier {
            extensions.push(DMA_BUF_EXTENSIONS[1]);
        }

        let callback: Box<wgpu::hal::vulkan::CreateDeviceCallback<'_>> = Box::new(move |args| {
            // The p_next chain points into this after the callback returns,
            // so it has to outlive the device creation call. One tiny leak
            // per device is cheaper than a vendored wgpu-hal.
            let features: &'static mut vk::PhysicalDeviceVulkan12Features<'static> =
                Box::leak(Box::new(
                    vk::PhysicalDeviceVulkan12Features::default()
                        .host_query_reset(true)
                        .timeline_semaphore(true),
                ));
            let info = std::mem::take(args.create_info);
            *args.create_info = info.push_next(features);

            args.extensions.extend_from_slice(&extensions);
        });

        // SAFETY: the callback only enables features and extensions the
        // physical device advertises, and leaves every other create-info field
        // as wgpu built it.
        let opened = unsafe {
            hal_adapter.open_with_callback(
                descriptor.required_features,
                &descriptor.required_limits,
                &descriptor.memory_hints,
                Some(callback),
            )
        }
        .context("open Vulkan device with libplacebo and dmabuf import")?;
        // SAFETY: `opened` came from this adapter immediately above, and the
        // descriptor states the features and limits it was created with.
        let (device, queue) = unsafe { adapter.create_device_from_hal(opened, &descriptor) }
            .context("adopt the hal device")?;
        (device, queue, imported)
    };

    Ok((
        Gpu::from_existing(instance, adapter, device, queue),
        imported,
    ))
}

/// Which of the dmabuf import extensions the physical device advertises.
fn dmabuf_support(adapter: &wgpu::hal::vulkan::Adapter) -> DmabufImport {
    let instance = adapter.shared_instance().raw_instance();
    let physical = adapter.raw_physical_device();

    // SAFETY: `physical` belongs to `instance`, and both outlive the calls.
    let advertised = unsafe { instance.enumerate_device_extension_properties(physical) };
    let Ok(advertised) = advertised else {
        return DmabufImport {
            external_memory_dma_buf: false,
            image_drm_format_modifier: false,
        };
    };
    let has = |name: &CStr| {
        advertised.iter().any(|extension| {
            // SAFETY: `extension_name` is a NUL-terminated 256-byte array.
            (unsafe { CStr::from_ptr(extension.extension_name.as_ptr()) }) == name
        })
    };
    DmabufImport {
        external_memory_dma_buf: has(DMA_BUF_EXTENSIONS[0]),
        image_drm_format_modifier: has(DMA_BUF_EXTENSIONS[1]),
    }
}
