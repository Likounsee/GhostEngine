//! Application-facing CPU/GPU selection for native 2D applications.
//!
//! The common callback records one DisplayList per frame. GhostEngine then
//! executes that list through either the CPU renderer or the GPU renderer.
//! Auto mode performs a short, conservative startup benchmark and defaults to
//! CPU unless the GPU path is measurably faster.

use std::{sync::Arc, time::Instant};

use crate::{
    gpu::{GpuContext, GpuOffscreenTarget, GpuRequestOptions},
    Color, DisplayList, FontFace, Framebuffer, GpuAdapterInfo, Gradient, GradientStop, Path,
    Point, Rect, StrokeStyle, Texture, TextureFilter, Transform2D, Vector,
};
#[cfg(feature = "gpu-native-window")]
use crate::{
    native_window::{NativeWindowError, NativeWindowSurface},
    HostRunControl, HostWindowConfig, NativeClipboard,
};

/// Backend policy for a native GhostEngine application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuAccelerationMode {
    /// Benchmark a representative 2D workload and select GPU only when it wins.
    /// CPU remains the automatic fallback when the GPU is unavailable or slower.
    #[default]
    Auto,
    /// Keep the software renderer active without initializing WGPU.
    Cpu,
    /// Require the GPU renderer. Initialization or rendering errors are returned.
    Gpu,
}

/// Configuration for the application-facing CPU/GPU renderer selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuAccelerationConfig {
    /// Requested backend policy.
    pub mode: GpuAccelerationMode,
    /// Adapter selection options used by the GPU renderer.
    pub gpu: GpuRequestOptions,
}

impl Default for GpuAccelerationConfig {
    fn default() -> Self {
        Self {
            mode: GpuAccelerationMode::Auto,
            gpu: GpuRequestOptions::default(),
        }
    }
}

impl GpuAccelerationConfig {
    /// Creates a configuration for the requested backend policy.
    #[must_use]
    pub const fn new(mode: GpuAccelerationMode) -> Self {
        Self {
            mode,
            gpu: GpuRequestOptions {
                power_preference: crate::GpuPowerPreference::HighPerformance,
                force_fallback_adapter: false,
            },
        }
    }

    /// Overrides adapter preference and fallback-adapter selection.
    #[must_use]
    pub const fn with_gpu_options(mut self, gpu: GpuRequestOptions) -> Self {
        self.gpu = gpu;
        self
    }
}

/// Backend selected for the current application run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuAccelerationBackend {
    Cpu,
    Gpu,
}

/// Version of the Auto benchmark. Bump it whenever the scenes or the decision
/// rule change so applications discard decisions cached by an older engine.
pub const ACCELERATION_PROBE_VERSION: u32 = 3;

/// CPU and GPU timing of one representative 2D workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAccelerationSceneReport {
    pub name: &'static str,
    /// Median CPU display-list replay time, in nanoseconds.
    pub cpu_median_ns: u64,
    /// Median GPU frame time (CPU translation + submission + GPU execution).
    pub gpu_median_ns: u64,
    /// Median CPU time spent translating the display list for the GPU.
    /// Zero when timestamp queries are unavailable.
    pub gpu_translation_median_ns: u64,
    /// Median CPU time spent preparing resources, encoding and submitting.
    /// Zero when timestamp queries are unavailable.
    pub gpu_submit_median_ns: u64,
    /// Median GPU execution time from timestamp queries, when supported.
    pub gpu_execution_median_ns: Option<u64>,
}

/// Result of the automatic startup decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAccelerationReport {
    pub backend: GpuAccelerationBackend,
    pub adapter: Option<GpuAdapterInfo>,
    /// Sum of the per-scene median CPU replay times, in nanoseconds.
    pub cpu_median_ns: Option<u64>,
    /// Sum of the per-scene median GPU frame times, in nanoseconds.
    /// Includes CPU translation/preparation/submission and GPU execution.
    pub gpu_median_ns: Option<u64>,
    /// Per-scene timings; empty when no benchmark ran.
    pub scenes: Vec<GpuAccelerationSceneReport>,
    /// True when the decision came from an application-provided cache.
    pub from_cache: bool,
    /// Human-readable reason for the selected backend.
    pub reason: String,
}

impl GpuAccelerationReport {
    fn cpu(reason: impl Into<String>) -> Self {
        Self {
            backend: GpuAccelerationBackend::Cpu,
            adapter: None,
            cpu_median_ns: None,
            gpu_median_ns: None,
            scenes: Vec::new(),
            from_cache: false,
            reason: reason.into(),
        }
    }

    fn cpu_with_adapter(adapter: GpuAdapterInfo, reason: impl Into<String>) -> Self {
        Self {
            adapter: Some(adapter),
            ..Self::cpu(reason)
        }
    }
}

