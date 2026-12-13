# GhostEngine 2D — external application quickstart

This guide describes the supported integration boundary for a Rust desktop
application. The application owns its domain logic and layout; GhostEngine
receives drawing operations and produces the 2D frame.

## Dependency

From an independent Cargo project:

```toml
[dependencies]
ghostengine = { version = "0.1", features = ["native-window"] }
```

For a local checkout, replace the version with a path dependency pointing to
`ghostengine/crates/ghostengine`.

The default build includes the CPU renderer, the WGPU-backed 2D acceleration
backend, text/UI primitives, SIMD and parallel-rendering support. Renderer
configuration defaults to `Auto`: it selects GPU only when the startup probe
shows a real gain and the pixel-parity checks pass, otherwise it falls back to
CPU. `native-window` adds the cross-platform desktop window and CPU-framebuffer
presentation adapter; applications that want GPU-native window presentation
should enable `gpu-native-window` and use the accelerated host below. Use
`image-decoding` only when the application wants GhostEngine's optional image
decoders.

## Minimal native application

```rust
use ghostengine::prelude::{
    fill_rect, Color, DesktopHost, HostEvent, HostRunControl, Rect,
};
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    DesktopHost::run_with_host_events_control(
        "My application",
        1280,
        720,
        |framebuffer, events, _clipboard| {
            if events.iter().any(|event| matches!(event, HostEvent::CloseRequested)) {
                return HostRunControl::Exit;
            }

            // The application decides what the frame contains.
            // GhostEngine owns the CPU rasterization and presentation.
            framebuffer.clear(Color::rgb(24, 28, 36));
            fill_rect(
                framebuffer,
                Rect::new(48, 48, 320, 120),
                Color::rgb(55, 125, 210),
            );

            // RedrawAfter is suitable for paced animation. For a static UI,
            // return Wait and redraw only after input or another host event.
            HostRunControl::RedrawAfter(Duration::from_millis(16))
        },
    )?;
    Ok(())
}
```

The example uses the concise public `ghostengine::prelude` import surface for the host, framebuffer, geometry, color and a basic drawing primitive. The full crate-root API remains available for advanced consumers. A real application
would process normalized `HostEvent` values, update its own UI/DOM/document
state, then issue drawing operations into the supplied framebuffer or use
GhostEngine's public display-list, text, texture, path and UI APIs.

## Responsibility boundary

| Responsibility | Owner |
|---|---|
| HTML parsing, DOM, CSS cascade and browser layout | Browser |
| Game discovery, accounts, catalog and launcher state | Launcher |
| Document model, editing commands and pagination | Office application |
| 2D rasterization, paths, strokes, gradients and blending | GhostEngine |
| Text shaping/rasterization and image/texture drawing | GhostEngine |
| Layers, clipping, composition and framebuffer output | GhostEngine |
| Window lifecycle and normalized desktop input events | GhostEngine host adapter |
| App-specific widget/DOM-to-drawing translation | Consumer application |

GhostEngine is not an HTML/CSS engine, application framework, window manager or
input-method implementation. Consumer-specific layout and semantics remain in
the consumer. It may use its own adapter to translate those structures into
GhostEngine drawing commands; this does not require modifying GhostEngine.

## Platform dispatch

Applications use one GhostEngine API on every supported desktop OS:

```text
Application
    |
Public GhostEngine API
    |
CPU 2D renderer + common host/event contract
    |
Native desktop adapter (Winit + Softbuffer)
    |
Windows native window system
Linux X11 or Wayland
macOS native window system
```

Winit and Softbuffer provide the OS-specific window/event/presentation
implementations behind the public GhostEngine API. GhostEngine does not need
three separate renderer APIs, and Linux distributions do not need individual
GhostEngine backends. Debian, Ubuntu, Fedora, Arch and derivatives use the
same Linux target build, provided the required runtime libraries and a
supported X11 or Wayland session are available.

The `native-window` adapter uses a callback-driven lifecycle because Winit
owns its event loop. Return:

- `HostRunControl::Wait` for an event-driven/static interface.
- `HostRunControl::Redraw` for continuous rendering.
- `HostRunControl::RedrawAfter(Duration)` for paced animation.
- `HostRunControl::Exit` to close the application.

Do not attempt to poll Winit synchronously through `HostBackend`. The
synchronous `HostBackend` contract and `HeadlessHost` remain available for
headless and poll-driven hosts.

## Build and validation

From the GhostEngine repository:

```sh
cargo check -p ghostengine --features native-window
cargo test -p ghostengine --all-features
cargo run -p ghostengine --features native-window --example native_ui_demo
cargo run -p ghostengine --features native-window --example native_animation_demo
```

The CI matrix compiles the packaged crate from an independent consumer project
with `native-window` enabled on Windows, Linux and macOS. This proves the
public dependency and API compile together; it does not replace manually
opening a native window on each physical desktop.

