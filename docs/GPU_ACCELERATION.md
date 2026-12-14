# GPU acceleration — implementation status

This document separates source-code implementation from runtime validation. The overall estimate below includes feature coverage and validation maturity. It must not be interpreted as a measured speedup or a claim of production readiness.

## Scope of this milestone

The current objective is **real GPU-driven 2D rendering**. When the GPU renderer is selected, the GPU must execute the supported rendering work and produce the final image in a GPU render target. The normal frame path must not read the image back to the CPU merely to display it. CPU work is still acceptable for command translation, resource preparation and explicitly unsupported fallback cases, but those costs must be visible and progressively reduced.

The CPU renderer remains available as a fallback and as the pixel-correctness reference. The WGPU surface/presentation path is part of completing the end-to-end GPU frame path; an off-screen GPU target alone does not complete it. GPU readback APIs are for diagnostics, tests and explicit CPU consumers, not the normal presentation loop.

The general-purpose WGSL compute API is a supporting capability, not the definition of GPU acceleration and not a substitute for GPU rendering. Its high implementation percentage must not be read as equivalent progress on the 2D renderer. This WGPU milestone is limited to 2D acceleration. Future 3D work is a separate project and will use a GhostEngine-owned GPU backend rather than WGPU.

## Overall progress estimate

**Current provisional engineering estimate: 58.7% (about 59%) toward a complete, production-ready 2D GPU acceleration release.** This is a weighted completion estimate based on source inspection, not a measured performance result. It counts the actual 2D render path, presentation, correctness and hardware validation. The general-purpose compute API is tracked separately because a highly complete compute utility is not the same as a complete GPU renderer.

| Workstream | Weight | Estimated completion | Weighted contribution |
|---|---:|---:|---:|
| Backend foundation, adapter/device setup and off-screen target | 15% | 80% | 12.0 points |
| Native GPU coverage of 2D commands and geometry | 35% | 67% | 23.45 points |
| Resource reuse, staging and CPU/GPU transfer efficiency | 15% | 70% | 10.5 points |
| Presentation, resize lifecycle and device-loss recovery | 15% | 55% | 8.25 points |
| Correctness tests, pixel parity and CI validation | 10% | 30% | 3.0 points |
| Physical-device compatibility and repeatable benchmarks | 10% | 15% | 1.5 points |
| **Total** | **100%** |  | **58.7 points ≈ 59%** |

The general-purpose WGSL compute API is a supporting capability and is deliberately excluded from this release percentage. Its implementation status remains separately estimated at 98%; that number does not increase the completion estimate for the 2D GPU renderer. The native GPU host, owned GPU render target and owned WGPU surface form an application-facing frame path with resize and redraw scheduling. The native host now attempts to recreate the context, surface and off-screen target after device loss, then restores CPU-backed textures that were resident in the old target's cache. Recovery also resizes the replacement target to the window's current non-zero drawable size, including when a resize races with device loss. Transient render-target pixels and evicted cache entries are intentionally not restored. Automated tests now recreate the target on a second independent WGPU context, verify resident texture re-upload, and resize the replacement target. They still do not simulate an actual hardware device-loss event or prove recovery across different physical adapters. Physical desktop validation and complete GPU/CPU pixel parity remain open. These percentages are engineering judgements from the implementation inventory below, not percentages of functions or lines of code. The estimate should move only when code, automated test results or hardware evidence closes one of the listed gaps. In particular, no speedup is implied by the 58.7% figure.

### Compute buffer readback and dispatch

`GpuComputeBuffer` retains a MAP_READ staging allocation for its lifetime and serializes readback access with a mutex. `read_u32_into()` reuses caller-owned output capacity, while `read_u32()` remains a convenience API that allocates its return vector. `GpuComputePipeline::dispatch_1d()` computes the required one-dimensional workgroup count from the buffer length and the caller-provided WGSL workgroup size; the shader must still bounds-check its final partial workgroup. Adapter-backed tests cover invalid WGSL, zero-sized dispatch dimensions, partial final workgroups, in-place writes, repeated dispatches, multiple storage buffers, custom uniform layouts, read-only input bindings, cross-context misuse rejection, GPU-generated indirect dispatch arguments, GPU-resident range copies, partial-range readback, bind-group cache release and repeated staging/output reuse. The tests have not yet been confirmed by CI. Storage buffers include indirect-command usage so a producer compute pass can write dispatch dimensions without a CPU readback.

### Explicit compute storage access

`GpuComputePipeline::new_with_storage_access()` accepts one `GpuStorageAccess` entry per WGSL storage binding. Read-only inputs map to WGSL `var<storage, read>` and read-write outputs map to `var<storage, read_write>`. The original `new_with_storage_bindings()` remains source-compatible and declares every binding read-write. The adapter-backed regression test verifies a read-only input plus writable output over a non-multiple workgroup length and checks that the input remains unchanged. This improves the resource contract and gives the backend a more accurate usage declaration; performance gains are not assumed without measurement.

### Off-screen pixel readback

`GpuOffscreenTarget::read_pixels()` returns the resolved target as tightly packed, row-major RGBA8 bytes. `read_pixels_into()` reuses caller-owned CPU output capacity, while `read_pixels_region()` and `read_pixels_region_into()` copy only a validated, non-empty in-bounds rectangle. The target retains a row-aligned MAP_READ staging buffer across captures and grows it geometrically when a larger target or region requires more space; `readback_stats()` exposes its retained capacity and growth count. Each GPU copy row is padded to `COPY_BYTES_PER_ROW_ALIGNMENT`, then row padding is stripped from the returned bytes. These are synchronous diagnostic/readback APIs: they wait for the submitted copy and should not be used in a latency-sensitive frame loop. Adapter-backed regression coverage checks full-target readback, reusable CPU/GPU allocations, staging-buffer reuse and growth after resize, exact rectangular extraction, and rejection of empty/out-of-bounds regions. The tests skip when no compatible adapter is available and are exercised by the GPU feature CI matrix; their status must be read from the run for the exact commit under review. This establishes exact parity for the existing rectangle fixture only. Triangles, textures, gradients, fractional geometry, transparency, antialiasing and broader display-list scenes still require dedicated CPU-vs-GPU reference comparisons.