/// A benchmark decision an application may persist between runs.
///
/// GhostEngine never reads or writes files for this: the application owns
/// storage (location, format, lifetime). Serialize with [`Self::serialize`],
/// store it wherever appropriate and pass it back through
/// [`run_with_acceleration_control_cached`]. The cache is honored only while
/// the adapter identity, driver, backend and [`ACCELERATION_PROBE_VERSION`]
/// all match; otherwise the benchmark runs again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAccelerationCache {
    pub probe_version: u32,
    pub adapter_name: String,
    pub vendor: u32,
    pub device: u32,
    pub driver: String,
    pub driver_info: String,
    pub backend_name: String,
    pub selected: GpuAccelerationBackend,
    pub cpu_median_ns: u64,
    pub gpu_median_ns: u64,
    /// Seconds since the Unix epoch when the benchmark ran; zero when unknown
    /// (entries written before this field existed).
    pub measured_at_unix_secs: u64,
    /// Optional re-probe policy owned by the application and not serialized.
    /// When set, an entry older than this (or of unknown age) is ignored and
    /// the benchmark runs again.
    pub max_age: Option<std::time::Duration>,
}

impl GpuAccelerationCache {
    /// Returns the entry with a re-probe policy: after `max_age` the stored
    /// decision is no longer honored, so driver updates that keep the same
    /// version strings or thermal/power changes eventually get re-measured.
    #[must_use]
    pub fn with_max_age(mut self, max_age: std::time::Duration) -> Self {
        self.max_age = Some(max_age);
        self
    }

    /// True when no `max_age` is set, or the entry is younger than it.
    #[must_use]
    pub fn is_fresh(&self) -> bool {
        self.is_fresh_at(Self::now_unix_secs())
    }

    fn is_fresh_at(&self, now: u64) -> bool {
        match self.max_age {
            None => true,
            Some(max_age) => {
                self.measured_at_unix_secs != 0
                    && now.saturating_sub(self.measured_at_unix_secs) <= max_age.as_secs()
            }
        }
    }

    fn now_unix_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs())
    }

    /// Builds a cache entry from a report that ran the benchmark on a real
    /// adapter. Returns `None` for reports without a measured decision.
    #[must_use]
    pub fn from_report(report: &GpuAccelerationReport) -> Option<Self> {
        let adapter = report.adapter.as_ref()?;
        if report.scenes.is_empty() || report.from_cache {
            return None;
        }
        Some(Self {
            probe_version: ACCELERATION_PROBE_VERSION,
            adapter_name: adapter.name.clone(),
            vendor: adapter.vendor,
            device: adapter.device,
            driver: adapter.driver.clone(),
            driver_info: adapter.driver_info.clone(),
            backend_name: adapter.backend.clone(),
            selected: report.backend,
            cpu_median_ns: report.cpu_median_ns?,
            gpu_median_ns: report.gpu_median_ns?,
            measured_at_unix_secs: Self::now_unix_secs(),
            max_age: None,
        })
    }

    /// True when this entry was measured on the same adapter, driver and
    /// backend, with the same benchmark version.
    #[must_use]
    pub fn matches(&self, adapter: &GpuAdapterInfo) -> bool {
        self.probe_version == ACCELERATION_PROBE_VERSION
            && self.is_fresh()
            && self.adapter_name == adapter.name
            && self.vendor == adapter.vendor
            && self.device == adapter.device
            && self.driver == adapter.driver
            && self.driver_info == adapter.driver_info
            && self.backend_name == adapter.backend
    }

    /// Serializes to a small `key=value` text block (one pair per line).
    #[must_use]
    pub fn serialize(&self) -> String {
        let clean = |value: &str| value.replace(['\n', '\r'], " ");
        format!(
            "probe_version={}\nadapter_name={}\nvendor={}\ndevice={}\ndriver={}\ndriver_info={}\nbackend={}\nselected={}\ncpu_ns={}\ngpu_ns={}\nmeasured_at={}\n",
            self.probe_version,
            clean(&self.adapter_name),
            self.vendor,
            self.device,
            clean(&self.driver),
            clean(&self.driver_info),
            clean(&self.backend_name),
            match self.selected {
                GpuAccelerationBackend::Cpu => "cpu",
                GpuAccelerationBackend::Gpu => "gpu",
            },
            self.cpu_median_ns,
            self.gpu_median_ns,
            self.measured_at_unix_secs,
        )
    }

    /// Parses text produced by [`Self::serialize`]. Any malformed or
    /// incomplete input returns `None`, which simply triggers a new benchmark.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut fields = std::collections::HashMap::new();
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            fields.insert(key.trim(), value.to_owned());
        }
        let get = |key: &str| fields.get(key).cloned();
        Some(Self {
            probe_version: get("probe_version")?.parse().ok()?,
            adapter_name: get("adapter_name")?,
            vendor: get("vendor")?.parse().ok()?,
            device: get("device")?.parse().ok()?,
            driver: get("driver")?,
            driver_info: get("driver_info")?,
            backend_name: get("backend")?,
            selected: match get("selected")?.as_str() {
                "cpu" => GpuAccelerationBackend::Cpu,
                "gpu" => GpuAccelerationBackend::Gpu,
                _ => return None,
            },
            cpu_median_ns: get("cpu_ns")?.parse().ok()?,
            gpu_median_ns: get("gpu_ns")?.parse().ok()?,
            measured_at_unix_secs: get("measured_at").and_then(|v| v.parse().ok()).unwrap_or(0),
            max_age: None,
        })
    }
}

