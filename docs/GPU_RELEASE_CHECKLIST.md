# GPU/CPU backend selection: release checklist

Scope: letting an application pick CPU, GPU or Auto for 2D rendering (`Renderer`, `run_with_acceleration_control`). This is separate from the 2D V1.2 checklist in [RELEASE_CHECKLIST.md](RELEASE_CHECKLIST.md), which excludes GPU work. Items are checked only when evidence exists; unvalidated hardware is not claimed.

## Done (code and recorded CI / maintainer evidence)

- [x] Modes `Cpu`, `Gpu`, `Auto`; `Auto` is the default for `RendererConfig` and `GpuAccelerationConfig`, with CPU fallback on missing/slow GPU or failed parity checks.
- [x] Off-screen `Renderer` and native-window `run_with_acceleration_control(_cached)` use the same `DisplayList` code for every backend.
- [x] `Auto` benchmark: six deterministic scenes including shaped/bidirectional text (versioned Noto Sans Hebrew SIL-OFL fixture), parity guard, software adapters rejected, application-owned cache keyed on adapter/driver/backend/probe version, optional `max_age` re-probe policy.
- [x] Forced `Gpu` mode reports the adapter in use.
- [x] CPU/GPU parity on translucent rectangle batches (the former `fill_rect` alpha divergence is resolved and tested).
- [x] Maintainer run on one physical adapter (NVIDIA GeForce RTX 5080, Vulkan, Windows): full library test suite passes (1,072 tests), Auto selects the GPU, `Renderer` CPU vs GPU shows 0 differing pixels on the demo scene.
- [x] Demos for all three modes: `renderer_backend_demo`, `acceleration_window_demo`, `planet_showcase`.
- [x] CPU-only build (`--no-default-features`) compiles and passes its tests.

## Before tagging a release

- [x] Green GitHub Actions runs on exact commit `0d917152d6246ccf90b866d1a3c8a73f8f9958af`: `GhostEngine CI` run [49160554638](https://github.com/Likounsee/GhostEngine/actions/runs/49160554638) and `GPU backend validation` run [49160554596](https://github.com/Likounsee/GhostEngine/actions/runs/49160554596). All jobs completed successfully: Rust 1.87, all-feature tests and packaging on Windows/Linux/macOS, Linux distro builds (Debian 12/Fedora/Arch), and GPU-enabled tests/native-host validation on Windows/Linux/macOS hosted runners. This is hosted CI evidence, not physical-device validation.
- [x] Keep `gpu-wgpu` in Cargo's `default` feature set: GPU acceleration is a core capability for consuming applications. CPU-only builds remain available through `--no-default-features`.
- [x] Proposed release version: `0.2.0`; draft GPU release notes are in [GPU_RELEASE_NOTES_0.2.0.md](GPU_RELEASE_NOTES_0.2.0.md). Do not tag until the exact-commit CI, packaging and platform validation gates below are green.
- [x] Run `cargo package -p ghostengine --locked` and the external-consumer smoke test: both passed in the exact-commit CI matrix on Windows, Linux and macOS.
- [x] Dependency license audit and third-party notice generation passed on the Linux CI job; Cargo.lock did not change in commit `0d91715`, so no audit refresh was needed for that commit.

## Still open — release and feature limits

- Physical off-screen validation covers NVIDIA GeForce RTX 5080 (Vulkan) and AMD Radeon 780M (D3D12, driver `32.0.32029.2010`); the 4x MSAA validation passed on the Radeon at commit `a3b2be11c260649aa905e5711dd079453e941cfa`. Physical Metal and native-presentation validation remain open.
- 2x MSAA is excluded because WebGPU permits only sample counts 1 and 4; it is not a pending backend validation task.
- Straight, single-contour, collinear, round-capped strokes now use an analytic GPU capsule fast path in target-wide MSAA mode, including antialiased commands. Translation, clipping and antialias-routing tests plus translucent CPU/GPU pixel checks pass in GPU CI on Windows/Linux/macOS: [run 49168963798](https://github.com/Likounsee/GhostEngine/actions/runs/49168963798). Opaque round-join polylines and closed contours now expand into analytic GPU capsule instances; straight collinear contours remain one instance. GPU CI now includes an adapter-backed CPU-reference comparison for a bent round-join stroke away from antialiased boundaries. It also verifies translated round-join capsules remain inside a framebuffer-space rectangular clip and match the CPU reference away from coverage edges. Translucent multi-instance strokes and non-round cap/join cases deliberately retain CPU fallback. `GpuFrameStats::native_capsule_instances` reports the analytic capsule count separately from general gradient instances. Broader CPU/GPU pixel parity remains open in [#10](https://github.com/Likounsee/GhostEngine/issues/10). The recorded probe showed about 0.5 ms CPU translation versus about 17 µs GPU execution for the broader stroke workload.
- Only rectangular display-list clips are GPU-native; non-rectangular clip-stack/mask support remains open in [#11](https://github.com/Likounsee/GhostEngine/issues/11). The Auto benchmark includes shaped/bidirectional text with a versioned SIL-OFL font fixture.
- The CPU raster benchmark workflow is manual and was not dispatched in this run; no new CPU benchmark result is claimed.
- Nearest-neighbour texture sampling exactly on a texel boundary is implementation-defined and can differ by one texel between drivers.

See [GPU_ACCELERATION.md](GPU_ACCELERATION.md) for the status table and command inventory.


## Path clipping compatibility note (current branch)

Non-rectangular `DisplayList` path clips are currently supported through a correctness-first compatibility route: the complete display list is replayed by the CPU renderer into a framebuffer, that framebuffer is uploaded as a texture, and the GPU submits the resulting full-frame textured draw. This preserves command ordering, nested clip intersections and CPU reference semantics, but it is **not native GPU clipping** and incurs a full-frame CPU render plus upload whenever a path clip is present. The native GPU clip-mask/stencil implementation in issue [#11](https://github.com/Likounsee/GhostEngine/issues/11) remains open and is not an acceptance claim for this draft release.

The path-clip parity regression is present on the `GhostEngine` branch at commit `8fa12bb79be9266adc2431484199a6f86a4d6096`. Exact-commit `GhostEngine CI` and `GPU backend validation` runs are still in progress; do not mark the release gate green until both finish successfully.