### Runtime instrumentation

The WGPU off-screen target exposes `last_display_list_stats()` and `GpuFrameStats`. After a successful display-list submission, callers can inspect primitive counts, encoded draw-call count, geometry-buffer upload bytes, gradient-lookup upload bytes, texture pixel bytes uploaded on cache misses, texture-cache hits/misses/evictions and GPU buffer growth events. It also reports the logical CPU bytes retained by the text fallback and shaped-atlas scratch after submission (a retained-memory snapshot, not per-frame allocation volume). Texture-cache upload bytes are tracked separately from vertex-buffer uploads. Four CPU wall-clock counters now expose display-list translation, the combined post-translation phase, resource preparation/staging/uploads before command encoding, and command encoding plus queue submission. The frame stats now also report the number of ordered batches encoded as `HardEdge`, `CpuCoverage` and `GpuMultisample`. These counters expose ordered mixed-coverage execution: hard-edge and CPU-coverage runs remain single-sample, while eligible GPU-MSAA runs render to a transparent multisample overlay, resolve, and composite in display-list order. They do not measure asynchronous GPU execution, swapchain presentation or end-to-end frame latency. The two sub-phase measurements are bounded by the combined post-translation measurement; resource preparation includes validation, CPU staging and resource upload calls rather than claiming to isolate transfer-engine time. They do not measure asynchronous GPU execution, swapchain presentation or end-to-end frame latency; timestamp-query timing and finer-grained upload/encoding separation remain future work.

## Status and validation record

Last updated with the Auto benchmark, `Renderer`, command inventory and exact-commit CI record below. Percentages are **estimates by the maintainers' assistant from code inspection, not measurements**; they are deliberately conservative, and a feature that has not been validated on physical hardware is not counted as finished.

| Category | Estimate | Basis |
|---|---|---|
| Native GPU coverage | about 65% | Of 13 commands, 6 are fully native for their common cases (clear, rectangle batches, rectangle fills, rectangle strokes, textures, gradients); straight, single-contour collinear round-capped strokes also use an analytic GPU capsule when target-wide MSAA is enabled, including antialiased commands. Single-sample CPU-coverage mode and unsupported stroke topologies retain the existing fallback. |
| CPU work removed | about 50% | Rectangle translation is near its floor (about 16 ns per rectangle). Straight collinear round-cap strokes no longer build a CPU triangle fan in MSAA mode, including antialiased strokes; bent/multi-contour strokes, other cap/join combinations, single-sample CPU coverage and text preparation still retain CPU work. Opaque polyline meshes are also validated and emitted in a single pass (about 29% fewer instructions in the translation profile harness under callgrind; not re-measured on a GPU). |
| Auto/GPU/CPU integration | about 80% | Config modes, native window path, multi-workload Auto benchmark with parity guard and application-owned cache, off-screen `Renderer` with CPU fallback. The cache supports an application-set `max_age` re-probe policy, and forced `Gpu` mode now reports its adapter. Missing: device-loss recovery exercised through `Renderer`; the benchmark now covers a deterministic shaped/bidirectional text scene. |
| Visual parity | about 70% | Exact match on the `Renderer` demo scene and a passing parity guard on five scenes on one physical GPU; unit parity tests run on llvmpipe; no exhaustive per-command pixel comparison on hardware. |
| Automated tests | about 75% | 1,000+ unit tests, three-OS CI with all-features, no-default-features and MSRV jobs; GPU tests use whatever adapter exists and skip silently when there is none. |
| Physical-hardware validation | about 25% | Physical off-screen GPU validation covers NVIDIA GeForce RTX 5080 (Vulkan, Windows, driver 621.47) and AMD Radeon 780M (D3D12, integrated GPU, driver 32.0.32029.2010). The Radeon run passed the 4x MSAA fixture at commit `a3b2be11c260649aa905e5711dd079453e941cfa`. No physical Metal or native-presentation validation is recorded. |

Measured on that adapter (maintainer runs; synthetic scenes, 640x360 probe and 1280x720 frame bench):

- `gpu_frame_bench`: 1,000 / 10,000 / 10,000-with-outlines rectangles run in 7 / 20 / 22 us GPU time; prepared replay costs 20 / 60 / 81 us of CPU.
- Auto probe, median per scene, CPU replay vs GPU frame (translate + submit + GPU execution): rectangles 30 vs 73 us, path fills 1,613 vs 104 us, strokes 5,282 vs 767 us (translate 608, submit 143, GPU 16), gradients 1,097 vs 52 us, textures 1,494 vs 46 us. Each GPU frame carries a fixed 35-60 us submission cost, which is why very cheap CPU scenes (rectangles) do not benefit.
- `Renderer` CPU/GPU comparison on a translucent-rectangle scene: 0 differing pixels out of 230,400.

