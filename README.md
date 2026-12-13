<p align="center">
  <img src="docs/assets/ghostengine-logo.png" alt="GhostEngine logo" width="420">
</p>

# GhostEngine

**GhostEngine is an independent, lightweight 2D graphics engine written in Rust, with 3D planned after the GPU phase.**

Its goal is to implement its own rendering technology: geometry processing, rasterization, compositing, resource management and rendering algorithms. GhostEngine is not a wrapper around an existing graphics engine or graphics API.

The native desktop host targets **Windows, Linux and macOS** behind one application-facing GhostEngine API. Production application integrations are separate projects; GhostEngine V1 is delivered as a reusable Rust library with examples and an independent external-consumer test. ArchiaOS is a possible future platform, but it is not an immediate development target.

> **Project status:** the reusable CPU 2D core includes clipped primitives, anti-aliased drawing and fills, paths and strokes, gradients, affine transforms, nested clipping, texture sampling, damage-region layer composition, transformed layer filtering and source-over, multiply, screen and add blending, display lists with recording-time OpenType shaping and bidirectional text ordering, retained UI components, TrueType/OpenType glyph rasterization and text layout. The optional `image-decoding` feature decodes BMP, JPEG, PNG and PNM files into CPU textures. Optional Windows, Linux and macOS window adapters present completed CPU framebuffers and forward normalized input; the Winit runner supports event-driven and paced animation. The software 3D pipeline is not implemented yet. The 2D implementation is covered by deterministic unit tests and headless examples; performance work is measured with `cpu_raster_bench`.

## Vision

Build a graphics engine that is:

- **Fully self-developed:** rendering algorithms and execution pipeline belong to GhostEngine.
- **Lightweight:** small core, modular features, controlled memory use and minimal mandatory dependencies.
- **Fast:** multithreaded CPU rendering, SIMD optimizations, efficient data layouts and minimal memory traffic.
- **Portable:** Windows, Linux and macOS, with platform-specific presentation isolated behind small adapters.
- **Reusable:** one engine for PeaceEmu, Archia Browser, the Office suite, ArchiaOS in the future, and third-party applications.
- **Testable:** deterministic software rendering and automated image-based tests without requiring a GPU.

## GhostEngine-owned rendering and GPU acceleration

GhostEngine owns its rendering algorithms and command/resource model. The **WGPU** hardware backend is included in the default Cargo feature set and serves only as the platform/driver interface; WGPU is not a replacement rendering engine. The CPU renderer remains available as the deterministic reference and automatic fallback, and CPU-only consumers can disable default features with `--no-default-features`.

We will implement our own:

- 2D and 3D rendering pipelines.
- Rasterizers and pixel processing.
- Geometry transformations, clipping and interpolation.
- Depth testing, blending and compositing.
- Resource and memory management.
- Render command representation and execution.
- Optimization and scheduling systems.

The operating system still has to display the final image. In V1, applications call the single `DesktopHost` facade; it delegates window creation, event handling and CPU-framebuffer presentation to Winit and Softbuffer. Those libraries select the native Windows, Linux (X11/Wayland) or macOS implementation for the compilation target. This is presentation plumbing, not a rendering engine: the image itself is produced by GhostEngine.

Choosing CPU or GPU rendering (`Auto` is the default for renderer configurations; it benchmarks once and falls back to CPU):

```rust
use ghostengine::prelude::*;

// Off-screen: same DisplayList, any backend.
let mut renderer = Renderer::new(1280, 720, RendererConfig::new(RenderBackend::Auto))?;
renderer.render(&list)?;
let frame = renderer.framebuffer()?; // &Framebuffer, regardless of backend
println!("{:?}: {}", renderer.active_backend(), renderer.reason());

// Native window (feature `gpu-native-window`): Cpu, Gpu or Auto.
run_with_acceleration_control(
    HostWindowConfig::new("App", 1280, 720),
    GpuAccelerationConfig::new(GpuAccelerationMode::Auto),
    |list, events, _clipboard| { /* record the frame into `list` */ HostRunControl::Wait },
)?;
```

Runnable demos: `renderer_backend_demo`, `acceleration_window_demo` and `planet_showcase` (each takes `cpu`, `gpu` or `auto`). Release status: [docs/GPU_RELEASE_CHECKLIST.md](docs/GPU_RELEASE_CHECKLIST.md).

