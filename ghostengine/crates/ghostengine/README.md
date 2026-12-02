# GhostEngine

GhostEngine is an independent Rust 2D rendering engine. This crate provides a CPU rasterizer, vector paths, text shaping and rasterization, textures, composition, retained UI, and host adapters.

The CPU renderer remains the portable reference and fallback. An optional WGPU backend executes supported 2D display-list work into GPU-resident targets; the dedicated `gpu-native-window` feature presents those targets directly to a native window without a CPU readback. The CPU/Softbuffer desktop host remains available independently.

## Minimum supported Rust version

Rust 1.87.

## Public application API

Applications should use the single application-facing API:

```rust
use ghostengine::prelude::{DesktopHost, HostEvent, HostRunControl};
```

The `native-window` feature enables the CPU/Softbuffer desktop host. The separate `gpu-native-window` feature enables `DesktopHost::run_gpu_with_config_control`, which uses a WGPU surface and presents the GPU render target directly. Both paths share the normalized host/event contract and Winit window lifecycle. The selected target implementation is Windows, Linux (X11 or Wayland), or macOS. Linux distributions such as Debian, Ubuntu, Fedora and Arch use the same matching Linux target build; they are not separate GhostEngine backends.

See the repository's [platform backend contract](../../docs/PLATFORM_BACKENDS.md) and [external application quickstart](../../docs/APPLICATION_QUICKSTART.md) for integration details.

## Feature flags

- `simd`: SIMD acceleration for supported CPU raster operations.
- `parallel-rendering`: parallel CPU rendering paths.
- `image-decoding`: BMP, JPEG, PNG, and PNM decoding.
- `native-input`: native keyboard, text/IME, and clipboard integration.
- `native-window`: cross-platform Winit windowing and Softbuffer CPU-framebuffer presentation; enables `native-input`.
- `gpu-wgpu`: optional WGPU-backed 2D rendering, off-screen targets, texture/gradient pipelines and GPU readback diagnostics.
- `gpu-native-window`: WGPU native-surface presentation and the GPU desktop host; enables `gpu-wgpu` and `native-window`.

The default features enable `simd`, `parallel-rendering` and `gpu-wgpu`. Disable defaults with `--no-default-features` for a CPU-only build.

## Examples

Run these commands from the `ghostengine/` workspace directory:

```sh
cargo test --workspace --all-targets --all-features
cargo run -p ghostengine --release --example first_image -- first-image.ppm
cargo run -p ghostengine --release --example headless_host_demo
cargo run -p ghostengine --release --example vector_path_showcase -- vector-showcase.ppm
cargo run -p ghostengine --release --features image-decoding --example image_pipeline_demo -- input.png output.ppm
cargo run -p ghostengine --release --features native-window --example native_ui_demo
cargo run -p ghostengine --release --features native-window --example native_animation_demo
```

The two native examples open interactive desktop windows and require a supported desktop session. On Linux, that means an available X11 or Wayland session and the runtime libraries required by the selected Winit/Softbuffer backend.

## License

Licensed under either of:

- Apache License, Version 2.0 (`LICENSE-APACHE`)
- MIT license (`LICENSE-MIT`)

at your option.
