//! Optional WGPU initialization for GhostEngine's hardware-accelerated renderer.
//!
//! This module deliberately exposes GhostEngine-owned configuration and
//! adapter metadata rather than WGPU types. WGPU remains an implementation
//! detail of the GPU backend.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Minimal single-future executor so GPU initialization works without an
/// async runtime dependency.
pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread::{self, Thread};

    struct ThreadWaker(Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => thread::park(),
        }
    }
}

#[cfg(feature = "native-window")]
mod surface;
#[cfg(feature = "native-window")]
pub use surface::{GpuPresentError, GpuPresentStatus, GpuSurfaceTarget};

static NEXT_COMPUTE_BUFFER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_GPU_CONTEXT_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_GPU_TARGET_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_GPU_PREPARED_FRAME_ID: AtomicU64 = AtomicU64::new(1);

const TEXTURE_VERTEX_STRIDE: u64 = 80;
const INITIAL_TEXTURE_VERTEX_CAPACITY: u64 = 9 * 6 * TEXTURE_VERTEX_STRIDE;

/// Preference used when selecting a compatible graphics adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuPowerPreference {
    /// Prefer a high-performance adapter, typically a discrete GPU.
    #[default]
    HighPerformance,
    /// Prefer an adapter with lower power consumption, typically an integrated GPU.
    LowPower,
}

/// Options used to initialize the GPU backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GpuRequestOptions {
    /// Adapter selection preference.
    pub power_preference: GpuPowerPreference,
    /// Whether to request a software/fallback adapter instead of a hardware adapter.
    pub force_fallback_adapter: bool,
}

/// Basic adapter information that does not expose WGPU types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAdapterInfo {
    pub name: String,
    pub vendor: u32,
    pub device: u32,
    pub device_type: String,
    pub driver: String,
    pub driver_info: String,
    pub backend: String,
}

impl From<wgpu::AdapterInfo> for GpuAdapterInfo {
    fn from(info: wgpu::AdapterInfo) -> Self {
        Self {
            name: info.name,
            vendor: info.vendor,
            device: info.device,
            device_type: format!("{:?}", info.device_type),
            driver: info.driver,
            driver_info: info.driver_info,
            backend: format!("{:?}", info.backend),
        }
    }
}

/// Errors that can occur while initializing the GPU backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuInitError {
    AdapterUnavailable(String),
    DeviceRequestFailed(String),
    SurfaceCreation(String),
}

impl fmt::Display for GpuInitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AdapterUnavailable(reason) => {
                write!(
                    formatter,
                    "no compatible GPU adapter is available: {reason}"
                )
            }
            Self::DeviceRequestFailed(reason) => {
                write!(formatter, "could not create the GPU device: {reason}")
            }
            Self::SurfaceCreation(reason) => {
                write!(
                    formatter,
                    "could not create a compatible GPU surface: {reason}"
                )
            }
        }
    }
}

impl std::error::Error for GpuInitError {}

/// Observable health state of a WGPU device.
///
/// A lost device cannot be reused. Applications should stop submitting work,
/// recreate the context and rebuild resources from their CPU-side sources.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GpuDeviceStatus {
    /// Whether WGPU has reported that the device was lost.
    pub is_lost: bool,
    /// Driver/backend-provided reason when device loss has been reported.
    pub loss_reason: Option<String>,
    /// Most recent WGPU error that was not captured by an explicit error scope.
    pub last_uncaptured_error: Option<String>,
}

fn gpu_device_loss_reason(status: &GpuDeviceStatus) -> Option<String> {
    status.is_lost.then(|| {
        status
            .loss_reason
            .clone()
            .unwrap_or_else(|| "the GPU device was lost".to_owned())
    })
}

fn take_uncaptured_error(status: &Mutex<GpuDeviceStatus>) -> Option<String> {
    status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .last_uncaptured_error
        .take()
}

/// Initialized WGPU context owned by GhostEngine.
///
/// The context establishes communication with an adapter and owns its device
/// and queue. GPU resources and pipelines are created from this context;
/// DisplayList rendering currently supports a defined subset of 2D commands.
#[derive(Clone)]
pub struct GpuContext {
    id: u64,
    // Keep the instance and adapter alive for the lifetime of the context.
    _instance: wgpu::Instance,
    _adapter: wgpu::Adapter,
    _device: wgpu::Device,
    _queue: wgpu::Queue,
    adapter_info: GpuAdapterInfo,
    device_status: Arc<Mutex<GpuDeviceStatus>>,
    /// True when the device was created with timestamp queries usable
    /// between arbitrary commands of a command encoder.
    timestamp_queries: bool,
    /// Nanoseconds per timestamp tick, as reported by the queue.
    timestamp_period_ns: f32,
}

impl GpuContext {
    /// Requests a compatible adapter and initializes its device and queue.
    ///
    /// This is asynchronous because adapter discovery and device creation are
    /// provided by WGPU as asynchronous operations. The caller chooses the
    /// async runtime or executor.
    pub async fn request(options: GpuRequestOptions) -> Result<Self, GpuInitError> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        Self::request_with_surface(instance, options, None).await
    }

    /// Requests an adapter that can present to the supplied native window.
    ///
    /// Prefer this constructor for windowed GPU rendering: on hybrid-GPU
    /// systems, adapter selection must account for surface compatibility rather
    /// than selecting a high-performance adapter that may not drive the window.
    #[cfg(feature = "native-window")]
    pub async fn request_for_window(
        options: GpuRequestOptions,
        window: &winit::window::Window,
    ) -> Result<Self, GpuInitError> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let surface = instance
            .create_surface(window)
            .map_err(|error| GpuInitError::SurfaceCreation(error.to_string()))?;
        Self::request_with_surface(instance, options, Some(&surface)).await
    }

    async fn request_with_surface(
        instance: wgpu::Instance,
        options: GpuRequestOptions,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self, GpuInitError> {
        let power_preference = match options.power_preference {
            GpuPowerPreference::HighPerformance => wgpu::PowerPreference::HighPerformance,
            GpuPowerPreference::LowPower => wgpu::PowerPreference::LowPower,
        };

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference,
                compatible_surface,
                force_fallback_adapter: options.force_fallback_adapter,
            })
            .await
            .ok_or_else(|| {
                GpuInitError::AdapterUnavailable(
                    "no compatible graphics adapter was found".to_owned(),
                )
            })?;

        let adapter_info = GpuAdapterInfo::from(adapter.get_info());
        // Keep the conservative cross-backend limits, but don't unnecessarily
        // cap render-target dimensions or buffer alignments below adapter support.
        let required_limits = gpu_device_limits(&adapter.limits());
        // GPU execution timing is optional: request it only when the adapter
        // exposes both timestamp features, otherwise report it as unsupported.
        let timestamp_features =
            wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        let timestamp_queries = adapter.features().contains(timestamp_features);
        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("GhostEngine GPU device"),
                    required_features: if timestamp_queries {
                        timestamp_features
                    } else {
                        wgpu::Features::empty()
                    },
                    required_limits,
                    memory_hints: wgpu::MemoryHints::Performance,
                },
                None,
            )
            .await
            .map_err(|error| GpuInitError::DeviceRequestFailed(error.to_string()))?;

        let device_status = Arc::new(Mutex::new(GpuDeviceStatus::default()));
        device.set_device_lost_callback({
            let status = Arc::clone(&device_status);
            move |reason, message| {
                let mut status = status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                status.is_lost = true;
                status.loss_reason = Some(format!("{reason:?}: {message}"));
            }
        });
        device.on_uncaptured_error(Box::new({
            let status = Arc::clone(&device_status);
            move |error: wgpu::Error| {
                let mut status = status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                status.last_uncaptured_error = Some(error.to_string());
            }
        }));

        let timestamp_period_ns = queue.get_timestamp_period();
        Ok(Self {
            id: NEXT_GPU_CONTEXT_ID.fetch_add(1, Ordering::Relaxed),
            _instance: instance,
            _adapter: adapter,
            _device: device,
            _queue: queue,
            adapter_info,
            device_status,
            timestamp_queries,
            timestamp_period_ns,
        })
    }

    /// Returns a snapshot of the device health reported by WGPU.
    ///
    /// Once `is_lost` becomes true, the context and all resources created from
    /// it must be considered unusable. Recreate the context and rebuild GPU
    /// resources from retained CPU-side data; WGPU does not restore them.
    #[must_use]
    pub fn device_status(&self) -> GpuDeviceStatus {
        self.device_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Takes the most recent uncaptured WGPU error, if one was reported.
    ///
    /// Reading this value clears it, allowing applications to report each
    /// asynchronous backend error once without losing device-loss information.
    pub fn take_uncaptured_error(&self) -> Option<String> {
        take_uncaptured_error(&self.device_status)
    }

    /// Returns whether WGPU has reported device loss.
    #[must_use]
    pub fn is_device_lost(&self) -> bool {
        self.device_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_lost
    }

    fn device_loss_reason(&self) -> Option<String> {
        gpu_device_loss_reason(&self.device_status())
    }

    /// Returns whether this device can measure GPU execution time with timestamp queries.
    #[must_use]
    pub fn supports_gpu_timing(&self) -> bool {
        self.timestamp_queries && self.timestamp_period_ns > 0.0
    }

    /// Returns stable, backend-independent information about the selected adapter.
    #[must_use]
    pub fn adapter_info(&self) -> &GpuAdapterInfo {
        &self.adapter_info
    }
}

/// A rectangle expressed in target pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Returns source-space UV coordinates at the destination rectangle's edges.
///
/// Nearest sampling follows the CPU renderer's integer mapping:
/// floor(destination_offset * source_extent / destination_extent).
/// Bilinear sampling uses texel-center coordinates and clamps to the selected
/// source region to prevent atlas bleeding.
#[inline]
fn texture_sampling_edges(
    source_start: f32,
    source_extent: f32,
    filter: crate::texture::TextureFilter,
) -> [f32; 2] {
    match filter {
        crate::texture::TextureFilter::Nearest => [source_start, source_start + source_extent],
        crate::texture::TextureFilter::Bilinear => [source_start, source_start + source_extent],
    }
}

/// Returns normalized UV clamp bounds for bilinear sampling. Nearest sampling
/// uses a negative-X sentinel to select deterministic integer texel loads.
#[inline]
fn texture_sampling_bounds(
    source_x: f32,
    source_y: f32,
    source_width: f32,
    source_height: f32,
    texture_width: f32,
    texture_height: f32,
    filter: crate::texture::TextureFilter,
) -> [f32; 4] {
    if filter == crate::texture::TextureFilter::Nearest {
        // Negative X is a shader sentinel selecting explicit textureLoad
        // sampling, with floor(uv * dimensions) matching CPU nearest lookup.
        return [-1.0, 0.0, 1.0, 1.0];
    }
    let source_right = source_x + source_width;
    let source_bottom = source_y + source_height;
    [
        (source_x + 0.5).min(source_right - 0.5) / texture_width,
        (source_y + 0.5).min(source_bottom - 0.5) / texture_height,
        (source_right - 0.5).max(source_x + 0.5) / texture_width,
        (source_bottom - 0.5).max(source_y + 0.5) / texture_height,
    ]
}

impl GpuRect {
    #[must_use]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub(crate) fn is_valid(self) -> bool {
        [self.x, self.y, self.width, self.height]
            .into_iter()
            .all(f32::is_finite)
            && self.width > 0.0
            && self.height > 0.0
            && (self.x + self.width).is_finite()
            && (self.y + self.height).is_finite()
    }
}

/// A non-premultiplied RGBA color with normalized channels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuColor {
    pub red: f32,
    pub green: f32,
    pub blue: f32,
    pub alpha: f32,
}

impl From<crate::Color> for GpuColor {
    fn from(color: crate::Color) -> Self {
        Self::from_rgba8(color.r, color.g, color.b, color.a)
    }
}

impl GpuColor {
    #[must_use]
    pub const fn rgba(red: f32, green: f32, blue: f32, alpha: f32) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    #[must_use]
    pub fn from_rgba8(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        Self {
            red: f32::from(red) / 255.0,
            green: f32::from(green) / 255.0,
            blue: f32::from(blue) / 255.0,
            alpha: f32::from(alpha) / 255.0,
        }
    }

    fn is_valid(self) -> bool {
        [self.red, self.green, self.blue, self.alpha]
            .into_iter()
            .all(|channel| channel.is_finite() && (0.0..=1.0).contains(&channel))
    }
}

/// A triangle expressed in target pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuTriangle {
    pub points: [crate::Vector; 3],
    pub color: GpuColor,
}

impl GpuTriangle {
    #[must_use]
    pub const fn new(points: [crate::Vector; 3], color: GpuColor) -> Self {
        Self { points, color }
    }

    fn is_valid(self) -> bool {
        self.points
            .iter()
            .all(|point| point.x.is_finite() && point.y.is_finite())
            && self.color.is_valid()
    }
}

/// Fill rule used when tessellating a flattened path for GPU rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuPathFillRule {
    EvenOdd,
    NonZero,
}

/// One solid rectangle submitted to the GPU in a batch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuRectInstance {
    pub rect: GpuRect,
    pub color: GpuColor,
}

impl GpuRectInstance {
    #[must_use]
    pub const fn new(rect: GpuRect, color: GpuColor) -> Self {
        Self { rect, color }
    }
}

/// Cached immutable GPU copy of a GhostEngine texture.
struct GpuTextureResource {
    byte_size: u64,
    // Keep the immutable CPU asset so a replacement device can rebuild this
    // cache entry after device loss. The GPU handles themselves are disposable.
    source: Arc<crate::Texture>,
    _texture: wgpu::Texture,
    _view: wgpu::TextureView,
    nearest_bind_group: wgpu::BindGroup,
    linear_bind_group: wgpu::BindGroup,
}

/// One texture quad retained while translating a display list.
pub(crate) struct GpuTextureDraw {
    pub(crate) texture: Arc<crate::Texture>,
    /// Clipped source rectangle used to validate the generated geometry.
    pub(crate) source: [f32; 4],
    /// Original source region whose texel centers bound bilinear atlas sampling.
    pub(crate) sampling_bounds: [f32; 4],
    /// Inverse affine mapping: matrix, translation/local origin, destination extent,
    /// source width, and an active flag. Repeated per vertex to preserve draw batching.
    pub(crate) affine_params: [f32; 12],
    pub(crate) destination: GpuRect,
    /// Triangle-list vertices as x, y, u, v. Six vertices cover a quad;
    /// clipped affine quads can require up to eighteen.
    pub(crate) vertices: [[f32; 4]; 18],
    pub(crate) vertex_count: u8,
    pub(crate) filter: crate::texture::TextureFilter,
}

/// Gradient equations evaluated by the fragment shader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GpuGradientKind {
    Linear,
    Radial,
    Conic,
    /// Analytic round-capped line segment evaluated from its signed distance.
    Capsule,
}

/// A transformed gradient quad with a shared immutable color lookup table.
pub(crate) struct GpuGradientDraw {
    pub(crate) destination: GpuRect,
    pub(crate) inverse_transform: crate::Transform2D,
    pub(crate) local_rect: [f32; 4],
    /// Linear: start.xy/end.xy; radial: center.xy/radius; conic: center.xy/angle;
    /// capsule: segment start.xy/end.xy (radius is recovered from capsule bounds).
    pub(crate) params: [f32; 4],
    pub(crate) kind: GpuGradientKind,
    pub(crate) lookup: Arc<[crate::Color]>,
}

/// GPU-resident gradient lookup data. Keeping the Arc alive prevents pointer-key
/// reuse while the corresponding packed table remains cached on the device.
struct GpuGradientLookupCacheEntry {
    colors: Arc<[crate::Color]>,
    offset_bytes: u64,
}

/// Coverage strategy selected by translation for one emitted command range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GpuBatchCoverage {
    /// Pixel-center geometry; preserve crisp, non-antialiased edges.
    HardEdge,
    /// Fractional coverage is already encoded in CPU-generated pixels/alpha.
    CpuCoverage,
    /// Native geometry expects multisample rasterization for edge coverage.
    GpuMultisample,
}

/// One ordered run in a translated display-list batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GpuDisplayListBatch {
    Rectangles {
        start: usize,
        count: usize,
        coverage: GpuBatchCoverage,
    },
    Triangles {
        start: usize,
        count: usize,
        coverage: GpuBatchCoverage,
    },
    Textures {
        start: usize,
        count: usize,
        coverage: GpuBatchCoverage,
    },
    Gradients {
        start: usize,
        count: usize,
        coverage: GpuBatchCoverage,
    },
}

/// Borrowed inputs for replaying one translated, ordered display-list frame.
struct GpuMixedBatchInput<'a> {
    rectangles: &'a [GpuRectInstance],
    triangles: &'a [GpuTriangle],
    textures: &'a [GpuTextureDraw],
    gradients: &'a [GpuGradientDraw],
    batches: &'a [GpuDisplayListBatch],
    clear_color: GpuColor,
    cpu_translation_time_ns: u64,
    /// Identifies a prepared frame whose rectangle and triangle vertex data may
    /// already be resident in the target's GPU buffers.
    retained_frame_id: Option<u64>,
}

#[cfg(feature = "gpu-wgpu")]
type NineSliceRegion = (f32, f32, f32, f32, GpuRect);

#[cfg(feature = "gpu-wgpu")]
pub(crate) fn build_nine_slice_regions(
    source: crate::Rect,
    destination: GpuRect,
    margins: crate::NineSliceMargins,
) -> ([NineSliceRegion; 9], usize) {
    let empty = (0.0, 0.0, 0.0, 0.0, GpuRect::new(0.0, 0.0, 0.0, 0.0));
    // Match the CPU nine-slice contract: malformed source rectangles and
    // borders extending beyond the source are ignored, never tessellated into
    // negative UV extents or overflowing integer coordinates.
    if source.width == 0
        || source.height == 0
        || source.x.checked_add(source.width).is_none()
        || source.y.checked_add(source.height).is_none()
        || u64::from(margins.left) + u64::from(margins.right) > u64::from(source.width)
        || u64::from(margins.top) + u64::from(margins.bottom) > u64::from(source.height)
        || !destination.is_valid()
    {
        return ([empty; 9], 0);
    }

    let source_x = [
        source.x,
        source.x + margins.left,
        source.x + source.width - margins.right,
        source.x + source.width,
    ];
    let source_y = [
        source.y,
        source.y + margins.top,
        source.y + source.height - margins.bottom,
        source.y + source.height,
    ];
    let left = margins.left as f32;
    let right = margins.right as f32;
    let top = margins.top as f32;
    let bottom = margins.bottom as f32;
    let scale_x = if left + right > destination.width {
        destination.width / (left + right)
    } else {
        1.0
    };
    let scale_y = if top + bottom > destination.height {
        destination.height / (top + bottom)
    } else {
        1.0
    };
    let destination_x = [
        destination.x,
        destination.x + left * scale_x,
        destination.x + destination.width - right * scale_x,
        destination.x + destination.width,
    ];
    let destination_y = [
        destination.y,
        destination.y + top * scale_y,
        destination.y + destination.height - bottom * scale_y,
        destination.y + destination.height,
    ];
    let mut patches = [empty; 9];
    let mut count = 0;
    for row in 0..3 {
        for column in 0..3 {
            let source_width = source_x[column + 1] - source_x[column];
            let source_height = source_y[row + 1] - source_y[row];
            let destination_width = destination_x[column + 1] - destination_x[column];
            let destination_height = destination_y[row + 1] - destination_y[row];
            if source_width == 0
                || source_height == 0
                || destination_width <= 0.0
                || destination_height <= 0.0
            {
                continue;
            }
            patches[count] = (
                source_x[column] as f32,
                source_y[row] as f32,
                source_width as f32,
                source_height as f32,
                GpuRect::new(
                    destination_x[column],
                    destination_y[row],
                    destination_width,
                    destination_height,
                ),
            );
            count += 1;
        }
    }
    (patches, count)
}

/// Submission statistics for the most recently completed GPU display-list frame.
///
/// Byte counters separate display-list geometry/gradient uploads from texture-cache
/// pixel uploads. They exclude command-buffer internals and GPU-side allocation overhead.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GpuFrameStats {
    /// Number of rectangle instances translated for the frame.
    pub rectangle_instances: u64,
    /// Number of triangle primitives translated for the frame.
    pub triangles: u64,
    /// Number of textured quads translated for the frame.
    pub texture_quads: u64,
    /// Number of native gradient instances translated for the frame.
    pub gradient_instances: u64,
    /// Number of analytic round-capped stroke capsules translated as native GPU instances.
    pub native_capsule_instances: u64,
    /// Number of ordered batches that preserve pixel-center hard edges.
    pub hard_edge_batches: u64,
    /// Number of ordered batches whose fractional coverage was generated on the CPU.
    pub cpu_coverage_batches: u64,
    /// Number of ordered batches encoded through native multisample rasterization.
    pub gpu_multisample_batches: u64,
    /// Number of draw calls encoded across all ordered batches.
    pub draw_calls: u64,
    /// Bytes uploaded to rectangle, triangle, texture and gradient vertex buffers.
    pub vertex_upload_bytes: u64,
    /// Bytes uploaded to the persistent gradient lookup storage buffer this frame.
    pub gradient_lookup_upload_bytes: u64,
    /// Raw RGBA8 pixel bytes uploaded for texture-cache misses this frame.
    /// This excludes row padding and GPU resource allocation overhead.
    pub texture_cache_upload_bytes: u64,
    /// Logical CPU bytes retained by text fallback and shaped-atlas scratch after this frame.
    /// This is a retained-memory snapshot, not bytes allocated during this frame.
    pub cpu_text_workspace_bytes: u64,
    /// Number of texture draw requests that reused an already cached resource.
    pub texture_cache_hits: u64,
    /// Number of new GPU texture resources populated from CPU pixels this frame.
    pub texture_cache_misses: u64,
    /// Number of cached GPU texture resources evicted during frame preparation/submission.
    pub texture_cache_evictions: u64,
    /// Number of GPU buffers recreated to grow their capacity this frame.
    pub buffer_reallocations: u64,
    /// CPU wall-clock nanoseconds spent translating the display list and preparing
    /// CPU-side fallback geometry/text before GPU resource preparation begins.
    /// This does not include GPU execution or presentation.
    pub cpu_translation_time_ns: u64,
    /// CPU wall-clock nanoseconds spent preparing GPU resources, encoding commands
    /// and submitting the queue after translation. This is not GPU execution time.
    pub cpu_prepare_encode_submit_time_ns: u64,
    /// CPU wall-clock nanoseconds spent validating and preparing CPU-side GPU
    /// resources, staging data and issuing resource uploads before command encoding.
    pub cpu_resource_prepare_upload_time_ns: u64,
    /// CPU wall-clock nanoseconds spent encoding the render pass and submitting
    /// its command buffer. This does not measure asynchronous GPU execution.
    pub cpu_encode_submit_time_ns: u64,
}

/// A display list already translated into GPU draw streams.
///
/// Created by [`GpuOffscreenTarget::prepare_display_list`] and replayed with
/// [`GpuOffscreenTarget::render_prepared_frame`]. Replaying skips the CPU
/// translation step entirely, which suits frames that are drawn repeatedly
/// without changes (static UI, presentation redraws, resize repaints). A frame
/// is valid only for targets with the same size and antialiasing sample
/// configuration it was prepared for; it is independent of the display list it
/// came from, which may be changed or dropped afterwards.
pub struct GpuPreparedFrame {
    id: u64,
    width: u32,
    height: u32,
    multisampled: bool,
    rectangles: Vec<GpuRectInstance>,
    triangles: Vec<GpuTriangle>,
    textures: Vec<GpuTextureDraw>,
    gradients: Vec<GpuGradientDraw>,
    batches: Vec<GpuDisplayListBatch>,
    clear_color: GpuColor,
}

impl GpuPreparedFrame {
    /// Target width this frame was prepared for.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Target height this frame was prepared for.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Logical CPU bytes retained by the translated draw streams.
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.rectangles
            .capacity()
            .saturating_mul(core::mem::size_of::<GpuRectInstance>())
            .saturating_add(
                self.triangles
                    .capacity()
                    .saturating_mul(core::mem::size_of::<GpuTriangle>()),
            )
            .saturating_add(
                self.textures
                    .capacity()
                    .saturating_mul(core::mem::size_of::<GpuTextureDraw>()),
            )
            .saturating_add(
                self.gradients
                    .capacity()
                    .saturating_mul(core::mem::size_of::<GpuGradientDraw>()),
            )
            .saturating_add(
                self.batches
                    .capacity()
                    .saturating_mul(core::mem::size_of::<GpuDisplayListBatch>()),
            )
    }
}

/// Reusable GPU-to-CPU readback buffer metrics for an off-screen target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuReadbackStats {
    /// Capacity of the retained staging buffer, including row-alignment padding.
    pub buffer_capacity_bytes: u64,
    /// Number of times the staging buffer has been created or grown.
    pub buffer_reallocations: u64,
}

/// Timestamp-query resources used to measure GPU execution time of one frame.
///
/// A single readback buffer is retained; while its previous result is still
/// being mapped the next frame is simply not timed, so rendering never blocks.
struct GpuFrameTimer {
    query_set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
    pending: Option<std::sync::mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>>,
    submitted: bool,
    last_ns: Option<u64>,
}

impl GpuFrameTimer {
    const BYTES: u64 = 16;

    fn new(device: &wgpu::Device) -> Self {
        Self {
            query_set: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("GhostEngine frame timestamps"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            }),
            resolve: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("GhostEngine frame timestamp resolve"),
                size: Self::BYTES,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }),
            readback: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("GhostEngine frame timestamp readback"),
                size: Self::BYTES,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }),
            pending: None,
            submitted: false,
            last_ns: None,
        }
    }

    /// Completes an in-flight readback when the GPU has finished it.
    fn collect(&mut self, period_ns: f32) {
        let Some(receiver) = self.pending.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok(Ok(())) => {
                {
                    let mapped = self.readback.slice(..).get_mapped_range();
                    let begin = u64::from_ne_bytes(mapped[0..8].try_into().expect("8 bytes"));
                    let end = u64::from_ne_bytes(mapped[8..16].try_into().expect("8 bytes"));
                    self.last_ns =
                        Some((end.saturating_sub(begin) as f64 * f64::from(period_ns)) as u64);
                }
                self.readback.unmap();
                self.pending = None;
            }
            Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }
}

#[derive(Default)]
struct GpuReadbackBuffer {
    buffer: Option<wgpu::Buffer>,
    capacity_bytes: u64,
    reallocations: u64,
}

/// Errors returned while creating or using a GPU render target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuRenderError {
    InvalidDimensions {
        width: u32,
        height: u32,
    },
    DimensionsExceedDeviceLimit {
        width: u32,
        height: u32,
        limit: u32,
    },
    InvalidRectangle,
    InvalidTriangle,
    InvalidColor,
    AllocationFailed {
        requested_bytes: usize,
    },
    UnsupportedDisplayListCommand,
    InvalidBatchRange,
    BatchTooLarge {
        requested_bytes: u64,
        limit_bytes: u64,
    },
    ReadbackFailed(String),
    DeviceLost(String),
    /// A prepared frame was translated for a different target size or
    /// antialiasing configuration. Prepare it again for this target.
    PreparedFrameMismatch,
}

impl fmt::Display for GpuRenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions { width, height } => {
                write!(
                    formatter,
                    "GPU target dimensions must be non-zero (got {width}x{height})"
                )
            }
            Self::DimensionsExceedDeviceLimit {
                width,
                height,
                limit,
            } => write!(
                formatter,
                "GPU resource dimensions {width}x{height} exceed the device limit of {limit}"
            ),
            Self::InvalidRectangle => write!(
                formatter,
                "GPU rectangle must have finite coordinates and positive dimensions"
            ),
            Self::InvalidTriangle => formatter.write_str("GPU triangle coordinates must be finite"),
            Self::InvalidColor => write!(
                formatter,
                "GPU color channels must be finite values between 0 and 1"
            ),
            Self::AllocationFailed { requested_bytes } => write!(
                formatter,
                "could not allocate {requested_bytes} bytes for GPU rendering"
            ),
            Self::UnsupportedDisplayListCommand => formatter.write_str(
                "the display list contains commands not yet supported by the GPU backend"
            ),
            Self::PreparedFrameMismatch => formatter.write_str(
                "prepared GPU frame was translated for a different target size or sample count",
            ),
            Self::InvalidBatchRange => formatter.write_str(
                "GPU display-list batches contain overlapping, missing, or out-of-range data"
            ),
            Self::BatchTooLarge {
                requested_bytes,
                limit_bytes,
            } => write!(
                formatter,
                "GPU render batch needs {requested_bytes} bytes, exceeding the {limit_bytes}-byte buffer limit"
            ),
            Self::ReadbackFailed(message) => write!(formatter, "GPU target readback failed: {message}"),
            Self::DeviceLost(reason) => write!(formatter, "GPU device was lost; recreate the GPU context and its resources: {reason}"),
        }
    }
}

impl std::error::Error for GpuRenderError {}

/// Timestamp-indexed LRU order for cached GPU textures.
///
/// A cache hit updates two ordered/hash indexes instead of scanning and
/// rewriting the entire queue. Eviction therefore remains logarithmic as the
/// texture cache grows.
#[derive(Debug, Default)]
struct TextureLru {
    order: BTreeMap<u64, u64>,
    timestamps: HashMap<u64, u64>,
    clock: u64,
}

impl TextureLru {
    fn touch(&mut self, texture_id: u64) {
        if self.timestamps.get(&texture_id) == Some(&self.clock) {
            return;
        }
        if let Some(previous) = self.timestamps.remove(&texture_id) {
            self.order.remove(&previous);
        }
        if self.clock == u64::MAX {
            self.rebase_clock();
        }
        self.clock += 1;
        self.order.insert(self.clock, texture_id);
        self.timestamps.insert(texture_id, self.clock);
    }

    fn rebase_clock(&mut self) {
        let previous_order = core::mem::take(&mut self.order);
        for (index, (_, texture_id)) in previous_order.into_iter().enumerate() {
            let timestamp = index as u64 + 1;
            self.order.insert(timestamp, texture_id);
            self.timestamps.insert(texture_id, timestamp);
        }
        self.clock = self.order.len() as u64;
    }

    fn pop_oldest(&mut self) -> Option<u64> {
        let (timestamp, texture_id) = self.order.pop_first()?;
        let indexed_timestamp = self.timestamps.remove(&texture_id);
        debug_assert_eq!(indexed_timestamp, Some(timestamp));
        Some(texture_id)
    }

    #[cfg(test)]
    fn remove(&mut self, texture_id: u64) -> bool {
        let Some(timestamp) = self.timestamps.remove(&texture_id) else {
            return false;
        };
        self.order.remove(&timestamp);
        true
    }

    fn clear(&mut self) {
        self.order.clear();
        self.timestamps.clear();
        self.clock = 0;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.order.len()
    }
}

fn texture_run_end(textures: &[GpuTextureDraw], start: usize, end: usize) -> usize {
    debug_assert!(start < end && end <= textures.len());
    let first = &textures[start];
    let texture_id = first.texture.gpu_cache_id();
    let filter = first.filter;
    let mut run_end = start + 1;
    while run_end < end {
        let next = &textures[run_end];
        if next.texture.gpu_cache_id() != texture_id || next.filter != filter {
            break;
        }
        run_end += 1;
    }
    run_end
}

fn texture_vertex_range_count(
    textures: &[GpuTextureDraw],
    start: usize,
    end: usize,
) -> Option<u32> {
    textures
        .get(start..end)?
        .iter()
        .try_fold(0_u32, |total, draw| {
            total.checked_add(u32::from(draw.vertex_count))
        })
}

fn display_list_draw_call_count(
    textures: &[GpuTextureDraw],
    batches: &[GpuDisplayListBatch],
) -> u64 {
    let mut draw_calls = 0_u64;
    for batch in batches {
        match *batch {
            GpuDisplayListBatch::Rectangles { .. }
            | GpuDisplayListBatch::Triangles { .. }
            | GpuDisplayListBatch::Gradients { .. } => {
                draw_calls = draw_calls.saturating_add(1);
            }
            GpuDisplayListBatch::Textures { start, count, .. } => {
                let end = start + count;
                let mut index = start;
                while index < end {
                    index = texture_run_end(textures, index, end);
                    draw_calls = draw_calls.saturating_add(1);
                }
            }
        }
    }
    draw_calls
}

fn gpu_batch_coverage(batch: &GpuDisplayListBatch) -> GpuBatchCoverage {
    match batch {
        GpuDisplayListBatch::Rectangles { coverage, .. }
        | GpuDisplayListBatch::Triangles { coverage, .. }
        | GpuDisplayListBatch::Textures { coverage, .. }
        | GpuDisplayListBatch::Gradients { coverage, .. } => *coverage,
    }
}

/// Splits the ordered batch stream into maximal contiguous coverage runs.
///
/// Primitive types remain interleaved inside each run, so the GPU encoder
/// can select the matching sample-count pipeline and attachment without
/// sorting commands or changing source-over compositing order. Native-MSAA
/// runs resolve to a transparent overlay and composite before the next run.
fn display_list_coverage_runs(
    batches: &[GpuDisplayListBatch],
) -> impl Iterator<Item = (GpuBatchCoverage, &[GpuDisplayListBatch])> {
    batches
        .chunk_by(|left, right| {
            let coverage = gpu_batch_coverage(left);
            coverage == gpu_batch_coverage(right) && coverage != GpuBatchCoverage::CpuCoverage
        })
        .map(|run| (gpu_batch_coverage(&run[0]), run))
}

fn display_list_coverage_batch_counts(batches: &[GpuDisplayListBatch]) -> (u64, u64, u64) {
    let mut hard_edge = 0_u64;
    let mut cpu_coverage = 0_u64;
    let mut gpu_multisample = 0_u64;
    for batch in batches {
        let coverage = match batch {
            GpuDisplayListBatch::Rectangles { coverage, .. }
            | GpuDisplayListBatch::Triangles { coverage, .. }
            | GpuDisplayListBatch::Textures { coverage, .. }
            | GpuDisplayListBatch::Gradients { coverage, .. } => coverage,
        };
        match coverage {
            GpuBatchCoverage::HardEdge => hard_edge = hard_edge.saturating_add(1),
            GpuBatchCoverage::CpuCoverage => cpu_coverage = cpu_coverage.saturating_add(1),
            GpuBatchCoverage::GpuMultisample => {
                gpu_multisample = gpu_multisample.saturating_add(1);
            }
        }
    }
    (hard_edge, cpu_coverage, gpu_multisample)
}

fn validate_display_list_batches(
    rectangles_len: usize,
    triangles_len: usize,
    textures_len: usize,
    gradients_len: usize,
    batches: &[GpuDisplayListBatch],
) -> Result<(), GpuRenderError> {
    let mut next_rectangle = 0_usize;
    let mut next_triangle = 0_usize;
    let mut next_texture = 0_usize;
    let mut next_gradient = 0_usize;

    for batch in batches {
        match *batch {
            GpuDisplayListBatch::Rectangles { start, count, .. } => {
                if count == 0 || start != next_rectangle {
                    return Err(GpuRenderError::InvalidBatchRange);
                }
                next_rectangle = start
                    .checked_add(count)
                    .filter(|end| *end <= rectangles_len)
                    .ok_or(GpuRenderError::InvalidBatchRange)?;
            }
            GpuDisplayListBatch::Triangles { start, count, .. } => {
                if count == 0 || start != next_triangle {
                    return Err(GpuRenderError::InvalidBatchRange);
                }
                next_triangle = start
                    .checked_add(count)
                    .filter(|end| *end <= triangles_len)
                    .ok_or(GpuRenderError::InvalidBatchRange)?;
            }
            GpuDisplayListBatch::Textures { start, count, .. } => {
                if count == 0 || start != next_texture {
                    return Err(GpuRenderError::InvalidBatchRange);
                }
                next_texture = start
                    .checked_add(count)
                    .filter(|end| *end <= textures_len)
                    .ok_or(GpuRenderError::InvalidBatchRange)?;
            }
            GpuDisplayListBatch::Gradients { start, count, .. } => {
                if count == 0 || start != next_gradient {
                    return Err(GpuRenderError::InvalidBatchRange);
                }
                next_gradient = start
                    .checked_add(count)
                    .filter(|end| *end <= gradients_len)
                    .ok_or(GpuRenderError::InvalidBatchRange)?;
            }
        }
    }

    if next_rectangle != rectangles_len
        || next_triangle != triangles_len
        || next_texture != textures_len
        || next_gradient != gradients_len
    {
        return Err(GpuRenderError::InvalidBatchRange);
    }
    Ok(())
}

const GPU_MSAA_SAMPLE_COUNT: u32 = 4;

/// Controls how antialiased display-list commands are rasterized by the GPU target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuAntialiasingMode {
    /// Use native 4x MSAA when validated by the adapter; otherwise use 1x CPU coverage for
    /// display-list batches whose geometry requests GPU antialiasing.
    ///
    /// Hard-edge and already CPU-covered batches remain single-sample. The
    /// renderer preserves their ordering around native-MSAA runs.
    #[default]
    Multisample,
    /// Force the target to single-sample rendering and preserve CPU-generated
    /// stroke edge coverage and antialiased path coverage before GPU upload.
    ///
    /// The CPU stroke renderer applies analytic edge coverage even when a
    /// stroke command does not request supersampling. Consequently, all strokes
    /// retain that CPU-generated coverage rather than being rasterized as
    /// hard triangle boundaries.
    CpuCoverage,
}

fn gpu_device_limits(adapter_limits: &wgpu::Limits) -> wgpu::Limits {
    wgpu::Limits::downlevel_defaults()
        .using_resolution(adapter_limits.clone())
        .using_alignment(adapter_limits.clone())
}

fn select_msaa_sample_count(flags: wgpu::TextureFormatFeatureFlags) -> u32 {
    use wgpu::TextureFormatFeatureFlags as Flags;

    let resolve = Flags::MULTISAMPLE_RESOLVE;
    if flags.contains(Flags::MULTISAMPLE_X4 | resolve) {
        GPU_MSAA_SAMPLE_COUNT
    } else {
        1
    }
}

fn select_msaa_sample_count_for_mode(
    flags: wgpu::TextureFormatFeatureFlags,
    mode: GpuAntialiasingMode,
) -> u32 {
    match mode {
        GpuAntialiasingMode::Multisample => select_msaa_sample_count(flags),
        GpuAntialiasingMode::CpuCoverage => 1,
    }
}

fn create_multisample_attachment(
    context: &GpuContext,
    width: u32,
    height: u32,
    sample_count: u32,
) -> Option<(wgpu::Texture, wgpu::TextureView)> {
    if sample_count <= 1 {
        return None;
    }
    let texture = context._device.create_texture(&wgpu::TextureDescriptor {
        label: Some("GhostEngine multisample 2D attachment"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    Some((texture, view))
}

fn next_gpu_buffer_capacity(
    current: u64,
    required: u64,
    limit: u64,
) -> Result<u64, GpuRenderError> {
    if required <= current {
        return Ok(current);
    }
    if required > limit {
        return Err(GpuRenderError::BatchTooLarge {
            requested_bytes: required,
            limit_bytes: limit,
        });
    }
    let capacity = required
        .checked_next_power_of_two()
        .unwrap_or(required)
        .min(limit);
    if capacity < required {
        return Err(GpuRenderError::BatchTooLarge {
            requested_bytes: required,
            limit_bytes: limit,
        });
    }
    Ok(capacity)
}

/// Packs immutable texture pixels into the reusable tightly packed RGBA staging buffer.
fn pack_texture_upload_pixels(
    pixels: &[crate::Color],
    staging: &mut Vec<u8>,
    requested_bytes: usize,
) {
    debug_assert_eq!(pixels.len().checked_mul(4), Some(requested_bytes));
    staging.resize(requested_bytes, 0);
    for (pixel, rgba) in pixels.iter().zip(staging.chunks_exact_mut(4)) {
        rgba[0] = pixel.r;
        rgba[1] = pixel.g;
        rgba[2] = pixel.b;
        rgba[3] = pixel.a;
    }
}

fn readback_buffer_layout(width: u32, height: u32) -> Result<(u32, u64, usize), GpuRenderError> {
    if width == 0 || height == 0 {
        return Err(GpuRenderError::InvalidDimensions { width, height });
    }

    let bytes_per_pixel = 4_u32;
    let unpadded_bytes_per_row =
        width
            .checked_mul(bytes_per_pixel)
            .ok_or(GpuRenderError::AllocationFailed {
                requested_bytes: usize::MAX,
            })?;
    let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_bytes_per_row = unpadded_bytes_per_row
        .checked_add(alignment - 1)
        .map(|bytes| (bytes / alignment) * alignment)
        .ok_or(GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;
    let buffer_size = u64::from(padded_bytes_per_row)
        .checked_mul(u64::from(height))
        .ok_or(GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;
    let output_size = usize::try_from(unpadded_bytes_per_row)
        .ok()
        .and_then(|row| {
            usize::try_from(height)
                .ok()
                .and_then(|height| row.checked_mul(height))
        })
        .ok_or(GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;

    Ok((padded_bytes_per_row, buffer_size, output_size))
}

fn copy_readback_rows(
    source: &[u8],
    width: u32,
    height: u32,
    padded_bytes_per_row: u32,
    output: &mut [u8],
) -> Result<(), GpuRenderError> {
    let (expected_padded_bytes_per_row, buffer_size, output_size) =
        readback_buffer_layout(width, height)?;
    let source_size =
        usize::try_from(buffer_size).map_err(|_| GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;
    if padded_bytes_per_row != expected_padded_bytes_per_row
        || source.len() < source_size
        || output.len() != output_size
    {
        return Err(GpuRenderError::ReadbackFailed(
            "mapped buffer layout or output slice has an unexpected size".to_owned(),
        ));
    }

    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(4))
        .ok_or(GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;
    let padded_row_bytes = padded_bytes_per_row as usize;
    let row_count = usize::try_from(height).map_err(|_| GpuRenderError::AllocationFailed {
        requested_bytes: usize::MAX,
    })?;

    for row in 0..row_count {
        let source_start = row * padded_row_bytes;
        let destination_start = row * row_bytes;
        output[destination_start..destination_start + row_bytes]
            .copy_from_slice(&source[source_start..source_start + row_bytes]);
    }
    Ok(())
}

fn texture_upload_layout(width: u32, height: u32) -> Result<(u64, u32, usize), GpuRenderError> {
    // Keep this helper safe on its own: a zero-sized texture has no valid
    // row layout, even if a future caller forgets the target-dimension check.
    if width == 0 || height == 0 {
        return Err(GpuRenderError::InvalidDimensions { width, height });
    }
    let bytes_per_row = width
        .checked_mul(4)
        .ok_or(GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;
    let byte_size = u64::from(bytes_per_row)
        .checked_mul(u64::from(height))
        .ok_or(GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;
    let staging_bytes =
        usize::try_from(byte_size).map_err(|_| GpuRenderError::AllocationFailed {
            requested_bytes: usize::MAX,
        })?;
    Ok((byte_size, bytes_per_row, staging_bytes))
}

fn validate_target_dimensions(width: u32, height: u32, limit: u32) -> Result<(), GpuRenderError> {
    if width == 0 || height == 0 {
        return Err(GpuRenderError::InvalidDimensions { width, height });
    }
    if width > limit || height > limit {
        return Err(GpuRenderError::DimensionsExceedDeviceLimit {
            width,
            height,
            limit,
        });
    }
    Ok(())
}

/// Encodes the viewport uniform without allocating a temporary heap buffer.
fn viewport_uniform_bytes(width: u32, height: u32) -> [u8; 16] {
    let values = [width as f32, height as f32, 0.0_f32, 0.0_f32];
    let mut bytes = [0_u8; 16];
    for (index, value) in values.into_iter().enumerate() {
        let offset = index * 4;
        bytes[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
    }
    bytes
}

fn release_vec_capacity<T>(values: &mut Vec<T>) -> usize {
    let released = values.capacity().saturating_mul(core::mem::size_of::<T>());
    *values = Vec::new();
    released
}

fn display_list_cpu_workspace_bytes(
    layer: Option<&crate::Framebuffer>,
    retained_text_texture: Option<&Arc<crate::Texture>>,
    texture_scratch: &crate::texture::TextureDrawScratch,
    stroke_scratch: &crate::stroke::StrokeScratch,
) -> usize {
    let retained_texture_bytes =
        retained_text_texture.map_or(0, |texture| texture.allocated_bytes());
    layer
        .map_or(0, crate::Framebuffer::allocated_bytes)
        .saturating_add(retained_texture_bytes)
        .saturating_add(texture_scratch.allocated_bytes())
        .saturating_add(stroke_scratch.allocated_bytes())
}

fn trim_display_list_cpu_workspace(
    layer: &mut Option<crate::Framebuffer>,
    retained_text_texture: &mut Option<Arc<crate::Texture>>,
    texture_scratch: &mut crate::texture::TextureDrawScratch,
    stroke_scratch: &mut crate::stroke::StrokeScratch,
    budget_bytes: usize,
) -> usize {
    let before = display_list_cpu_workspace_bytes(
        layer.as_ref(),
        retained_text_texture.as_ref(),
        texture_scratch,
        stroke_scratch,
    );
    let mut remaining_budget = budget_bytes;
    let retained_texture_bytes = retained_text_texture
        .as_ref()
        .map_or(0, |texture| texture.allocated_bytes());
    if retained_texture_bytes > remaining_budget {
        *retained_text_texture = None;
    } else {
        remaining_budget -= retained_texture_bytes;
    }
    if layer
        .as_ref()
        .is_some_and(|framebuffer| framebuffer.allocated_bytes() > remaining_budget)
    {
        *layer = None;
    }
    let layer_bytes = layer
        .as_ref()
        .map_or(0, crate::Framebuffer::allocated_bytes);
    remaining_budget = remaining_budget.saturating_sub(layer_bytes);
    texture_scratch.trim_to_budget(remaining_budget);
    remaining_budget = remaining_budget.saturating_sub(texture_scratch.allocated_bytes());
    stroke_scratch.trim_to_budget(remaining_budget);
    before.saturating_sub(display_list_cpu_workspace_bytes(
        layer.as_ref(),
        retained_text_texture.as_ref(),
        texture_scratch,
        stroke_scratch,
    ))
}

/// An off-screen RGBA8 render target with a first hardware-accelerated 2D
/// primitive pipeline. The target stays on the GPU; no CPU readback is done.
pub struct GpuOffscreenTarget<'a> {
    // GPU handles are reference-counted by WGPU; retaining a cloned context
    // lets native event-loop hosts own their render targets without self-references.
    context: GpuContext,
    _context_lifetime: PhantomData<&'a GpuContext>,
    target_id: u64,
    /// Prepared frame whose rectangle/triangle vertex data is currently
    /// resident in the GPU vertex buffers (`None` when unknown or overwritten).
    uploaded_frame_id: Option<u64>,
    gpu_timing_enabled: bool,
    gpu_timer: Option<GpuFrameTimer>,
    texture_generation: u64,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    _multisample_texture: Option<wgpu::Texture>,
    multisample_view: Option<wgpu::TextureView>,
    sample_count: u32,
    antialiasing_mode: GpuAntialiasingMode,
    pipeline: wgpu::RenderPipeline,
    hard_edge_pipeline: wgpu::RenderPipeline,
    triangle_pipeline: wgpu::RenderPipeline,
    hard_edge_triangle_pipeline: wgpu::RenderPipeline,
    texture_pipeline: wgpu::RenderPipeline,
    hard_edge_texture_pipeline: wgpu::RenderPipeline,
    gradient_pipeline: wgpu::RenderPipeline,
    hard_edge_gradient_pipeline: wgpu::RenderPipeline,
    _multisample_resolve_texture: Option<wgpu::Texture>,
    multisample_resolve_view: Option<wgpu::TextureView>,
    multisample_composite_pipeline: wgpu::RenderPipeline,
    multisample_composite_bind_group_layout: wgpu::BindGroupLayout,
    multisample_composite_bind_group: Option<wgpu::BindGroup>,
    gradient_lookup_bind_group_layout: wgpu::BindGroupLayout,
    gradient_lookup_buffer: wgpu::Buffer,
    gradient_lookup_bind_group: wgpu::BindGroup,
    gradient_lookup_capacity: u64,
    gradient_vertex_buffer: wgpu::Buffer,
    gradient_vertex_capacity: u64,
    gradient_vertex_staging: Vec<u8>,
    gradient_lookup_staging: Vec<u8>,
    gradient_lookup_cache: HashMap<usize, GpuGradientLookupCacheEntry>,
    // Reuse the per-frame set of LUTs referenced by gradient draws.
    gradient_required_lookups: HashMap<usize, Arc<[crate::Color]>>,
    gradient_lookup_used_bytes: u64,
    texture_bind_group_layout: wgpu::BindGroupLayout,
    texture_vertex_buffer: wgpu::Buffer,
    texture_vertex_capacity: u64,
    texture_vertex_staging: Vec<u8>,
    texture_cache: HashMap<u64, GpuTextureResource>,
    // Reuse CPU upload memory when distinct textures enter the GPU cache.
    texture_upload_staging: Vec<u8>,
    texture_budget_ids: HashSet<u64>,
    texture_cache_lru: TextureLru,
    texture_cache_bytes: u64,
    // Accumulate actual pixel payloads uploaded by texture-cache misses.
    pending_texture_upload_bytes: u64,
    pending_texture_cache_hits: u64,
    pending_texture_cache_misses: u64,
    pending_texture_cache_evictions: u64,
    texture_cache_budget_bytes: u64,
    triangle_vertex_buffer: wgpu::Buffer,
    triangle_vertex_capacity: u64,
    triangle_vertex_staging: Vec<u8>,
    // Retain translated display-list geometry across frames.
    display_list_triangles: Vec<GpuTriangle>,
    display_list_textures: Vec<GpuTextureDraw>,
    display_list_gradients: Vec<GpuGradientDraw>,
    // Reuse the compact rectangle batch and path-coverage scratch across frames.
    display_list_rectangles: Vec<GpuRectInstance>,
    // Ordered ranges let rectangles and tessellated paths share one render pass.
    display_list_batches: Vec<GpuDisplayListBatch>,
    last_display_list_stats: GpuFrameStats,
    #[cfg(test)]
    capture_pre_msaa_pixel: bool,
    #[cfg(test)]
    last_pre_msaa_pixel: Option<[u8; 4]>,
    #[cfg(test)]
    last_pre_msaa_rectangle_gpu_instance: Option<[f32; 8]>,
    #[cfg(test)]
    last_pre_msaa_rectangle_range: Option<(usize, usize)>,
    #[cfg(test)]
    pre_msaa_hard_edge_runs: usize,
    // Retain a staging allocation across screenshots and diagnostic reads.
    readback_buffer: Mutex<GpuReadbackBuffer>,
    display_list_antialias_scratch: crate::display_list::GpuAntialiasScratch,
    // Retain CPU text compatibility resources across ordered text runs/frames.
    display_list_text_layer: Option<crate::Framebuffer>,
    // Stable CPU texture identity avoids re-uploading unchanged static text.
    display_list_text_texture: Option<Arc<crate::Texture>>,
    // Bounds of non-transparent pixels left by the previous text run.
    display_list_text_layer_dirty_bounds: Option<crate::Rect>,
    display_list_text_texture_scratch: crate::texture::TextureDrawScratch,
    display_list_text_stroke_scratch: crate::stroke::StrokeScratch,
    // Optional opt-in cap applied after each successful display-list submission.
    display_list_cpu_workspace_budget_bytes: Option<usize>,
    // Reuse direct-path tessellation and triangle staging across calls.
    path_triangles: Vec<GpuTriangle>,
    path_tessellation_scratch: crate::gpu_tessellation::TessellationScratch,
    tessellation_scratch: crate::gpu_tessellation::TessellationScratch,
    _uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    vertex_buffer: wgpu::Buffer,
    vertex_capacity: u64,
    // Retain CPU-side upload storage between frames to avoid repeated allocations.
    vertex_staging: Vec<u8>,
    width: u32,
    height: u32,
}

impl<'a> GpuOffscreenTarget<'a> {
    /// Identity of the adapter this target renders on.
    pub fn adapter_info(&self) -> &GpuAdapterInfo {
        self.context.adapter_info()
    }

    /// Rebuilds this target and its resident texture cache on a replacement
    /// context.
    ///
    /// The off-screen pixels are intentionally cleared: render-target contents
    /// are transient GPU state and are not retained as a recovery source.
    /// Immutable textures currently resident in the cache are retained as CPU
    /// assets and uploaded again. Entries evicted before device loss are not
    /// part of the cache and will be uploaded normally when next drawn.
    ///
    /// This method may be called even when the original context is lost.
    pub fn recreate<'b>(
        &self,
        context: &'b GpuContext,
    ) -> Result<GpuOffscreenTarget<'b>, GpuRenderError> {
        // Replay in LRU order so restoration preserves which entries are
        // most likely to be evicted if the replacement cache is under pressure.
        let retained_textures: Vec<Arc<crate::Texture>> = self
            .texture_cache_lru
            .order
            .values()
            .filter_map(|texture_id| self.texture_cache.get(texture_id))
            .map(|resource| Arc::clone(&resource.source))
            .collect();
        let mut replacement = GpuOffscreenTarget::new_with_antialiasing(
            context,
            self.width,
            self.height,
            self.antialiasing_mode,
        )?;
        replacement.set_texture_cache_budget_bytes(self.texture_cache_budget_bytes);
        replacement.set_display_list_cpu_workspace_budget(self.display_list_cpu_workspace_budget());
        for texture in &retained_textures {
            replacement.ensure_texture_cached(Arc::clone(texture))?;
        }
        Ok(replacement)
    }

    /// Rebuilds this target as an owned target on a replacement context.
    ///
    /// The new target has a 'static lifetime suitable for native event-loop
    /// ownership and restores resident immutable textures from CPU assets.
    pub fn recreate_owned(
        &self,
        context: GpuContext,
    ) -> Result<GpuOffscreenTarget<'static>, GpuRenderError> {
        GpuOffscreenTarget::recreate_from(self, context)
    }

    /// Returns whether WGPU has reported loss of this target's device.
    #[must_use]
    pub fn is_device_lost(&self) -> bool {
        self.context.is_device_lost()
    }

    /// Takes the most recent uncaptured WGPU error reported by this target device.
    ///
    /// Polling dispatches pending backend callbacks before reading the error.
    /// Reading clears the error; device-loss state remains independently
    /// available through `is_device_lost`.
    pub fn take_uncaptured_error(&self) -> Option<String> {
        let _ = self.context._device.poll(wgpu::Maintain::Poll);
        self.context.take_uncaptured_error()
    }

    fn ensure_device_available(&self) -> Result<(), GpuRenderError> {
        self.context
            .device_loss_reason()
            .map_or(Ok(()), |reason| Err(GpuRenderError::DeviceLost(reason)))
    }

    /// Creates an off-screen target using the default per-command antialiasing policy.
    ///
    /// Antialiased geometry uses native MSAA when supported; commands whose
    /// coverage is already generated on the CPU retain that representation.
    pub fn new(context: &'a GpuContext, width: u32, height: u32) -> Result<Self, GpuRenderError> {
        Self::new_with_antialiasing(context, width, height, GpuAntialiasingMode::Multisample)
    }

    /// Creates an off-screen target with an explicit antialiasing policy.
    ///
    /// Multisample executes eligible antialiased geometry in ordered native-MSAA
    /// runs while preserving hard-edge and CPU-coverage runs. CpuCoverage keeps
    /// all rendering single-sample and uses GhostEngine's CPU coverage fallback.
    #[rustfmt::skip]
    pub fn new_with_antialiasing(
        context: &'a GpuContext,
        width: u32,
        height: u32,
        antialiasing: GpuAntialiasingMode,
    ) -> Result<Self, GpuRenderError> {
        Self::new_with_context(context.clone(), width, height, antialiasing)
    }

    fn new_with_context(
        context: GpuContext,
        width: u32,
        height: u32,
        antialiasing: GpuAntialiasingMode,
    ) -> Result<Self, GpuRenderError> {
        let format_flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        let sample_count = select_msaa_sample_count_for_mode(format_flags, antialiasing);
        Self::new_with_context_and_sample_count(context, width, height, antialiasing, sample_count)
    }

    // Keep sample-count selection independently testable from the resource and
    // pipeline construction. Production callers use the adapter-selected
    // wrapper above; tests may force each adapter-supported count end to end.
    fn new_with_context_and_sample_count(
        context: GpuContext,
        width: u32,
        height: u32,
        antialiasing: GpuAntialiasingMode,
        sample_count: u32,
    ) -> Result<Self, GpuRenderError> {
        if let Some(reason) = context.device_loss_reason() {
            return Err(GpuRenderError::DeviceLost(reason));
        }
        validate_target_dimensions(
            width,
            height,
            context._device.limits().max_texture_dimension_2d,
        )?;

        let texture = context._device.create_texture(&wgpu::TextureDescriptor {
            label: Some("GhostEngine 2D off-screen target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        debug_assert!(
            antialiasing == GpuAntialiasingMode::Multisample || sample_count == 1,
            "CPU-coverage mode must use a single-sample target"
        );
        assert!(
            sample_count == 1
                || (sample_count == 4
                    && context
                        ._adapter
                        .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
                        .flags
                        .contains(
                            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE
                        )),
            "WGPU render pipelines support only 1x or 4x multisampling, and 4x must support resolve"
        );
        let multisample_attachment =
            create_multisample_attachment(&context, width, height, sample_count);
        let (multisample_texture, multisample_view) = match multisample_attachment {
            Some((texture, view)) => (Some(texture), Some(view)),
            None => (None, None),
        };

        // Render native MSAA into a transparent overlay and resolve it separately.
        // This avoids seeding every multisample sample from the single-sample
        // target, a path that loses prior pixels on some Metal sample patterns.
        // The resolved premultiplied overlay is composited over the authoritative
        // target in a following pass, preserving the original command order.
        let multisample_resolve_texture = (sample_count > 1).then(|| {
            context._device.create_texture(&wgpu::TextureDescriptor {
                label: Some("GhostEngine resolved MSAA overlay"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        });
        let multisample_resolve_view = multisample_resolve_texture
            .as_ref()
            .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()));

        let shader = context
            ._device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("GhostEngine solid rectangle WGSL"),
                source: wgpu::ShaderSource::Wgsl(
                    r#"
struct Params {
    viewport: vec2<f32>,
    _padding: vec2<f32>,
};

@group(0) @binding(0)
var<uniform> params: Params;

struct VertexInput {
    @location(0) rect: vec4<f32>,
    @location(1) color: vec4<f32>,
};

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn vs_main(
    @builtin(vertex_index) vertex_index: u32,
    input: VertexInput
) -> VertexOutput {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0)
    );
    let pixel_position = input.rect.xy + corners[vertex_index] * input.rect.zw;
    let clip = vec2<f32>(
        (pixel_position.x / params.viewport.x) * 2.0 - 1.0,
        1.0 - (pixel_position.y / params.viewport.y) * 2.0
    );

    var output: VertexOutput;
    output.position = vec4<f32>(clip, 0.0, 1.0);
    output.color = input.color;
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return input.color;
}
"#
                    .into(),
                ),
            });

        let bind_group_layout =
            context
                ._device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("GhostEngine rectangle parameters layout"),
                    entries: &[wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    }],
                });

        let uniform_buffer = context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine rectangle viewport"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let viewport_bytes = viewport_uniform_bytes(width, height);
        context
            ._queue
            .write_buffer(&uniform_buffer, 0, &viewport_bytes);

        const INSTANCE_STRIDE: u64 = 32;
        let vertex_capacity = INSTANCE_STRIDE;
        let vertex_buffer = context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine rectangle instances"),
            size: vertex_capacity,
            usage: wgpu::BufferUsages::VERTEX
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let bind_group = context
            ._device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("GhostEngine rectangle parameters bind group"),
                layout: &bind_group_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buffer.as_entire_binding(),
                }],
            });

        let pipeline_layout =
            context
                ._device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("GhostEngine solid rectangle pipeline layout"),
                    bind_group_layouts: &[&bind_group_layout],
                    push_constant_ranges: &[],
                });
        let vertex_attributes = wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4];
        let pipeline = context
            ._device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("GhostEngine solid rectangle pipeline"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[wgpu::VertexBufferLayout {
                        array_stride: INSTANCE_STRIDE,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &vertex_attributes,
                    }],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    strip_index_format: None,
                    front_face: wgpu::FrontFace::Ccw,
                    cull_mode: None,
                    unclipped_depth: false,
                    polygon_mode: wgpu::PolygonMode::Fill,
                    conservative: false,
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState {
                    count: sample_count,
                    ..Default::default()
                },
                multiview: None,
                cache: None,
            });

        let hard_edge_pipeline =
            context
                ._device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("GhostEngine hard-edge rectangle pipeline"),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[wgpu::VertexBufferLayout {
                            array_stride: INSTANCE_STRIDE,
                            step_mode: wgpu::VertexStepMode::Instance,
                            attributes: &vertex_attributes,
                        }],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some("fs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        strip_index_format: None,
                        front_face: wgpu::FrontFace::Ccw,
                        cull_mode: None,
                        unclipped_depth: false,
                        polygon_mode: wgpu::PolygonMode::Fill,
                        conservative: false,
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState {
                        count: 1,
                        ..Default::default()
                    },
                    multiview: None,
                    cache: None,
                });

        let triangle_shader = context
            ._device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("GhostEngine solid triangle WGSL"),
                source: wgpu::ShaderSource::Wgsl(
                    r#"
struct Params {
    viewport: vec2<f32>,
    _padding: vec2<f32>,
};

@group(0) @binding(0)
var<uniform> params: Params;

struct VertexInput {
    @location(0) position: vec2<f32>,
    @location(1) color: vec4<f32>,
};

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn vs_main(input: VertexInput) -> VertexOutput {
    let clip = vec2<f32>(
        (input.position.x / params.viewport.x) * 2.0 - 1.0,
        1.0 - (input.position.y / params.viewport.y) * 2.0
    );
    var output: VertexOutput;
    output.position = vec4<f32>(clip, 0.0, 1.0);
    output.color = input.color;
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return input.color;
}
"#
                    .into(),
                ),
            });
        let triangle_attributes = wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x4];
        let triangle_pipeline =
            context
                ._device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("GhostEngine solid triangle pipeline"),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &triangle_shader,
                        entry_point: Some("vs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[wgpu::VertexBufferLayout {
                            array_stride: 24,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &triangle_attributes,
                        }],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &triangle_shader,
                        entry_point: Some("fs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        strip_index_format: None,
                        front_face: wgpu::FrontFace::Ccw,
                        cull_mode: None,
                        unclipped_depth: false,
                        polygon_mode: wgpu::PolygonMode::Fill,
                        conservative: false,
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState {
                        count: sample_count,
                        ..Default::default()
                    },
                    multiview: None,
                    cache: None,
                });

        let hard_edge_triangle_pipeline =
            context
                ._device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("GhostEngine hard-edge triangle pipeline"),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &triangle_shader,
                        entry_point: Some("vs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[wgpu::VertexBufferLayout {
                            array_stride: 24,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &triangle_attributes,
                        }],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &triangle_shader,
                        entry_point: Some("fs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        strip_index_format: None,
                        front_face: wgpu::FrontFace::Ccw,
                        cull_mode: None,
                        unclipped_depth: false,
                        polygon_mode: wgpu::PolygonMode::Fill,
                        conservative: false,
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState {
                        count: 1,
                        ..Default::default()
                    },
                    multiview: None,
                    cache: None,
                });

        let texture_bind_group_layout =
            context
                ._device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("GhostEngine sampled texture layout"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                            count: None,
                        },
                    ],
                });
        let texture_shader = context
            ._device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("GhostEngine textured quad WGSL"),
                source: wgpu::ShaderSource::Wgsl(
                    r#"
struct Params { viewport: vec2<f32>, _padding: vec2<f32>, };
@group(0) @binding(0) var<uniform> params: Params;
@group(1) @binding(0) var source_texture: texture_2d<f32>;
@group(1) @binding(1) var source_sampler: sampler;
struct VertexInput {
    @location(0) position: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) uv_bounds: vec4<f32>,
    @location(3) affine_matrix: vec4<f32>,
    @location(4) affine_origin: vec4<f32>,
    @location(5) affine_extent: vec4<f32>,
};
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) uv_bounds: vec4<f32>,
    @location(2) affine_matrix: vec4<f32>,
    @location(3) affine_origin: vec4<f32>,
    @location(4) affine_extent: vec4<f32>,
};
@vertex fn vs_main(input: VertexInput) -> VertexOutput {
    let clip = vec2<f32>(
        (input.position.x / params.viewport.x) * 2.0 - 1.0,
        1.0 - (input.position.y / params.viewport.y) * 2.0
    );
    var output: VertexOutput;
    output.position = vec4<f32>(clip, 0.0, 1.0);
    output.uv = input.uv;
    output.uv_bounds = input.uv_bounds;
    output.affine_matrix = input.affine_matrix;
    output.affine_origin = input.affine_origin;
    output.affine_extent = input.affine_extent;
    return output;
}
@fragment fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    // Affine draws reconstruct the exact local pixel coordinate using the
    // inverse matrix, matching the CPU renderer instead of interpolating UVs.
    if input.affine_extent.w > 0.5 {
        let pixel = input.position.xy;
        let horizontal_x = input.affine_matrix.x * pixel.x;
        let vertical_x = input.affine_matrix.y * pixel.y;
        let horizontal_y = input.affine_matrix.z * pixel.x;
        let vertical_y = input.affine_matrix.w * pixel.y;
        let local_x = (horizontal_x + vertical_x) + input.affine_origin.x;
        let local_y = (horizontal_y + vertical_y) + input.affine_origin.y;
        let local_right = input.affine_origin.z + input.affine_extent.x;
        let local_bottom = input.affine_origin.w + input.affine_extent.y;
        if local_x < input.affine_origin.z || local_x >= local_right ||
           local_y < input.affine_origin.w || local_y >= local_bottom {
            return vec4<f32>(0.0);
        }
        let dimensions = textureDimensions(source_texture);
        let source_x = (local_x - input.affine_origin.z) *
            input.affine_extent.z / input.affine_extent.x;
        let source_y = (local_y - input.affine_origin.w) *
            f32(dimensions.y) / input.affine_extent.y;
        if input.uv_bounds.x < 0.0 {
            let texel = vec2<i32>(floor(vec2<f32>(source_x, source_y)));
            let maximum = vec2<i32>(dimensions) - vec2<i32>(1, 1);
            return textureLoad(source_texture, clamp(texel, vec2<i32>(0, 0), maximum), 0);
        }
        let affine_uv = vec2<f32>(source_x, source_y) / vec2<f32>(dimensions);
        return textureSample(
            source_texture,
            source_sampler,
            clamp(affine_uv, input.uv_bounds.xy, input.uv_bounds.zw)
        );
    }
    // Non-affine draws retain the existing interpolated UV path.
    if input.uv_bounds.x < 0.0 {
        let dimensions = textureDimensions(source_texture);
        let texel = vec2<i32>(floor(input.uv * vec2<f32>(dimensions)));
        let maximum = vec2<i32>(dimensions) - vec2<i32>(1, 1);
        return textureLoad(source_texture, clamp(texel, vec2<i32>(0, 0), maximum), 0);
    }
    let clamped_uv = clamp(input.uv, input.uv_bounds.xy, input.uv_bounds.zw);
    return textureSample(source_texture, source_sampler, clamped_uv);
}
"#
                    .into(),
                ),
            });
        let texture_pipeline_layout =
            context
                ._device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("GhostEngine textured quad pipeline layout"),
                    bind_group_layouts: &[&bind_group_layout, &texture_bind_group_layout],
                    push_constant_ranges: &[],
                });
        let texture_attributes = wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32x2, 2 => Float32x4,
            3 => Float32x4, 4 => Float32x4, 5 => Float32x4
        ];
        let texture_pipeline =
            context
                ._device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("GhostEngine textured quad pipeline"),
                    layout: Some(&texture_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &texture_shader,
                        entry_point: Some("vs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[wgpu::VertexBufferLayout {
                            array_stride: 80,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &texture_attributes,
                        }],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &texture_shader,
                        entry_point: Some("fs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        strip_index_format: None,
                        front_face: wgpu::FrontFace::Ccw,
                        cull_mode: None,
                        unclipped_depth: false,
                        polygon_mode: wgpu::PolygonMode::Fill,
                        conservative: false,
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState {
                        count: sample_count,
                        ..Default::default()
                    },
                    multiview: None,
                    cache: None,
                });
        let hard_edge_texture_pipeline =
            context
                ._device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("GhostEngine hard-edge texture pipeline"),
                    layout: Some(&texture_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &texture_shader,
                        entry_point: Some("vs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[wgpu::VertexBufferLayout {
                            array_stride: 80,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &texture_attributes,
                        }],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &texture_shader,
                        entry_point: Some("fs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        strip_index_format: None,
                        front_face: wgpu::FrontFace::Ccw,
                        cull_mode: None,
                        unclipped_depth: false,
                        polygon_mode: wgpu::PolygonMode::Fill,
                        conservative: false,
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState {
                        count: 1,
                        ..Default::default()
                    },
                    multiview: None,
                    cache: None,
                });
        // Native gradient pipeline: the fragment shader evaluates the gradient
        // equation and samples a shared 4096-entry color table on the GPU.
        let gradient_lookup_bind_group_layout =
            context
                ._device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("GhostEngine gradient lookup storage layout"),
                    entries: &[wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: true },
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    }],
                });
        let gradient_lookup_capacity = 65_536 * 4;
        let gradient_lookup_buffer = context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine gradient lookup colors"),
            size: gradient_lookup_capacity,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let gradient_lookup_bind_group =
            context
                ._device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("GhostEngine gradient lookup bind group"),
                    layout: &gradient_lookup_bind_group_layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: gradient_lookup_buffer.as_entire_binding(),
                    }],
                });
        let gradient_shader = context._device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("GhostEngine native linear radial and conic gradient WGSL"),
            source: wgpu::ShaderSource::Wgsl(r#"
struct Params { viewport: vec2<f32>, _padding: vec2<f32>, };
@group(0) @binding(0) var<uniform> params: Params;
@group(1) @binding(0) var<storage, read> gradient_colors: array<u32>;

struct VertexInput {
    @location(0) rect: vec4<f32>,
    @location(1) inverse_a: vec4<f32>,
    @location(2) inverse_b: vec4<f32>,
    @location(3) local_rect: vec4<f32>,
    @location(4) gradient_params: vec4<f32>,
    @location(5) metadata: vec3<u32>,
};
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) local_position: vec2<f32>,
    @location(1) local_rect: vec4<f32>,
    @location(2) gradient_params: vec4<f32>,
    @location(3) @interpolate(flat) metadata: vec3<u32>,
};
@vertex fn vs_main(
    @builtin(vertex_index) vertex_index: u32,
    input: VertexInput
) -> VertexOutput {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0)
    );
    let pixel = input.rect.xy + corners[vertex_index] * input.rect.zw;
    let clip = vec2<f32>(
        (pixel.x / params.viewport.x) * 2.0 - 1.0,
        1.0 - (pixel.y / params.viewport.y) * 2.0
    );
    let local = vec2<f32>(
        input.inverse_a.x * pixel.x + input.inverse_a.y * pixel.y + input.inverse_a.z,
        input.inverse_a.w * pixel.x + input.inverse_b.x * pixel.y + input.inverse_b.y
    );
    var output: VertexOutput;
    output.position = vec4<f32>(clip, 0.0, 1.0);
    output.local_position = local;
    output.local_rect = input.local_rect;
    output.gradient_params = input.gradient_params;
    output.metadata = input.metadata;
    return output;
}
@fragment fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let local = input.local_position;
    let bounds = input.local_rect;
    if (local.x < bounds.x || local.y < bounds.y ||
        local.x >= bounds.x + bounds.z || local.y >= bounds.y + bounds.w) {
        discard;
    }
    var position = 0.0;
    if (input.metadata.y == 0u) {
        let direction = input.gradient_params.zw - input.gradient_params.xy;
        let length_squared = dot(direction, direction);
        if (length_squared > 1.1920929e-7) {
            position = clamp(dot(local - input.gradient_params.xy, direction) / length_squared, 0.0, 1.0);
        }
    } else if (input.metadata.y == 1u) {
        let delta = local - input.gradient_params.xy;
        let radius_squared = input.gradient_params.z;
        // A positive radius can square to zero through underflow. The CPU
        // renderer treats every pixel as outside that collapsed radius, so
        // select the final stop instead of producing 0/0 or NaN here.
        if (radius_squared > 0.0) {
            position = clamp(dot(delta, delta) / radius_squared, 0.0, 1.0);
        } else {
            position = 1.0;
        }
    } else if (input.metadata.y == 3u) {
        // The local rectangle is the capsule's axis-aligned bounds expanded
        // by radius, so recover radius without another instance attribute.
        let segment = input.gradient_params.zw - input.gradient_params.xy;
        let segment_length_squared = dot(segment, segment);
        if (segment_length_squared <= 1.1920929e-7) {
            discard;
        }
        let radius_x = (bounds.z - abs(segment.x)) * 0.5;
        let radius_y = (bounds.w - abs(segment.y)) * 0.5;
        let radius = max(radius_x, radius_y);
        if (radius <= 0.0) {
            discard;
        }
        let along = clamp(dot(local - input.gradient_params.xy, segment) /
                          segment_length_squared, 0.0, 1.0);
        let closest = input.gradient_params.xy + segment * along;
        let delta = local - closest;
        if (dot(delta, delta) > radius * radius) {
            discard;
        }
    } else {
        let delta = local - input.gradient_params.xy;
        let angle = atan2(delta.y, delta.x);
        let tau = 6.283185307179586;
        position = fract((angle - input.gradient_params.z) / tau);
    }
    let lookup_size = input.metadata.z;
    let index = min(u32(position * f32(lookup_size - 1u) + 0.5), lookup_size - 1u);
    let packed = gradient_colors[input.metadata.x + index];
    return vec4<f32>(
        f32(packed & 255u),
        f32((packed >> 8u) & 255u),
        f32((packed >> 16u) & 255u),
        f32((packed >> 24u) & 255u)
    ) / 255.0;
}
"#.into()),
        });
        let gradient_pipeline_layout =
            context
                ._device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("GhostEngine native gradient pipeline layout"),
                    bind_group_layouts: &[&bind_group_layout, &gradient_lookup_bind_group_layout],
                    push_constant_ranges: &[],
                });
        let gradient_attributes = wgpu::vertex_attr_array![
            0 => Float32x4, 1 => Float32x4, 2 => Float32x4,
            3 => Float32x4, 4 => Float32x4, 5 => Uint32x3
        ];
        let gradient_pipeline =
            context
                ._device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("GhostEngine native gradient pipeline"),
                    layout: Some(&gradient_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &gradient_shader,
                        entry_point: Some("vs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[wgpu::VertexBufferLayout {
                            array_stride: 92,
                            step_mode: wgpu::VertexStepMode::Instance,
                            attributes: &gradient_attributes,
                        }],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &gradient_shader,
                        entry_point: Some("fs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        strip_index_format: None,
                        front_face: wgpu::FrontFace::Ccw,
                        cull_mode: None,
                        unclipped_depth: false,
                        polygon_mode: wgpu::PolygonMode::Fill,
                        conservative: false,
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState {
                        count: sample_count,
                        ..Default::default()
                    },
                    multiview: None,
                    cache: None,
                });
        let hard_edge_gradient_pipeline =
            context
                ._device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("GhostEngine hard-edge gradient pipeline"),
                    layout: Some(&gradient_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &gradient_shader,
                        entry_point: Some("vs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[wgpu::VertexBufferLayout {
                            array_stride: 92,
                            step_mode: wgpu::VertexStepMode::Instance,
                            attributes: &gradient_attributes,
                        }],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &gradient_shader,
                        entry_point: Some("fs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        strip_index_format: None,
                        front_face: wgpu::FrontFace::Ccw,
                        cull_mode: None,
                        unclipped_depth: false,
                        polygon_mode: wgpu::PolygonMode::Fill,
                        conservative: false,
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState {
                        count: 1,
                        ..Default::default()
                    },
                    multiview: None,
                    cache: None,
                });
        let multisample_composite_shader =
            context
                ._device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("GhostEngine MSAA overlay composite WGSL"),
                    source: wgpu::ShaderSource::Wgsl(
                        r#"
@group(0) @binding(0) var overlay_texture: texture_2d<f32>;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    let positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0)
    );
    let uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(2.0, 1.0),
        vec2<f32>(0.0, -1.0)
    );
    var output: VertexOutput;
    output.position = vec4<f32>(positions[index], 0.0, 1.0);
    output.uv = uvs[index];
    return output;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let dimensions = vec2<f32>(textureDimensions(overlay_texture));
    let coordinate = vec2<i32>(input.uv * dimensions);
    let overlay = textureLoad(overlay_texture, coordinate, 0);
    if (overlay.a <= 0.0) {
        discard;
    }
    return overlay;
}
"#
                        .into(),
                    ),
                });
        let multisample_composite_bind_group_layout =
            context
                ._device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("GhostEngine MSAA overlay composite layout"),
                    entries: &[wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: false },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    }],
                });
        let multisample_composite_bind_group =
            multisample_resolve_view.as_ref().map(|resolve_view| {
                context
                    ._device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("GhostEngine MSAA overlay composite bind group"),
                        layout: &multisample_composite_bind_group_layout,
                        entries: &[wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(resolve_view),
                        }],
                    })
            });
        let multisample_composite_pipeline_layout =
            context
                ._device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("GhostEngine MSAA overlay composite pipeline layout"),
                    bind_group_layouts: &[&multisample_composite_bind_group_layout],
                    push_constant_ranges: &[],
                });
        let premultiplied_overlay_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
        };
        let multisample_composite_pipeline =
            context
                ._device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("GhostEngine MSAA overlay composite pipeline"),
                    layout: Some(&multisample_composite_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &multisample_composite_shader,
                        entry_point: Some("vs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &multisample_composite_shader,
                        entry_point: Some("fs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: Some(premultiplied_overlay_blend),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview: None,
                    cache: None,
                });

        let gradient_vertex_buffer = context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine gradient instances"),
            size: 92,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let texture_vertex_buffer = context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine textured quad vertices"),
            size: INITIAL_TEXTURE_VERTEX_CAPACITY,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        const TRIANGLE_VERTEX_STRIDE: u64 = 24;
        let triangle_vertex_capacity = TRIANGLE_VERTEX_STRIDE * 3;
        let triangle_vertex_buffer = context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine triangle vertices"),
            size: triangle_vertex_capacity,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            context,
            _context_lifetime: PhantomData,
            target_id: NEXT_GPU_TARGET_ID.fetch_add(1, Ordering::Relaxed),
            uploaded_frame_id: None,
            gpu_timing_enabled: false,
            gpu_timer: None,
            texture_generation: 1,
            _texture: texture,
            view,
            _multisample_texture: multisample_texture,
            multisample_view,
            sample_count,
            antialiasing_mode: antialiasing,
            pipeline,
            hard_edge_pipeline,
            triangle_pipeline,
            hard_edge_triangle_pipeline,
            texture_pipeline,
            hard_edge_texture_pipeline,
            gradient_pipeline,
            hard_edge_gradient_pipeline,
            _multisample_resolve_texture: multisample_resolve_texture,
            multisample_resolve_view,
            multisample_composite_pipeline,
            multisample_composite_bind_group_layout,
            multisample_composite_bind_group,
            gradient_lookup_bind_group_layout,
            gradient_lookup_buffer,
            gradient_lookup_bind_group,
            gradient_lookup_capacity,
            gradient_vertex_buffer,
            gradient_vertex_capacity: 92,
            gradient_vertex_staging: Vec::new(),
            gradient_lookup_staging: Vec::new(),
            gradient_lookup_cache: HashMap::new(),
            gradient_required_lookups: HashMap::new(),
            gradient_lookup_used_bytes: 0,
            texture_bind_group_layout,
            texture_vertex_buffer,
            texture_vertex_capacity: INITIAL_TEXTURE_VERTEX_CAPACITY,
            texture_vertex_staging: Vec::with_capacity(INITIAL_TEXTURE_VERTEX_CAPACITY as usize),
            texture_cache: HashMap::new(),
            texture_upload_staging: Vec::new(),
            texture_budget_ids: HashSet::new(),
            texture_cache_lru: TextureLru::default(),
            texture_cache_bytes: 0,
            pending_texture_upload_bytes: 0,
            pending_texture_cache_hits: 0,
            pending_texture_cache_misses: 0,
            pending_texture_cache_evictions: 0,
            texture_cache_budget_bytes: 256 * 1024 * 1024,
            triangle_vertex_buffer,
            triangle_vertex_capacity,
            triangle_vertex_staging: Vec::new(),
            display_list_triangles: Vec::new(),
            display_list_textures: Vec::new(),
            display_list_gradients: Vec::new(),
            display_list_rectangles: Vec::new(),
            display_list_batches: Vec::new(),
            last_display_list_stats: GpuFrameStats::default(),
            #[cfg(test)]
            capture_pre_msaa_pixel: false,
            #[cfg(test)]
            last_pre_msaa_pixel: None,
            #[cfg(test)]
            last_pre_msaa_rectangle_gpu_instance: None,
            #[cfg(test)]
            last_pre_msaa_rectangle_range: None,
            #[cfg(test)]
            pre_msaa_hard_edge_runs: 0,
            readback_buffer: Mutex::new(GpuReadbackBuffer::default()),
            display_list_antialias_scratch: crate::display_list::GpuAntialiasScratch::default(),
            display_list_text_layer: None,
            display_list_text_texture: None,
            display_list_text_layer_dirty_bounds: None,
            display_list_text_texture_scratch: crate::texture::TextureDrawScratch::default(),
            display_list_text_stroke_scratch: crate::stroke::StrokeScratch::default(),
            display_list_cpu_workspace_budget_bytes: None,
            path_triangles: Vec::new(),
            path_tessellation_scratch: crate::gpu_tessellation::TessellationScratch::default(),
            tessellation_scratch: crate::gpu_tessellation::TessellationScratch::default(),
            _uniform_buffer: uniform_buffer,
            bind_group,
            vertex_buffer,
            vertex_capacity,
            vertex_staging: Vec::new(),
            width,
            height,
        })
    }

    /// Returns this target's unique identifier within the process.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.target_id
    }

    /// Returns whether GPU execution timing is available on this device.
    #[must_use]
    pub fn gpu_timing_supported(&self) -> bool {
        self.context.supports_gpu_timing()
    }

    /// Enables or disables per-frame GPU execution timing for
    /// [`Self::render_display_list`]. Returns the effective state: `false`
    /// when the device has no timestamp-query support (rendering is unaffected).
    ///
    /// Timing never blocks rendering. Results arrive one or more frames later;
    /// read them with [`Self::last_gpu_execution_time_ns`].
    pub fn set_gpu_timing_enabled(&mut self, enabled: bool) -> bool {
        let effective = enabled && self.gpu_timing_supported();
        self.gpu_timing_enabled = effective;
        if !effective {
            self.gpu_timer = None;
        }
        effective
    }

    /// Returns the most recent completed GPU execution time in nanoseconds,
    /// spanning every pass of one display-list frame. Non-blocking; `None`
    /// until a timed frame has completed or when timing is unsupported/disabled.
    pub fn last_gpu_execution_time_ns(&mut self) -> Option<u64> {
        let period = self.context.timestamp_period_ns;
        let _ = self.context._device.poll(wgpu::Maintain::Poll);
        let timer = self.gpu_timer.as_mut()?;
        timer.collect(period);
        timer.last_ns
    }

    /// Blocks until the in-flight timing readback completes, then returns it.
    /// Intended for benchmarks and tests, not for the render loop.
    pub fn wait_gpu_execution_time_ns(&mut self) -> Option<u64> {
        let period = self.context.timestamp_period_ns;
        let _ = self.context._device.poll(wgpu::Maintain::Wait);
        let timer = self.gpu_timer.as_mut()?;
        timer.collect(period);
        timer.last_ns
    }

    fn begin_gpu_timing(&mut self, encoder: &mut wgpu::CommandEncoder) -> bool {
        if !self.gpu_timing_enabled {
            return false;
        }
        let period = self.context.timestamp_period_ns;
        let _ = self.context._device.poll(wgpu::Maintain::Poll);
        let device = &self.context._device;
        let timer = self
            .gpu_timer
            .get_or_insert_with(|| GpuFrameTimer::new(device));
        timer.collect(period);
        if timer.pending.is_some() {
            // Previous result still in flight: skip this frame instead of blocking.
            return false;
        }
        encoder.write_timestamp(&timer.query_set, 0);
        timer.submitted = true;
        true
    }

    fn end_gpu_timing(&mut self, encoder: &mut wgpu::CommandEncoder) {
        if let Some(timer) = self.gpu_timer.as_ref() {
            encoder.write_timestamp(&timer.query_set, 1);
            encoder.resolve_query_set(&timer.query_set, 0..2, &timer.resolve, 0);
            encoder.copy_buffer_to_buffer(
                &timer.resolve,
                0,
                &timer.readback,
                0,
                GpuFrameTimer::BYTES,
            );
        }
    }

    fn start_gpu_timing_readback(&mut self) {
        if let Some(timer) = self.gpu_timer.as_mut() {
            let (sender, receiver) = std::sync::mpsc::channel();
            timer
                .readback
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    let _ = sender.send(result);
                });
            timer.pending = Some(receiver);
        }
    }

    /// Returns statistics from the most recently completed display-list submission.
    ///
    /// The counters are useful for profiling upload volume, cache behavior and
    /// batching. CPU wall-clock fields separate display-list translation from
    /// resource preparation/encoding/submission; they do not measure GPU execution
    /// or presentation latency (see [`Self::last_gpu_execution_time_ns`] for that).
    #[must_use]
    pub fn last_display_list_stats(&self) -> GpuFrameStats {
        self.last_display_list_stats
    }

    /// Returns logical CPU bytes retained by the display-list text fallback.
    ///
    /// This includes the reusable text framebuffer, shaped-glyph atlas buffers,
    /// and texture/stroke rasterization workspaces. It excludes FontFace glyph caches,
    /// allocator metadata and GPU allocations. Inspect FontFace::glyph_cache_stats
    /// and configure those independent caches through set_glyph_cache_budget.
    #[must_use]
    pub fn display_list_cpu_workspace_bytes(&self) -> usize {
        display_list_cpu_workspace_bytes(
            self.display_list_text_layer.as_ref(),
            self.display_list_text_texture.as_ref(),
            &self.display_list_text_texture_scratch,
            &self.display_list_text_stroke_scratch,
        )
    }

    /// Sets an optional retained-memory budget for the CPU text fallback.
    ///
    /// When enabled, the target trims its retained text workspace after every
    /// successful display-list submission. A budget smaller than the full-target
    /// framebuffer can cause that framebuffer to be recreated on subsequent
    /// text frames; leave the budget disabled for maximum allocation reuse.
    /// Setting `None` disables automatic trimming without releasing storage.
    pub fn set_display_list_cpu_workspace_budget(&mut self, budget_bytes: Option<usize>) {
        self.display_list_cpu_workspace_budget_bytes = budget_bytes;
        if let Some(budget) = budget_bytes {
            self.trim_display_list_cpu_workspace_to_budget(budget);
        }
    }

    /// Returns the configured automatic CPU text-workspace budget, if any.
    #[must_use]
    pub fn display_list_cpu_workspace_budget(&self) -> Option<usize> {
        self.display_list_cpu_workspace_budget_bytes
    }

    /// Releases all CPU-side text fallback storage retained by this target.
    ///
    /// Text rendering remains available; the next text frame recreates the
    /// framebuffer and scratch allocations on demand.
    pub fn release_display_list_cpu_workspace(&mut self) -> usize {
        let before = self.display_list_cpu_workspace_bytes();
        self.display_list_text_layer = None;
        self.display_list_text_texture = None;
        self.display_list_text_layer_dirty_bounds = None;
        self.display_list_text_texture_scratch.release();
        self.display_list_text_stroke_scratch.release();
        before.saturating_sub(self.display_list_cpu_workspace_bytes())
    }

    /// Reduces retained CPU text workspace to the supplied logical byte budget.
    ///
    /// The full-target framebuffer is dropped when it alone exceeds the budget.
    /// Remaining budget is shared by glyph-atlas, texture and stroke scratch storage.
    /// This is an explicit memory-pressure operation; normal rendering keeps
    /// allocations reusable to avoid repeated allocation churn.
    pub fn trim_display_list_cpu_workspace_to_budget(&mut self, budget_bytes: usize) -> usize {
        let released = trim_display_list_cpu_workspace(
            &mut self.display_list_text_layer,
            &mut self.display_list_text_texture,
            &mut self.display_list_text_texture_scratch,
            &mut self.display_list_text_stroke_scratch,
            budget_bytes,
        );
        if self.display_list_text_layer.is_none() {
            self.display_list_text_layer_dirty_bounds = None;
        }
        released
    }

    /// Releases reusable CPU staging and translated display-list vector capacity.
    ///
    /// Call between frames (for example after unloading a large scene) to return
    /// peak-frame CPU allocations. GPU buffers and resource caches remain intact;
    /// the next render repopulates these vectors and may allocate again.
    /// Returns released vector capacity in bytes; allocator metadata and internal
    /// tessellation, antialias and text-sampling scratch capacities are excluded
    /// from this estimate.
    pub fn release_display_list_staging(&mut self) -> usize {
        let mut released = 0_usize;
        released = released.saturating_add(release_vec_capacity(&mut self.gradient_vertex_staging));
        released = released.saturating_add(release_vec_capacity(&mut self.gradient_lookup_staging));
        released = released.saturating_add(release_vec_capacity(&mut self.texture_vertex_staging));
        released = released.saturating_add(release_vec_capacity(&mut self.texture_upload_staging));
        released = released.saturating_add(release_vec_capacity(&mut self.triangle_vertex_staging));
        released = released.saturating_add(release_vec_capacity(&mut self.display_list_triangles));
        released = released.saturating_add(release_vec_capacity(&mut self.display_list_textures));
        released = released.saturating_add(release_vec_capacity(&mut self.display_list_gradients));
        released = released.saturating_add(release_vec_capacity(&mut self.display_list_rectangles));
        released = released.saturating_add(release_vec_capacity(&mut self.display_list_batches));
        released = released.saturating_add(release_vec_capacity(&mut self.path_triangles));
        released = released.saturating_add(release_vec_capacity(&mut self.vertex_staging));
        self.path_tessellation_scratch.release();
        self.tessellation_scratch.release();
        self.display_list_antialias_scratch.release();
        self.display_list_text_texture_scratch.release();
        self.display_list_text_stroke_scratch.release();
        released
    }

    /// Renders supported display-list primitives in their original order.
    ///
    /// Rectangle-compatible runs stay instanced; complex paths use triangle
    /// geometry. Both buffers are uploaded before one render pass, where the
    /// pipeline switches only at run boundaries.
    pub fn render_display_list(
        &mut self,
        display_list: &crate::DisplayList,
    ) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        let mut rectangles = core::mem::take(&mut self.display_list_rectangles);
        let mut triangles = core::mem::take(&mut self.display_list_triangles);
        let mut textures = core::mem::take(&mut self.display_list_textures);
        let mut gradients = core::mem::take(&mut self.display_list_gradients);
        let mut batches = core::mem::take(&mut self.display_list_batches);
        let translation_started = Instant::now();
        let translation = display_list.gpu_mixed_batches_into(
            self.width,
            self.height,
            self.sample_count > 1,
            &mut rectangles,
            &mut triangles,
            &mut textures,
            &mut gradients,
            &mut batches,
            &mut self.tessellation_scratch,
            &mut self.display_list_antialias_scratch,
            &mut self.display_list_text_layer,
            &mut self.display_list_text_layer_dirty_bounds,
            &mut self.display_list_text_texture,
            &mut self.display_list_text_texture_scratch,
            &mut self.display_list_text_stroke_scratch,
        );
        let cpu_translation_time_ns =
            u64::try_from(translation_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let result = translation.and_then(|clear_color| {
            self.render_mixed_batches(GpuMixedBatchInput {
                rectangles: &rectangles,
                triangles: &triangles,
                textures: &textures,
                gradients: &gradients,
                batches: &batches,
                clear_color,
                cpu_translation_time_ns,
                retained_frame_id: None,
            })
        });
        self.display_list_rectangles = rectangles;
        self.display_list_triangles = triangles;
        // The target's retained text texture owns the reusable CPU copy. Do
        // not keep an additional Arc alive through the per-frame draw stream;
        // its capacity remains reusable after clearing the elements.
        textures.clear();
        self.display_list_textures = textures;
        self.display_list_gradients = gradients;
        self.display_list_batches = batches;
        result
    }

    /// Translates a display list once into a reusable [`GpuPreparedFrame`]
    /// for this target's size and antialiasing configuration.
    ///
    /// Nothing is drawn. Pair with [`Self::render_prepared_frame`] to redraw
    /// an unchanged frame without paying the CPU translation cost again.
    pub fn prepare_display_list(
        &mut self,
        display_list: &crate::DisplayList,
    ) -> Result<GpuPreparedFrame, GpuRenderError> {
        self.ensure_device_available()?;
        let mut frame = GpuPreparedFrame {
            id: NEXT_GPU_PREPARED_FRAME_ID.fetch_add(1, Ordering::Relaxed),
            width: self.width,
            height: self.height,
            multisampled: self.sample_count > 1,
            rectangles: Vec::new(),
            triangles: Vec::new(),
            textures: Vec::new(),
            gradients: Vec::new(),
            batches: Vec::new(),
            clear_color: GpuColor::from(crate::Color::TRANSPARENT),
        };
        frame.clear_color = display_list.gpu_mixed_batches_into(
            self.width,
            self.height,
            frame.multisampled,
            &mut frame.rectangles,
            &mut frame.triangles,
            &mut frame.textures,
            &mut frame.gradients,
            &mut frame.batches,
            &mut self.tessellation_scratch,
            &mut self.display_list_antialias_scratch,
            &mut self.display_list_text_layer,
            &mut self.display_list_text_layer_dirty_bounds,
            &mut self.display_list_text_texture,
            &mut self.display_list_text_texture_scratch,
            &mut self.display_list_text_stroke_scratch,
        )?;
        Ok(frame)
    }

    /// Draws a frame created by [`Self::prepare_display_list`] without
    /// retranslating it. The reported `cpu_translation_time_ns` is zero.
    ///
    /// Returns [`GpuRenderError::PreparedFrameMismatch`] when the target was
    /// resized or uses a different sample count since preparation.
    pub fn render_prepared_frame(
        &mut self,
        frame: &GpuPreparedFrame,
    ) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        if frame.width != self.width
            || frame.height != self.height
            || frame.multisampled != (self.sample_count > 1)
        {
            return Err(GpuRenderError::PreparedFrameMismatch);
        }
        self.render_mixed_batches(GpuMixedBatchInput {
            rectangles: &frame.rectangles,
            triangles: &frame.triangles,
            textures: &frame.textures,
            gradients: &frame.gradients,
            batches: &frame.batches,
            clear_color: frame.clear_color,
            cpu_translation_time_ns: 0,
            retained_frame_id: Some(frame.id),
        })
    }

    #[rustfmt::skip]
    fn render_mixed_batches(
        &mut self,
        input: GpuMixedBatchInput<'_>,
    ) -> Result<(), GpuRenderError> {
        let GpuMixedBatchInput {
            rectangles,
            triangles,
            textures,
            gradients,
            batches,
            clear_color,
            cpu_translation_time_ns,
            retained_frame_id,
        } = input;
        let prepare_started = Instant::now();
        if !clear_color.is_valid() {
            return Err(GpuRenderError::InvalidColor);
        }
        validate_display_list_batches(rectangles.len(), triangles.len(), textures.len(), gradients.len(), batches)?;
        for instance in rectangles {
            if !instance.rect.is_valid() {
                return Err(GpuRenderError::InvalidRectangle);
            }
            if !instance.color.is_valid() {
                return Err(GpuRenderError::InvalidColor);
            }
        }
        for triangle in triangles {
            if !triangle.is_valid() {
                return Err(GpuRenderError::InvalidTriangle);
            }
        }

        const RECT_STRIDE: u64 = 32;
        const TRIANGLE_VERTEX_STRIDE: u64 = 24;
        let max_buffer_size = self.context._device.limits().max_buffer_size;
        let rectangle_bytes = u64::try_from(rectangles.len())
            .ok()
            .and_then(|count| count.checked_mul(RECT_STRIDE))
            .ok_or(GpuRenderError::BatchTooLarge {
                requested_bytes: u64::MAX,
                limit_bytes: max_buffer_size,
            })?;
        let triangle_vertices = u64::try_from(triangles.len())
            .ok()
            .and_then(|count| count.checked_mul(3))
            .ok_or(GpuRenderError::BatchTooLarge {
                requested_bytes: u64::MAX,
                limit_bytes: max_buffer_size,
            })?;
        let triangle_bytes = triangle_vertices
            .checked_mul(TRIANGLE_VERTEX_STRIDE)
            .ok_or(GpuRenderError::BatchTooLarge {
                requested_bytes: u64::MAX,
                limit_bytes: max_buffer_size,
            })?;
        if rectangle_bytes > max_buffer_size || triangle_bytes > max_buffer_size {
            return Err(GpuRenderError::BatchTooLarge {
                requested_bytes: rectangle_bytes.max(triangle_bytes),
                limit_bytes: max_buffer_size,
            });
        }
        let rectangle_count =
            u32::try_from(rectangles.len()).map_err(|_| GpuRenderError::BatchTooLarge {
                requested_bytes: rectangle_bytes,
                limit_bytes: max_buffer_size,
            })?;
        let triangle_vertex_count =
            u32::try_from(triangle_vertices).map_err(|_| GpuRenderError::BatchTooLarge {
                requested_bytes: triangle_bytes,
                limit_bytes: max_buffer_size,
            })?;

        let mut buffer_reallocations = 0_u64;
        // Replaying the same prepared frame leaves the vertex buffers untouched
        // since its last upload, so staging and the buffer writes are skipped.
        let skip_vertex_upload =
            retained_frame_id.is_some() && retained_frame_id == self.uploaded_frame_id;
        if !skip_vertex_upload {
            self.uploaded_frame_id = None;
        }
        if rectangle_count > 0 && !skip_vertex_upload {
            let capacity =
                usize::try_from(rectangle_bytes).map_err(|_| GpuRenderError::BatchTooLarge {
                    requested_bytes: rectangle_bytes,
                    limit_bytes: max_buffer_size.min(usize::MAX as u64),
                })?;
            self.vertex_staging.clear();
            self.vertex_staging.try_reserve(capacity).map_err(|_| {
                GpuRenderError::AllocationFailed {
                    requested_bytes: capacity,
                }
            })?;
            for instance in rectangles {
                let values = [
                    instance.rect.x,
                    instance.rect.y,
                    instance.rect.width,
                    instance.rect.height,
                    instance.color.red,
                    instance.color.green,
                    instance.color.blue,
                    instance.color.alpha,
                ];
                let mut bytes = [0_u8; RECT_STRIDE as usize];
                for (chunk, value) in bytes.chunks_exact_mut(4).zip(values) {
                    chunk.copy_from_slice(&value.to_ne_bytes());
                }
                self.vertex_staging.extend_from_slice(&bytes);
            }
            if rectangle_bytes > self.vertex_capacity {
                buffer_reallocations = buffer_reallocations.saturating_add(1);
                let new_capacity =
                    next_gpu_buffer_capacity(self.vertex_capacity, rectangle_bytes, max_buffer_size)?;
                self.vertex_buffer = self.context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine expanded mixed rectangle buffer"),
            size: new_capacity,
            usage: wgpu::BufferUsages::VERTEX
                        | wgpu::BufferUsages::COPY_DST
                        | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                });
                self.vertex_capacity = new_capacity;
            }
            self.context
                ._queue
                .write_buffer(&self.vertex_buffer, 0, &self.vertex_staging);
        }

        if triangle_vertex_count > 0 && !skip_vertex_upload {
            let capacity =
                usize::try_from(triangle_bytes).map_err(|_| GpuRenderError::BatchTooLarge {
                    requested_bytes: triangle_bytes,
                    limit_bytes: max_buffer_size.min(usize::MAX as u64),
                })?;
            self.triangle_vertex_staging.clear();
            self.triangle_vertex_staging
                .try_reserve(capacity)
                .map_err(|_| GpuRenderError::AllocationFailed {
                    requested_bytes: capacity,
                })?;
            for triangle in triangles {
                for point in triangle.points {
                    let values = [
                        point.x,
                        point.y,
                        triangle.color.red,
                        triangle.color.green,
                        triangle.color.blue,
                        triangle.color.alpha,
                    ];
                    let mut bytes = [0_u8; TRIANGLE_VERTEX_STRIDE as usize];
                    for (chunk, value) in bytes.chunks_exact_mut(4).zip(values) {
                        chunk.copy_from_slice(&value.to_ne_bytes());
                    }
                    self.triangle_vertex_staging.extend_from_slice(&bytes);
                }
            }
            if triangle_bytes > self.triangle_vertex_capacity {
                buffer_reallocations = buffer_reallocations.saturating_add(1);
                let new_capacity = next_gpu_buffer_capacity(
                    self.triangle_vertex_capacity,
                    triangle_bytes,
                    max_buffer_size,
                )?;
                self.triangle_vertex_buffer =
                    self.context._device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("GhostEngine expanded mixed triangle buffer"),
                        size: new_capacity,
                        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                self.triangle_vertex_capacity = new_capacity;
            }
            self.context._queue.write_buffer(
                &self.triangle_vertex_buffer,
                0,
                &self.triangle_vertex_staging,
            );
        }
        self.uploaded_frame_id = retained_frame_id;

        let texture_vertex_count = textures.iter().try_fold(0_u64, |total, draw| {
            total.checked_add(u64::from(draw.vertex_count))
        }).ok_or(GpuRenderError::BatchTooLarge {
            requested_bytes: u64::MAX,
            limit_bytes: max_buffer_size,
        })?;
        let texture_bytes = texture_vertex_count
            .checked_mul(TEXTURE_VERTEX_STRIDE)
            .ok_or(GpuRenderError::BatchTooLarge {
                requested_bytes: u64::MAX,
                limit_bytes: max_buffer_size,
            })?;
        if texture_bytes > max_buffer_size {
            return Err(GpuRenderError::BatchTooLarge {
                requested_bytes: texture_bytes,
                limit_bytes: max_buffer_size,
            });
        }
        // Validate draw indices before opening the pass so no fallible
        // conversion can bypass restoration of the temporary cache budget.
        let texture_vertex_count_u32 = u32::try_from(texture_vertex_count).map_err(|_| {
            GpuRenderError::BatchTooLarge {
                requested_bytes: texture_bytes,
                limit_bytes: max_buffer_size,
            }
        })?;
        const GRADIENT_INSTANCE_STRIDE: u64 = 92;
        const GRADIENT_LOOKUP_ENTRY_STRIDE: usize = 4;
        let gradient_vertex_bytes = u64::try_from(gradients.len())
            .ok()
            .and_then(|count| count.checked_mul(GRADIENT_INSTANCE_STRIDE))
            .ok_or(GpuRenderError::BatchTooLarge {
                requested_bytes: u64::MAX,
                limit_bytes: max_buffer_size,
            })?;
        let max_storage_bytes = u64::from(self.context._device.limits().max_storage_buffer_binding_size)
            .min(max_buffer_size);
        if gradient_vertex_bytes > max_buffer_size {
            return Err(GpuRenderError::BatchTooLarge {
                requested_bytes: gradient_vertex_bytes,
                limit_bytes: max_buffer_size,
            });
        }
        self.gradient_vertex_staging.clear();
        self.gradient_lookup_staging.clear();
        self.gradient_required_lookups.clear();
        self.gradient_required_lookups
            .try_reserve(gradients.len())
            .map_err(|_| GpuRenderError::AllocationFailed {
                requested_bytes: gradients
                    .len()
                    .saturating_mul(core::mem::size_of::<(usize, Arc<[crate::Color]>)>()),
            })?;
        let vertex_capacity = usize::try_from(gradient_vertex_bytes).map_err(|_| {
            GpuRenderError::BatchTooLarge {
                requested_bytes: gradient_vertex_bytes,
                limit_bytes: max_buffer_size.min(usize::MAX as u64),
            }
        })?;
        self.gradient_vertex_staging.try_reserve(vertex_capacity).map_err(|_| {
            GpuRenderError::AllocationFailed { requested_bytes: vertex_capacity }
        })?;
        for draw in gradients {
            let valid_lookup_size = match draw.kind {
                GpuGradientKind::Capsule => draw.lookup.len() == 1,
                GpuGradientKind::Linear | GpuGradientKind::Radial | GpuGradientKind::Conic => {
                    matches!(draw.lookup.len(), 4096 | 65_536)
                }
            };
            if !draw.destination.is_valid()
                || !draw.inverse_transform.is_finite()
                || !draw.local_rect.iter().chain(draw.params.iter()).all(|value| value.is_finite())
                || !valid_lookup_size
            {
                return Err(GpuRenderError::InvalidRectangle);
            }
            let lookup_id = Arc::as_ptr(&draw.lookup) as *const crate::Color as usize;
            self.gradient_required_lookups
                .entry(lookup_id)
                .or_insert_with(|| draw.lookup.clone());
        }

        // Retain uploaded LUTs across frames. The bounded append-only atlas avoids
        // per-frame transfers; when its budget is exhausted it is rebuilt from the
        // tables referenced by the current frame. Cached Arcs prevent pointer reuse.
        let mut missing_lookup_bytes = 0_u64;
        let mut missing_lookup_count = 0_usize;
        for (lookup_id, lookup) in &self.gradient_required_lookups {
            if !self.gradient_lookup_cache.contains_key(lookup_id) {
                let bytes = u64::try_from(lookup.len())
                    .ok()
                    .and_then(|length| length.checked_mul(GRADIENT_LOOKUP_ENTRY_STRIDE as u64))
                    .ok_or(GpuRenderError::BatchTooLarge {
                        requested_bytes: u64::MAX,
                        limit_bytes: max_storage_bytes,
                    })?;
                missing_lookup_bytes = missing_lookup_bytes.checked_add(bytes).ok_or(
                    GpuRenderError::BatchTooLarge {
                        requested_bytes: u64::MAX,
                        limit_bytes: max_storage_bytes,
                    },
                )?;
                missing_lookup_count += 1;
            }
        }
        // The adapter's storage binding limit is the hard upper bound; avoid
        // imposing an arbitrary lower cap that could reject otherwise valid frames.
        let cache_budget = max_storage_bytes;
        if self.gradient_lookup_used_bytes.saturating_add(missing_lookup_bytes) > cache_budget {
            self.gradient_lookup_cache.clear();
            self.gradient_lookup_used_bytes = 0;
            missing_lookup_count = self.gradient_required_lookups.len();
            missing_lookup_bytes = self.gradient_required_lookups.values().try_fold(0_u64, |total, lookup| {
                let bytes = u64::try_from(lookup.len())
                    .ok()
                    .and_then(|length| length.checked_mul(GRADIENT_LOOKUP_ENTRY_STRIDE as u64))
                    .ok_or(GpuRenderError::BatchTooLarge {
                        requested_bytes: u64::MAX,
                        limit_bytes: cache_budget,
                    })?;
                total.checked_add(bytes).ok_or(GpuRenderError::BatchTooLarge {
                    requested_bytes: u64::MAX,
                    limit_bytes: cache_budget,
                })
            })?;
        }
        let required_lookup_bytes = self
            .gradient_lookup_used_bytes
            .checked_add(missing_lookup_bytes)
            .ok_or(GpuRenderError::BatchTooLarge {
                requested_bytes: u64::MAX,
                limit_bytes: max_storage_bytes,
            })?;
        if required_lookup_bytes > max_storage_bytes || required_lookup_bytes > cache_budget {
            return Err(GpuRenderError::BatchTooLarge {
                requested_bytes: required_lookup_bytes,
                limit_bytes: max_storage_bytes.min(cache_budget),
            });
        }

        // Reserve cache entries before mutating the atlas metadata. A failed
        // allocation must not leave a lookup marked as uploaded when no GPU
        // write has happened yet.
        self.gradient_lookup_cache
            .try_reserve(missing_lookup_count)
            .map_err(|_| GpuRenderError::AllocationFailed {
                requested_bytes: missing_lookup_count
                    .saturating_mul(core::mem::size_of::<(usize, GpuGradientLookupCacheEntry)>()),
            })?;

        let old_lookup_bytes = self.gradient_lookup_used_bytes;
        let grow_lookup_buffer = required_lookup_bytes > self.gradient_lookup_capacity;
        if grow_lookup_buffer {
            let old_len = usize::try_from(old_lookup_bytes).map_err(|_| {
                GpuRenderError::BatchTooLarge {
                    requested_bytes: old_lookup_bytes,
                    limit_bytes: max_storage_bytes.min(usize::MAX as u64),
                }
            })?;
            self.gradient_lookup_staging.try_reserve(old_len).map_err(|_| {
                GpuRenderError::AllocationFailed { requested_bytes: old_len }
            })?;
            self.gradient_lookup_staging.resize(old_len, 0);
            for entry in self.gradient_lookup_cache.values() {
                let start = usize::try_from(entry.offset_bytes).map_err(|_| {
                    GpuRenderError::BatchTooLarge {
                        requested_bytes: entry.offset_bytes,
                        limit_bytes: max_storage_bytes.min(usize::MAX as u64),
                    }
                })?;
                for (index, color) in entry.colors.iter().copied().enumerate() {
                    let offset = start + index * GRADIENT_LOOKUP_ENTRY_STRIDE;
                    let packed = u32::from_le_bytes([color.r, color.g, color.b, color.a]);
                    self.gradient_lookup_staging[offset..offset + 4]
                        .copy_from_slice(&packed.to_le_bytes());
                }
            }
        }

        let new_lookup_bytes = usize::try_from(missing_lookup_bytes).map_err(|_| {
            GpuRenderError::BatchTooLarge {
                requested_bytes: missing_lookup_bytes,
                limit_bytes: max_storage_bytes.min(usize::MAX as u64),
            }
        })?;
        self.gradient_lookup_staging.try_reserve(new_lookup_bytes).map_err(|_| {
            GpuRenderError::AllocationFailed {
                requested_bytes: self.gradient_lookup_staging.len().saturating_add(new_lookup_bytes),
            }
        })?;
        for (lookup_id, lookup) in &self.gradient_required_lookups {
            if self.gradient_lookup_cache.contains_key(lookup_id) {
                continue;
            }
            let offset_bytes = self.gradient_lookup_used_bytes;
            for color in lookup.iter().copied() {
                let packed = u32::from_le_bytes([color.r, color.g, color.b, color.a]);
                self.gradient_lookup_staging.extend_from_slice(&packed.to_le_bytes());
            }
            self.gradient_lookup_used_bytes += (lookup.len() * GRADIENT_LOOKUP_ENTRY_STRIDE) as u64;
            self.gradient_lookup_cache.insert(
                *lookup_id,
                GpuGradientLookupCacheEntry {
                    colors: Arc::clone(lookup),
                    offset_bytes,
                },
            );
        }

        for draw in gradients {
            let lookup_id = Arc::as_ptr(&draw.lookup) as *const crate::Color as usize;
            let lookup_offset = self
                .gradient_lookup_cache
                .get(&lookup_id)
                .ok_or(GpuRenderError::InvalidBatchRange)?
                .offset_bytes
                / GRADIENT_LOOKUP_ENTRY_STRIDE as u64;
            let lookup_offset = u32::try_from(lookup_offset).map_err(|_| {
                GpuRenderError::BatchTooLarge {
                    requested_bytes: lookup_offset,
                    limit_bytes: u64::from(u32::MAX),
                }
            })?;
            let inverse = draw.inverse_transform;
            for value in [
                draw.destination.x, draw.destination.y, draw.destination.width, draw.destination.height,
                inverse.m11, inverse.m12, inverse.tx, inverse.m21,
                inverse.m22, inverse.ty, 0.0, 0.0,
                draw.local_rect[0], draw.local_rect[1], draw.local_rect[2], draw.local_rect[3],
                draw.params[0], draw.params[1], draw.params[2], draw.params[3],
            ] {
                self.gradient_vertex_staging.extend_from_slice(&value.to_ne_bytes());
            }
            self.gradient_vertex_staging.extend_from_slice(&lookup_offset.to_ne_bytes());
            let kind = match draw.kind {
                GpuGradientKind::Linear => 0_u32,
                GpuGradientKind::Radial => 1_u32,
                GpuGradientKind::Conic => 2_u32,
                GpuGradientKind::Capsule => 3_u32,
            };
            self.gradient_vertex_staging.extend_from_slice(&kind.to_ne_bytes());
            let lookup_size = u32::try_from(draw.lookup.len()).map_err(|_| {
                GpuRenderError::BatchTooLarge {
                    requested_bytes: draw.lookup.len() as u64,
                    limit_bytes: max_storage_bytes,
                }
            })?;
            self.gradient_vertex_staging.extend_from_slice(&lookup_size.to_ne_bytes());
        }
        if gradient_vertex_bytes > self.gradient_vertex_capacity {
            buffer_reallocations = buffer_reallocations.saturating_add(1);
            let new_capacity = next_gpu_buffer_capacity(
                self.gradient_vertex_capacity,
                gradient_vertex_bytes,
                max_buffer_size,
            )?;
            self.gradient_vertex_buffer = self.context._device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("GhostEngine expanded gradient instance buffer"),
                size: new_capacity,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.gradient_vertex_capacity = new_capacity;
        }
        if gradient_vertex_bytes > 0 {
            self.context._queue.write_buffer(&self.gradient_vertex_buffer, 0, &self.gradient_vertex_staging);
        }
        if grow_lookup_buffer {
            buffer_reallocations = buffer_reallocations.saturating_add(1);
            let new_capacity = next_gpu_buffer_capacity(
                self.gradient_lookup_capacity,
                required_lookup_bytes,
                max_storage_bytes,
            )?;
            self.gradient_lookup_buffer = self.context._device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("GhostEngine expanded gradient lookup storage"),
                size: new_capacity,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.gradient_lookup_bind_group = self.context._device.create_bind_group(
                &wgpu::BindGroupDescriptor {
            label: Some("GhostEngine expanded gradient lookup bind group"),
                    layout: &self.gradient_lookup_bind_group_layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.gradient_lookup_buffer.as_entire_binding(),
                    }],
                },
            );
            self.gradient_lookup_capacity = new_capacity;
        }
        if !self.gradient_lookup_staging.is_empty() {
            let write_offset = if grow_lookup_buffer { 0 } else { old_lookup_bytes };
            self.context._queue.write_buffer(
                &self.gradient_lookup_buffer,
                write_offset,
                &self.gradient_lookup_staging,
            );
        }

        let original_texture_budget = self.texture_cache_budget_bytes;
        self.texture_budget_ids.clear();
        self.texture_budget_ids.try_reserve(textures.len()).map_err(|_| {
            GpuRenderError::AllocationFailed {
                requested_bytes: textures.len().saturating_mul(core::mem::size_of::<u64>()),
            }
        })?;
        let required_texture_budget = textures.iter().try_fold(0_u64, |total, draw| {
            if !self.texture_budget_ids.insert(draw.texture.gpu_cache_id()) {
                return Some(total);
            }
            let bytes = u64::from(draw.texture.width())
                .checked_mul(u64::from(draw.texture.height()))?
                .checked_mul(4)?;
            total.checked_add(bytes)
        }).ok_or(GpuRenderError::BatchTooLarge {
            requested_bytes: u64::MAX,
            limit_bytes: max_buffer_size,
        })?;
        self.texture_cache_budget_bytes = original_texture_budget.max(required_texture_budget);
        self.pending_texture_upload_bytes = 0;
        self.pending_texture_cache_hits = 0;
        self.pending_texture_cache_misses = 0;
        self.pending_texture_cache_evictions = 0;
        let texture_result = (|| {
            self.texture_vertex_staging.clear();
            let texture_capacity = usize::try_from(texture_bytes).map_err(|_| {
                GpuRenderError::BatchTooLarge {
                    requested_bytes: texture_bytes,
                    limit_bytes: max_buffer_size.min(usize::MAX as u64),
                }
            })?;
            self.texture_vertex_staging.try_reserve(texture_capacity).map_err(|_| {
                GpuRenderError::AllocationFailed { requested_bytes: texture_capacity }
            })?;
            for draw in textures {
                let [source_x, source_y, source_width, source_height] = draw.source;
                let source_right = source_x + source_width;
                let source_bottom = source_y + source_height;
                if !draw.destination.is_valid()
                    || ![source_x, source_y, source_width, source_height, source_right, source_bottom]
                        .into_iter().all(f32::is_finite)
                    || source_x < 0.0 || source_y < 0.0 || source_width <= 0.0 || source_height <= 0.0
                    || source_right > draw.texture.width() as f32
                    || source_bottom > draw.texture.height() as f32
                    || !(3..=18).contains(&draw.vertex_count)
                    || draw.vertex_count % 3 != 0
                    || !draw.vertices[..usize::from(draw.vertex_count)].iter().flatten().all(|v| v.is_finite())
                {
                    return Err(GpuRenderError::InvalidRectangle);
                }
                self.ensure_texture_cached(Arc::clone(&draw.texture))?;
                let [bounds_x, bounds_y, bounds_width, bounds_height] = draw.sampling_bounds;
                let uv_bounds = texture_sampling_bounds(
                    bounds_x,
                    bounds_y,
                    bounds_width,
                    bounds_height,
                    draw.texture.width() as f32,
                    draw.texture.height() as f32,
                    draw.filter,
                );
                for vertex in &draw.vertices[..usize::from(draw.vertex_count)] {
                    for value in vertex.iter().chain(uv_bounds.iter()).chain(draw.affine_params.iter()) {
                        self.texture_vertex_staging.extend_from_slice(&value.to_ne_bytes());
                    }
                }
            }
            if texture_bytes > self.texture_vertex_capacity {
                buffer_reallocations = buffer_reallocations.saturating_add(1);
                let new_capacity = next_gpu_buffer_capacity(
                    self.texture_vertex_capacity,
                    texture_bytes,
                    max_buffer_size,
                )?;
                self.texture_vertex_buffer = self.context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine expanded display-list texture buffer"),
            size: new_capacity,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.texture_vertex_capacity = new_capacity;
            }
            if texture_bytes > 0 {
                self.context._queue.write_buffer(
                    &self.texture_vertex_buffer,
                    0,
                    &self.texture_vertex_staging,
                );
            }
            Ok(())
        })();
        if let Err(error) = texture_result {
            self.set_texture_cache_budget_bytes(original_texture_budget);
            return Err(error);
        }
        // All referenced textures must remain resident throughout this pass.
        if textures.iter().any(|draw| {
            !self.texture_cache.contains_key(&draw.texture.gpu_cache_id())
        }) {
            self.set_texture_cache_budget_bytes(original_texture_budget);
            return Err(GpuRenderError::InvalidBatchRange);
        }

        let cpu_resource_prepare_upload_time_ns =
            u64::try_from(prepare_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let encode_submit_started = Instant::now();
        let mut encoder = self.context._device.create_command_encoder(
            &wgpu::CommandEncoderDescriptor {
                label: Some("GhostEngine ordered mixed-sample display-list encoder"),
            },
        );
        let gpu_timed = self.begin_gpu_timing(&mut encoder);
        #[cfg(test)]
        let mut hard_edge_runs_before_msaa = 0_usize;
        let clear = wgpu::Color {
            r: f64::from(clear_color.red * clear_color.alpha),
            g: f64::from(clear_color.green * clear_color.alpha),
            b: f64::from(clear_color.blue * clear_color.alpha),
            a: f64::from(clear_color.alpha),
        };
        // Initialize the authoritative single-sample image exactly once.
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("GhostEngine display-list frame clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.view,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(clear), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
        }
        for (coverage, run) in display_list_coverage_runs(batches) {
            let multisampled_run = coverage == GpuBatchCoverage::GpuMultisample && self.sample_count > 1;
            #[cfg(test)]
            if multisampled_run && self.capture_pre_msaa_pixel && self.last_pre_msaa_pixel.is_none() {
                self.pre_msaa_hard_edge_runs = hard_edge_runs_before_msaa;
                self.last_pre_msaa_rectangle_range = batches.iter().find_map(|batch| match batch {
                    GpuDisplayListBatch::Rectangles {
                        start,
                        count,
                        coverage: GpuBatchCoverage::HardEdge,
                    } => Some((*start, *count)),
                    _ => None,
                });

                // Finish and wait for every preceding coverage run before
                // inspecting both the authoritative pixel and the actual
                // rectangle instance uploaded to the GPU. This distinguishes
                // a bad CPU translation/upload from a backend draw/attachment
                // problem without relying on CPU-side staging bytes.
                self.context._queue.submit(Some(encoder.finish()));
                let _ = self.context._device.poll(wgpu::Maintain::Wait);

                let pixel_buffer = self.context._device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("GhostEngine pre-MSAA target-pixel diagnostic"),
                    size: 256,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                let rectangle_buffer = self.context._device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("GhostEngine pre-MSAA rectangle-instance diagnostic"),
                    size: 32,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                let mut readback_encoder = self.context._device.create_command_encoder(
                    &wgpu::CommandEncoderDescriptor {
                        label: Some("GhostEngine pre-MSAA diagnostic copy"),
                    },
                );
                readback_encoder.copy_texture_to_buffer(
                    wgpu::TexelCopyTextureInfo {
                        texture: &self._texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d { x: 4, y: 4, z: 0 },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyBufferInfo {
                        buffer: &pixel_buffer,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(256),
                            rows_per_image: Some(1),
                        },
                    },
                    wgpu::Extent3d {
                        width: 1,
                        height: 1,
                        depth_or_array_layers: 1,
                    },
                );
                if self.last_pre_msaa_rectangle_range.is_some() {
                    readback_encoder.copy_buffer_to_buffer(
                        &self.vertex_buffer,
                        0,
                        &rectangle_buffer,
                        0,
                        32,
                    );
                }
                self.context._queue.submit(Some(readback_encoder.finish()));
                let _ = self.context._device.poll(wgpu::Maintain::Wait);

                let pixel_slice = pixel_buffer.slice(..256);
                let (pixel_sender, pixel_receiver) = std::sync::mpsc::channel();
                pixel_slice.map_async(wgpu::MapMode::Read, move |result| {
                    let _ = pixel_sender.send(result);
                });
                let rectangle_slice = rectangle_buffer.slice(..32);
                let (rectangle_sender, rectangle_receiver) = std::sync::mpsc::channel();
                if self.last_pre_msaa_rectangle_range.is_some() {
                    rectangle_slice.map_async(wgpu::MapMode::Read, move |result| {
                        let _ = rectangle_sender.send(result);
                    });
                }
                let _ = self.context._device.poll(wgpu::Maintain::Wait);
                pixel_receiver
                    .recv()
                    .expect("receive pre-MSAA diagnostic pixel map result")
                    .expect("map pre-MSAA diagnostic pixel");
                let mapped_pixel = pixel_slice.get_mapped_range();
                self.last_pre_msaa_pixel = Some([
                    mapped_pixel[0],
                    mapped_pixel[1],
                    mapped_pixel[2],
                    mapped_pixel[3],
                ]);
                drop(mapped_pixel);
                pixel_buffer.unmap();

                if self.last_pre_msaa_rectangle_range.is_some() {
                    rectangle_receiver
                        .recv()
                        .expect("receive pre-MSAA rectangle map result")
                        .expect("map pre-MSAA rectangle instance");
                    let mapped_rectangle = rectangle_slice.get_mapped_range();
                    let mut instance = [0.0_f32; 8];
                    for (index, value) in instance.iter_mut().enumerate() {
                        let offset = index * 4;
                        *value = f32::from_ne_bytes([
                            mapped_rectangle[offset],
                            mapped_rectangle[offset + 1],
                            mapped_rectangle[offset + 2],
                            mapped_rectangle[offset + 3],
                        ]);
                    }
                    self.last_pre_msaa_rectangle_gpu_instance = Some(instance);
                    drop(mapped_rectangle);
                    rectangle_buffer.unmap();
                }

                encoder = self.context._device.create_command_encoder(
                    &wgpu::CommandEncoderDescriptor {
                        label: Some("GhostEngine encoder after pre-MSAA diagnostic"),
                    },
                );
            }
            #[cfg(test)]
            if coverage == GpuBatchCoverage::HardEdge {
                hard_edge_runs_before_msaa = hard_edge_runs_before_msaa.saturating_add(1);
            }
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(if multisampled_run {
                        "GhostEngine native-MSAA ordered coverage run"
                    } else {
                        "GhostEngine single-sample ordered coverage run"
                    }),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: if multisampled_run {
                            self.multisample_view.as_ref().expect("MSAA run requires a multisample attachment")
                        } else {
                            &self.view
                        },
                        resolve_target: if multisampled_run {
                            self.multisample_resolve_view.as_ref()
                        } else {
                            None
                        },
                        ops: wgpu::Operations {
                            load: if multisampled_run {
                                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                            } else {
                                wgpu::LoadOp::Load
                            },
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                pass.set_bind_group(0, &self.bind_group, &[]);
                for batch in run {
                    match *batch {
                        GpuDisplayListBatch::Rectangles { start, count, .. } => {
                            let first = start as u32;
                            let end = (start + count) as u32;
                            pass.set_pipeline(if multisampled_run { &self.pipeline } else { &self.hard_edge_pipeline });
                            pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
                            pass.draw(0..6, first..end);
                        }
                        GpuDisplayListBatch::Textures { start, count, .. } => {
                            pass.set_pipeline(if multisampled_run { &self.texture_pipeline } else { &self.hard_edge_texture_pipeline });
                            pass.set_vertex_buffer(0, self.texture_vertex_buffer.slice(..));
                            let end = start + count;
                            let mut index = start;
                            let mut vertex_cursor = texture_vertex_range_count(textures, 0, start)
                                .expect("validated texture vertices fit in u32");
                            while index < end {
                                let run_end = texture_run_end(textures, index, end);
                                let draw = &textures[index];
                                let cached = self.texture_cache.get(&draw.texture.gpu_cache_id())
                                    .expect("all display-list textures were cached before encoding");
                                let bind_group = match draw.filter {
                                    crate::texture::TextureFilter::Nearest => &cached.nearest_bind_group,
                                    crate::texture::TextureFilter::Bilinear => &cached.linear_bind_group,
                                };
                                pass.set_bind_group(1, bind_group, &[]);
                                let run_vertices = texture_vertex_range_count(textures, index, run_end)
                                    .expect("validated texture run fits in u32");
                                let vertex_end = vertex_cursor + run_vertices;
                                debug_assert!(vertex_end <= texture_vertex_count_u32);
                                pass.draw(vertex_cursor..vertex_end, 0..1);
                                vertex_cursor = vertex_end;
                                index = run_end;
                            }
                        }
                        GpuDisplayListBatch::Triangles { start, count, .. } => {
                            let first = (start * 3) as u32;
                            let end = ((start + count) * 3) as u32;
                            pass.set_pipeline(if multisampled_run { &self.triangle_pipeline } else { &self.hard_edge_triangle_pipeline });
                            pass.set_vertex_buffer(0, self.triangle_vertex_buffer.slice(..));
                            pass.draw(first..end, 0..1);
                        }
                        GpuDisplayListBatch::Gradients { start, count, .. } => {
                            let first = u32::try_from(start).expect("gradient ranges validated");
                            let end = u32::try_from(start + count).expect("gradient ranges validated");
                            pass.set_pipeline(if multisampled_run { &self.gradient_pipeline } else { &self.hard_edge_gradient_pipeline });
                            pass.set_bind_group(1, &self.gradient_lookup_bind_group, &[]);
                            pass.set_vertex_buffer(0, self.gradient_vertex_buffer.slice(..));
                            pass.draw(0..6, first..end);
                        }
                    }
                }
            }
            if multisampled_run {
                let mut composite_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("GhostEngine resolved MSAA overlay composition"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &self.view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                composite_pass.set_pipeline(&self.multisample_composite_pipeline);
                composite_pass.set_bind_group(
                    0,
                    self.multisample_composite_bind_group
                        .as_ref()
                        .expect("MSAA run requires a resolved overlay bind group"),
                    &[],
                );
                composite_pass.draw(0..3, 0..1);
            }
        }
        if gpu_timed {
            self.end_gpu_timing(&mut encoder);
        }
        self.context._queue.submit(Some(encoder.finish()));
        if gpu_timed {
            self.start_gpu_timing_readback();
        }
        let cpu_encode_submit_time_ns =
            u64::try_from(encode_submit_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        if let Some(budget) = self.display_list_cpu_workspace_budget_bytes {
            self.trim_display_list_cpu_workspace_to_budget(budget);
        }
        let draw_calls = display_list_draw_call_count(textures, batches);
        let (hard_edge_batches, cpu_coverage_batches, gpu_multisample_batches) =
            display_list_coverage_batch_counts(batches);
        // Restore the caller's cache budget after the pass has consumed all
        // referenced textures, then include any resulting evictions in telemetry.
        self.set_texture_cache_budget_bytes(original_texture_budget);
        self.last_display_list_stats = GpuFrameStats {
            rectangle_instances: rectangles.len() as u64,
            triangles: triangles.len() as u64,
            texture_quads: textures.len() as u64,
            gradient_instances: gradients.len() as u64,
            native_capsule_instances: gradients
                .iter()
                .filter(|draw| draw.kind == GpuGradientKind::Capsule)
                .count() as u64,
            hard_edge_batches,
            cpu_coverage_batches,
            gpu_multisample_batches,
            draw_calls,
            vertex_upload_bytes: rectangle_bytes
                .saturating_add(triangle_bytes)
                .saturating_add(texture_bytes)
                .saturating_add(gradient_vertex_bytes),
            gradient_lookup_upload_bytes: self.gradient_lookup_staging.len() as u64,
            texture_cache_upload_bytes: self.pending_texture_upload_bytes,
            cpu_text_workspace_bytes: self.display_list_cpu_workspace_bytes() as u64,
            texture_cache_hits: self.pending_texture_cache_hits,
            texture_cache_misses: self.pending_texture_cache_misses,
            texture_cache_evictions: self.pending_texture_cache_evictions,
            buffer_reallocations,
            cpu_translation_time_ns,
            cpu_prepare_encode_submit_time_ns: u64::try_from(prepare_started.elapsed().as_nanos())
                .unwrap_or(u64::MAX),
            cpu_resource_prepare_upload_time_ns,
            cpu_encode_submit_time_ns,
        };
        Ok(())
    }

    /// Draws an immutable texture region through native GPU sampling.
    ///
    /// The first call can clear the target; subsequent calls can pass None to
    /// preserve prior layers. GPU uploads are cached for this target.
    pub fn render_texture_region(
        &mut self,
        texture: &crate::Texture,
        source: crate::Rect,
        destination: GpuRect,
        filter: crate::texture::TextureFilter,
        clear_color: Option<GpuColor>,
    ) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        self.render_texture_region_f32_with_mapping(
            texture,
            source,
            destination,
            destination,
            filter,
            clear_color,
        )
    }

    /// Draws a texture region while restricting writes to an axis-aligned clip.
    /// Source coordinates are cropped proportionally, so clipping does not
    /// stretch the remaining part of the sprite.
    pub fn render_texture_region_clipped(
        &mut self,
        texture: &crate::Texture,
        source: crate::Rect,
        destination: GpuRect,
        clip: GpuRect,
        filter: crate::texture::TextureFilter,
        clear_color: Option<GpuColor>,
    ) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        if !destination.is_valid() || !clip.is_valid() {
            return Err(GpuRenderError::InvalidRectangle);
        }
        let left = destination.x.max(clip.x);
        let top = destination.y.max(clip.y);
        let right = (destination.x + destination.width).min(clip.x + clip.width);
        let bottom = (destination.y + destination.height).min(clip.y + clip.height);
        if right <= left || bottom <= top {
            if let Some(color) = clear_color {
                return self.clear(color);
            }
            return Ok(());
        }
        // Keep UV interpolation anchored to the original destination. Cropping
        // the source rectangle and then stretching it over the clipped quad
        // changes nearest-neighbor sample boundaries (and bilinear phase).
        self.render_texture_region_f32_with_mapping(
            texture,
            source,
            GpuRect::new(left, top, right - left, bottom - top),
            destination,
            filter,
            clear_color,
        )
    }

    #[rustfmt::skip]
    fn ensure_texture_cached(&mut self, texture: Arc<crate::Texture>) -> Result<u64, GpuRenderError> {
        let texture_id = texture.gpu_cache_id();
        if self.texture_cache.contains_key(&texture_id) {
            self.pending_texture_cache_hits = self.pending_texture_cache_hits.saturating_add(1);
            self.texture_cache_lru.touch(texture_id);
            return Ok(texture_id);
        }
        // Validate against the selected adapter before asking WGPU to create
        // the texture. Oversized CPU textures remain valid CPU assets, but must
        // fail cleanly on a GPU whose 2D texture limit is smaller.
        validate_target_dimensions(
            texture.width(),
            texture.height(),
            self.context._device.limits().max_texture_dimension_2d,
        )?;
        let (byte_size, bytes_per_row, requested_bytes) =
            texture_upload_layout(texture.width(), texture.height())?;

        // Reserve CPU upload memory before evicting any resident GPU resource.
        // An allocation failure must not turn a recoverable cache miss into a
        // cache-wide loss of previously uploaded textures.
        self.texture_upload_staging.clear();
        self.texture_upload_staging
            .try_reserve(requested_bytes)
            .map_err(|_| GpuRenderError::AllocationFailed { requested_bytes })?;

        while self.texture_cache_bytes.saturating_add(byte_size)
            > self.texture_cache_budget_bytes
        {
            let Some(evicted_id) = self.texture_cache_lru.pop_oldest() else {
                break;
            };
            if let Some(evicted) = self.texture_cache.remove(&evicted_id) {
                self.texture_cache_bytes = self.texture_cache_bytes.saturating_sub(evicted.byte_size);
                self.pending_texture_cache_evictions =
                    self.pending_texture_cache_evictions.saturating_add(1);
            }
        }
        {
            let gpu_texture = self
                .context
                ._device
                .create_texture(&wgpu::TextureDescriptor {
                label: Some("GhostEngine cached sampled texture"),
                size: wgpu::Extent3d {
                    width: texture.width(),
                    height: texture.height(),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            // Keep the staging allocation across cache misses. Resize once,
            // then write tightly packed RGBA rows without per-pixel Vec growth.
            pack_texture_upload_pixels(
                texture.pixels(),
                &mut self.texture_upload_staging,
                requested_bytes,
            );
            self.context._queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &gpu_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &self.texture_upload_staging,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(texture.height()),
                },
                wgpu::Extent3d {
                    width: texture.width(),
                    height: texture.height(),
                    depth_or_array_layers: 1,
                },
            );
            let view = gpu_texture.create_view(&wgpu::TextureViewDescriptor::default());
            let nearest_sampler = self.context._device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("GhostEngine nearest texture sampler"),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Nearest,
                min_filter: wgpu::FilterMode::Nearest,
                mipmap_filter: wgpu::FilterMode::Nearest,
                ..Default::default()
            });
            let linear_sampler = self.context._device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("GhostEngine bilinear texture sampler"),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                mipmap_filter: wgpu::FilterMode::Nearest,
                ..Default::default()
            });
            let create_bind_group = |sampler: &wgpu::Sampler, label| {
                self.context._device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
                    layout: &self.texture_bind_group_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(sampler),
                        },
                    ],
                })
            };
            let nearest_bind_group = create_bind_group(
                &nearest_sampler,
                "GhostEngine nearest sampled texture bind group",
            );
            let linear_bind_group = create_bind_group(
                &linear_sampler,
                "GhostEngine bilinear sampled texture bind group",
            );
            self.texture_cache.insert(
                texture_id,
                GpuTextureResource {
                    byte_size,
                    source: Arc::clone(&texture),
                    _texture: gpu_texture,
                    _view: view,
                    nearest_bind_group,
                    linear_bind_group,
                },
            );
            self.texture_cache_bytes = self.texture_cache_bytes.saturating_add(byte_size);
            self.pending_texture_upload_bytes =
                self.pending_texture_upload_bytes.saturating_add(byte_size);
            self.pending_texture_cache_misses =
                self.pending_texture_cache_misses.saturating_add(1);
            self.texture_cache_lru.touch(texture_id);
        }

        Ok(texture_id)
    }

    /// Clears the authoritative single-sample target using premultiplied RGBA.
    ///
    /// MSAA draws are composed onto this target after their transparent overlay
    /// has been resolved. Clearing the authoritative target directly avoids
    /// depending on the contents of a multisample attachment.
    fn encode_authoritative_clear(&self, encoder: &mut wgpu::CommandEncoder, color: GpuColor) {
        let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("GhostEngine authoritative target clear pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &self.view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: f64::from(color.red * color.alpha),
                        g: f64::from(color.green * color.alpha),
                        b: f64::from(color.blue * color.alpha),
                        a: f64::from(color.alpha),
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
    }

    /// Composites the most recently resolved transparent MSAA overlay.
    fn encode_multisample_overlay_composite(&self, encoder: &mut wgpu::CommandEncoder) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("GhostEngine multisample overlay composite pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &self.view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(&self.multisample_composite_pipeline);
        pass.set_bind_group(
            0,
            self.multisample_composite_bind_group
                .as_ref()
                .expect("MSAA target overlay composite bind group"),
            &[],
        );
        pass.draw(0..3, 0..1);
    }

    #[rustfmt::skip]
    #[allow(clippy::too_many_arguments)]
    fn render_texture_region_f32_with_mapping(
        &mut self,
        texture: &crate::Texture,
        source: crate::Rect,
        destination: GpuRect,
        mapping_destination: GpuRect,
        filter: crate::texture::TextureFilter,
        clear_color: Option<GpuColor>,
    ) -> Result<(), GpuRenderError> {
        let source_x = source.x as f32;
        let source_y = source.y as f32;
        let source_width = source.width as f32;
        let source_height = source.height as f32;
        if !destination.is_valid() || !mapping_destination.is_valid() {
            return Err(GpuRenderError::InvalidRectangle);
        }
        if clear_color.is_some_and(|color| !color.is_valid()) {
            return Err(GpuRenderError::InvalidColor);
        }
        let source_right = source_x + source_width;
        let source_bottom = source_y + source_height;
        if ![
            source_x,
            source_y,
            source_width,
            source_height,
            source_right,
            source_bottom,
        ]
        .into_iter()
        .all(f32::is_finite)
            || source_x < 0.0
            || source_y < 0.0
            || source_width <= 0.0
            || source_height <= 0.0
            || source_right > texture.width() as f32
            || source_bottom > texture.height() as f32
        {
            return Err(GpuRenderError::InvalidRectangle);
        }

        let texture_id = self.ensure_texture_cached(Arc::new(texture.clone()))?;
        let cached = self.texture_cache.get(&texture_id).expect("texture cached");
        let texture_bind_group = match filter {
            crate::texture::TextureFilter::Nearest => &cached.nearest_bind_group,
            crate::texture::TextureFilter::Bilinear => &cached.linear_bind_group,
        };

        // Keep the CPU and GPU sampling conventions aligned. Both nearest
        // samplers evaluate at destination pixel centers; the GPU rasterizer
        // supplies the half-pixel offset through fragment interpolation.
        // Bilinear UVs remain clamped to source texel centers to isolate atlases.
        let texture_width = texture.width() as f32;
        let texture_height = texture.height() as f32;
        let [source_u0, source_u1] = texture_sampling_edges(
            source_x,
            source_width,
            filter,
        );
        let [source_v0, source_v1] = texture_sampling_edges(
            source_y,
            source_height,
            filter,
        );
        let source_u0 = source_u0 / texture_width;
        let source_u1 = source_u1 / texture_width;
        let source_v0 = source_v0 / texture_height;
        let source_v1 = source_v1 / texture_height;
        let left_t =
            ((destination.x - mapping_destination.x) / mapping_destination.width).clamp(0.0, 1.0);
        let right_t = ((destination.x + destination.width - mapping_destination.x)
            / mapping_destination.width)
            .clamp(0.0, 1.0);
        let top_t =
            ((destination.y - mapping_destination.y) / mapping_destination.height).clamp(0.0, 1.0);
        let bottom_t = ((destination.y + destination.height - mapping_destination.y)
            / mapping_destination.height)
            .clamp(0.0, 1.0);
        let (nearest_offset_x, nearest_offset_y, nearest_bias_x, nearest_bias_y) =
            if filter == crate::texture::TextureFilter::Nearest {
                (
                    -0.5 * source_width / mapping_destination.width,
                    -0.5 * source_height / mapping_destination.height,
                    1.0e-6 / texture_width,
                    1.0e-6 / texture_height,
                )
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };
        // Region sampling follows the CPU region renderer's integer mapping:
        // floor(destination_offset * source_extent / destination_extent).
        // GPU fragments are evaluated at pixel centers, so shift the UV edges
        // by half a destination pixel to reproduce that mapping exactly.
        let u0 = source_u0
            + (source_u1 - source_u0) * left_t
            + nearest_offset_x / texture_width
            + nearest_bias_x;
        let u1 = source_u0
            + (source_u1 - source_u0) * right_t
            + nearest_offset_x / texture_width
            + nearest_bias_x;
        let v0 = source_v0
            + (source_v1 - source_v0) * top_t
            + nearest_offset_y / texture_height
            + nearest_bias_y;
        let v1 = source_v0
            + (source_v1 - source_v0) * bottom_t
            + nearest_offset_y / texture_height
            + nearest_bias_y;
        let x0 = destination.x;
        let y0 = destination.y;
        let x1 = destination.x + destination.width;
        let y1 = destination.y + destination.height;
        let vertices = [
            [x0, y0, u0, v0],
            [x1, y0, u1, v0],
            [x0, y1, u0, v1],
            [x0, y1, u0, v1],
            [x1, y0, u1, v0],
            [x1, y1, u1, v1],
        ];
        let uv_bounds = texture_sampling_bounds(
            source_x,
            source_y,
            source_width,
            source_height,
            texture_width,
            texture_height,
            filter,
        );
        self.texture_vertex_staging.clear();
        for vertex in vertices {
            for value in vertex.iter().chain(uv_bounds.iter()).chain([0.0_f32; 12].iter()) {
                self.texture_vertex_staging
                    .extend_from_slice(&value.to_ne_bytes());
            }
        }
        self.context._queue.write_buffer(
            &self.texture_vertex_buffer,
            0,
            &self.texture_vertex_staging,
        );

        let mut encoder =
            self.context
                ._device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("GhostEngine textured quad encoder"),
                });
        if self.sample_count > 1 {
            if let Some(color) = clear_color {
                self.encode_authoritative_clear(&mut encoder, color);
            }
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("GhostEngine native GPU texture overlay pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: self.multisample_view.as_ref().expect("MSAA target attachment"),
                        resolve_target: self.multisample_resolve_view.as_ref(),
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                pass.set_pipeline(&self.texture_pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_bind_group(1, texture_bind_group, &[]);
                pass.set_vertex_buffer(0, self.texture_vertex_buffer.slice(..));
                pass.draw(0..6, 0..1);
            }
            self.encode_multisample_overlay_composite(&mut encoder);
        } else {
            let load = match clear_color {
                Some(color) => wgpu::LoadOp::Clear(wgpu::Color {
                    r: f64::from(color.red * color.alpha),
                    g: f64::from(color.green * color.alpha),
                    b: f64::from(color.blue * color.alpha),
                    a: f64::from(color.alpha),
                }),
                None => wgpu::LoadOp::Load,
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("GhostEngine native GPU texture pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.view,
                    resolve_target: None,
                    ops: wgpu::Operations { load, store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.texture_pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.set_bind_group(1, texture_bind_group, &[]);
            pass.set_vertex_buffer(0, self.texture_vertex_buffer.slice(..));
            pass.draw(0..6, 0..1);
        }
        self.context._queue.submit(Some(encoder.finish()));
        Ok(())
    }

    /// Draws a nine-slice texture using native GPU sampling.
    ///
    /// Border widths are preserved where possible and proportionally reduced
    /// when the destination is smaller than the combined source borders.
    /// Transparent patches are skipped; the first emitted patch applies the
    /// requested clear operation and later patches preserve earlier content.
    #[rustfmt::skip]
    fn render_texture_regions_f32(
        &mut self,
        texture: &crate::Texture,
        regions: &[(f32, f32, f32, f32, GpuRect)],
        filter: crate::texture::TextureFilter,
        clear_color: Option<GpuColor>,
    ) -> Result<(), GpuRenderError> {
        if regions.len() > 9 {
            return Err(GpuRenderError::InvalidBatchRange);
        }
        if clear_color.is_some_and(|color| !color.is_valid()) {
            return Err(GpuRenderError::InvalidColor);
        }
        if regions.is_empty() {
            return match clear_color { Some(color) => self.clear(color), None => Ok(()) };
        }
        let texture_width = texture.width() as f32;
        let texture_height = texture.height() as f32;
        for &(x, y, width, height, destination) in regions {
            let right = x + width;
            let bottom = y + height;
            if !destination.is_valid()
                || ![x, y, width, height, right, bottom].into_iter().all(f32::is_finite)
                || x < 0.0 || y < 0.0 || width <= 0.0 || height <= 0.0
                || right > texture_width || bottom > texture_height
            {
                return Err(GpuRenderError::InvalidRectangle);
            }
        }
        let texture_id = self.ensure_texture_cached(Arc::new(texture.clone()))?;
        self.texture_vertex_staging.clear();
        for &(source_x, source_y, source_width, source_height, destination) in regions {
            let [u0, u1] = texture_sampling_edges(source_x, source_width, filter);
            let [v0, v1] = texture_sampling_edges(source_y, source_height, filter);
            let u0 = u0 / texture_width;
            let v0 = v0 / texture_height;
            let u1 = u1 / texture_width;
            let v1 = v1 / texture_height;
            let uv_bounds = texture_sampling_bounds(
                source_x, source_y, source_width, source_height,
                texture_width, texture_height, filter,
            );
            let x0 = destination.x;
            let y0 = destination.y;
            let x1 = destination.x + destination.width;
            let y1 = destination.y + destination.height;
            let vertices = [
                [x0, y0, u0, v0], [x1, y0, u1, v0], [x0, y1, u0, v1],
                [x0, y1, u0, v1], [x1, y0, u1, v0], [x1, y1, u1, v1],
            ];
            for vertex in vertices {
                for value in vertex.iter().chain(uv_bounds.iter()).chain([0.0_f32; 12].iter()) {
                    self.texture_vertex_staging.extend_from_slice(&value.to_ne_bytes());
                }
            }
        }
        let cached = self.texture_cache.get(&texture_id).expect("texture cache entry was just ensured");
        let texture_bind_group = match filter {
            crate::texture::TextureFilter::Nearest => &cached.nearest_bind_group,
            crate::texture::TextureFilter::Bilinear => &cached.linear_bind_group,
        };
        self.context._queue.write_buffer(&self.texture_vertex_buffer, 0, &self.texture_vertex_staging);
        let mut encoder = self.context._device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("GhostEngine batched texture regions encoder"),
        });
        if self.sample_count > 1 {
            if let Some(color) = clear_color {
                self.encode_authoritative_clear(&mut encoder, color);
            }
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("GhostEngine batched texture regions overlay pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: self.multisample_view.as_ref().expect("MSAA target attachment"),
                        resolve_target: self.multisample_resolve_view.as_ref(),
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                pass.set_pipeline(&self.texture_pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_bind_group(1, texture_bind_group, &[]);
                pass.set_vertex_buffer(0, self.texture_vertex_buffer.slice(..));
                for index in 0..regions.len() {
                    let first = (index * 6) as u32;
                    pass.draw(first..first + 6, 0..1);
                }
            }
            self.encode_multisample_overlay_composite(&mut encoder);
        } else {
            let load = match clear_color {
                Some(color) => wgpu::LoadOp::Clear(wgpu::Color {
                    r: f64::from(color.red * color.alpha),
                    g: f64::from(color.green * color.alpha),
                    b: f64::from(color.blue * color.alpha),
                    a: f64::from(color.alpha),
                }),
                None => wgpu::LoadOp::Load,
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("GhostEngine batched texture regions pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.view,
                    resolve_target: None,
                    ops: wgpu::Operations { load, store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.texture_pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.set_bind_group(1, texture_bind_group, &[]);
            pass.set_vertex_buffer(0, self.texture_vertex_buffer.slice(..));
            for index in 0..regions.len() {
                    let first = (index * 6) as u32;
                    pass.draw(first..first + 6, 0..1);
                }
        }
        self.context._queue.submit(Some(encoder.finish()));
        Ok(())
    }

    #[rustfmt::skip]
    pub fn render_texture_nine_slice(
        &mut self,
        texture: &crate::Texture,
        source: crate::Rect,
        destination: GpuRect,
        margins: crate::NineSliceMargins,
        filter: crate::texture::TextureFilter,
        clear_color: Option<GpuColor>,
    ) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        if !destination.is_valid() {
            return Err(GpuRenderError::InvalidRectangle);
        }
        let source_right = source.x.checked_add(source.width);
        let source_bottom = source.y.checked_add(source.height);
        if source.width == 0
            || source.height == 0
            || source_right.is_none_or(|right| right > texture.width())
            || source_bottom.is_none_or(|bottom| bottom > texture.height())
            || margins.left.checked_add(margins.right).is_none_or(|sum| sum > source.width)
            || margins.top.checked_add(margins.bottom).is_none_or(|sum| sum > source.height)
        {
            return Err(GpuRenderError::InvalidRectangle);
        }
        if clear_color.is_some_and(|color| !color.is_valid()) {
            return Err(GpuRenderError::InvalidColor);
        }
        let (patches, patch_count) = build_nine_slice_regions(source, destination, margins);
        self.render_texture_regions_f32(
            texture,
            &patches[..patch_count],
            filter,
            clear_color,
        )
    }

    /// Releases every cached GPU copy of an immutable texture.
    ///
    /// Call this when a scene or asset collection is unloaded to return the
    /// corresponding device memory instead of retaining it for the target's
    /// entire lifetime.
    pub fn clear_texture_cache(&mut self) {
        self.texture_cache.clear();
        self.texture_cache_lru.clear();
        self.texture_cache_bytes = 0;
        // The upload staging buffer can retain the size of the largest texture
        // ever uploaded. Releasing it here makes explicit cache cleanup return
        // that potentially large CPU allocation as well as the GPU resources.
        self.texture_upload_staging = Vec::new();
    }

    /// Sets the maximum retained GPU texture-cache size in bytes.
    ///
    /// Least-recently-used entries are evicted immediately when the new budget
    /// is lower than the current cache footprint. A single texture larger than
    /// the budget may remain cached until another texture is uploaded.
    #[rustfmt::skip]
    pub fn set_texture_cache_budget_bytes(&mut self, budget_bytes: u64) {
        self.texture_cache_budget_bytes = budget_bytes;
        while self.texture_cache_bytes > budget_bytes {
            let Some(evicted_id) = self.texture_cache_lru.pop_oldest() else {
                break;
            };
            if let Some(evicted) = self.texture_cache.remove(&evicted_id) {
                self.texture_cache_bytes = self.texture_cache_bytes.saturating_sub(evicted.byte_size);
                self.pending_texture_cache_evictions =
                    self.pending_texture_cache_evictions.saturating_add(1);
            }
        }
    }

    /// Returns the approximate GPU bytes retained by cached RGBA8 textures.
    #[must_use]
    pub const fn cached_texture_bytes(&self) -> u64 {
        self.texture_cache_bytes
    }

    /// Returns the configured GPU texture-cache budget.
    #[must_use]
    pub const fn texture_cache_budget_bytes(&self) -> u64 {
        self.texture_cache_budget_bytes
    }

    /// Returns the number of cached texture resources owned by this target.
    #[must_use]
    pub fn cached_texture_count(&self) -> usize {
        self.texture_cache.len()
    }

    /// Draws a complete texture through native GPU sampling.
    pub fn render_texture(
        &mut self,
        texture: &crate::Texture,
        destination: GpuRect,
        filter: crate::texture::TextureFilter,
        clear_color: Option<GpuColor>,
    ) -> Result<(), GpuRenderError> {
        self.render_texture_region(
            texture,
            crate::Rect::new(0, 0, texture.width(), texture.height()),
            destination,
            filter,
            clear_color,
        )
    }

    /// Clears the target without drawing geometry.
    #[rustfmt::skip]
    pub fn clear(&mut self, color: GpuColor) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        if !color.is_valid() {
            return Err(GpuRenderError::InvalidColor);
        }
        let mut encoder = self.context._device.create_command_encoder(
            &wgpu::CommandEncoderDescriptor {
                label: Some("GhostEngine target clear encoder"),
            },
        );
        self.encode_authoritative_clear(&mut encoder, color);
        self.context._queue.submit(Some(encoder.finish()));
        Ok(())
    }

    /// Clears the target and draws tessellated path triangles on the GPU.
    ///
    /// The path must already be flattened and transformed into target pixel
    /// coordinates. This entry point is useful for incremental GPU path
    /// integration; DisplayList routing is handled separately.
    pub fn render_path(
        &mut self,
        geometry: &crate::FlattenedPath,
        fill_rule: GpuPathFillRule,
        color: GpuColor,
        clear_color: GpuColor,
    ) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        if !color.is_valid() || !clear_color.is_valid() {
            return Err(GpuRenderError::InvalidColor);
        }
        let rule = match fill_rule {
            GpuPathFillRule::EvenOdd => crate::gpu_tessellation::FillRule::EvenOdd,
            GpuPathFillRule::NonZero => crate::gpu_tessellation::FillRule::NonZero,
        };
        let mut triangles = core::mem::take(&mut self.path_triangles);
        triangles.clear();
        let tessellation_result = self
            .path_tessellation_scratch
            .tessellate(geometry, rule)
            .map_err(|error| GpuRenderError::AllocationFailed {
                requested_bytes: error.requested_bytes,
            })
            .and_then(|mesh| {
                triangles
                    .try_reserve_exact(mesh.len())
                    .map_err(|_| GpuRenderError::AllocationFailed {
                        requested_bytes: mesh
                            .len()
                            .saturating_mul(core::mem::size_of::<GpuTriangle>()),
                    })
                    .map(|()| {
                        triangles.extend(
                            mesh.iter()
                                .copied()
                                .map(|points| GpuTriangle::new(points, color)),
                        );
                    })
            });
        let result =
            tessellation_result.and_then(|()| self.render_triangles(&triangles, clear_color));
        self.path_triangles = triangles;
        result
    }

    /// Clears the target and draws a batch of solid triangles in one GPU pass.
    ///
    /// Vertices contain target-pixel positions and per-vertex RGBA colors.
    /// Triangle order is preserved for alpha blending.
    pub fn render_triangles(
        &mut self,
        triangles: &[GpuTriangle],
        clear_color: GpuColor,
    ) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        if !clear_color.is_valid() {
            return Err(GpuRenderError::InvalidColor);
        }
        for triangle in triangles {
            if !triangle.is_valid() {
                return Err(GpuRenderError::InvalidTriangle);
            }
        }

        const VERTEX_STRIDE: u64 = 24;
        let triangle_count =
            u64::try_from(triangles.len()).map_err(|_| GpuRenderError::BatchTooLarge {
                requested_bytes: u64::MAX,
                limit_bytes: self.context._device.limits().max_buffer_size,
            })?;
        let vertex_count = triangle_count
            .checked_mul(3)
            .ok_or(GpuRenderError::BatchTooLarge {
                requested_bytes: u64::MAX,
                limit_bytes: self.context._device.limits().max_buffer_size,
            })?;
        let required_bytes =
            vertex_count
                .checked_mul(VERTEX_STRIDE)
                .ok_or(GpuRenderError::BatchTooLarge {
                    requested_bytes: u64::MAX,
                    limit_bytes: self.context._device.limits().max_buffer_size,
                })?;
        let max_buffer_size = self.context._device.limits().max_buffer_size;
        if required_bytes > max_buffer_size {
            return Err(GpuRenderError::BatchTooLarge {
                requested_bytes: required_bytes,
                limit_bytes: max_buffer_size,
            });
        }
        let vertex_count =
            u32::try_from(vertex_count).map_err(|_| GpuRenderError::BatchTooLarge {
                requested_bytes: required_bytes,
                limit_bytes: max_buffer_size,
            })?;

        if !triangles.is_empty() {
            let capacity =
                usize::try_from(required_bytes).map_err(|_| GpuRenderError::BatchTooLarge {
                    requested_bytes: required_bytes,
                    limit_bytes: max_buffer_size.min(usize::MAX as u64),
                })?;
            self.triangle_vertex_staging.clear();
            self.triangle_vertex_staging
                .try_reserve_exact(capacity)
                .map_err(|_| GpuRenderError::AllocationFailed {
                    requested_bytes: capacity,
                })?;
            for triangle in triangles {
                for point in triangle.points {
                    for value in [
                        point.x,
                        point.y,
                        triangle.color.red,
                        triangle.color.green,
                        triangle.color.blue,
                        triangle.color.alpha,
                    ] {
                        self.triangle_vertex_staging
                            .extend_from_slice(&value.to_ne_bytes());
                    }
                }
            }
            if required_bytes > self.triangle_vertex_capacity {
                let new_capacity = next_gpu_buffer_capacity(
                    self.triangle_vertex_capacity,
                    required_bytes,
                    max_buffer_size,
                )?;
                self.triangle_vertex_buffer =
                    self.context._device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("GhostEngine expanded triangle vertex buffer"),
                        size: new_capacity,
                        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                self.triangle_vertex_capacity = new_capacity;
            }
            self.uploaded_frame_id = None;
            self.context._queue.write_buffer(
                &self.triangle_vertex_buffer,
                0,
                &self.triangle_vertex_staging,
            );
        }

        let mut encoder =
            self.context
                ._device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("GhostEngine 2D triangle command encoder"),
                });

        let clear = wgpu::Color {
            r: f64::from(clear_color.red * clear_color.alpha),
            g: f64::from(clear_color.green * clear_color.alpha),
            b: f64::from(clear_color.blue * clear_color.alpha),
            a: f64::from(clear_color.alpha),
        };

        if self.sample_count > 1 {
            // Keep the direct triangle API on the same resolve/composite path as
            // DisplayList MSAA runs. Resolving straight into the authoritative
            // target bypasses the overlay architecture and is not portable on
            // all native backends.
            {
                let _clear_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("GhostEngine 2D triangle target clear"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &self.view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(clear),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
            }
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("GhostEngine 2D multisample triangle overlay pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: self
                            .multisample_view
                            .as_ref()
                            .expect("MSAA target requires a multisample attachment"),
                        resolve_target: self.multisample_resolve_view.as_ref(),
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                pass.set_pipeline(&self.triangle_pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                if vertex_count > 0 {
                    pass.set_vertex_buffer(0, self.triangle_vertex_buffer.slice(..));
                    pass.draw(0..vertex_count, 0..1);
                }
            }
            self.encode_multisample_overlay_composite(&mut encoder);
        } else {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("GhostEngine 2D triangle pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.triangle_pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            if vertex_count > 0 {
                pass.set_vertex_buffer(0, self.triangle_vertex_buffer.slice(..));
                pass.draw(0..vertex_count, 0..1);
            }
        }
        self.context._queue.submit(Some(encoder.finish()));
        Ok(())
    }

    /// Resizes the off-screen target without rebuilding its render pipeline.
    ///
    /// The new texture and view replace the previous target, while the device,
    /// queue, pipeline, bind group, and reusable instance buffer remain intact.
    /// The operation validates dimensions before changing the current target.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        validate_target_dimensions(
            width,
            height,
            self.context._device.limits().max_texture_dimension_2d,
        )?;

        if (width, height) == (self.width, self.height) {
            return Ok(());
        }

        let texture = self
            .context
            ._device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("GhostEngine 2D resized off-screen target"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let multisample_attachment =
            create_multisample_attachment(&self.context, width, height, self.sample_count);
        let (multisample_texture, multisample_view) = match multisample_attachment {
            Some((texture, view)) => (Some(texture), Some(view)),
            None => (None, None),
        };
        let multisample_resolve_texture = (self.sample_count > 1).then(|| {
            self.context
                ._device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some("GhostEngine resized resolved MSAA overlay"),
                    size: wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
        });
        let multisample_resolve_view = multisample_resolve_texture
            .as_ref()
            .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()));
        let multisample_composite_bind_group =
            multisample_resolve_view.as_ref().map(|resolve_view| {
                self.context
                    ._device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("GhostEngine resized MSAA overlay composite bind group"),
                        layout: &self.multisample_composite_bind_group_layout,
                        entries: &[wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(resolve_view),
                        }],
                    })
            });
        let viewport_bytes = viewport_uniform_bytes(width, height);
        self.context
            ._queue
            .write_buffer(&self._uniform_buffer, 0, &viewport_bytes);

        self._texture = texture;
        self._multisample_resolve_texture = multisample_resolve_texture;
        self.multisample_resolve_view = multisample_resolve_view;
        self.multisample_composite_bind_group = multisample_composite_bind_group;
        self.view = view;
        self.texture_generation = self.texture_generation.wrapping_add(1);
        self._multisample_texture = multisample_texture;
        self.multisample_view = multisample_view;
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Returns the target dimensions in pixels.
    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Returns the antialiasing policy selected when this target was created.
    ///
    /// This distinguishes an explicit CPU-coverage choice from hardware that
    /// does not support multisampling, even when both use a single sample.
    #[must_use]
    pub const fn antialiasing_mode(&self) -> GpuAntialiasingMode {
        self.antialiasing_mode
    }

    /// Returns the active rasterization sample count (4x or 1x).
    ///
    /// Four samples are used when the format advertises resolve support.
    /// Adapters exposing only two-sample resolve currently use CPU coverage
    /// until the ordered two-sample path passes cross-backend pixel parity.
    /// All rendering APIs share the attachment and resolve into the regular target.
    #[must_use]
    pub const fn antialiasing_sample_count(&self) -> u32 {
        self.sample_count
    }

    /// Reads the full resolved target into a newly allocated, tightly packed RGBA8 vector.
    ///
    /// The GPU staging buffer is retained and reused by this target. For repeated
    /// captures, prefer read_pixels_into to also reuse the CPU output allocation.
    /// This operation synchronizes with the GPU and is intended for screenshots,
    /// diagnostics and pixel-reference tests, not for a latency-sensitive frame loop.
    /// Returned RGB channels are premultiplied by alpha, matching WGPU source-over blending.
    pub fn read_pixels(&self) -> Result<Vec<u8>, GpuRenderError> {
        self.read_pixels_region(crate::Rect::new(0, 0, self.width, self.height))
    }

    /// Reads the full target into caller-owned, tightly packed row-major RGBA8 storage.
    ///
    /// Existing vector capacity is reused when it is large enough. The target also
    /// retains its GPU staging buffer between calls, growing it geometrically only
    /// when a larger target requires more storage.
    pub fn read_pixels_into(&self, pixels: &mut Vec<u8>) -> Result<(), GpuRenderError> {
        self.read_pixels_region_into(crate::Rect::new(0, 0, self.width, self.height), pixels)
    }

    /// Reads a target rectangle into a newly allocated, tightly packed RGBA8 vector.
    ///
    /// The rectangle must be non-empty and entirely inside the target. Pixels are
    /// returned row-major from the rectangle's top-left corner.
    pub fn read_pixels_region(&self, region: crate::Rect) -> Result<Vec<u8>, GpuRenderError> {
        let mut pixels = Vec::new();
        self.read_pixels_region_into(region, &mut pixels)?;
        Ok(pixels)
    }

    /// Reads a target rectangle into caller-owned, tightly packed row-major RGBA8 storage.
    ///
    /// The rectangle must be non-empty and entirely inside the target. Existing
    /// output capacity and the target's GPU staging allocation are reused when possible.
    pub fn read_pixels_region_into(
        &self,
        region: crate::Rect,
        pixels: &mut Vec<u8>,
    ) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        let right = u64::from(region.x) + u64::from(region.width);
        let bottom = u64::from(region.y) + u64::from(region.height);
        if region.width == 0
            || region.height == 0
            || right > u64::from(self.width)
            || bottom > u64::from(self.height)
        {
            return Err(GpuRenderError::InvalidRectangle);
        }

        let (padded_bytes_per_row, buffer_size, output_size) =
            readback_buffer_layout(region.width, region.height)?;
        let max_buffer_size = self.context._device.limits().max_buffer_size;
        if buffer_size > max_buffer_size {
            return Err(GpuRenderError::BatchTooLarge {
                requested_bytes: buffer_size,
                limit_bytes: max_buffer_size,
            });
        }

        pixels.clear();
        pixels
            .try_reserve_exact(output_size)
            .map_err(|_| GpuRenderError::AllocationFailed {
                requested_bytes: output_size,
            })?;
        pixels.resize(output_size, 0);

        let mut readback = self.readback_buffer.lock().map_err(|_| {
            GpuRenderError::ReadbackFailed("readback staging buffer lock was poisoned".to_owned())
        })?;
        if readback.capacity_bytes < buffer_size {
            let new_capacity =
                next_gpu_buffer_capacity(readback.capacity_bytes, buffer_size, max_buffer_size)?;
            let buffer = self.context._device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("GhostEngine reusable off-screen pixel readback"),
                size: new_capacity,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            readback.buffer = Some(buffer);
            readback.capacity_bytes = new_capacity;
            readback.reallocations = readback.reallocations.saturating_add(1);
        }
        let buffer = readback
            .buffer
            .as_ref()
            .expect("readback buffer is allocated for every non-empty region");

        let mut encoder =
            self.context
                ._device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("GhostEngine off-screen pixel readback encoder"),
                });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self._texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: region.x,
                    y: region.y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(region.height),
                },
            },
            wgpu::Extent3d {
                width: region.width,
                height: region.height,
                depth_or_array_layers: 1,
            },
        );
        let _submission = self.context._queue.submit(Some(encoder.finish()));

        let slice = buffer.slice(..buffer_size);
        let (sender, receiver) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        // wgpu 24 exposes the blocking poll policy as Maintain::Wait.
        // Its return value reports queue state; it is not a fallible Result.
        let _queue_empty = self.context._device.poll(wgpu::Maintain::Wait);
        let map_result = receiver
            .recv()
            .map_err(|error| GpuRenderError::ReadbackFailed(error.to_string()))
            .and_then(|result| {
                result.map_err(|error| GpuRenderError::ReadbackFailed(error.to_string()))
            });
        if let Err(error) = map_result {
            buffer.unmap();
            return Err(error);
        }

        let mapped = slice.get_mapped_range();
        let copy_result = copy_readback_rows(
            &mapped,
            region.width,
            region.height,
            padded_bytes_per_row,
            pixels,
        );
        drop(mapped);
        buffer.unmap();
        copy_result?;
        Ok(())
    }

    /// Returns capacity and growth counters for the retained readback staging buffer.
    #[must_use]
    pub fn readback_stats(&self) -> GpuReadbackStats {
        let readback = self
            .readback_buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        GpuReadbackStats {
            buffer_capacity_bytes: readback.capacity_bytes,
            buffer_reallocations: readback.reallocations,
        }
    }

    /// Clears the target and draws one solid rectangle on the GPU.
    pub fn render_rect(
        &mut self,
        rect: GpuRect,
        color: GpuColor,
        clear_color: GpuColor,
    ) -> Result<(), GpuRenderError> {
        self.render_rects(&[GpuRectInstance::new(rect, color)], clear_color)
    }

    /// Clears the target and draws a batch of solid rectangles in one GPU pass.
    ///
    /// Rectangles are submitted as one vertex buffer and one draw call, avoiding
    /// a separate render pass and pipeline submission for every primitive.
    /// Coordinates use a top-left origin and target pixels; out-of-bounds
    /// geometry is clipped by the GPU viewport.
    pub fn render_rects(
        &mut self,
        rectangles: &[GpuRectInstance],
        clear_color: GpuColor,
    ) -> Result<(), GpuRenderError> {
        self.ensure_device_available()?;
        if !clear_color.is_valid() {
            return Err(GpuRenderError::InvalidColor);
        }

        for instance in rectangles {
            if !instance.rect.is_valid() {
                return Err(GpuRenderError::InvalidRectangle);
            }
            if !instance.color.is_valid() {
                return Err(GpuRenderError::InvalidColor);
            }
        }

        const INSTANCE_STRIDE: u64 = 32;
        let instance_count =
            u64::try_from(rectangles.len()).map_err(|_| GpuRenderError::BatchTooLarge {
                requested_bytes: u64::MAX,
                limit_bytes: self.context._device.limits().max_buffer_size,
            })?;
        let required_bytes =
            instance_count
                .checked_mul(INSTANCE_STRIDE)
                .ok_or(GpuRenderError::BatchTooLarge {
                    requested_bytes: u64::MAX,
                    limit_bytes: self.context._device.limits().max_buffer_size,
                })?;
        let max_buffer_size = self.context._device.limits().max_buffer_size;
        if required_bytes > max_buffer_size {
            return Err(GpuRenderError::BatchTooLarge {
                requested_bytes: required_bytes,
                limit_bytes: max_buffer_size,
            });
        }
        let instance_count =
            u32::try_from(instance_count).map_err(|_| GpuRenderError::BatchTooLarge {
                requested_bytes: required_bytes,
                limit_bytes: max_buffer_size,
            })?;

        if !rectangles.is_empty() {
            let vertex_capacity =
                usize::try_from(required_bytes).map_err(|_| GpuRenderError::BatchTooLarge {
                    requested_bytes: required_bytes,
                    limit_bytes: max_buffer_size.min(usize::MAX as u64),
                })?;
            self.vertex_staging.clear();
            self.vertex_staging
                .try_reserve_exact(vertex_capacity)
                .map_err(|_| GpuRenderError::AllocationFailed {
                    requested_bytes: vertex_capacity,
                })?;
            for instance in rectangles {
                let rect = instance.rect;
                let color = instance.color;
                for value in [
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    color.red,
                    color.green,
                    color.blue,
                    color.alpha,
                ] {
                    self.vertex_staging.extend_from_slice(&value.to_ne_bytes());
                }
            }

            if required_bytes > self.vertex_capacity {
                let new_capacity = next_gpu_buffer_capacity(
                    self.vertex_capacity,
                    required_bytes,
                    max_buffer_size,
                )?;
                self.vertex_buffer = self.context._device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("GhostEngine expanded rectangle vertex buffer"),
                    size: new_capacity,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.vertex_capacity = new_capacity;
            }
            self.uploaded_frame_id = None;
            self.context
                ._queue
                .write_buffer(&self.vertex_buffer, 0, &self.vertex_staging);
        }

        let mut encoder =
            self.context
                ._device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("GhostEngine 2D rectangle command encoder"),
                });
        let multisampled = self.sample_count > 1;
        if multisampled {
            self.encode_authoritative_clear(&mut encoder, clear_color);
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("GhostEngine 2D rectangle pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: if multisampled {
                        self.multisample_view
                            .as_ref()
                            .expect("MSAA rectangle pass requires a multisample attachment")
                    } else {
                        &self.view
                    },
                    resolve_target: if multisampled {
                        self.multisample_resolve_view.as_ref()
                    } else {
                        None
                    },
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(if multisampled {
                            wgpu::Color::TRANSPARENT
                        } else {
                            wgpu::Color {
                                r: f64::from(clear_color.red * clear_color.alpha),
                                g: f64::from(clear_color.green * clear_color.alpha),
                                b: f64::from(clear_color.blue * clear_color.alpha),
                                a: f64::from(clear_color.alpha),
                            }
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            if instance_count > 0 {
                pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
                pass.draw(0..6, 0..instance_count);
            }
        }
        if multisampled {
            self.encode_multisample_overlay_composite(&mut encoder);
        }
        self.context._queue.submit(Some(encoder.finish()));
        Ok(())
    }
}

impl GpuOffscreenTarget<'static> {
    fn recreate_from(
        source: &GpuOffscreenTarget<'_>,
        context: GpuContext,
    ) -> Result<GpuOffscreenTarget<'static>, GpuRenderError> {
        let retained_textures: Vec<Arc<crate::Texture>> = source
            .texture_cache_lru
            .order
            .values()
            .filter_map(|texture_id| source.texture_cache.get(texture_id))
            .map(|resource| Arc::clone(&resource.source))
            .collect();
        let mut replacement = GpuOffscreenTarget::new_with_context(
            context,
            source.width,
            source.height,
            source.antialiasing_mode,
        )?;
        replacement.set_texture_cache_budget_bytes(source.texture_cache_budget_bytes);
        replacement
            .set_display_list_cpu_workspace_budget(source.display_list_cpu_workspace_budget_bytes);
        for texture in &retained_textures {
            replacement.ensure_texture_cached(Arc::clone(texture))?;
        }
        Ok(replacement)
    }

    /// Creates an off-screen target that owns a shared WGPU context handle.
    ///
    /// This is intended for event-loop integrations that initialize the GPU
    /// after a native window is created and must keep the target independently
    /// owned by the event-loop application state.
    pub fn new_owned(context: GpuContext, width: u32, height: u32) -> Result<Self, GpuRenderError> {
        Self::new_with_context(context, width, height, GpuAntialiasingMode::Multisample)
    }

    /// Owned-context variant with an explicit target-wide antialiasing policy.
    pub fn new_owned_with_antialiasing(
        context: GpuContext,
        width: u32,
        height: u32,
        antialiasing: GpuAntialiasingMode,
    ) -> Result<Self, GpuRenderError> {
        Self::new_with_context(context, width, height, antialiasing)
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    use super::{
        gpu_device_limits, next_gpu_buffer_capacity, select_msaa_sample_count,
        select_msaa_sample_count_for_mode, texture_sampling_bounds, texture_sampling_edges,
        validate_display_list_batches, viewport_uniform_bytes, GpuAntialiasingMode,
        GpuBatchCoverage, GpuColor, GpuContext, GpuDisplayListBatch, GpuFrameStats, GpuInitError,
        GpuOffscreenTarget, GpuRect, GpuRectInstance, GpuRenderError, GpuRequestOptions,
        GpuTriangle,
    };

    #[test]
    fn production_msaa_selection_never_enables_unvalidated_two_x() {
        use wgpu::TextureFormatFeatureFlags as Flags;

        let resolve = Flags::MULTISAMPLE_RESOLVE;
        assert_eq!(
            select_msaa_sample_count(Flags::MULTISAMPLE_X2 | resolve),
            1,
            "2x-only adapters must retain the single-sample CPU-coverage fallback"
        );
        assert_eq!(
            select_msaa_sample_count(Flags::MULTISAMPLE_X2),
            1,
            "2x without resolve support must remain disabled"
        );
        assert_eq!(
            select_msaa_sample_count(Flags::MULTISAMPLE_X4 | resolve),
            4,
            "validated 4x remains the preferred native multisample mode"
        );
        assert_eq!(
            select_msaa_sample_count(Flags::MULTISAMPLE_X2 | Flags::MULTISAMPLE_X4 | resolve),
            4,
            "an adapter exposing both counts must select validated 4x, never 2x"
        );
    }

    // WGPU source-over blending stores premultiplied RGB in the RGBA8 target,
    // while the CPU framebuffer uses straight alpha. Compare equivalent values.
    pub(super) fn assert_premultiplied_rgba_matches_cpu(gpu: &[u8], cpu: &[u8], context: &str) {
        assert_eq!(
            gpu.len(),
            cpu.len(),
            "{context}: readback dimensions differ"
        );
        assert_eq!(gpu.len() % 4, 0, "{context}: RGBA data is incomplete");
        for (pixel_index, (gpu, cpu)) in gpu.chunks_exact(4).zip(cpu.chunks_exact(4)).enumerate() {
            for channel in 0..3 {
                let premultiplied =
                    ((u16::from(cpu[channel]) * u16::from(cpu[3]) + 127) / 255) as u8;
                let difference = gpu[channel].abs_diff(premultiplied);
                assert!(
                    difference <= 1,
                    "{context}: pixel {pixel_index}, channel {channel}: GPU={} CPU-premultiplied={} (difference {difference})",
                    gpu[channel],
                    premultiplied,
                );
            }
            assert_eq!(
                gpu[3], cpu[3],
                "{context}: pixel {pixel_index} alpha must exactly match CPU"
            );
        }
    }

    #[test]
    fn translucent_rectangle_compositing_matches_cpu_framebuffer() {
        let context = match pollster::block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => {
                let fallback = GpuRequestOptions {
                    force_fallback_adapter: true,
                    ..GpuRequestOptions::default()
                };
                match pollster::block_on(GpuContext::request(fallback)) {
                    Ok(context) => context,
                    Err(GpuInitError::AdapterUnavailable(_)) => return,
                    Err(error) => panic!("fallback GPU adapter could not initialize: {error}"),
                }
            }
            Err(error) => panic!("GPU adapter could not initialize: {error}"),
        };

        let width = 13;
        let height = 9;
        let clear = crate::Color::TRANSPARENT;
        let rectangles = [
            (
                crate::Rect::new(1, 1, 9, 6),
                crate::Color::rgba(220, 35, 70, 128),
            ),
            (
                crate::Rect::new(4, 2, 8, 6),
                crate::Color::rgba(25, 180, 95, 160),
            ),
            (
                crate::Rect::new(6, 0, 4, 8),
                crate::Color::rgba(45, 80, 230, 72),
            ),
        ];
        let gpu_rectangles: Vec<_> = rectangles
            .iter()
            .map(|(rect, color)| {
                GpuRectInstance::new(
                    GpuRect::new(
                        rect.x as f32,
                        rect.y as f32,
                        rect.width as f32,
                        rect.height as f32,
                    ),
                    GpuColor::from(*color),
                )
            })
            .collect();

        let mut gpu_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create translucent compositing GPU target");
        gpu_target
            .render_rects(&gpu_rectangles, GpuColor::from(clear))
            .expect("render overlapping translucent GPU rectangles");
        let gpu_pixels = gpu_target
            .read_pixels()
            .expect("read translucent GPU rectangle pixels");

        let mut cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create translucent compositing CPU reference");
        // Framebuffer::fill_rect intentionally replaces pixels; compositing
        // must be explicit in the CPU reference fixture.
        for (rect, color) in rectangles {
            let clipped = rect
                .intersection(crate::Rect::new(0, 0, width, height))
                .expect("fixture rectangle intersects target");
            for y in clipped.y..clipped.y + clipped.height {
                let row_start = y as usize * width as usize;
                for x in clipped.x..clipped.x + clipped.width {
                    let index = row_start + x as usize;
                    let destination = cpu_target.pixels()[index];
                    cpu_target.pixels_mut()[index] = color.blend_over(destination);
                }
            }
        }
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        assert_premultiplied_rgba_matches_cpu(
            &gpu_pixels,
            &cpu_pixels,
            "overlapping translucent rectangles",
        );
    }

    #[test]
    fn translucent_fill_rects_display_list_matches_cpu_replay() {
        let context = match pollster::block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => {
                let fallback = GpuRequestOptions {
                    force_fallback_adapter: true,
                    ..GpuRequestOptions::default()
                };
                match pollster::block_on(GpuContext::request(fallback)) {
                    Ok(context) => context,
                    Err(GpuInitError::AdapterUnavailable(_)) => return,
                    Err(error) => panic!("fallback GPU adapter could not initialize: {error}"),
                }
            }
            Err(error) => panic!("GPU adapter could not initialize: {error}"),
        };
        let (width, height) = (16, 10);
        let mut list = crate::DisplayList::new();
        list.clear_color(crate::Color::rgb(20, 30, 50));
        list.fill_rects(
            &[crate::Rect::new(1, 1, 9, 6), crate::Rect::new(5, 3, 9, 6)],
            crate::Color::rgba(220, 60, 40, 128),
        );
        list.fill_rects(
            &[crate::Rect::new(0, 0, 16, 2)],
            crate::Color::rgba(40, 200, 90, 64),
        );

        let mut cpu = crate::Framebuffer::new(width, height, crate::Color::BLACK).unwrap();
        list.replay(&mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut target =
            super::GpuOffscreenTarget::new(&context, width, height).expect("create parity target");
        target
            .render_display_list(&list)
            .expect("render translucent fill_rects on GPU");
        let gpu_pixels = target.read_pixels().expect("read GPU pixels");
        assert_premultiplied_rgba_matches_cpu(
            &gpu_pixels,
            &cpu_pixels,
            "translucent fill_rects display list",
        );
    }

    #[test]
    fn multisample_rectangles_match_cpu_framebuffer() {
        let context = match pollster::block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => {
                let fallback = GpuRequestOptions {
                    force_fallback_adapter: true,
                    ..GpuRequestOptions::default()
                };
                match pollster::block_on(GpuContext::request(fallback)) {
                    Ok(context) => context,
                    Err(GpuInitError::AdapterUnavailable(_)) => return,
                    Err(error) => panic!("fallback GPU adapter could not initialize: {error}"),
                }
            }
            Err(error) => panic!("GPU adapter could not initialize: {error}"),
        };

        use wgpu::TextureFormatFeatureFlags as Flags;
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !flags.contains(Flags::MULTISAMPLE_X4 | Flags::MULTISAMPLE_RESOLVE) {
            return;
        }

        let width = 13;
        let height = 9;
        let clear = crate::Color::rgb(13, 27, 41);
        let rectangles = [
            (
                crate::Rect::new(1, 1, 9, 6),
                crate::Color::rgba(220, 35, 70, 128),
            ),
            (
                crate::Rect::new(4, 2, 8, 6),
                crate::Color::rgba(25, 180, 95, 160),
            ),
            (
                crate::Rect::new(6, 0, 4, 8),
                crate::Color::rgba(45, 80, 230, 72),
            ),
        ];
        let gpu_rectangles: Vec<_> = rectangles
            .iter()
            .map(|(rect, color)| {
                GpuRectInstance::new(
                    GpuRect::new(
                        rect.x as f32,
                        rect.y as f32,
                        rect.width as f32,
                        rect.height as f32,
                    ),
                    GpuColor::from(*color),
                )
            })
            .collect();

        let mut gpu_target = super::GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            width,
            height,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create four-sample rectangle target");
        gpu_target
            .render_rects(&gpu_rectangles, GpuColor::from(clear))
            .expect("render overlapping translucent four-sample rectangles");
        let gpu_pixels = gpu_target
            .read_pixels()
            .expect("read four-sample rectangle pixels");

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create rectangle CPU reference");
        for (rect, color) in rectangles {
            let clipped = rect
                .intersection(crate::Rect::new(0, 0, width, height))
                .expect("fixture rectangle intersects target");
            for y in clipped.y..clipped.y + clipped.height {
                let row_start = y as usize * width as usize;
                for x in clipped.x..clipped.x + clipped.width {
                    let index = row_start + x as usize;
                    let destination = cpu_target.pixels()[index];
                    cpu_target.pixels_mut()[index] = color.blend_over(destination);
                }
            }
        }
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        assert_premultiplied_rgba_matches_cpu(
            &gpu_pixels,
            &cpu_pixels,
            "overlapping translucent four-sample rectangles",
        );
    }

    #[test]
    fn offscreen_target_recreation_restores_resident_texture_cache() {
        let context = match pollster::block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => return,
            Err(error) => panic!("available GPU adapter could not initialize: {error}"),
        };
        let texture_a = crate::Texture::new(
            2,
            2,
            vec![
                crate::Color::rgb(231, 17, 29),
                crate::Color::rgb(19, 223, 41),
                crate::Color::rgb(37, 53, 239),
                crate::Color::rgb(211, 197, 23),
            ],
        )
        .expect("create first recovery texture");
        let texture_b = crate::Texture::new(2, 2, vec![crate::Color::rgb(12, 34, 56); 4])
            .expect("create second recovery texture");
        let texture_c = crate::Texture::new(2, 2, vec![crate::Color::rgb(78, 90, 123); 4])
            .expect("create third recovery texture");
        let mut original = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            8,
            6,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create original target");
        // Three 2x2 RGBA textures cannot all fit: touching A before inserting
        // C must evict B, so the recovery snapshot contains A and C only.
        original.set_texture_cache_budget_bytes(32);
        let draw_texture =
            |target: &mut GpuOffscreenTarget<'_>, texture: &crate::Texture, x: f32| {
                target
                    .render_texture(
                        texture,
                        GpuRect::new(x, 1.0, 2.0, 2.0),
                        crate::texture::TextureFilter::Nearest,
                        Some(GpuColor::from(crate::Color::TRANSPARENT)),
                    )
                    .expect("render texture in recovery cache fixture");
            };
        draw_texture(&mut original, &texture_a, 0.0);
        draw_texture(&mut original, &texture_b, 2.0);
        draw_texture(&mut original, &texture_a, 4.0);
        draw_texture(&mut original, &texture_c, 6.0);
        let texture_a_id = texture_a.gpu_cache_id();
        let texture_b_id = texture_b.gpu_cache_id();
        let texture_c_id = texture_c.gpu_cache_id();
        assert_eq!(original.cached_texture_count(), 2);
        assert_eq!(original.cached_texture_bytes(), 32);
        assert!(original.texture_cache.contains_key(&texture_a_id));
        assert!(!original.texture_cache.contains_key(&texture_b_id));
        assert!(original.texture_cache.contains_key(&texture_c_id));
        let cached_bytes = original.cached_texture_bytes();
        let cache_budget = original.texture_cache_budget_bytes();
        original.set_display_list_cpu_workspace_budget(Some(64 * 1024));

        // Request a second independent WGPU context so this regression
        // exercises resource re-upload onto a replacement device, not merely
        // target reconstruction on the original device.
        let replacement_context =
            match pollster::block_on(GpuContext::request(GpuRequestOptions::default())) {
                Ok(context) => context,
                Err(GpuInitError::AdapterUnavailable(_)) => return,
                Err(error) => panic!("replacement GPU context could not initialize: {error}"),
            };
        // Exercise the borrowed and owned recovery APIs against the same
        // replacement device. Both must restore policy, budgets and resident
        // CPU-backed assets rather than only rebuilding the render target.
        let mut borrowed_replacement = original
            .recreate(&replacement_context)
            .expect("recreate borrowed target and restore resident textures");
        assert!(!borrowed_replacement.is_device_lost());
        assert_eq!(borrowed_replacement.width, 8);
        assert_eq!(borrowed_replacement.height, 6);
        assert_eq!(
            borrowed_replacement.antialiasing_mode(),
            GpuAntialiasingMode::CpuCoverage
        );
        assert_eq!(borrowed_replacement.cached_texture_count(), 2);
        assert_eq!(borrowed_replacement.cached_texture_bytes(), cached_bytes);
        assert!(borrowed_replacement
            .texture_cache
            .contains_key(&texture_a_id));
        assert!(!borrowed_replacement
            .texture_cache
            .contains_key(&texture_b_id));
        assert!(borrowed_replacement
            .texture_cache
            .contains_key(&texture_c_id));
        assert_eq!(
            borrowed_replacement.texture_cache_budget_bytes(),
            cache_budget
        );
        assert_eq!(
            borrowed_replacement.display_list_cpu_workspace_budget(),
            Some(64 * 1024)
        );
        draw_texture(&mut borrowed_replacement, &texture_b, 2.0);
        assert_eq!(borrowed_replacement.cached_texture_count(), 2);
        assert!(!borrowed_replacement
            .texture_cache
            .contains_key(&texture_a_id));
        assert!(borrowed_replacement
            .texture_cache
            .contains_key(&texture_b_id));
        assert!(borrowed_replacement
            .texture_cache
            .contains_key(&texture_c_id));

        let mut replacement = original
            .recreate_owned(replacement_context.clone())
            .expect("recreate owned target and restore resident textures");
        assert!(!replacement.is_device_lost());
        assert_eq!(replacement.width, 8);
        assert_eq!(replacement.height, 6);
        assert_eq!(
            replacement.antialiasing_mode(),
            GpuAntialiasingMode::CpuCoverage
        );
        assert_eq!(replacement.cached_texture_count(), 2);
        assert_eq!(replacement.cached_texture_bytes(), cached_bytes);
        assert!(replacement.texture_cache.contains_key(&texture_a_id));
        assert!(!replacement.texture_cache.contains_key(&texture_b_id));
        assert!(replacement.texture_cache.contains_key(&texture_c_id));
        assert_eq!(replacement.texture_cache_budget_bytes(), cache_budget);
        assert_eq!(
            replacement.display_list_cpu_workspace_budget(),
            Some(64 * 1024)
        );

        // Re-uploading B must evict the least-recently-used A after recovery.
        draw_texture(&mut replacement, &texture_b, 2.0);
        assert_eq!(replacement.cached_texture_count(), 2);
        assert!(!replacement.texture_cache.contains_key(&texture_a_id));
        assert!(replacement.texture_cache.contains_key(&texture_b_id));
        assert!(replacement.texture_cache.contains_key(&texture_c_id));

        // A replacement target must remain usable when the native window was
        // resized while the previous device was being lost.
        replacement
            .resize(11, 7)
            .expect("resize the restored target");
        assert_eq!(replacement.width, 11);
        assert_eq!(replacement.height, 7);
        assert_eq!(replacement.cached_texture_count(), 2);
        assert_eq!(replacement.cached_texture_bytes(), cached_bytes);

        // After resize, re-uploading A must evict C, preserving the restored
        // LRU order and proving that cache reuse still works on the new target.
        draw_texture(&mut replacement, &texture_a, 4.0);
        assert_eq!(replacement.cached_texture_count(), 2);
        assert!(replacement.texture_cache.contains_key(&texture_a_id));
        assert!(replacement.texture_cache.contains_key(&texture_b_id));
        assert!(!replacement.texture_cache.contains_key(&texture_c_id));
    }

    #[test]
    fn nearest_texture_uv_edges_match_cpu_pixel_center_mapping() {
        for (source_start, source_extent, destination_extent) in
            [(3.0, 2.0, 5.0), (2.0, 7.0, 3.0), (1.0, 1.0, 4.0)]
        {
            let [left, right] = texture_sampling_edges(
                source_start,
                source_extent,
                crate::texture::TextureFilter::Nearest,
            );
            let step = source_extent / destination_extent;
            for destination_offset in 0..destination_extent as u32 {
                let t = (destination_offset as f32 + 0.5) / destination_extent;
                let interpolated = left + (right - left) * t + 1.0e-6;
                let gpu_texel = interpolated.floor() as u32;
                let cpu_texel =
                    (source_start + (destination_offset as f32 + 0.5) * step).floor() as u32;
                assert_eq!(
                    gpu_texel, cpu_texel,
                    "source={source_start}+{source_extent}, destination={destination_extent}, offset={destination_offset}"
                );
            }
        }
    }

    #[test]
    fn bilinear_texture_uv_edges_span_source_region_and_clamp_to_texel_centers() {
        for (source_start, source_extent) in [(0.0, 1.0), (2.0, 5.0), (7.0, 2.0)] {
            let [left, right] = texture_sampling_edges(
                source_start,
                source_extent,
                crate::texture::TextureFilter::Bilinear,
            );
            assert_eq!(left, source_start);
            assert_eq!(right, source_start + source_extent);
            let bounds = texture_sampling_bounds(
                source_start,
                0.0,
                source_extent,
                1.0,
                16.0,
                4.0,
                crate::texture::TextureFilter::Bilinear,
            );
            assert_eq!(
                bounds[0],
                (source_start + 0.5).min(source_start + source_extent - 0.5) / 16.0
            );
            assert_eq!(
                bounds[2],
                (source_start + source_extent - 0.5).max(source_start + 0.5) / 16.0
            );
        }
    }

    #[test]
    fn bilinear_sampling_bounds_collapse_single_texel_axes_and_nearest_selects_integer_loads() {
        let cases = [
            (
                2.0,
                3.0,
                1.0,
                1.0,
                [2.5 / 8.0, 3.5 / 8.0, 2.5 / 8.0, 3.5 / 8.0],
            ),
            (
                1.0,
                2.0,
                1.0,
                4.0,
                [1.5 / 8.0, 2.5 / 8.0, 1.5 / 8.0, 5.5 / 8.0],
            ),
            (
                2.0,
                1.0,
                4.0,
                1.0,
                [2.5 / 8.0, 1.5 / 8.0, 5.5 / 8.0, 1.5 / 8.0],
            ),
        ];

        for (source_x, source_y, source_width, source_height, expected) in cases {
            assert_eq!(
                texture_sampling_bounds(
                    source_x,
                    source_y,
                    source_width,
                    source_height,
                    8.0,
                    8.0,
                    crate::texture::TextureFilter::Bilinear,
                ),
                expected,
                "single-texel axes must clamp to their only texel center",
            );
        }

        assert_eq!(
            texture_sampling_bounds(
                2.0,
                3.0,
                1.0,
                1.0,
                8.0,
                8.0,
                crate::texture::TextureFilter::Nearest,
            ),
            [-1.0, 0.0, 1.0, 1.0],
            "nearest sampling must select explicit integer texel loads",
        );
    }

    #[test]
    fn readback_returns_batched_and_clipped_rectangles_matching_cpu_pixels() {
        struct ThreadWake(std::thread::Thread);

        impl Wake for ThreadWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.unpark();
            }
        }

        fn block_on<F: Future>(future: F) -> F::Output {
            let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
            let mut context = Context::from_waker(&waker);
            let mut future = std::pin::pin!(future);
            loop {
                match future.as_mut().poll(&mut context) {
                    Poll::Ready(output) => return output,
                    Poll::Pending => std::thread::park(),
                }
            }
        }

        let context = match block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => return,
            Err(error) => panic!("available GPU adapter could not initialize: {error}"),
        };
        let width = 7;
        let height = 5;
        let clear = crate::Color::rgb(7, 11, 13);
        let rectangles = [
            (crate::Rect::new(0, 0, 4, 4), crate::Color::rgb(101, 31, 51)),
            (crate::Rect::new(2, 1, 4, 3), crate::Color::rgb(21, 151, 61)),
            (crate::Rect::new(6, 4, 3, 2), crate::Color::rgb(11, 41, 201)),
        ];
        let gpu_rectangles: Vec<_> = rectangles
            .iter()
            .map(|(rect, color)| {
                GpuRectInstance::new(
                    GpuRect::new(
                        rect.x as f32,
                        rect.y as f32,
                        rect.width as f32,
                        rect.height as f32,
                    ),
                    GpuColor::from(*color),
                )
            })
            .collect();
        let mut target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create readback test target");

        target
            .render_rects(&gpu_rectangles, GpuColor::from(clear))
            .expect("render batched readback test rectangles");
        let gpu_pixels = target.read_pixels().expect("read rendered target");
        let initial_readback_stats = target.readback_stats();
        assert_eq!(initial_readback_stats.buffer_reallocations, 1);
        assert!(initial_readback_stats.buffer_capacity_bytes >= 256 * u64::from(height));

        // Repeated captures reuse both the GPU staging allocation and the
        // caller-owned CPU vector's allocation.
        let mut reusable_pixels = Vec::new();
        target
            .read_pixels_into(&mut reusable_pixels)
            .expect("read into reusable pixel storage");
        let reusable_capacity = reusable_pixels.capacity();
        let reusable_pointer = reusable_pixels.as_ptr();
        target
            .read_pixels_into(&mut reusable_pixels)
            .expect("repeat read into reusable pixel storage");
        assert_eq!(reusable_pixels.as_ptr(), reusable_pointer);
        assert_eq!(reusable_pixels.capacity(), reusable_capacity);
        assert_eq!(reusable_pixels, gpu_pixels);
        assert_eq!(target.readback_stats(), initial_readback_stats);

        // Partial captures copy only the requested rectangle and keep the same
        // reusable staging allocation rather than reading the complete target.
        let region = crate::Rect::new(2, 1, 3, 2);
        let region_pixels = target
            .read_pixels_region(region)
            .expect("read a sub-rectangle of the target");
        let mut expected_region = Vec::new();
        for y in region.y..region.y + region.height {
            let row_start = ((y * width + region.x) * 4) as usize;
            let row_end = row_start + (region.width * 4) as usize;
            expected_region.extend_from_slice(&gpu_pixels[row_start..row_end]);
        }
        assert_eq!(region_pixels, expected_region);
        assert_eq!(target.readback_stats(), initial_readback_stats);

        let mut invalid_region_pixels = Vec::new();
        assert!(matches!(
            target
                .read_pixels_region_into(crate::Rect::new(6, 4, 2, 2), &mut invalid_region_pixels,),
            Err(GpuRenderError::InvalidRectangle)
        ));
        assert!(matches!(
            target
                .read_pixels_region_into(crate::Rect::new(0, 0, 0, 1), &mut invalid_region_pixels,),
            Err(GpuRenderError::InvalidRectangle)
        ));

        // Growing the target past the previous row-aligned allocation grows
        // the staging buffer once; subsequent reads at that size must reuse it.
        target.resize(129, 3).expect("resize readback target");
        target
            .render_rects(&[], GpuColor::from(clear))
            .expect("clear resized readback target");
        target
            .read_pixels_into(&mut reusable_pixels)
            .expect("read resized target into reusable storage");
        let grown_stats = target.readback_stats();
        assert_eq!(grown_stats.buffer_reallocations, 2);
        assert!(grown_stats.buffer_capacity_bytes >= 768 * 3);
        assert_eq!(reusable_pixels.len(), 129 * 3 * 4);
        target
            .read_pixels_into(&mut reusable_pixels)
            .expect("repeat read after readback buffer growth");
        assert_eq!(target.readback_stats(), grown_stats);

        let mut cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create CPU reference framebuffer");
        for (rect, color) in rectangles {
            cpu_target.fill_rect(rect, color);
        }
        let cpu_pixels = cpu_target.pixels();
        let cpu_rgba: Vec<u8> = cpu_pixels
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        assert_eq!(
            gpu_pixels, cpu_rgba,
            "GPU rectangle output must match every CPU framebuffer pixel"
        );

        let triangle_color = crate::Color::rgb(191, 73, 29);
        let points = [
            crate::Point::new(1, 1),
            crate::Point::new(6, 1),
            crate::Point::new(1, 4),
        ];
        let triangle = GpuTriangle::new(
            points.map(|point| crate::Vector::new(point.x as f32, point.y as f32)),
            GpuColor::from(triangle_color),
        );
        let mut triangle_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create triangle parity target");
        triangle_target
            .render_triangles(&[triangle], GpuColor::from(clear))
            .expect("render GPU triangle parity fixture");
        let triangle_gpu_pixels = triangle_target
            .read_pixels()
            .expect("read GPU triangle pixels");

        let mut triangle_cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create CPU triangle reference framebuffer");
        crate::rasterizer::fill_triangle(
            &mut triangle_cpu_target,
            points[0],
            points[1],
            points[2],
            triangle_color,
        );
        let triangle_cpu_rgba: Vec<u8> = triangle_cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();
        assert_eq!(
            triangle_gpu_pixels, triangle_cpu_rgba,
            "GPU triangle output must match every CPU framebuffer pixel"
        );

        // A 1:1 opaque texture draw is the first sampling case whose CPU and
        // GPU pixel centers have an exact, unambiguous correspondence.
        let texture_pixels = [
            crate::Color::rgb(231, 17, 29),
            crate::Color::rgb(19, 223, 41),
            crate::Color::rgb(37, 53, 239),
            crate::Color::rgb(211, 197, 23),
        ];
        let texture = crate::Texture::new(2, 2, texture_pixels.to_vec())
            .expect("create texture parity fixture");
        let texture_destination = crate::Rect::new(2, 1, 2, 2);
        let mut texture_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create texture parity target");
        texture_target
            .render_texture_region(
                &texture,
                crate::Rect::new(0, 0, 2, 2),
                GpuRect::new(2.0, 1.0, 2.0, 2.0),
                crate::texture::TextureFilter::Nearest,
                Some(GpuColor::from(clear)),
            )
            .expect("render nearest-filtered GPU texture");
        let texture_gpu_pixels = texture_target
            .read_pixels()
            .expect("read GPU texture pixels");

        let mut texture_cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create CPU texture reference framebuffer");
        crate::texture::draw_texture(
            &mut texture_cpu_target,
            &texture,
            texture_destination,
            crate::texture::TextureFilter::Nearest,
        );
        let texture_cpu_rgba: Vec<u8> = texture_cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();
        assert_eq!(
            texture_gpu_pixels, texture_cpu_rgba,
            "GPU nearest texture output must match every CPU framebuffer pixel"
        );

        // Exercise nearest-neighbor scaling and clipping with a non-square
        // destination. This catches coordinate drift beyond the 1:1 case.
        let scaled_destination = crate::Rect::new(1, 1, 5, 3);
        let scaled_clip = crate::Rect::new(2, 1, 3, 3);
        let mut scaled_gpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create scaled texture parity target");
        scaled_gpu_target
            .render_texture_region_clipped(
                &texture,
                crate::Rect::new(0, 0, 2, 2),
                GpuRect::new(1.0, 1.0, 5.0, 3.0),
                GpuRect::new(2.0, 1.0, 3.0, 3.0),
                crate::texture::TextureFilter::Nearest,
                Some(GpuColor::from(clear)),
            )
            .expect("render clipped scaled nearest GPU texture");
        let scaled_gpu_pixels = scaled_gpu_target
            .read_pixels()
            .expect("read clipped scaled GPU texture pixels");

        let mut scaled_cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create scaled CPU texture reference framebuffer");
        crate::texture::draw_texture_region_clipped(
            &mut scaled_cpu_target,
            &texture,
            crate::Rect::new(0, 0, texture.width(), texture.height()),
            scaled_destination,
            crate::texture::TextureFilter::Nearest,
            scaled_clip,
        );
        let scaled_cpu_rgba: Vec<u8> = scaled_cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();
        assert_eq!(
            scaled_gpu_pixels, scaled_cpu_rgba,
            "GPU clipped scaled nearest texture output must match every CPU pixel"
        );

        // A cropped atlas region must not sample adjacent texels while
        // bilinear filtering is scaled and clipped.
        let atlas_pixels = vec![
            crate::Color::rgb(5, 15, 235),
            crate::Color::rgb(231, 17, 29),
            crate::Color::rgb(19, 223, 41),
            crate::Color::rgb(241, 221, 7),
            crate::Color::rgb(11, 201, 219),
            crate::Color::rgb(37, 53, 239),
            crate::Color::rgb(211, 197, 23),
            crate::Color::rgb(241, 11, 201),
        ];
        let atlas = crate::Texture::new(4, 2, atlas_pixels).expect("create bilinear atlas fixture");
        let atlas_source = crate::Rect::new(1, 0, 2, 2);
        let atlas_destination = crate::Rect::new(1, 1, 5, 3);
        let atlas_clip = crate::Rect::new(2, 1, 3, 3);
        let mut atlas_gpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create bilinear atlas parity target");
        atlas_gpu_target
            .render_texture_region_clipped(
                &atlas,
                atlas_source,
                GpuRect::new(1.0, 1.0, 5.0, 3.0),
                GpuRect::new(2.0, 1.0, 3.0, 3.0),
                crate::texture::TextureFilter::Bilinear,
                Some(GpuColor::from(clear)),
            )
            .expect("render clipped bilinear atlas region");
        let atlas_gpu_pixels = atlas_gpu_target
            .read_pixels()
            .expect("read bilinear atlas GPU pixels");

        let mut atlas_cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create bilinear atlas CPU reference");
        crate::texture::draw_texture_region_clipped(
            &mut atlas_cpu_target,
            &atlas,
            atlas_source,
            atlas_destination,
            crate::texture::TextureFilter::Bilinear,
            atlas_clip,
        );
        let atlas_cpu_rgba: Vec<u8> = atlas_cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();
        assert_premultiplied_rgba_matches_cpu(
            &atlas_gpu_pixels,
            &atlas_cpu_rgba,
            "direct bilinear atlas region",
        );

        // Exercise the display-list texture batch path with a cropped atlas
        // region, scaling, clipping, and bilinear sampling.
        let mut atlas_list = crate::DisplayList::new();
        atlas_list.push_clip(atlas_clip);
        assert!(atlas_list.draw_texture_region(
            Arc::new(atlas.clone()),
            atlas_source,
            atlas_destination,
            crate::texture::TextureFilter::Bilinear,
        ));
        let mut atlas_list_gpu = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create bilinear display-list GPU target");
        atlas_list_gpu
            .render_display_list(&atlas_list)
            .expect("render bilinear display-list atlas region");
        let atlas_list_gpu_pixels = atlas_list_gpu
            .read_pixels()
            .expect("read bilinear display-list GPU pixels");
        let mut atlas_list_cpu = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
            .expect("create bilinear display-list CPU reference");
        crate::texture::draw_texture_region_clipped(
            &mut atlas_list_cpu,
            &atlas,
            atlas_source,
            atlas_destination,
            crate::texture::TextureFilter::Bilinear,
            atlas_clip,
        );
        let atlas_list_cpu_rgba: Vec<u8> = atlas_list_cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();
        assert_premultiplied_rgba_matches_cpu(
            &atlas_list_gpu_pixels,
            &atlas_list_cpu_rgba,
            "display-list bilinear atlas region",
        );

        // Exercise nine-slice patches through display-list batching. Distinct
        // neighboring atlas texels expose source-boundary bleed while scaling
        // and clipping exercise the interpolated UV bounds.
        let nine_slice_pixels: Vec<_> = (0..4)
            .flat_map(|y| {
                (0..6).map(move |x| match (x, y) {
                    (0, _) => crate::Color::rgb(5, 15, 235),
                    (5, _) => crate::Color::rgb(241, 11, 201),
                    (_, 0) => crate::Color::rgb(11, 201, 219),
                    (_, 3) => crate::Color::rgb(241, 221, 7),
                    _ => crate::Color::rgb(
                        30 + x as u8 * 35,
                        20 + y as u8 * 70,
                        40 + (x as u8 + y as u8) * 20,
                    ),
                })
            })
            .collect();
        let nine_slice_texture = Arc::new(
            crate::Texture::new(6, 4, nine_slice_pixels)
                .expect("create bilinear nine-slice atlas fixture"),
        );
        let nine_slice_source = crate::Rect::new(1, 1, 4, 2);
        let nine_slice_destination = crate::Rect::new(0, 0, 7, 3);
        let nine_slice_margins = crate::NineSliceMargins::new(1, 0, 1, 0);
        let nine_slice_clip = crate::Rect::new(1, 0, 5, 3);
        let mut nine_slice_list = crate::DisplayList::new();
        nine_slice_list.push_clip(nine_slice_clip);
        assert!(nine_slice_list.draw_nine_slice_texture(
            Arc::clone(&nine_slice_texture),
            nine_slice_source,
            nine_slice_destination,
            nine_slice_margins,
            crate::texture::TextureFilter::Bilinear,
        ));
        let mut nine_slice_gpu = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create bilinear nine-slice GPU target");
        nine_slice_gpu
            .render_display_list(&nine_slice_list)
            .expect("render bilinear nine-slice display list");
        let nine_slice_gpu_pixels = nine_slice_gpu
            .read_pixels()
            .expect("read bilinear nine-slice GPU pixels");
        let mut nine_slice_cpu = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
            .expect("create bilinear nine-slice CPU reference");
        crate::draw_texture_nine_slice_clipped(
            &mut nine_slice_cpu,
            &nine_slice_texture,
            nine_slice_source,
            nine_slice_destination,
            nine_slice_margins,
            crate::texture::TextureFilter::Bilinear,
            nine_slice_clip,
        );
        let nine_slice_cpu_rgba: Vec<u8> = nine_slice_cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();
        assert_premultiplied_rgba_matches_cpu(
            &nine_slice_gpu_pixels,
            &nine_slice_cpu_rgba,
            "display-list bilinear nine-slice atlas",
        );

        // One-texel-wide/high atlas regions must clamp independently on each
        // axis. Run both filters to guard the existing nearest behavior too.
        let narrow_texture = crate::Texture::new(
            3,
            3,
            vec![
                crate::Color::rgb(17, 31, 47),
                crate::Color::rgb(211, 23, 41),
                crate::Color::rgb(29, 223, 53),
                crate::Color::rgb(43, 59, 227),
                crate::Color::rgb(239, 197, 19),
                crate::Color::rgb(13, 191, 211),
                crate::Color::rgb(199, 37, 173),
                crate::Color::rgb(71, 229, 97),
                crate::Color::rgb(233, 83, 31),
            ],
        )
        .expect("create narrow atlas fixture");
        let narrow_cases = [
            (
                crate::Rect::new(1, 1, 1, 1),
                crate::Rect::new(1, 1, 5, 3),
                crate::Rect::new(2, 1, 3, 3),
            ),
            (
                crate::Rect::new(1, 0, 1, 3),
                crate::Rect::new(1, 1, 5, 3),
                crate::Rect::new(2, 1, 3, 3),
            ),
            (
                crate::Rect::new(0, 1, 3, 1),
                crate::Rect::new(1, 1, 5, 3),
                crate::Rect::new(2, 1, 3, 3),
            ),
        ];
        for filter in [
            crate::texture::TextureFilter::Bilinear,
            crate::texture::TextureFilter::Nearest,
        ] {
            for (source, destination, clip) in narrow_cases {
                let mut narrow_gpu = GpuOffscreenTarget::new_with_antialiasing(
                    &context,
                    width,
                    height,
                    GpuAntialiasingMode::CpuCoverage,
                )
                .expect("create narrow atlas GPU target");
                narrow_gpu
                    .render_texture_region_clipped(
                        &narrow_texture,
                        source,
                        GpuRect::new(
                            destination.x as f32,
                            destination.y as f32,
                            destination.width as f32,
                            destination.height as f32,
                        ),
                        GpuRect::new(
                            clip.x as f32,
                            clip.y as f32,
                            clip.width as f32,
                            clip.height as f32,
                        ),
                        filter,
                        Some(GpuColor::from(clear)),
                    )
                    .expect("render narrow atlas region");
                let narrow_gpu_pixels = narrow_gpu
                    .read_pixels()
                    .expect("read narrow atlas GPU pixels");

                let mut narrow_cpu = crate::Framebuffer::new(width, height, clear)
                    .expect("create narrow CPU target");
                crate::texture::draw_texture_region_clipped(
                    &mut narrow_cpu,
                    &narrow_texture,
                    source,
                    destination,
                    filter,
                    clip,
                );
                let narrow_cpu_rgba: Vec<u8> = narrow_cpu
                    .pixels()
                    .iter()
                    .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
                    .collect();

                match filter {
                    crate::texture::TextureFilter::Bilinear => {
                        assert_premultiplied_rgba_matches_cpu(
                            &narrow_gpu_pixels,
                            &narrow_cpu_rgba,
                            "single-texel-axis bilinear atlas region",
                        );
                    }
                    crate::texture::TextureFilter::Nearest => {
                        assert_eq!(
                            narrow_gpu_pixels, narrow_cpu_rgba,
                            "nearest narrow atlas region must remain pixel-identical to CPU",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn shaped_text_glyph_atlas_display_lists_match_cpu_pixels() {
        struct ThreadWake(std::thread::Thread);

        impl Wake for ThreadWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.unpark();
            }
        }

        fn block_on<F: Future>(future: F) -> F::Output {
            let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
            let mut context = Context::from_waker(&waker);
            let mut future = std::pin::pin!(future);
            loop {
                match future.as_mut().poll(&mut context) {
                    Poll::Ready(output) => return output,
                    Poll::Pending => std::thread::park(),
                }
            }
        }

        let context = match block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => return,
            Err(error) => panic!("available GPU adapter could not initialize: {error}"),
        };
        let font = Arc::new(
            crate::FontFace::from_bytes(include_bytes!(
                "../tests/fixtures/NotoSansHebrew[wdth,wght].ttf"
            ))
            .expect("load Hebrew text fixture"),
        );
        let width = 96;
        let height = 64;
        let mut list = crate::DisplayList::new();
        // An invisible leading command must not cause the visible text run to
        // be translated twice when the display-list cursor reaches its second item.
        list.push_clip(crate::Rect::new(200, 200, 8, 8));
        list.draw_text(
            Arc::clone(&font),
            "hidden",
            crate::Point::new(200, 208),
            18.0,
            crate::Color::WHITE,
        );
        list.pop_clip();
        list.push_clip(crate::Rect::new(6, 4, 54, 28));
        let mut rectangular_glyph_clip = crate::Path::new();
        rectangular_glyph_clip
            .move_to(crate::Vector::new(12.0, 7.0))
            .line_to(crate::Vector::new(42.0, 7.0))
            .line_to(crate::Vector::new(42.0, 27.0))
            .line_to(crate::Vector::new(12.0, 27.0))
            .close();
        list.push_clip_path(
            rectangular_glyph_clip,
            crate::Transform2D::IDENTITY,
            0.25,
            crate::ClipFillRule::EvenOdd,
        )
        .expect("record rectangular text path clip");
        list.draw_text(
            Arc::clone(&font),
            "שָׁלוֹם עוֹלָם",
            crate::Point::new(4, 24),
            18.0,
            crate::Color::rgba(220, 80, 40, 210),
        );
        assert!(list.pop_clip_path());
        list.pop_clip();
        list.push_clip(crate::Rect::new(8, 30, 64, 28));
        list.draw_text(
            font,
            "שלום",
            crate::Point::new(8, 54),
            14.0,
            crate::Color::rgba(40, 110, 230, 190),
        );
        list.pop_clip();

        let mut cpu = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
            .expect("create CPU text reference");
        list.replay(&mut cpu);
        let cpu_pixels = cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect::<Vec<_>>();

        let mut target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create shaped text GPU target");
        target
            .render_display_list(&list)
            .expect("render shaped text glyph atlas on GPU");
        assert_eq!(
            target.last_display_list_stats().texture_quads,
            2,
            "the two visible text runs must each be emitted once; the invisible leading run must be skipped",
        );
        assert_premultiplied_rgba_matches_cpu(
            &target.read_pixels().expect("read shaped text GPU pixels"),
            &cpu_pixels,
            "shaped text glyph atlas",
        );

        let first_workspace_bytes = target.display_list_cpu_workspace_bytes();
        assert!(
            first_workspace_bytes > 0,
            "shaped text atlas buffers must be included in retained CPU workspace",
        );
        assert_eq!(
            target.last_display_list_stats().cpu_text_workspace_bytes,
            first_workspace_bytes as u64,
        );
        assert!(
            target.last_display_list_stats().cpu_translation_time_ns > 0,
            "CPU display-list translation timing must be populated",
        );
        let frame_stats = target.last_display_list_stats();
        assert!(
            frame_stats.cpu_prepare_encode_submit_time_ns > 0,
            "CPU preparation/encoding timing must be populated",
        );
        assert!(
            frame_stats
                .cpu_resource_prepare_upload_time_ns
                .saturating_add(frame_stats.cpu_encode_submit_time_ns)
                <= frame_stats.cpu_prepare_encode_submit_time_ns,
            "the measured sub-phases must fit within the combined CPU frame timing",
        );
        assert!(
            frame_stats.cpu_resource_prepare_upload_time_ns > 0,
            "CPU resource preparation/upload timing must be populated",
        );
        assert!(
            frame_stats.cpu_encode_submit_time_ns > 0,
            "CPU command encoding/submission timing must be populated",
        );

        target
            .render_display_list(&list)
            .expect("reuse shaped text atlas scratch and GPU texture");
        assert_eq!(
            target.display_list_cpu_workspace_bytes(),
            first_workspace_bytes,
            "replaying a stable text run must reuse retained atlas capacities",
        );
        assert!(
            target.last_display_list_stats().texture_cache_hits > 0,
            "the unchanged atlas texture must reuse its GPU resource",
        );

        let released = target.release_display_list_cpu_workspace();
        assert_eq!(released, first_workspace_bytes);
        assert_eq!(target.display_list_cpu_workspace_bytes(), 0);
        target
            .render_display_list(&list)
            .expect("recreate text atlas after explicit workspace release");
        assert!(
            target.display_list_cpu_workspace_bytes() > 0,
            "text atlas scratch must be recreated on demand after release",
        );
        assert_premultiplied_rgba_matches_cpu(
            &target
                .read_pixels()
                .expect("read text after workspace release"),
            &cpu_pixels,
            "shaped text glyph atlas after workspace release",
        );
    }

    #[test]
    fn shaped_text_affine_fallback_display_lists_match_cpu_pixels() {
        struct ThreadWake(std::thread::Thread);

        impl Wake for ThreadWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.unpark();
            }
        }

        fn block_on<F: Future>(future: F) -> F::Output {
            let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
            let mut context = Context::from_waker(&waker);
            let mut future = std::pin::pin!(future);
            loop {
                match future.as_mut().poll(&mut context) {
                    Poll::Ready(output) => return output,
                    Poll::Pending => std::thread::park(),
                }
            }
        }

        let context = match block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => return,
            Err(error) => panic!("available GPU adapter could not initialize: {error}"),
        };
        let font = Arc::new(
            crate::FontFace::from_bytes(include_bytes!(
                "../tests/fixtures/NotoSansHebrew[wdth,wght].ttf"
            ))
            .expect("load Hebrew text fixture"),
        );
        let width = 96;
        let height = 64;
        let mut list = crate::DisplayList::new();

        list.push_clip(crate::Rect::new(200, 200, 8, 8));
        assert!(list.push_transform(crate::Transform2D::rotation(0.2)));
        list.draw_text(
            Arc::clone(&font),
            "hidden affine",
            crate::Point::new(200, 208),
            18.0,
            crate::Color::WHITE,
        );
        list.pop_transform();
        list.pop_clip();

        assert!(list.push_transform(crate::Transform2D::rotation(0.2)));
        list.draw_text(
            font,
            "שָׁלוֹם עוֹלָם",
            crate::Point::new(8, 42),
            18.0,
            crate::Color::rgba(40, 110, 230, 190),
        );
        list.pop_transform();

        let mut cpu = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
            .expect("create CPU affine text reference");
        list.replay(&mut cpu);
        let cpu_pixels = cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect::<Vec<_>>();

        let mut target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create affine text GPU target");
        target
            .render_display_list(&list)
            .expect("render affine text through CPU compatibility path");
        assert_eq!(
            target.last_display_list_stats().texture_quads,
            1,
            "the affine compatibility text run must be submitted exactly once",
        );
        assert_premultiplied_rgba_matches_cpu(
            &target.read_pixels().expect("read affine text GPU pixels"),
            &cpu_pixels,
            "affine shaped text CPU fallback",
        );
    }

    #[test]
    fn affine_texture_display_lists_match_cpu_pixels_for_rotation_and_shear() {
        struct ThreadWake(std::thread::Thread);

        impl Wake for ThreadWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.unpark();
            }
        }

        fn block_on<F: Future>(future: F) -> F::Output {
            let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
            let mut context = Context::from_waker(&waker);
            let mut future = std::pin::pin!(future);
            loop {
                match future.as_mut().poll(&mut context) {
                    Poll::Ready(output) => return output,
                    Poll::Pending => std::thread::park(),
                }
            }
        }

        let context = match block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => return,
            Err(error) => panic!("available GPU adapter could not initialize: {error}"),
        };
        let width = 12;
        let height = 10;
        let texture = Arc::new(
            crate::Texture::new(
                4,
                4,
                (0..16)
                    .map(|index| crate::Color::rgb(17 + index * 11, 29 + index * 7, 43 + index * 5))
                    .collect(),
            )
            .expect("create affine texture parity fixture"),
        );
        let center = crate::Vector::new(4.0, 4.0);
        let cases = [
            (
                crate::Transform2D::around(center, crate::Transform2D::rotation(0.31)),
                "rotated texture",
            ),
            (
                crate::Transform2D::around(
                    center,
                    crate::Transform2D::new(1.0, 0.25, 0.15, 1.0, 0.0, 0.0),
                ),
                "sheared texture",
            ),
            (
                crate::Transform2D::around(center, crate::Transform2D::scale(-1.0, 1.0)),
                "reflected texture",
            ),
            (
                crate::Transform2D::around(center, crate::Transform2D::scale(1.35, 0.7)),
                "non-uniformly scaled texture",
            ),
        ];

        // Each clip intersects the transformed quads instead of merely
        // surrounding them. The cases exercise every edge and a multi-edge
        // intersection while keeping the same affine batch/parity fixture.
        let clip_cases = [
            (crate::Rect::new(4, 0, 8, 10), "left edge"),
            (crate::Rect::new(0, 0, 4, 10), "right edge"),
            (crate::Rect::new(0, 4, 12, 6), "top edge"),
            (crate::Rect::new(0, 0, 12, 4), "bottom edge"),
            (crate::Rect::new(4, 4, 8, 6), "multiple edges"),
        ];

        for (transform, label) in cases {
            for filter in [
                crate::texture::TextureFilter::Nearest,
                crate::texture::TextureFilter::Bilinear,
            ] {
                // Build an unclipped CPU reference so every clip case proves
                // that it both preserves visible pixels and removes some.
                let mut unclipped_list = crate::DisplayList::new();
                assert!(unclipped_list.push_transform(transform));
                unclipped_list.draw_shared_texture(
                    Arc::clone(&texture),
                    crate::Rect::new(2, 2, 4, 4),
                    filter,
                );
                assert!(unclipped_list.pop_transform());
                let second_transform = crate::Transform2D::around(
                    center,
                    crate::Transform2D::new(0.92, -0.18, 0.12, 1.04, 0.0, 0.0),
                );
                assert!(unclipped_list.push_transform(second_transform));
                unclipped_list.draw_shared_texture(
                    Arc::clone(&texture),
                    crate::Rect::new(4, 3, 4, 4),
                    filter,
                );
                assert!(unclipped_list.pop_transform());
                let mut unclipped_target =
                    crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
                        .expect("create unclipped affine CPU reference target");
                unclipped_list.replay(&mut unclipped_target);
                let unclipped_pixels = unclipped_target
                    .pixels()
                    .iter()
                    .filter(|pixel| pixel.a != 0)
                    .count();

                for (clip, clip_label) in clip_cases {
                    let mut list = crate::DisplayList::new();
                    list.push_clip(clip);
                    assert!(list.push_transform(transform));
                    list.draw_shared_texture(
                        Arc::clone(&texture),
                        crate::Rect::new(2, 2, 4, 4),
                        filter,
                    );
                    assert!(list.pop_transform());

                    // Keep both transformed draws in one texture batch. Their
                    // inverse mappings differ, so every vertex must retain the
                    // parameters belonging to its own draw.
                    let second_transform = crate::Transform2D::around(
                        center,
                        crate::Transform2D::new(0.92, -0.18, 0.12, 1.04, 0.0, 0.0),
                    );
                    assert!(list.push_transform(second_transform));
                    list.draw_shared_texture(
                        Arc::clone(&texture),
                        crate::Rect::new(4, 3, 4, 4),
                        filter,
                    );
                    assert!(list.pop_transform());

                    let mut cpu_target =
                        crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
                            .expect("create affine CPU reference target");
                    list.replay(&mut cpu_target);
                    let cpu_rgba: Vec<u8> = cpu_target
                        .pixels()
                        .iter()
                        .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
                        .collect();

                    let mut gpu_target = GpuOffscreenTarget::new_with_antialiasing(
                        &context,
                        width,
                        height,
                        GpuAntialiasingMode::CpuCoverage,
                    )
                    .expect("create affine GPU parity target");
                    gpu_target
                        .render_display_list(&list)
                        .expect("render affine GPU texture display list");
                    let gpu_rgba = gpu_target
                        .read_pixels()
                        .expect("read affine GPU texture pixels");

                    let clipped_pixels = cpu_rgba
                        .chunks_exact(4)
                        .filter(|pixel| pixel[3] != 0)
                        .count();
                    assert!(
                        clipped_pixels > 0,
                        "{label} ({clip_label}): clipping must retain visible texture pixels",
                    );
                    assert!(
                        clipped_pixels < unclipped_pixels,
                        "{label} ({clip_label}): clipping must remove some texture pixels",
                    );

                    let context = format!("{label} ({clip_label})");
                    match filter {
                        crate::texture::TextureFilter::Nearest => {
                            assert_eq!(
                                gpu_rgba, cpu_rgba,
                                "{context}: nearest GPU pixels must match the CPU renderer",
                            );
                        }
                        crate::texture::TextureFilter::Bilinear => {
                            assert_premultiplied_rgba_matches_cpu(&gpu_rgba, &cpu_rgba, &context);
                        }
                    }
                }
            }
        }

        // Ten affine quads exceed the initial nine-quad texture vertex buffer.
        // This exercises the growth path after the initial allocation has been
        // made consistent with the declared capacity.
        let growth_transform = crate::Transform2D::around(
            center,
            crate::Transform2D::new(0.94, -0.12, 0.18, 1.03, 0.0, 0.0),
        );
        let mut growth_list = crate::DisplayList::new();
        for _ in 0..10 {
            assert!(growth_list.push_transform(growth_transform));
            growth_list.draw_shared_texture(
                Arc::clone(&texture),
                crate::Rect::new(2, 2, 4, 4),
                crate::texture::TextureFilter::Nearest,
            );
            assert!(growth_list.pop_transform());
        }
        let mut growth_cpu = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
            .expect("create texture-buffer growth CPU reference");
        growth_list.replay(&mut growth_cpu);
        let growth_cpu_rgba: Vec<u8> = growth_cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut growth_gpu = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create texture-buffer growth GPU target");
        growth_gpu
            .render_display_list(&growth_list)
            .expect("render display list beyond initial texture buffer capacity");
        let growth_stats = growth_gpu.last_display_list_stats();
        assert_eq!(growth_stats.texture_quads, 10);
        assert!(
            growth_stats.buffer_reallocations >= 1,
            "ten affine quads must grow the initial nine-quad texture vertex buffer",
        );
        assert_eq!(
            growth_gpu
                .read_pixels()
                .expect("read texture-buffer growth pixels"),
            growth_cpu_rgba,
            "texture vertex buffer growth must preserve CPU/GPU nearest parity",
        );
    }

    #[test]
    fn radial_gradient_batches_grow_vertex_and_lookup_buffers_with_cpu_parity() {
        struct ThreadWake(std::thread::Thread);

        impl Wake for ThreadWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.unpark();
            }
        }

        fn block_on<F: Future>(future: F) -> F::Output {
            let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
            let mut context = Context::from_waker(&waker);
            let mut future = std::pin::pin!(future);
            loop {
                match future.as_mut().poll(&mut context) {
                    Poll::Ready(output) => return output,
                    Poll::Pending => std::thread::park(),
                }
            }
        }

        let context = match block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => return,
            Err(error) => panic!("available GPU adapter could not initialize: {error}"),
        };

        let first_gradient = crate::Gradient::new(vec![
            crate::GradientStop {
                position: 0.0,
                color: crate::Color::rgb(245, 35, 25),
            },
            crate::GradientStop {
                position: 1.0,
                color: crate::Color::rgb(15, 55, 235),
            },
        ])
        .expect("create first radial gradient lookup");
        let second_gradient = crate::Gradient::new(vec![
            crate::GradientStop {
                position: 0.0,
                color: crate::Color::rgb(20, 225, 85),
            },
            crate::GradientStop {
                position: 1.0,
                color: crate::Color::rgb(240, 190, 15),
            },
        ])
        .expect("create second radial gradient lookup");

        let width = 12;
        let height = 10;
        let mut list = crate::DisplayList::new();
        list.fill_radial_gradient(
            crate::Rect::new(0, 0, 6, 10),
            crate::Vector::new(3.0, 5.0),
            4.5,
            first_gradient,
        );
        list.fill_radial_gradient(
            crate::Rect::new(6, 0, 6, 10),
            crate::Vector::new(9.0, 5.0),
            4.5,
            second_gradient,
        );

        let mut cpu_target = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
            .expect("create radial gradient CPU reference");
        list.replay(&mut cpu_target);
        let cpu_rgba: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut gpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create radial gradient GPU target");
        gpu_target
            .render_display_list(&list)
            .expect("render two radial gradients with distinct lookup tables");

        let stats = gpu_target.last_display_list_stats();
        assert_eq!(stats.gradient_instances, 2);
        assert_eq!(stats.gradient_lookup_upload_bytes, 2 * 65_536 * 4);
        assert!(
            stats.buffer_reallocations >= 2,
            "two radial gradients must grow both the instance and lookup buffers",
        );
        assert_premultiplied_rgba_matches_cpu(
            &gpu_target
                .read_pixels()
                .expect("read radial gradient GPU pixels"),
            &cpu_rgba,
            "radial gradient buffer growth",
        );
    }

    #[test]
    fn mixed_gradient_kinds_match_cpu_pixels_and_grow_gpu_buffers() {
        struct ThreadWake(std::thread::Thread);

        impl Wake for ThreadWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.unpark();
            }
        }

        fn block_on<F: Future>(future: F) -> F::Output {
            let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
            let mut context = Context::from_waker(&waker);
            let mut future = std::pin::pin!(future);
            loop {
                match future.as_mut().poll(&mut context) {
                    Poll::Ready(output) => return output,
                    Poll::Pending => std::thread::park(),
                }
            }
        }

        let context = match block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => return,
            Err(error) => panic!("available GPU adapter could not initialize: {error}"),
        };

        let make_gradient = |start, end| {
            crate::Gradient::new(vec![
                crate::GradientStop {
                    position: 0.0,
                    color: start,
                },
                crate::GradientStop {
                    position: 1.0,
                    color: end,
                },
            ])
            .expect("create gradient lookup")
        };
        let linear = make_gradient(
            crate::Color::rgb(245, 35, 25),
            crate::Color::rgb(15, 55, 235),
        );
        let radial = make_gradient(
            crate::Color::rgb(20, 225, 85),
            crate::Color::rgb(240, 190, 15),
        );
        let conic = make_gradient(
            crate::Color::rgb(225, 35, 190),
            crate::Color::rgb(15, 210, 220),
        );

        let width = 18;
        let height = 10;
        let mut list = crate::DisplayList::new();
        list.fill_linear_gradient(
            crate::Rect::new(0, 0, 6, 10),
            crate::Vector::new(0.0, 0.0),
            crate::Vector::new(6.0, 10.0),
            linear,
        );
        list.fill_radial_gradient(
            crate::Rect::new(6, 0, 6, 10),
            crate::Vector::new(9.0, 5.0),
            4.5,
            radial,
        );
        list.fill_conic_gradient(
            crate::Rect::new(12, 0, 6, 10),
            crate::Vector::new(15.0, 5.0),
            0.25,
            conic,
        );

        let mut cpu_target = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
            .expect("create mixed gradient CPU reference");
        list.replay(&mut cpu_target);
        let cpu_rgba: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut gpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create mixed gradient GPU target");
        gpu_target
            .render_display_list(&list)
            .expect("render mixed linear, radial, and conic gradients");

        let stats = gpu_target.last_display_list_stats();
        assert_eq!(stats.gradient_instances, 3);
        assert_eq!(stats.gradient_lookup_upload_bytes, (65_536 + 2 * 4_096) * 4);
        assert!(
            stats.buffer_reallocations >= 2,
            "three mixed gradients must grow both instance and lookup buffers",
        );
        assert_premultiplied_rgba_matches_cpu(
            &gpu_target
                .read_pixels()
                .expect("read mixed gradient GPU pixels"),
            &cpu_rgba,
            "mixed gradient kinds",
        );

        // The same lookup Arcs should hit the persistent atlas on the next
        // frame instead of uploading the three tables again.
        gpu_target
            .render_display_list(&list)
            .expect("render mixed gradients from the retained lookup cache");
        let cached_stats = gpu_target.last_display_list_stats();
        assert_eq!(cached_stats.gradient_instances, 3);
        assert_eq!(cached_stats.gradient_lookup_upload_bytes, 0);
        assert_eq!(cached_stats.buffer_reallocations, 0);
        assert_premultiplied_rgba_matches_cpu(
            &gpu_target
                .read_pixels()
                .expect("read cached gradient GPU pixels"),
            &cpu_rgba,
            "cached mixed gradient kinds",
        );
    }

    #[test]
    fn affine_gradient_display_lists_match_cpu_pixels_for_rotation_and_shear() {
        struct ThreadWake(std::thread::Thread);

        impl Wake for ThreadWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.unpark();
            }
        }

        fn block_on<F: Future>(future: F) -> F::Output {
            let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
            let mut context = Context::from_waker(&waker);
            let mut future = std::pin::pin!(future);
            loop {
                match future.as_mut().poll(&mut context) {
                    Poll::Ready(output) => return output,
                    Poll::Pending => std::thread::park(),
                }
            }
        }

        let context = match block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => context,
            Err(GpuInitError::AdapterUnavailable(_)) => return,
            Err(error) => panic!("available GPU adapter could not initialize: {error}"),
        };

        let make_gradient = |start, end| {
            crate::Gradient::new(vec![
                crate::GradientStop {
                    position: 0.0,
                    color: start,
                },
                crate::GradientStop {
                    position: 1.0,
                    color: end,
                },
            ])
            .expect("create affine gradient lookup")
        };
        let center = crate::Vector::new(12.0, 9.0);
        let transforms = [
            (
                "rotated gradients",
                crate::Transform2D::around(center, crate::Transform2D::rotation(0.23)),
            ),
            (
                "sheared gradients",
                crate::Transform2D::around(
                    center,
                    crate::Transform2D::new(1.0, 0.22, -0.16, 1.0, 0.0, 0.0),
                ),
            ),
            (
                "reflected gradients",
                crate::Transform2D::around(center, crate::Transform2D::scale(-1.0, 1.0)),
            ),
            (
                "non-uniformly scaled gradients",
                crate::Transform2D::around(center, crate::Transform2D::scale(1.25, 0.75)),
            ),
        ];

        for (context_name, transform) in transforms {
            let mut list = crate::DisplayList::new();
            list.push_clip(crate::Rect::new(2, 1, 20, 16));
            assert!(list.push_transform(transform));
            list.fill_linear_gradient(
                crate::Rect::new(0, 0, 8, 18),
                crate::Vector::new(0.0, 0.0),
                crate::Vector::new(8.0, 18.0),
                make_gradient(
                    crate::Color::rgb(245, 35, 25),
                    crate::Color::rgb(15, 55, 235),
                ),
            );
            list.fill_radial_gradient(
                crate::Rect::new(8, 0, 8, 18),
                crate::Vector::new(12.0, 9.0),
                8.0,
                make_gradient(
                    crate::Color::rgb(20, 225, 85),
                    crate::Color::rgb(240, 190, 15),
                ),
            );
            list.fill_radial_gradient(
                crate::Rect::new(0, 0, 4, 4),
                crate::Vector::new(2.0, 2.0),
                f32::MIN_POSITIVE,
                make_gradient(
                    crate::Color::rgb(250, 10, 30),
                    crate::Color::rgb(5, 240, 220),
                ),
            );
            list.fill_conic_gradient(
                crate::Rect::new(16, 0, 8, 18),
                crate::Vector::new(20.0, 9.0),
                0.25,
                make_gradient(
                    crate::Color::rgb(225, 35, 190),
                    crate::Color::rgb(15, 210, 220),
                ),
            );
            assert!(list.pop_transform());

            let width = 24;
            let height = 18;
            let mut cpu_target = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
                .expect("create affine gradient CPU reference");
            list.replay(&mut cpu_target);
            let cpu_rgba: Vec<u8> = cpu_target
                .pixels()
                .iter()
                .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
                .collect();

            let mut gpu_target = GpuOffscreenTarget::new_with_antialiasing(
                &context,
                width,
                height,
                GpuAntialiasingMode::CpuCoverage,
            )
            .expect("create affine gradient GPU target");
            gpu_target
                .render_display_list(&list)
                .expect("render transformed and clipped gradients");

            let stats = gpu_target.last_display_list_stats();
            assert!(
                (3..=4).contains(&stats.gradient_instances),
                "{context_name}: the three regular gradients must use the GPU; the tiny radial gradient may use GPU or CPU fallback depending on backend precision"
            );
            let expected_lookup_bytes = if stats.gradient_instances == 4 {
                (2 * 65_536 + 2 * 4_096) * 4
            } else {
                (65_536 + 2 * 4_096) * 4
            };
            assert_eq!(
                stats.gradient_lookup_upload_bytes, expected_lookup_bytes,
                "{context_name}: lookup upload size",
            );
            assert_premultiplied_rgba_matches_cpu(
                &gpu_target
                    .read_pixels()
                    .expect("read affine gradient GPU pixels"),
                &cpu_rgba,
                context_name,
            );

            // Replaying the same affine gradients must reuse their device-side
            // lookup tables and retained buffers instead of uploading them again.
            gpu_target
                .render_display_list(&list)
                .expect("render affine gradients from cached lookups");
            let cached_stats = gpu_target.last_display_list_stats();
            assert_eq!(
                cached_stats.gradient_instances, stats.gradient_instances,
                "{context_name}: cached gradient count must match the initial backend path",
            );
            assert_eq!(
                cached_stats.gradient_lookup_upload_bytes, 0,
                "{context_name}: cached gradients must not upload lookup data",
            );
            assert_eq!(
                cached_stats.buffer_reallocations, 0,
                "{context_name}: cached gradients must not grow GPU buffers",
            );
            assert_premultiplied_rgba_matches_cpu(
                &gpu_target
                    .read_pixels()
                    .expect("read cached affine gradient GPU pixels"),
                &cpu_rgba,
                context_name,
            );
        }
    }

    #[test]
    fn readback_layout_pads_rows_and_keeps_output_tightly_packed() {
        use super::readback_buffer_layout;

        assert_eq!(readback_buffer_layout(1, 1).unwrap(), (256, 256, 4));
        assert_eq!(readback_buffer_layout(63, 2).unwrap(), (256, 512, 504));
        assert_eq!(readback_buffer_layout(64, 2).unwrap(), (256, 512, 512));
        assert_eq!(readback_buffer_layout(65, 2).unwrap(), (512, 1024, 520));
    }

    #[test]
    fn readback_row_copy_strips_padding_without_changing_rgba_pixels() {
        use super::copy_readback_rows;

        let mut source = vec![0xEE; 512];
        source[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        source[256..264].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
        let mut output = [0; 16];

        copy_readback_rows(&source, 2, 2, 256, &mut output).unwrap();

        assert_eq!(
            output,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
    }

    #[test]
    fn readback_row_copy_rejects_inconsistent_buffer_layouts() {
        use super::copy_readback_rows;

        let mut output = [0; 16];
        assert!(copy_readback_rows(&[0; 16], 2, 2, 256, &mut output).is_err());
        assert!(copy_readback_rows(&[0; 512], 2, 2, 4, &mut output).is_err());
    }

    #[test]
    fn readback_layout_rejects_zero_dimensions_and_overflow() {
        use super::readback_buffer_layout;

        assert!(matches!(
            readback_buffer_layout(0, 1),
            Err(super::GpuRenderError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            readback_buffer_layout(u32::MAX, 1),
            Err(super::GpuRenderError::AllocationFailed { .. })
        ));
    }

    #[test]
    fn gpu_frame_stats_default_retained_text_workspace_to_zero() {
        let stats = GpuFrameStats::default();
        assert_eq!(stats.cpu_text_workspace_bytes, 0);
    }

    #[test]
    fn gpu_buffer_growth_is_geometric_bounded_and_never_shrinks() {
        assert_eq!(next_gpu_buffer_capacity(256, 128, 4096).unwrap(), 256);
        assert_eq!(next_gpu_buffer_capacity(256, 257, 4096).unwrap(), 512);
        assert_eq!(next_gpu_buffer_capacity(256, 513, 600).unwrap(), 600);
        assert!(next_gpu_buffer_capacity(256, 601, 600).is_err());
    }

    #[test]
    fn texture_upload_packing_writes_exact_row_major_rgba_bytes() {
        use super::pack_texture_upload_pixels;
        use crate::Color;

        let pixels = [
            Color::rgba(1, 2, 3, 4),
            Color::rgba(5, 6, 7, 8),
            Color::rgba(9, 10, 11, 12),
        ];
        let mut staging = vec![255; 32];

        pack_texture_upload_pixels(&pixels, &mut staging, 12);

        assert_eq!(staging, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn texture_upload_packing_reuses_capacity_when_next_texture_is_smaller() {
        use super::pack_texture_upload_pixels;
        use crate::Color;

        let mut staging = Vec::with_capacity(64);
        pack_texture_upload_pixels(&[Color::rgba(10, 20, 30, 40); 8], &mut staging, 32);
        let capacity = staging.capacity();

        pack_texture_upload_pixels(&[Color::rgba(1, 2, 3, 4); 2], &mut staging, 8);

        assert_eq!(staging, [1, 2, 3, 4, 1, 2, 3, 4]);
        assert_eq!(staging.capacity(), capacity);
    }

    #[test]
    fn texture_upload_layout_checks_row_pitch_and_staging_size() {
        use super::texture_upload_layout;

        assert_eq!(texture_upload_layout(16, 8).unwrap(), (512, 64, 512));
        assert_eq!(
            texture_upload_layout(0, 8),
            Err(super::GpuRenderError::InvalidDimensions {
                width: 0,
                height: 8
            })
        );
        assert_eq!(
            texture_upload_layout(16, 0),
            Err(super::GpuRenderError::InvalidDimensions {
                width: 16,
                height: 0
            })
        );
        assert!(texture_upload_layout(u32::MAX, 1).is_err());
    }

    #[test]
    fn multisampling_selects_the_highest_resolvable_supported_sample_count() {
        use wgpu::TextureFormatFeatureFlags as Flags;

        let resolve = Flags::MULTISAMPLE_RESOLVE;
        assert_eq!(select_msaa_sample_count(Flags::MULTISAMPLE_X4 | resolve), 4);
        // Some adapters advertise 2x resolve support even though the native 2x
        // overlay still fails pixel validation on Metal and D3D12. Keep those
        // adapters on the single-sample CPU-coverage fallback.
        assert_eq!(select_msaa_sample_count(Flags::MULTISAMPLE_X2 | resolve), 1);
        assert_eq!(
            select_msaa_sample_count(Flags::MULTISAMPLE_X4 | Flags::MULTISAMPLE_X2 | resolve),
            4
        );
        assert_eq!(select_msaa_sample_count(Flags::MULTISAMPLE_X4), 1);
        assert_eq!(select_msaa_sample_count(Flags::MULTISAMPLE_X2), 1);
        assert_eq!(select_msaa_sample_count(resolve), 1);
        assert_eq!(select_msaa_sample_count(Flags::empty()), 1);
    }

    #[test]
    fn cpu_coverage_mode_disables_target_wide_multisampling() {
        use wgpu::TextureFormatFeatureFlags as Flags;

        let flags = Flags::MULTISAMPLE_X4 | Flags::MULTISAMPLE_X2 | Flags::MULTISAMPLE_RESOLVE;
        assert_eq!(
            select_msaa_sample_count_for_mode(flags, GpuAntialiasingMode::Multisample),
            4
        );
        assert_eq!(
            select_msaa_sample_count_for_mode(flags, GpuAntialiasingMode::CpuCoverage),
            1
        );
        assert_eq!(
            select_msaa_sample_count_for_mode(Flags::empty(), GpuAntialiasingMode::CpuCoverage),
            1
        );
    }

    #[test]
    fn gpu_device_limits_keep_compatibility_and_use_adapter_resolution_and_alignment() {
        let adapter = wgpu::Limits {
            max_texture_dimension_1d: 16_384,
            max_texture_dimension_2d: 16_384,
            max_texture_dimension_3d: 2_048,
            min_uniform_buffer_offset_alignment: 512,
            min_storage_buffer_offset_alignment: 512,
            ..wgpu::Limits::downlevel_defaults()
        };
        let requested = gpu_device_limits(&adapter);
        let conservative = wgpu::Limits::downlevel_defaults();

        assert_eq!(
            requested.max_texture_dimension_1d,
            adapter.max_texture_dimension_1d
        );
        assert_eq!(
            requested.max_texture_dimension_2d,
            adapter.max_texture_dimension_2d
        );
        assert_eq!(
            requested.max_texture_dimension_3d,
            adapter.max_texture_dimension_3d
        );
        assert_eq!(
            requested.min_uniform_buffer_offset_alignment,
            adapter.min_uniform_buffer_offset_alignment
        );
        assert_eq!(
            requested.min_storage_buffer_offset_alignment,
            adapter.min_storage_buffer_offset_alignment
        );
        assert_eq!(requested.max_buffer_size, conservative.max_buffer_size);
        assert_eq!(
            requested.max_storage_buffer_binding_size,
            conservative.max_storage_buffer_binding_size
        );
    }

    #[test]
    fn gpu_frame_stats_default_to_zero_for_every_counter() {
        let stats = super::GpuFrameStats::default();
        assert_eq!(stats.rectangle_instances, 0);
        assert_eq!(stats.triangles, 0);
        assert_eq!(stats.texture_quads, 0);
        assert_eq!(stats.gradient_instances, 0);
        assert_eq!(stats.native_capsule_instances, 0);
        assert_eq!(stats.draw_calls, 0);
        assert_eq!(stats.vertex_upload_bytes, 0);
        assert_eq!(stats.gradient_lookup_upload_bytes, 0);
        assert_eq!(stats.texture_cache_upload_bytes, 0);
        assert_eq!(stats.texture_cache_hits, 0);
        assert_eq!(stats.texture_cache_misses, 0);
        assert_eq!(stats.texture_cache_evictions, 0);
        assert_eq!(stats.buffer_reallocations, 0);
    }

    #[test]
    fn texture_lru_index_preserves_recency_and_evicts_oldest() {
        use super::TextureLru;

        let mut lru = TextureLru::default();
        lru.touch(10);
        lru.touch(20);
        lru.touch(30);
        lru.touch(30);
        assert_eq!(lru.len(), 3);
        assert_eq!(lru.pop_oldest(), Some(10));

        lru.touch(20);
        assert_eq!(lru.pop_oldest(), Some(30));
        assert_eq!(lru.pop_oldest(), Some(20));
        assert_eq!(lru.pop_oldest(), None);

        lru.touch(40);
        lru.touch(50);
        assert!(lru.remove(40));
        assert!(!lru.remove(40));
        assert_eq!(lru.pop_oldest(), Some(50));
        assert_eq!(lru.len(), 0);

        lru.touch(60);
        lru.clear();
        assert_eq!(lru.len(), 0);
        assert!(lru.timestamps.is_empty());
    }

    #[test]
    fn texture_lru_clock_rebases_without_changing_eviction_order() {
        use super::TextureLru;

        let mut lru = TextureLru::default();
        lru.touch(1);
        lru.touch(2);
        lru.touch(3);
        lru.clock = u64::MAX;
        lru.touch(1);
        assert_eq!(lru.pop_oldest(), Some(2));
        assert_eq!(lru.pop_oldest(), Some(3));
        assert_eq!(lru.pop_oldest(), Some(1));
        assert_eq!(lru.pop_oldest(), None);
    }

    #[test]
    fn texture_vertex_ranges_account_for_variable_affine_mesh_sizes() {
        use super::{texture_vertex_range_count, GpuRect, GpuTextureDraw};
        use crate::{Color, Texture, TextureFilter};
        use std::sync::Arc;

        let texture = Arc::new(Texture::try_from_pixels(1, 1, &[Color::WHITE]).unwrap());
        let make_draw = |vertex_count| GpuTextureDraw {
            texture: Arc::clone(&texture),
            source: [0.0, 0.0, 1.0, 1.0],
            sampling_bounds: [0.0, 0.0, 1.0, 1.0],
            affine_params: [0.0; 12],
            destination: GpuRect::new(0.0, 0.0, 1.0, 1.0),
            vertices: [[0.0; 4]; 18],
            vertex_count,
            filter: TextureFilter::Nearest,
        };
        let draws = [make_draw(3), make_draw(6), make_draw(9), make_draw(18)];
        assert_eq!(texture_vertex_range_count(&draws, 0, 0), Some(0));
        assert_eq!(texture_vertex_range_count(&draws, 0, 2), Some(9));
        assert_eq!(texture_vertex_range_count(&draws, 1, 4), Some(33));
        assert_eq!(texture_vertex_range_count(&draws, 0, 5), None);
        assert_eq!(texture_vertex_range_count(&draws, 2, 1), None);
    }

    #[test]
    fn texture_draw_runs_merge_only_adjacent_matching_resource_and_filter() {
        use super::{texture_run_end, GpuRect, GpuTextureDraw};
        use crate::{Color, Texture, TextureFilter};
        use std::sync::Arc;

        let texture = Arc::new(Texture::try_from_pixels(2, 1, &[Color::RED, Color::BLUE]).unwrap());
        let other = Arc::new(Texture::try_from_pixels(1, 1, &[Color::WHITE]).unwrap());
        let make_draw = |texture: Arc<Texture>, filter| GpuTextureDraw {
            texture,
            source: [0.0, 0.0, 1.0, 1.0],
            sampling_bounds: [0.0, 0.0, 1.0, 1.0],
            affine_params: [0.0; 12],
            destination: GpuRect::new(0.0, 0.0, 1.0, 1.0),
            vertices: [[0.0; 4]; 18],
            vertex_count: 6,
            filter,
        };
        let draws = [
            make_draw(texture.clone(), TextureFilter::Nearest),
            make_draw(texture.clone(), TextureFilter::Nearest),
            make_draw(texture.clone(), TextureFilter::Bilinear),
            make_draw(other, TextureFilter::Nearest),
        ];

        assert_eq!(texture_run_end(&draws, 0, draws.len()), 2);
        assert_eq!(texture_run_end(&draws, 2, draws.len()), 3);
        assert_eq!(texture_run_end(&draws, 3, draws.len()), 4);
    }

    #[test]
    fn display_list_draw_call_count_accounts_for_adjacent_texture_runs() {
        use super::{
            display_list_draw_call_count, GpuDisplayListBatch as Batch, GpuRect, GpuTextureDraw,
        };
        use crate::{Color, Texture, TextureFilter};
        use std::sync::Arc;

        let texture = Arc::new(Texture::try_from_pixels(1, 1, &[Color::WHITE]).unwrap());
        let other = Arc::new(Texture::try_from_pixels(1, 1, &[Color::BLACK]).unwrap());
        let make_draw = |texture: Arc<Texture>, filter| GpuTextureDraw {
            texture,
            source: [0.0, 0.0, 1.0, 1.0],
            sampling_bounds: [0.0, 0.0, 1.0, 1.0],
            affine_params: [0.0; 12],
            destination: GpuRect::new(0.0, 0.0, 1.0, 1.0),
            vertices: [[0.0; 4]; 18],
            vertex_count: 6,
            filter,
        };
        let textures = [
            make_draw(Arc::clone(&texture), TextureFilter::Nearest),
            make_draw(texture, TextureFilter::Nearest),
            make_draw(other, TextureFilter::Nearest),
        ];
        let batches = [
            Batch::Rectangles {
                start: 0,
                count: 2,
                coverage: GpuBatchCoverage::HardEdge,
            },
            Batch::Textures {
                start: 0,
                count: 3,
                coverage: GpuBatchCoverage::HardEdge,
            },
            Batch::Triangles {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
            Batch::Gradients {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
        ];

        // One rectangle draw, two texture runs, one triangle draw and one gradient draw.
        assert_eq!(display_list_draw_call_count(&textures, &batches), 5);
    }

    #[test]
    fn display_list_batch_validation_accepts_ordered_complete_ranges() {
        let batches = [
            super::GpuDisplayListBatch::Rectangles {
                start: 0,
                count: 2,
                coverage: GpuBatchCoverage::HardEdge,
            },
            super::GpuDisplayListBatch::Triangles {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
            super::GpuDisplayListBatch::Rectangles {
                start: 2,
                count: 3,
                coverage: GpuBatchCoverage::HardEdge,
            },
            super::GpuDisplayListBatch::Triangles {
                start: 1,
                count: 2,
                coverage: GpuBatchCoverage::HardEdge,
            },
        ];
        assert_eq!(
            super::validate_display_list_batches(5, 3, 0, 0, &batches),
            Ok(())
        );
    }

    #[test]
    fn display_list_batch_validation_accepts_ordered_texture_ranges() {
        use super::GpuDisplayListBatch as Batch;
        let batches = [
            Batch::Textures {
                start: 0,
                count: 2,
                coverage: GpuBatchCoverage::HardEdge,
            },
            Batch::Rectangles {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
            Batch::Textures {
                start: 2,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
        ];
        assert_eq!(
            super::validate_display_list_batches(1, 0, 3, 0, &batches),
            Ok(())
        );
    }

    #[test]
    fn display_list_batch_validation_accepts_gradient_ranges() {
        let batches = [
            GpuDisplayListBatch::Gradients {
                start: 0,
                count: 2,
                coverage: GpuBatchCoverage::HardEdge,
            },
            GpuDisplayListBatch::Gradients {
                start: 2,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
        ];
        assert!(validate_display_list_batches(0, 0, 0, 3, &batches).is_ok());
    }

    #[test]
    fn display_list_batch_validation_rejects_texture_gaps() {
        use super::{GpuDisplayListBatch as Batch, GpuRenderError};
        let batches = [Batch::Textures {
            start: 1,
            count: 1,
            coverage: GpuBatchCoverage::HardEdge,
        }];
        assert_eq!(
            super::validate_display_list_batches(0, 0, 2, 0, &batches),
            Err(GpuRenderError::InvalidBatchRange)
        );
    }

    #[test]
    fn display_list_batch_validation_rejects_gaps_overlaps_and_empty_ranges() {
        use super::{GpuDisplayListBatch as Batch, GpuRenderError};

        let gap = [Batch::Rectangles {
            start: 1,
            count: 1,
            coverage: GpuBatchCoverage::HardEdge,
        }];
        assert_eq!(
            super::validate_display_list_batches(2, 0, 0, 0, &gap),
            Err(GpuRenderError::InvalidBatchRange)
        );

        let overlap = [
            Batch::Rectangles {
                start: 0,
                count: 2,
                coverage: GpuBatchCoverage::HardEdge,
            },
            Batch::Rectangles {
                start: 1,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
        ];
        assert_eq!(
            super::validate_display_list_batches(3, 0, 0, 0, &overlap),
            Err(GpuRenderError::InvalidBatchRange)
        );

        let empty = [Batch::Triangles {
            start: 0,
            count: 0,
            coverage: GpuBatchCoverage::HardEdge,
        }];
        assert_eq!(
            super::validate_display_list_batches(0, 0, 0, 0, &empty),
            Err(GpuRenderError::InvalidBatchRange)
        );
    }

    #[test]
    fn display_list_batch_validation_rejects_overflow_and_unreferenced_geometry() {
        use super::{GpuDisplayListBatch as Batch, GpuRenderError};

        let overflow = [Batch::Rectangles {
            start: usize::MAX,
            count: 2,
            coverage: GpuBatchCoverage::HardEdge,
        }];
        assert_eq!(
            super::validate_display_list_batches(0, 0, 0, 0, &overflow),
            Err(GpuRenderError::InvalidBatchRange)
        );

        let unreferenced = [Batch::Triangles {
            start: 0,
            count: 1,
            coverage: GpuBatchCoverage::HardEdge,
        }];
        assert_eq!(
            super::validate_display_list_batches(0, 2, 0, 0, &unreferenced),
            Err(GpuRenderError::InvalidBatchRange)
        );
    }

    #[test]
    fn viewport_uniform_uses_expected_native_float_layout() {
        let bytes = viewport_uniform_bytes(1280, 720);
        let values: Vec<f32> = bytes
            .chunks_exact(4)
            .map(|chunk| f32::from_ne_bytes(chunk.try_into().expect("four-byte float")))
            .collect();

        assert_eq!(values, [1280.0, 720.0, 0.0, 0.0]);
    }

    #[test]
    fn target_dimensions_reject_zero_extent() {
        assert_eq!(
            super::validate_target_dimensions(0, 480, 4096),
            Err(super::GpuRenderError::InvalidDimensions {
                width: 0,
                height: 480,
            })
        );
        assert_eq!(
            super::validate_target_dimensions(640, 0, 4096),
            Err(super::GpuRenderError::InvalidDimensions {
                width: 640,
                height: 0,
            })
        );
    }

    #[test]
    fn target_dimensions_reject_extent_above_device_limit() {
        assert_eq!(
            super::validate_target_dimensions(4097, 480, 4096),
            Err(super::GpuRenderError::DimensionsExceedDeviceLimit {
                width: 4097,
                height: 480,
                limit: 4096,
            })
        );
        assert_eq!(
            super::validate_target_dimensions(640, 4097, 4096),
            Err(super::GpuRenderError::DimensionsExceedDeviceLimit {
                width: 640,
                height: 4097,
                limit: 4096,
            })
        );
    }

    #[test]
    fn target_dimensions_accept_device_limit_boundary() {
        assert_eq!(super::validate_target_dimensions(4096, 4096, 4096), Ok(()));
    }

    #[test]
    fn rgba8_channels_are_normalized() {
        let color = GpuColor::from_rgba8(255, 128, 0, 64);

        assert_eq!(color.red, 1.0);
        assert!((color.green - 128.0 / 255.0).abs() < f32::EPSILON);
        assert_eq!(color.blue, 0.0);
        assert!((color.alpha - 64.0 / 255.0).abs() < f32::EPSILON);
    }

    #[test]
    fn cpu_color_converts_without_changing_straight_alpha_channels() {
        let source = crate::Color::rgba(12, 128, 240, 96);
        let converted = GpuColor::from(source);
        assert_eq!(converted, GpuColor::from_rgba8(12, 128, 240, 96));
    }

    #[test]
    fn color_rejects_non_finite_and_out_of_range_channels() {
        assert!(!GpuColor::rgba(f32::NAN, 0.0, 0.0, 1.0).is_valid());
        assert!(!GpuColor::rgba(0.0, 1.01, 0.0, 1.0).is_valid());
        assert!(!GpuColor::rgba(0.0, 0.0, 0.0, -0.01).is_valid());
        assert!(GpuColor::rgba(0.0, 0.5, 1.0, 1.0).is_valid());
    }

    #[test]
    fn rectangle_rejects_non_finite_and_non_positive_geometry() {
        assert!(!GpuRect::new(f32::NAN, 0.0, 1.0, 1.0).is_valid());
        assert!(!GpuRect::new(0.0, 0.0, 0.0, 1.0).is_valid());
        assert!(!GpuRect::new(0.0, 0.0, 1.0, f32::INFINITY).is_valid());
    }

    #[test]
    fn rectangle_rejects_overflowing_far_edges() {
        assert!(!GpuRect::new(f32::MAX, 0.0, f32::MAX, 1.0).is_valid());
        assert!(!GpuRect::new(0.0, f32::MAX, 1.0, f32::MAX).is_valid());
    }
}

#[cfg(all(test, feature = "gpu-wgpu"))]
mod nine_slice_geometry_tests {
    use super::{build_nine_slice_regions, GpuRect};
    use crate::{NineSliceMargins, Rect};

    #[test]
    fn nine_slice_keeps_source_borders_and_stretches_only_center_regions() {
        let (patches, count) = build_nine_slice_regions(
            Rect::new(10, 20, 30, 24),
            GpuRect::new(0.0, 0.0, 90.0, 72.0),
            NineSliceMargins {
                left: 5,
                top: 4,
                right: 7,
                bottom: 6,
            },
        );
        assert_eq!(count, 9);
        assert_eq!(patches[0].0, 10.0);
        assert_eq!(patches[0].1, 20.0);
        assert_eq!(patches[0].2, 5.0);
        assert_eq!(patches[0].3, 4.0);
        assert_eq!(patches[0].4, GpuRect::new(0.0, 0.0, 5.0, 4.0));
        assert_eq!(patches[4].4, GpuRect::new(5.0, 4.0, 78.0, 62.0));
        assert_eq!(patches[8].4, GpuRect::new(83.0, 66.0, 7.0, 6.0));
    }

    #[test]
    fn nine_slice_scales_borders_when_destination_is_smaller_than_borders() {
        let (patches, count) = build_nine_slice_regions(
            Rect::new(0, 0, 20, 20),
            GpuRect::new(3.0, 7.0, 8.0, 6.0),
            NineSliceMargins {
                left: 6,
                top: 5,
                right: 6,
                bottom: 5,
            },
        );
        // The destination is exactly consumed by the scaled borders, so the
        // center column and row have zero extent and must not be submitted.
        assert_eq!(count, 4);
        assert!((patches[0].4.width - 4.0).abs() < f32::EPSILON);
        assert!((patches[1].4.width - 4.0).abs() < f32::EPSILON);
        assert!((patches[0].4.height - 3.0).abs() < f32::EPSILON);
        assert!((patches[2].4.height - 3.0).abs() < f32::EPSILON);
        assert!((patches[3].4.x + patches[3].4.width - 11.0).abs() < f32::EPSILON);
        assert!((patches[3].4.y + patches[3].4.height - 13.0).abs() < f32::EPSILON);
    }

    #[test]
    fn nine_slice_rejects_margins_that_exceed_the_source_like_the_cpu_path() {
        let (patches, count) = build_nine_slice_regions(
            Rect::new(4, 8, 10, 10),
            GpuRect::new(0.0, 0.0, 20.0, 20.0),
            NineSliceMargins::new(6, 2, 5, 2),
        );
        assert_eq!(count, 0);
        assert!(patches.iter().all(|patch| patch.2 == 0.0 && patch.3 == 0.0));
    }

    #[test]
    fn nine_slice_rejects_invalid_source_and_destination_geometry() {
        let margins = NineSliceMargins::new(1, 1, 1, 1);
        for (source, destination) in [
            (Rect::new(0, 0, 0, 10), GpuRect::new(0.0, 0.0, 10.0, 10.0)),
            (
                Rect::new(u32::MAX - 2, 0, 4, 10),
                GpuRect::new(0.0, 0.0, 10.0, 10.0),
            ),
            (
                Rect::new(0, 0, 10, 10),
                GpuRect::new(0.0, 0.0, f32::NAN, 10.0),
            ),
            (Rect::new(0, 0, 10, 10), GpuRect::new(0.0, 0.0, -1.0, 10.0)),
        ] {
            let (_, count) = build_nine_slice_regions(source, destination, margins);
            assert_eq!(count, 0);
        }
    }

    #[test]
    fn nine_slice_omits_zero_width_or_height_regions_without_allocating() {
        let (patches, count) = build_nine_slice_regions(
            Rect::new(0, 0, 10, 10),
            GpuRect::new(0.0, 0.0, 10.0, 10.0),
            NineSliceMargins {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
        );
        assert_eq!(count, 1);
        assert_eq!(patches[0].4, GpuRect::new(0.0, 0.0, 10.0, 10.0));
    }
}

#[cfg(test)]
mod gpu_render_error_display_tests {
    use super::GpuRenderError;

    #[test]
    fn allocation_error_message_is_not_specific_to_rectangle_batches() {
        let error = GpuRenderError::AllocationFailed {
            requested_bytes: 128,
        };
        assert_eq!(
            error.to_string(),
            "could not allocate 128 bytes for GPU rendering"
        );
    }

    #[test]
    fn oversized_batch_error_uses_generic_rendering_terminology() {
        let error = GpuRenderError::BatchTooLarge {
            requested_bytes: 1024,
            limit_bytes: 512,
        };
        assert_eq!(
            error.to_string(),
            "GPU render batch needs 1024 bytes, exceeding the 512-byte buffer limit"
        );
    }
}

#[cfg(test)]
mod display_list_staging_release_tests {
    use super::release_vec_capacity;

    #[test]
    fn releasing_staging_returns_capacity_and_keeps_vector_empty() {
        let mut values = Vec::with_capacity(64);
        values.extend([1_u32, 2, 3]);
        let expected = values.capacity() * core::mem::size_of::<u32>();

        let released = release_vec_capacity(&mut values);

        assert_eq!(released, expected);
        assert!(values.is_empty());
        assert_eq!(values.capacity(), 0);
    }

    #[test]
    fn releasing_empty_staging_is_idempotent() {
        let mut values = Vec::<u8>::new();
        assert_eq!(release_vec_capacity(&mut values), 0);
        assert_eq!(release_vec_capacity(&mut values), 0);
    }
}

#[cfg(test)]
mod display_list_workspace_tests {
    use super::{display_list_cpu_workspace_bytes, trim_display_list_cpu_workspace};
    use crate::{stroke::StrokeScratch, texture::TextureDrawScratch, Color, Framebuffer};
    use std::sync::Arc;

    #[test]
    fn text_workspace_budget_drops_oversized_framebuffer_and_reports_released_bytes() {
        let mut layer = Some(Framebuffer::new(4, 4, Color::TRANSPARENT).unwrap());
        let mut retained_text_texture = None;
        let mut texture_scratch = TextureDrawScratch::default();
        let mut stroke_scratch = StrokeScratch::default();
        let before = display_list_cpu_workspace_bytes(
            layer.as_ref(),
            retained_text_texture.as_ref(),
            &texture_scratch,
            &stroke_scratch,
        );
        assert_eq!(before, 4 * 4 * core::mem::size_of::<Color>());

        let released = trim_display_list_cpu_workspace(
            &mut layer,
            &mut retained_text_texture,
            &mut texture_scratch,
            &mut stroke_scratch,
            before - 1,
        );

        assert!(layer.is_none());
        assert_eq!(released, before);
        assert_eq!(
            display_list_cpu_workspace_bytes(
                layer.as_ref(),
                retained_text_texture.as_ref(),
                &texture_scratch,
                &stroke_scratch,
            ),
            0,
        );
    }

    #[test]
    fn text_workspace_budget_preserves_framebuffer_that_fits() {
        let mut layer = Some(Framebuffer::new(2, 2, Color::TRANSPARENT).unwrap());
        let mut retained_text_texture = None;
        let mut texture_scratch = TextureDrawScratch::default();
        let mut stroke_scratch = StrokeScratch::default();
        let before = display_list_cpu_workspace_bytes(
            layer.as_ref(),
            retained_text_texture.as_ref(),
            &texture_scratch,
            &stroke_scratch,
        );

        let released = trim_display_list_cpu_workspace(
            &mut layer,
            &mut retained_text_texture,
            &mut texture_scratch,
            &mut stroke_scratch,
            before,
        );

        assert!(layer.is_some());
        assert_eq!(released, 0);
        assert_eq!(
            display_list_cpu_workspace_bytes(
                layer.as_ref(),
                retained_text_texture.as_ref(),
                &texture_scratch,
                &stroke_scratch,
            ),
            before,
        );
    }

    #[test]
    fn text_workspace_budget_accounts_for_retained_gpu_upload_texture() {
        let mut layer = None;
        let mut retained_text_texture = Some(Arc::new(
            crate::Texture::new(2, 2, vec![Color::WHITE; 4]).unwrap(),
        ));
        let mut texture_scratch = TextureDrawScratch::default();
        let mut stroke_scratch = StrokeScratch::default();
        let before = display_list_cpu_workspace_bytes(
            layer.as_ref(),
            retained_text_texture.as_ref(),
            &texture_scratch,
            &stroke_scratch,
        );
        assert_eq!(before, 4 * core::mem::size_of::<Color>());

        let released = trim_display_list_cpu_workspace(
            &mut layer,
            &mut retained_text_texture,
            &mut texture_scratch,
            &mut stroke_scratch,
            before - 1,
        );
        assert!(retained_text_texture.is_none());
        assert_eq!(released, before);
    }
}

/// Access mode declared for one storage binding in a WGSL compute pipeline.
///
/// Read-only bindings let the driver optimize access and make the shader's
/// resource contract explicit. Read-write bindings are required for outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuStorageAccess {
    /// The shader may read the storage buffer but must not write it.
    ReadOnly,
    /// The shader may read and write the storage buffer.
    ReadWrite,
}

/// Errors returned by the reusable compute pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuComputeError {
    ContextMismatch,
    EmptyBuffer,
    InvalidBufferRange,
    BufferTooLarge {
        requested_bytes: u64,
        limit_bytes: u64,
    },
    InvalidWorkgroups,
    InvalidBindingLayout,
    InvalidParameterSize,
    InvalidIndirectDispatchRange,
    TooManyStorageBindings {
        requested: u32,
        limit: u32,
    },
    ShaderValidation(String),
    ReadbackFailed(String),
    DeviceLost(String),
}
impl fmt::Display for GpuComputeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ContextMismatch => formatter.write_str("GPU compute resource belongs to a different GPU context"),
            Self::EmptyBuffer => formatter.write_str("GPU compute buffers must contain at least one u32"),
            Self::InvalidBufferRange => formatter.write_str("GPU compute buffer update range is outside the allocated storage buffer"),
            Self::BufferTooLarge { requested_bytes, limit_bytes } => write!(formatter, "GPU compute buffer size {requested_bytes} exceeds the device limit of {limit_bytes}"),
            Self::InvalidWorkgroups => formatter.write_str("GPU compute workgroup dimensions must be non-zero and within device limits"),
            Self::InvalidBindingLayout => formatter.write_str("GPU compute storage binding layout is invalid"),
            Self::InvalidParameterSize => formatter.write_str("GPU compute parameter block size must be non-zero, four-byte aligned and match the pipeline layout"),
            Self::InvalidIndirectDispatchRange => formatter.write_str("GPU indirect dispatch arguments must be four-byte aligned and contain three u32 workgroup dimensions"),
            Self::TooManyStorageBindings { requested, limit } => write!(formatter, "GPU compute pipeline requests {requested} storage bindings, exceeding the device limit of {limit}"),
            Self::ShaderValidation(reason) => write!(formatter, "GPU compute shader validation failed: {reason}"),
            Self::ReadbackFailed(reason) => write!(formatter, "GPU compute readback failed: {reason}"),
            Self::DeviceLost(reason) => write!(formatter, "GPU device was lost; recreate the GPU context and its resources: {reason}"),
        }
    }
}
impl std::error::Error for GpuComputeError {}

/// GPU-resident u32 storage buffer for compute workloads.
/// Reading it back is synchronous and intended for diagnostics and CPU/GPU hand-off,
/// not for a latency-sensitive frame loop.
pub struct GpuComputeBuffer {
    id: u64,
    context_id: u64,
    buffer: wgpu::Buffer,
    readback_buffer: Mutex<wgpu::Buffer>,
    element_count: u32,
    byte_size: u64,
}
impl GpuComputeBuffer {
    /// Uploads a non-empty slice into a reusable storage buffer.
    pub fn from_u32(context: &GpuContext, values: &[u32]) -> Result<Self, GpuComputeError> {
        if let Some(reason) = context.device_loss_reason() {
            return Err(GpuComputeError::DeviceLost(reason));
        }
        if values.is_empty() {
            return Err(GpuComputeError::EmptyBuffer);
        }
        let byte_size =
            (values.len() as u64)
                .checked_mul(4)
                .ok_or(GpuComputeError::BufferTooLarge {
                    requested_bytes: u64::MAX,
                    limit_bytes: u64::from(
                        context._device.limits().max_storage_buffer_binding_size,
                    ),
                })?;
        let limits = context._device.limits();
        let limit = u64::from(limits.max_storage_buffer_binding_size).min(limits.max_buffer_size);
        if byte_size > limit || values.len() > u32::MAX as usize {
            return Err(GpuComputeError::BufferTooLarge {
                requested_bytes: byte_size,
                limit_bytes: limit,
            });
        }
        let buffer = context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine compute storage buffer"),
            size: byte_size,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::INDIRECT,
            mapped_at_creation: true,
        });
        {
            let mut mapped = buffer.slice(..).get_mapped_range_mut();
            for (chunk, value) in mapped.chunks_exact_mut(4).zip(values.iter()) {
                chunk.copy_from_slice(&value.to_le_bytes());
            }
        }
        buffer.unmap();
        let readback_buffer = context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine reusable compute readback staging"),
            size: byte_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Ok(Self {
            id: NEXT_COMPUTE_BUFFER_ID.fetch_add(1, Ordering::Relaxed),
            context_id: context.id,
            buffer,
            readback_buffer: Mutex::new(readback_buffer),
            element_count: values.len() as u32,
            byte_size,
        })
    }
    /// Number of u32 elements retained by this buffer.
    #[must_use]
    pub const fn len(&self) -> u32 {
        self.element_count
    }
    /// Returns whether this buffer contains no elements.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.element_count == 0
    }
    /// Number of bytes allocated for this storage buffer.
    #[must_use]
    pub const fn byte_size(&self) -> u64 {
        self.byte_size
    }

    /// Updates an existing buffer range without reallocating the GPU resource.
    /// Use the same GpuContext that created this buffer.
    ///
    /// Queue writes are ordered before later compute submissions on the same
    /// queue. Empty updates are accepted as no-ops.
    pub fn write_u32(
        &self,
        context: &GpuContext,
        element_offset: u32,
        values: &[u32],
    ) -> Result<(), GpuComputeError> {
        if self.context_id != context.id {
            return Err(GpuComputeError::ContextMismatch);
        }
        if let Some(reason) = context.device_loss_reason() {
            return Err(GpuComputeError::DeviceLost(reason));
        }
        if values.is_empty() {
            return Ok(());
        }
        let value_count =
            u32::try_from(values.len()).map_err(|_| GpuComputeError::InvalidBufferRange)?;
        let end = element_offset
            .checked_add(value_count)
            .ok_or(GpuComputeError::InvalidBufferRange)?;
        if end > self.element_count {
            return Err(GpuComputeError::InvalidBufferRange);
        }
        let byte_len = values
            .len()
            .checked_mul(4)
            .ok_or(GpuComputeError::BufferTooLarge {
                requested_bytes: u64::MAX,
                limit_bytes: self.byte_size,
            })?;
        let mut bytes = Vec::with_capacity(byte_len);
        for value in values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        context
            ._queue
            .write_buffer(&self.buffer, u64::from(element_offset) * 4, &bytes);
        Ok(())
    }

    /// Copies a range of u32 values from another GPU compute buffer without
    /// reading either buffer back to the CPU or allocating a temporary buffer.
    ///
    /// Both buffers must belong to the supplied context. The source and
    /// destination ranges are validated before a copy command is submitted.
    /// A zero-length copy is accepted as a no-op.
    pub fn copy_u32_from(
        &self,
        context: &GpuContext,
        source: &Self,
        source_element_offset: u32,
        destination_element_offset: u32,
        element_count: u32,
    ) -> Result<(), GpuComputeError> {
        if self.context_id != context.id || source.context_id != context.id {
            return Err(GpuComputeError::ContextMismatch);
        }
        if let Some(reason) = context.device_loss_reason() {
            return Err(GpuComputeError::DeviceLost(reason));
        }
        if element_count == 0 {
            return Ok(());
        }
        if std::ptr::eq(self, source) {
            return Err(GpuComputeError::InvalidBufferRange);
        }
        let source_end = source_element_offset
            .checked_add(element_count)
            .ok_or(GpuComputeError::InvalidBufferRange)?;
        let destination_end = destination_element_offset
            .checked_add(element_count)
            .ok_or(GpuComputeError::InvalidBufferRange)?;
        if source_end > source.element_count || destination_end > self.element_count {
            return Err(GpuComputeError::InvalidBufferRange);
        }

        let byte_count = u64::from(element_count) * 4;
        let source_offset = u64::from(source_element_offset) * 4;
        let destination_offset = u64::from(destination_element_offset) * 4;
        let mut encoder = context
            ._device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("GhostEngine compute buffer copy encoder"),
            });
        encoder.copy_buffer_to_buffer(
            &source.buffer,
            source_offset,
            &self.buffer,
            destination_offset,
            byte_count,
        );
        context._queue.submit(Some(encoder.finish()));
        Ok(())
    }

    /// Reads the complete storage buffer into a new CPU vector.
    ///
    /// The GPU staging buffer is retained and reused by this object. This
    /// convenience method still allocates a new output vector on each call;
    /// use read_u32_into when the caller can reuse CPU output capacity.
    pub fn read_u32(&self, context: &GpuContext) -> Result<Vec<u32>, GpuComputeError> {
        let mut output = Vec::with_capacity(self.element_count as usize);
        self.read_u32_into(context, &mut output)?;
        Ok(output)
    }

    /// Reads the complete storage buffer into caller-owned, reusable CPU memory.
    ///
    /// The staging allocation is retained across calls. Mapping is synchronous
    /// and waits for the GPU, so keep this diagnostic/hand-off operation out of
    /// latency-sensitive frame loops. Use the same context that created the buffer.
    pub fn read_u32_into(
        &self,
        context: &GpuContext,
        output: &mut Vec<u32>,
    ) -> Result<(), GpuComputeError> {
        self.read_u32_range_into(context, 0, self.element_count, output)
    }

    /// Reads a validated range of storage-buffer elements into a new vector.
    ///
    /// Only the requested byte range is copied from the GPU buffer to the
    /// retained staging allocation, reducing transfer volume for partial reads.
    /// The operation synchronizes with the GPU and is intended for diagnostics
    /// or explicit CPU hand-off, not latency-sensitive frame loops.
    pub fn read_u32_range(
        &self,
        context: &GpuContext,
        element_offset: u32,
        element_count: u32,
    ) -> Result<Vec<u32>, GpuComputeError> {
        let mut output = Vec::with_capacity(element_count as usize);
        self.read_u32_range_into(context, element_offset, element_count, &mut output)?;
        Ok(output)
    }

    /// Reads a validated element range into caller-owned reusable CPU memory.
    ///
    /// The retained staging allocation is reused. A zero-length range clears
    /// the output and performs no GPU submission. Both the context and range
    /// are checked before any GPU work is encoded.
    pub fn read_u32_range_into(
        &self,
        context: &GpuContext,
        element_offset: u32,
        element_count: u32,
        output: &mut Vec<u32>,
    ) -> Result<(), GpuComputeError> {
        if self.context_id != context.id {
            return Err(GpuComputeError::ContextMismatch);
        }
        if let Some(reason) = context.device_loss_reason() {
            return Err(GpuComputeError::DeviceLost(reason));
        }
        let end = element_offset
            .checked_add(element_count)
            .ok_or(GpuComputeError::InvalidBufferRange)?;
        if end > self.element_count {
            return Err(GpuComputeError::InvalidBufferRange);
        }
        output.clear();
        if element_count == 0 {
            return Ok(());
        }
        let byte_offset = u64::from(element_offset)
            .checked_mul(4)
            .ok_or(GpuComputeError::InvalidBufferRange)?;
        let byte_size = u64::from(element_count)
            .checked_mul(4)
            .ok_or(GpuComputeError::InvalidBufferRange)?;

        let staging = self
            .readback_buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut encoder = context
            ._device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("GhostEngine compute range readback encoder"),
            });
        encoder.copy_buffer_to_buffer(&self.buffer, byte_offset, &staging, 0, byte_size);
        context._queue.submit(Some(encoder.finish()));

        let slice = staging.slice(..byte_size);
        let (sender, receiver) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        let _queue_state = context._device.poll(wgpu::Maintain::Wait);
        receiver
            .recv()
            .map_err(|error| GpuComputeError::ReadbackFailed(error.to_string()))?
            .map_err(|error| GpuComputeError::ReadbackFailed(error.to_string()))?;

        let mapped = slice.get_mapped_range();
        output.reserve(element_count as usize);
        output.extend(
            mapped
                .chunks_exact(4)
                .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
        );
        drop(mapped);
        staging.unmap();
        Ok(())
    }
}

/// Reusable WGSL compute pipeline. Shader contract:
/// binding 0 is a read-write `array<u32>` storage buffer; binding 1 is a uniform
/// struct with value:u32 and len:u32, in that order. The shader must bounds-check
/// global invocation IDs against len.
pub struct GpuComputePipeline {
    context_id: u64,
    pipeline: wgpu::ComputePipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    parameter_buffer: Mutex<wgpu::Buffer>,
    storage_binding_count: u32,
    storage_access: Vec<GpuStorageAccess>,
    parameter_size: usize,
    bind_group_cache: Mutex<Option<(Vec<u64>, wgpu::BindGroup)>>,
}
impl GpuComputePipeline {
    /// Compiles a pipeline with the original one-buffer/two-u32 parameter contract.
    pub async fn new(
        context: &GpuContext,
        label: &str,
        wgsl: &str,
        entry_point: &str,
    ) -> Result<Self, GpuComputeError> {
        Self::new_with_storage_bindings(context, label, wgsl, entry_point, 1, 8).await
    }

    /// Compiles a pipeline with a configurable number of read-write storage
    /// buffers at bindings 0..N and a uniform parameter block at binding N.
    ///
    /// The WGSL shader must declare the same bindings and a uniform block whose
    /// byte size matches parameter_size. The parameter size must be non-zero
    /// and four-byte aligned. This constructor supports multiple independent
    /// input/output buffers without forcing applications to pack them together.
    pub async fn new_with_storage_bindings(
        context: &GpuContext,
        label: &str,
        wgsl: &str,
        entry_point: &str,
        storage_binding_count: u32,
        parameter_size: usize,
    ) -> Result<Self, GpuComputeError> {
        let limit = context
            ._device
            .limits()
            .max_storage_buffers_per_shader_stage;
        if storage_binding_count == 0 {
            return Err(GpuComputeError::InvalidBindingLayout);
        }
        if storage_binding_count > limit {
            return Err(GpuComputeError::TooManyStorageBindings {
                requested: storage_binding_count,
                limit,
            });
        }
        let storage_access = vec![GpuStorageAccess::ReadWrite; storage_binding_count as usize];
        Self::new_with_storage_access(
            context,
            label,
            wgsl,
            entry_point,
            &storage_access,
            parameter_size,
        )
        .await
    }

    /// Compiles a compute pipeline with an explicit access mode for every
    /// storage binding and a caller-defined uniform parameter block.
    ///
    /// The slice order maps directly to WGSL storage bindings 0..N; the uniform
    /// parameter block is binding N. This supports read-only inputs alongside
    /// read-write outputs without declaring every storage resource writable.
    pub async fn new_with_storage_access(
        context: &GpuContext,
        label: &str,
        wgsl: &str,
        entry_point: &str,
        storage_access: &[GpuStorageAccess],
        parameter_size: usize,
    ) -> Result<Self, GpuComputeError> {
        if let Some(reason) = context.device_loss_reason() {
            return Err(GpuComputeError::DeviceLost(reason));
        }
        if storage_access.is_empty() {
            return Err(GpuComputeError::InvalidBindingLayout);
        }
        let storage_binding_count = u32::try_from(storage_access.len())
            .map_err(|_| GpuComputeError::InvalidBindingLayout)?;
        if parameter_size == 0 || !parameter_size.is_multiple_of(4) {
            return Err(GpuComputeError::InvalidParameterSize);
        }
        let limits = context._device.limits();
        if storage_binding_count > limits.max_storage_buffers_per_shader_stage {
            return Err(GpuComputeError::TooManyStorageBindings {
                requested: storage_binding_count,
                limit: limits.max_storage_buffers_per_shader_stage,
            });
        }
        if parameter_size as u64 > u64::from(limits.max_uniform_buffer_binding_size) {
            return Err(GpuComputeError::BufferTooLarge {
                requested_bytes: parameter_size as u64,
                limit_bytes: u64::from(limits.max_uniform_buffer_binding_size),
            });
        }

        let mut entries = Vec::with_capacity(storage_access.len() + 1);
        for (binding, access) in storage_access.iter().enumerate() {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: binding as u32,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage {
                        read_only: *access == GpuStorageAccess::ReadOnly,
                    },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            });
        }
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: storage_binding_count,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(parameter_size as u64),
            },
            count: None,
        });

        context
            ._device
            .push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = context
            ._device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(wgsl.to_owned().into()),
            });
        let bind_group_layout =
            context
                ._device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("GhostEngine compute bindings"),
                    entries: &entries,
                });
        let pipeline_layout =
            context
                ._device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("GhostEngine compute pipeline layout"),
                    bind_group_layouts: &[&bind_group_layout],
                    push_constant_ranges: &[],
                });
        let pipeline = context
            ._device
            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(&pipeline_layout),
                module: &shader,
                entry_point: Some(entry_point),
                compilation_options: Default::default(),
                cache: None,
            });
        if let Some(error) = context._device.pop_error_scope().await {
            return Err(GpuComputeError::ShaderValidation(error.to_string()));
        }

        let parameter_buffer = context._device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("GhostEngine reusable compute parameters"),
            size: parameter_size as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self {
            context_id: context.id,
            pipeline,
            bind_group_layout,
            parameter_buffer: Mutex::new(parameter_buffer),
            storage_binding_count,
            storage_access: storage_access.to_vec(),
            parameter_size,
            bind_group_cache: Mutex::new(None),
        })
    }

    /// Returns the declared access modes in WGSL binding order.
    #[must_use]
    pub fn storage_access(&self) -> &[GpuStorageAccess] {
        &self.storage_access
    }

    /// Computes the one-dimensional workgroup count from the buffer length.
    ///
    /// workgroup_size must match the @workgroup_size(x) declared by the WGSL
    /// entry point. The final workgroup may contain out-of-range lanes; the
    /// shader must check global_invocation_id.x against len.
    pub fn dispatch_1d(
        &self,
        context: &GpuContext,
        buffer: &GpuComputeBuffer,
        value: u32,
        workgroup_size: u32,
    ) -> Result<(), GpuComputeError> {
        if workgroup_size == 0 {
            return Err(GpuComputeError::InvalidWorkgroups);
        }
        let groups = buffer.element_count.div_ceil(workgroup_size);
        self.dispatch(context, buffer, value, [groups, 1, 1])
    }

    /// Submits compute work using the original single-buffer parameter contract.
    /// The first uniform word is value and the second is the buffer element count.
    pub fn dispatch(
        &self,
        context: &GpuContext,
        buffer: &GpuComputeBuffer,
        value: u32,
        workgroups: [u32; 3],
    ) -> Result<(), GpuComputeError> {
        let value_bytes = value.to_le_bytes();
        let length_bytes = buffer.element_count.to_le_bytes();
        let mut parameters = [0_u8; 8];
        parameters[..4].copy_from_slice(&value_bytes);
        parameters[4..].copy_from_slice(&length_bytes);
        self.dispatch_buffers(context, &[buffer], &parameters, workgroups)
    }

    /// Submits work against multiple storage buffers and a caller-defined
    /// uniform parameter block. Buffer order maps to WGSL bindings 0..N; the
    /// parameter block maps to binding N. No CPU readback is performed.
    pub fn dispatch_buffers(
        &self,
        context: &GpuContext,
        buffers: &[&GpuComputeBuffer],
        parameters: &[u8],
        workgroups: [u32; 3],
    ) -> Result<(), GpuComputeError> {
        if self.context_id != context.id
            || buffers.iter().any(|buffer| buffer.context_id != context.id)
        {
            return Err(GpuComputeError::ContextMismatch);
        }
        if let Some(reason) = context.device_loss_reason() {
            return Err(GpuComputeError::DeviceLost(reason));
        }
        if buffers.len() != self.storage_binding_count as usize {
            return Err(GpuComputeError::InvalidBindingLayout);
        }
        if parameters.len() != self.parameter_size {
            return Err(GpuComputeError::InvalidParameterSize);
        }
        let max_groups = context
            ._device
            .limits()
            .max_compute_workgroups_per_dimension;
        if workgroups
            .iter()
            .any(|&count| count == 0 || count > max_groups)
        {
            return Err(GpuComputeError::InvalidWorkgroups);
        }

        // A single retained uniform allocation avoids a fresh GPU allocation
        // per dispatch. The lock covers queue submission so concurrent callers
        // cannot overwrite this dispatch's parameters before it is enqueued.
        let uniform = self
            .parameter_buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        context._queue.write_buffer(&uniform, 0, parameters);

        // Retain the most recently used resource set. Repeated dispatches
        // against the same buffers avoid recreating an identical bind group.
        let key: Vec<u64> = buffers.iter().map(|buffer| buffer.id).collect();
        let mut bind_group_cache = self
            .bind_group_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let needs_rebuild = bind_group_cache
            .as_ref()
            .is_none_or(|(cached_key, _)| cached_key != &key);
        if needs_rebuild {
            let mut entries = Vec::with_capacity(buffers.len() + 1);
            for (binding, buffer) in buffers.iter().enumerate() {
                entries.push(wgpu::BindGroupEntry {
                    binding: binding as u32,
                    resource: buffer.buffer.as_entire_binding(),
                });
            }
            entries.push(wgpu::BindGroupEntry {
                binding: self.storage_binding_count,
                resource: uniform.as_entire_binding(),
            });
            let bind_group = context
                ._device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("GhostEngine compute dispatch bindings"),
                    layout: &self.bind_group_layout,
                    entries: &entries,
                });
            *bind_group_cache = Some((key, bind_group));
        }
        let bind_group = &bind_group_cache
            .as_ref()
            .expect("compute bind group cache was populated")
            .1;

        let mut encoder = context
            ._device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("GhostEngine compute command encoder"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("GhostEngine compute pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.dispatch_workgroups(workgroups[0], workgroups[1], workgroups[2]);
        }
        context._queue.submit(Some(encoder.finish()));
        Ok(())
    }

    /// Releases the most recently cached compute bind group, if any.
    ///
    /// The cache retains the last storage-buffer set to accelerate repeated
    /// dispatches. Call this when those buffers should become reclaimable
    /// before the pipeline is dropped or rebound to another resource set.
    pub fn release_cached_bind_group(&self) -> bool {
        self.bind_group_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .is_some()
    }

    /// Submits work using workgroup dimensions generated by GPU work.
    ///
    /// The indirect buffer must contain three consecutive u32 values
    /// (x, y, z) at indirect_offset. The compute storage buffers include
    /// INDIRECT usage, so an earlier compute dispatch can write these values
    /// without a CPU readback. Queue submission order provides the producer /
    /// consumer dependency when both dispatches use this context's queue.
    pub fn dispatch_buffers_indirect(
        &self,
        context: &GpuContext,
        buffers: &[&GpuComputeBuffer],
        parameters: &[u8],
        indirect_buffer: &GpuComputeBuffer,
        indirect_offset: u64,
    ) -> Result<(), GpuComputeError> {
        if self.context_id != context.id
            || buffers.iter().any(|buffer| buffer.context_id != context.id)
            || indirect_buffer.context_id != context.id
        {
            return Err(GpuComputeError::ContextMismatch);
        }
        if let Some(reason) = context.device_loss_reason() {
            return Err(GpuComputeError::DeviceLost(reason));
        }
        if buffers.len() != self.storage_binding_count as usize {
            return Err(GpuComputeError::InvalidBindingLayout);
        }
        if parameters.len() != self.parameter_size {
            return Err(GpuComputeError::InvalidParameterSize);
        }
        if buffers
            .iter()
            .any(|buffer| std::ptr::eq(*buffer, indirect_buffer))
        {
            return Err(GpuComputeError::InvalidBindingLayout);
        }
        let indirect_end = indirect_offset
            .checked_add(12)
            .ok_or(GpuComputeError::InvalidIndirectDispatchRange)?;
        if !indirect_offset.is_multiple_of(4) || indirect_end > indirect_buffer.byte_size {
            return Err(GpuComputeError::InvalidIndirectDispatchRange);
        }

        let uniform = self
            .parameter_buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        context._queue.write_buffer(&uniform, 0, parameters);

        // The indirect path shares the same one-entry bind-group cache.
        let key: Vec<u64> = buffers.iter().map(|buffer| buffer.id).collect();
        let mut bind_group_cache = self
            .bind_group_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let needs_rebuild = bind_group_cache
            .as_ref()
            .is_none_or(|(cached_key, _)| cached_key != &key);
        if needs_rebuild {
            let mut entries = Vec::with_capacity(buffers.len() + 1);
            for (binding, buffer) in buffers.iter().enumerate() {
                entries.push(wgpu::BindGroupEntry {
                    binding: binding as u32,
                    resource: buffer.buffer.as_entire_binding(),
                });
            }
            entries.push(wgpu::BindGroupEntry {
                binding: self.storage_binding_count,
                resource: uniform.as_entire_binding(),
            });
            let bind_group = context
                ._device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("GhostEngine indirect compute dispatch bindings"),
                    layout: &self.bind_group_layout,
                    entries: &entries,
                });
            *bind_group_cache = Some((key, bind_group));
        }
        let bind_group = &bind_group_cache
            .as_ref()
            .expect("indirect compute bind group cache was populated")
            .1;

        let mut encoder = context
            ._device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("GhostEngine indirect compute command encoder"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("GhostEngine indirect compute pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.dispatch_workgroups_indirect(&indirect_buffer.buffer, indirect_offset);
        }
        context._queue.submit(Some(encoder.finish()));
        Ok(())
    }
}

#[cfg(test)]
mod compute_pipeline_tests {
    use std::future::Future;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Wake, Waker};

    use super::{
        gpu_device_loss_reason, take_uncaptured_error, GpuAntialiasingMode, GpuComputeBuffer,
        GpuComputeError, GpuComputePipeline, GpuContext, GpuDeviceStatus, GpuInitError,
        GpuOffscreenTarget, GpuRenderError, GpuRequestOptions, GpuStorageAccess,
    };

    struct ThreadWake(std::thread::Thread);
    impl Wake for ThreadWake {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }
    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    fn test_context() -> Option<GpuContext> {
        match block_on(GpuContext::request(GpuRequestOptions::default())) {
            Ok(context) => Some(context),
            Err(GpuInitError::AdapterUnavailable(_)) => {
                let fallback = GpuRequestOptions {
                    force_fallback_adapter: true,
                    ..GpuRequestOptions::default()
                };
                match block_on(GpuContext::request(fallback)) {
                    Ok(context) => Some(context),
                    Err(GpuInitError::AdapterUnavailable(_)) => None,
                    Err(error) => panic!("fallback GPU adapter could not initialize: {error}"),
                }
            }
            Err(error) => panic!("GPU adapter could not initialize: {error}"),
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    use super::{GpuColor, GpuTriangle};

    /// Physical-only validation for the supported 4x MSAA path.
    ///
    /// Run explicitly on Windows (D3D12) or macOS (Metal):
    /// cargo test --manifest-path ghostengine/Cargo.toml -p ghostengine --features gpu-wgpu physical_backend_4x_msaa_validation -- --ignored --nocapture
    ///
    /// This test is intentionally ignored by hosted CI. It forces the native
    /// backend and supported 4x sample count, then compares fully covered pixels against
    /// the CPU reference. It does not change production sample-count selection.
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    #[ignore = "requires a physical D3D12 or Metal adapter; run explicitly on the target machine"]
    fn physical_backend_4x_msaa_validation() {
        #[cfg(target_os = "windows")]
        let (backends, expected_backend) = (wgpu::Backends::DX12, "Dx12");
        #[cfg(target_os = "macos")]
        let (backends, expected_backend) = (wgpu::Backends::METAL, "Metal");
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });
        let context = block_on(GpuContext::request_with_surface(
            instance,
            GpuRequestOptions::default(),
            None,
        ))
        .expect("initialize the requested physical graphics backend");

        println!(
            "physical adapter: {} | backend: {} | type: {} | driver: {} {}",
            context.adapter_info.name,
            context.adapter_info.backend,
            context.adapter_info.device_type,
            context.adapter_info.driver,
            context.adapter_info.driver_info,
        );
        assert_eq!(
            context.adapter_info.backend, expected_backend,
            "the test must execute on the requested native backend"
        );
        assert_ne!(
            context.adapter_info.device_type, "Cpu",
            "software adapters are not accepted as physical validation"
        );

        use wgpu::TextureFormatFeatureFlags as Flags;
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        assert!(
            flags.contains(Flags::MULTISAMPLE_X4 | Flags::MULTISAMPLE_RESOLVE),
            "the physical adapter does not advertise resolvable 4x MSAA for Rgba8Unorm: {flags:?}"
        );

        let width = 36;
        let height = 30;
        let clear = crate::Color::rgb(13, 19, 27);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        // Keep hard-edge geometry opaque in this MSAA parity fixture. GPU
        // render targets use premultiplied source-over blending, whereas the
        // CPU framebuffer's fill_rect replaces straight-alpha pixels. The
        // dedicated translucent-rectangle tests cover that separate contract.
        list.fill_rect(
            crate::Rect::new(2, 2, 30, 25),
            crate::Color::rgb(225, 35, 55),
        );
        list.push_clip(crate::Rect::new(4, 3, 24, 21));

        let mut triangle = crate::Path::new();
        triangle
            .move_to(crate::Vector::new(8.25, 5.25))
            .line_to(crate::Vector::new(27.25, 7.25))
            .line_to(crate::Vector::new(17.25, 22.25))
            .close();
        list.fill_path_aa(
            triangle,
            crate::Transform2D::IDENTITY,
            crate::Color::rgba(25, 175, 225, 163),
            0.2,
        )
        .expect("record clipped antialiased fill");

        let mut stroke = crate::Path::new();
        stroke
            .move_to(crate::Vector::new(7.0, 19.5))
            .line_to(crate::Vector::new(27.0, 19.5));
        list.stroke_path_aa(
            stroke,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(3.0),
            crate::Color::rgba(35, 210, 105, 119),
            0.2,
        )
        .expect("record clipped antialiased stroke");
        assert!(list.pop_clip());
        list.fill_rect(
            crate::Rect::new(29, 24, 6, 5),
            crate::Color::rgb(235, 190, 35),
        );

        let mut cpu = crate::Framebuffer::new(width, height, clear)
            .expect("create CPU reference framebuffer");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context.clone(),
            width,
            height,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create physical 4x MSAA target");
        assert_eq!(target.antialiasing_sample_count(), 4);

        // Separate clear/readback and hard-edge rendering from the MSAA
        // overlay path. If either baseline fails, the later pixel mismatch
        // cannot be attributed specifically to MSAA composition.
        let background_offset = (width as usize + 1) * 4;
        fn pixel_rgba_at(pixels: &[u8], width: u32, x: usize, y: usize) -> [u8; 4] {
            let offset = (y * width as usize + x) * 4;
            pixels[offset..offset + 4]
                .try_into()
                .expect("pixel slice has four channels")
        }

        fn texture_pixel_at(
            context: &GpuContext,
            texture: &wgpu::Texture,
            x: u32,
            y: u32,
        ) -> [u8; 4] {
            let buffer = context._device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("GhostEngine 4x diagnostic texture pixel readback"),
                size: 256,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder =
                context
                    ._device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("GhostEngine 4x diagnostic texture pixel encoder"),
                    });
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(256),
                        rows_per_image: Some(1),
                    },
                },
                wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
            context._queue.submit(Some(encoder.finish()));
            let slice = buffer.slice(..256);
            let (sender, receiver) = std::sync::mpsc::channel();
            slice.map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
            let _ = context._device.poll(wgpu::Maintain::Wait);
            receiver
                .recv()
                .expect("receive diagnostic texture pixel map result")
                .expect("map diagnostic texture pixel");
            let mapped = slice.get_mapped_range();
            let pixel = mapped[..4]
                .try_into()
                .expect("diagnostic texture pixel has four channels");
            drop(mapped);
            buffer.unmap();
            pixel
        }

        // Isolate the triangle pipeline from DisplayList batching and coverage
        // run selection. A passing 1x draw plus a matching 4x resolve validates
        // the native multisample attachment and resolve path.
        let direct_triangle = GpuTriangle::new(
            [
                crate::Vector::new(8.25, 5.25),
                crate::Vector::new(27.25, 7.25),
                crate::Vector::new(17.25, 22.25),
            ],
            GpuColor::from(crate::Color::rgb(25, 175, 225)),
        );
        let direct_clear = GpuColor::from(clear);
        let mut direct_1x = GpuOffscreenTarget::new_with_context_and_sample_count(
            context.clone(),
            width,
            height,
            GpuAntialiasingMode::Multisample,
            1,
        )
        .expect("create direct 1x triangle diagnostic target");
        direct_1x
            .render_triangles(&[direct_triangle], direct_clear)
            .expect("render direct 1x triangle diagnostic");
        let direct_1x_pixels = direct_1x
            .read_pixels()
            .expect("read direct 1x triangle diagnostic");
        let direct_1x_geometry = pixel_rgba_at(&direct_1x_pixels, width, 17, 12);
        println!("4x isolation: direct 1x triangle interior (17, 12) = {direct_1x_geometry:?}");
        assert_eq!(
            direct_1x_geometry,
            [25, 175, 225, 255],
            "the single-sample triangle pipeline must render the diagnostic geometry"
        );

        let mut direct_4x = GpuOffscreenTarget::new_with_context_and_sample_count(
            context.clone(),
            width,
            height,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create direct 4x triangle diagnostic target");
        direct_4x
            .render_triangles(&[direct_triangle], direct_clear)
            .expect("render direct 4x triangle diagnostic");
        let direct_4x_pixels = direct_4x
            .read_pixels()
            .expect("read direct 4x triangle diagnostic");
        let direct_4x_overlay = direct_4x
            ._multisample_resolve_texture
            .as_ref()
            .map(|texture| texture_pixel_at(&context, texture, 17, 12));
        println!(
            "4x isolation: direct 4x triangle interior (17, 12) = {:?}; resolved overlay = {:?}",
            pixel_rgba_at(&direct_4x_pixels, width, 17, 12),
            direct_4x_overlay,
        );

        let mut clear_only = crate::DisplayList::new();
        clear_only.clear_color(clear);
        let mut clear_target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context.clone(),
            width,
            height,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create 4x clear-only diagnostic target");
        clear_target
            .render_display_list(&clear_only)
            .expect("render 4x clear-only diagnostic");
        let clear_pixels = clear_target
            .read_pixels()
            .expect("read 4x clear-only diagnostic");
        assert_eq!(
            &clear_pixels[background_offset..background_offset + 4],
            &[clear.r, clear.g, clear.b, clear.a],
            "4x clear-only baseline must preserve the requested opaque background"
        );

        let mut hard_edge_only = crate::DisplayList::new();
        hard_edge_only.clear_color(clear);
        hard_edge_only.fill_rect(
            crate::Rect::new(2, 2, 30, 25),
            crate::Color::rgb(225, 35, 55),
        );
        let mut hard_edge_target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context.clone(),
            width,
            height,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create 4x hard-edge diagnostic target");
        hard_edge_target
            .render_display_list(&hard_edge_only)
            .expect("render 4x hard-edge-only diagnostic");
        let hard_edge_pixels = hard_edge_target
            .read_pixels()
            .expect("read 4x hard-edge-only diagnostic");
        assert_eq!(
            &hard_edge_pixels[background_offset..background_offset + 4],
            &[clear.r, clear.g, clear.b, clear.a],
            "4x hard-edge baseline must preserve the background outside geometry"
        );
        println!("4x diagnostics: clear-only and hard-edge-only background baselines passed");

        // Incremental full-fixture probes identify which ordered stage first
        // changes an untouched background pixel on a physical adapter.
        let mut stage_lists = Vec::new();
        let mut rect_stage = crate::DisplayList::new();
        rect_stage.clear_color(clear);
        rect_stage.fill_rect(
            crate::Rect::new(2, 2, 30, 25),
            crate::Color::rgb(225, 35, 55),
        );
        stage_lists.push(("initial hard-edge rectangle", rect_stage));

        let mut unclipped_path_stage = crate::DisplayList::new();
        unclipped_path_stage.clear_color(clear);
        unclipped_path_stage.fill_rect(
            crate::Rect::new(2, 2, 30, 25),
            crate::Color::rgb(225, 35, 55),
        );
        let mut unclipped_triangle = crate::Path::new();
        unclipped_triangle
            .move_to(crate::Vector::new(8.25, 5.25))
            .line_to(crate::Vector::new(27.25, 7.25))
            .line_to(crate::Vector::new(17.25, 22.25))
            .close();
        unclipped_path_stage
            .fill_path_aa(
                unclipped_triangle,
                crate::Transform2D::IDENTITY,
                crate::Color::rgba(25, 175, 225, 163),
                0.2,
            )
            .expect("record incremental unclipped antialiased fill");
        stage_lists.push(("unclipped AA fill", unclipped_path_stage));

        let mut path_stage = crate::DisplayList::new();
        path_stage.clear_color(clear);
        path_stage.fill_rect(
            crate::Rect::new(2, 2, 30, 25),
            crate::Color::rgb(225, 35, 55),
        );
        path_stage.push_clip(crate::Rect::new(4, 3, 24, 21));
        let mut stage_triangle = crate::Path::new();
        stage_triangle
            .move_to(crate::Vector::new(8.25, 5.25))
            .line_to(crate::Vector::new(27.25, 7.25))
            .line_to(crate::Vector::new(17.25, 22.25))
            .close();
        path_stage
            .fill_path_aa(
                stage_triangle,
                crate::Transform2D::IDENTITY,
                crate::Color::rgba(25, 175, 225, 163),
                0.2,
            )
            .expect("record incremental clipped antialiased fill");
        assert!(path_stage.pop_clip());
        stage_lists.push(("clipped AA fill", path_stage));

        let mut stroke_stage = crate::DisplayList::new();
        stroke_stage.clear_color(clear);
        stroke_stage.fill_rect(
            crate::Rect::new(2, 2, 30, 25),
            crate::Color::rgb(225, 35, 55),
        );
        stroke_stage.push_clip(crate::Rect::new(4, 3, 24, 21));
        let mut stage_triangle = crate::Path::new();
        stage_triangle
            .move_to(crate::Vector::new(8.25, 5.25))
            .line_to(crate::Vector::new(27.25, 7.25))
            .line_to(crate::Vector::new(17.25, 22.25))
            .close();
        stroke_stage
            .fill_path_aa(
                stage_triangle,
                crate::Transform2D::IDENTITY,
                crate::Color::rgba(25, 175, 225, 163),
                0.2,
            )
            .expect("record incremental clipped antialiased fill");
        let mut stage_stroke = crate::Path::new();
        stage_stroke
            .move_to(crate::Vector::new(7.0, 19.5))
            .line_to(crate::Vector::new(27.0, 19.5));
        stroke_stage
            .stroke_path_aa(
                stage_stroke,
                crate::Transform2D::IDENTITY,
                crate::StrokeStyle::new(3.0),
                crate::Color::rgba(35, 210, 105, 119),
                0.2,
            )
            .expect("record incremental clipped antialiased stroke");
        assert!(stroke_stage.pop_clip());
        stage_lists.push(("clipped AA fill plus stroke", stroke_stage));

        for (stage_name, stage_list) in stage_lists {
            let mut stage_target = GpuOffscreenTarget::new_with_context_and_sample_count(
                context.clone(),
                width,
                height,
                GpuAntialiasingMode::Multisample,
                4,
            )
            .expect("create incremental 4x diagnostic target");
            stage_target
                .render_display_list(&stage_list)
                .expect("render incremental 4x diagnostic stage");
            let stage_stats = stage_target.last_display_list_stats();
            println!(
                "4x stage {stage_name}: rectangles={}, triangles={}, hard-edge batches={}, MSAA batches={}, CPU-coverage batches={}",
                stage_stats.rectangle_instances,
                stage_stats.triangles,
                stage_stats.hard_edge_batches,
                stage_stats.gpu_multisample_batches,
                stage_stats.cpu_coverage_batches,
            );
            let stage_pixels = stage_target
                .read_pixels()
                .expect("read incremental 4x diagnostic stage");
            let resolved_background = stage_target
                ._multisample_resolve_texture
                .as_ref()
                .map(|texture| texture_pixel_at(&context, texture, 1, 1));
            let resolved_geometry = stage_target
                ._multisample_resolve_texture
                .as_ref()
                .map(|texture| texture_pixel_at(&context, texture, 17, 12));
            println!(
                "4x stage {stage_name}: authoritative background (1, 1) = {:?}; resolved overlay background = {:?}; resolved overlay geometry (17, 12) = {:?}",
                pixel_rgba_at(&stage_pixels, width, 1, 1),
                resolved_background,
                resolved_geometry,
            );
        }

        target
            .render_display_list(&list)
            .expect("render mixed hard-edge/4x-MSAA display list");
        let stats = target.last_display_list_stats();
        assert!(
            stats.hard_edge_batches >= 2,
            "hard-edge commands must remain ordered around the antialiased run: {stats:?}"
        );
        assert!(
            stats.gpu_multisample_batches > 0,
            "the antialiased path must execute through the native 4x-MSAA pipeline: {stats:?}"
        );
        assert_eq!(
            stats.cpu_coverage_batches, 0,
            "the supported validation fixture must not silently use CPU coverage: {stats:?}"
        );

        let gpu_pixels = target.read_pixels().expect("read 4x-MSAA output");
        fn pixel(pixels: &[u8], width: u32, x: usize, y: usize) -> &[u8] {
            let offset = (y * width as usize + x) * 4;
            &pixels[offset..offset + 4]
        }
        // Keep the hard-edge fixture and the final mixed fixture side by side:
        // a mismatch at (6, 6) must be attributed to rectangle blending or to
        // a later MSAA batch/composite, not guessed from the final image alone.
        let hard_edge_interior = pixel(&hard_edge_pixels, width, 6, 6);
        let cpu_interior = pixel(&cpu_pixels, width, 6, 6);
        let gpu_interior = pixel(&gpu_pixels, width, 6, 6);
        let resolved_overlay_interior = target
            ._multisample_resolve_texture
            .as_ref()
            .map(|texture| texture_pixel_at(&context, texture, 6, 6));
        println!(
            "4x pixel isolation (6, 6): hard-edge-only GPU={hard_edge_interior:?}; CPU reference={cpu_interior:?}; mixed GPU={gpu_interior:?}; resolved MSAA overlay={resolved_overlay_interior:?}"
        );
        // Pixel centers are deliberately away from antialiased boundaries.
        // GPU render targets store premultiplied RGB; the CPU reference stores
        // straight-alpha colors, so compare after applying the same conversion.
        for (x, y) in [(1, 1), (6, 6), (17, 12), (17, 20), (31, 26)] {
            let gpu = pixel(&gpu_pixels, width, x, y);
            let cpu = pixel(&cpu_pixels, width, x, y);
            for channel in 0..3 {
                let expected = ((u16::from(cpu[channel]) * u16::from(cpu[3]) + 127) / 255) as u8;
                assert!(
                    gpu[channel].abs_diff(expected) <= 1,
                    "4x-MSAA pixel ({x}, {y}) channel {channel}: GPU={} CPU-premultiplied={expected}",
                    gpu[channel],
                );
            }
            assert_eq!(
                gpu[3], cpu[3],
                "4x-MSAA alpha mismatch at fully covered pixel ({x}, {y})"
            );
        }
        println!(
            "4x MSAA PASS: backend={}, adapter={}, hard-edge batches={}, MSAA batches={}, CPU-coverage batches={}",
            context.adapter_info.backend,
            context.adapter_info.name,
            stats.hard_edge_batches,
            stats.gpu_multisample_batches,
            stats.cpu_coverage_batches,
        );
    }

    #[test]
    fn mixed_display_list_texture_cache_retains_shared_cpu_asset() {
        let Some(context) = test_context() else {
            return;
        };
        let texture = Arc::new(
            crate::Texture::new(
                2,
                2,
                vec![
                    crate::Color::rgb(231, 17, 29),
                    crate::Color::rgb(19, 223, 41),
                    crate::Color::rgb(37, 53, 239),
                    crate::Color::rgb(211, 197, 23),
                ],
            )
            .expect("create shared texture asset"),
        );
        let mut target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            4,
            4,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create texture-cache target");

        let texture_id = target
            .ensure_texture_cached(Arc::clone(&texture))
            .expect("upload shared texture asset");
        let cached = target
            .texture_cache
            .get(&texture_id)
            .expect("texture must be resident");

        assert!(
            Arc::ptr_eq(&cached.source, &texture),
            "GPU cache recovery source should share the immutable CPU texture allocation"
        );
    }

    #[test]
    fn recreated_target_restores_texture_cache_and_native_msaa_resources() {
        let Some(original_context) = test_context() else {
            return;
        };
        let Some(replacement_context) = test_context() else {
            return;
        };

        let texture = Arc::new(
            crate::Texture::new(
                2,
                2,
                vec![
                    crate::Color::rgb(231, 17, 29),
                    crate::Color::rgb(19, 223, 41),
                    crate::Color::rgb(37, 53, 239),
                    crate::Color::rgb(211, 197, 23),
                ],
            )
            .expect("create retained texture asset"),
        );
        let mut original = GpuOffscreenTarget::new_with_antialiasing(
            &original_context,
            24,
            20,
            GpuAntialiasingMode::Multisample,
        )
        .expect("create original multisample target");
        original
            .ensure_texture_cached(Arc::clone(&texture))
            .expect("upload texture into original target cache");

        // Exercise WGPU's real device-lost callback through a controlled
        // Device::destroy() event. This is deterministic loss injection, not
        // a simulation of an operating-system or physical-driver reset.
        original_context._device.destroy();
        let _ = original_context._device.poll(wgpu::Maintain::Wait);
        assert!(
            original.is_device_lost(),
            "destroying the original device must be reported through its loss callback"
        );
        assert!(
            original_context.device_status().loss_reason.is_some(),
            "the controlled device-loss reason must be retained for diagnostics"
        );
        assert!(
            matches!(original.read_pixels(), Err(GpuRenderError::DeviceLost(_))),
            "a target backed by a destroyed device must reject readback"
        );
        assert!(
            matches!(
                original.read_pixels_region(crate::Rect::new(0, 0, 1, 1)),
                Err(GpuRenderError::DeviceLost(_))
            ),
            "regional readback must reject a destroyed device before allocating output"
        );
        let mut retained_output = vec![0xA5, 0x5A];
        assert!(matches!(
            original.read_pixels_into(&mut retained_output),
            Err(GpuRenderError::DeviceLost(_))
        ));
        assert_eq!(
            retained_output,
            [0xA5, 0x5A],
            "failed readback must leave caller-owned output untouched"
        );

        let mut rejected_list = crate::DisplayList::new();
        rejected_list.clear_color(crate::Color::rgb(101, 103, 107));
        assert!(matches!(
            original.render_display_list(&rejected_list),
            Err(GpuRenderError::DeviceLost(_))
        ));
        assert!(matches!(
            original.resize(32, 28),
            Err(GpuRenderError::DeviceLost(_))
        ));
        assert_eq!(
            (original.width, original.height),
            (24, 20),
            "failed resize must not mutate target dimensions"
        );

        let mut recreated = original
            .recreate(&replacement_context)
            .expect("recreate target on replacement GPU context after device loss");
        assert_eq!(recreated.width, 24);
        assert_eq!(recreated.height, 20);
        let recreated_sample_count = recreated.antialiasing_sample_count();
        assert_eq!(
            recreated._multisample_texture.is_some(),
            recreated_sample_count > 1
        );
        assert_eq!(
            recreated._multisample_resolve_texture.is_some(),
            recreated_sample_count > 1
        );
        assert_eq!(recreated.texture_cache.len(), 1);
        let restored = recreated
            .texture_cache
            .get(&texture.gpu_cache_id())
            .expect("resident texture must be restored");
        assert!(
            Arc::ptr_eq(&restored.source, &texture),
            "recreation must retain the immutable CPU-side texture asset"
        );

        let mut list = crate::DisplayList::new();
        list.clear_color(crate::Color::rgb(7, 11, 17));
        list.draw_shared_texture(
            Arc::clone(&texture),
            crate::Rect::new(1, 1, 8, 8),
            crate::TextureFilter::Nearest,
        );
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(5.5, 3.5))
            .line_to(crate::Vector::new(21.5, 5.5))
            .line_to(crate::Vector::new(13.5, 18.5))
            .close();
        list.fill_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::Color::rgba(223, 71, 149, 181),
            0.25,
        )
        .expect("record AA geometry for recreated target");

        recreated
            .render_display_list(&list)
            .expect("render texture and native-AA geometry after recreation");
        let stats = recreated.last_display_list_stats();
        if recreated.antialiasing_sample_count() > 1 {
            assert!(stats.gpu_multisample_batches > 0);
        } else {
            assert_eq!(stats.gpu_multisample_batches, 0);
        }
        let restored_texture_pixel = recreated
            .read_pixels_region(crate::Rect::new(2, 2, 1, 1))
            .expect("read restored texture interior pixel");
        assert_eq!(
            restored_texture_pixel,
            [231, 17, 29, 255],
            "recreated target must render the restored texture cache, not merely retain its CPU asset"
        );
        let preserved_clear_pixel = recreated
            .read_pixels_region(crate::Rect::new(22, 2, 1, 1))
            .expect("read untouched clear-color pixel after recreation");
        assert_eq!(
            preserved_clear_pixel,
            [7, 11, 17, 255],
            "recreated target must preserve the frame clear color outside restored draws"
        );
        assert_eq!(
            recreated
                .read_pixels()
                .expect("read recreated target")
                .len(),
            24 * 20 * 4
        );
    }

    #[test]
    fn compute_pipeline_dispatches_and_reads_back_non_multiple_workgroup_length() {
        let Some(context) = test_context() else {
            return;
        };
        let shader = r#"
struct Params { value: u32, len: u32, };
@group(0) @binding(0) var<storage, read_write> data: array<u32>;
@group(0) @binding(1) var<uniform> params: Params;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.len) { return; }
    data[id.x] = data[id.x] + params.value;
}
"#;
        let pipeline = block_on(GpuComputePipeline::new(
            &context,
            "compute test",
            shader,
            "main",
        ))
        .expect("valid WGSL compute pipeline");
        assert!(matches!(
            block_on(GpuComputePipeline::new(
                &context,
                "invalid compute test",
                "@compute fn main( {",
                "main"
            )),
            Err(GpuComputeError::ShaderValidation(_))
        ));
        assert!(matches!(
            GpuComputeBuffer::from_u32(&context, &[]),
            Err(GpuComputeError::EmptyBuffer)
        ));
        let input: Vec<u32> = (0..257).collect();
        let buffer = GpuComputeBuffer::from_u32(&context, &input).expect("create storage buffer");
        assert_eq!(buffer.len(), 257);
        assert_eq!(buffer.byte_size(), 257 * 4);
        buffer
            .write_u32(&context, 10, &[1000, 1001])
            .expect("update existing GPU buffer range");
        buffer
            .write_u32(&context, 257, &[])
            .expect("empty updates are no-ops");
        assert!(matches!(
            buffer.write_u32(&context, 256, &[1, 2]),
            Err(GpuComputeError::InvalidBufferRange)
        ));
        assert!(matches!(
            pipeline.dispatch(&context, &buffer, 9, [0, 1, 1]),
            Err(GpuComputeError::InvalidWorkgroups)
        ));
        assert!(matches!(
            pipeline.dispatch_1d(&context, &buffer, 9, 0),
            Err(GpuComputeError::InvalidWorkgroups)
        ));
        pipeline
            .dispatch_1d(&context, &buffer, 9, 64)
            .expect("dispatch compute work with automatically rounded workgroups");
        pipeline
            .dispatch_1d(&context, &buffer, 1, 64)
            .expect("reuse pipeline for second dispatch");
        assert!(
            pipeline.release_cached_bind_group(),
            "release retained compute resource bindings"
        );
        assert!(
            !pipeline.release_cached_bind_group(),
            "cache release is idempotent"
        );
        pipeline
            .dispatch_1d(&context, &buffer, 0, 64)
            .expect("rebuild cached bindings after release");
        let output = buffer.read_u32(&context).expect("read compute result");
        let mut reused_output = Vec::with_capacity(257);
        let output_capacity = reused_output.capacity();
        buffer
            .read_u32_into(&context, &mut reused_output)
            .expect("reuse CPU readback output");
        assert_eq!(reused_output, output);
        assert_eq!(reused_output.capacity(), output_capacity);
        buffer
            .read_u32_into(&context, &mut reused_output)
            .expect("reuse staging and output a second time");
        assert_eq!(reused_output, output);
        assert_eq!(reused_output.capacity(), output_capacity);
        let mut updated_input = input.clone();
        updated_input[10] = 1000;
        updated_input[11] = 1001;
        let expected: Vec<u32> = updated_input.iter().map(|value| *value + 10).collect();
        assert_eq!(output, expected);
    }

    #[test]
    fn device_status_records_loss_reason_and_remains_observable() {
        let status = Arc::new(Mutex::new(GpuDeviceStatus::default()));
        assert!(!status.lock().expect("lock status").is_lost);

        {
            let mut state = status.lock().expect("lock status");
            state.is_lost = true;
            state.loss_reason = Some("Unknown: simulated driver reset".to_owned());
        }

        {
            let mut state = status.lock().expect("lock status");
            state.last_uncaptured_error = Some("validation: invalid bind group".to_owned());
        }
        let snapshot = status.lock().expect("lock status").clone();
        assert_eq!(
            snapshot.last_uncaptured_error.as_deref(),
            Some("validation: invalid bind group")
        );
        assert!(snapshot.is_lost);
        assert_eq!(
            snapshot.loss_reason.as_deref(),
            Some("Unknown: simulated driver reset")
        );
        assert_eq!(
            gpu_device_loss_reason(&snapshot).as_deref(),
            Some("Unknown: simulated driver reset")
        );
        assert_eq!(
            GpuRenderError::DeviceLost("simulated driver reset".to_owned()).to_string(),
            "GPU device was lost; recreate the GPU context and its resources: simulated driver reset"
        );
        assert_eq!(
            GpuComputeError::DeviceLost("simulated driver reset".to_owned()).to_string(),
            "GPU device was lost; recreate the GPU context and its resources: simulated driver reset"
        );
        assert_eq!(
            gpu_device_loss_reason(&GpuDeviceStatus {
                is_lost: true,
                ..GpuDeviceStatus::default()
            })
            .as_deref(),
            Some("the GPU device was lost")
        );

        let status = Mutex::new(snapshot);
        assert_eq!(
            take_uncaptured_error(&status).as_deref(),
            Some("validation: invalid bind group")
        );
        assert_eq!(take_uncaptured_error(&status), None);
        let remaining = status.lock().expect("lock status after taking error");
        assert!(remaining.is_lost);
        assert_eq!(
            remaining.loss_reason.as_deref(),
            Some("Unknown: simulated driver reset")
        );
        assert_eq!(remaining.last_uncaptured_error, None);
    }

    #[test]
    fn compute_resources_reject_a_different_gpu_context() {
        let Some(context) = test_context() else {
            return;
        };
        let Some(other_context) = test_context() else {
            return;
        };
        let shader = r#"
struct Params { value: u32, len: u32, };
@group(0) @binding(0) var<storage, read_write> data: array<u32>;
@group(0) @binding(1) var<uniform> params: Params;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.len) { return; }
    data[id.x] += params.value;
}
"#;
        let pipeline = block_on(GpuComputePipeline::new(
            &context,
            "context ownership test",
            shader,
            "main",
        ))
        .expect("create pipeline");
        let buffer = GpuComputeBuffer::from_u32(&context, &[1, 2, 3, 4])
            .expect("create context-owned buffer");
        let other_buffer = GpuComputeBuffer::from_u32(&other_context, &[0, 0, 0, 0])
            .expect("create buffer on second context");

        assert!(matches!(
            buffer.write_u32(&other_context, 0, &[9]),
            Err(GpuComputeError::ContextMismatch)
        ));
        assert!(matches!(
            buffer.read_u32(&other_context),
            Err(GpuComputeError::ContextMismatch)
        ));
        assert!(matches!(
            other_buffer.copy_u32_from(&context, &buffer, 0, 0, 1),
            Err(GpuComputeError::ContextMismatch)
        ));
        assert!(matches!(
            pipeline.dispatch(&other_context, &buffer, 1, [1, 1, 1]),
            Err(GpuComputeError::ContextMismatch)
        ));
    }

    #[test]
    fn compute_pipeline_supports_read_only_inputs_and_read_write_outputs() {
        let Some(context) = test_context() else {
            return;
        };
        let shader = r#"
struct Params { addend: u32, len: u32, };
@group(0) @binding(0) var<storage, read> source: array<u32>;
@group(0) @binding(1) var<storage, read_write> destination: array<u32>;
@group(0) @binding(2) var<uniform> params: Params;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.len) { return; }
    destination[id.x] = source[id.x] + params.addend;
}
"#;
        assert!(matches!(
            block_on(GpuComputePipeline::new_with_storage_access(
                &context,
                "empty storage access layout",
                shader,
                "main",
                &[],
                8,
            )),
            Err(GpuComputeError::InvalidBindingLayout)
        ));
        let writable_shader = shader.replace("var<storage, read>", "var<storage, read_write>");
        assert!(matches!(
            block_on(GpuComputePipeline::new_with_storage_access(
                &context,
                "read-only layout mismatch",
                &writable_shader,
                "main",
                &[GpuStorageAccess::ReadOnly, GpuStorageAccess::ReadWrite],
                8,
            )),
            Err(GpuComputeError::ShaderValidation(_))
        ));
        let pipeline = block_on(GpuComputePipeline::new_with_storage_access(
            &context,
            "read-only input compute pipeline",
            shader,
            "main",
            &[GpuStorageAccess::ReadOnly, GpuStorageAccess::ReadWrite],
            8,
        ))
        .expect("compile read-only/read-write storage pipeline");
        assert_eq!(
            pipeline.storage_access(),
            &[GpuStorageAccess::ReadOnly, GpuStorageAccess::ReadWrite]
        );

        let input: Vec<u32> = (0..257).map(|value| value * 3).collect();
        let source = GpuComputeBuffer::from_u32(&context, &input).expect("create read-only input");
        let destination = GpuComputeBuffer::from_u32(&context, &[0; 257]).expect("create output");
        let mut parameters = [0_u8; 8];
        parameters[..4].copy_from_slice(&11_u32.to_le_bytes());
        parameters[4..].copy_from_slice(&(input.len() as u32).to_le_bytes());

        pipeline
            .dispatch_buffers(&context, &[&source, &destination], &parameters, [5, 1, 1])
            .expect("dispatch read-only input into writable output");

        let output = destination.read_u32(&context).expect("read output");
        let expected: Vec<u32> = input.iter().map(|value| value + 11).collect();
        assert_eq!(output, expected);
        assert_eq!(
            source.read_u32(&context).expect("read unchanged input"),
            input
        );
    }

    #[test]
    fn compute_pipeline_uses_gpu_generated_indirect_dispatch_arguments() {
        let Some(context) = test_context() else {
            return;
        };

        let argument_writer = r#"
struct Params { x: u32, y: u32, z: u32, _padding: u32, };
@group(0) @binding(0) var<storage, read_write> arguments: array<u32>;
@group(0) @binding(1) var<uniform> params: Params;
@compute @workgroup_size(1)
fn main() {
    arguments[0] = params.x;
    arguments[1] = params.y;
    arguments[2] = params.z;
}
"#;
        let input: Vec<u32> = (0..257).collect();
        let source = GpuComputeBuffer::from_u32(&context, &input).expect("create source");
        let destination =
            GpuComputeBuffer::from_u32(&context, &[0; 257]).expect("create destination");
        let arguments =
            GpuComputeBuffer::from_u32(&context, &[0, 0, 0]).expect("create indirect arguments");

        // Use a dedicated pipeline whose 16-byte uniform layout carries x/y/z.
        let writer = block_on(GpuComputePipeline::new_with_storage_bindings(
            &context,
            "indirect dispatch argument writer with dimensions",
            argument_writer,
            "main",
            1,
            16,
        ))
        .expect("compile parameterized indirect argument writer");
        let mut dimensions = [0_u8; 16];
        dimensions[0..4].copy_from_slice(&5_u32.to_le_bytes());
        dimensions[4..8].copy_from_slice(&1_u32.to_le_bytes());
        dimensions[8..12].copy_from_slice(&1_u32.to_le_bytes());
        writer
            .dispatch_buffers(&context, &[&arguments], &dimensions, [1, 1, 1])
            .expect("write dispatch dimensions on the GPU");

        let consumer_shader = r#"
struct Params { addend: u32, len: u32, };
@group(0) @binding(0) var<storage, read_write> source: array<u32>;
@group(0) @binding(1) var<storage, read_write> destination: array<u32>;
@group(0) @binding(2) var<uniform> params: Params;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.len) { return; }
    destination[id.x] = source[id.x] + params.addend;
}
"#;
        let consumer = block_on(GpuComputePipeline::new_with_storage_bindings(
            &context,
            "indirect compute consumer",
            consumer_shader,
            "main",
            2,
            8,
        ))
        .expect("compile indirect compute consumer");
        let mut consumer_parameters = [0_u8; 8];
        consumer_parameters[..4].copy_from_slice(&23_u32.to_le_bytes());
        consumer_parameters[4..].copy_from_slice(&(input.len() as u32).to_le_bytes());

        assert!(matches!(
            consumer.dispatch_buffers_indirect(
                &context,
                &[&arguments, &destination],
                &consumer_parameters,
                &arguments,
                0,
            ),
            Err(GpuComputeError::InvalidBindingLayout)
        ));
        assert!(matches!(
            consumer.dispatch_buffers_indirect(
                &context,
                &[&source, &destination],
                &consumer_parameters,
                &arguments,
                2,
            ),
            Err(GpuComputeError::InvalidIndirectDispatchRange)
        ));
        assert!(matches!(
            consumer.dispatch_buffers_indirect(
                &context,
                &[&source, &destination],
                &consumer_parameters,
                &arguments,
                4,
            ),
            Err(GpuComputeError::InvalidIndirectDispatchRange)
        ));
        consumer
            .dispatch_buffers_indirect(
                &context,
                &[&source, &destination],
                &consumer_parameters,
                &arguments,
                0,
            )
            .expect("dispatch using GPU-generated workgroup dimensions");

        let output = destination
            .read_u32(&context)
            .expect("read indirect dispatch output");
        let expected: Vec<u32> = input.iter().map(|value| value + 23).collect();
        assert_eq!(output, expected);
    }

    #[test]
    fn compute_pipeline_supports_multiple_storage_buffers_and_custom_parameters() {
        let Some(context) = test_context() else {
            return;
        };
        let shader = r#"
struct Params { addend: u32, len: u32, };
@group(0) @binding(0) var<storage, read_write> source: array<u32>;
@group(0) @binding(1) var<storage, read_write> destination: array<u32>;
@group(0) @binding(2) var<uniform> params: Params;
@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.len) { return; }
    destination[id.x] = source[id.x] + params.addend;
}
"#;
        let pipeline = block_on(GpuComputePipeline::new_with_storage_bindings(
            &context,
            "multi-buffer compute test",
            shader,
            "main",
            2,
            8,
        ))
        .expect("valid multi-buffer WGSL compute pipeline");
        let input: Vec<u32> = (0..257).collect();
        let source = GpuComputeBuffer::from_u32(&context, &input).expect("create source buffer");
        let destination =
            GpuComputeBuffer::from_u32(&context, &[0; 257]).expect("create destination buffer");
        let copied = GpuComputeBuffer::from_u32(&context, &[u32::MAX; 257])
            .expect("create copy destination");
        copied
            .copy_u32_from(&context, &source, 10, 20, 32)
            .expect("copy GPU-resident buffer range");
        copied
            .copy_u32_from(&context, &source, 257, 257, 0)
            .expect("zero-length copy is a no-op");
        assert!(matches!(
            copied.copy_u32_from(&context, &source, 250, 20, 32),
            Err(GpuComputeError::InvalidBufferRange)
        ));
        assert!(matches!(
            copied.copy_u32_from(&context, &copied, 0, 8, 8),
            Err(GpuComputeError::InvalidBufferRange)
        ));
        assert_eq!(
            &copied.read_u32(&context).expect("read copied range")[20..52],
            &input[10..42]
        );
        assert_eq!(
            copied
                .read_u32_range(&context, 20, 32)
                .expect("read only copied range"),
            input[10..42]
        );
        let mut partial = vec![u32::MAX; 8];
        copied
            .read_u32_range_into(&context, 20, 4, &mut partial)
            .expect("reuse output for partial range readback");
        assert_eq!(partial, input[10..14]);
        assert!(matches!(
            copied.read_u32_range(&context, 257, 1),
            Err(GpuComputeError::InvalidBufferRange)
        ));
        assert!(matches!(
            copied.read_u32_range(&context, u32::MAX, 2),
            Err(GpuComputeError::InvalidBufferRange)
        ));
        copied
            .read_u32_range_into(&context, 257, 0, &mut partial)
            .expect("empty range at end is valid");
        assert!(partial.is_empty());
        let mut parameters = [0_u8; 8];
        parameters[..4].copy_from_slice(&17_u32.to_le_bytes());
        parameters[4..].copy_from_slice(&257_u32.to_le_bytes());

        assert!(matches!(
            pipeline.dispatch_buffers(&context, &[&source], &parameters, [5, 1, 1]),
            Err(GpuComputeError::InvalidBindingLayout)
        ));
        assert!(matches!(
            pipeline.dispatch_buffers(
                &context,
                &[&source, &destination],
                &parameters[..4],
                [5, 1, 1]
            ),
            Err(GpuComputeError::InvalidParameterSize)
        ));
        pipeline
            .dispatch_buffers(&context, &[&source, &destination], &parameters, [5, 1, 1])
            .expect("dispatch multi-buffer compute work");
        let output = destination
            .read_u32(&context)
            .expect("read destination buffer");
        let expected: Vec<u32> = input.iter().map(|value| value + 17).collect();
        assert_eq!(output, expected);
    }

    #[test]
    fn solid_triangle_rendering_matches_cpu_pixel_coverage() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 31;
        let height = 23;
        let clear = crate::Color::rgb(7, 11, 13);
        let cases = [
            (
                [
                    crate::Point::new(2, 2),
                    crate::Point::new(18, 3),
                    crate::Point::new(7, 17),
                ],
                crate::Color::rgb(231, 47, 31),
            ),
            (
                [
                    crate::Point::new(13, 7),
                    crate::Point::new(30, 5),
                    crate::Point::new(26, 21),
                ],
                crate::Color::rgb(23, 109, 227),
            ),
            (
                [
                    crate::Point::new(-4, 11),
                    crate::Point::new(8, 20),
                    crate::Point::new(3, 28),
                ],
                crate::Color::rgb(31, 197, 83),
            ),
            (
                [
                    crate::Point::new(21, 2),
                    crate::Point::new(21, 2),
                    crate::Point::new(28, 12),
                ],
                crate::Color::rgb(211, 191, 17),
            ),
        ];

        let gpu_triangles: Vec<_> = cases
            .iter()
            .map(|(points, color)| {
                super::GpuTriangle::new(
                    points.map(|point| crate::Vector::new(point.x as f32, point.y as f32)),
                    super::GpuColor::from(*color),
                )
            })
            .collect();

        let mut gpu_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create triangle parity GPU target");
        gpu_target
            .render_triangles(&gpu_triangles, super::GpuColor::from(clear))
            .expect("render triangle parity batch");
        let gpu_pixels = gpu_target
            .read_pixels()
            .expect("read triangle parity GPU pixels");

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU reference");
        for (points, color) in cases {
            crate::rasterizer::fill_triangle(
                &mut cpu_target,
                points[0],
                points[1],
                points[2],
                color,
            );
        }
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        assert_eq!(
            gpu_pixels, cpu_pixels,
            "solid GPU triangles must match CPU pixel-center coverage, including clipping and degenerate geometry"
        );
    }

    #[test]
    fn mixed_display_list_primitives_match_cpu_pixel_output() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 37;
        let height = 29;
        let clear = crate::Color::rgb(9, 13, 17);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.fill_rect(
            crate::Rect::new(1, 1, 11, 7),
            crate::Color::rgb(221, 43, 29),
        );
        list.fill_triangle(
            crate::Point::new(5, 5),
            crate::Point::new(20, 3),
            crate::Point::new(12, 16),
            crate::Color::rgb(27, 113, 219),
        )
        .expect("record triangle");
        list.line(
            crate::Point::new(0, 20),
            crate::Point::new(35, 25),
            crate::Color::rgb(43, 207, 91),
        );
        list.fill_ellipse(
            crate::Point::new(26, 8),
            6,
            4,
            crate::Color::rgb(229, 181, 31),
        )
        .expect("record ellipse");
        list.fill_rounded_rect(
            crate::Rect::new(4, 17, 15, 10),
            3,
            crate::Color::rgb(191, 61, 173),
        )
        .expect("record rounded rectangle");
        list.stroke_rect(
            crate::Rect::new(22, 16, 12, 10),
            crate::Color::rgb(239, 239, 239),
        );

        let clip = crate::Rect::new(8, 2, 24, 23);
        list.push_clip(clip);
        list.fill_ellipse(
            crate::Point::new(20, 14),
            11,
            8,
            crate::Color::rgb(37, 191, 211),
        )
        .expect("record clipped ellipse");
        assert!(list.pop_clip());

        let mut gpu_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create mixed-primitive GPU target");
        gpu_target
            .render_display_list(&list)
            .expect("render mixed GPU display list");
        let gpu_pixels = gpu_target
            .read_pixels()
            .expect("read mixed GPU display-list pixels");

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        assert_eq!(
            gpu_pixels, cpu_pixels,
            "mixed opaque GPU display-list primitives must preserve CPU output, ordering and clipping"
        );
    }

    #[test]
    fn adapter_supported_msaa_counts_create_attachments_and_match_target_selection() {
        let Some(context) = test_context() else {
            return;
        };

        use wgpu::TextureFormatFeatureFlags as Flags;

        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        let resolve = Flags::MULTISAMPLE_RESOLVE;
        let mut supported_counts = Vec::new();

        // Exercise real device texture creation for the currently enabled
        // native sample count; 2x remains gated until cross-backend parity passes.
        if flags.contains(Flags::MULTISAMPLE_X4 | resolve) {
            let sample_count = 4;
            let attachment = super::create_multisample_attachment(&context, 16, 12, sample_count);
            assert!(
                attachment.is_some(),
                "adapter advertised {sample_count}x MSAA but attachment creation failed"
            );
            supported_counts.push(sample_count);
        }

        let expected_count = supported_counts.first().copied().unwrap_or(1);
        assert_eq!(
            super::select_msaa_sample_count(flags),
            expected_count,
            "sample-count selection must prefer the highest supported resolvable count"
        );

        let multisample_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            16,
            12,
            GpuAntialiasingMode::Multisample,
        )
        .expect("create adapter-selected multisample target");
        assert_eq!(
            multisample_target.antialiasing_sample_count(),
            expected_count,
            "target pipelines and attachments must use the selected sample count"
        );

        let cpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            16,
            12,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create CPU-coverage target");
        assert_eq!(
            cpu_target.antialiasing_sample_count(),
            1,
            "CPU coverage must never allocate a multisample attachment"
        );
    }

    #[test]
    fn forced_adapter_supported_sample_counts_execute_full_display_list_renderer() {
        let Some(context) = test_context() else {
            return;
        };

        use wgpu::TextureFormatFeatureFlags as Flags;

        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        let mut sample_counts = vec![1];
        if flags.contains(Flags::MULTISAMPLE_X4 | Flags::MULTISAMPLE_RESOLVE) {
            sample_counts.push(4);
        }

        for sample_count in sample_counts {
            let mode = if sample_count == 1 {
                GpuAntialiasingMode::CpuCoverage
            } else {
                GpuAntialiasingMode::Multisample
            };
            let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
                context.clone(),
                32,
                24,
                mode,
                sample_count,
            )
            .expect("create forced-sample-count GPU target");
            assert_eq!(target.antialiasing_sample_count(), sample_count);

            let mut list = crate::DisplayList::new();
            list.clear_color(crate::Color::rgb(11, 17, 23));
            list.fill_rect(
                crate::Rect::new(2, 2, 10, 8),
                crate::Color::rgb(220, 40, 30),
            );
            let mut path = crate::Path::new();
            path.move_to(crate::Vector::new(12.25, 3.5))
                .line_to(crate::Vector::new(29.0, 5.25))
                .line_to(crate::Vector::new(20.5, 21.0))
                .close();
            list.fill_path_aa(
                path,
                crate::Transform2D::IDENTITY,
                crate::Color::rgba(30, 190, 230, 211),
                0.25,
            )
            .expect("record AA path for forced sample count");

            let mut cpu_reference = crate::Framebuffer::new(32, 24, crate::Color::rgb(11, 17, 23))
                .expect("create CPU reference framebuffer");
            crate::DisplayListRenderer::new().replay(&list, &mut cpu_reference);
            let cpu_pixels: Vec<u8> = cpu_reference
                .pixels()
                .iter()
                .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
                .collect();

            target
                .render_display_list(&list)
                .expect("execute full renderer at forced sample count");
            let stats = target.last_display_list_stats();
            assert!(
                stats.hard_edge_batches > 0,
                "hard-edge batch missing at {sample_count}x"
            );
            if sample_count > 1 {
                assert!(
                    stats.gpu_multisample_batches > 0,
                    "native MSAA run missing at {sample_count}x"
                );
                assert_eq!(
                    stats.cpu_coverage_batches, 0,
                    "supported native path unexpectedly fell back to CPU coverage at {sample_count}x"
                );
            } else {
                assert!(
                    stats.cpu_coverage_batches > 0,
                    "1x mode must execute the CPU-coverage fallback"
                );
                assert_eq!(stats.gpu_multisample_batches, 0);
            }

            let pixels = target
                .read_pixels()
                .expect("read forced-sample-count output");
            assert_eq!(pixels.len(), 32 * 24 * 4);
            let pixel_at = |x: usize, y: usize| {
                let offset = (y * 32 + x) * 4;
                &pixels[offset..offset + 4]
            };
            assert_eq!(
                pixel_at(4, 4),
                &[220, 40, 30, 255],
                "hard-edge rectangle changed at {sample_count}x"
            );
            assert_eq!(
                pixel_at(0, 0),
                &[11, 17, 23, 255],
                "clear color changed outside geometry at {sample_count}x"
            );
            fn distance_to_segment(point: (f32, f32), start: (f32, f32), end: (f32, f32)) -> f32 {
                let segment = (end.0 - start.0, end.1 - start.1);
                let relative = (point.0 - start.0, point.1 - start.1);
                let length_squared = segment.0 * segment.0 + segment.1 * segment.1;
                let projection = ((relative.0 * segment.0 + relative.1 * segment.1)
                    / length_squared)
                    .clamp(0.0, 1.0);
                let nearest = (
                    start.0 + projection * segment.0,
                    start.1 + projection * segment.1,
                );
                (point.0 - nearest.0).hypot(point.1 - nearest.1)
            }

            let triangle = [(12.25, 3.5), (29.0, 5.25), (20.5, 21.0)];
            let mut compared_pixels = 0_usize;
            for y in 0..24_usize {
                for x in 0..32_usize {
                    let center = (x as f32 + 0.5, y as f32 + 0.5);
                    let boundary_distance = distance_to_segment(center, triangle[0], triangle[1])
                        .min(distance_to_segment(center, triangle[1], triangle[2]))
                        .min(distance_to_segment(center, triangle[2], triangle[0]));
                    if boundary_distance < 1.25 {
                        continue;
                    }
                    let offset = (y * 32 + x) * 4;
                    super::tests::assert_premultiplied_rgba_matches_cpu(
                        pixel_at(x, y),
                        &cpu_pixels[offset..offset + 4],
                        &format!("forced {sample_count}x CPU/GPU interior pixel ({x}, {y})"),
                    );
                    compared_pixels += 1;
                }
            }
            assert!(
                compared_pixels > (32 * 24) / 2,
                "CPU/GPU parity mask must cover most of the target at {sample_count}x; got {compared_pixels} pixels"
            );
        }
    }

    #[test]
    fn multisample_texture_draws_preserve_prior_target_content() {
        let Some(context) = test_context() else {
            return;
        };

        use wgpu::TextureFormatFeatureFlags as Flags;
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !flags.contains(Flags::MULTISAMPLE_X4 | Flags::MULTISAMPLE_RESOLVE) {
            return;
        }

        let texture = crate::Texture::new(1, 1, vec![crate::Color::rgba(220, 40, 60, 128)])
            .expect("create translucent texture fixture");
        let background = crate::Color::rgb(10, 20, 30);
        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            8,
            8,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create four-sample texture target");
        target
            .clear(super::GpuColor::from(background))
            .expect("clear four-sample texture target");

        target
            .render_texture_region(
                &texture,
                crate::Rect::new(0, 0, 1, 1),
                super::GpuRect::new(2.0, 2.0, 2.0, 2.0),
                crate::texture::TextureFilter::Nearest,
                None,
            )
            .expect("draw texture over existing four-sample target content");

        let first = target.read_pixels().expect("read first texture overlay");
        let first_offset = (2 * 8 + 2) * 4;
        let untouched_offset = 0;
        for (actual, expected) in first[first_offset..first_offset + 4]
            .iter()
            .zip([115_u8, 30, 45, 255])
        {
            assert!(
                actual.abs_diff(expected) <= 1,
                "texture overlay must source-over blend at the destination: {:?}",
                &first[first_offset..first_offset + 4]
            );
        }
        assert_eq!(
            &first[untouched_offset..untouched_offset + 4],
            &[10, 20, 30, 255],
            "texture overlay must preserve untouched target pixels"
        );

        target
            .render_texture_regions_f32(
                &texture,
                &[(0.0, 0.0, 1.0, 1.0, super::GpuRect::new(5.0, 2.0, 2.0, 2.0))],
                crate::texture::TextureFilter::Nearest,
                None,
            )
            .expect("draw batched texture region over existing target content");
        let batched = target.read_pixels().expect("read batched texture overlay");
        assert_eq!(
            &batched[first_offset..first_offset + 4],
            &[115, 30, 45, 255],
            "batched texture overlay must preserve prior draws"
        );
        let second_offset = (2 * 8 + 5) * 4;
        for (actual, expected) in batched[second_offset..second_offset + 4]
            .iter()
            .zip([115_u8, 30, 45, 255])
        {
            assert!(
                actual.abs_diff(expected) <= 1,
                "batched texture region must be composited at its destination"
            );
        }
    }

    #[test]
    fn multisample_interleaved_translucent_textures_and_gradients_match_cpu_reference() {
        let Some(context) = test_context() else {
            return;
        };

        let format_flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        let sample_counts: Vec<u32> = [(4, wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4)]
            .into_iter()
            .filter_map(|(count, feature)| {
                format_flags
                    .contains(feature | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE)
                    .then_some(count)
            })
            .collect();
        if sample_counts.is_empty() {
            // The forced 1x test covers the adapter capability fallback. This
            // regression specifically verifies native-MSAA run interleaving.
            return;
        }

        let texture = crate::Texture::new(
            2,
            2,
            vec![
                crate::Color::rgba(235, 45, 65, 151),
                crate::Color::rgba(30, 190, 225, 203),
                crate::Color::rgba(220, 175, 35, 177),
                crate::Color::rgba(70, 210, 115, 129),
            ],
        )
        .expect("create translucent test texture");
        let gradient = crate::Gradient::new(vec![
            crate::GradientStop {
                position: 0.0,
                color: crate::Color::rgba(235, 55, 95, 183),
            },
            crate::GradientStop {
                position: 0.48,
                color: crate::Color::rgba(45, 190, 225, 147),
            },
            crate::GradientStop {
                position: 1.0,
                color: crate::Color::rgba(225, 195, 45, 201),
            },
        ])
        .expect("create translucent test gradient");

        // Texture rectangles use even sizes on purpose: with an odd size, a
        // pixel centre lands exactly on the boundary between two texels of the
        // 2x2 texture, and nearest-neighbour tie-breaking there is
        // implementation-defined (llvmpipe and NVIDIA pick different texels).
        let mut list = crate::DisplayList::new();
        list.clear_color(crate::Color::rgb(13, 19, 27));
        // Hard-edge gradient and texture runs before native MSAA.
        list.fill_linear_gradient(
            crate::Rect::new(1, 1, 44, 35),
            crate::Vector::new(1.0, 1.0),
            crate::Vector::new(45.0, 32.0),
            gradient.clone(),
        );
        list.draw_shared_texture(
            Arc::new(texture.clone()),
            crate::Rect::new(3, 5, 24, 24),
            crate::TextureFilter::Nearest,
        );

        let triangle = [(10.25, 4.5), (42.0, 10.25), (27.5, 36.0)];
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(triangle[0].0, triangle[0].1))
            .line_to(crate::Vector::new(triangle[1].0, triangle[1].1))
            .line_to(crate::Vector::new(triangle[2].0, triangle[2].1))
            .close();
        list.fill_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::Color::rgba(35, 115, 235, 169),
            0.25,
        )
        .expect("record native-MSAA path");

        // Texture and gradient runs after resolve must composite over the
        // accumulated image, not be reordered before or absorbed into MSAA.
        list.draw_shared_texture(
            Arc::new(texture),
            crate::Rect::new(24, 17, 22, 20),
            crate::TextureFilter::Nearest,
        );
        list.fill_linear_gradient(
            crate::Rect::new(14, 23, 31, 14),
            crate::Vector::new(14.0, 23.0),
            crate::Vector::new(45.0, 37.0),
            gradient,
        );

        let mut cpu_reference = crate::Framebuffer::new(48, 40, crate::Color::rgb(13, 19, 27))
            .expect("create CPU reference framebuffer");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_reference);
        let cpu_pixels: Vec<u8> = cpu_reference
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        fn distance_to_segment(point: (f32, f32), start: (f32, f32), end: (f32, f32)) -> f32 {
            let segment = (end.0 - start.0, end.1 - start.1);
            let relative = (point.0 - start.0, point.1 - start.1);
            let length_squared = segment.0 * segment.0 + segment.1 * segment.1;
            let projection = ((relative.0 * segment.0 + relative.1 * segment.1) / length_squared)
                .clamp(0.0, 1.0);
            let nearest = (
                start.0 + projection * segment.0,
                start.1 + projection * segment.1,
            );
            (point.0 - nearest.0).hypot(point.1 - nearest.1)
        }

        for sample_count in sample_counts {
            let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
                context.clone(),
                48,
                40,
                GpuAntialiasingMode::Multisample,
                sample_count,
            )
            .expect("create mixed-resource target at supported sample count");
            assert_eq!(target.antialiasing_sample_count(), sample_count);
            target
                .render_display_list(&list)
                .expect("render interleaved texture/gradient/MSAA display list");
            let stats = target.last_display_list_stats();
            assert!(
                stats.gpu_multisample_batches > 0,
                "the antialiased path must execute through a native {sample_count}x MSAA run"
            );
            assert!(
                stats.hard_edge_batches >= 4,
                "textures and gradients on both sides of {sample_count}x MSAA must remain hard-edge batches"
            );

            let gpu_pixels = target
                .read_pixels()
                .expect("read mixed-resource MSAA output");
            assert_eq!(gpu_pixels.len(), cpu_pixels.len());

            let mut compared_pixels = 0_usize;
            for y in 0..40_usize {
                for x in 0..48_usize {
                    let center = (x as f32 + 0.5, y as f32 + 0.5);
                    let boundary_distance = distance_to_segment(center, triangle[0], triangle[1])
                        .min(distance_to_segment(center, triangle[1], triangle[2]))
                        .min(distance_to_segment(center, triangle[2], triangle[0]));
                    if boundary_distance < 1.25 {
                        continue;
                    }
                    let offset = (y * 48 + x) * 4;
                    super::tests::assert_premultiplied_rgba_matches_cpu(
                        &gpu_pixels[offset..offset + 4],
                        &cpu_pixels[offset..offset + 4],
                        &format!("interleaved translucent resources at {sample_count}x ({x}, {y})"),
                    );
                    compared_pixels += 1;
                }
            }
            assert!(
                compared_pixels > (48 * 40) / 2,
                "mixed-resource parity at {sample_count}x must cover most of the target; got {compared_pixels} pixels"
            );
        }
    }

    #[test]
    fn analytic_capsule_msaa_matches_cpu_for_fully_covered_and_empty_pixels() {
        let Some(context) = test_context() else {
            return;
        };
        let format_flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !format_flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let mut list = crate::DisplayList::new();
        list.clear_color(crate::Color::rgb(13, 19, 27));
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(6.0, 12.0))
            .line_to(crate::Vector::new(25.0, 12.0));
        list.stroke_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(6.0).with_cap(crate::StrokeCap::Round),
            crate::Color::rgba(220, 70, 35, 192),
            0.1,
        )
        .expect("record analytic capsule stroke");

        let mut cpu = crate::Framebuffer::new(32, 24, crate::Color::rgb(13, 19, 27))
            .expect("create CPU capsule reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            32,
            24,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create 4x MSAA capsule target");
        target
            .render_display_list(&list)
            .expect("render analytic capsule on the GPU");
        let stats = target.last_display_list_stats();
        assert_eq!(stats.gradient_instances, 1);
        assert_eq!(stats.native_capsule_instances, 1);
        assert!(stats.gpu_multisample_batches > 0);
        let gpu_pixels = target.read_pixels().expect("read analytic capsule pixels");

        let start = (6.0_f32, 12.0_f32);
        let end = (25.0_f32, 12.0_f32);
        let radius = 3.0_f32;
        let mut compared = 0_usize;
        for y in 0..24_usize {
            for x in 0..32_usize {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                let along = (((px - start.0) * (end.0 - start.0)
                    + (py - start.1) * (end.1 - start.1))
                    / ((end.0 - start.0).powi(2) + (end.1 - start.1).powi(2)))
                .clamp(0.0, 1.0);
                let nearest = (
                    start.0 + along * (end.0 - start.0),
                    start.1 + along * (end.1 - start.1),
                );
                let distance = (px - nearest.0).hypot(py - nearest.1);
                if (distance - radius).abs() < 1.0 {
                    continue;
                }
                let offset = (y * 32 + x) * 4;
                super::tests::assert_premultiplied_rgba_matches_cpu(
                    &gpu_pixels[offset..offset + 4],
                    &cpu_pixels[offset..offset + 4],
                    &format!("analytic capsule interior/exterior ({x}, {y})"),
                );
                compared += 1;
            }
        }
        assert!(compared > 32 * 24 / 2);
    }

    #[test]
    fn analytic_diagonal_capsule_msaa_matches_cpu_away_from_coverage_edges() {
        let Some(context) = test_context() else {
            return;
        };
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let background = crate::Color::rgb(13, 19, 27);
        let start = (4.0_f32, 4.0_f32);
        let end = (25.0_f32, 18.0_f32);
        let radius = 3.0_f32;
        let mut list = crate::DisplayList::new();
        list.clear_color(background);
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(start.0, start.1))
            .line_to(crate::Vector::new(end.0, end.1));
        list.stroke_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(radius * 2.0).with_cap(crate::StrokeCap::Round),
            crate::Color::rgb(220, 70, 35),
            0.1,
        )
        .expect("record diagonal analytic capsule");

        let mut cpu =
            crate::Framebuffer::new(32, 24, background).expect("create diagonal CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            32,
            24,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create diagonal 4x MSAA target");
        target
            .render_display_list(&list)
            .expect("render diagonal analytic capsule");
        let stats = target.last_display_list_stats();
        assert_eq!(stats.native_capsule_instances, 1);
        assert!(stats.gpu_multisample_batches > 0);
        assert_eq!(stats.cpu_coverage_batches, 0);
        let gpu_pixels = target.read_pixels().expect("read diagonal capsule pixels");

        let dx = end.0 - start.0;
        let dy = end.1 - start.1;
        let length_squared = dx * dx + dy * dy;
        let mut compared = 0_usize;
        for y in 0..24_usize {
            for x in 0..32_usize {
                let point = (x as f32 + 0.5, y as f32 + 0.5);
                let projection = (((point.0 - start.0) * dx + (point.1 - start.1) * dy)
                    / length_squared)
                    .clamp(0.0, 1.0);
                let nearest = (start.0 + projection * dx, start.1 + projection * dy);
                let distance = (point.0 - nearest.0).hypot(point.1 - nearest.1);
                if (distance - radius).abs() < 1.0 {
                    continue;
                }
                let offset = (y * 32 + x) * 4;
                super::tests::assert_premultiplied_rgba_matches_cpu(
                    &gpu_pixels[offset..offset + 4],
                    &cpu_pixels[offset..offset + 4],
                    &format!("diagonal capsule interior/exterior ({x}, {y})"),
                );
                compared += 1;
            }
        }
        assert!(compared > (32 * 24) / 2);
    }

    #[test]
    fn analytic_capsule_msaa_clip_matches_cpu_for_stable_pixels() {
        let Some(context) = test_context() else {
            return;
        };
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let (width, height) = (32_usize, 24_usize);
        let background = crate::Color::rgb(17, 23, 31);
        let stroke = crate::Color::rgb(231, 71, 43);
        let clip = crate::Rect::new(10, 7, 12, 10);
        let mut list = crate::DisplayList::new();
        list.clear_color(background);
        list.push_clip(clip);
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(3.0, 12.0))
            .line_to(crate::Vector::new(29.0, 12.0));
        list.stroke_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(4.0)
                .with_cap(crate::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            stroke,
            0.1,
        )
        .expect("record clipped native round-cap stroke");
        assert!(list.pop_clip());

        let mut cpu = crate::Framebuffer::new(width as u32, height as u32, background)
            .expect("create clipped CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|p| [p.r, p.g, p.b, p.a])
            .collect();

        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            width as u32,
            height as u32,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create clipped 4x MSAA target");
        target
            .render_display_list(&list)
            .expect("render clipped capsule");
        let stats = target.last_display_list_stats();
        assert!(
            stats.native_capsule_instances > 0,
            "clipped round-cap stroke should retain native GPU capsule geometry"
        );
        let gpu_pixels = target.read_pixels().expect("read clipped GPU pixels");

        let mut compared = 0_usize;
        for y in 0..height {
            for x in 0..width {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                // Ignore stroke and clip boundaries: this checks stable pixels,
                // not backend-specific edge antialiasing.
                if (py - 12.0).abs() <= 3.0
                    || (px - 10.0).abs() < 1.0
                    || (px - 22.0).abs() < 1.0
                    || (py - 7.0).abs() < 1.0
                    || (py - 17.0).abs() < 1.0
                {
                    continue;
                }
                let offset = (y * width + x) * 4;
                super::tests::assert_premultiplied_rgba_matches_cpu(
                    &gpu_pixels[offset..offset + 4],
                    &cpu_pixels[offset..offset + 4],
                    &format!("clipped capsule stable pixel ({x},{y})"),
                );
                compared += 1;
            }
        }
        assert!(compared > width * height / 2);
    }

    #[test]
    fn analytic_acute_round_join_capsules_msaa_match_cpu_for_stable_pixels() {
        let Some(context) = test_context() else {
            return;
        };
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let background = crate::Color::rgb(17, 23, 31);
        let mut list = crate::DisplayList::new();
        list.clear_color(background);
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(4.0, 20.0))
            .line_to(crate::Vector::new(16.0, 4.0))
            .line_to(crate::Vector::new(20.0, 20.0));
        list.stroke_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(4.0)
                .with_cap(crate::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            crate::Color::rgb(231, 71, 43),
            0.1,
        )
        .expect("record acute opaque round-join stroke");

        let mut cpu =
            crate::Framebuffer::new(28, 26, background).expect("create acute CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|p| [p.r, p.g, p.b, p.a])
            .collect();

        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            28,
            26,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create acute 4x MSAA target");
        target
            .render_display_list(&list)
            .expect("render acute analytic capsules");
        let stats = target.last_display_list_stats();
        assert_eq!(stats.native_capsule_instances, 2);
        assert!(stats.gpu_multisample_batches > 0);
        let gpu_pixels = target.read_pixels().expect("read acute GPU pixels");

        let segments = [
            ((4.0_f32, 20.0_f32), (16.0_f32, 4.0_f32)),
            ((16.0_f32, 4.0_f32), (20.0_f32, 20.0_f32)),
        ];
        let radius = 2.0_f32;
        let mut compared = 0;
        for y in 0..26_usize {
            for x in 0..28_usize {
                let p = (x as f32 + 0.5, y as f32 + 0.5);
                let distance = segments
                    .iter()
                    .map(|(a, b)| {
                        let d = (b.0 - a.0, b.1 - a.1);
                        let q = (p.0 - a.0, p.1 - a.1);
                        let len = d.0 * d.0 + d.1 * d.1;
                        let t = ((q.0 * d.0 + q.1 * d.1) / len).clamp(0.0, 1.0);
                        (p.0 - (a.0 + t * d.0)).hypot(p.1 - (a.1 + t * d.1))
                    })
                    .fold(f32::INFINITY, f32::min);
                if (distance - radius).abs() < 1.0 {
                    continue;
                }
                let offset = (y * 28 + x) * 4;
                super::tests::assert_premultiplied_rgba_matches_cpu(
                    &gpu_pixels[offset..offset + 4],
                    &cpu_pixels[offset..offset + 4],
                    &format!("acute round join stable pixel ({x},{y})"),
                );
                compared += 1;
            }
        }
        assert!(compared > 28 * 26 / 2);
    }

    #[test]
    fn analytic_retraced_round_capsules_msaa_match_cpu_for_stable_pixels() {
        let Some(context) = test_context() else {
            return;
        };
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let background = crate::Color::rgb(17, 23, 31);
        let stroke = crate::Color::rgb(231, 71, 43);
        let mut list = crate::DisplayList::new();
        list.clear_color(background);
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(4.0, 12.0))
            .line_to(crate::Vector::new(24.0, 12.0))
            .line_to(crate::Vector::new(4.0, 12.0));
        list.stroke_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(4.0)
                .with_cap(crate::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            stroke,
            0.1,
        )
        .expect("record retraced opaque stroke");

        let mut cpu =
            crate::Framebuffer::new(30, 24, background).expect("create retraced CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|p| [p.r, p.g, p.b, p.a])
            .collect();
        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            30,
            24,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create retraced 4x MSAA target");
        target
            .render_display_list(&list)
            .expect("render retraced analytic capsules");
        let stats = target.last_display_list_stats();
        assert_eq!(stats.native_capsule_instances, 2);
        let gpu_pixels = target.read_pixels().expect("read retraced GPU pixels");

        // The two retraced segments form one horizontal capsule. Check both
        // fully covered and fully empty pixels away from the antialiased edge.
        let mut compared = 0_usize;
        for y in 0..24_usize {
            for x in 0..30_usize {
                let center_y = y as f32 + 0.5;
                let center_x = x as f32 + 0.5;
                let distance = (center_y - 12.0).abs();
                let nearest_x = center_x.clamp(4.0, 24.0);
                let distance_to_capsule = (center_x - nearest_x).hypot(distance);
                if (distance_to_capsule - 2.0).abs() < 1.0 {
                    continue;
                }
                let offset = (y * 30 + x) * 4;
                super::tests::assert_premultiplied_rgba_matches_cpu(
                    &gpu_pixels[offset..offset + 4],
                    &cpu_pixels[offset..offset + 4],
                    &format!("retraced capsule stable pixel ({x},{y})"),
                );
                compared += 1;
            }
        }
        assert!(compared > 30 * 24 / 2);
    }

    #[test]
    fn analytic_transformed_self_intersection_capsules_msaa_match_cpu_for_stable_pixels() {
        let Some(context) = test_context() else {
            return;
        };
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let (width, height) = (36_u32, 34_u32);
        let background = crate::Color::rgb(17, 23, 31);
        let transform = crate::Transform2D::translation(17.0, 16.0)
            .then(crate::Transform2D::rotation(0.22))
            .then(crate::Transform2D::translation(-17.0, -16.0));
        let points = [
            crate::Vector::new(4.0, 5.0),
            crate::Vector::new(29.0, 29.0),
            crate::Vector::new(4.0, 29.0),
            crate::Vector::new(29.0, 5.0),
        ];
        let mut list = crate::DisplayList::new();
        list.clear_color(background);
        assert!(list.push_transform(transform));
        let mut path = crate::Path::new();
        path.move_to(points[0])
            .line_to(points[1])
            .line_to(points[2])
            .line_to(points[3]);
        list.stroke_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(4.0)
                .with_cap(crate::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            crate::Color::rgb(231, 71, 43),
            0.1,
        )
        .expect("record transformed self-intersecting round stroke");
        assert!(list.pop_transform());

        let mut cpu = crate::Framebuffer::new(width, height, background)
            .expect("create transformed intersection CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            width,
            height,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create transformed intersection 4x MSAA target");
        target
            .render_display_list(&list)
            .expect("render transformed self-intersecting capsules");
        let stats = target.last_display_list_stats();
        assert_eq!(stats.native_capsule_instances, 3);
        assert!(stats.gpu_multisample_batches > 0);
        let gpu_pixels = target
            .read_pixels()
            .expect("read transformed intersection GPU pixels");

        let transformed = points.map(|point| transform.transform_point(point));
        let segments = [
            (transformed[0], transformed[1]),
            (transformed[1], transformed[2]),
            (transformed[2], transformed[3]),
        ];
        let radius = 2.0_f32;
        let mut compared = 0_usize;
        for y in 0..height as usize {
            for x in 0..width as usize {
                let center = (x as f32 + 0.5, y as f32 + 0.5);
                let distance = segments
                    .iter()
                    .map(|(start, end)| {
                        let dx = end.x - start.x;
                        let dy = end.y - start.y;
                        let length_squared = dx * dx + dy * dy;
                        let projection = (((center.0 - start.x) * dx + (center.1 - start.y) * dy)
                            / length_squared)
                            .clamp(0.0, 1.0);
                        let nearest = (start.x + projection * dx, start.y + projection * dy);
                        (center.0 - nearest.0).hypot(center.1 - nearest.1)
                    })
                    .fold(f32::INFINITY, f32::min);
                if (distance - radius).abs() < 1.0 {
                    continue;
                }
                let offset = (y * width as usize + x) * 4;
                super::tests::assert_premultiplied_rgba_matches_cpu(
                    &gpu_pixels[offset..offset + 4],
                    &cpu_pixels[offset..offset + 4],
                    &format!("transformed self-intersection stable pixel ({x}, {y})"),
                );
                compared += 1;
            }
        }
        assert!(
            compared > width as usize * height as usize / 2,
            "insufficient stable pixels compared: {compared}",
        );
    }

    #[test]
    fn analytic_round_join_polyline_capsules_msaa_match_cpu_for_interior_and_exterior_pixels() {
        let Some(context) = test_context() else {
            return;
        };
        let format_flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !format_flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let background = crate::Color::rgb(13, 19, 27);
        let mut list = crate::DisplayList::new();
        list.clear_color(background);
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(6.0, 8.0))
            .line_to(crate::Vector::new(20.0, 8.0))
            .line_to(crate::Vector::new(20.0, 22.0));
        list.stroke_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(6.0)
                .with_cap(crate::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            crate::Color::rgb(220, 70, 35),
            0.1,
        )
        .expect("record opaque round-join polyline");

        let mut cpu =
            crate::Framebuffer::new(32, 30, background).expect("create CPU polyline reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            32,
            30,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create 4x MSAA round-join target");
        target
            .render_display_list(&list)
            .expect("render analytic round-join capsules");
        let stats = target.last_display_list_stats();
        assert_eq!(stats.gradient_instances, 2);
        assert_eq!(stats.native_capsule_instances, 2);
        assert!(stats.gpu_multisample_batches > 0);
        let gpu_pixels = target
            .read_pixels()
            .expect("read analytic round-join output");

        fn distance_to_segment(point: (f32, f32), start: (f32, f32), end: (f32, f32)) -> f32 {
            let segment = (end.0 - start.0, end.1 - start.1);
            let relative = (point.0 - start.0, point.1 - start.1);
            let length_squared = segment.0 * segment.0 + segment.1 * segment.1;
            let projection = ((relative.0 * segment.0 + relative.1 * segment.1) / length_squared)
                .clamp(0.0, 1.0);
            let nearest = (
                start.0 + projection * segment.0,
                start.1 + projection * segment.1,
            );
            (point.0 - nearest.0).hypot(point.1 - nearest.1)
        }

        let segments = [((6.0, 8.0), (20.0, 8.0)), ((20.0, 8.0), (20.0, 22.0))];
        let radius = 3.0_f32;
        let mut compared = 0_usize;
        for y in 0..30_usize {
            for x in 0..32_usize {
                let center = (x as f32 + 0.5, y as f32 + 0.5);
                let distance = segments
                    .iter()
                    .map(|(start, end)| distance_to_segment(center, *start, *end))
                    .fold(f32::INFINITY, f32::min);
                if (distance - radius).abs() < 1.0 {
                    continue;
                }
                let offset = (y * 32 + x) * 4;
                super::tests::assert_premultiplied_rgba_matches_cpu(
                    &gpu_pixels[offset..offset + 4],
                    &cpu_pixels[offset..offset + 4],
                    &format!("round-join capsule interior/exterior ({x}, {y})"),
                );
                compared += 1;
            }
        }
        assert!(compared > (32 * 30) / 2);
    }

    #[test]
    fn analytic_round_join_capsules_preserve_translation_and_rectangular_clipping() {
        let Some(context) = test_context() else {
            return;
        };
        let format_flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !format_flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let background = crate::Color::rgb(13, 19, 27);
        let transform = crate::Transform2D::translation(5.0, 4.0);
        let clip = crate::Rect::new(10, 6, 16, 16);
        let mut list = crate::DisplayList::new();
        list.clear_color(background);
        list.push_clip(clip);
        assert!(list.push_transform(transform));
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(3.0, 5.0))
            .line_to(crate::Vector::new(17.0, 5.0))
            .line_to(crate::Vector::new(17.0, 17.0));
        list.stroke_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(6.0)
                .with_cap(crate::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            crate::Color::rgb(220, 70, 35),
            0.1,
        )
        .expect("record translated and clipped round-join polyline");
        assert!(list.pop_transform());
        assert!(list.pop_clip());

        let mut cpu = crate::Framebuffer::new(32, 28, background)
            .expect("create translated/clipped CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            32,
            28,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create translated/clipped 4x MSAA target");
        target
            .render_display_list(&list)
            .expect("render translated and clipped analytic capsules");
        let stats = target.last_display_list_stats();
        assert_eq!(stats.native_capsule_instances, 2);
        assert!(stats.gpu_multisample_batches > 0);
        assert_eq!(stats.cpu_coverage_batches, 0);
        let gpu_pixels = target
            .read_pixels()
            .expect("read translated/clipped capsule output");

        fn distance_to_segment(point: (f32, f32), start: (f32, f32), end: (f32, f32)) -> f32 {
            let segment = (end.0 - start.0, end.1 - start.1);
            let relative = (point.0 - start.0, point.1 - start.1);
            let length_squared = segment.0 * segment.0 + segment.1 * segment.1;
            let projection = ((relative.0 * segment.0 + relative.1 * segment.1) / length_squared)
                .clamp(0.0, 1.0);
            let nearest = (
                start.0 + projection * segment.0,
                start.1 + projection * segment.1,
            );
            (point.0 - nearest.0).hypot(point.1 - nearest.1)
        }

        let segments = [((8.0, 9.0), (22.0, 9.0)), ((22.0, 9.0), (22.0, 21.0))];
        let radius = 3.0_f32;
        let mut compared = 0_usize;
        for y in 0..28_usize {
            for x in 0..32_usize {
                let offset = (y * 32 + x) * 4;
                let inside_clip = (10..26).contains(&x) && (6..22).contains(&y);
                if !inside_clip {
                    assert_eq!(
                        &gpu_pixels[offset..offset + 4],
                        &[background.r, background.g, background.b, background.a],
                        "GPU capsule escaped rectangular clip at ({x}, {y})",
                    );
                    continue;
                }

                let center = (x as f32 + 0.5, y as f32 + 0.5);
                let distance = segments
                    .iter()
                    .map(|(start, end)| distance_to_segment(center, *start, *end))
                    .fold(f32::INFINITY, f32::min);
                if (distance - radius).abs() < 1.0 {
                    continue;
                }
                super::tests::assert_premultiplied_rgba_matches_cpu(
                    &gpu_pixels[offset..offset + 4],
                    &cpu_pixels[offset..offset + 4],
                    &format!("translated/clipped capsule interior/exterior ({x}, {y})"),
                );
                compared += 1;
            }
        }
        assert!(
            compared > 100,
            "insufficient stable pixels compared: {compared}"
        );
    }

    #[test]
    fn rotated_round_capsule_display_list_matches_cpu_on_stable_pixels() {
        let Some(context) = test_context() else {
            return;
        };
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let (width, height) = (40_u32, 36_u32);
        let background = crate::Color::rgb(17, 23, 31);
        let transform = crate::Transform2D::translation(20.0, 18.0)
            .then(crate::Transform2D::rotation(0.55))
            .then(crate::Transform2D::translation(-10.0, -8.0));
        let mut list = crate::DisplayList::new();
        list.clear_color(background);
        assert!(list.push_transform(transform));
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(4.0, 8.0))
            .line_to(crate::Vector::new(24.0, 8.0));
        list.stroke_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(5.0)
                .with_cap(crate::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Round),
            crate::Color::rgb(231, 71, 43),
            0.1,
        )
        .expect("record rotated round-cap stroke");
        assert!(list.pop_transform());

        let mut cpu = crate::Framebuffer::new(width, height, background)
            .expect("create rotated CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu);
        let cpu_pixels: Vec<u8> = cpu
            .pixels()
            .iter()
            .flat_map(|p| [p.r, p.g, p.b, p.a])
            .collect();
        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            width,
            height,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create rotated 4x MSAA target");
        target
            .render_display_list(&list)
            .expect("render rotated stroke");
        let gpu_pixels = target.read_pixels().expect("read rotated GPU output");

        // Transform the segment endpoints explicitly and compare pixels away
        // from the analytic stroke boundary; edge-AA parity is a separate gate.
        let start = transform.transform_point(crate::Vector::new(4.0, 8.0));
        let end = transform.transform_point(crate::Vector::new(24.0, 8.0));
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        let len2 = dx * dx + dy * dy;
        let mut compared = 0_usize;
        for y in 0..height as usize {
            for x in 0..width as usize {
                let p = (x as f32 + 0.5, y as f32 + 0.5);
                let t = (((p.0 - start.x) * dx + (p.1 - start.y) * dy) / len2).clamp(0.0, 1.0);
                let nearest = (start.x + t * dx, start.y + t * dy);
                let distance = (p.0 - nearest.0).hypot(p.1 - nearest.1);
                if (distance - 2.5).abs() < 1.0 {
                    continue;
                }
                let offset = (y * width as usize + x) * 4;
                super::tests::assert_premultiplied_rgba_matches_cpu(
                    &gpu_pixels[offset..offset + 4],
                    &cpu_pixels[offset..offset + 4],
                    &format!("rotated capsule stable pixel ({x},{y})"),
                );
                compared += 1;
            }
        }
        assert!(compared > width as usize * height as usize / 2);
    }

    #[test]
    fn offscreen_resize_preserves_resources_and_rejects_invalid_dimensions_atomically() {
        let Some(context) = test_context() else {
            return;
        };
        let texture = Arc::new(
            crate::Texture::new(
                2,
                2,
                vec![
                    crate::Color::rgb(231, 17, 29),
                    crate::Color::rgb(19, 223, 41),
                    crate::Color::rgb(37, 53, 239),
                    crate::Color::rgb(211, 197, 23),
                ],
            )
            .expect("create texture retained across resize"),
        );
        let mut target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            16,
            12,
            GpuAntialiasingMode::Multisample,
        )
        .expect("create multisample target");
        target
            .ensure_texture_cached(Arc::clone(&texture))
            .expect("cache texture before resize");
        let sample_count = target.antialiasing_sample_count();
        let cache_bytes = target.cached_texture_bytes();

        target.resize(23, 17).expect("resize target");
        assert_eq!(target.size(), (23, 17));
        assert_eq!(target.antialiasing_sample_count(), sample_count);
        assert_eq!(target.cached_texture_count(), 1);
        assert_eq!(target.cached_texture_bytes(), cache_bytes);

        let invalid = target.resize(u32::MAX, 17);
        assert!(
            invalid.is_err(),
            "unrepresentable target width must be rejected"
        );
        assert_eq!(
            target.size(),
            (23, 17),
            "failed resize must leave the previous target dimensions intact"
        );
        assert_eq!(target.antialiasing_sample_count(), sample_count);
        assert_eq!(target.cached_texture_count(), 1);
        assert_eq!(target.cached_texture_bytes(), cache_bytes);

        target
            .render_texture(
                &texture,
                super::GpuRect::new(3.0, 4.0, 2.0, 2.0),
                crate::texture::TextureFilter::Nearest,
                Some(super::GpuColor::from(crate::Color::TRANSPARENT)),
            )
            .expect("target remains renderable after rejected resize");
        let pixels = target
            .read_pixels()
            .expect("read target after rejected resize");
        assert_eq!(pixels.len(), 23 * 17 * 4);
    }

    #[test]
    fn multisample_runs_preserve_hard_edges_across_ordered_runs_and_resize() {
        let Some(context) = test_context() else {
            return;
        };

        let mut target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            40,
            32,
            GpuAntialiasingMode::Multisample,
        )
        .expect("create per-command multisample target");
        let sample_count = target.antialiasing_sample_count();

        let mut list = crate::DisplayList::new();
        // Content before Clear must not leak into the authoritative image or
        // into the first MSAA snapshot.
        list.fill_rect(
            crate::Rect::new(30, 1, 8, 8),
            crate::Color::rgb(231, 19, 173),
        );
        let mut discarded_aa_path = crate::Path::new();
        discarded_aa_path
            .move_to(crate::Vector::new(29.25, 1.5))
            .line_to(crate::Vector::new(39.0, 1.5))
            .line_to(crate::Vector::new(34.0, 10.5))
            .close();
        list.fill_path_aa(
            discarded_aa_path,
            crate::Transform2D::IDENTITY,
            crate::Color::rgba(19, 233, 197, 211),
            0.25,
        )
        .expect("record antialiased content that Clear must discard");
        list.clear_color(crate::Color::rgb(11, 17, 23));
        list.fill_rect(crate::Rect::new(1, 1, 8, 8), crate::Color::rgb(221, 43, 29));
        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(8.25, 4.5));
        path.line_to(crate::Vector::new(29.5, 7.25));
        path.line_to(crate::Vector::new(18.5, 26.5));
        path.close();
        list.fill_path_aa(
            path,
            crate::Transform2D::IDENTITY,
            crate::Color::rgba(27, 113, 219, 191),
            0.25,
        )
        .expect("record native-MSAA antialiased path");
        // CPU-generated coverage must remain a single-sample run between
        // two native-MSAA runs.
        list.line_aa(
            crate::Point::new(1, 29),
            crate::Point::new(38, 15),
            crate::Color::rgba(239, 239, 239, 200),
        );
        list.fill_rect(
            crate::Rect::new(25, 18, 12, 9),
            crate::Color::rgb(43, 197, 91),
        );
        // A second native-AA run after the hard-edge rectangle verifies that
        // each run is seeded from the latest resolved image, not stale pixels.
        let mut trailing_path = crate::Path::new();
        trailing_path.move_to(crate::Vector::new(2.5, 17.5));
        trailing_path.line_to(crate::Vector::new(22.5, 19.5));
        trailing_path.line_to(crate::Vector::new(14.5, 30.5));
        trailing_path.close();
        list.fill_path_aa(
            trailing_path,
            crate::Transform2D::IDENTITY,
            crate::Color::rgba(225, 175, 35, 177),
            0.25,
        )
        .expect("record trailing native-MSAA antialiased path");

        target
            .render_display_list(&list)
            .expect("execute ordered hard-edge/MSAA/hard-edge runs");
        let stats = target.last_display_list_stats();
        if sample_count > 1 {
            assert!(stats.gpu_multisample_batches >= 2);
            assert!(stats.cpu_coverage_batches > 0);
            assert!(stats.hard_edge_batches >= 2);
        } else {
            // Unsupported adapters deliberately take the single-sample path.
            assert_eq!(stats.gpu_multisample_batches, 0);
        }
        let pixels = target.read_pixels().expect("read mixed-sample output");
        assert_eq!(pixels.len(), 40 * 32 * 4);
        let hard_edge_pixel = |x: usize, y: usize| {
            let offset = (y * 40 + x) * 4;
            &pixels[offset..offset + 4]
        };
        assert_eq!(hard_edge_pixel(3, 3), &[221, 43, 29, 255]);
        assert_eq!(hard_edge_pixel(33, 22), &[43, 197, 91, 255]);
        // Check the whole pre-Clear fixture region, not only one sentinel
        // pixel: neither the discarded rectangle nor the AA path may survive.
        for y in 1..9 {
            for x in 30..38 {
                assert_eq!(
                    hard_edge_pixel(x, y),
                    &[11, 17, 23, 255],
                    "pre-Clear content leaked at ({x}, {y})"
                );
            }
        }

        // Resizing recreates both the authoritative and MSAA seed textures;
        // rendering again catches stale snapshot dimensions/bind groups.
        target.resize(53, 37).expect("resize multisample target");
        let mut resized_list = crate::DisplayList::new();
        resized_list.clear_color(crate::Color::rgb(5, 7, 9));
        resized_list
            .fill_path_aa(
                {
                    let mut path = crate::Path::new();
                    path.move_to(crate::Vector::new(4.5, 4.5));
                    path.line_to(crate::Vector::new(46.5, 8.5));
                    path.line_to(crate::Vector::new(24.5, 32.5));
                    path.close();
                    path
                },
                crate::Transform2D::IDENTITY,
                crate::Color::rgba(225, 175, 35, 177),
                0.25,
            )
            .expect("record resized antialiased path");
        target
            .render_display_list(&resized_list)
            .expect("render after resizing MSAA snapshot resources");
        let resized_gpu_pixels = target.read_pixels().expect("read resized target");
        assert_eq!(resized_gpu_pixels.len(), 53 * 37 * 4);
        let resized_stats = target.last_display_list_stats();
        if sample_count > 1 {
            assert!(
                resized_stats.gpu_multisample_batches > 0,
                "resized target must keep executing native-MSAA batches"
            );
        } else {
            assert!(
                resized_stats.cpu_coverage_batches > 0,
                "resized single-sample target must keep its CPU-coverage fallback"
            );
            assert_eq!(resized_stats.gpu_multisample_batches, 0);
        }

        // Verify that resize rebuilt the seed snapshot and its bind group with
        // the new dimensions, not merely an attachment large enough to read.
        let mut resized_cpu = crate::Framebuffer::new(53, 37, crate::Color::rgb(5, 7, 9))
            .expect("create resized CPU reference");
        crate::DisplayListRenderer::new().replay(&resized_list, &mut resized_cpu);
        let resized_cpu_pixels: Vec<u8> = resized_cpu
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();
        fn pixel_at(pixels: &[u8], x: usize, y: usize) -> &[u8] {
            let offset = (y * 53 + x) * 4;
            &pixels[offset..offset + 4]
        }
        // Sample multiple points well inside the triangle and well outside
        // it. This catches stale dimensions, partial seed coverage and resolve
        // corruption without comparing backend-dependent edge coverage.
        for (x, y) in [(15, 12), (24, 15), (35, 15), (24, 25)] {
            super::tests::assert_premultiplied_rgba_matches_cpu(
                pixel_at(&resized_gpu_pixels, x, y),
                pixel_at(&resized_cpu_pixels, x, y),
                &format!("resized MSAA path interior pixel ({x}, {y})"),
            );
        }
        for (x, y) in [(50, 35), (50, 5), (2, 34), (2, 2)] {
            super::tests::assert_premultiplied_rgba_matches_cpu(
                pixel_at(&resized_gpu_pixels, x, y),
                pixel_at(&resized_cpu_pixels, x, y),
                &format!("resized MSAA path untouched pixel ({x}, {y})"),
            );
        }
    }

    #[test]
    fn multisample_hard_edge_aa_hard_edge_translucent_pixels_match_cpu_reference() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 36;
        let height = 30;
        let clear = crate::Color::rgb(13, 19, 27);
        let first = crate::Color::rgba(225, 35, 55, 137);
        let antialiased = crate::Color::rgba(25, 175, 225, 163);
        let last = crate::Color::rgba(35, 210, 105, 119);

        let mut path = crate::Path::new();
        path.move_to(crate::Vector::new(7.25, 3.5))
            .line_to(crate::Vector::new(29.5, 8.25))
            .line_to(crate::Vector::new(20.5, 26.5))
            .close();

        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.fill_rect(crate::Rect::new(2, 2, 16, 16), first);
        list.fill_path_aa(path.clone(), crate::Transform2D::IDENTITY, antialiased, 0.2)
            .expect("record translucent native-MSAA path between hard-edge layers");
        list.fill_rect(crate::Rect::new(17, 12, 17, 16), last);

        // The CPU framebuffer stores straight-alpha draw results. Composite
        // each command as its own transparent layer to build the same
        // source-over reference used by the GPU render pipelines.
        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU reference");
        let mut first_layer = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
            .expect("create first CPU layer");
        let mut first_list = crate::DisplayList::new();
        first_list.fill_rect(crate::Rect::new(2, 2, 16, 16), first);
        crate::DisplayListRenderer::new().replay(&first_list, &mut first_layer);
        for (destination, source) in cpu_target.pixels_mut().iter_mut().zip(first_layer.pixels()) {
            *destination = source.blend_over(*destination);
        }

        let mut aa_layer = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
            .expect("create antialiased CPU layer");
        let mut aa_list = crate::DisplayList::new();
        aa_list
            .fill_path_aa(path, crate::Transform2D::IDENTITY, antialiased, 0.2)
            .expect("record CPU-reference antialiased path");
        crate::DisplayListRenderer::new().replay(&aa_list, &mut aa_layer);
        for (destination, source) in cpu_target.pixels_mut().iter_mut().zip(aa_layer.pixels()) {
            *destination = source.blend_over(*destination);
        }

        let mut last_layer = crate::Framebuffer::new(width, height, crate::Color::TRANSPARENT)
            .expect("create trailing CPU layer");
        let mut last_list = crate::DisplayList::new();
        last_list.fill_rect(crate::Rect::new(17, 12, 17, 16), last);
        crate::DisplayListRenderer::new().replay(&last_list, &mut last_layer);
        for (destination, source) in cpu_target.pixels_mut().iter_mut().zip(last_layer.pixels()) {
            *destination = source.blend_over(*destination);
        }
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut gpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::Multisample,
        )
        .expect("create translucent mixed-coverage target");
        let sample_count = gpu_target.antialiasing_sample_count();
        assert!(
            matches!(sample_count, 1 | 2 | 4),
            "unsupported multisample count selected: {sample_count}"
        );
        gpu_target
            .render_display_list(&list)
            .expect("render hard-edge/MSAA/hard-edge sequence");
        let stats = gpu_target.last_display_list_stats();
        assert!(
            stats.hard_edge_batches >= 2,
            "hard-edge commands on both sides of AA must remain distinct ordered runs"
        );
        if sample_count > 1 {
            assert!(
                stats.gpu_multisample_batches > 0,
                "native-MSAA geometry must execute on a multisample-capable adapter"
            );
        } else {
            assert_eq!(
                stats.gpu_multisample_batches, 0,
                "single-sample adapters must use the CPU-coverage fallback"
            );
        }

        let gpu_pixels = gpu_target
            .read_pixels()
            .expect("read translucent mixed-coverage output");
        fn pixel_at(pixels: &[u8], width: u32, x: usize, y: usize) -> &[u8] {
            let offset = (y * width as usize + x) * 4;
            &pixels[offset..offset + 4]
        }

        // These fully covered samples include the first layer alone, both
        // hard-edge layers, and both layers beneath/above the native-AA path.
        // Avoid geometric boundaries where CPU supersampling and MSAA may
        // intentionally choose different edge samples.
        for (x, y) in [(4, 4), (15, 12), (17, 13), (19, 18), (25, 20), (31, 25)] {
            super::tests::assert_premultiplied_rgba_matches_cpu(
                pixel_at(&gpu_pixels, width, x, y),
                pixel_at(&cpu_pixels, width, x, y),
                &format!("translucent hard-edge/AA/hard-edge pixel ({x}, {y})"),
            );
        }

        // Compare every pixel whose center is safely away from the triangle
        // boundary. CPU supersampling and GPU MSAA may select different edge
        // samples, but fully covered and fully uncovered pixels must agree.
        fn distance_to_segment(point: (f32, f32), start: (f32, f32), end: (f32, f32)) -> f32 {
            let segment = (end.0 - start.0, end.1 - start.1);
            let relative = (point.0 - start.0, point.1 - start.1);
            let length_squared = segment.0 * segment.0 + segment.1 * segment.1;
            let projection = ((relative.0 * segment.0 + relative.1 * segment.1) / length_squared)
                .clamp(0.0, 1.0);
            let nearest = (
                start.0 + projection * segment.0,
                start.1 + projection * segment.1,
            );
            (point.0 - nearest.0).hypot(point.1 - nearest.1)
        }
        let triangle = [(7.25, 3.5), (29.5, 8.25), (20.5, 26.5)];
        let mut compared_pixels = 0_usize;
        for y in 0..height as usize {
            for x in 0..width as usize {
                let center = (x as f32 + 0.5, y as f32 + 0.5);
                let boundary_distance = distance_to_segment(center, triangle[0], triangle[1])
                    .min(distance_to_segment(center, triangle[1], triangle[2]))
                    .min(distance_to_segment(center, triangle[2], triangle[0]));
                if boundary_distance < 1.25 {
                    continue;
                }
                super::tests::assert_premultiplied_rgba_matches_cpu(
                    pixel_at(&gpu_pixels, width, x, y),
                    pixel_at(&cpu_pixels, width, x, y),
                    &format!("translucent mixed-coverage interior pixel ({x}, {y})"),
                );
                compared_pixels += 1;
            }
        }
        assert!(
            compared_pixels > (width * height) as usize / 2,
            "the CPU/GPU parity mask must cover most of the target, got {compared_pixels} pixels"
        );

        assert_eq!(
            pixel_at(&gpu_pixels, width, 0, 0),
            &[13, 19, 27, 255],
            "mixed-sample compositing must not modify pixels outside all geometry"
        );
    }

    #[test]
    fn multisample_runs_preserve_texture_gradient_and_translucent_order() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 40;
        let height = 32;
        let clear = crate::Color::rgb(13, 19, 27);
        let texture = crate::Texture::new(
            2,
            2,
            vec![
                crate::Color::rgba(241, 37, 53, 211),
                crate::Color::rgba(29, 223, 91, 137),
                crate::Color::rgba(47, 83, 239, 179),
                crate::Color::rgba(231, 197, 31, 255),
            ],
        )
        .expect("create translucent texture fixture");
        let gradient = crate::Gradient::new(vec![
            crate::GradientStop {
                position: 0.0,
                color: crate::Color::rgba(31, 91, 211, 255),
            },
            crate::GradientStop {
                position: 1.0,
                color: crate::Color::rgba(219, 73, 37, 255),
            },
        ])
        .expect("create linear gradient fixture");

        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        // Hard-edge gradient and texture runs surround native-MSAA geometry.
        list.fill_linear_gradient(
            crate::Rect::new(1, 1, 38, 30),
            crate::Vector::new(1.0, 1.0),
            crate::Vector::new(39.0, 1.0),
            gradient.clone(),
        );
        list.draw_texture(
            texture,
            crate::Rect::new(10, 8, 12, 12),
            crate::TextureFilter::Nearest,
        );

        let mut first_path = crate::Path::new();
        first_path
            .move_to(crate::Vector::new(5.25, 5.5))
            .line_to(crate::Vector::new(29.5, 9.25))
            .line_to(crate::Vector::new(19.5, 27.5))
            .close();
        list.fill_path_aa(
            first_path,
            crate::Transform2D::IDENTITY,
            crate::Color::rgba(233, 41, 167, 151),
            0.2,
        )
        .expect("record first translucent native-MSAA path");

        // A later gradient must composite over the resolved AA result, while
        // a second AA run must seed from that updated single-sample image.
        list.fill_linear_gradient(
            crate::Rect::new(18, 12, 17, 15),
            crate::Vector::new(18.0, 12.0),
            crate::Vector::new(35.0, 12.0),
            crate::Gradient::new(vec![
                crate::GradientStop {
                    position: 0.0,
                    color: crate::Color::rgba(19, 211, 173, 193),
                },
                crate::GradientStop {
                    position: 1.0,
                    color: crate::Color::rgba(241, 151, 23, 117),
                },
            ])
            .expect("create translucent overlay gradient"),
        );
        let mut second_path = crate::Path::new();
        second_path
            .move_to(crate::Vector::new(12.5, 16.5))
            .line_to(crate::Vector::new(36.5, 19.5))
            .line_to(crate::Vector::new(27.5, 30.5))
            .close();
        list.fill_path_aa(
            second_path,
            crate::Transform2D::IDENTITY,
            crate::Color::rgba(37, 181, 229, 163),
            0.2,
        )
        .expect("record second translucent native-MSAA path");

        let mut target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::Multisample,
        )
        .expect("create mixed texture/gradient MSAA target");
        let sample_count = target.antialiasing_sample_count();
        target
            .render_display_list(&list)
            .expect("render interleaved texture, gradient and MSAA runs");
        let stats = target.last_display_list_stats();
        assert!(
            stats.hard_edge_batches >= 3,
            "gradient/texture batches must remain single-sample runs"
        );
        if sample_count > 1 {
            assert!(
                stats.gpu_multisample_batches >= 2,
                "both native-AA runs must execute"
            );
        } else {
            assert_eq!(
                stats.gpu_multisample_batches, 0,
                "unsupported adapters must use fallback coverage"
            );
        }

        let gpu_pixels = target.read_pixels().expect("read mixed-sample GPU output");
        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU reference target");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        // Compare interior pixels only: GPU MSAA and CPU supersampling may
        // legitimately differ at geometric edges, but must agree after full
        // coverage, including translucent texture/gradient composition.
        for (x, y) in [(4_usize, 4_usize), (13, 13), (21, 15), (33, 5), (28, 25)] {
            let offset = (y * width as usize + x) * 4;
            super::tests::assert_premultiplied_rgba_matches_cpu(
                &gpu_pixels[offset..offset + 4],
                &cpu_pixels[offset..offset + 4],
                &format!("mixed texture/gradient/MSAA interior pixel ({x}, {y})"),
            );
        }
    }

    #[test]
    fn cpu_coverage_keeps_antialiased_commands_and_hard_edges_independent() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 32;
        let height = 24;
        let clear = crate::Color::rgb(13, 17, 21);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);

        // Hard-edge commands and coverage-generated AA commands deliberately
        // alternate so a fallback cannot silently soften neighboring geometry.
        list.fill_rect(crate::Rect::new(1, 1, 8, 6), crate::Color::rgb(221, 43, 29));
        list.fill_triangle(
            crate::Point::new(10, 2),
            crate::Point::new(25, 4),
            crate::Point::new(17, 14),
            crate::Color::rgb(27, 113, 219),
        )
        .expect("record hard-edge triangle");
        list.fill_ellipse_aa(
            crate::Point::new(9, 15),
            5,
            4,
            crate::Color::rgb(43, 197, 91),
        )
        .expect("record antialiased ellipse");
        list.fill_rounded_rect_aa(
            crate::Rect::new(18, 11, 12, 10),
            4,
            crate::Color::rgb(229, 181, 31),
        )
        .expect("record antialiased rounded rectangle");
        list.line_aa(
            crate::Point::new(1, 22),
            crate::Point::new(30, 17),
            crate::Color::rgb(239, 239, 239),
        );

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut gpu_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create CPU-coverage mixed-AA target");
        gpu_target
            .render_display_list(&list)
            .expect("render mixed antialiased and hard-edge display list");
        let gpu_pixels = gpu_target.read_pixels().expect("read mixed-AA GPU pixels");

        let pixel_at = |x: u32, y: u32| {
            let offset = ((y * width + x) * 4) as usize;
            &gpu_pixels[offset..offset + 4]
        };
        // These adjacent samples straddle a hard triangle edge. The inside
        // sample must remain fully covered and the outside sample untouched,
        // even though later commands in the same display list request AA.
        assert_eq!(pixel_at(11, 4), &[27, 113, 219, 255]);
        assert_eq!(pixel_at(10, 4), &[13, 17, 21, 255]);

        assert_eq!(gpu_pixels.len(), cpu_pixels.len());

        // CPU and WGSL coverage blending can round an individual RGB channel
        // in opposite directions by one LSB. Keep the parity check strict
        // enough to catch softened hard edges while allowing that quantization.
        for (pixel_index, (gpu, cpu)) in gpu_pixels
            .chunks_exact(4)
            .zip(cpu_pixels.chunks_exact(4))
            .enumerate()
        {
            for channel in 0..3 {
                assert!(
                    gpu[channel].abs_diff(cpu[channel]) <= 1,
                    "CPU-coverage AA diverged from CPU output at pixel ({}, {}), channel {}: GPU={}, CPU={}",
                    pixel_index % width as usize,
                    pixel_index / width as usize,
                    channel,
                    gpu[channel],
                    cpu[channel],
                );
            }
            assert_eq!(
                gpu[3],
                cpu[3],
                "CPU-coverage AA changed alpha at pixel ({}, {})",
                pixel_index % width as usize,
                pixel_index / width as usize,
            );
        }
    }

    #[test]
    fn interleaved_translucent_display_list_batches_match_cpu_compositing_order() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 32;
        let height = 24;
        let clear = crate::Color::rgba(18, 24, 32, 96);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);

        // Deliberately alternate primitive pipelines over the same pixels.
        // Reordering batches by primitive type changes source-over output.
        list.fill_rect(
            crate::Rect::new(3, 3, 22, 16),
            crate::Color::rgba(225, 35, 55, 137),
        );
        list.fill_triangle(
            crate::Point::new(5, 1),
            crate::Point::new(28, 8),
            crate::Point::new(12, 22),
            crate::Color::rgba(25, 175, 225, 163),
        )
        .expect("record translucent triangle");
        list.fill_rect(
            crate::Rect::new(9, 6, 18, 14),
            crate::Color::rgba(35, 210, 105, 119),
        );
        list.fill_ellipse(
            crate::Point::new(17, 12),
            8,
            6,
            crate::Color::rgba(235, 185, 35, 151),
        )
        .expect("record translucent ellipse");
        list.fill_triangle(
            crate::Point::new(2, 20),
            crate::Point::new(24, 13),
            crate::Point::new(29, 23),
            crate::Color::rgba(175, 55, 205, 107),
        )
        .expect("record trailing translucent triangle");

        // CPU display-list fills write straight-alpha pixels into their
        // framebuffer. Build the source-over reference one primitive at a
        // time so it matches the GPU pipelines' blending contract without
        // accidentally treating CPU replacement writes as compositing.
        fn composite_cpu_layer(list: &crate::DisplayList, target: &mut crate::Framebuffer) {
            let mut layer =
                crate::Framebuffer::new(target.width(), target.height(), crate::Color::TRANSPARENT)
                    .expect("create translucent CPU primitive layer");
            crate::DisplayListRenderer::new().replay(list, &mut layer);
            for (destination, source) in target.pixels_mut().iter_mut().zip(layer.pixels()) {
                *destination = source.blend_over(*destination);
            }
        }

        let mut cpu_layers = Vec::with_capacity(5);
        let mut layer = crate::DisplayList::new();
        layer.fill_rect(
            crate::Rect::new(3, 3, 22, 16),
            crate::Color::rgba(225, 35, 55, 137),
        );
        cpu_layers.push(layer);

        let mut layer = crate::DisplayList::new();
        layer
            .fill_triangle(
                crate::Point::new(5, 1),
                crate::Point::new(28, 8),
                crate::Point::new(12, 22),
                crate::Color::rgba(25, 175, 225, 163),
            )
            .expect("record CPU translucent triangle");
        cpu_layers.push(layer);

        let mut layer = crate::DisplayList::new();
        layer.fill_rect(
            crate::Rect::new(9, 6, 18, 14),
            crate::Color::rgba(35, 210, 105, 119),
        );
        cpu_layers.push(layer);

        let mut layer = crate::DisplayList::new();
        layer
            .fill_ellipse(
                crate::Point::new(17, 12),
                8,
                6,
                crate::Color::rgba(235, 185, 35, 151),
            )
            .expect("record CPU translucent ellipse");
        cpu_layers.push(layer);

        let mut layer = crate::DisplayList::new();
        layer
            .fill_triangle(
                crate::Point::new(2, 20),
                crate::Point::new(24, 13),
                crate::Point::new(29, 23),
                crate::Color::rgba(175, 55, 205, 107),
            )
            .expect("record CPU trailing translucent triangle");
        cpu_layers.push(layer);

        let mut cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create translucent CPU compositing reference");
        for layer in &cpu_layers {
            composite_cpu_layer(layer, &mut cpu_target);
        }
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut gpu_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create translucent mixed-batch GPU target");
        gpu_target
            .render_display_list(&list)
            .expect("render interleaved translucent display-list batches");
        let gpu_pixels = gpu_target
            .read_pixels()
            .expect("read interleaved translucent display-list pixels");

        super::tests::assert_premultiplied_rgba_matches_cpu(
            &gpu_pixels,
            &cpu_pixels,
            "interleaved translucent rectangle/triangle/ellipse batches",
        );
    }

    fn rect_path_contour(
        path: &mut crate::Path,
        left: f32,
        top: f32,
        right: f32,
        bottom: f32,
        reverse: bool,
    ) {
        let points = if reverse {
            [
                crate::Vector::new(left, top),
                crate::Vector::new(left, bottom),
                crate::Vector::new(right, bottom),
                crate::Vector::new(right, top),
            ]
        } else {
            [
                crate::Vector::new(left, top),
                crate::Vector::new(right, top),
                crate::Vector::new(right, bottom),
                crate::Vector::new(left, bottom),
            ]
        };
        path.move_to(points[0]);
        for point in points.into_iter().skip(1) {
            path.line_to(point);
        }
        path.close();
    }

    #[test]
    fn vector_path_fill_rules_concavity_and_nested_clips_match_cpu_pixels() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 120;
        let height = 32;
        let clear = crate::Color::rgb(7, 11, 17);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);

        let mut even_odd = crate::Path::new();
        rect_path_contour(&mut even_odd, 2.0, 2.0, 20.0, 27.0, false);
        rect_path_contour(&mut even_odd, 7.0, 8.0, 15.0, 21.0, false);

        let mut non_zero_filled = crate::Path::new();
        rect_path_contour(&mut non_zero_filled, 25.0, 2.0, 43.0, 27.0, false);
        rect_path_contour(&mut non_zero_filled, 30.0, 8.0, 38.0, 21.0, false);

        let mut non_zero_hole = crate::Path::new();
        rect_path_contour(&mut non_zero_hole, 48.0, 2.0, 66.0, 27.0, false);
        rect_path_contour(&mut non_zero_hole, 53.0, 8.0, 61.0, 21.0, true);

        let mut concave = crate::Path::new();
        concave
            .move_to(crate::Vector::new(72.0, 2.0))
            .line_to(crate::Vector::new(88.0, 2.0))
            .line_to(crate::Vector::new(88.0, 8.0))
            .line_to(crate::Vector::new(79.0, 8.0))
            .line_to(crate::Vector::new(79.0, 27.0))
            .line_to(crate::Vector::new(72.0, 27.0))
            .close();

        let mut self_intersecting = crate::Path::new();
        self_intersecting
            .move_to(crate::Vector::new(94.0, 3.0))
            .line_to(crate::Vector::new(116.0, 27.0))
            .line_to(crate::Vector::new(94.0, 27.0))
            .line_to(crate::Vector::new(116.0, 3.0))
            .close();

        list.push_clip(crate::Rect::new(1, 1, 118, 30));
        list.push_clip(crate::Rect::new(3, 3, 114, 25));
        list.fill_path(
            even_odd,
            crate::Transform2D::IDENTITY,
            crate::Color::rgb(221, 43, 29),
            0.1,
        )
        .expect("record even-odd path");
        list.fill_path_non_zero(
            non_zero_filled,
            crate::Transform2D::IDENTITY,
            crate::Color::rgb(27, 191, 83),
            0.1,
        )
        .expect("record same-winding non-zero path");
        list.fill_path_non_zero(
            non_zero_hole,
            crate::Transform2D::IDENTITY,
            crate::Color::rgb(37, 109, 227),
            0.1,
        )
        .expect("record opposite-winding non-zero path");
        list.fill_path(
            concave,
            crate::Transform2D::IDENTITY,
            crate::Color::rgb(231, 197, 31),
            0.1,
        )
        .expect("record concave path");
        list.fill_path(
            self_intersecting,
            crate::Transform2D::IDENTITY,
            crate::Color::rgb(193, 71, 211),
            0.1,
        )
        .expect("record self-intersecting even-odd path");
        assert!(list.pop_clip());
        assert!(list.pop_clip());

        let mut gpu_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create vector path parity GPU target");
        gpu_target
            .render_display_list(&list)
            .expect("render vector path display list");
        let gpu_pixels = gpu_target
            .read_pixels()
            .expect("read vector path GPU pixels");

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU path reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        assert_eq!(
            gpu_pixels, cpu_pixels,
            "GPU path fills must preserve CPU even-odd/non-zero winding, concavity and nested clipping"
        );
    }

    #[test]
    fn open_stroke_caps_and_joins_match_cpu_pixels() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 96;
        let height = 132;
        let clear = crate::Color::rgb(9, 13, 21);
        let caps = [
            crate::StrokeCap::Butt,
            crate::StrokeCap::Square,
            crate::StrokeCap::Round,
        ];
        let joins = [
            crate::StrokeJoin::Bevel,
            crate::StrokeJoin::Miter,
            crate::StrokeJoin::Round,
        ];
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.push_clip(crate::Rect::new(8, 4, 80, 124));

        for (cap_index, cap) in caps.into_iter().enumerate() {
            for (join_index, join) in joins.into_iter().enumerate() {
                let row = cap_index * joins.len() + join_index;
                let y = 10.0 + row as f32 * 13.0;
                let mut path = crate::Path::new();
                path.move_to(crate::Vector::new(13.0, y))
                    .line_to(crate::Vector::new(27.0, y))
                    .line_to(crate::Vector::new(35.0, y + 6.0))
                    .line_to(crate::Vector::new(48.0, y + 6.0));
                let style = crate::StrokeStyle::new(4.0)
                    .with_cap(cap)
                    .with_join(join)
                    .with_miter_limit(5.0);
                list.stroke_path(
                    path,
                    crate::Transform2D::translation(1.0, 0.0),
                    style,
                    crate::Color::rgb(231, 113, 47),
                    0.1,
                )
                .expect("record open stroke cap/join fixture");
            }
        }
        assert!(list.pop_clip());

        let mut gpu_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create GPU stroke parity target");
        gpu_target
            .render_display_list(&list)
            .expect("render native GPU open strokes");
        let gpu_pixels = gpu_target.read_pixels().expect("read GPU stroke pixels");

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU stroke reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        super::tests::assert_premultiplied_rgba_matches_cpu(
            &gpu_pixels,
            &cpu_pixels,
            "open stroke cap/join coverage",
        );
    }

    #[test]
    fn translucent_bent_strokes_use_native_union_mesh_and_match_cpu() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 112;
        let height = 96;
        let clear = crate::Color::rgb(9, 13, 21);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.push_clip(crate::Rect::new(8, 6, 96, 84));

        let mut first = crate::Path::new();
        first
            .move_to(crate::Vector::new(16.0, 20.0))
            .line_to(crate::Vector::new(52.0, 20.0))
            .line_to(crate::Vector::new(52.0, 58.0))
            .line_to(crate::Vector::new(88.0, 58.0));
        list.stroke_path(
            first,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(10.0)
                .with_cap(crate::StrokeCap::Butt)
                .with_join(crate::StrokeJoin::Round),
            crate::Color::rgba(230, 70, 30, 128),
            0.1,
        )
        .expect("record first translucent bent stroke");

        let mut second = crate::Path::new();
        second
            .move_to(crate::Vector::new(16.0, 70.0))
            .line_to(crate::Vector::new(52.0, 70.0))
            .line_to(crate::Vector::new(52.0, 32.0))
            .line_to(crate::Vector::new(88.0, 32.0));
        list.stroke_path(
            second,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(8.0)
                .with_cap(crate::StrokeCap::Butt)
                .with_join(crate::StrokeJoin::Bevel),
            crate::Color::rgba(30, 140, 230, 150),
            0.1,
        )
        .expect("record second translucent bent stroke");
        assert!(list.pop_clip());

        let mut gpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::Multisample,
        )
        .expect("create translucent stroke fallback target");
        gpu_target
            .render_display_list(&list)
            .expect("render translucent bent strokes");
        let stats = gpu_target.last_display_list_stats();
        assert_eq!(
            stats.cpu_coverage_batches, 0,
            "simple translucent multi-segment strokes should use the native mesh path"
        );
        assert!(
            stats.gpu_multisample_batches > 0,
            "translucent multi-segment strokes should be submitted as native MSAA geometry"
        );
        let gpu_pixels = gpu_target
            .read_pixels()
            .expect("read translucent bent stroke pixels");

        let mut cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create CPU translucent stroke reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        // These samples lie fully inside each segment and inside the inner
        // quadrant of each bend, where independent quads previously overlapped.
        // Full sample coverage makes CPU and MSAA values directly comparable.
        for (x, y) in [(24_u32, 20_u32), (50, 22), (24, 70), (50, 68)] {
            let offset = ((y * width + x) * 4) as usize;
            for channel in 0..3 {
                assert!(
                    gpu_pixels[offset + channel].abs_diff(cpu_pixels[offset + channel]) <= 1,
                    "translucent stroke RGB mismatch at ({x}, {y}), channel {channel}: GPU {}, CPU {}",
                    gpu_pixels[offset + channel],
                    cpu_pixels[offset + channel]
                );
            }
            assert_eq!(
                gpu_pixels[offset + 3],
                cpu_pixels[offset + 3],
                "translucent stroke alpha mismatch at ({x}, {y})"
            );
        }
    }

    #[test]
    fn closed_stroke_cpu_fallback_and_native_msaa_match_cpu_reference() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 112;
        let height = 96;
        let clear = crate::Color::rgb(11, 17, 23);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.push_clip(crate::Rect::new(8, 6, 96, 84));

        let mut square = crate::Path::new();
        square
            .move_to(crate::Vector::new(18.25, 18.5))
            .line_to(crate::Vector::new(46.25, 18.5))
            .line_to(crate::Vector::new(46.25, 46.5))
            .line_to(crate::Vector::new(18.25, 46.5))
            .close();
        list.stroke_path(
            square,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(5.0)
                .with_cap(crate::StrokeCap::Butt)
                .with_join(crate::StrokeJoin::Miter)
                .with_miter_limit(4.0),
            crate::Color::rgb(231, 113, 47),
            0.1,
        )
        .expect("record closed miter stroke");

        let mut concave = crate::Path::new();
        concave
            .move_to(crate::Vector::new(66.25, 17.5))
            .line_to(crate::Vector::new(98.25, 17.5))
            .line_to(crate::Vector::new(98.25, 29.5))
            .line_to(crate::Vector::new(81.25, 29.5))
            .line_to(crate::Vector::new(81.25, 49.5))
            .line_to(crate::Vector::new(66.25, 49.5))
            .close();
        list.stroke_path_aa(
            concave,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(5.0)
                .with_cap(crate::StrokeCap::Square)
                .with_join(crate::StrokeJoin::Round),
            crate::Color::rgb(47, 191, 131),
            0.1,
        )
        .expect("record closed concave round-join stroke");

        let mut triangle = crate::Path::new();
        triangle
            .move_to(crate::Vector::new(18.25, 62.5))
            .line_to(crate::Vector::new(50.25, 87.5))
            .line_to(crate::Vector::new(8.25, 87.5))
            .close();
        list.stroke_path_aa(
            triangle,
            crate::Transform2D::IDENTITY,
            crate::StrokeStyle::new(4.0)
                .with_cap(crate::StrokeCap::Round)
                .with_join(crate::StrokeJoin::Bevel),
            crate::Color::rgb(67, 137, 239),
            0.1,
        )
        .expect("record closed bevel stroke");
        assert!(list.pop_clip());

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU stroke reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut fallback_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create closed-stroke CPU coverage target");
        fallback_target
            .render_display_list(&list)
            .expect("render closed strokes through CPU coverage");
        let fallback_pixels = fallback_target
            .read_pixels()
            .expect("read closed-stroke CPU coverage pixels");
        super::tests::assert_premultiplied_rgba_matches_cpu(
            &fallback_pixels,
            &cpu_pixels,
            "closed stroke CPU coverage fallback",
        );

        let mut multisample_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::Multisample,
        )
        .expect("create closed-stroke multisample target");
        let sample_count = multisample_target.antialiasing_sample_count();
        multisample_target
            .render_display_list(&list)
            .expect("render closed strokes through native GPU path");
        let stats = multisample_target.last_display_list_stats();
        if sample_count > 1 {
            assert!(
                stats.gpu_multisample_batches > 0,
                "closed strokes must execute native triangle geometry when MSAA is available"
            );
        } else {
            assert_eq!(
                stats.gpu_multisample_batches, 0,
                "single-sample adapters must retain the CPU coverage fallback"
            );
        }

        let multisample_pixels = multisample_target
            .read_pixels()
            .expect("read closed-stroke multisample pixels");
        for (x, y) in [(32_usize, 18_usize), (32, 32), (82, 17), (74, 35), (32, 10)] {
            let offset = (y * width as usize + x) * 4;
            super::tests::assert_premultiplied_rgba_matches_cpu(
                &multisample_pixels[offset..offset + 4],
                &cpu_pixels[offset..offset + 4],
                &format!("closed stroke interior/exterior pixel ({x}, {y})"),
            );
        }
    }

    #[test]
    fn open_strokes_use_native_msaa_for_caps_joins_and_clipped_polylines() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 96;
        let height = 132;
        let clear = crate::Color::rgb(9, 13, 21);
        let caps = [
            crate::StrokeCap::Butt,
            crate::StrokeCap::Square,
            crate::StrokeCap::Round,
        ];
        let joins = [
            crate::StrokeJoin::Bevel,
            crate::StrokeJoin::Miter,
            crate::StrokeJoin::Round,
        ];
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.push_clip(crate::Rect::new(8, 4, 80, 124));

        for (cap_index, cap) in caps.into_iter().enumerate() {
            for (join_index, join) in joins.into_iter().enumerate() {
                let row = cap_index * joins.len() + join_index;
                let y = 10.0 + row as f32 * 13.0;
                let start_x = if row == 0 { 5.0 } else { 13.0 };
                let mut path = crate::Path::new();
                path.move_to(crate::Vector::new(start_x, y))
                    .line_to(crate::Vector::new(27.0, y))
                    .line_to(crate::Vector::new(35.0, y + 6.0))
                    .line_to(crate::Vector::new(48.0, y + 6.0));
                let style = crate::StrokeStyle::new(4.0)
                    .with_cap(cap)
                    .with_join(join)
                    .with_miter_limit(5.0);
                list.stroke_path(
                    path,
                    crate::Transform2D::translation(1.0, 0.0),
                    style,
                    crate::Color::rgb(231, 113, 47),
                    0.1,
                )
                .expect("record native open stroke cap/join fixture");
            }
        }
        assert!(list.pop_clip());

        let mut target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::Multisample,
        )
        .expect("create native open-stroke MSAA target");
        let sample_count = target.antialiasing_sample_count();
        target
            .render_display_list(&list)
            .expect("render open strokes through the selected GPU path");
        let stats = target.last_display_list_stats();
        if sample_count > 1 {
            assert!(
                stats.gpu_multisample_batches > 0,
                "supported open stroke caps and joins must use native MSAA geometry"
            );
            assert_eq!(
                stats.cpu_coverage_batches, 0,
                "supported opaque open strokes must not fall back to CPU coverage"
            );
        } else {
            assert_eq!(
                stats.gpu_multisample_batches, 0,
                "single-sample adapters cannot report native MSAA batches"
            );
            assert!(
                stats.cpu_coverage_batches > 0,
                "single-sample adapters must retain CPU coverage for open strokes"
            );
        }
        let gpu_pixels = target
            .read_pixels()
            .expect("read native open-stroke output");

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU stroke reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let pixel = |pixels: &[u8], x: usize, y: usize| {
            let offset = (y * width as usize + x) * 4;
            [
                pixels[offset],
                pixels[offset + 1],
                pixels[offset + 2],
                pixels[offset + 3],
            ]
        };
        for (cap_index, cap) in caps.into_iter().enumerate() {
            for join_index in 0..joins.len() {
                let row = cap_index * joins.len() + join_index;
                let y = (10.0 + row as f32 * 13.0) as usize;
                assert_eq!(
                    pixel(&gpu_pixels, 20, y),
                    pixel(&cpu_pixels, 20, y),
                    "open stroke interior differs for cap {cap:?}, join {:?}",
                    joins[join_index]
                );

                if row != 0 {
                    // The first endpoint is at x=14 after translation. A sample
                    // at x=13.5 lies outside a butt cap but inside square and round caps.
                    let cap_pixel = pixel(&gpu_pixels, 13, y);
                    let cpu_cap_pixel = pixel(&cpu_pixels, 13, y);
                    assert_eq!(
                        cap_pixel, cpu_cap_pixel,
                        "open stroke cap differs for cap {cap:?}, join {:?}",
                        joins[join_index]
                    );
                    if cap == crate::StrokeCap::Butt {
                        assert_eq!(cap_pixel, [clear.r, clear.g, clear.b, 255]);
                    } else {
                        assert_eq!(cap_pixel, [231, 113, 47, 255]);
                    }
                }
            }
        }
    }

    #[test]
    fn translucent_collinear_strokes_use_native_msaa() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 72;
        let height = 48;
        let clear = crate::Color::rgb(17, 23, 31);
        let color = crate::Color::rgba(231, 113, 47, 191);
        let caps = [
            crate::StrokeCap::Butt,
            crate::StrokeCap::Square,
            crate::StrokeCap::Round,
        ];
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);

        for (index, cap) in caps.into_iter().enumerate() {
            let y = 8.0 + index as f32 * 15.0;
            let mut path = crate::Path::new();
            path.move_to(crate::Vector::new(16.0, y))
                .line_to(crate::Vector::new(34.0, y))
                .line_to(crate::Vector::new(54.0, y));
            list.stroke_path(
                path,
                crate::Transform2D::IDENTITY,
                crate::StrokeStyle::new(6.0).with_cap(cap),
                color,
                0.1,
            )
            .expect("record translucent single-segment stroke");
        }

        let mut target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::Multisample,
        )
        .expect("create translucent stroke MSAA target");
        let sample_count = target.antialiasing_sample_count();
        target
            .render_display_list(&list)
            .expect("render translucent single-segment strokes");
        let stats = target.last_display_list_stats();
        if sample_count > 1 {
            assert!(
                stats.gpu_multisample_batches > 0,
                "supported translucent single-segment strokes should use native MSAA"
            );
            assert_eq!(
                stats.cpu_coverage_batches, 0,
                "supported translucent single-segment strokes should not use CPU coverage"
            );
        } else {
            assert_eq!(stats.gpu_multisample_batches, 0);
            assert!(
                stats.cpu_coverage_batches > 0,
                "single-sample adapters must preserve the CPU coverage fallback"
            );
        }

        let gpu_pixels = target
            .read_pixels()
            .expect("read translucent native stroke output");
        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU stroke reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        for (index, cap) in caps.into_iter().enumerate() {
            let x = 34_usize;
            let y = 8 + index * 15;
            let offset = (y * width as usize + x) * 4;
            super::tests::assert_premultiplied_rgba_matches_cpu(
                &gpu_pixels[offset..offset + 4],
                &cpu_pixels[offset..offset + 4],
                &format!("translucent {cap:?} stroke interior"),
            );
        }
    }

    #[test]
    fn antialiased_open_stroke_coverage_matches_cpu_pixels() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 96;
        let height = 132;
        let clear = crate::Color::rgb(9, 13, 21);
        let caps = [
            crate::StrokeCap::Butt,
            crate::StrokeCap::Square,
            crate::StrokeCap::Round,
        ];
        let joins = [
            crate::StrokeJoin::Bevel,
            crate::StrokeJoin::Miter,
            crate::StrokeJoin::Round,
        ];
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.push_clip(crate::Rect::new(8, 4, 80, 124));

        for (cap_index, cap) in caps.into_iter().enumerate() {
            for (join_index, join) in joins.into_iter().enumerate() {
                let row = cap_index * joins.len() + join_index;
                let y = 10.0 + row as f32 * 13.0;
                let mut path = crate::Path::new();
                path.move_to(crate::Vector::new(13.25, y + 0.25))
                    .line_to(crate::Vector::new(27.25, y + 0.25))
                    .line_to(crate::Vector::new(35.25, y + 6.25))
                    .line_to(crate::Vector::new(48.25, y + 6.25));
                let style = crate::StrokeStyle::new(4.5)
                    .with_cap(cap)
                    .with_join(join)
                    .with_miter_limit(5.0);
                list.stroke_path_aa(
                    path,
                    crate::Transform2D::translation(1.0, 0.0),
                    style,
                    crate::Color::rgba(231, 113, 47, 191),
                    0.1,
                )
                .expect("record antialiased open stroke cap/join fixture");
            }
        }
        assert!(list.pop_clip());

        let mut gpu_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create antialiased GPU stroke parity target");
        gpu_target
            .render_display_list(&list)
            .expect("render antialiased GPU stroke fallback");
        let gpu_pixels = gpu_target
            .read_pixels()
            .expect("read antialiased GPU stroke pixels");

        let mut cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create antialiased CPU stroke reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        super::tests::assert_premultiplied_rgba_matches_cpu(
            &gpu_pixels,
            &cpu_pixels,
            "antialiased open stroke cap/join coverage",
        );
    }

    #[test]
    fn display_list_coverage_runs_preserve_order_and_only_merge_adjacent_intents() {
        use super::{display_list_coverage_runs, GpuBatchCoverage, GpuDisplayListBatch};

        let batches = [
            GpuDisplayListBatch::Rectangles {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
            GpuDisplayListBatch::Triangles {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
            GpuDisplayListBatch::Triangles {
                start: 1,
                count: 1,
                coverage: GpuBatchCoverage::GpuMultisample,
            },
            GpuDisplayListBatch::Textures {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::CpuCoverage,
            },
            GpuDisplayListBatch::Rectangles {
                start: 1,
                count: 1,
                coverage: GpuBatchCoverage::CpuCoverage,
            },
            GpuDisplayListBatch::Gradients {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
        ];

        let runs: Vec<_> = display_list_coverage_runs(&batches).collect();
        assert_eq!(runs.len(), 5);
        assert_eq!(runs[0].0, GpuBatchCoverage::HardEdge);
        assert_eq!(runs[0].1, &batches[..2]);
        assert_eq!(runs[1].0, GpuBatchCoverage::GpuMultisample);
        assert_eq!(runs[1].1, &batches[2..3]);
        assert_eq!(runs[2].0, GpuBatchCoverage::CpuCoverage);
        assert_eq!(runs[2].1, &batches[3..4]);
        assert_eq!(runs[3].0, GpuBatchCoverage::CpuCoverage);
        assert_eq!(runs[3].1, &batches[4..5]);
        assert_eq!(runs[4].0, GpuBatchCoverage::HardEdge);
        assert_eq!(runs[4].1, &batches[5..]);
    }

    #[test]
    fn display_list_coverage_batch_counts_report_each_execution_intent() {
        use super::{display_list_coverage_batch_counts, GpuBatchCoverage, GpuDisplayListBatch};

        let batches = [
            GpuDisplayListBatch::Rectangles {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::HardEdge,
            },
            GpuDisplayListBatch::Triangles {
                start: 0,
                count: 2,
                coverage: GpuBatchCoverage::CpuCoverage,
            },
            GpuDisplayListBatch::Textures {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::GpuMultisample,
            },
            GpuDisplayListBatch::Gradients {
                start: 0,
                count: 1,
                coverage: GpuBatchCoverage::CpuCoverage,
            },
        ];

        assert_eq!(display_list_coverage_batch_counts(&batches), (1, 2, 1));
    }
    #[test]
    fn gpu_line_display_lists_match_cpu_pixels_for_clipped_hard_and_antialiased_lines() {
        let Some(context) = test_context() else {
            return;
        };

        let width = 96;
        let height = 64;
        let clear = crate::Color::rgb(11, 17, 25);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.push_clip(crate::Rect::new(8, 6, 80, 52));
        list.line(
            crate::Point::new(2, 10),
            crate::Point::new(88, 52),
            crate::Color::rgb(231, 91, 47),
        );
        list.line(
            crate::Point::new(18, 2),
            crate::Point::new(18, 60),
            crate::Color::rgb(43, 191, 117),
        );
        list.line_aa(
            crate::Point::new(5, 48),
            crate::Point::new(91, 13),
            crate::Color::rgba(61, 139, 239, 173),
        );
        list.line_aa(
            crate::Point::new(9, 31),
            crate::Point::new(87, 31),
            crate::Color::rgba(219, 183, 41, 207),
        );
        assert!(list.pop_clip());

        let mut gpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create GPU line parity target");
        gpu_target
            .render_display_list(&list)
            .expect("render clipped hard and antialiased GPU lines");
        let gpu_pixels = gpu_target
            .read_pixels()
            .expect("read clipped GPU line pixels");

        let mut cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create CPU line parity reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        super::tests::assert_premultiplied_rgba_matches_cpu(
            &gpu_pixels,
            &cpu_pixels,
            "clipped hard-edge and antialiased line display-list parity",
        );
    }

    #[test]
    fn gpu_multisample_diagonal_opaque_aa_line_uses_native_gpu_batch() {
        let Some(context) = test_context() else {
            return;
        };
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let width = 64;
        let height = 48;
        let clear = crate::Color::rgb(9, 17, 25);
        let line_color = crate::Color::rgb(230, 80, 40);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.push_clip(crate::Rect::new(8, 4, 48, 40));
        list.line_aa(
            crate::Point::new(-20, 42),
            crate::Point::new(80, 6),
            line_color,
        );
        assert!(list.pop_clip());

        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            width,
            height,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create 4x multisample line target");
        target
            .render_display_list(&list)
            .expect("render native multisample antialiased line");
        let stats = target.last_display_list_stats();
        assert!(
            stats.gpu_multisample_batches > 0,
            "opaque diagonal AA line should use a native MSAA batch"
        );
        assert_eq!(
            stats.cpu_coverage_batches, 0,
            "eligible opaque diagonal AA line must not use CPU coverage"
        );
        let gpu_pixels = target.read_pixels().expect("read native MSAA line output");

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU Wu-line reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut compared_pixels = 0_usize;
        let mut partially_covered_pixels = 0_usize;
        for (index, (gpu, cpu)) in gpu_pixels
            .chunks_exact(4)
            .zip(cpu_pixels.chunks_exact(4))
            .enumerate()
        {
            assert_eq!(gpu[3], 255, "opaque target alpha at pixel {index}");
            let max_difference = (0..3)
                .map(|channel| gpu[channel].abs_diff(cpu[channel]))
                .max()
                .unwrap_or(0);
            assert!(
                max_difference <= 96,
                "MSAA/Wu line shape diverged at pixel {index}: GPU={gpu:?}, CPU={cpu:?}"
            );
            if gpu[..3] != [clear.r, clear.g, clear.b]
                && gpu[..3] != [line_color.r, line_color.g, line_color.b]
            {
                partially_covered_pixels += 1;
            }
            compared_pixels += 1;
        }
        assert_eq!(compared_pixels, (width * height) as usize);
        assert!(
            partially_covered_pixels > 0,
            "native MSAA line should produce partially covered edge pixels"
        );
    }

    #[test]
    fn gpu_multisample_diagonal_aa_lines_match_cpu_across_all_directions() {
        let Some(context) = test_context() else {
            return;
        };
        let flags = context
            ._adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        if !flags.contains(
            wgpu::TextureFormatFeatureFlags::MULTISAMPLE_X4
                | wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE,
        ) {
            return;
        }

        let width = 128;
        let height = 128;
        let clear = crate::Color::rgb(9, 17, 25);
        let color = crate::Color::rgb(230, 80, 40);
        let cases = [
            (
                crate::Rect::new(4, 4, 52, 52),
                crate::Point::new(-8, 50),
                crate::Point::new(58, 8),
            ),
            (
                crate::Rect::new(68, 4, 52, 52),
                crate::Point::new(58, 8),
                crate::Point::new(126, 50),
            ),
            (
                crate::Rect::new(4, 68, 52, 52),
                crate::Point::new(58, 62),
                crate::Point::new(-8, 110),
            ),
            (
                crate::Rect::new(68, 68, 52, 52),
                crate::Point::new(126, 110),
                crate::Point::new(58, 62),
            ),
        ];
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        for (clip, start, end) in cases {
            list.push_clip(clip);
            list.line_aa(start, end, color);
            assert!(list.pop_clip());
        }

        let mut target = GpuOffscreenTarget::new_with_context_and_sample_count(
            context,
            width,
            height,
            GpuAntialiasingMode::Multisample,
            4,
        )
        .expect("create four-direction MSAA line target");
        target
            .render_display_list(&list)
            .expect("render four-direction MSAA lines");
        let stats = target.last_display_list_stats();
        assert!(
            stats.gpu_multisample_batches > 0,
            "eligible opaque diagonal lines should execute in an MSAA batch"
        );
        assert_eq!(
            stats.cpu_coverage_batches, 0,
            "eligible opaque diagonal lines must not use CPU coverage"
        );
        let gpu_pixels = target
            .read_pixels()
            .expect("read four-direction MSAA output");

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create CPU line reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut partially_covered_pixels = 0_usize;
        for (index, (gpu, cpu)) in gpu_pixels
            .chunks_exact(4)
            .zip(cpu_pixels.chunks_exact(4))
            .enumerate()
        {
            assert_eq!(gpu[3], 255, "opaque target alpha at pixel {index}");
            let max_difference = (0..3)
                .map(|channel| gpu[channel].abs_diff(cpu[channel]))
                .max()
                .unwrap_or(0);
            assert!(
                max_difference <= 96,
                "four-direction MSAA/Wu parity diverged at pixel {index}: GPU={gpu:?}, CPU={cpu:?}"
            );
            if gpu[..3] != [clear.r, clear.g, clear.b] && gpu[..3] != [color.r, color.g, color.b] {
                partially_covered_pixels += 1;
            }
        }
        assert!(
            partially_covered_pixels >= 4,
            "four clipped diagonals should produce antialiased edge pixels"
        );
    }

    #[test]
    fn gpu_execution_timing_reports_nonblocking_results_when_supported() {
        let Some(context) = test_context() else {
            return;
        };
        let mut target =
            super::GpuOffscreenTarget::new(&context, 64, 64).expect("create GPU timing target");
        let mut list = crate::DisplayList::new();
        list.clear_color(crate::Color::rgb(10, 20, 30));
        list.fill_rect(
            crate::Rect::new(4, 4, 40, 40),
            crate::Color::rgb(200, 90, 20),
        );

        // Timing is off by default and never produces a value.
        target
            .render_display_list(&list)
            .expect("render untimed frame");
        assert_eq!(target.last_gpu_execution_time_ns(), None);

        if !target.gpu_timing_supported() {
            assert!(
                !target.set_gpu_timing_enabled(true),
                "unsupported devices must report timing as disabled"
            );
            target
                .render_display_list(&list)
                .expect("render without timing");
            assert_eq!(target.wait_gpu_execution_time_ns(), None);
            return;
        }

        assert!(target.set_gpu_timing_enabled(true));
        target
            .render_display_list(&list)
            .expect("render timed frame");
        let first = target
            .wait_gpu_execution_time_ns()
            .expect("timed frame must yield a GPU execution time");
        assert!(first > 0, "GPU execution time must be positive");
        assert!(
            first < 10_000_000_000,
            "GPU execution time is implausibly large"
        );

        // Several back-to-back frames never block and keep producing results.
        for _ in 0..8 {
            target
                .render_display_list(&list)
                .expect("render repeated timed frame");
        }
        assert!(target.wait_gpu_execution_time_ns().is_some());

        // Rendering output is unaffected by timing.
        let timed = target.read_pixels().expect("read timed pixels");
        assert!(!target.set_gpu_timing_enabled(false));
        target
            .render_display_list(&list)
            .expect("render after disabling timing");
        assert_eq!(timed, target.read_pixels().expect("read untimed pixels"));
        assert_eq!(target.last_gpu_execution_time_ns(), None);
    }

    #[test]
    fn target_ids_are_unique_per_target() {
        let Some(context) = test_context() else {
            return;
        };
        let first = super::GpuOffscreenTarget::new(&context, 8, 8).expect("first target");
        let second = super::GpuOffscreenTarget::new(&context, 8, 8).expect("second target");
        assert_ne!(first.id(), second.id());
    }

    #[test]
    fn opaque_shapes_nested_clips_and_translucent_outlines_match_cpu_pixels() {
        let Some(context) = test_context() else {
            return;
        };
        let width = 64;
        let height = 48;
        let clear = crate::Color::rgb(18, 22, 34);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.fill_rect(
            crate::Rect::new(2, 2, 40, 30),
            crate::Color::rgb(230, 60, 40),
        );
        list.push_clip(crate::Rect::new(10, 6, 44, 34));
        list.fill_rect(
            crate::Rect::new(6, 10, 40, 30),
            crate::Color::rgb(40, 200, 90),
        );
        list.push_clip(crate::Rect::new(20, 14, 30, 20));
        list.fill_rect(
            crate::Rect::new(14, 8, 44, 32),
            crate::Color::rgb(50, 90, 240),
        );
        list.fill_triangle(
            crate::Point::new(16, 36),
            crate::Point::new(59, 15),
            crate::Point::new(52, 44),
            crate::Color::rgb(250, 220, 40),
        )
        .expect("record triangle");
        assert!(list.pop_clip());
        list.fill_rect(
            crate::Rect::new(30, 30, 30, 14),
            crate::Color::rgb(255, 255, 255),
        );
        assert!(list.pop_clip());
        // Translucent outlines: corners, thin (1 and 2 pixel) and clipped
        // rectangles must blend every pixel exactly once.
        list.stroke_rect(
            crate::Rect::new(1, 1, 62, 46),
            crate::Color::rgba(255, 255, 255, 200),
        );
        list.stroke_rect(
            crate::Rect::new(8, 8, 20, 12),
            crate::Color::rgba(0, 0, 0, 160),
        );
        list.stroke_rect(
            crate::Rect::new(33, 3, 1, 9),
            crate::Color::rgba(255, 0, 255, 160),
        );
        list.stroke_rect(
            crate::Rect::new(36, 3, 9, 1),
            crate::Color::rgba(255, 0, 255, 160),
        );
        list.stroke_rect(
            crate::Rect::new(36, 5, 9, 2),
            crate::Color::rgba(0, 255, 255, 160),
        );
        list.stroke_rect(
            crate::Rect::new(47, 3, 3, 3),
            crate::Color::rgba(255, 255, 0, 160),
        );
        list.push_clip(crate::Rect::new(52, 30, 8, 8));
        list.stroke_rect(
            crate::Rect::new(48, 26, 12, 12),
            crate::Color::rgba(255, 128, 0, 160),
        );
        assert!(list.pop_clip());

        let mut gpu_target = super::GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            super::GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create overlap parity target");
        gpu_target
            .render_display_list(&list)
            .expect("render overlap parity scene");
        let gpu_pixels = gpu_target.read_pixels().expect("read overlap GPU pixels");

        let mut cpu_target =
            crate::Framebuffer::new(width, height, clear).expect("create overlap CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();
        super::tests::assert_premultiplied_rgba_matches_cpu(
            &gpu_pixels,
            &cpu_pixels,
            "opaque shapes, nested clips and translucent outlines",
        );
    }

    #[test]
    fn prepared_frame_replays_identically_without_retranslation() {
        let Some(context) = test_context() else {
            return;
        };
        let (width, height) = (64_u32, 48_u32);
        let mut list = crate::DisplayList::new();
        list.clear_color(crate::Color::rgb(12, 16, 28));
        for index in 0..40_u32 {
            list.fill_rect(
                crate::Rect::new((index % 8) * 8, (index / 8) * 8, 7, 7),
                crate::Color::rgb((index * 6) as u8, 200 - (index * 4) as u8, 90),
            );
        }
        list.fill_triangle(
            crate::Point::new(4, 40),
            crate::Point::new(30, 30),
            crate::Point::new(20, 46),
            crate::Color::rgb(250, 200, 40),
        )
        .expect("record triangle");
        list.stroke_rect(
            crate::Rect::new(1, 1, 62, 46),
            crate::Color::rgba(255, 255, 255, 160),
        );

        let mut direct =
            super::GpuOffscreenTarget::new(&context, width, height).expect("create direct target");
        direct.render_display_list(&list).expect("render directly");
        let expected = direct.read_pixels().expect("read direct pixels");

        let mut target = super::GpuOffscreenTarget::new(&context, width, height)
            .expect("create prepared target");
        let frame = target.prepare_display_list(&list).expect("prepare frame");
        assert!(frame.allocated_bytes() > 0);
        assert_eq!((frame.width(), frame.height()), (width, height));
        // The prepared frame must not depend on the source list afterwards.
        drop(list);
        for _ in 0..3 {
            target
                .render_prepared_frame(&frame)
                .expect("render prepared frame");
            assert_eq!(
                target.read_pixels().expect("read prepared pixels"),
                expected
            );
            assert_eq!(target.last_display_list_stats().cpu_translation_time_ns, 0);
        }

        // A resized target must reject the stale frame instead of drawing it.
        target.resize(width + 8, height).expect("resize target");
        assert_eq!(
            target.render_prepared_frame(&frame),
            Err(super::GpuRenderError::PreparedFrameMismatch)
        );
    }

    #[test]
    fn prepared_replay_reuploads_after_other_draws_overwrite_vertex_buffers() {
        let Some(context) = test_context() else {
            return;
        };
        let scene = |seed: u32| {
            let mut list = crate::DisplayList::new();
            list.clear_color(crate::Color::rgb(8, 10, 20));
            for index in 0..30_u32 {
                list.fill_rect(
                    crate::Rect::new((index * 7 + seed) % 56, (index * 5 + seed) % 40, 8, 6),
                    crate::Color::rgb((index * 8 + seed) as u8, 120, (200 - index * 5) as u8),
                );
            }
            list.fill_triangle(
                crate::Point::new(3, 3 + seed as i32),
                crate::Point::new(40, 10),
                crate::Point::new(20, 44),
                crate::Color::rgb(240, 200, 30),
            )
            .expect("record triangle");
            list
        };
        let (list_a, list_b) = (scene(0), scene(11));
        let render_direct = |list: &crate::DisplayList| {
            let mut target =
                super::GpuOffscreenTarget::new(&context, 64, 48).expect("direct target");
            target.render_display_list(list).expect("direct render");
            target.read_pixels().expect("direct pixels")
        };
        let (expected_a, expected_b) = (render_direct(&list_a), render_direct(&list_b));
        assert_ne!(expected_a, expected_b);

        let mut target = super::GpuOffscreenTarget::new(&context, 64, 48).expect("target");
        let frame_a = target.prepare_display_list(&list_a).expect("prepare A");
        let frame_b = target.prepare_display_list(&list_b).expect("prepare B");
        let check = |target: &mut super::GpuOffscreenTarget<'_>, expected: &Vec<u8>, what: &str| {
            assert_eq!(
                &target.read_pixels().expect("read pixels"),
                expected,
                "{what}"
            );
        };
        target.render_prepared_frame(&frame_a).expect("A first");
        check(&mut target, &expected_a, "A first upload");
        target.render_prepared_frame(&frame_a).expect("A replay");
        check(&mut target, &expected_a, "A replay skips upload");
        target.render_prepared_frame(&frame_b).expect("B");
        check(&mut target, &expected_b, "B replaces A");
        target.render_prepared_frame(&frame_a).expect("A again");
        check(&mut target, &expected_a, "A after B re-uploads");
        target.render_display_list(&list_b).expect("direct B");
        check(&mut target, &expected_b, "direct render");
        target
            .render_prepared_frame(&frame_a)
            .expect("A after direct");
        check(&mut target, &expected_a, "A after direct render re-uploads");
    }
    #[test]
    fn gpu_mixed_transformed_textured_gradient_and_translucent_scene_matches_cpu_order() {
        let Some(context) = test_context() else {
            return;
        };

        let (width, height) = (80_u32, 60_u32);
        let clear = crate::Color::rgb(13, 19, 27);
        let texture = Arc::new(
            crate::Texture::new(
                3,
                2,
                vec![
                    crate::Color::rgb(240, 40, 30),
                    crate::Color::rgb(30, 220, 70),
                    crate::Color::rgb(40, 80, 240),
                    crate::Color::rgb(230, 190, 30),
                    crate::Color::rgb(190, 40, 210),
                    crate::Color::rgb(30, 210, 220),
                ],
            )
            .expect("create mixed-scene texture"),
        );
        let gradient = crate::Gradient::new(vec![
            crate::GradientStop {
                position: 0.0,
                color: crate::Color::rgba(240, 50, 20, 190),
            },
            crate::GradientStop {
                position: 0.5,
                color: crate::Color::rgba(30, 210, 80, 150),
            },
            crate::GradientStop {
                position: 1.0,
                color: crate::Color::rgba(40, 70, 240, 210),
            },
        ])
        .expect("create mixed-scene gradient");

        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        // Start with an opaque backdrop so this fixture isolates the
        // translucent overlay order instead of comparing transparent-target
        // alpha behavior at the first covered pixel.
        list.fill_rect(
            crate::Rect::new(4, 5, 42, 31),
            crate::Color::rgb(220, 80, 40),
        );
        list.push_clip(crate::Rect::new(8, 7, 62, 45));
        assert!(list.push_transform(crate::Transform2D::around(
            crate::Vector::new(34.0, 27.0),
            crate::Transform2D::rotation(0.23).then(crate::Transform2D::scale(1.1, 0.85)),
        )));
        list.fill_rounded_rect(
            crate::Rect::new(12, 12, 34, 24),
            5,
            crate::Color::rgba(40, 170, 230, 175),
        )
        .expect("record transformed rounded rectangle");
        list.fill_linear_gradient(
            crate::Rect::new(23, 18, 30, 20),
            crate::Vector::new(23.0, 18.0),
            crate::Vector::new(53.0, 38.0),
            gradient,
        );
        list.draw_shared_texture(
            Arc::clone(&texture),
            crate::Rect::new(35, 22, 18, 12),
            crate::texture::TextureFilter::Bilinear,
        );
        list.fill_triangle(
            crate::Point::new(17, 40),
            crate::Point::new(48, 34),
            crate::Point::new(38, 51),
            crate::Color::rgba(240, 210, 40, 185),
        )
        .expect("record transformed triangle");
        assert!(list.pop_transform());
        assert!(list.pop_clip());
        list.fill_rect(
            crate::Rect::new(45, 28, 27, 21),
            crate::Color::rgba(210, 40, 160, 125),
        );

        let mut cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create CPU mixed-scene reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut gpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create GPU mixed-scene target");
        gpu_target
            .render_display_list(&list)
            .expect("render mixed scene");
        let gpu_pixels = gpu_target.read_pixels().expect("read mixed-scene pixels");
        assert_eq!(gpu_pixels.len(), cpu_pixels.len());
        for (pixel_index, (gpu, cpu)) in gpu_pixels
            .chunks_exact(4)
            .zip(cpu_pixels.chunks_exact(4))
            .enumerate()
        {
            for channel in 0..3 {
                let expected = ((u16::from(cpu[channel]) * u16::from(cpu[3]) + 127) / 255) as u8;
                let difference = gpu[channel].abs_diff(expected);
                // This fixture intentionally layers several translucent UNorm
                // draws; allow small backend blend-rounding differences while
                // the dedicated compositing tests keep their stricter parity.
                assert!(
                    difference <= 12,
                    "mixed scene pixel {pixel_index}, channel {channel}: GPU={} CPU-premultiplied={} (difference {difference})",
                    gpu[channel],
                    expected,
                );
            }
            assert!(
                gpu[3].abs_diff(cpu[3]) <= 1,
                "mixed scene pixel {pixel_index}: GPU alpha={} CPU alpha={}",
                gpu[3],
                cpu[3],
            );
        }
    }

    #[test]
    fn nested_integral_rectangular_path_clips_stay_gpu_native_and_match_cpu() {
        let Some(context) = test_context() else {
            return;
        };
        let (width, height) = (36, 28);
        let clear = crate::Color::rgb(11, 17, 23);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        list.fill_rect(
            crate::Rect::new(0, 0, width, height),
            crate::Color::rgb(30, 60, 90),
        );

        let mut outer = crate::Path::new();
        outer
            .move_to(crate::Vector::new(4.0, 2.0))
            .line_to(crate::Vector::new(30.0, 2.0))
            .line_to(crate::Vector::new(30.0, 24.0))
            .line_to(crate::Vector::new(4.0, 24.0))
            .close();
        list.push_clip_path(
            outer,
            crate::Transform2D::around(
                crate::Vector::new(17.0, 13.0),
                crate::Transform2D::rotation(core::f32::consts::FRAC_PI_2),
            ),
            0.25,
            crate::ClipFillRule::NonZero,
        )
        .expect("record outer rectangular path clip");
        list.fill_rect(
            crate::Rect::new(1, 1, 34, 26),
            crate::Color::rgb(220, 40, 30),
        );

        let mut inner = crate::Path::new();
        inner
            .move_to(crate::Vector::new(4.0, 4.0))
            .line_to(crate::Vector::new(25.0, 4.0))
            .line_to(crate::Vector::new(25.0, 19.0))
            .line_to(crate::Vector::new(4.0, 19.0))
            .close();
        list.push_clip_path(
            inner,
            crate::Transform2D::IDENTITY,
            0.25,
            crate::ClipFillRule::EvenOdd,
        )
        .expect("record nested rectangular path clip");
        list.fill_rect(
            crate::Rect::new(6, 4, 25, 20),
            crate::Color::rgb(30, 190, 230),
        );
        let texture = Arc::new(
            crate::Texture::new(
                2,
                2,
                vec![
                    crate::Color::rgb(240, 40, 30),
                    crate::Color::rgb(30, 220, 70),
                    crate::Color::rgb(40, 80, 240),
                    crate::Color::rgb(230, 190, 30),
                ],
            )
            .expect("create clipped texture fixture"),
        );
        list.draw_shared_texture(
            Arc::clone(&texture),
            crate::Rect::new(20, 14, 10, 10),
            crate::texture::TextureFilter::Nearest,
        );
        let gradient = crate::Gradient::new(vec![
            crate::GradientStop {
                position: 0.0,
                color: crate::Color::rgb(245, 35, 25),
            },
            crate::GradientStop {
                position: 1.0,
                color: crate::Color::rgb(15, 55, 235),
            },
        ])
        .expect("create clipped gradient fixture");
        list.fill_linear_gradient(
            crate::Rect::new(18, 11, 12, 10),
            crate::Vector::new(18.0, 11.0),
            crate::Vector::new(30.0, 21.0),
            gradient,
        );
        list.fill_triangle(
            crate::Point::new(20, 12),
            crate::Point::new(30, 13),
            crate::Point::new(24, 23),
            crate::Color::rgb(245, 210, 35),
        )
        .expect("record triangle under nested rectangular path clips");
        assert!(list.pop_clip_path());
        list.fill_rect(
            crate::Rect::new(5, 3, 26, 22),
            crate::Color::rgb(180, 50, 210),
        );
        assert!(list.pop_clip_path());
        list.fill_rect(crate::Rect::new(0, 0, 3, 3), crate::Color::WHITE);

        let mut cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create nested path-clip CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut gpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create nested path-clip GPU target");
        gpu_target
            .render_display_list(&list)
            .expect("render nested path clips");
        let stats = gpu_target.last_display_list_stats();
        assert_eq!(
            stats.texture_quads, 1,
            "only the explicit texture draw should produce a GPU texture quad; path clips must not upload a full-frame CPU image"
        );
        assert_eq!(
            stats.gradient_instances, 1,
            "gradient draws under rectangular path clips must remain native GPU gradients"
        );
        assert!(
            stats.rectangle_instances >= 3,
            "clipped fills should be emitted as native GPU rectangle instances"
        );
        super::tests::assert_premultiplied_rgba_matches_cpu(
            &gpu_target
                .read_pixels()
                .expect("read nested path-clip GPU pixels"),
            &cpu_pixels,
            "nested integral rectangular path clips",
        );
    }

    #[test]
    fn non_rectangular_path_clips_keep_the_cpu_mask_fallback() {
        let Some(context) = test_context() else {
            return;
        };
        let (width, height) = (28, 22);
        let clear = crate::Color::rgb(7, 11, 19);
        let mut list = crate::DisplayList::new();
        list.clear_color(clear);
        let mut triangle = crate::Path::new();
        triangle
            .move_to(crate::Vector::new(3.0, 3.0))
            .line_to(crate::Vector::new(25.0, 5.0))
            .line_to(crate::Vector::new(13.0, 20.0))
            .close();
        list.push_clip_path(
            triangle,
            crate::Transform2D::IDENTITY,
            0.25,
            crate::ClipFillRule::NonZero,
        )
        .expect("record triangular path clip");
        list.fill_rect(
            crate::Rect::new(0, 0, width, height),
            crate::Color::rgba(220, 70, 30, 180),
        );
        assert!(list.pop_clip_path());

        let mut cpu_target = crate::Framebuffer::new(width, height, clear)
            .expect("create triangular path-clip CPU reference");
        crate::DisplayListRenderer::new().replay(&list, &mut cpu_target);
        let cpu_pixels: Vec<u8> = cpu_target
            .pixels()
            .iter()
            .flat_map(|pixel| [pixel.r, pixel.g, pixel.b, pixel.a])
            .collect();

        let mut gpu_target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create triangular path-clip GPU target");
        gpu_target
            .render_display_list(&list)
            .expect("render triangular path clip");
        assert_eq!(
            gpu_target.last_display_list_stats().texture_quads,
            1,
            "non-rectangular path clips must keep the established CPU mask fallback"
        );
        super::tests::assert_premultiplied_rgba_matches_cpu(
            &gpu_target
                .read_pixels()
                .expect("read triangular path-clip GPU pixels"),
            &cpu_pixels,
            "non-rectangular path clip fallback",
        );
    }
}
