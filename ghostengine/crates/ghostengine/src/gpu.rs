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
                write!(
                    formatter,
                    "no compatible GPU adapter is available: {reason}"
                )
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
/// The context establishes communication with an adapter and owns its device
/// and queue. GPU resources and pipelines are created from this context;
/// window-surface presentation and DisplayList integration remain later steps.
pub struct GpuContext {
    // Keep the instance and adapter alive for the lifetime of the context.
    _instance: wgpu::Instance,
    _adapter: wgpu::Adapter,
    _device: wgpu::Device,
    _queue: wgpu::Queue,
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
            .ok_or_else(|| {
                GpuInitError::AdapterUnavailable(
                    "no compatible graphics adapter was found".to_owned(),
                )
            })?;

        let adapter_info = GpuAdapterInfo::from(adapter.get_info());
        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("GhostEngine GPU device"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::downlevel_defaults(),
                    memory_hints: wgpu::MemoryHints::Performance,
                },
                None,
            )
            .await
            .map_err(|error| GpuInitError::DeviceRequestFailed(error.to_string()))?;

        Ok(Self {
            _instance: instance,
            _adapter: adapter,
            _device: device,
            _queue: queue,
            adapter_info,
        })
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
}

/// A non-premultiplied RGBA color with normalized channels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuColor {
    pub red: f32,
    pub green: f32,
    pub blue: f32,
    pub alpha: f32,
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

/// Errors returned while creating or using a GPU render target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuRenderError {
    InvalidDimensions { width: u32, height: u32 },
    DimensionsExceedDeviceLimit { width: u32, height: u32, limit: u32 },
    InvalidRectangle,
    InvalidColor,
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
                "GPU target dimensions {width}x{height} exceed the device limit of {limit}"
            ),
            Self::InvalidRectangle => write!(
                formatter,
                "GPU rectangle must have finite coordinates and positive dimensions"
            ),
            Self::InvalidColor => write!(
                formatter,
                "GPU color channels must be finite values between 0 and 1"
            ),
        }
    }
}

impl std::error::Error for GpuRenderError {}

/// An off-screen RGBA8 render target with a first hardware-accelerated 2D
/// primitive pipeline. The target stays on the GPU; no CPU readback is done.
pub struct GpuOffscreenTarget<'a> {
    context: &'a GpuContext,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    pipeline: wgpu::RenderPipeline,
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
}

impl<'a> GpuOffscreenTarget<'a> {
    /// Creates an off-screen target and its solid-rectangle pipeline.
    pub fn new(context: &'a GpuContext, width: u32, height: u32) -> Result<Self, GpuRenderError> {
        if width == 0 || height == 0 {
            return Err(GpuRenderError::InvalidDimensions { width, height });
        }

        let limit = context._device.limits().max_texture_dimension_2d;
        if width > limit || height > limit {
            return Err(GpuRenderError::DimensionsExceedDeviceLimit {
                width,
                height,
                limit,
            });
        }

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
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let shader = context
            ._device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("GhostEngine solid rectangle WGSL"),
                source: wgpu::ShaderSource::Wgsl(
                    r#"
struct Params {
    rect: vec4<f32>,
    color: vec4<f32>,
    viewport: vec2<f32>,
    _padding: vec2<f32>,
};

@group(0) @binding(0)
var<uniform> params: Params;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    let corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0)
    );
    let pixel = params.rect.xy + corners[vertex_index] * params.rect.zw;
    let clip = vec2<f32>(
        (pixel.x / params.viewport.x) * 2.0 - 1.0,
        1.0 - (pixel.y / params.viewport.y) * 2.0
    );

    var output: VertexOutput;
    output.position = vec4<f32>(clip, 0.0, 1.0);
    output.color = params.color;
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
            label: Some("GhostEngine rectangle parameters"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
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
        let pipeline = context
            ._device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("GhostEngine solid rectangle pipeline"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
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
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
                cache: None,
            });

        Ok(Self {
            context,
            _texture: texture,
            view,
            pipeline,
            uniform_buffer,
            bind_group,
            width,
            height,
        })
    }

    /// Returns the target dimensions in pixels.
    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Clears the target and draws one solid rectangle on the GPU.
    ///
    /// Rectangle coordinates use a top-left origin and target pixels. Parts
    /// outside the target are clipped by the GPU viewport. The target remains
    /// GPU-resident; use a future explicit readback/presentation API when CPU
    /// pixels or a window surface are required.
    pub fn render_rect(
        &self,
        rect: GpuRect,
        color: GpuColor,
        clear_color: GpuColor,
    ) -> Result<(), GpuRenderError> {
        if ![rect.x, rect.y, rect.width, rect.height]
            .into_iter()
            .all(f32::is_finite)
            || rect.width <= 0.0
            || rect.height <= 0.0
        {
            return Err(GpuRenderError::InvalidRectangle);
        }
        if !color.is_valid() || !clear_color.is_valid() {
            return Err(GpuRenderError::InvalidColor);
        }

        let params = [
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            color.red,
            color.green,
            color.blue,
            color.alpha,
            self.width as f32,
            self.height as f32,
            0.0,
            0.0,
        ];
        let mut bytes = Vec::with_capacity(48);
        for value in params {
            bytes.extend_from_slice(&value.to_ne_bytes());
        }
        self.context
            ._queue
            .write_buffer(&self.uniform_buffer, 0, &bytes);

        let mut encoder =
            self.context
                ._device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("GhostEngine 2D rectangle command encoder"),
                });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("GhostEngine 2D rectangle pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(clear_color.red),
                            g: f64::from(clear_color.green),
                            b: f64::from(clear_color.blue),
                            a: f64::from(clear_color.alpha),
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
            pass.draw(0..6, 0..1);
        }
        self.context._queue.submit(Some(encoder.finish()));
        Ok(())
    }
}
