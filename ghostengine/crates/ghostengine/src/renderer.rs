//! Backend-selectable off-screen renderer.
//!
//! [`Renderer`] executes a [`DisplayList`] on the CPU or on the GPU, chosen by
//! the caller, and hands the result back as a [`Framebuffer`]. It is the
//! simplest way to render off-screen with either backend, to compare both
//! backends on the same scene, or to switch at run time. It also works in
//! builds without the `gpu-wgpu` feature, where only the CPU backend exists.
//!
//! GhostEngine never touches the file system here. Applications that want
//! to remember the `Auto` decision pass a `GpuAccelerationCache` in
//! [`RendererConfig`] and store the one found in the renderer's report.

use std::{error::Error, fmt};

use crate::{Color, DisplayList, Framebuffer, FramebufferError};

#[cfg(feature = "gpu-wgpu")]
use crate::{
    gpu::{GpuContext, GpuOffscreenTarget, GpuRenderError, GpuRequestOptions},
    GpuAccelerationBackend, GpuAccelerationCache, GpuAccelerationReport, GpuAdapterInfo,
};

/// Backend policy requested for a [`Renderer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderBackend {
    /// Benchmark CPU and GPU at startup, selecting GPU only when it is
    /// measurably faster and passes the pixel-parity guard. Falls back to CPU.
    #[default]
    Auto,
    /// Software renderer. Never initializes the GPU.
    Cpu,
    /// Hardware renderer. Initialization failures are errors unless
    /// [`RendererConfig::cpu_fallback`] is enabled.
    Gpu,
}

/// The backend a [`Renderer`] is actually using right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveBackend {
    Cpu,
    Gpu,
}

/// Renderer configuration.
#[derive(Debug, Clone)]
pub struct RendererConfig {
    pub backend: RenderBackend,
    /// When true, a GPU failure (initialization, render error or device loss)
    /// switches to the CPU renderer instead of returning an error. Defaults
    /// to true for `Auto` and false for `Cpu`/`Gpu`, see [`Self::new`].
    pub cpu_fallback: bool,
    /// Adapter selection used by the GPU backend.
    #[cfg(feature = "gpu-wgpu")]
    pub gpu: GpuRequestOptions,
    /// Previously stored `Auto` decision, honored while the adapter, driver
    /// and benchmark version are unchanged.
    #[cfg(feature = "gpu-wgpu")]
    pub cache: Option<GpuAccelerationCache>,
}

impl RendererConfig {
    #[must_use]
    pub fn new(backend: RenderBackend) -> Self {
        Self {
            backend,
            cpu_fallback: backend == RenderBackend::Auto,
            #[cfg(feature = "gpu-wgpu")]
            gpu: GpuRequestOptions::default(),
            #[cfg(feature = "gpu-wgpu")]
            cache: None,
        }
    }

    #[must_use]
    pub fn with_cpu_fallback(mut self, enabled: bool) -> Self {
        self.cpu_fallback = enabled;
        self
    }

    #[cfg(feature = "gpu-wgpu")]
    #[must_use]
    pub fn with_gpu_options(mut self, gpu: GpuRequestOptions) -> Self {
        self.gpu = gpu;
        self
    }

    #[cfg(feature = "gpu-wgpu")]
    #[must_use]
    pub fn with_cache(mut self, cache: Option<GpuAccelerationCache>) -> Self {
        self.cache = cache;
        self
    }
}

impl Default for RendererConfig {
    fn default() -> Self {
        Self::new(RenderBackend::Auto)
    }
}

/// Errors returned by [`Renderer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RendererError {
    Framebuffer(FramebufferError),
    /// The GPU backend was requested but is not available (feature disabled,
    /// no adapter, or initialization failed). The text says why.
    GpuUnavailable(String),
    /// The GPU failed while rendering or reading back.
    Gpu(String),
}

impl fmt::Display for RendererError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Framebuffer(error) => write!(formatter, "renderer framebuffer: {error}"),
            Self::GpuUnavailable(reason) => write!(formatter, "GPU renderer unavailable: {reason}"),
            Self::Gpu(reason) => write!(formatter, "GPU renderer failed: {reason}"),
        }
    }
}