/// Runs a native window with one DisplayList-based drawing callback.
///
/// Applications build the same DisplayList regardless of the selected
/// backend. Auto is the default; Cpu forces software rendering; Gpu requires
/// hardware rendering. Auto runs a bounded startup benchmark and selects GPU
/// only with at least a 10% margin, falling back to CPU otherwise.
/// If Auto selects GPU but a surface-compatible adapter cannot be initialized
/// before the first frame, the window is reopened through the CPU host.
///
/// The callback is invoked once per requested frame. It should record the
/// complete frame, including its background clear when required. GPU readback
/// is never performed for presentation.
#[cfg(feature = "gpu-native-window")]
pub fn run_with_acceleration_control<F>(
    config: HostWindowConfig,
    acceleration: GpuAccelerationConfig,
    draw: F,
) -> Result<GpuAccelerationReport, NativeWindowError>
where
    F: FnMut(&mut DisplayList, Vec<crate::HostEvent>, &mut NativeClipboard) -> HostRunControl,
{
    run_with_acceleration_control_cached(config, acceleration, None, draw)
}

/// Same as [`run_with_acceleration_control`], but `Auto` mode reuses an
/// application-provided decision when `cache` matches the current adapter,
/// driver, backend and benchmark version, skipping the startup benchmark.
///
/// The returned report carries `from_cache` and, when a benchmark ran,
/// per-scene timings; build a new cache entry with
/// [`GpuAccelerationCache::from_report`] and store it wherever the
/// application keeps its settings. GhostEngine itself never touches the
/// file system.
#[cfg(feature = "gpu-native-window")]
pub fn run_with_acceleration_control_cached<F>(
    config: HostWindowConfig,
    acceleration: GpuAccelerationConfig,
    cache: Option<&GpuAccelerationCache>,
    mut draw: F,
) -> Result<GpuAccelerationReport, NativeWindowError>
where
    F: FnMut(&mut DisplayList, Vec<crate::HostEvent>, &mut NativeClipboard) -> HostRunControl,
{
    let mut report = match acceleration.mode {
        GpuAccelerationMode::Cpu => GpuAccelerationReport::cpu("CPU selected by configuration"),
        GpuAccelerationMode::Gpu => GpuAccelerationReport {
            backend: GpuAccelerationBackend::Gpu,
            reason: "GPU forced by configuration".to_owned(),
            ..GpuAccelerationReport::cpu("")
        },
        GpuAccelerationMode::Auto => probe_gpu(acceleration.gpu, cache),
    };

    match report.backend {
        GpuAccelerationBackend::Cpu => {
            run_cpu(config, &mut draw)?;
        }
        GpuAccelerationBackend::Gpu => {
            let mut first_frame_started = false;
            let mut used_adapter: Option<GpuAdapterInfo> = None;
            let gpu_result = NativeWindowSurface::run_gpu_with_config_control(
                clone_window_config(&config),
                acceleration.gpu,
                |target, events, clipboard| {
                    first_frame_started = true;
                    if used_adapter.is_none() {
                        used_adapter = Some(target.adapter_info().clone());
                    }
                    let mut display_list = DisplayList::new();
                    let control = draw(&mut display_list, events, clipboard);
                    if !matches!(&control, HostRunControl::Exit) {
                        target.render_display_list(&display_list)?;
                    }
                    Ok(control)
                },
            );

            if report.adapter.is_none() {
                report.adapter = used_adapter;
            }
            if let Err(error) = gpu_result {
                // A failed GPU startup can safely fall back before the
                // application callback has run. After the first callback,
                // replaying it on CPU could duplicate application side effects.
                if acceleration.mode == GpuAccelerationMode::Auto && !first_frame_started {
                    report.backend = GpuAccelerationBackend::Cpu;
                    report.reason =
                        format!("GPU startup failed before the first frame; CPU fallback: {error}");
                    run_cpu(config, &mut draw)?;
                } else {
                    return Err(error);
                }
            }
        }
    }

    Ok(report)
}

#[cfg(feature = "gpu-native-window")]
fn clone_window_config(config: &HostWindowConfig) -> HostWindowConfig {
    HostWindowConfig {
        title: config.title.clone(),
        width: config.width,
        height: config.height,
        resizable: config.resizable,
    }
}

#[cfg(feature = "gpu-native-window")]
fn run_cpu<F>(config: HostWindowConfig, draw: &mut F) -> Result<(), NativeWindowError>
where
    F: FnMut(&mut DisplayList, Vec<crate::HostEvent>, &mut NativeClipboard) -> HostRunControl,
{
    NativeWindowSurface::run_with_config_control(config, |framebuffer, events, clipboard| {
        let mut display_list = DisplayList::new();
        let control = draw(&mut display_list, events, clipboard);
        if !matches!(&control, HostRunControl::Exit) {
            display_list.replay(framebuffer);
        }
        control
    })
}

