//! Native WGPU surface presentation for the 2D GPU renderer.
//!
//! The off-screen render target remains GPU-resident. Presentation samples that
//! target directly into the native swapchain; no frame readback to CPU memory
//! is performed on this path.

use super::{GpuContext, GpuOffscreenTarget};
use std::{error::Error, fmt, marker::PhantomData, sync::Arc};
use winit::window::Window;

/// Result of attempting to present one GPU-rendered frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuPresentStatus {
    /// The off-screen GPU image was composited into the native surface and presented.
    Presented,
    /// The surface was temporarily unavailable (for example, timeout or minimize).
    /// The caller should request another redraw later.
    Skipped,
}

/// Errors raised while creating, configuring or presenting a native GPU surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuPresentError {
    InvalidDimensions { width: u32, height: u32 },
    UnsupportedSurface,
    NoPresentModes,
    NoAlphaModes,
    SurfaceCreation(String),
    SurfaceAcquisition(String),
    OutOfMemory,
    DeviceLost,
    ContextMismatch,
}

impl fmt::Display for GpuPresentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions { width, height } => write!(
                formatter,
                "GPU surface dimensions must be non-zero and supported (got {width}x{height})"
            ),
            Self::UnsupportedSurface => {
                formatter.write_str("the selected GPU adapter cannot present to this window")
            }
            Self::NoPresentModes => {
                formatter.write_str("the native surface exposes no presentation modes")
            }
            Self::NoAlphaModes => formatter.write_str("the native surface exposes no alpha modes"),
            Self::SurfaceCreation(reason) => {
                write!(
                    formatter,
                    "could not create the native GPU surface: {reason}"
                )
            }
            Self::SurfaceAcquisition(reason) => {
                write!(formatter, "could not acquire a native GPU frame: {reason}")
            }
            Self::OutOfMemory => {
                formatter.write_str("the GPU ran out of memory while presenting a frame")
            }
            Self::DeviceLost => formatter
                .write_str("the GPU device was lost; recreate the GPU context and its resources"),
            Self::ContextMismatch => {
                formatter.write_str("the off-screen target belongs to a different GPU context")
            }
        }
    }
}

impl Error for GpuPresentError {}

enum SurfaceWindow<'window> {
    Borrowed(&'window Window),
    Owned(Arc<Window>),
}

impl<'window> SurfaceWindow<'window> {
    fn create_surface(
        &self,
        instance: &wgpu::Instance,
    ) -> Result<wgpu::Surface<'window>, GpuPresentError> {
        match self {
            Self::Borrowed(window) => instance
                .create_surface(*window)
                .map_err(|error| GpuPresentError::SurfaceCreation(error.to_string())),
            Self::Owned(window) => instance
                .create_surface(Arc::clone(window))
                .map_err(|error| GpuPresentError::SurfaceCreation(error.to_string())),
        }
    }
}

/// Native window surface that presents a GpuOffscreenTarget without CPU readback.
///
/// The borrowed constructor requires the window to outlive this value; the
/// owned constructor retains an Arc to it. Resize after physical drawable-size
/// changes. A zero-sized resize suspends presentation until restore.
pub struct GpuSurfaceTarget<'context, 'window> {
    context: GpuContext,
    _context_lifetime: PhantomData<&'context GpuContext>,
    window: SurfaceWindow<'window>,
    surface: wgpu::Surface<'window>,
    config: wgpu::SurfaceConfiguration,
    width: u32,
    height: u32,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    pipeline: wgpu::RenderPipeline,
    // Keep only the most recently presented off-screen target bound. A target
    // generation changes whenever its underlying texture is resized.
    source_bind_group: Option<(u64, u64, wgpu::BindGroup)>,
}

impl<'context, 'window> GpuSurfaceTarget<'context, 'window> {
    /// Creates and configures a native WGPU surface for an existing context.
    pub fn new(
        context: &'context GpuContext,
        window: &'window Window,
        width: u32,
        height: u32,
    ) -> Result<Self, GpuPresentError> {
        let surface = context
            ._instance
            .create_surface(window)
            .map_err(|error| GpuPresentError::SurfaceCreation(error.to_string()))?;
        Self::create(
            context.clone(),
            SurfaceWindow::Borrowed(window),
            surface,
            width,
            height,
        )
    }