impl Error for RendererError {}

impl From<FramebufferError> for RendererError {
    fn from(value: FramebufferError) -> Self {
        Self::Framebuffer(value)
    }
}

#[cfg(feature = "gpu-wgpu")]
struct GpuState {
    target: GpuOffscreenTarget<'static>,
    context: GpuContext,
    adapter: GpuAdapterInfo,
    scratch: Vec<u8>,
}

/// Off-screen renderer with a caller-selected backend.
pub struct Renderer {
    config: RendererConfig,
    width: u32,
    height: u32,
    active: ActiveBackend,
    reason: String,
    framebuffer: Framebuffer,
    /// True when `framebuffer` holds the latest rendered image.
    framebuffer_current: bool,
    #[cfg(feature = "gpu-wgpu")]
    gpu: Option<GpuState>,
    #[cfg(feature = "gpu-wgpu")]
    report: Option<GpuAccelerationReport>,
}

impl fmt::Debug for Renderer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Renderer")
            .field("size", &(self.width, self.height))
            .field("active", &self.active)
            .field("reason", &self.reason)
            .finish()
    }
}

impl Renderer {
    /// Creates a renderer. The requested backend is resolved immediately, so
    /// a missing GPU is reported here (or recorded, with CPU fallback).
    pub fn new(width: u32, height: u32, config: RendererConfig) -> Result<Self, RendererError> {
        let framebuffer = Framebuffer::new(width, height, Color::TRANSPARENT)?;
        let mut renderer = Self {
            width,
            height,
            active: ActiveBackend::Cpu,
            reason: String::new(),
            framebuffer,
            framebuffer_current: true,
            config,
            #[cfg(feature = "gpu-wgpu")]
            gpu: None,
            #[cfg(feature = "gpu-wgpu")]
            report: None,
        };
        renderer.select(renderer.config.backend)?;
        Ok(renderer)
    }

    /// Backend in use right now (may differ from the request after a fallback).
    #[must_use]
    pub fn active_backend(&self) -> ActiveBackend {
        self.active
    }

    /// Human-readable explanation of the current backend.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Adapter in use, when the GPU backend is active.
    #[cfg(feature = "gpu-wgpu")]
    #[must_use]
    pub fn adapter(&self) -> Option<&GpuAdapterInfo> {
        self.gpu.as_ref().map(|gpu| &gpu.adapter)
    }

    /// Report of the last `Auto` decision, with per-scene timings.
    /// Build a cache entry from it with `GpuAccelerationCache::from_report`.
    #[cfg(feature = "gpu-wgpu")]
    #[must_use]
    pub fn acceleration_report(&self) -> Option<&GpuAccelerationReport> {
        self.report.as_ref()
    }

    /// Switches backend at run time. The next `render` uses the new backend.
    pub fn switch_backend(&mut self, backend: RenderBackend) -> Result<(), RendererError> {
        self.config.backend = backend;
        self.select(backend)
    }