const PROBE_WIDTH: u32 = 640;
const PROBE_HEIGHT: u32 = 360;
const PROBE_WARMUP_FRAMES: usize = 2;
const PROBE_SAMPLE_FRAMES: usize = 7;
const GPU_REQUIRED_MARGIN_PERCENT: u128 = 10;
/// A scene counts as pathological on GPU only when it is more than this many
/// times slower than CPU *and* loses at least `MIN_SCENE_LOSS_NS` per frame.
/// The absolute floor keeps cheap scenes (a few tens of microseconds, far below
/// a frame budget) from vetoing a GPU that is much faster overall.
const MAX_SCENE_SLOWDOWN: u128 = 2;
const MIN_SCENE_LOSS_NS: u64 = 1_000_000;
/// Parity guard: mean of the per-pixel maximum channel difference (0..=255).
const MAX_MEAN_CHANNEL_DIFF_X100: u64 = 300;
/// Parity guard: share of pixels (in 1/10000) differing by more than 32/255.
const MAX_LARGE_DIFF_PER_10000: u64 = 400;

/// Runs the Auto decision: optional cache lookup, then a multi-workload
/// CPU-vs-GPU benchmark with a pixel-parity guard.
///
/// This is also useful on its own (for example to pre-compute a cache entry
/// in a settings screen). It never reads or writes files.
#[must_use]
pub fn probe_gpu_acceleration(options: GpuRequestOptions) -> GpuAccelerationReport {
    probe_gpu(options, None)
}

/// Like [`probe_gpu_acceleration`], but reuses `cache` when it matches the
/// current adapter, driver, backend and [`ACCELERATION_PROBE_VERSION`].
#[must_use]
pub fn probe_gpu_acceleration_cached(
    options: GpuRequestOptions,
    cache: Option<&GpuAccelerationCache>,
) -> GpuAccelerationReport {
    probe_gpu(options, cache)
}

fn probe_gpu(
    options: GpuRequestOptions,
    cache: Option<&GpuAccelerationCache>,
) -> GpuAccelerationReport {
    let context = match crate::gpu::block_on(GpuContext::request(options)) {
        Ok(context) => context,
        Err(error) => {
            return GpuAccelerationReport::cpu(format!("GPU unavailable: {error}"));
        }
    };
    decide_with_context(&context, options, cache)
}

/// Runs the Auto decision on an already created context so callers that go
/// on to render (such as `Renderer`) reuse the same device.
pub(crate) fn decide_with_context(
    context: &GpuContext,
    options: GpuRequestOptions,
    cache: Option<&GpuAccelerationCache>,
) -> GpuAccelerationReport {
    let adapter = context.adapter_info().clone();

    if adapter.device_type.eq_ignore_ascii_case("cpu") && !options.force_fallback_adapter {
        return GpuAccelerationReport::cpu_with_adapter(
            adapter,
            "software adapter detected; keeping CPU renderer",
        );
    }

    if let Some(cache) = cache {
        if cache.matches(&adapter) {
            return GpuAccelerationReport {
                backend: cache.selected,
                adapter: Some(adapter),
                cpu_median_ns: Some(cache.cpu_median_ns),
                gpu_median_ns: Some(cache.gpu_median_ns),
                scenes: Vec::new(),
                from_cache: true,
                reason: "decision reused from application cache (same adapter, driver and benchmark version)"
                    .to_owned(),
            };
        }
    }

    benchmark_with_context(context, adapter)
}