    fn create(
        context: GpuContext,
        window: SurfaceWindow<'window>,
        surface: wgpu::Surface<'window>,
        width: u32,
        height: u32,
    ) -> Result<Self, GpuPresentError> {
        validate_dimensions(&context, width, height)?;
        if context.is_device_lost() {
            return Err(GpuPresentError::DeviceLost);
        }

        let capabilities = surface.get_capabilities(&context._adapter);
        if capabilities.formats.is_empty() {
            return Err(GpuPresentError::UnsupportedSurface);
        }
        if capabilities.present_modes.is_empty() {
            return Err(GpuPresentError::NoPresentModes);
        }
        if capabilities.alpha_modes.is_empty() {
            return Err(GpuPresentError::NoAlphaModes);
        }

        // Prefer a linear output format when available. If only an sRGB surface
        // is exposed, the presentation shader explicitly decodes the sRGB-like
        // bytes stored by GhostEngine's RGBA8 off-screen target before output.
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|format| !format.is_srgb())
            .or_else(|| {
                capabilities
                    .formats
                    .iter()
                    .copied()
                    .find(|format| format.is_srgb())
            })
            .ok_or(GpuPresentError::UnsupportedSurface)?;
        let present_mode = if capabilities
            .present_modes
            .contains(&wgpu::PresentMode::Fifo)
        {
            wgpu::PresentMode::Fifo
        } else {
            *capabilities
                .present_modes
                .first()
                .ok_or(GpuPresentError::NoPresentModes)?
        };
        let alpha_mode = if capabilities
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::Opaque)
        {
            wgpu::CompositeAlphaMode::Opaque
        } else {
            *capabilities
                .alpha_modes
                .first()
                .ok_or(GpuPresentError::NoAlphaModes)?
        };

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: vec![],
        };

        let bind_group_layout =
            context
                ._device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("GhostEngine surface blit bindings"),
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
        let sampler = context._device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("GhostEngine surface presentation sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let pipeline = create_presentation_pipeline(&context, format, &bind_group_layout);

        let target = Self {
            context,
            _context_lifetime: PhantomData,
            window,
            surface,
            config,
            width,
            height,
            bind_group_layout,
            sampler,
            pipeline,
            source_bind_group: None,
        };
        target
            .surface
            .configure(&target.context._device, &target.config);
        Ok(target)
    }

    /// Returns the current physical surface dimensions.
    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Resizes the surface after a native window resize.
    ///
    /// A zero width or height suspends presentation without configuring WGPU
    /// with an invalid zero-sized swapchain. The next non-zero resize resumes it.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), GpuPresentError> {
        if width == 0 || height == 0 {
            self.width = width;
            self.height = height;
            return Ok(());
        }
        // A lost device cannot safely configure a swapchain. Keep the current
        // surface state untouched and let the application recreate its context.
        if self.context.is_device_lost() {
            return Err(GpuPresentError::DeviceLost);
        }
        validate_dimensions(&self.context, width, height)?;
        self.width = width;
        self.height = height;
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.context._device, &self.config);
        Ok(())
    }

    /// Presents the off-screen 2D render target directly to the native window.
    ///
    /// The target is sampled by a fullscreen GPU triangle. No read_pixels,
    /// map operation, staging buffer or CPU framebuffer is involved.
    pub fn present(
        &mut self,
        source: &GpuOffscreenTarget<'_>,
    ) -> Result<GpuPresentStatus, GpuPresentError> {
        if self.width == 0 || self.height == 0 {
            return Ok(GpuPresentStatus::Skipped);
        }
        if self.context.id != source.context.id {
            return Err(GpuPresentError::ContextMismatch);
        }
        if self.context.is_device_lost() {
            return Err(GpuPresentError::DeviceLost);
        }

        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Timeout) => return Ok(GpuPresentStatus::Skipped),
            Err(wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.context._device, &self.config);
                match self.surface.get_current_texture() {
                    Ok(frame) => frame,
                    Err(wgpu::SurfaceError::Timeout)
                    | Err(wgpu::SurfaceError::Outdated)
                    | Err(wgpu::SurfaceError::Lost) => return Ok(GpuPresentStatus::Skipped),
                    Err(wgpu::SurfaceError::OutOfMemory) => {
                        return Err(GpuPresentError::OutOfMemory);
                    }
                    Err(error) => {
                        return Err(GpuPresentError::SurfaceAcquisition(format!("{error:?}")));
                    }
                }
            }
            Err(wgpu::SurfaceError::Lost) => {
                self.surface = self.window.create_surface(&self.context._instance)?;
                self.surface.configure(&self.context._device, &self.config);
                match self.surface.get_current_texture() {
                    Ok(frame) => frame,
                    Err(wgpu::SurfaceError::Timeout)
                    | Err(wgpu::SurfaceError::Outdated)
                    | Err(wgpu::SurfaceError::Lost) => return Ok(GpuPresentStatus::Skipped),
                    Err(wgpu::SurfaceError::OutOfMemory) => {
                        return Err(GpuPresentError::OutOfMemory);
                    }
                    Err(error) => {
                        return Err(GpuPresentError::SurfaceAcquisition(format!("{error:?}")));
                    }
                }
            }
            Err(wgpu::SurfaceError::OutOfMemory) => return Err(GpuPresentError::OutOfMemory),
            Err(error) => return Err(GpuPresentError::SurfaceAcquisition(format!("{error:?}"))),
        };

        let surface_view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let binding_is_current =
            self.source_bind_group
                .as_ref()
                .is_some_and(|(target_id, generation, _)| {
                    *target_id == source.target_id && *generation == source.texture_generation
                });
        if !binding_is_current {
            let source_bind_group =
                self.context
                    ._device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("GhostEngine off-screen image presentation binding"),
                        layout: &self.bind_group_layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(&source.view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Sampler(&self.sampler),
                            },
                        ],
                    });
            self.source_bind_group = Some((
                source.target_id,
                source.texture_generation,
                source_bind_group,
            ));
        }

        let mut encoder =
            self.context
                ._device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("GhostEngine native surface presentation encoder"),
                });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("GhostEngine native surface presentation pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &surface_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.pipeline);
            let (_, _, source_bind_group) = self
                .source_bind_group
                .as_ref()
                .expect("presentation source bind group was created above");
            pass.set_bind_group(0, source_bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.context._queue.submit(Some(encoder.finish()));
        let suboptimal = frame.suboptimal;
        frame.present();
        if suboptimal {
            self.surface.configure(&self.context._device, &self.config);
        }
        Ok(GpuPresentStatus::Presented)
    }
}

