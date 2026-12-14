# GhostEngine — Roadmap

A milestone is complete only when its acceptance criteria and tests pass. Scaffolding and documentation alone do not count.

## 1. GhostEngine 2D V1 — current priority

Finish one complete, reliable and reusable 2D engine. There is **no separate 2D V2 milestone**. Prioritize functional completeness, correctness, portability, performance and real application integration over speculative additions.

### Rendering and vector graphics
- Core errors, colors, pixel formats, geometry, transforms and validated render targets.
- CPU rasterization: clear, pixels, rectangles, lines, triangles, circles and rounded rectangles.
- Paths, fill rules, strokes, joins/caps, clipping and antialiasing.
- Linear, radial and conic gradients with consistent alpha compositing.
- Image/texture drawing, filtering, transforms, texture regions and nine-slice rendering.
- Ordered display lists, off-screen surfaces and reusable scratch storage.

### Text, UI and composition
- TTF/OTF loading, glyph rasterization, measurement and baseline layout.
- Shaping, bidirectional text, glyph caching and documented fallback behavior.
- Retained UI, layout, focus, pointer/keyboard/text input and interaction.
- Layers, opacity, blend modes, transforms and correct composition order.
- Damage tracking only when correctness and measurements justify it.

### Public host and presentation API
- One platform-independent application-facing API and deterministic headless host.
- Shared lifecycle, resize, scale-factor, focus, redraw, pointer, keyboard and text/IME events.
- Explicit presentation contract: dimensions, row stride, pixel format, alpha mode and color space.
- One shared desktop adapter behind the same API on Windows, Linux and macOS; Winit/Softbuffer select the native OS implementation. Validate Linux X11 and Wayland separately; Linux distributions do not get separate GhostEngine APIs. No OS-specific types in application rendering APIs.
- Typed capability queries and explicit unsupported-feature errors.
- A native lifecycle integration with normalized events and explicit wait, immediate redraw, paced redraw and exit controls; preserve Winit's callback-driven event-loop ownership rather than emulating synchronous polling.
- Keep one recommended desktop integration surface: `DesktopHost` through the `native-window` feature. Preserve the separate callback-driven native lifecycle and synchronous headless/polling lifecycle.

### Reliability, performance and release hardening
- Fix correctness bugs and edge cases in all supported rendering and input paths.
- Validate dimensions, strides, bounds, transforms, clipping and external buffers before writes.
- Resource lifetime, cache invalidation, bounded scratch/memory use and robust errors.
- Unit, integration, golden-image, property and fuzz tests.
- Cross-platform CI, examples, API documentation and migration guidance.
- Repeatable release benchmarks with before/after comparisons; preserve pixel correctness. Initial Windows/Linux/macOS CI baselines are recorded in [PERFORMANCE.md](PERFORMANCE.md); representative hot spots remain under optimization.
- Keep the public API usable by Archia Browser, ArchiaOS, PeaceEmu and other consumers. V1 must prove the external-crate integration path with a minimal independent consumer example; porting the full production applications remains a separate consumer-project task.

### 2D V1 exit criteria
2D V1 is complete when the documented 2D feature set is implemented, supported CPU paths pass correctness/bounds/memory-safety tests, headless rendering works without a display server or GPU, an independent Rust consumer can integrate the public crate and render/present a frame without private APIs, the common host API and native adapter pass the Windows/Linux/macOS CI matrix (with platform limitations explicit), examples exercise text/images/vector/UI/input/presentation, package/license checks pass, performance baselines are recorded, and no known critical correctness or safety defects remain. Physical Windows/Linux smoke tests remain release-validation evidence. macOS remains covered by hosted CI; physical runtime behavior is unverified because no Mac is available and is not a maintainer-side V1 blocker. Full production migration of consumer applications is not required.

## 2. Hardware acceleration — active 2D development track