Known open items: non-rectangular clips use a correctness-first CPU replay fallback that uploads one composited full-frame texture to the GPU (functional compatibility, not native GPU mask evaluation); the analytic GPU capsule fast path covers straight, single-contour, collinear, round-capped strokes when target-wide MSAA is active, including antialiased commands. `GpuFrameStats::native_capsule_instances` reports capsule instances separately from general gradients. Opaque polylines and closed contours with round joins now expand into analytic GPU capsule instances (one instance per segment); straight collinear contours still collapse to one instance. An adapter-backed 4x-MSAA test compares fully covered and empty pixels of an opaque bent polyline against the CPU reference and checks the two-instance frame statistic. Multi-instance translucent strokes, non-round joins/caps and single-sample CPU-coverage mode deliberately retain CPU geometry or coverage to preserve overlap and edge semantics. Issue #10 remains open for broader pixel-parity coverage and additional topologies. 2x MSAA is not a valid WebGPU multisample count: `GPUMultisampleState.count` accepts 1 or 4. It is not awaiting physical validation and must not be enabled in this WGPU backend. The Auto probe now includes shaped/bidirectional text using the versioned Noto Sans Hebrew SIL-OFL fixture.

## Exact-commit CI record

Commit `390e88546bbbb848e50ed84ee62c943181f2f7e3` passed GPU backend validation on Windows, Linux and macOS: [GPU backend validation run 49168963798](https://github.com/Likounsee/GhostEngine/actions/runs/49168963798). The run includes the antialiased capsule batch-routing tests and adapter-backed capsule-vs-CPU pixel checks. General CI for this commit is recorded in run [49168963746](https://github.com/Likounsee/GhostEngine/actions/runs/49168963746); MSRV, formatting and all-feature unit tests passed on all three platforms, with remaining packaging/license steps in progress at the time of this update.

Commit `0d917152d6246ccf90b866d1a3c8a73f8f9958af` passed both GitHub Actions workflows: [GhostEngine CI run 49160554638](https://github.com/Likounsee/GhostEngine/actions/runs/49160554638) and [GPU backend validation run 49160554596](https://github.com/Likounsee/GhostEngine/actions/runs/49160554596). The general CI completed successfully on Windows, Linux and macOS, including all-feature tests, packaging and external-consumer smoke tests; Linux also completed Debian 12, Fedora and Arch container builds. The GPU workflow completed successfully on all three hosted OS runners, including GPU-feature tests and native-host validation. The license audit and third-party notice generation passed on Linux; corresponding steps were intentionally skipped on Windows/macOS by workflow conditions. These results validate CI configurations and available hosted adapters only; they do not establish physical D3D12 or Metal behavior. The CPU raster benchmark workflow is manual and was not run.

## Backend-selectable off-screen renderer

`Renderer` (module `renderer`) executes a `DisplayList` on a caller-chosen backend (`Cpu`, `Gpu`, `Auto`), reads the result back as a `Framebuffer` and can switch backend at run time with an explicit CPU fallback. It reuses one GPU context for the `Auto` benchmark and the render target. The Auto benchmark and `GpuAccelerationCache` now live behind `gpu-wgpu` alone (only the windowed `run_with_acceleration_control*` entry points still need `gpu-native-window`). Status: unit tests cover CPU equivalence, resize, switching, the comparator and the non-GPU build; the CPU/GPU parity test ran on llvmpipe only (maximum channel difference 1 on the test scene); it has not been run on a physical GPU.

## DisplayList command inventory (source inspection, not a measurement)

Which work the CPU still does for each `Command` when the GPU renderer is active. Derived from the translation match in `display_list.rs`; it states where work runs, not how fast it is.

| Command | GPU execution | Remaining CPU work |
|---|---|---|
| `Clear` | GPU clear | none |
| `FillRects` | instanced GPU rectangles | per-rectangle clip and float conversion (one batch reservation) |
| `FillPath`, axis-aligned quad (`fill_rect`) | instanced GPU rectangle | contour recorded as a flattened path; quad detection per command |
| `FillPath`, non-antialiased | GPU triangles | CPU tessellation, plus clipping of the mesh when the clip is not the whole target |
| `FillPath`, antialiased | native MSAA triangles when the target supports it | otherwise CPU coverage emitted as many small GPU rectangles |
| `StrokeRect` | instanced GPU rectangle runs | run decomposition |
| `StrokePath` | analytic GPU capsule for straight collinear round caps (including antialiased commands) in MSAA mode; native stroke mesh for supported remaining topologies | CPU coverage rectangles for single-sample mode and unsupported topologies (the 640x360 probe's stroke scene is the costliest CPU scene) |
| `Line` | instanced GPU rectangles | CPU line rasterization into rectangle runs |
| `DrawText`, `DrawShapedText` | one ordered GPU texture draw per text run for shaped identity-transform text | shaping, bidi and glyph rasterization (cached); transformed or unshaped text uses a full CPU layer then an upload |
| `DrawTexture`, `DrawTextureRegion`, `DrawNineSliceTexture` | GPU textured meshes with UV interpolation | upload on texture-cache miss; clipping polygons for affine transforms |
| `LinearGradient`, `RadialGradient`, `ConicGradient` | GPU shader with lookup table | lookup-table build on cache miss; hard-stop or unsupported cases use a CPU fallback |

The `fill_rect` translation is already about 16 ns per rectangle on the reference RTX 5080 run (162 us for 10,000 rectangles). The larger remaining costs sit in CPU-coverage antialiasing (strokes, antialiased fills in single-sample mode) and CPU text preparation, not in rectangle translation.

## Auto selection benchmark

`Auto` replaced the single 4,096-rectangle probe with six deterministic scenes (rectangles, AA path fills, AA strokes, gradients, rotated textures, and shaped/bidirectional text using the versioned Noto Sans Hebrew SIL-OFL fixture). Each scene is replayed on CPU and rendered on GPU; GPU cost is CPU translation + submission + timestamp-query execution time (readback-inclusive estimate when timestamps are unavailable). GPU is selected only if the summed cost is at least 10% lower, no scene is both more than 2x and more than 1 ms slower (the absolute floor was added after the first RTX 5080 run, where a 50 us loss on a cheap rectangle scene vetoed a GPU that won the other four scenes by 7x to 16x), and the last frame of every scene matches the CPU reference (mean per-pixel channel difference below 3/255, under 4% of pixels differing by more than 32). Decisions are cacheable by the application through `GpuAccelerationCache` (keyed on adapter, vendor/device IDs, driver, backend and probe version). Status: the mechanics, cache round-trip and parity guard are covered by unit tests, and the benchmark test passed on llvmpipe; the speed decision has not been exercised on a physical GPU, and text is included in the benchmark.

## Per-command antialiasing design

The implemented ordered mixed-sample architecture, including pass segmentation, scratch/resolve resources, compositing invariants and regression coverage, is documented in [GPU_PER_COMMAND_ANTIALIASING.md](GPU_PER_COMMAND_ANTIALIASING.md). Production selects validated 4x MSAA when supported, otherwise 1x CPU coverage. 2x is unsupported by WebGPU's multisample state contract (only 1 and 4 are valid). A deterministic feature-flag regression test now explicitly proves that 2x-only adapters fall back to 1x, 2x without resolve support is rejected, and adapters exposing both 2x and 4x select 4x. This is a policy/selection test, not physical D3D12 or Metal validation; issue [#12](https://github.com/Likounsee/GhostEngine/issues/12) was closed as not planned because 2x is outside the WebGPU contract.

## Current implementation

Source of truth: `ghostengine/crates/ghostengine/src/gpu.rs` and `display_list.rs`, behind the optional `gpu-wgpu` Cargo feature.

| Area | Present in source | Important boundary |
|---|---|---|
| Adapter/device initialization | Partial | Adapter metadata and power preference; WGPU device-loss callback, uncaptured-error callback and observable health snapshot are implemented. `GpuOffscreenTarget::recreate()` rebuilds a target on a replacement context and re-uploads resident cached textures from retained CPU assets. The native host now attempts automatic context, surface and target recreation after device loss. Transient target pixels and evicted cache entries are intentionally not restored; actual hardware device-loss injection and recovery remain unvalidated |
| General-purpose compute | Partial | Reusable WGSL compute pipelines use a documented storage-buffer/uniform contract, reusable u32 storage buffers, in-place range writes, partial-range GPU readback, automatic one-dimensional workgroup sizing, validated workgroup dimensions, reusable per-buffer GPU readback staging, caller-owned CPU output reuse, asynchronous queue submission and explicit synchronous diagnostic readback. Compute tests cover shader validation, invalid workgroups, partial final workgroups, in-place writes, repeated dispatches, multiple storage buffers, GPU-generated indirect dispatch, validated GPU-to-GPU copies, bind-group cache release and reusable readback; the adapter-backed unit tests passed on the Ubuntu and Windows hosted GPU runners in workflow `47830383617` at commit `700bb10`; the macOS GPU job is still queued, and physical-device validation remains outstanding. Typed uniform parameter blocks, multiple storage buffers and per-binding read-only/read-write access modes are supported through an explicit binding layout. Indirect dispatch is implemented for GPU-generated workgroup triplets. Repeated dispatches reuse the last matching bind group, and `release_cached_bind_group()` drops that retained binding set explicitly. `copy_u32_from()` moves validated ranges between distinct GPU buffers without CPU staging; `read_u32_range()` and `read_u32_range_into()` copy only requested elements into CPU memory while reusing the retained staging allocation. Empty reads are no-ops, and out-of-range and same-buffer copies are rejected. Explicit read-only/read-write storage binding layouts are supported per binding, and buffers/pipelines reject use with a different GPU context before WGPU submission; GPU timing and compute-to-render texture hand-off are not implemented |
| Off-screen render target | Yes | Resize recreates the color and MSAA attachments while retaining pipelines; zero extents are rejected. The native window/surface host composes this target with WGPU presentation. |
| Rectangle primitives | Yes | Instanced GPU path |
| Triangle geometry | Yes | GPU vertex path |
| Ordered display lists | Yes | Rectangles, triangles, textures and gradients retain command order and share a render pass |
| Textures | Yes | Cached GPU copies, nearest/bilinear sampling, regions, clipping, nine-slice and affine transforms (including rotation, shear and reflections) via clipped GPU triangle meshes with interpolated UVs |
| Text | Partial | Shaped, identity-transform text runs now use a compact per-run glyph atlas: cached fontdue glyph coverage is composited in glyph order into a tightly bounded RGBA texture, clipped per command, then sampled and blended by the GPU in one ordered texture draw. Unchanged atlas pixels retain their immutable texture identity, avoiding a GPU re-upload. OpenType shaping, bidi ordering, font fallback selection and glyph rasterization remain CPU-side; rotated/scaled/sheared text and unshaped compatibility commands retain the previous CPU framebuffer fallback. The fallback still reuses its full-size layer and clears only the previous glyph bounds. Glyph placements and atlas pixels now reuse `TextureDrawScratch` allocations across frames; those bytes participate in workspace accounting, trimming and release. This is GPU text compositing, not a fully GPU-native font rasterizer. | The display-list translator consumes each contiguous text-command run exactly once regardless of whether its first command's clip intersects the target; regression tests cover both the direct shaped-glyph path and the affine CPU compatibility fallback, including an invisible leading command. This avoids replaying later visible text twice when an earlier command in the same run is fully clipped.
| Gradients | Yes | Linear, radial and conic shader evaluation through cached lookup tables; unsupported/hard-stop cases retain CPU fallback |
| Path fills | Partial | Tessellated GPU geometry; supported AA fills can use MSAA; unsupported cases retain CPU coverage fallback |
| Strokes | Partial | Native meshes for several collinear, bent and closed contour cases; collinear retracing is accepted for butt caps only, while square/round cap reversals retain CPU coverage fallback to preserve the true path endpoints. New adapter-backed parity fixtures exercise all Butt/Square/Round cap and Bevel/Miter/Round join combinations on transformed, clipped open paths, separately covering native hard-edge meshes and antialiased CPU-coverage fallback; these tests passed in the three-platform GPU feature workflow on commit `bce6488` |
| Antialiasing | Partial | Ordered mixed-coverage execution is implemented: hard-edge and CPU-coverage batches render directly to the authoritative single-sample target; eligible native-MSAA batches render to a transparent multisample overlay that is resolved and composited before the next run. Production selects 4x when supported, otherwise 1x CPU coverage. 2x is excluded entirely because it is invalid in WebGPU; production selects 4x or 1x. Pixel parity for mixed runs is covered by adapter-backed tests, but broader edge-pixel and physical-device validation remains open |
| Resource reuse | Yes | Persistent vertex/staging storage, texture cache, gradient LUT cache and bounded growth; `release_display_list_staging()` explicitly drops retained CPU staging, translated display-list vectors, path tessellation scratch and antialias coverage scratch between frames and text-atlas placement/pixel scratch plus texture sampling/stroke scratch without clearing GPU resources |
| CPU fallback | Yes | CPU renderer remains available; selected GPU translation fallbacks still prepare CPU coverage/rectangles before upload |
| Native GPU presentation | Integrated source path — CI-compiled, hardware-unvalidated | `DesktopHost::run_gpu_with_config_control` creates a surface-compatible adapter/device, owns a persistent GPU off-screen target and WGPU surface, routes normalized Winit events, resizes both GPU targets, schedules redraws and presents directly without CPU readback. Temporarily skipped surface presentations schedule a bounded 16 ms retry. The native path compiles and its adapter-backed tests pass in the Linux, Windows and macOS CI matrix; physical desktop execution remains outstanding. The existing CPU/Softbuffer runner remains available. |
| Device-loss handling | Recovery path implemented — hardware-unvalidated | Render-target and compute operations reject submissions after loss and return the driver reason. The native host attempts to recreate the context, surface and target, restoring resident CPU-backed textures; actual hardware device-loss injection and recovery remain unvalidated. |
| GPU-vs-CPU image equivalence | In progress | Adapter-backed CI tests cover translucent compositing, texture sampling, affine textures, gradients, shaped text, triangles, mixed opaque primitives, path fills using even-odd/non-zero winding, nested holes, concavity and nested clipping, open-stroke cap/join combinations, and translucent analytic capsule interiors/exteriors in MSAA mode. This is not exhaustive command-by-command parity or physical-device validation. |
| Physical GPU benchmarks | Not established | No repeatable physical Windows/Linux/macOS end-to-end benchmark evidence recorded here |

## What “GPU accelerated” means today

The backend executes a meaningful subset of 2D rendering on the GPU and now exposes an initial general-purpose compute path. The compute API supports reusable WGSL pipelines, multiple u32 storage buffers, caller-defined uniform parameter blocks, in-place range updates, automatic 1D workgroup sizing, GPU-generated indirect dispatch, a per-pipeline reusable uniform buffer, a bounded last-used bind-group cache with explicit release, GPU-resident buffer-to-buffer range copies, per-buffer reusable GPU readback staging and caller-owned CPU output reuse. Explicit readback remains synchronous. `gpu_compute_demo` shows the single-buffer path, `gpu_compute_multi_demo` shows separate source/destination buffers, and `gpu_compute_bench` compares CPU and GPU end-to-end while checking result parity. Textured draws preserve axis-aligned scale, translation, reflections, rotation and shear using GPU texture meshes; convex polygon clipping interpolates UVs at clip intersections. Shaped identity-transform text runs now build a compact glyph-coverage atlas from cached CPU-rasterized glyph bitmaps and submit it as one ordered GPU texture draw; unchanged atlas content reuses its immutable texture identity. OpenType shaping, bidi ordering and glyph rasterization remain CPU-side, while rotated/scaled/sheared and unshaped compatibility text continues through the retained CPU framebuffer fallback. This is GPU text compositing, not fully native GPU font rasterization. This does **not** mean every GhostEngine operation runs natively on the GPU, nor does it prove that a given workload is faster than the CPU renderer.

In particular:
- CPU translation still walks display-list commands and prepares vertex/staging data.
- In single-sample mode, all strokes use CPU coverage generation because the CPU stroke rasterizer applies analytic edge coverage even when supersampling is disabled. With target-wide MSAA enabled, supported stroke meshes and straight collinear round-cap capsules are rendered natively; unsupported geometries still use CPU coverage.
- Texture and gradient resources can require uploads; cache misses and cache rebuilds have a CPU and transfer cost.
- The 2D renderer renders into a GPU-resident off-screen target. `DesktopHost::run_gpu_with_config_control` now owns a persistent WGPU target and native WGPU surface inside the Winit event loop, routes normalized input/lifecycle events, resizes the target and surface together, schedules redraws, and presents through a fullscreen GPU triangle without CPU readback. The original `DesktopHost::run_with_config_control` CPU/Softbuffer path remains unchanged as a fallback. The GPU path is enabled with `gpu-native-window`; its native host integration and example compile in the Linux, Windows and macOS CI matrix, but still require physical-device execution. The presentation bind group is cached and invalidated only when the source target or its texture generation changes.
- The antialiasing contract is explicit: translated batches retain `HardEdge`, `CpuCoverage` or `GpuMultisample` intent, and the encoder executes maximal adjacent runs without reordering display-list commands. Production currently selects 4x or 1x; 2x is excluded because WebGPU permits only 1x and 4x multisampling. `CpuCoverage` disables MSAA and preserves CPU-generated stroke and antialiased path coverage.

## Native GPU desktop host

The 2D GPU path is now integrated into the supported Winit desktop event-loop architecture. `DesktopHost::run_gpu_with_config_control` creates the native window, requests an adapter compatible with that window, creates a persistent GPU off-screen target and an owned WGPU surface, forwards the same normalized events as the CPU host, handles physical resize/minimize/restore, retries temporarily skipped presentations without stalling a waiting application, and presents the GPU image directly. GPU resources own cloned WGPU context handles, while the surface owns an `Arc<Window>`; this avoids self-referential event-loop state and keeps resource lifetimes explicit.

Enable `gpu-native-window` (which enables `gpu-wgpu` and `native-window`). A complete runnable example is available at `examples/gpu_native_window_demo.rs`:

```rust
use ghostengine::prelude::{
    Color, DesktopHost, DisplayList, GpuRequestOptions, HostEvent, HostRunControl, Rect,
};

let mut display_list = DisplayList::new();
display_list.clear_color(Color::rgb(18, 22, 32));
display_list.fill_rect(Rect::new(80, 72, 480, 280), Color::rgb(48, 132, 224));

DesktopHost::run_gpu_with_host_events_control(
    "GhostEngine GPU",
    960,
    600,
    GpuRequestOptions::default(),
    move |target, events, _clipboard| {
        if events.iter().any(|event| matches!(event, HostEvent::CloseRequested)) {
            return Ok(HostRunControl::Exit);
        }
        target.render_display_list(&display_list)?;
        Ok(HostRunControl::Wait)
    },
)?;
```

The existing `DesktopHost::run_with_config_control` CPU/Softbuffer entry point is unchanged and remains the fallback. The GPU host and adapter-backed tests passed the three-platform GPU feature workflow on commit `bce6488` (Ubuntu, Windows and macOS hosted runners; workflow run `47826542732`). This validates the CI adapters and compilation/test path, not physical desktop behavior. Actual hardware device-loss injection, representative physical-device pixel parity, real-device frame pacing and end-to-end hardware benchmarks remain release gates.

## Glyph-cache eviction complexity

The per-font character and shaped-glyph caches maintain a timestamp-ordered index alongside their key lookup table. Cache hits update that index and budget-driven evictions remove the oldest entry without scanning the full hash table. This changes victim selection from an O(n) scan per eviction to O(log n) ordered-index maintenance while preserving the existing LRU policy, byte budgets, cache counters and zero-budget behavior. The index is rebuilt when the monotonic timestamp counter wraps; the existing wraparound regression test also checks the eviction order.

## Cache eviction behavior

Both the per-font glyph caches and the GPU texture cache now maintain timestamp-ordered LRU indexes. Hits update recency without scanning the full cache, and budget-driven eviction removes the oldest entry from the ordered index. This replaces repeated linear scans/queue rewrites with logarithmic index operations while preserving cache budgets and eviction order. The glyph-cache index also rebuilds safely at timestamp wrap; focused unit tests cover both LRU indexes, budget trimming and wraparound. These are source-level optimizations; their end-to-end benefit still requires workload benchmarks.

## Remaining work, in priority order

### P0 — correctness and lifecycle
- [ ] Run the WGSL compute dispatch/readback test on an adapter-backed CI runner and at least one physical GPU; fix any WGPU validation or cross-backend issues. A GitHub Actions matrix compiles the GPU-enabled examples and runs GPU-enabled unit tests. At commit `700bb10`, Ubuntu and Windows passed in workflow `47830383617`; the macOS job is queued. Physical-GPU validation remains outstanding.
- [x] Add compute tests for invalid WGSL, invalid workgroup sizes, partial final workgroups, in-place buffer writes, repeated dispatches and reusable readback/output storage. `gpu_compute_demo`, `gpu_compute_multi_demo`, `gpu_compute_indirect_demo` and `gpu_compute_bench` are registered for the `gpu-wgpu` feature; none has been executed in this environment.
- [ ] Add oversized-buffer and cross-context misuse tests.
- [x] Implement ordered mixed-coverage execution for display-list runs: hard-edge and CPU-coverage batches remain single-sample, while eligible GPU-MSAA batches render to a transparent multisample overlay, resolve and composite without reordering commands. Keep `GpuAntialiasingMode::CpuCoverage` as the explicit single-sample path; all strokes use CPU coverage in that mode because the CPU stroke rasterizer applies analytic edge coverage even when supersampling is disabled.
- [x] Remove the invalid 2x MSAA expectation from the WGPU backend and retain the 4x-or-1x policy. Physical 4x MSAA has passed on an AMD Radeon 780M / D3D12 system; Metal physical validation and broader cross-device pixel parity remain open.
- [x] Add an adapter-backed mixed display-list pixel-reference test covering opaque rectangles, triangles, lines, ellipses, rounded rectangles, rectangle outlines, clipping and command ordering. Alpha blending is covered separately by `translucent_rectangle_compositing_matches_cpu_framebuffer`, whose CPU fixture explicitly applies source-over compositing. This is representative coverage, not exhaustive parity for every texture, gradient, fill rule or stroke topology.
- [ ] Add pixel-reference tests comparing GPU output with CPU output for each supported primitive, texture mode, gradient, fill rule, clip and supported stroke topology.
- [x] Fix double-blended corner pixels in native `stroke_rect` (adjacent edges both drew shared corners; translucent outlines were too bright). Axis-aligned outlines are now emitted as non-overlapping runs; covered by `opaque_shapes_nested_clips_and_translucent_outlines_match_cpu_pixels` (llvmpipe). Resolved semantics: `Command::FillRects` (`DisplayList::fill_rects`, rasterizer `fill_rects_clipped`) now composites translucent colors source-over on the CPU, matching the GPU and the path-based `DisplayList::fill_rect`; opaque colors still replace the destination and alpha 0 draws nothing. The raw `Framebuffer::fill_rect` and rasterizer `fill_rect` primitives remain documented overwrite operations. Covered by `translucent_batch_composites_source_over_and_accumulates_overlap` (CPU) and `translucent_fill_rects_display_list_matches_cpu_replay` (CPU vs GPU on llvmpipe only).
- [ ] (remaining: native stroke meshes) Exercise alpha compositing and overlapping geometry, especially native stroke meshes where overdraw can change translucent results.
- [x] Detect device loss and return stable terminal errors from render and compute operations; document context/resource recreation requirements.
- [x] Implement native-host context, surface and off-screen target recreation after device loss; real device-loss injection and cross-device hardware validation remain open.
- [x] Validate non-zero target dimensions against the device limit before target creation or resize.
- [x] Add adapter-backed translucent-rectangle parity and off-screen target/cache recreation coverage; real device-loss injection and broader primitive parity remain open.
- [x] Restore resident CPU-backed texture-cache entries when recreating an off-screen target; test cache retention through subsequent target resize. Transient target pixels and evicted entries are intentionally not restored.

### P1 — coverage
- [x] Add multiple read-write storage bindings and caller-sized uniform parameter blocks through `new_with_storage_bindings()` and `dispatch_buffers()`; adapter-backed parity coverage passed as part of the Ubuntu and Windows GPU-enabled unit-test jobs in workflow `47830383617` at commit `700bb10`; macOS CI and physical-device validation remain outstanding. The dedicated example is compile-checked, not executed.
- [x] Add GPU-generated indirect dispatch via `dispatch_buffers_indirect()`; compute-produced workgroup triplets are consumed directly from a storage buffer with `INDIRECT` usage and queue-ordered submissions. The adapter-backed end-to-end regression test passed in the Ubuntu and Windows GPU-enabled unit-test jobs in workflow `47830383617` at commit `700bb10`; macOS CI and physical-device validation remain outstanding. The runnable example is compile-checked, not executed.
- [ ] Add compute-to-render texture hand-off where supported, with explicit resource usage and synchronization rules.
- [x] Complete the source-level inventory of every `Command` variant: the GPU translation match is exhaustive at compile time, and each variant has an explicit native-GPU or CPU-prepared/GPU-executed path. Runtime pixel parity and hardware coverage remain separate, incomplete validation gates.
- [x] Add an ordered GPU glyph-atlas compositing path for shaped identity-transform text; retain the CPU fallback for affine and unshaped text.
- [x] Add source-space clipping regression coverage for reflected axis-aligned texture draws.
- [x] Add native rotated/sheared texture quads using convex polygon clipping and UV interpolation; GPU-vs-CPU pixel-reference tests remain outstanding.
- [x] Add regression coverage for native multi-bend strokes and collinear retracing; restrict retraced paths with square/round caps to CPU coverage fallback so cap geometry remains attached to the real path endpoints.
- [ ] Expand native stroke/fill geometry only where overlap, winding, clipping and alpha behavior can be proven correct.
- [ ] Keep unsupported features on the existing CPU fallback; never silently drop commands.
- [ ] Compile and run the integrated DesktopHost GPU path on physical Windows, Linux (X11 and Wayland) and macOS systems; add surface lifecycle and broader GPU-vs-CPU pixel-parity tests.

### P1 — performance
- [x] Reuse one uniform parameter buffer per compute pipeline across dispatches; the bind group is still rebuilt per dispatch and should be profiled before adding a cache.
- [x] Retain a per-compute-buffer readback staging allocation and allow caller-owned output vector reuse; repeated diagnostic readbacks no longer recreate the GPU staging resource.
- [x] Add validated GPU-to-GPU range copies with `copy_u32_from()`; source/destination bounds are checked and zero-length copies are no-ops without allocating CPU staging memory.
- [x] Add timestamp-query GPU timing: `GpuOffscreenTarget::set_gpu_timing_enabled`, non-blocking `last_gpu_execution_time_ns` (result lags by frames; a frame is skipped rather than blocking while a readback is in flight) and `wait_gpu_execution_time_ns` for benchmarks; `gpu_timing_supported()` reports capability and devices without it keep rendering unchanged. Verified on llvmpipe (Vulkan, software) only; hardware GPUs unverified. Repeatable measurements: `cargo run --release --example gpu_frame_bench`.
- [x] Cache the most recently used compute bind group by stable buffer identity across direct and indirect dispatches; expose `release_cached_bind_group()` so retained resource references can be dropped explicitly. The cache is intentionally one-entry to bound retention.
- [x] Split post-translation CPU timing into resource preparation/staging/upload calls and command encoding/queue submission; `GpuFrameStats` retains the combined phase total and exposes both sub-phase timings. The resource phase still includes validation and CPU staging, and does not isolate physical transfer-engine activity. GPU execution timing remains a separate timestamp-query task.
- [x] Add retained replay: `GpuOffscreenTarget::prepare_display_list` translates once into a `GpuPreparedFrame`, and `render_prepared_frame` redraws it with zero CPU translation (`cpu_translation_time_ns == 0`); a frame prepared for another size or sample count returns `GpuRenderError::PreparedFrameMismatch`. Covered by a pixel-identity and resize-mismatch test (llvmpipe). Speed-up not measured on llvmpipe (software raster dominates); the expected gain is the translation share of CPU frame time (about 70% for 10k rectangles on a Radeon 780M, from `gpu_frame_bench`), hardware measurement of the replay row pending. Replaying the same prepared frame also skips rectangle/triangle staging and buffer writes (any other draw invalidates the resident-data marker); instance bytes are staged one fixed-size chunk per primitive instead of one append per float.
- [ ] Measure cache hit/miss behavior and upload volume for textures and gradient lookup tables.
- [ ] Profile draw-call count, pipeline switches, buffer growth and command submission.
- [x] Batch adjacent CPU-rasterized text commands into one transparent layer and one cropped GPU texture upload; replay borrows commands to avoid copying strings/shaped runs, and mixed command boundaries remain ordered.
- [x] Expose retained CPU text-workspace byte accounting and explicit release/budget trimming for the fallback layer, glyph-atlas placement/pixel buffers and texture/stroke scratch; add tests for over-budget release and within-budget retention. An opt-in automatic budget can enforce the cap after each successful display-list submission.
- [x] Expose `GpuOffscreenTarget::release_display_list_staging()` to release peak-frame CPU capacities for geometry/vertex/texture/gradient staging, translated display-list vectors, both path tessellation workspaces, antialias coverage scratch and CPU text-atlas placement/pixel, sampling and stroke scratch on demand; GPU buffers and caches remain resident, and the next frame may allocate again. Its returned byte estimate covers public vector capacities only, not allocator metadata or internal scratch. Focused tests cover vector capacity accounting and idempotent empty release.
- [x] Allow runtime per-FontFace glyph-cache budget changes, immediate least-recently-used eviction and retained-byte reporting; test budget reduction, zero retention, LRU preservation and budget increases.
- [ ] Optimize only measured bottlenecks and retain pixel-equivalence tests.
- [ ] Compare CPU and GPU end-to-end frame time on the same scenes, resolution, device, driver, build profile and synchronization policy.

### P2 — WGPU backend and platform validation
- [ ] Run exact-HEAD GPU feature CI on Windows, Linux and macOS where the hosted runner provides a compatible WGPU backend; record skipped/unavailable adapters honestly.
- [ ] Validate one integrated and one discrete GPU as representative hardware coverage; this is validation of the shared WGPU implementation, not separate Intel/AMD/NVIDIA renderer implementations.
- [ ] Record adapter, vendor/device IDs, driver, OS, selected WGPU backend, resolution, sample count, feature flags and benchmark methodology.
- [ ] Test low-power/high-performance adapter selection and software/fallback adapter behavior.

## Validation policy

- Unit tests and source inspection establish implementation details, not GPU runtime correctness.
- A successful CPU-only CI run does not validate the optional GPU feature.
- A successful GPU compile does not prove that an adapter can create the target or render correctly.
- A single GPU passing does not establish cross-vendor compatibility.
- Do not publish a global completion percentage or claim universal speedups until the coverage matrix, exact-HEAD tests and representative hardware benchmarks support it.

The CPU renderer remains a first-class implementation and correctness reference throughout this work.


## Active batch implementation plan — GPU 2D completion

This section tracks the remaining work as cohesive implementation batches rather than isolated one-off changes. Do not mark the renderer complete from routing tests or documentation alone.

### Batch A — native command coverage and fallback accounting
- [ ] Audit every display-list command against the GPU translation, encoding and CPU fallback paths.
- [ ] Implement GPU-native execution for remaining supported 2D cases where semantics can be preserved; retain explicit fallback for cases that require CPU coverage or compositing.
- [ ] Add per-command fallback reason/cost telemetry and regression tests that assert whether native GPU execution or an intentional fallback was selected.
- [ ] Test ordered mixed batches across clear, rectangles, paths, strokes, text, gradients, textures, transforms and nested clipping.

### Batch B — correctness/parity matrix
- [ ] Expand adapter-backed CPU/GPU pixel comparisons across transforms, clipping, fill rules, caps/joins, translucent overlap, texture filters/atlas edges, gradients, text and mixed ordering.
- [ ] Separate exact interior/exterior comparisons from edge-coverage comparisons; do not claim AA parity from tests that intentionally skip boundary pixels.
- [ ] Add deterministic geometry/property cases for degenerate, self-intersecting, retraced and near-limit input, asserting safe fallback where native GPU geometry is not supported.
- [ ] Make adapter absence visible in CI summaries rather than treating skipped adapter tests as hardware validation.

### Batch C — preparation, reuse and performance
- [ ] Profile translation, scratch allocation, resource preparation/upload, encoding, GPU execution and presentation independently where timing support exists.
- [ ] Reuse frame-to-frame geometry/texture/gradient staging capacity and avoid redundant CPU rasterization on native GPU paths.
- [ ] Add release-mode mixed-scene benchmarks and CPU/GPU correctness gates; optimize only measured hot paths.
- [ ] Report workload-specific results and adapter/driver metadata; never infer speedup from source coverage or hosted CI alone.

### Batch D — native presentation and resilience
- [ ] Validate windowed GPU presentation, resize/minimize/restore, surface reconfiguration, frame pacing and shutdown on real Windows/Linux systems.
- [ ] Exercise device-loss recovery and resource re-upload with explicit lifecycle tests; document what transient target contents cannot be restored.
- [ ] Validate physical discrete and integrated GPUs, and hosted Metal/macOS separately from physical runtime claims.

### Batch E — release gate
- [ ] Run exact-HEAD all-feature, GPU backend, external-consumer, packaging and license CI.
- [ ] Run the complete pixel parity suite and release benchmarks.
- [ ] Update this document with evidence and actual remaining limitations; keep GPU acceleration marked in-progress until every mandatory gate is closed.

**Current execution status:** Batches A–E are open. Recent capsule parity work adds coverage but does not close the overall GPU milestone. The latest commit's general CI and GPU backend validation runs were queued when checked; no green result is claimed here.