impl GpuSurfaceTarget<'static, 'static> {
    /// Creates a surface that owns an Arc to its native window.
    ///
    /// The returned target can be stored in a Winit event-loop application
    /// alongside the window without creating a self-referential struct.
    pub fn new_owned(
        context: GpuContext,
        window: Arc<Window>,
        width: u32,
        height: u32,
    ) -> Result<Self, GpuPresentError> {
        let surface = context
            ._instance
            .create_surface(Arc::clone(&window))
            .map_err(|error| GpuPresentError::SurfaceCreation(error.to_string()))?;
        Self::create(
            context,
            SurfaceWindow::Owned(window),
            surface,
            width,
            height,
        )
    }
}

fn validate_dimensions(
    context: &GpuContext,
    width: u32,
    height: u32,
) -> Result<(), GpuPresentError> {
    let limit = context._device.limits().max_texture_dimension_2d;
    if width == 0 || height == 0 || width > limit || height > limit {
        return Err(GpuPresentError::InvalidDimensions { width, height });
    }
    Ok(())
}

fn create_presentation_pipeline(
    context: &GpuContext,
    format: wgpu::TextureFormat,
    bind_group_layout: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    let fragment_color = if format.is_srgb() {
        r#"
fn srgb_to_linear(value: vec3<f32>) -> vec3<f32> {
    let low = value / 12.92;
    let high = pow((value + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
    return select(low, high, value > vec3<f32>(0.04045));
}
@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let color = textureSample(source_texture, source_sampler, input.uv);
    return vec4<f32>(srgb_to_linear(color.rgb), color.a);
}
"#
    } else {
        r#"
@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return textureSample(source_texture, source_sampler, input.uv);
}
"#
    };

    let shader_source = format!(
        r#"
@group(0) @binding(0) var source_texture: texture_2d<f32>;
@group(0) @binding(1) var source_sampler: sampler;

struct VertexOutput {{
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}};

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {{
    // One oversized triangle covers the entire surface without a vertex buffer.
    let positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0)
    );
    let position = positions[vertex_index];
    var output: VertexOutput;
    output.position = vec4<f32>(position, 0.0, 1.0);
    output.uv = vec2<f32>((position.x + 1.0) * 0.5, (1.0 - position.y) * 0.5);
    return output;
}}

{fragment_color}
"#
    );
    let shader = context
        ._device
        .create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("GhostEngine fullscreen surface presentation WGSL"),
            source: wgpu::ShaderSource::Wgsl(shader_source.into()),
        });
    let pipeline_layout = context
        ._device
        .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("GhostEngine surface presentation pipeline layout"),
            bind_group_layouts: &[bind_group_layout],
            push_constant_ranges: &[],
        });
    context
        ._device
        .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("GhostEngine native surface presentation pipeline"),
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
                    format,
                    blend: None,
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
        })
}
