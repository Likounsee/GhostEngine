//! Application-facing CPU/GPU selection for native 2D applications.
//!
//! The common callback records one DisplayList per frame. GhostEngine then
//! executes that list through either the CPU renderer or the GPU renderer.
//! Auto mode performs a short, conservative startup benchmark and defaults to
//! CPU unless the GPU path is measurably faster.

use std::time::Instant;

use crate::{
    gpu::{GpuContext, GpuOffscreenTarget, GpuRequestOptions},
    native_window::{NativeWindowError, NativeWindowSurface},
    Color, DisplayList, Framebuffer, GpuAdapterInfo, HostRunControl, HostWindowConfig,
    NativeClipboard, Rect,
};

/// Backend policy for a native GhostEngine application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuAccelerationMode {
    /// Keep the software renderer active. This is the safe default.
    #[default]
    Cpu,
    /// Require the GPU renderer. Initialization or rendering errors are returned.
    Gpu,
    /// Benchmark a representative 2D workload and select GPU only when it wins.
    Auto,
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
            mode: GpuAccelerationMode::Cpu,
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

/// Result of the automatic startup decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAccelerationReport {
    pub backend: GpuAccelerationBackend,
    pub adapter: Option<GpuAdapterInfo>,
    /// Median CPU display-list replay time, in nanoseconds.
    pub cpu_median_ns: Option<u64>,
    /// Median estimated GPU frame time, in nanoseconds.
    /// Includes CPU translation/preparation/submission and GPU execution.
    pub gpu_median_ns: Option<u64>,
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
            reason: reason.into(),
        }
    }
}

/// Runs a native window with one DisplayList-based drawing callback.
///
/// Applications build the same DisplayList regardless of the selected
/// backend. CPU is the default; Gpu forces hardware rendering; Auto runs a
/// bounded startup benchmark and selects GPU only with at least a 10% margin.
/// If Auto selects GPU but a surface-compatible adapter cannot be initialized
/// before the first frame, the window is reopened through the CPU host.
///
/// The callback is invoked once per requested frame. It should record the
/// complete frame, including its background clear when required. GPU readback
/// is never performed for presentation.
pub fn run_with_acceleration_control<F>(
    config: HostWindowConfig,
    acceleration: GpuAccelerationConfig,
    mut draw: F,
) -> Result<GpuAccelerationReport, NativeWindowError>
where
    F: FnMut(&mut DisplayList, Vec<crate::HostEvent>, &mut NativeClipboard) -> HostRunControl,
{
    let mut report = match acceleration.mode {
        GpuAccelerationMode::Cpu => GpuAccelerationReport::cpu("CPU selected by configuration"),
        GpuAccelerationMode::Gpu => GpuAccelerationReport {
            backend: GpuAccelerationBackend::Gpu,
            adapter: None,
            cpu_median_ns: None,
            gpu_median_ns: None,
            reason: "GPU forced by configuration".to_owned(),
        },
        GpuAccelerationMode::Auto => probe_gpu(acceleration.gpu),
    };

    match report.backend {
        GpuAccelerationBackend::Cpu => {
            run_cpu(config, &mut draw)?;
        }
        GpuAccelerationBackend::Gpu => {
            let mut first_frame_started = false;
            let gpu_result = NativeWindowSurface::run_gpu_with_config_control(
                clone_window_config(&config),
                acceleration.gpu,
                |target, events, clipboard| {
                    first_frame_started = true;
                    let mut display_list = DisplayList::new();
                    let control = draw(&mut display_list, events, clipboard);
                    if !matches!(&control, HostRunControl::Exit) {
                        target.render_display_list(&display_list)?;
                    }
                    Ok(control)
                },
            );

            if let Err(error) = gpu_result {
                // A failed GPU startup can safely fall back before the
                // application callback has run. After the first callback,
                // replaying it on CPU could duplicate application side effects.
                if acceleration.mode == GpuAccelerationMode::Auto && !first_frame_started {
                    report.backend = GpuAccelerationBackend::Cpu;
                    report.reason = format!(
                        "GPU startup failed before the first frame; CPU fallback: {error}"
                    );
                    run_cpu(config, &mut draw)?;
                } else {
                    return Err(error);
                }
            }
        }
    }

    Ok(report)
}

fn clone_window_config(config: &HostWindowConfig) -> HostWindowConfig {
    HostWindowConfig {
        title: config.title.clone(),
        width: config.width,
        height: config.height,
        resizable: config.resizable,
    }
}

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
const PROBE_RECTANGLES: usize = 4096;
const PROBE_WARMUP_FRAMES: usize = 3;
const PROBE_SAMPLE_FRAMES: usize = 9;
const GPU_REQUIRED_MARGIN_PERCENT: u128 = 10;

