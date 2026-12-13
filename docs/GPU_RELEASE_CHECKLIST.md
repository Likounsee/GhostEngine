# GPU/CPU backend selection: release checklist

Scope: letting an application pick CPU, GPU or Auto for 2D rendering (`Renderer`, `run_with_acceleration_control`). This is separate from the 2D V1.2 checklist in [RELEASE_CHECKLIST.md](RELEASE_CHECKLIST.md), which excludes GPU work. Items are checked only when evidence exists; unvalidated hardware is not claimed.

## Done (code and local evidence)

- [x] Modes `Cpu`, `Gpu`, `Auto`; `Auto` is the default for `RendererConfig` and `GpuAccelerationConfig`, with CPU fallback on missing/slow GPU or failed parity checks.
- [x] Off-screen `Renderer` and native-window `run_with_acceleration_control(_cached)` use the same `DisplayList` code for every backend.
- [x] `Auto` benchmark: six deterministic scenes including shaped/bidirectional text (versioned Noto Sans Hebrew SIL-OFL fixture), parity guard, software adapters rejected, application-owned cache keyed on adapter/driver/backend/probe version, optional `max_age` re-probe policy.
- [x] Forced `Gpu` mode reports the adapter in use.
- [x] CPU/GPU parity on translucent rectangle batches (the former `fill_rect` alpha divergence is resolved and tested).
- [x] Maintainer run on one physical adapter (NVIDIA GeForce RTX 5080, Vulkan, Windows): full library test suite passes (1,072 tests), Auto selects the GPU, `Renderer` CPU vs GPU shows 0 differing pixels on the demo scene.
- [x] Demos for all three modes: `renderer_backend_demo`, `acceleration_window_demo`, `planet_showcase`.
- [x] CPU-only build (`--no-default-features`) compiles and passes its tests.

## Before tagging a release

- [ ] Green GitHub Actions run (`ghostengine.yml`, `gpu.yml`) on the exact release commit for Windows, Linux and macOS. Not checked from this environment; read the run on GitHub.
- [x] Keep `gpu-wgpu` in Cargo's `default` feature set: GPU acceleration is a core capability for consuming applications. CPU-only builds remain available through `--no-default-features`.
- [x] Proposed release version: `0.2.0`; draft GPU release notes are in [GPU_RELEASE_NOTES_0.2.0.md](GPU_RELEASE_NOTES_0.2.0.md). Do not tag until the exact-commit CI, packaging and platform validation gates below are green.
- [ ] Run `cargo package -p ghostengine --locked` and the external-consumer smoke test with the new modules.
- [ ] Refresh the dependency license audit if the lockfile changed.

## Not required to release, tracked as known limits

- Hardware validation covers one adapter. Other GPUs, D3D12, Metal and integrated GPUs are unverified; field reports and logs are the intended way to find problems there.
- MSAA 2x on D3D12 and Metal stays disabled until validated.
- Stroke geometry is still generated on the CPU and dominates stroke-heavy frames (about 0.5 ms of CPU for 17 us of GPU in the probe scene).
- Only rectangular clips are GPU-native; the Auto benchmark now includes shaped/bidirectional text with a versioned SIL-OFL font fixture.
- Nearest-neighbour texture sampling exactly on a texel boundary is implementation-defined and can differ by one texel between drivers.

See [GPU_ACCELERATION.md](GPU_ACCELERATION.md) for the status table and command inventory.