    /// Resizes the render target. The content becomes undefined until the
    /// next `render`; begin the next display list with a clear.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), RendererError> {
        self.framebuffer
            .resize_and_clear(width, height, Color::TRANSPARENT)?;
        #[cfg(feature = "gpu-wgpu")]
        if let Some(gpu) = self.gpu.as_mut() {
            if let Err(error) = gpu.target.resize(width, height) {
                let message = error.to_string();
                if self.config.cpu_fallback {
                    self.fall_back_to_cpu(format!("GPU resize failed: {message}"));
                } else {
                    return Err(RendererError::Gpu(message));
                }
            }
        }
        self.width = width;
        self.height = height;
        self.framebuffer_current = true;
        Ok(())
    }

    /// Executes `display_list` on the active backend.
    ///
    /// If the GPU fails and `cpu_fallback` is enabled, the same list is
    /// rendered on the CPU and the renderer stays on the CPU; `reason()`
    /// says why. Record a clear first: both backends keep the previous
    /// content of the target for pixels a list does not touch.
    pub fn render(&mut self, display_list: &DisplayList) -> Result<(), RendererError> {
        #[cfg(feature = "gpu-wgpu")]
        if self.active == ActiveBackend::Gpu {
            let outcome = match self.gpu.as_mut() {
                Some(gpu) => gpu.target.render_display_list(display_list),
                None => Err(GpuRenderError::DeviceLost("GPU state released".to_owned())),
            };
            match outcome {
                Ok(()) => {
                    self.framebuffer_current = false;
                    return Ok(());
                }
                Err(error) => {
                    let message = error.to_string();
                    if !self.config.cpu_fallback {
                        return Err(RendererError::Gpu(message));
                    }
                    self.fall_back_to_cpu(format!("GPU render failed: {message}"));
                }
            }
        }
        display_list.replay(&mut self.framebuffer);
        self.framebuffer_current = true;
        Ok(())
    }

    /// Returns the latest rendered image. With the GPU backend this reads the
    /// target back (synchronously) and converts premultiplied RGBA to straight
    /// alpha `Color`; avoid it in latency-sensitive loops.
    pub fn framebuffer(&mut self) -> Result<&Framebuffer, RendererError> {
        #[cfg(feature = "gpu-wgpu")]
        if self.active == ActiveBackend::Gpu && !self.framebuffer_current {
            let gpu = self
                .gpu
                .as_mut()
                .ok_or_else(|| RendererError::Gpu("GPU state released".to_owned()))?;
            gpu.target
                .read_pixels_into(&mut gpu.scratch)
                .map_err(|error| RendererError::Gpu(error.to_string()))?;
            if gpu.scratch.len() != self.framebuffer.pixels().len() * 4 {
                return Err(RendererError::Gpu("readback size mismatch".to_owned()));
            }
            for (pixel, bytes) in self
                .framebuffer
                .pixels_mut()
                .iter_mut()
                .zip(gpu.scratch.chunks_exact(4))
            {
                *pixel = unpremultiply(bytes[0], bytes[1], bytes[2], bytes[3]);
            }
            self.framebuffer_current = true;
        }
        Ok(&self.framebuffer)
    }

    fn select(&mut self, backend: RenderBackend) -> Result<(), RendererError> {
        match backend {
            RenderBackend::Cpu => {
                self.release_gpu();
                self.active = ActiveBackend::Cpu;
                self.reason = "CPU selected by configuration".to_owned();
                Ok(())
            }
            RenderBackend::Gpu | RenderBackend::Auto => self.select_gpu(backend),
        }
    }

    #[cfg(not(feature = "gpu-wgpu"))]
    fn select_gpu(&mut self, backend: RenderBackend) -> Result<(), RendererError> {
        let reason = "GhostEngine was built without the `gpu-wgpu` feature".to_owned();
        if backend == RenderBackend::Auto || self.config.cpu_fallback {
            self.active = ActiveBackend::Cpu;
            self.reason = reason;
            Ok(())
        } else {
            Err(RendererError::GpuUnavailable(reason))
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    fn select_gpu(&mut self, backend: RenderBackend) -> Result<(), RendererError> {
        self.release_gpu();
        let context = match crate::gpu::block_on(GpuContext::request(self.config.gpu)) {
            Ok(context) => context,
            Err(error) => return self.gpu_failed(format!("{error}")),
        };
        let adapter = context.adapter_info().clone();

        if backend == RenderBackend::Auto {
            let report = crate::gpu_acceleration::decide_with_context(
                &context,
                self.config.gpu,
                self.config.cache.as_ref(),
            );
            let chosen = report.backend;
            self.reason = report.reason.clone();
            self.report = Some(report);
            if chosen == GpuAccelerationBackend::Cpu {
                self.active = ActiveBackend::Cpu;
                return Ok(());
            }
        } else {
            self.report = None;
            self.reason = "GPU selected by configuration".to_owned();
        }

        match GpuOffscreenTarget::new_owned(context.clone(), self.width, self.height) {
            Ok(target) => {
                self.gpu = Some(GpuState {
                    target,
                    context,
                    adapter,
                    scratch: Vec::new(),
                });
                self.active = ActiveBackend::Gpu;
                // A fresh GPU target starts blank; the CPU image is stale.
                self.framebuffer_current = false;
                Ok(())
            }
            Err(error) => self.gpu_failed(format!("GPU target creation failed: {error}")),
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    fn gpu_failed(&mut self, reason: String) -> Result<(), RendererError> {
        if self.config.cpu_fallback {
            self.fall_back_to_cpu(reason);
            Ok(())
        } else {
            Err(RendererError::GpuUnavailable(reason))
        }
    }

    #[cfg(feature = "gpu-wgpu")]
    fn fall_back_to_cpu(&mut self, reason: String) {
        // Keep the last image we can still read, then continue on the CPU.
        if let Some(gpu) = self.gpu.as_mut() {
            if gpu.target.read_pixels_into(&mut gpu.scratch).is_ok()
                && gpu.scratch.len() == self.framebuffer.pixels().len() * 4
            {
                for (pixel, bytes) in self
                    .framebuffer
                    .pixels_mut()
                    .iter_mut()
                    .zip(gpu.scratch.chunks_exact(4))
                {
                    *pixel = unpremultiply(bytes[0], bytes[1], bytes[2], bytes[3]);
                }
            }
        }
        self.release_gpu();
        self.active = ActiveBackend::Cpu;
        self.reason = format!("{reason}; using CPU renderer");
        self.framebuffer_current = true;
    }

    fn release_gpu(&mut self) {
        #[cfg(feature = "gpu-wgpu")]
        {
            self.gpu = None;
        }
    }
}

#[cfg(feature = "gpu-wgpu")]
impl GpuState {
    #[allow(dead_code)]
    fn context(&self) -> &GpuContext {
        &self.context
    }
}

/// Converts premultiplied RGBA8 (GPU readback) to straight-alpha `Color`.
#[cfg(feature = "gpu-wgpu")]
fn unpremultiply(r: u8, g: u8, b: u8, a: u8) -> Color {
    match a {
        0 => Color::TRANSPARENT,
        255 => Color::rgba(r, g, b, 255),
        _ => {
            let alpha = u32::from(a);
            let restore =
                |channel: u8| ((u32::from(channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            Color::rgba(restore(r), restore(g), restore(b), a)
        }
    }
}

/// Result of comparing two framebuffers pixel by pixel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FramebufferComparison {
    pub pixels: u64,
    /// Pixels where any channel (including alpha) differs at all.
    pub differing_pixels: u64,
    /// Pixels whose largest channel difference exceeds the given threshold.
    pub pixels_over_threshold: u64,
    /// Largest single-channel difference found (0..=255).
    pub max_channel_difference: u8,
    /// Mean over all pixels of the largest channel difference.
    pub mean_channel_difference: f64,
}

impl FramebufferComparison {
    /// True when every pixel is identical.
    #[must_use]
    pub fn is_identical(&self) -> bool {
        self.differing_pixels == 0
    }
}

/// Compares two framebuffers of the same size. `threshold` is the per-pixel
/// largest-channel difference above which a pixel counts in
/// `pixels_over_threshold`. Returns `None` when the sizes differ.
#[must_use]
pub fn compare_framebuffers(
    a: &Framebuffer,
    b: &Framebuffer,
    threshold: u8,
) -> Option<FramebufferComparison> {
    if a.width() != b.width() || a.height() != b.height() {
        return None;
    }
    let mut differing = 0u64;
    let mut over = 0u64;
    let mut max = 0u8;
    let mut sum = 0u64;
    for (left, right) in a.pixels().iter().zip(b.pixels()) {
        let difference = left
            .r
            .abs_diff(right.r)
            .max(left.g.abs_diff(right.g))
            .max(left.b.abs_diff(right.b))
            .max(left.a.abs_diff(right.a));
        if difference != 0 {
            differing += 1;
            sum += u64::from(difference);
            max = max.max(difference);
            if difference > threshold {
                over += 1;
            }
        }
    }
    let pixels = a.pixels().len() as u64;
    Some(FramebufferComparison {
        pixels,
        differing_pixels: differing,
        pixels_over_threshold: over,
        max_channel_difference: max,
        mean_channel_difference: if pixels == 0 {
            0.0
        } else {
            sum as f64 / pixels as f64
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Rect;

    fn scene() -> DisplayList {
        let mut list = DisplayList::new();
        list.clear_color(Color::rgb(20, 30, 50));
        list.fill_rects(
            &[Rect::new(2, 2, 20, 14), Rect::new(10, 8, 20, 14)],
            Color::rgba(220, 60, 40, 128),
        );
        list.fill_rect(Rect::new(4, 20, 24, 8), Color::rgba(40, 200, 90, 255));
        list
    }

    #[test]
    fn default_configuration_uses_auto_with_cpu_fallback() {
        let config = RendererConfig::default();
        assert_eq!(config.backend, RenderBackend::Auto);
        assert!(config.cpu_fallback);
    }

    #[test]
    fn cpu_renderer_matches_direct_replay_and_never_touches_the_gpu() {
        let list = scene();
        let mut renderer = Renderer::new(32, 32, RendererConfig::new(RenderBackend::Cpu)).unwrap();
        assert_eq!(renderer.active_backend(), ActiveBackend::Cpu);
        renderer.render(&list).unwrap();

        let mut reference = Framebuffer::new(32, 32, Color::TRANSPARENT).unwrap();
        list.replay(&mut reference);
        assert_eq!(renderer.framebuffer().unwrap(), &reference);
    }

    #[test]
    fn rejects_zero_sized_targets() {
        assert!(matches!(
            Renderer::new(0, 8, RendererConfig::new(RenderBackend::Cpu)),
            Err(RendererError::Framebuffer(_))
        ));
    }

    #[test]
    fn resize_changes_the_target_and_keeps_rendering() {
        let mut renderer = Renderer::new(16, 16, RendererConfig::new(RenderBackend::Cpu)).unwrap();
        renderer.resize(40, 24).unwrap();
        assert_eq!((renderer.width(), renderer.height()), (40, 24));
        renderer.render(&scene()).unwrap();
        let framebuffer = renderer.framebuffer().unwrap();
        assert_eq!((framebuffer.width(), framebuffer.height()), (40, 24));
        assert!(renderer.resize(0, 4).is_err());
    }

    #[test]
    fn comparison_reports_identical_different_and_mismatched_frames() {
        let a = Framebuffer::new(4, 2, Color::rgb(10, 10, 10)).unwrap();
        let mut b = a.clone();
        let same = compare_framebuffers(&a, &b, 0).unwrap();
        assert!(same.is_identical());
        assert_eq!(same.pixels, 8);

        b.pixels_mut()[0] = Color::rgb(10, 10, 60);
        b.pixels_mut()[1] = Color::rgb(12, 10, 10);
        let diff = compare_framebuffers(&a, &b, 8).unwrap();
        assert_eq!(diff.differing_pixels, 2);
        assert_eq!(diff.pixels_over_threshold, 1);
        assert_eq!(diff.max_channel_difference, 50);
        assert!((diff.mean_channel_difference - 52.0 / 8.0).abs() < 1e-9);

        let other = Framebuffer::new(2, 2, Color::BLACK).unwrap();
        assert!(compare_framebuffers(&a, &other, 0).is_none());
    }

    #[cfg(not(feature = "gpu-wgpu"))]
    #[test]
    fn gpu_request_without_the_feature_errors_or_falls_back() {
        assert!(matches!(
            Renderer::new(8, 8, RendererConfig::new(RenderBackend::Gpu)),
            Err(RendererError::GpuUnavailable(_))
        ));
        let renderer = Renderer::new(
            8,
            8,
            RendererConfig::new(RenderBackend::Gpu).with_cpu_fallback(true),
        )
        .unwrap();
        assert_eq!(renderer.active_backend(), ActiveBackend::Cpu);
    }

    #[cfg(feature = "gpu-wgpu")]
    mod gpu {
        use super::*;

        /// Returns None when no adapter exists, so the caller can skip. A skip
        /// here is NOT a GPU validation: look for the adapter in the output.
        fn gpu_renderer(width: u32, height: u32) -> Option<Renderer> {
            match Renderer::new(width, height, RendererConfig::new(RenderBackend::Gpu)) {
                Ok(renderer) => Some(renderer),
                Err(RendererError::GpuUnavailable(_)) => None,
                Err(error) => panic!("unexpected renderer error: {error}"),
            }
        }

        #[test]
        fn unpremultiply_round_trips_straight_alpha_within_one_step() {
            for alpha in [1u32, 17, 64, 128, 200, 254] {
                for value in [0u32, 1, 60, 127, 255] {
                    let premultiplied = ((value * alpha + 127) / 255) as u8;
                    let restored = unpremultiply(premultiplied, 0, 0, alpha as u8);
                    // Premultiplication loses precision at low alpha.
                    let tolerance = (255 / alpha).max(1) as u8;
                    assert!(
                        restored.r.abs_diff(value as u8) <= tolerance,
                        "alpha {alpha} value {value} restored {}",
                        restored.r
                    );
                    assert_eq!(restored.a, alpha as u8);
                }
            }
            assert_eq!(unpremultiply(9, 9, 9, 0), Color::TRANSPARENT);
            assert_eq!(unpremultiply(1, 2, 3, 255), Color::rgba(1, 2, 3, 255));
        }

        #[test]
        fn gpu_renderer_matches_cpu_renderer_on_the_same_scene() {
            let Some(mut gpu) = gpu_renderer(32, 32) else {
                return;
            };
            assert_eq!(gpu.active_backend(), ActiveBackend::Gpu);
            assert!(gpu.adapter().is_some());
            let mut cpu = Renderer::new(32, 32, RendererConfig::new(RenderBackend::Cpu)).unwrap();

            let list = scene();
            cpu.render(&list).unwrap();
            gpu.render(&list).unwrap();
            let comparison =
                compare_framebuffers(cpu.framebuffer().unwrap(), gpu.framebuffer().unwrap(), 32)
                    .unwrap();
            assert_eq!(
                comparison.pixels_over_threshold, 0,
                "CPU/GPU mismatch: {comparison:?}"
            );
            assert!(comparison.max_channel_difference <= 3, "{comparison:?}");
        }

        #[test]
        fn backends_can_be_switched_at_run_time() {
            let Some(mut renderer) = gpu_renderer(24, 24) else {
                return;
            };
            let list = scene();
            renderer.render(&list).unwrap();
            let on_gpu = renderer.framebuffer().unwrap().clone();

            renderer.switch_backend(RenderBackend::Cpu).unwrap();
            assert_eq!(renderer.active_backend(), ActiveBackend::Cpu);
            renderer.render(&list).unwrap();
            let on_cpu = renderer.framebuffer().unwrap().clone();
            let comparison = compare_framebuffers(&on_cpu, &on_gpu, 32).unwrap();
            assert_eq!(comparison.pixels_over_threshold, 0, "{comparison:?}");

            renderer.switch_backend(RenderBackend::Gpu).unwrap();
            assert_eq!(renderer.active_backend(), ActiveBackend::Gpu);
            renderer.resize(30, 20).unwrap();
            renderer.render(&list).unwrap();
            assert_eq!(renderer.framebuffer().unwrap().width(), 30);
        }

        #[test]
        fn auto_reports_its_decision_and_never_picks_a_software_adapter() {
            let mut renderer =
                Renderer::new(32, 32, RendererConfig::new(RenderBackend::Auto)).unwrap();
            assert!(!renderer.reason().is_empty());
            renderer.render(&scene()).unwrap();
            let _ = renderer.framebuffer().unwrap();
            if let Some(report) = renderer.acceleration_report() {
                let software = report
                    .adapter
                    .as_ref()
                    .is_some_and(|adapter| adapter.device_type.eq_ignore_ascii_case("cpu"));
                if software {
                    assert_eq!(renderer.active_backend(), ActiveBackend::Cpu);
                }
            }
        }
    }
}
