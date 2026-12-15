//! The presentation seam: libplacebo owns a Vulkan swapchain on ZGUI's surface.
//!
//! Everything above the chain — the ZGUI compose into a `Bgra8Unorm` texture,
//! the overlay parts and libplacebo's render call — is shared. Both platforms
//! use the same WSI chain; only the surface handle differs (Win32 `HWND` vs
//! Wayland `wl_surface`). The chain follows the surface extent exactly: WSI
//! scales a mismatched image instead of cropping it, so there is no larger
//! canvas to settle back from.

use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;

use libplacebo_sys as pl;
use zgui::platform::Surface;
use zgui::render::GpuUnavailable;
use zgui::render::RenderTarget;
use zgui::render::Renderer;
use zgui::runtime::AppError;
use zgui::surface::wgpu;
use zgui_render_wgpu::Gpu;
use zgui_render_wgpu::SharedGraphics;

use crate::decode::VideoSlot;
use crate::placebo::Placebo;
use crate::renderer::UiRenderer;
use crate::renderer::VideoRect;

#[cfg(windows)]
mod display;
mod wsi;
pub use wsi::Chain;

/// The frame a chain acquired for this presentation, and the extent of the
/// image it draws into. The overlay parts are expressed in that extent.
pub struct Acquired {
    pub frame: pl::pl_frame,
    pub width: u32,
    pub height: u32,
}

/// Builds the renderer for a window, wiring the shared parts to the platform's
/// chain. Called by `App::with_renderer`, once per window.
pub fn renderer(
    graphics: &SharedGraphics,
    gpu: &Arc<Gpu>,
    surface: &Arc<dyn Surface>,
    target: RenderTarget,
    display: &Rc<crate::settings::Display>,
    video: Arc<Mutex<std::collections::HashMap<siphon_shared::riffle::StreamKey, Arc<VideoSlot>>>>,
    video_rect: Arc<Mutex<std::collections::HashMap<u64, VideoRect>>>,
) -> Result<Box<dyn Renderer>, AppError> {
    let gpu_surface = Arc::clone(surface)
        .gpu_shared()
        .ok_or_else(|| gpu_error("the surface has no native window handle"))?;
    let width = u32::try_from(target.size.width)
        .map_err(|_| gpu_error("the target width is not positive"))?;
    let height = u32::try_from(target.size.height)
        .map_err(|_| gpu_error("the target height is not positive"))?;

    // The UI texture is always exactly the window's extent, whatever the chain
    // covers: ZGUI composes into it and libplacebo edge-extends it over the
    // rest of a larger canvas when resizing.
    let ui = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("siphon.ui"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        // COPY_SRC/COPY_DST: a rebuilt texture is seeded with the one it
        // replaces, because ZGUI only copies its damage into a supplied one.
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let placebo =
        Rc::new(Placebo::import(gpu).map_err(|error| gpu_error(format!("libplacebo: {error}")))?);
    let chain = Chain::new(gpu, &placebo, surface, &gpu_surface, width, height, display)
        .map_err(|error| gpu_error(format!("{error}")))?;
    let inner = graphics
        .renderer_supplied(target, vec![ui.clone()])
        .map_err(AppError::from)?;
    let renderer = UiRenderer::new(
        inner,
        chain,
        placebo,
        ui,
        graphics.clone(),
        Arc::clone(gpu),
        video,
        video_rect,
        target,
    )
    .map_err(|error| gpu_error(format!("{error}")))?;
    Ok(Box::new(renderer))
}

/// Every failure here means the window cannot be presented by this backend.
pub fn gpu_error(reason: impl Into<String>) -> AppError {
    AppError::GpuUnavailable(GpuUnavailable::new().rejected("presentation", reason))
}