fn probe_gpu(options: GpuRequestOptions) -> GpuAccelerationReport {
    let context = match pollster::block_on(GpuContext::request(options)) {
        Ok(context) => context,
        Err(error) => {
            return GpuAccelerationReport::cpu(format!("GPU unavailable: {error}"));
        }
    };
    let adapter = context.adapter_info().clone();

    if adapter.device_type.eq_ignore_ascii_case("cpu") {
        return GpuAccelerationReport {
            adapter: Some(adapter),
            ..GpuAccelerationReport::cpu("software adapter detected; keeping CPU renderer")
        };
    }

    let mut target = match GpuOffscreenTarget::new(&context, PROBE_WIDTH, PROBE_HEIGHT) {
        Ok(target) => target,
        Err(error) => {
            return GpuAccelerationReport {
                adapter: Some(adapter),
                ..GpuAccelerationReport::cpu(format!("GPU target initialization failed: {error}"))
            };
        }
    };
    let mut framebuffer = match Framebuffer::new(PROBE_WIDTH, PROBE_HEIGHT, Color::BLACK) {
        Ok(framebuffer) => framebuffer,
        Err(error) => {
            return GpuAccelerationReport {
                adapter: Some(adapter),
                ..GpuAccelerationReport::cpu(format!("CPU benchmark target failed: {error}"))
            };
        }
    };
    let display_list = probe_display_list();
    let timestamp_timing = target.set_gpu_timing_enabled(true);

    for _ in 0..PROBE_WARMUP_FRAMES {
        display_list.replay(&mut framebuffer);
        if target.render_display_list(&display_list).is_err() {
            return GpuAccelerationReport {
                adapter: Some(adapter),
                ..GpuAccelerationReport::cpu("GPU benchmark render failed; keeping CPU renderer")
            };
        }
        if timestamp_timing {
            let _ = target.wait_gpu_execution_time_ns();
        } else if target.read_pixels().is_err() {
            return GpuAccelerationReport {
                adapter: Some(adapter),
                ..GpuAccelerationReport::cpu("GPU benchmark synchronization failed")
            };
        }
    }

    let mut cpu_samples = Vec::with_capacity(PROBE_SAMPLE_FRAMES);
    let mut gpu_samples = Vec::with_capacity(PROBE_SAMPLE_FRAMES);

    for _ in 0..PROBE_SAMPLE_FRAMES {
        let cpu_started = Instant::now();
        display_list.replay(&mut framebuffer);
        cpu_samples.push(elapsed_ns(cpu_started));

        let gpu_started = Instant::now();
        if target.render_display_list(&display_list).is_err() {
            return GpuAccelerationReport {
                adapter: Some(adapter),
                ..GpuAccelerationReport::cpu("GPU benchmark render failed; keeping CPU renderer")
            };
        }

        let gpu_total_ns = if timestamp_timing {
            let stats = target.last_display_list_stats();
            match target.wait_gpu_execution_time_ns() {
                Some(gpu_execution_ns) => stats
                    .cpu_translation_time_ns
                    .saturating_add(stats.cpu_prepare_encode_submit_time_ns)
                    .saturating_add(gpu_execution_ns),
                None => {
                    if target.read_pixels().is_err() {
                        return GpuAccelerationReport {
                            adapter: Some(adapter),
                            ..GpuAccelerationReport::cpu("GPU benchmark synchronization failed")
                        };
                    }
                    elapsed_ns(gpu_started)
                }
            }
        } else {
            if target.read_pixels().is_err() {
                return GpuAccelerationReport {
                    adapter: Some(adapter),
                    ..GpuAccelerationReport::cpu("GPU benchmark synchronization failed")
                };
            }
            // Readback is included only when timestamp queries are unavailable.
            // This intentionally makes the fallback estimate conservative.
            elapsed_ns(gpu_started)
        };
        gpu_samples.push(gpu_total_ns);
    }

    let cpu_median_ns = median(cpu_samples).unwrap_or(u64::MAX);
    let gpu_median_ns = median(gpu_samples).unwrap_or(u64::MAX);
    let selected = gpu_is_fast_enough(cpu_median_ns, gpu_median_ns);

    GpuAccelerationReport {
        backend: if selected {
            GpuAccelerationBackend::Gpu
        } else {
            GpuAccelerationBackend::Cpu
        },
        adapter: Some(adapter),
        cpu_median_ns: Some(cpu_median_ns),
        gpu_median_ns: Some(gpu_median_ns),
        reason: if selected {
            "GPU benchmark is at least 10% faster than CPU replay".to_owned()
        } else {
            "GPU did not beat CPU replay by the required 10% margin".to_owned()
        },
    }
}

fn probe_display_list() -> DisplayList {
    let mut rectangles = Vec::with_capacity(PROBE_RECTANGLES);
    for index in 0..PROBE_RECTANGLES {
        let x = (index % 128) as u32 * 5;
        let y = (index / 128) as u32 * 5;
        rectangles.push(Rect::new(x, y, 4, 4));
    }

    let mut display_list = DisplayList::new();
    display_list.clear_color(Color::rgb(18, 22, 30));
    display_list.fill_rects(&rectangles, Color::rgb(72, 142, 218));
    display_list
}

fn elapsed_ns(started: Instant) -> u64 {
    started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

fn gpu_is_fast_enough(cpu_ns: u64, gpu_ns: u64) -> bool {
    (gpu_ns as u128) * 100
        <= (cpu_ns as u128) * (100 - GPU_REQUIRED_MARGIN_PERCENT)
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
    fn cpu_is_the_default_acceleration_mode() {
        assert_eq!(
            GpuAccelerationConfig::default().mode,
            GpuAccelerationMode::Cpu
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
    fn median_uses_the_middle_sorted_sample() {
        assert_eq!(median(vec![9, 1, 5, 3, 7]), Some(5));
        assert_eq!(median(vec![8, 2, 4, 6]), Some(6));
        assert_eq!(median(Vec::new()), None);
    }
}