Linux runtime validation must cover both X11 and Wayland. A successful build
on one Linux runner does not prove that both display protocols or every
distribution-specific runtime environment is available.


## One-call CPU/GPU selection

Enable the optional `gpu-native-window` feature when the application wants the unified native host. The same callback records a `DisplayList`; GhostEngine chooses its executor:

```toml
[dependencies]
ghostengine = { version = "0.1", features = ["gpu-native-window"] }
```

```rust
use ghostengine::prelude::{
    run_with_acceleration_control, Color, GpuAccelerationConfig,
    GpuAccelerationMode, HostEvent, HostRunControl, HostWindowConfig,
};

let report = run_with_acceleration_control(
    HostWindowConfig::new("My application", 1280, 720),
    GpuAccelerationConfig::default(),
    |frame, events, _clipboard| {
        if events.iter().any(|event| matches!(event, HostEvent::CloseRequested)) {
            return HostRunControl::Exit;
        }
        frame.clear_color(Color::rgb(24, 28, 36));
        // Record the application's usual DisplayList drawing commands here.
        HostRunControl::Wait
    },
)?;
println!("Selected {:?}: {}", report.backend, report.reason);
```

- `Auto` is the default configuration: it runs a bounded 640×360 benchmark over six workloads (rectangles, antialiased path fills, antialiased strokes, linear/radial gradients, rotated bilinear textures, and shaped/bidirectional text; 2 warmups, 7 samples each). The text workload uses the versioned Noto Sans Hebrew test fixture under SIL Open Font License 1.1. It selects GPU only when the summed GPU frame cost (CPU translation + submission + GPU execution) is at least 10% below CPU replay, no single scene is both more than 2× and more than 1 ms slower on GPU, and a CPU-vs-GPU pixel-parity check on every scene passes. Software adapters are rejected unless a fallback adapter was explicitly requested. The report lists per-scene timings and the reason for the choice.
- Persisting the decision is the application's job: build a `GpuAccelerationCache::from_report(&report)`, store `cache.serialize()` in your own settings, and pass `GpuAccelerationCache::parse(..)` to `run_with_acceleration_control_cached`. The entry is reused only while adapter name, vendor/device IDs, driver, backend and `ACCELERATION_PROBE_VERSION` are unchanged. GhostEngine never reads or writes files for this. `cargo run --release --features gpu-native-window --example gpu_acceleration_probe` prints a report and demonstrates the cache.
- If Auto's surface-compatible GPU startup fails before the first application frame, GhostEngine reopens the CPU host. After the callback has run, it does not replay the callback on CPU because doing so could duplicate application side effects.

The startup benchmark is a generic heuristic, not a guarantee for every application's workload. Applications with a known workload can persist the returned decision and expose a manual CPU/GPU override. GPU device-loss recovery remains handled by the GPU host. The regular CPU host remains available without the `gpu-native-window` feature.

## Off-screen rendering with a chosen backend

`Renderer` runs a `DisplayList` on the CPU or the GPU and returns a `Framebuffer`, with no window. It is the easiest way to pick a backend, switch at run time or compare both on the same scene. It works without the `gpu-wgpu` feature (CPU only).

```rust
use ghostengine::prelude::*;

let mut renderer = Renderer::new(640, 360, RendererConfig::default())?;
println!("{:?}: {}", renderer.active_backend(), renderer.reason());

let mut list = DisplayList::new();
list.clear_color(Color::rgb(18, 22, 30)); // record a clear first
list.fill_rect(Rect::new(40, 40, 300, 180), Color::rgba(220, 70, 60, 140));
renderer.render(&list)?;
let image: &Framebuffer = renderer.framebuffer()?; // GPU: synchronous readback

renderer.switch_backend(RenderBackend::Cpu)?;
```

- `RendererConfig::default()` selects `Auto`. `RenderBackend::Cpu` never initializes the GPU; `Gpu` requires a working adapter and target unless `RendererConfig::with_cpu_fallback(true)` is set. `Auto` runs the multi-workload benchmark and falls back to CPU whenever the GPU is unavailable, slower, or fails the parity guard.
- With fallback enabled, a GPU failure during `render` (including device loss) re-renders the same list on the CPU and stays there; `reason()` says why.
- `framebuffer()` on the GPU backend reads the target back and converts premultiplied RGBA to straight alpha. It is a diagnostic/export path, not a presentation path.
- `compare_framebuffers(a, b, threshold)` returns differing pixel counts, the largest channel difference and the mean difference, for CPU-vs-GPU checks. `cargo run --release --example renderer_backend_demo` renders one scene on both backends and prints the comparison.
- Persisting the `Auto` decision stays the application's job: pass `RendererConfig::with_cache(..)` and store `GpuAccelerationCache::from_report(renderer.acceleration_report()?)`.

To try the three modes in a native window with one drawing callback, run `cargo run --release --features gpu-native-window --example acceleration_window_demo -- cpu|gpu|auto`; on close it prints the backend used, the adapter and the reason.