The optional WGPU-backed 2D renderer already executes supported display-list work into a GPU-resident off-screen target. `DesktopHost::run_gpu_with_config_control` now provides an integrated Winit event-loop path: it selects a surface-compatible adapter, owns a persistent GPU target and WGPU surface, forwards normalized events, handles resize/minimize/restore and presents without CPU readback (behind `gpu-native-window`). The original CPU/Softbuffer host remains unchanged as fallback. A runnable GPU window example is included. The GPU feature workflow passed on hosted Ubuntu, Windows and macOS runners at commit `bce6488` (run `47826542732`), including adapter-backed tests and native-host validation. Physical desktop execution and real-device validation remain outstanding. This is an active implementation phase, not a claim that GPU acceleration is complete.

Implemented foundations include adapter/device creation, capability-gated MSAA, persistent GPU buffers, ordered mixed display-list batches, rectangle instances, triangle meshes, cached texture sampling and nine-slice, shader-evaluated gradients, GPU path tessellation, selected native stroke meshes, and CPU fallback paths for unsupported cases. See [GPU_ACCELERATION.md](GPU_ACCELERATION.md) for the source-backed coverage matrix.

### Remaining GPU exit criteria
- [x] Observe WGPU device loss and uncaptured backend errors through callbacks; expose a backend-independent health snapshot and consumable last-error value.
- [x] Implement native-host context/surface/target recreation and restoration of resident CPU-backed textures; adapter-backed tests recreate targets on an independent context. Actual hardware device-loss injection, cross-adapter recovery and physical shutdown/restart behavior remain unvalidated.
- [ ] Complete GPU coverage for the supported 2D command/resource model; explicitly document every CPU fallback and its cost.
- [x] Define the antialiasing contract: target-wide MSAA is explicitly documented as affecting all GPU primitives; `CpuCoverage` disables MSAA and preserves CPU per-command coverage behavior. True mixed per-command MSAA remains future work.
- [ ] Reduce measured CPU preparation, allocation and upload overhead without regressing correctness.
- [ ] Expand GPU-vs-CPU pixel/reference and fallback-equivalence tests to the complete supported command/resource matrix. Existing adapter-backed coverage includes compositing, textures, affine UVs, gradients, text, triangles, mixed primitives, path fill rules/holes/clipping and open-stroke cap/join combinations; the hosted three-OS GPU workflow passed on `bce6488`.
- [ ] Validate texture formats, limits, MSAA and shader behavior through the shared WGPU abstraction on Windows, Linux and macOS where compatible backends are available. Representative integrated/discrete devices are validation targets, not separate vendor-specific implementations.
- [ ] Add repeatable GPU benchmarks separating translation, upload, submission, synchronization and presentation costs.
- [x] Add a reusable WGSL compute API with multiple storage buffers, caller-defined uniform blocks, explicit per-binding read-only/read-write access, GPU-context ownership checks, partial-range readback and GPU-generated indirect dispatch arguments; adapter-backed tests and examples pass in the hosted three-OS GPU feature workflow on `bce6488`.
- [ ] Compile and test the integrated DesktopHost GPU path in hosted Windows/Linux/macOS CI (passed on `bce6488`); run physical Windows/Linux X11/Wayland smoke tests and extend surface lifecycle/pixel-parity coverage. Physical macOS runtime remains unverified.
- [ ] Obtain exact-HEAD CI and representative physical-device validation evidence before making compatibility or performance claims. Hosted GPU CI passed on source commit `bce6488`; later commits in this continuation are documentation-only and have their own CI runs.