GPU acceleration is a core 2D capability and the `gpu-wgpu` feature is enabled by default. `RendererConfig::default()` and `GpuAccelerationConfig::default()` select `Auto`: a multi-workload benchmark with a CPU-vs-GPU parity guard and an application-owned decision cache. `Renderer` applies this to off-screen rendering, and `run_with_acceleration_control` does the same for GPU-native windows. The traditional `DesktopHost` CPU-framebuffer API remains available for compatibility; applications wanting GPU-native presentation enable `gpu-native-window`. Hardware validation so far covers one adapter (NVIDIA GeForce RTX 5080, Vulkan); see the validation record in [the GPU acceleration status](docs/GPU_ACCELERATION.md). The current backend supports off-screen rendering, ordered display-list batches, rectangles, triangles, sampled textures, GPU gradient evaluation, path tessellation and selected native stroke meshes, with CPU-generated fallbacks for unsupported cases. It is not yet a complete or production-validated GPU renderer. CPU rendering remains supported as an explicit backend and automatic fallback; minimal CPU-only builds can use `--no-default-features`. See [the GPU acceleration status](docs/GPU_ACCELERATION.md) for implemented coverage, limitations and validation gates.

### General-purpose GPU compute

The `gpu-wgpu` feature also exposes reusable WGSL compute pipelines (it is included by default and can be omitted in CPU-only builds). The API supports single- and multi-buffer storage bindings, caller-defined uniform parameter blocks, in-place `u32` buffer updates, one-dimensional dispatch sizing, GPU-generated indirect dispatch, validated GPU-to-GPU buffer copies, a bounded reusable bind-group cache, reusable readback staging and caller-owned CPU output buffers. See the [single-buffer demo](ghostengine/crates/ghostengine/examples/gpu_compute_demo.rs), [multi-buffer demo](ghostengine/crates/ghostengine/examples/gpu_compute_multi_demo.rs), [indirect-dispatch demo](ghostengine/crates/ghostengine/examples/gpu_compute_indirect_demo.rs) and [CPU/GPU parity benchmark](ghostengine/crates/ghostengine/examples/gpu_compute_bench.rs). Readback examples are synchronous diagnostics, not frame-loop APIs. The compute path is under active development and uses WGPU's shared backend abstraction; runtime compatibility still needs validation across supported operating systems and representative integrated/discrete devices.


## Performance and efficiency

Performance is a core requirement, not a later polish step.

### CPU rendering

The first renderer will be a first-class software renderer, designed to use modern CPUs efficiently:

- Multithreaded rendering with independent work units.
- Tile-based rasterization to improve parallelism and cache locality.
- SIMD paths where supported (for example SSE/AVX on x86 and NEON on ARM).
- Efficient pixel formats and memory layouts.
- Reuse of buffers and temporary storage.
- Minimal allocations and avoidable memory copies.
- Early rejection of invisible or unnecessary work.
- Benchmarks for throughput, latency and memory consumption.

Optimizations will be selected from measurements and profiling. Architecture-specific optimizations must retain a correct portable fallback.

### Lightweight by design

- A small core with optional modules.
- Default builds include the WGPU interface for core 2D GPU acceleration; CPU-only builds can omit it with `--no-default-features`, without requiring a GPU at runtime.
- No unnecessary background services.
- Explicit resource lifetimes and predictable memory ownership.
- Dependencies added only when they provide clear value.
- Applications should be able to include only the capabilities they need.

The engine will not promise performance figures before reproducible benchmarks exist.

## Planned capabilities

### 2D

- Pixels, lines, rectangles, rounded rectangles, circles and paths.
- Fills, strokes, gradients, clipping and transforms.
- Images, textures, opacity and blend modes.
- Anti-aliasing and high-DPI coordinate handling.
- Layers, off-screen targets and compositing.
- Text layout, glyph rasterization and font integration.

### 3D — future phase after GPU acceleration

- Vertices, indices, meshes and materials.
- Cameras, model/view/projection transforms.
- Triangle clipping, perspective-correct interpolation and depth buffering.
- Textures, lighting and a documented material/shader model.

3D starts only after the hardware-accelerated foundation is implemented and validated.

## Target architecture

The intended architecture separates the rendering core from platform integration:

```text
Applications
  |  PeaceEmu / Archia Browser / Office / other software
  v
GhostEngine public API / prelude
  |
  +-- CPU 2D renderer and common host contract
  |
  v
DesktopHost facade
  |
  v
Winit + Softbuffer adapter
  |
  +-- Windows native desktop implementation
  +-- Linux X11 or Wayland implementation
  +-- macOS native desktop implementation
```

The platform adapter is deliberately small. It handles the operating-system boundary; it does not decide how primitives, triangles, text or effects are rendered. The Winit path delivers normalized HostEvent values and uses HostRunControl for wait, immediate redraw, paced redraw and exit without exposing Winit types.

### Proposed Rust modules

The final crate boundaries will be chosen as implementation solidifies. The initial workspace should stay compact rather than creating many empty crates prematurely.

