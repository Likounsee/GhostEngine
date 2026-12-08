//! Native Winit host that renders and presents frames entirely on the WGPU path.
//!
//! The existing CPU/Softbuffer host remains available unchanged. This runner
//! shares the same normalized events and redraw contract, but gives the
//! application a GPU off-screen target and presents it directly to the window.

use crate::{
    gpu::{
        GpuContext, GpuOffscreenTarget, GpuPresentStatus, GpuRenderError, GpuRequestOptions,
        GpuSurfaceTarget,
    },
    native_window::{NativeWindowError, NativeWindowSurface},
    HostEvent, HostRunControl, HostWindowConfig, NativeClipboard, NativeInputAdapter,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    window::{Window, WindowAttributes, WindowId},
};

impl NativeWindowSurface {
    /// Runs a native window using GhostEngine's GPU renderer and WGPU surface.
    ///
    /// The callback receives the persistent GPU render target for each frame.
    /// Render a DisplayList into it with GpuOffscreenTarget::render_display_list;
    /// the host then presents that target directly to the native surface without
    /// reading pixels back to CPU memory.
    ///
    /// GPU adapter/device initialization occurs once in Winit's resumed
    /// callback. The selected adapter is explicitly compatible with this
    /// window. The existing CPU/Softbuffer runner remains unchanged and can
    /// still be used as a fallback by applications that choose it.
    pub fn run_gpu_with_config_control<F>(
        config: HostWindowConfig,
        gpu_options: GpuRequestOptions,
        draw: F,
    ) -> Result<(), NativeWindowError>
    where
        F: FnMut(
            &mut GpuOffscreenTarget<'static>,
            Vec<HostEvent>,
            &mut NativeClipboard,
        ) -> Result<HostRunControl, GpuRenderError>,
    {
        config.validate().map_err(NativeWindowError::Host)?;
        let event_loop =
            EventLoop::new().map_err(|error| NativeWindowError::EventLoop(error.to_string()))?;
        let clipboard = NativeClipboard::new().unwrap_or_else(|_| NativeClipboard::unavailable());

        let mut app = NativeGpuApp {
            title: config.title,
            initial_size: PhysicalSize::new(config.width, config.height),
            resizable: config.resizable,
            gpu_options,
            offscreen: None,
            surface: None,
            input: NativeInputAdapter::new(),
            clipboard,
            drawable_size: (config.width, config.height),
            window: None,
            pending_events: Vec::new(),
            redraw_deadline: None,
            recovery_attempts: 0,
            failure: None,
            draw,
        };

        event_loop
            .run_app(&mut app)
            .map_err(|error| NativeWindowError::EventLoop(error.to_string()))?;
        if let Some(error) = app.failure.take() {
            return Err(error);
        }
        Ok(())
    }

    /// Convenience entry point for the GPU host with default window settings.
    pub fn run_gpu_with_host_events_control<F>(
        title: &str,
        width: u32,
        height: u32,
        gpu_options: GpuRequestOptions,
        draw: F,
    ) -> Result<(), NativeWindowError>
    where
        F: FnMut(
            &mut GpuOffscreenTarget<'static>,
            Vec<HostEvent>,
            &mut NativeClipboard,
        ) -> Result<HostRunControl, GpuRenderError>,
    {
        Self::run_gpu_with_config_control(
            HostWindowConfig::new(title, width, height),
            gpu_options,
            draw,
        )
    }
}

struct NativeGpuApp<F> {
    title: String,
    initial_size: PhysicalSize<u32>,
    resizable: bool,
    gpu_options: GpuRequestOptions,
    offscreen: Option<GpuOffscreenTarget<'static>>,
    surface: Option<GpuSurfaceTarget<'static, 'static>>,
    input: NativeInputAdapter,
    clipboard: NativeClipboard,
    /// Last physical drawable size, including zero-sized minimized states.
    drawable_size: (u32, u32),
    window: Option<Arc<Window>>,
    pending_events: Vec<HostEvent>,
    redraw_deadline: Option<Instant>,
    /// Consecutive recovery attempts since the last successfully presented frame.
    recovery_attempts: u8,
    failure: Option<NativeWindowError>,
    draw: F,
}