fn benchmark_with_context(context: &GpuContext, adapter: GpuAdapterInfo) -> GpuAccelerationReport {
    let fail = |adapter: GpuAdapterInfo, reason: String| {
        GpuAccelerationReport::cpu_with_adapter(adapter, reason)
    };

    let mut target = match GpuOffscreenTarget::new(context, PROBE_WIDTH, PROBE_HEIGHT) {
        Ok(target) => target,
        Err(error) => {
            return fail(
                adapter,
                format!("GPU target initialization failed: {error}"),
            );
        }
    };
    let mut framebuffer = match Framebuffer::new(PROBE_WIDTH, PROBE_HEIGHT, Color::BLACK) {
        Ok(framebuffer) => framebuffer,
        Err(error) => return fail(adapter, format!("CPU benchmark target failed: {error}")),
    };
    let timestamp_timing = target.set_gpu_timing_enabled(true);

    let mut scenes = Vec::new();
    let mut mismatch: Option<String> = None;
    for (name, display_list) in probe_scenes() {
        for _ in 0..PROBE_WARMUP_FRAMES {
            display_list.replay(&mut framebuffer);
            if target.render_display_list(&display_list).is_err() {
                return fail(
                    adapter,
                    format!("GPU benchmark render failed in scene '{name}'"),
                );
            }
            if !sync_gpu(&mut target, timestamp_timing) {
                return fail(adapter, "GPU benchmark synchronization failed".to_owned());
            }
        }

        let mut cpu_samples = Vec::with_capacity(PROBE_SAMPLE_FRAMES);
        let mut gpu_samples = Vec::with_capacity(PROBE_SAMPLE_FRAMES);
        let mut translation_samples = Vec::with_capacity(PROBE_SAMPLE_FRAMES);
        let mut submit_samples = Vec::with_capacity(PROBE_SAMPLE_FRAMES);
        let mut execution_samples = Vec::with_capacity(PROBE_SAMPLE_FRAMES);
        for _ in 0..PROBE_SAMPLE_FRAMES {
            let cpu_started = Instant::now();
            display_list.replay(&mut framebuffer);
            cpu_samples.push(elapsed_ns(cpu_started));

            let gpu_started = Instant::now();
            if target.render_display_list(&display_list).is_err() {
                return fail(
                    adapter,
                    format!("GPU benchmark render failed in scene '{name}'"),
                );
            }
            let gpu_total_ns = if timestamp_timing {
                let stats = target.last_display_list_stats();
                match target.wait_gpu_execution_time_ns() {
                    Some(execution_ns) => {
                        translation_samples.push(stats.cpu_translation_time_ns);
                        submit_samples.push(stats.cpu_prepare_encode_submit_time_ns);
                        execution_samples.push(execution_ns);
                        stats
                            .cpu_translation_time_ns
                            .saturating_add(stats.cpu_prepare_encode_submit_time_ns)
                            .saturating_add(execution_ns)
                    }
                    None => {
                        if target.read_pixels().is_err() {
                            return fail(
                                adapter,
                                "GPU benchmark synchronization failed".to_owned(),
                            );
                        }
                        elapsed_ns(gpu_started)
                    }
                }
            } else {
                // Without timestamp queries the estimate includes readback and
                // is therefore conservative.
                if target.read_pixels().is_err() {
                    return fail(adapter, "GPU benchmark synchronization failed".to_owned());
                }
                elapsed_ns(gpu_started)
            };
            gpu_samples.push(gpu_total_ns);
        }

        // Parity guard on the last frame of every scene: a driver or backend
        // that renders visibly different output must never be auto-selected.
        match target.read_pixels() {
            Ok(gpu_pixels) => {
                if mismatch.is_none() {
                    if let Some(detail) = parity_violation(framebuffer.pixels(), &gpu_pixels) {
                        mismatch = Some(format!("scene '{name}': {detail}"));
                    }
                }
            }
            Err(_) => return fail(adapter, "GPU benchmark readback failed".to_owned()),
        }

        scenes.push(GpuAccelerationSceneReport {
            name,
            cpu_median_ns: median(cpu_samples).unwrap_or(u64::MAX),
            gpu_median_ns: median(gpu_samples).unwrap_or(u64::MAX),
            gpu_translation_median_ns: median(translation_samples).unwrap_or(0),
            gpu_submit_median_ns: median(submit_samples).unwrap_or(0),
            gpu_execution_median_ns: median(execution_samples),
        });
    }

    let cpu_total = scenes
        .iter()
        .fold(0u64, |a, s| a.saturating_add(s.cpu_median_ns));
    let gpu_total = scenes
        .iter()
        .fold(0u64, |a, s| a.saturating_add(s.gpu_median_ns));
    let slowest = scenes
        .iter()
        .find(|scene| scene_is_pathological(scene.cpu_median_ns, scene.gpu_median_ns))
        .map(|scene| scene.name);

    let (backend, reason) = if let Some(detail) = mismatch {
        (
            GpuAccelerationBackend::Cpu,
            format!("GPU output differs from CPU reference ({detail}); keeping CPU renderer"),
        )
    } else if let Some(name) = slowest {
        (
            GpuAccelerationBackend::Cpu,
            format!("GPU is more than {MAX_SCENE_SLOWDOWN}x and 1 ms slower than CPU on scene '{name}'; keeping CPU renderer"),
        )
    } else if gpu_is_fast_enough(cpu_total, gpu_total) {
        (
            GpuAccelerationBackend::Gpu,
            "GPU is at least 10% faster than CPU across the benchmark scenes, with matching output"
                .to_owned(),
        )
    } else {
        (
            GpuAccelerationBackend::Cpu,
            "GPU did not beat CPU replay by the required 10% margin across the benchmark scenes"
                .to_owned(),
        )
    };

    GpuAccelerationReport {
        backend,
        adapter: Some(adapter),
        cpu_median_ns: Some(cpu_total),
        gpu_median_ns: Some(gpu_total),
        scenes,
        from_cache: false,
        reason,
    }
}

fn sync_gpu(target: &mut GpuOffscreenTarget, timestamp_timing: bool) -> bool {
    if timestamp_timing {
        let _ = target.wait_gpu_execution_time_ns();
        true
    } else {
        target.read_pixels().is_ok()
    }
}

/// Compares CPU pixels with tightly packed GPU RGBA bytes. Probe scenes start
/// with an opaque clear, so both sides are opaque and directly comparable.
fn parity_violation(cpu: &[Color], gpu: &[u8]) -> Option<String> {
    if gpu.len() != cpu.len() * 4 {
        return Some("readback size mismatch".to_owned());
    }
    let mut diff_sum = 0u64;
    let mut large = 0u64;
    for (pixel, bytes) in cpu.iter().zip(gpu.chunks_exact(4)) {
        let diff = (i32::from(pixel.r) - i32::from(bytes[0]))
            .unsigned_abs()
            .max((i32::from(pixel.g) - i32::from(bytes[1])).unsigned_abs())
            .max((i32::from(pixel.b) - i32::from(bytes[2])).unsigned_abs());
        diff_sum += u64::from(diff);
        if diff > 32 {
            large += 1;
        }
    }
    let pixels = cpu.len().max(1) as u64;
    let mean_x100 = diff_sum * 100 / pixels;
    let large_per_10000 = large * 10_000 / pixels;
    if mean_x100 > MAX_MEAN_CHANNEL_DIFF_X100 || large_per_10000 > MAX_LARGE_DIFF_PER_10000 {
        Some(format!(
            "mean channel difference {}.{:02}/255, {}.{:02}% of pixels differ by more than 32",
            mean_x100 / 100,
            mean_x100 % 100,
            large_per_10000 / 100,
            large_per_10000 % 100
        ))
    } else {
        None
    }
}