| Module | Responsibility |
|---|---|
| `core` | Public types, math, errors, formats and backend-independent contracts |
| `render` | Render commands, passes, frame execution and resource descriptions |
| `software` | CPU rasterizer, pixel buffers and software render targets |
| `2d` | 2D primitives, paths, fills, strokes and transforms |
| `3d` | Geometry pipeline, clipping, depth and 3D rasterization |
| `compositor` | Layers, surfaces, blending and composition |
| `text` | Text layout, glyph cache and font integration |
| `image` | Image resources and decoding/encoding adapters |
| `platform` | Minimal Windows, Linux and macOS presentation adapters |
| `gpu` | Optional WGPU-backed 2D off-screen renderer, resource caches and GPU display-list execution |

## Development priorities

1. **Finish GhostEngine 2D V1:** complete and harden rendering, paths, strokes, gradients, images, text, UI, composition, input, presentation and platform integration.
2. **Validate 2D V1:** confirm Windows/Linux/macOS host behavior, cross-platform CI, examples, API documentation and reproducible CPU performance baselines.
3. **Hardware acceleration:** complete the core 2D GPU backend, close feature-coverage and correctness gaps, validate on real devices and measure end-to-end performance. Keep CPU rendering as a supported fallback and correctness reference.
4. **3D rendering:** only after the GPU foundation works on real devices; reuse its resource and command architecture.
5. **Application integration:** Archia Browser, PeaceEmu, Office suite and ArchiaOS as their platform foundations become ready.

There is **no 2D V2 milestone** and no separate software-3D phase before GPU acceleration. See [docs/ROADMAP.md](docs/ROADMAP.md) for acceptance criteria, [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for technical boundaries, and [docs/RELEASE_CHECKLIST.md](docs/RELEASE_CHECKLIST.md) plus [docs/PLATFORM_VALIDATION.md](docs/PLATFORM_VALIDATION.md) for the 2D V1 release gate and real desktop validation record.

## Quality requirements

- Core rendering must work in CI without a display server or GPU.
- Deterministic rendering and pixel-output coverage must remain available.
- Multithreaded and single-threaded output must remain consistent.
- Portable fallback implementations must exist for optional SIMD paths.
- Benchmarks must measure rendering time and memory use on documented hardware.
- Performance changes must be evaluated against representative workloads.
- Platform-specific code must not leak into the rendering core.
- Dependencies and their licenses must be reviewed before adoption.

## Building

The initial workspace lives in the `ghostengine/` directory. From the repository root:

```bash
cd ghostengine
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test -p ghostengine --features image-decoding
cargo run -p ghostengine --example first_image -- first-image.ppm
cargo run -p ghostengine --example headless_host_demo
cargo run -p ghostengine --features native-window --example native_ui_demo
# The demo includes a system-clipboard reconnect action
cargo run -p ghostengine --features native-window --example native_animation_demo
cargo run -p ghostengine --release --example cpu_raster_bench -- 5
cargo run --release -p ghostengine --features native-window --example ghostengine_2d_extreme_showcase -- --preset extreme --size 1920x1080
```

The `first_image` example creates a 320×180 PPM image headlessly. The `headless_host_demo` example renders and presents a CPU framebuffer through `HeadlessHost` without opening a display or requiring a GPU. The `native_ui_demo` and `native_animation_demo` examples demonstrate the common native desktop host API through Winit and Softbuffer. New applications should use `ghostengine::prelude` and the `DesktopHost` facade (enable `native-window`); the obsolete minifb adapter and browser-preview demo have been removed. `native-window` is now the single maintained desktop integration path. See [the application quickstart](docs/APPLICATION_QUICKSTART.md), [the integration boundary](docs/APPLICATION_INTEGRATION.md) and [the V1 acceptance checklist](docs/V1_ACCEPTANCE.md). The GitHub Actions CI validates Rust 1.87 and runs formatting, Clippy, public API documentation, crate packaging, feature-specific test configurations, the full test suite and headless rendering examples on Windows, Linux and macOS. The CPU raster benchmark workflow is manual-only and is reserved for the post-validation measurement phase. Hosted-runner numbers are diagnostic and do not replace physical Windows/Linux benchmarks. The `ghostengine_2d_extreme_showcase` example opens a live native window with animated vector ribbons, a particle vortex, antialiased geometry, gradients, translucent layers and live frame telemetry. Run it with `--preset normal|high|extreme` and `--size WIDTHxHEIGHT`; see [docs/2D_EXTREME_SHOWCASE.md](docs/2D_EXTREME_SHOWCASE.md) for the workload and validation guidance. These automated checks do not replace interactive desktop validation on real hardware.

## License

Copyright (c) 2026 Likounsee.

GhostEngine is licensed under either the [MIT License](LICENSE-MIT) or the [Apache License, Version 2.0](LICENSE-APACHE), at your option. You may use, modify and redistribute GhostEngine, including in commercial projects, subject to the terms of the selected license.

The licenses require preservation of applicable copyright, license and attribution notices. They do not grant permission to use the GhostEngine name or logo as an endorsement of a third-party product. Using GhostEngine does not imply that Likounsee or the GhostEngine project endorses, sponsors or is affiliated with a project that incorporates it.
