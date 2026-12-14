# GhostEngine 0.2.0 — GPU acceleration (draft)

> Draft release notes. The version is proposed, not tagged. Do not publish until the exact release commit passes the Windows, Linux and macOS CI, crate packaging, external-consumer smoke test, dependency-license audit and the release checklist.

## Highlights

- WGPU-backed 2D acceleration is included in Cargo's default feature set.
- `RendererConfig::default()` and `GpuAccelerationConfig::default()` now select `Auto`.
- Auto benchmarks six deterministic workloads: rectangles, antialiased path fills, antialiased strokes, gradients, transformed textures, and shaped/bidirectional text.
- The text probe uses the versioned Noto Sans Hebrew fixture under SIL Open Font License 1.1. The benchmark version was incremented so cached decisions from the older five-scene probe are not reused.
- Auto selects the GPU only when the aggregate GPU frame cost clears the required 10% margin, no individual scene trips the slowdown veto, and CPU/GPU output passes the pixel-parity guard.
- CPU rendering remains available as an explicit backend and automatic fallback. CPU-only consumers can disable default features with `--no-default-features`.

## Integration notes

- The legacy `DesktopHost` API continues to present CPU framebuffers for compatibility.
- Applications that want GPU-native window presentation enable `gpu-native-window` and use `run_with_acceleration_control`.
- Off-screen applications can use `Renderer::default()` / `RendererConfig::default()` and inspect the selected backend and reason.

## Known limitations

- Stroke/path tessellation and coverage still perform significant CPU work; a GPU-native capsule/stroke primitive remains planned.
- Rectangular clips are GPU-native. Non-rectangular `DisplayList` path clips use a correctness-first CPU replay into a full-frame texture, followed by one GPU textured draw; this preserves semantics but is not native GPU clipping and adds full-frame CPU/upload cost. Native GPU mask/stencil clipping remains open in [issue #11](https://github.com/Likounsee/GhostEngine/issues/11).
- MSAA 2x remains disabled on D3D12 and Metal until those backends are validated.
- Physical GPU validation is limited to the reported NVIDIA GeForce RTX 5080 / Vulkan / Windows run. Hosted CI and software Vulkan tests do not establish compatibility on other physical adapters.
- The GPU renderer is not yet a complete production-validated implementation for every display-list command or device.

## Validation

- Exact-commit CI and crate packaging: pending for the release candidate.
- Physical validation outside the reported RTX 5080/Vulkan system: pending.
- The CPU raster benchmark workflow is manual-only; no new benchmark result is claimed by this draft.