/// Deterministic pseudo-random sequence so every run benchmarks the same scenes.
struct Lcg(u32);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0 >> 8
    }

    fn unit(&mut self) -> f32 {
        (self.next() & 0xFFFF) as f32 / 65_535.0
    }
}

fn probe_scenes() -> Vec<(&'static str, DisplayList)> {
    vec![
        ("rectangles", scene_rectangles()),
        ("path-fills", scene_path_fills()),
        ("strokes", scene_strokes()),
        ("gradients", scene_gradients()),
        ("textures", scene_textures()),
        ("text", scene_text()),
    ]
}

fn scene_background() -> DisplayList {
    let mut list = DisplayList::new();
    list.clear_color(Color::rgb(18, 22, 30));
    list
}

fn scene_rectangles() -> DisplayList {
    let mut rectangles = Vec::with_capacity(4096);
    for index in 0..4096 {
        let x = (index % 128) as u32 * 5;
        let y = (index / 128) as u32 * 5;
        rectangles.push(Rect::new(x, y, 4, 4));
    }
    let mut list = scene_background();
    list.fill_rects(&rectangles, Color::rgb(72, 142, 218));
    list
}

fn scene_path_fills() -> DisplayList {
    let mut rng = Lcg(0x9E37_79B9);
    let mut list = scene_background();
    for _ in 0..300 {
        let cx = 20.0 + rng.unit() * (PROBE_WIDTH as f32 - 40.0);
        let cy = 20.0 + rng.unit() * (PROBE_HEIGHT as f32 - 40.0);
        let radius = 6.0 + rng.unit() * 14.0;
        let mut path = Path::new();
        for corner in 0..6 {
            let angle = corner as f32 * std::f32::consts::TAU / 6.0;
            let point = Vector::new(cx + radius * angle.cos(), cy + radius * angle.sin());
            if corner == 0 {
                path.move_to(point);
            } else {
                path.line_to(point);
            }
        }
        path.close();
        let color = Color::rgba(
            (60.0 + rng.unit() * 160.0) as u8,
            (60.0 + rng.unit() * 160.0) as u8,
            (60.0 + rng.unit() * 160.0) as u8,
            255,
        );
        let _ = list.fill_path_aa(path, Transform2D::IDENTITY, color, 0.25);
    }
    list
}

fn scene_strokes() -> DisplayList {
    let mut rng = Lcg(0x85EB_CA6B);
    let mut list = scene_background();
    for _ in 0..250 {
        let x = 10.0 + rng.unit() * (PROBE_WIDTH as f32 - 80.0);
        let y = 10.0 + rng.unit() * (PROBE_HEIGHT as f32 - 60.0);
        let mut path = Path::new();
        path.move_to(Vector::new(x, y));
        path.cubic_to(
            Vector::new(x + 20.0, y - 20.0 * rng.unit()),
            Vector::new(x + 40.0, y + 30.0 * rng.unit()),
            Vector::new(x + 60.0, y + 10.0),
        );
        let color = Color::rgb(
            (90.0 + rng.unit() * 150.0) as u8,
            (90.0 + rng.unit() * 150.0) as u8,
            220,
        );
        let _ = list.stroke_path_aa(
            path,
            Transform2D::IDENTITY,
            StrokeStyle::new(2.5),
            color,
            0.25,
        );
    }
    list
}

fn scene_gradients() -> DisplayList {
    let mut list = scene_background();
    let stops = vec![
        GradientStop {
            position: 0.0,
            color: Color::rgb(236, 72, 153),
        },
        GradientStop {
            position: 0.5,
            color: Color::rgb(99, 102, 241),
        },
        GradientStop {
            position: 1.0,
            color: Color::rgb(34, 211, 238),
        },
    ];
    let Ok(gradient) = Gradient::new(stops) else {
        return list;
    };
    for row in 0..4u32 {
        for column in 0..4u32 {
            let rect = Rect::new(8 + column * 156, 8 + row * 88, 148, 80);
            if (row + column) % 2 == 0 {
                list.fill_linear_gradient(
                    rect,
                    Vector::new(rect.x as f32, rect.y as f32),
                    Vector::new((rect.x + rect.width) as f32, (rect.y + rect.height) as f32),
                    gradient.clone(),
                );
            } else {
                list.fill_radial_gradient(
                    rect,
                    Vector::new(
                        (rect.x + rect.width / 2) as f32,
                        (rect.y + rect.height / 2) as f32,
                    ),
                    70.0,
                    gradient.clone(),
                );
            }
        }
    }
    list
}