- [x] Replace the single-scene Auto probe with a multi-workload benchmark (rectangles, path fills, strokes, gradients, textures) that compares CPU and GPU pixels and timings, honors an application-owned decision cache keyed on adapter, driver and benchmark version, and reports per-phase timings. Validated on one physical adapter (RTX 5080, Vulkan); text is not part of the benchmark and no D3D12, Metal or integrated-GPU run exists yet.
- [x] Provide a backend-selectable off-screen `Renderer` (CPU, GPU, Auto) with explicit CPU fallback, framebuffer readback and a public CPU/GPU comparator.
- [x] Resolve the translucent `fill_rects` semantic difference (source-over on both backends).
- [ ] Move antialiased stroke and path-coverage generation off the CPU (stroke translation is about 80% of a GPU stroke frame on the reference adapter).
- [x] Keep 2x MSAA unsupported in the WGPU backend: WebGPU permits sample counts 1 and 4 only. Production selects validated 4x when supported, otherwise 1x CPU coverage.

No GPU support or performance claim is complete until it works on real hardware and passes correctness tests. The CPU renderer remains a supported fallback; enabling the optional GPU feature must not make it mandatory.

## 3. 3D rendering — separate future project

3D is explicitly out of scope for the current GPU-acceleration milestone. Do not divert the 2D GPU work to build 3D infrastructure.

When 3D development begins, keep two distinct paths:

- **CPU 3D reference path:** a deliberately modest implementation for correctness, debugging and machines without a supported GPU path. It is not the performance target.
- **Native 3D GPU backend:** a GhostEngine-owned graphics architecture and backend, designed and implemented independently. The future 3D renderer must not use WGPU; it may reuse general concepts and lessons, but not the current WGPU renderer as its rendering backend.

The future 3D scope may include meshes, vertex/index buffers, cameras, projections, clipping, depth, perspective-correct interpolation, materials, shaders and lighting. Its API, backend design, platform strategy and validation plan must be specified in a separate milestone after 2D GPU acceleration is complete.

## Integration targets

- **Archia Browser:** compositing surfaces, images, text, transforms and UI; DOM/layout remain outside GhostEngine.
- **ArchiaOS:** framebuffer first, then OS compositor/surfaces; GPU use only when its driver stack exists.
- **PeaceEmu:** pixel surfaces, texture upload and frame presentation.
- **Office suite:** text, vector paths, images, clipping, page rendering and transitions.

Each integration must use the public API, not private renderer internals.

## Execution order

1. Continue the active **2D GPU acceleration** track: make the GPU execute the actual 2D rendering workload and produce the final render target, then complete presentation, correctness, performance and hardware validation.
2. Keep the CPU 2D renderer available as a fallback and pixel-correctness reference; it must not silently remain the main rendering path when GPU rendering is selected.
3. Complete and harden the overall **GhostEngine 2D V1** release, including its CPU/headless and native-host acceptance criteria.
4. Only then begin the separate **3D** milestone, with a modest CPU reference implementation and a separately designed, GhostEngine-owned GPU backend that does not use WGPU.

WGPU is the implementation technology for the current 2D GPU-acceleration track only. It is not a commitment to use WGPU for the future 3D renderer. There is no 2D V2 phase. Never mark a milestone complete based on scaffolding alone.

## 1.1 V1 execution checklist

This checklist tracks implementation separately from release validation. A checked implementation item does **not** mean the whole V1 exit criteria have passed.

### Implemented foundations

- [x] CPU framebuffer, geometry, transforms and validated pixel storage.
- [x] CPU rasterization for primitives, vector paths, strokes, clipping and antialiasing.
- [x] Linear, radial and conic gradients with serial/parallel paths.
- [x] Texture sampling, transformed drawing, atlas regions, nine-slice and mipmaps.
- [x] Ordered display lists, layers, composition, blending and damage-region APIs.
- [x] TTF/OTF glyph rasterization, OpenType shaping, bidi preparation and bounded glyph caches.
- [x] Retained UI components, layout, focus and platform-independent input state.
- [x] Common host contract and deterministic headless backend.
- [x] Explicit CPU surface export contract (format, stride, alpha and color space).
- [x] Callback-driven Winit/softbuffer host runner with normalized lifecycle/input events and redraw controls.
- [x] Cross-platform CI workflow and CPU benchmark workflow are configured.

