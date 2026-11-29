//! Optional WGPU initialization for GhostEngine's hardware-accelerated renderer.
//!
//! This module deliberately exposes GhostEngine-owned configuration and
//! adapter metadata rather than WGPU types. WGPU remains an implementation
//! detail of the GPU backend.

use std::fmt;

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
}

impl fmt::Display for GpuInitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AdapterUnavailable(reason) => {
                write!(formatter, "no compatible GPU adapter is available: {reason}")
            }
            Self::DeviceRequestFailed(reason) => {
                write!(formatter, "could not create the GPU device: {reason}")
            }
        }
    }
}

impl std::error::Error for GpuInitError {}

/// Initialized WGPU context owned by GhostEngine.
///
/// The context currently establishes communication with an adapter and
/// creates its device and queue. Rendering pipelines and presentation are
/// intentionally implemented in subsequent GPU-backend steps.
pub struct GpuContext {
    // Keep the instance and adapter alive for the lifetime of the context.
    _instance: wgpu::Instance,
    _adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter_info: GpuAdapterInfo,
}

impl GpuContext {
    /// Requests a compatible adapter and initializes its device and queue.
    ///
    /// This is asynchronous because adapter discovery and device creation are
    /// provided by WGPU as asynchronous operations. The caller chooses the
    /// async runtime or executor.
    pub async fn request(options: GpuRequestOptions) -> Result<Self, GpuInitError> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let power_preference = match options.power_preference {
            GpuPowerPreference::HighPerformance => wgpu::PowerPreference::HighPerformance,
            GpuPowerPreference::LowPower => wgpu::PowerPreference::LowPower,
        };

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference,
                compatible_surface: None,
                force_fallback_adapter: options.force_fallback_adapter,
            })
            .await
            .map_err(|error| GpuInitError::AdapterUnavailable(error.to_string()))?;

        let adapter_info = GpuAdapterInfo::from(adapter.get_info());
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("GhostEngine GPU device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_defaults(),
                memory_hints: wgpu::MemoryHints::Performance,
                trace: wgpu::Trace::Off,
            })
            .await
            .map_err(|error| GpuInitError::DeviceRequestFailed(error.to_string()))?;

        Ok(Self {
            _instance: instance,
            _adapter: adapter,
            device,
            queue,
            adapter_info,
        })
    }

    /// Returns stable, backend-independent information about the selected adapter.
    #[must_use]
    pub fn adapter_info(&self) -> &GpuAdapterInfo {
        &self.adapter_info
    }

    pub(crate) fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub(crate) fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }
}