/// Text workload backed by a versioned, SIL-OFL licensed test font.
///
/// Keeping the fixture in the repository makes the Auto probe deterministic
/// across machines and lets the cache version invalidate older five-scene runs.
fn scene_text() -> DisplayList {
    let font = Arc::new(
        FontFace::from_bytes(include_bytes!(
            "../tests/fixtures/NotoSansHebrew[wdth,wght].ttf"
        ))
        .expect("bundled Auto-probe font fixture must load"),
    );
    let mut list = scene_background();
    let sample = "שלום GhostEngine — GPU 2D benchmark 0123456789";
    for row in 0..6 {
        list.draw_text(
            Arc::clone(&font),
            sample,
            Point::new(12, 34 + row * 48),
            24.0 + (row % 3) as f32 * 2.0,
            Color::WHITE,
        );
    }
    list
}

fn scene_textures() -> DisplayList {
    let mut list = scene_background();
    let size = 32u32;
    let mut pixels = Vec::with_capacity((size * size) as usize);
    for y in 0..size {
        for x in 0..size {
            pixels.push(Color::rgb(
                (x * 255 / (size - 1)) as u8,
                (y * 255 / (size - 1)) as u8,
                160,
            ));
        }
    }
    let Ok(texture) = Texture::new(size, size, pixels) else {
        return list;
    };
    let mut rng = Lcg(0xC2B2_AE35);
    for _ in 0..60 {
        let x = 30.0 + rng.unit() * (PROBE_WIDTH as f32 - 60.0);
        let y = 30.0 + rng.unit() * (PROBE_HEIGHT as f32 - 60.0);
        let angle = rng.unit() * std::f32::consts::TAU;
        let transform = Transform2D::rotation(angle).then(Transform2D::translation(x, y));
        if list.push_transform(transform) {
            list.draw_texture(
                texture.clone(),
                Rect::new(0, 0, 40, 40),
                TextureFilter::Bilinear,
            );
            list.pop_transform();
        }
    }
    list
}

fn elapsed_ns(started: Instant) -> u64 {
    started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

fn scene_is_pathological(cpu_ns: u64, gpu_ns: u64) -> bool {
    u128::from(gpu_ns) > u128::from(cpu_ns) * MAX_SCENE_SLOWDOWN
        && gpu_ns.saturating_sub(cpu_ns) >= MIN_SCENE_LOSS_NS
}

fn gpu_is_fast_enough(cpu_ns: u64, gpu_ns: u64) -> bool {
    (gpu_ns as u128) * 100 <= (cpu_ns as u128) * (100 - GPU_REQUIRED_MARGIN_PERCENT)
}

fn median(mut samples: Vec<u64>) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    samples.get(samples.len() / 2).copied()
}

#[cfg(test)]
mod tests {
    use super::{
        gpu_is_fast_enough, median, GpuAccelerationBackend, GpuAccelerationConfig,
        GpuAccelerationMode,
    };

    #[test]
    fn auto_is_the_default_acceleration_mode() {
        assert_eq!(
            GpuAccelerationConfig::default().mode,
            GpuAccelerationMode::Auto
        );
    }

    #[test]
    fn acceleration_modes_are_explicit_and_distinct() {
        assert_ne!(GpuAccelerationMode::Cpu, GpuAccelerationMode::Gpu);
        assert_ne!(GpuAccelerationMode::Gpu, GpuAccelerationMode::Auto);
        assert_ne!(GpuAccelerationBackend::Cpu, GpuAccelerationBackend::Gpu);
    }

    #[test]
    fn auto_requires_a_ten_percent_gpu_margin() {
        assert!(gpu_is_fast_enough(100, 90));
        assert!(!gpu_is_fast_enough(100, 91));
        assert!(!gpu_is_fast_enough(100, 100));
    }

    #[test]
    fn scene_veto_needs_both_a_large_ratio_and_a_real_absolute_loss() {
        // Measured on an RTX 5080: 29.6 us CPU vs 80.4 us GPU must not veto.
        assert!(!super::scene_is_pathological(29_600, 80_400));
        assert!(super::scene_is_pathological(1_000_000, 2_500_000));
        assert!(!super::scene_is_pathological(1_000_000, 1_900_000));
        assert!(!super::scene_is_pathological(5_000_000, 6_000_000));
    }

    #[test]
    fn median_uses_the_middle_sorted_sample() {
        assert_eq!(median(vec![9, 1, 5, 3, 7]), Some(5));
        assert_eq!(median(vec![8, 2, 4, 6]), Some(6));
        assert_eq!(median(Vec::new()), None);
    }

    fn sample_adapter() -> crate::GpuAdapterInfo {
        crate::GpuAdapterInfo {
            name: "Test GPU".to_owned(),
            vendor: 0x10de,
            device: 0x2c02,
            device_type: "DiscreteGpu".to_owned(),
            driver: "NVIDIA".to_owned(),
            driver_info: "621.47".to_owned(),
            backend: "Vulkan".to_owned(),
        }
    }