impl<F> NativeGpuApp<F>
where
    F: FnMut(
        &mut GpuOffscreenTarget<'static>,
        Vec<HostEvent>,
        &mut NativeClipboard,
    ) -> Result<HostRunControl, GpuRenderError>,
{
    fn initialize_gpu(&mut self, window: Arc<Window>) -> Result<(), NativeWindowError> {
        let size = window.inner_size();
        let initial_width = size.width.max(1);
        let initial_height = size.height.max(1);

        // WGPU adapter selection must include the actual window surface.
        // This is a one-time startup wait; no adapter discovery happens per frame.
        let context = pollster::block_on(GpuContext::request_for_window(self.gpu_options, &window))
            .map_err(|error| NativeWindowError::Backend(error.to_string()))?;

        let offscreen =
            GpuOffscreenTarget::new_owned(context.clone(), initial_width, initial_height)
                .map_err(|error| NativeWindowError::Backend(error.to_string()))?;
        let mut surface = GpuSurfaceTarget::new_owned(
            context.clone(),
            window.clone(),
            initial_width,
            initial_height,
        )
        .map_err(|error| NativeWindowError::Backend(error.to_string()))?;

        if size.width == 0 || size.height == 0 {
            surface
                .resize(size.width, size.height)
                .map_err(|error| NativeWindowError::Backend(error.to_string()))?;
        }

        self.drawable_size = (size.width, size.height);
        self.offscreen = Some(offscreen);
        self.surface = Some(surface);
        self.window = Some(window.clone());
        self.pending_events.push(HostEvent::Resized {
            width: size.width,
            height: size.height,
        });
        self.pending_events.push(HostEvent::ScaleFactorChanged {
            scale_factor: window.scale_factor(),
        });
        window.request_redraw();
        Ok(())
    }

    fn recover_gpu(&mut self, window: Arc<Window>) -> Result<(), NativeWindowError> {
        const MAX_RECOVERY_ATTEMPTS: u8 = 3;
        if self.recovery_attempts >= MAX_RECOVERY_ATTEMPTS {
            return Err(NativeWindowError::Backend(
                "GPU device recovery failed repeatedly; refusing an endless recreation loop".into(),
            ));
        }
        self.recovery_attempts += 1;

        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);
        let context = pollster::block_on(GpuContext::request_for_window(self.gpu_options, &window))
            .map_err(|error| {
                NativeWindowError::Backend(format!("could not recreate GPU context: {error}"))
            })?;

        let previous = self.offscreen.as_ref().ok_or_else(|| {
            NativeWindowError::Backend("GPU render target is unavailable during recovery".into())
        })?;
        let mut offscreen = previous.recreate_owned(context.clone()).map_err(|error| {
            NativeWindowError::Backend(format!("could not restore GPU render resources: {error}"))
        })?;
        // A resize can arrive in the same interval as device loss. Recreate
        // against the current window size rather than presenting an old-sized
        // off-screen image into the replacement swapchain.
        if size.width != 0 && size.height != 0 {
            offscreen.resize(width, height).map_err(|error| {
                NativeWindowError::Backend(format!(
                    "could not resize restored GPU render target: {error}"
                ))
            })?;
        }
        let mut surface = GpuSurfaceTarget::new_owned(context, window.clone(), width, height)
            .map_err(|error| {
                NativeWindowError::Backend(format!(
                    "could not recreate GPU presentation surface: {error}"
                ))
            })?;
        if size.width == 0 || size.height == 0 {
            surface
                .resize(size.width, size.height)
                .map_err(|error| NativeWindowError::Backend(error.to_string()))?;
        }

        self.offscreen = Some(offscreen);
        self.surface = Some(surface);
        self.window = Some(window.clone());
        self.drawable_size = (size.width, size.height);
        self.pending_events.push(HostEvent::Resized {
            width: size.width,
            height: size.height,
        });
        self.pending_events.push(HostEvent::ScaleFactorChanged {
            scale_factor: window.scale_factor(),
        });
        window.request_redraw();
        Ok(())
    }

    fn resize_targets(&mut self, size: PhysicalSize<u32>) -> Result<(), NativeWindowError> {
        if self
            .offscreen
            .as_ref()
            .is_some_and(GpuOffscreenTarget::is_device_lost)
        {
            if let Some(window) = self.window.clone() {
                self.recover_gpu(window)?;
                return Ok(());
            }
        }

        let next_size = (size.width, size.height);
        if self.drawable_size == next_size {
            return Ok(());
        }

        // Resize the render target first so allocation/validation failures
        // leave the currently configured presentation surface untouched.
        // Device loss during either resize is handled by recreating both targets
        // against the current window size before another frame is drawn.
        if size.width != 0 && size.height != 0 {
            let resize_result = {
                let offscreen = self.offscreen.as_mut().ok_or_else(|| {
                    NativeWindowError::Backend("GPU render target is not initialized".into())
                })?;
                offscreen.resize(size.width, size.height)
            };
            if let Err(error) = resize_result {
                // Device loss can race the initial check above. Recover here
                // instead of turning a transient loss during allocation into
                // a fatal window-event failure.
                if self
                    .offscreen
                    .as_ref()
                    .is_some_and(GpuOffscreenTarget::is_device_lost)
                {
                    if let Some(window) = self.window.clone() {
                        self.recover_gpu(window)?;
                        return Ok(());
                    }
                }
                return Err(NativeWindowError::Backend(error.to_string()));
            }
        }

        let surface_resize_result = {
            let surface = self.surface.as_mut().ok_or_else(|| {
                NativeWindowError::Backend("GPU surface is not initialized".into())
            })?;
            surface.resize(size.width, size.height)
        };
        if let Err(error) = surface_resize_result {
            // The device may be lost after the off-screen resize completed but
            // before the swapchain was reconfigured. Rebuild both resources as
            // one recovery operation so their dimensions/context cannot drift.
            if self
                .offscreen
                .as_ref()
                .is_some_and(GpuOffscreenTarget::is_device_lost)
            {
                if let Some(window) = self.window.clone() {
                    self.recover_gpu(window)?;
                    return Ok(());
                }
            }
            return Err(NativeWindowError::Backend(error.to_string()));
        }

        self.drawable_size = next_size;
        self.pending_events.push(HostEvent::Resized {
            width: size.width,
            height: size.height,
        });
        Ok(())
    }

    fn present(&mut self) -> Result<GpuPresentStatus, NativeWindowError> {
        if self.drawable_size.0 == 0 || self.drawable_size.1 == 0 {
            return Ok(GpuPresentStatus::Skipped);
        }
        let Some(window) = self.window.as_ref() else {
            return Ok(GpuPresentStatus::Skipped);
        };
        let offscreen = self.offscreen.as_ref().ok_or_else(|| {
            NativeWindowError::Backend("GPU render target is not initialized".into())
        })?;
        let surface = self
            .surface
            .as_mut()
            .ok_or_else(|| NativeWindowError::Backend("GPU surface is not initialized".into()))?;

        window.pre_present_notify();
        surface
            .present(offscreen)
            .map_err(|error| NativeWindowError::Backend(error.to_string()))
    }

    fn schedule_next_frame(&mut self, event_loop: &ActiveEventLoop, control: HostRunControl) {
        match control {
            HostRunControl::Redraw => {
                self.redraw_deadline = None;
                event_loop.set_control_flow(ControlFlow::Wait);
                if self.drawable_size.0 != 0 && self.drawable_size.1 != 0 {
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
            HostRunControl::RedrawAfter(delay) => {
                if self.drawable_size.0 == 0 || self.drawable_size.1 == 0 {
                    self.redraw_deadline = None;
                    event_loop.set_control_flow(ControlFlow::Wait);
                } else if let Some(deadline) = Instant::now().checked_add(delay) {
                    self.redraw_deadline = Some(deadline);
                    event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                } else {
                    self.redraw_deadline = None;
                    event_loop.set_control_flow(ControlFlow::Wait);
                }
            }
            HostRunControl::Wait => {
                self.redraw_deadline = None;
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            HostRunControl::Exit => unreachable!("exit is handled before scheduling"),
        }
    }
}

impl<F> ApplicationHandler for NativeGpuApp<F>
where
    F: FnMut(
        &mut GpuOffscreenTarget<'static>,
        Vec<HostEvent>,
        &mut NativeClipboard,
    ) -> Result<HostRunControl, GpuRenderError>,
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::Wait);
        if self.window.is_some() {
            return;
        }

        let attributes = WindowAttributes::default()
            .with_title(self.title.clone())
            .with_inner_size(self.initial_size)
            .with_resizable(self.resizable);
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                self.failure = Some(NativeWindowError::Backend(error.to_string()));
                event_loop.exit();
                return;
            }
        };
        window.set_ime_allowed(true);

        if let Err(error) = self.initialize_gpu(window) {
            self.failure = Some(error);
            event_loop.exit();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.drawable_size.0 == 0 || self.drawable_size.1 == 0 {
            self.redraw_deadline = None;
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        let Some(deadline) = self.redraw_deadline else {
            return;
        };
        if Instant::now() < deadline {
            return;
        }

        self.redraw_deadline = None;
        event_loop.set_control_flow(ControlFlow::Wait);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self
            .window
            .as_ref()
            .is_none_or(|window| window.id() != window_id)
        {
            return;
        }

        self.input.process_window_event(&event);
        match event {
            WindowEvent::CloseRequested => {
                self.pending_events.push(HostEvent::CloseRequested);
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::Resized(size) => {
                if let Err(error) = self.resize_targets(size) {
                    self.failure = Some(error);
                    event_loop.exit();
                    return;
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                if self
                    .offscreen
                    .as_ref()
                    .is_some_and(GpuOffscreenTarget::is_device_lost)
                {
                    if let Some(window) = self.window.clone() {
                        if let Err(error) = self.recover_gpu(window) {
                            self.failure = Some(error);
                            event_loop.exit();
                        }
                    }
                    return;
                }

                let input = self.input.take_frame();
                self.pending_events.push(HostEvent::RedrawRequested);
                self.pending_events.push(HostEvent::Input(input));
                let events = std::mem::take(&mut self.pending_events);
                let draw_result = {
                    let Some(offscreen) = self.offscreen.as_mut() else {
                        self.failure = Some(NativeWindowError::Backend(
                            "GPU render target is not initialized".into(),
                        ));
                        event_loop.exit();
                        return;
                    };
                    (self.draw)(offscreen, events, &mut self.clipboard)
                };
                let control = match draw_result {
                    Ok(control) => control,
                    Err(error)
                        if matches!(&error, GpuRenderError::DeviceLost(_))
                            || self
                                .offscreen
                                .as_ref()
                                .is_some_and(GpuOffscreenTarget::is_device_lost) =>
                    {
                        if let Some(window) = self.window.clone() {
                            if let Err(recovery_error) = self.recover_gpu(window) {
                                self.failure = Some(recovery_error);
                                event_loop.exit();
                            }
                        }
                        return;
                    }
                    Err(error) => {
                        self.failure = Some(NativeWindowError::Backend(error.to_string()));
                        event_loop.exit();
                        return;
                    }
                };
                // Poll and surface asynchronous WGPU validation/backend errors
                // instead of silently presenting a corrupted frame.
                let uncaptured_error = self
                    .offscreen
                    .as_ref()
                    .and_then(GpuOffscreenTarget::take_uncaptured_error);
                if self
                    .offscreen
                    .as_ref()
                    .is_some_and(GpuOffscreenTarget::is_device_lost)
                {
                    if let Some(window) = self.window.clone() {
                        if let Err(error) = self.recover_gpu(window) {
                            self.failure = Some(error);
                            event_loop.exit();
                        }
                    }
                    return;
                }
                if let Some(error) = uncaptured_error {
                    self.failure = Some(NativeWindowError::Backend(format!(
                        "uncaptured WGPU error during frame rendering: {error}"
                    )));
                    event_loop.exit();
                    return;
                }
                if control == HostRunControl::Exit {
                    event_loop.exit();
                    return;
                }
                let present_status = match self.present() {
                    Ok(status) => status,
                    Err(error) => {
                        if self
                            .offscreen
                            .as_ref()
                            .is_some_and(GpuOffscreenTarget::is_device_lost)
                        {
                            if let Some(window) = self.window.clone() {
                                if let Err(recovery_error) = self.recover_gpu(window) {
                                    self.failure = Some(recovery_error);
                                    event_loop.exit();
                                }
                            }
                        } else {
                            self.failure = Some(error);
                            event_loop.exit();
                        }
                        return;
                    }
                };

                let uncaptured_error = self
                    .offscreen
                    .as_ref()
                    .and_then(GpuOffscreenTarget::take_uncaptured_error);
                if self
                    .offscreen
                    .as_ref()
                    .is_some_and(GpuOffscreenTarget::is_device_lost)
                {
                    if let Some(window) = self.window.clone() {
                        if let Err(error) = self.recover_gpu(window) {
                            self.failure = Some(error);
                            event_loop.exit();
                        }
                    }
                    return;
                }
                if let Some(error) = uncaptured_error {
                    self.failure = Some(NativeWindowError::Backend(format!(
                        "uncaptured WGPU error during frame presentation: {error}"
                    )));
                    event_loop.exit();
                    return;
                }

                if present_status == GpuPresentStatus::Presented {
                    self.recovery_attempts = 0;
                    self.schedule_next_frame(event_loop, control);
                } else {
                    // A timed-out or temporarily outdated swapchain must not
                    // silently stall an app whose draw callback chose Wait.
                    self.schedule_next_frame(
                        event_loop,
                        HostRunControl::RedrawAfter(Duration::from_millis(16)),
                    );
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.pending_events
                    .push(HostEvent::ScaleFactorChanged { scale_factor });
                if let Some(window) = self.window.clone() {
                    if let Err(error) = self.resize_targets(window.inner_size()) {
                        self.failure = Some(error);
                        event_loop.exit();
                        return;
                    }
                    window.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => {
                self.pending_events
                    .push(HostEvent::FocusChanged { focused });
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { .. }
            | WindowEvent::ModifiersChanged(_)
            | WindowEvent::Ime(_)
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::CursorLeft { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. } => {
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::NativeWindowSurface;
    use crate::{GpuRequestOptions, HostError, HostRunControl, HostWindowConfig};

    #[test]
    fn gpu_host_rejects_invalid_dimensions_before_gpu_initialization() {
        let result = NativeWindowSurface::run_gpu_with_config_control(
            HostWindowConfig::new("invalid GPU host", 0, 480),
            GpuRequestOptions::default(),
            |_, _, _| Ok(HostRunControl::Wait),
        );

        assert!(matches!(
            result,
            Err(crate::NativeWindowError::Host(HostError::InvalidDimensions))
        ));
    }

    #[test]
    fn gpu_host_rejects_unrepresentable_framebuffer_size_before_gpu_initialization() {
        let result = NativeWindowSurface::run_gpu_with_config_control(
            HostWindowConfig::new("oversized GPU host", u32::MAX, u32::MAX),
            GpuRequestOptions::default(),
            |_, _, _| Ok(HostRunControl::Wait),
        );

        assert!(matches!(
            result,
            Err(crate::NativeWindowError::Host(HostError::SizeOverflow))
        ));
    }
}