### Remaining implementation and verification work

#### P0 — required before calling V1 stable

- [x] Obtain a fully green CI matrix for code candidate `64cae9212bd5872e174137b24db0d277e57bef00` on Windows, Linux and macOS (run `46181055239`): Rust 1.87 passed; each OS passed formatting, Clippy, public API docs, package/license-file checks, package build, scalar, SIMD, parallel, native-input, native-window and all-feature test configurations; 849 all-feature tests passed per OS; all headless examples, Amethys integration and all 18 scripted PNG frames passed. This verifies the automated matrix only; real desktop validation remains outstanding.
- [x] Windows and Linux physical 2D tests were reported successful by the maintainer; see [PLATFORM_VALIDATION.md](PLATFORM_VALIDATION.md). Detailed machine/session metadata remains unrecorded.
- [ ] Finish exact-HEAD automated CI and packaged external-consumer validation.
- [ ] Record Linux X11/Wayland session details where available. No physical macOS machine is available; hosted macOS CI remains required, while physical runtime validation is explicitly unverified and not a maintainer-side V1 blocker.
- [ ] Fix every reproducible correctness, lifecycle, rendering or input defect found by those runs.
- [ ] Add deterministic golden/pixel-reference tests for representative rendering paths:
  - [x] Axis-aligned vector path fill with an exact per-pixel reference.
  - [x] Linear gradient stop positions with exact expected pixels.
  - [x] Nearest-neighbor texture scaling and clipping with exact expected pixels.
  - [x] Transformed/bilinear texture sampling with exact expected pixels (`transformed_opaque_bilinear_texture_replaces_destination`).
  - [x] Layer composition, opacity and blend modes with exact expected pixels.
  - [x] Text rendering with a licensed deterministic font fixture and pixel-by-pixel references for clipping, affine rotation/translation, identity equivalence and alpha compositing.
- [x] Add deterministic property/fuzz-style regression tests for malformed geometry, clipping, dimensions, strides, display-list commands, texture-cache lifecycles and truncated image inputs; keep the regular CI suite bounded.
- [x] Exercise fallible capacity reservation for display lists and verify allocation/capacity errors leave existing state unchanged.
- [x] Verify framebuffer/texture checked dimensions, surface-buffer overflow, image decoder dimension/allocation limits and texture-cache budget failures.
- [x] Validate an end-to-end headless public-API application workflow: retained UI layout, pointer activation, keyboard activation, text rendering, host presentation and surface export (`public_application_workflow_routes_ui_input_renders_text_and_presents_frame`).
- [ ] Validate the complete public examples as interactive end-to-end workflows on desktop: vector drawing, real image assets, text, UI interaction, input, resize/DPI and presentation.
- [x] Add an independent external-crate packaged-consumer smoke test using only the documented public API and `native-window` feature; CI compiles it on Windows, Linux and macOS. A green run for the current HEAD is still required.
- [ ] Record Linux native-adapter validation under X11 and Wayland where those sessions are available; runtime library/display-server requirements are documented in [PLATFORM_BACKENDS.md](PLATFORM_BACKENDS.md).
- [x] Document the distinction between automated application-like prototype coverage and real production application validation in [APPLICATION_INTEGRATION.md](APPLICATION_INTEGRATION.md).
- [ ] Publish an explicit list of platform limitations and unsupported capabilities based on actual platform runs.
- [x] Define one GhostEngine application API with native platform dispatch delegated to Winit/Softbuffer; do not duplicate renderers or create per-distro APIs.

#### P1 — performance and long-running stability