    fn sample_cache() -> super::GpuAccelerationCache {
        let adapter = sample_adapter();
        super::GpuAccelerationCache {
            probe_version: super::ACCELERATION_PROBE_VERSION,
            adapter_name: adapter.name,
            vendor: adapter.vendor,
            device: adapter.device,
            driver: adapter.driver,
            driver_info: adapter.driver_info,
            backend_name: adapter.backend,
            selected: GpuAccelerationBackend::Gpu,
            cpu_median_ns: 5_000,
            gpu_median_ns: 1_000,
            measured_at_unix_secs: super::GpuAccelerationCache::now_unix_secs(),
            max_age: None,
        }
    }

    #[test]
    fn cache_max_age_expires_old_and_unknown_age_entries() {
        let day = std::time::Duration::from_secs(86_400);
        let adapter = sample_adapter();
        let fresh = sample_cache().with_max_age(day * 30);
        assert!(fresh.matches(&adapter));

        let mut old = sample_cache().with_max_age(day * 30);
        old.measured_at_unix_secs -= 31 * 86_400;
        assert!(!old.matches(&adapter));

        let mut unknown = sample_cache().with_max_age(day * 30);
        unknown.measured_at_unix_secs = 0;
        assert!(!unknown.matches(&adapter));

        // Without a policy, age is irrelevant.
        let mut no_policy = sample_cache();
        no_policy.measured_at_unix_secs = 0;
        assert!(no_policy.matches(&adapter));

        // Entries written before the timestamp existed still parse.
        let legacy = sample_cache().serialize().replace(
            &format!("measured_at={}\n", sample_cache().measured_at_unix_secs),
            "",
        );
        assert_eq!(
            super::GpuAccelerationCache::parse(&legacy).map(|c| c.measured_at_unix_secs),
            Some(0)
        );
    }

    #[test]
    fn cache_round_trips_and_rejects_malformed_text() {
        let cache = sample_cache();
        let text = cache.serialize();
        assert_eq!(super::GpuAccelerationCache::parse(&text), Some(cache));
        assert_eq!(super::GpuAccelerationCache::parse("garbage"), None);
        assert_eq!(
            super::GpuAccelerationCache::parse(&text.replace("selected=gpu", "selected=maybe")),
            None
        );
    }

    #[test]
    fn cache_is_invalidated_by_adapter_driver_or_probe_changes() {
        let cache = sample_cache();
        let adapter = sample_adapter();
        assert!(cache.matches(&adapter));

        let mut other = adapter.clone();
        other.driver_info = "622.00".to_owned();
        assert!(!cache.matches(&other));
        let mut other = adapter.clone();
        other.device = 1;
        assert!(!cache.matches(&other));
        let mut other = adapter;
        other.backend = "Dx12".to_owned();
        assert!(!cache.matches(&other));

        let mut old = cache;
        old.probe_version += 1;
        assert!(!old.matches(&sample_adapter()));
    }

    #[test]
    fn parity_guard_accepts_small_noise_and_rejects_visible_differences() {
        let cpu = vec![crate::Color::rgb(100, 100, 100); 1000];
        let mut gpu: Vec<u8> = cpu.iter().flat_map(|c| [c.r, c.g, c.b, 255]).collect();
        assert!(super::parity_violation(&cpu, &gpu).is_none());
        for chunk in gpu.chunks_exact_mut(4).take(10) {
            chunk[0] = 105; // 1% of pixels off by 5
        }
        assert!(super::parity_violation(&cpu, &gpu).is_none());
        for chunk in gpu.chunks_exact_mut(4).take(500) {
            chunk[1] = 200; // half the image clearly different
        }
        assert!(super::parity_violation(&cpu, &gpu).is_some());
        assert!(super::parity_violation(&cpu, &gpu[..8]).is_some());
    }

    #[test]
    fn probe_scenes_are_deterministic_and_cover_each_workload() {
        let first = super::probe_scenes();
        let second = super::probe_scenes();
        let names: Vec<_> = first.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "rectangles",
                "path-fills",
                "strokes",
                "gradients",
                "textures",
                "text"
            ]
        );
        for ((_, a), (_, b)) in first.iter().zip(&second) {
            assert_eq!(a.len(), b.len());
            assert!(a.len() > 1, "scene must record drawing commands");
        }
    }

    /// Runs the full benchmark on whatever adapter is available (a software
    /// adapter on CI). It checks the benchmark mechanics and the CPU/GPU pixel
    /// parity guard, not the speed decision, which depends on the hardware.
    #[test]
    fn benchmark_scenes_pass_the_parity_guard_on_the_available_adapter() {
        let context = match crate::gpu::block_on(crate::gpu::GpuContext::request(
            crate::gpu::GpuRequestOptions::default(),
        )) {
            Ok(context) => context,
            Err(_) => return,
        };
        let adapter = context.adapter_info().clone();
        let report = super::benchmark_with_context(&context, adapter);
        assert_eq!(report.scenes.len(), 6);
        assert!(report.cpu_median_ns.is_some() && report.gpu_median_ns.is_some());
        assert!(
            !report.reason.contains("differs from CPU reference"),
            "parity guard rejected the adapter: {}",
            report.reason
        );
        assert!(super::GpuAccelerationCache::from_report(&report).is_some());
    }
}