- [ ] After all other V1 code, CI, license and package gates are closed, run release benchmarks on reference Windows and Linux machines and store comparable results with hardware/toolchain/feature metadata. No physical Mac is available, so no macOS physical benchmark is planned. The latest CI-hosted benchmark is run `46180697363`; virtual runner results are not substitutes for reference desktop measurements.
- [x] Add and execute a repeatable mixed-scene profile (10 page renders and 200 full-scene draw passes at 1600x900) on Windows, Linux and macOS CI; results and limitations are recorded in [PERFORMANCE.md](PERFORMANCE.md).
- [ ] After the remaining implementation and release gates are closed, repeat the mixed-scene profile on reference Windows and Linux desktop hardware; virtual-runner results are not physical reference baselines.
- [ ] Optimize only measured bottlenecks; preserve pixel-equivalence/correctness tests for each optimized path.
- [x] Complete and pass a unified long-run cache stress pass covering texture, path, glyph and layer caches over repeated insert/evict/invalidate/resize cycles; verify bounded occupancy, texture accounting and stale-handle behavior (`unified_cache_lifecycle_stays_bounded_under_repeated_churn` passes the Windows/Linux/macOS CI matrix).
- [x] Stress-test repeated headless resize, zero-sized minimize/restore, frame presentation and host shutdown (`repeated_headless_resize_minimize_present_and_shutdown_cycles_remain_consistent`, 1,000 cycles). Native desktop lifecycle stress remains part of the per-OS manual validation gate.
- [x] Complete a source-wide audit of infallible convenience APIs and internal rasterization scratch allocations; add fallible antialiased polygon, rectangle and triangle outline APIs with pre-reservation and equivalence tests. Legacy compatibility wrappers remain available.

#### P2 — release packaging and API readiness

- [x] Review the public API docs, feature requirements and documented error behavior; the exact candidate builds the public docs with warnings denied.
- [x] Document migration guidance for the common host/presentation API and transitional adapters (`APPLICATION_INTEGRATION.md` and `FEATURES.md`).
- [x] Confirm bundled font/image fixture licenses and include the font notices in the crate package.
- [ ] Audit licenses and transitive notices for all optional dependencies using an approved dependency-license tool.
- [x] Add a release gate covering CI, desktop validation, reliability, benchmarks, licensing and packaging (`RELEASE_CHECKLIST.md`).
- [x] Add a repeatable per-OS desktop validation record (`PLATFORM_VALIDATION.md`).
- [ ] Prepare a versioned 2D V1 release only after P0 is complete and no critical defects remain.

### Current validation notes

- The release gate and per-OS desktop validation record are documented in `RELEASE_CHECKLIST.md` and `PLATFORM_VALIDATION.md`; they do not count as completed physical desktop tests.
- Final automated code candidate: `64cae9212bd5872e174137b24db0d277e57bef00`, CI run `46181055239` — Windows/Linux/macOS and Rust 1.87 all green; 849 all-feature tests pass per OS.

- The common headless host and surface-export paths have unit coverage; the public end-to-end headless presentation/export and minimize/restore paths also have integration tests in `ghostengine/crates/ghostengine/tests/host_pipeline.rs`.
- Historical robustness commit `ad7f1dfac71bedf259dc45a8a7cf5eb3c9c7e8c7` passed the complete Windows, Linux and macOS CI matrix, including scalar, SIMD, parallel, native-input, native-window and all-feature configurations (run `45249472213`). Later commits require their own green matrix.
- The unified cache lifecycle stress test and randomized damage-region pixel-reference test pass on Windows, Linux and macOS in CI run `45495108223` for commit `3782c8a3149413876db524567f8eb2293426add3`.
- Automated compilation/tests of native adapters do not prove real desktop behavior. Windows and Linux physical 2D tests have been reported successful by the maintainer (see `PLATFORM_VALIDATION.md`); exact distro/session metadata and separate Linux X11/Wayland evidence remain incomplete. No physical Mac is available or required from the maintainer; hosted macOS CI remains mandatory.
- GPU acceleration, 3D rendering and secure-display support are intentionally outside the 2D V1 scope.

