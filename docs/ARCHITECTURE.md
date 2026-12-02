# GhostEngine — Architecture

**Status:** The CPU-first 2D renderer and host integrations are implemented, with release acceptance still open. An optional WGPU-backed 2D off-screen renderer is also implemented and actively being extended; it is not yet feature-complete or validated as a production GPU backend. GPU-specific correctness, exact-HEAD CI and physical-device benchmarks remain open. 3D remains deferred.

## 1. Scope and non-goals

GhostEngine is a reusable rendering engine. It owns rendering algorithms, frame/resource abstractions, the CPU renderer and composition logic.

It does not initially aim to:
- implement a complete window manager, input stack or display driver;
- replace GPU vendor drivers or provide direct access to every GPU;
- require a GPU, Vulkan, OpenGL, DirectX or a desktop operating system;
- expose backend-specific objects as the primary public API;
- implement every advanced 3D feature before a useful 2D renderer exists.

The host supplies platform services (for example, a window surface, framebuffer memory or input events). Adapters translate those services into GhostEngine interfaces.

## 2. Layered design

```text
Applications
  ArchiaOS | PeaceEmu | Archia Browser | Office | third-party apps
                         |
                 Public GhostEngine API
                         |
       Core types / resources / frame descriptions
                         |
              CPU software renderer
        Rasterization / sampling / blending
                         |
                 Render targets / output
                         |
           Platform and presentation adapters
                         |
        Host window / framebuffer / display system
```

The diagram describes logical boundaries, not a mandatory runtime dependency on every layer. Headless applications can use core + software rendering without pulling in windowing or platform crates.

## 3. Workspace and crate boundaries

Create crates only when their API is justified. The following is the intended eventual split:

- **core:** identifiers, typed handles, resource descriptors, pixel formats, color types, rectangles, transforms, errors, capability descriptions and backend-independent traits.
- **render:** frame lifecycle, command recording, render-pass descriptions, resource dependency validation and execution dispatch.
- **software:** CPU-owned surfaces, rasterization, sampling, clipping, blending, depth and software execution.
- **2d:** paths, tessellation or scan conversion, strokes, fills, gradients, image drawing and 2D state.
- **3d:** mesh data, camera, transforms, clipping, triangle setup, depth, interpolation, materials and lighting.
- **compositor:** ordered surfaces/layers, damage regions, transforms, opacity and composition.
- **text:** TTF/OTF loading, bounded glyph caches, OpenType GSUB/GPOS shaping, bidi run ordering, font fallback and baseline-based rasterization. Display-list text is shaped during recording; low-level framebuffer APIs retain a simple glyph-by-glyph path.
- **image:** image format adapters, decoded pixel storage and texture descriptors. Decoders should be replaceable.
- **platform:** host surfaces and presentation adapters. Keep platform-specific code isolated.
- Keep the renderer and public resource/command model independent of graphics APIs. The current optional WGPU implementation is an isolated acceleration/presentation backend behind `gpu-wgpu` and `gpu-native-window`; it must not become a mandatory dependency for CPU-only or headless consumers. Do not expose WGPU types as the primary application API or couple core rendering semantics to a vendor API.

Do not create empty crates just to match this list. Start with a compact workspace and split once code ownership is clear.

## 3.1 Common application API and per-OS platform backends

**Architecture decision for the first usable 2D release:** applications use one
GhostEngine host API. Windows, Linux and macOS are three implementations behind
that API, not three incompatible public APIs that every application must learn.

The dependency direction is:

```text
Application (browser, emulator, UI, ...)
              |
      GhostEngine common API
      |                    |
  2D renderer         Host/platform contract
  CPU framebuffer     window, events, clipboard,
  display lists       presentation surface
                           |
                 platform implementation
                  /         |         \
             Windows      Linux      macOS
```

Rules:

- The 2D renderer, framebuffer, geometry, display lists, resources and input
  event types remain platform-independent.
- The common host API owns the lifecycle visible to applications: create/close
  a window, query drawable size and scale, receive normalized input/text events,
  request redraw, present a frame, and access optional clipboard capabilities.
- Platform implementations translate native OS events and presentation
  requirements into those common types. Native handles and OS-specific types
  must not leak into the renderer or ordinary application code.
- Presentation is a boundary: the CPU renderer produces pixels; the platform
  backend validates the pixel format/stride and transfers the frame to the
  native surface. A backend must not silently change rendering semantics.
- Capabilities that differ by OS (clipboard, IME, display scaling, window
  decorations, protected surfaces, etc.) are queried explicitly. Unsupported
  features return a typed result; they are never silently emulated as success.
  Native window startup must not depend on optional clipboard initialization:
  clipboard requests fail explicitly when the current desktop session cannot
  provide that service.
- A headless backend remains available for tests, servers, image generation and
  applications that provide their own surface.
- Backend selection is internal to the common API (compile-time target
  selection or an explicit backend choice where useful). Applications should
  not need separate Windows/Linux/macOS rendering code.

**Implementation status:** the common contract is implemented in `host.rs`
and re-exported from the crate root. `HeadlessHost` implements the synchronous
polling contract; `DesktopHost` provides the callback-driven desktop
lifecycle through Winit and Softbuffer. This is the intended public layering:
applications call GhostEngine's platform-neutral API; the desktop host adapter
selects the native implementation for the compilation target; Winit/Softbuffer
bridge to the operating system's window, event and presentation services. The
CPU renderer never calls Win32, X11, Wayland or Cocoa directly. Keep the two
lifecycle models explicit rather than creating blocking or synthetic polling
around Winit. Do not create one public rendering API per OS or one backend per
Linux distribution. Physical platform validation and capability corrections
remain release gates.

The platform-neutral contract now exists in `host.rs` and is re-exported from
the crate root. It defines validated window configuration, backend creation and
closure, normalized lifecycle/resize/focus/redraw/input events, capability
reporting, physical drawable sizing, scale-factor reporting and framebuffer
presentation. `HeadlessHost` is the first implementation and provides
repeatable, display-free lifecycle, event, resize and presentation behavior,
including zero-sized minimized drawables and an explicit presentation error
until the drawable is restored.
`SurfaceDescriptor` and `Framebuffer::write_to_surface` remain the explicit
pixel-memory boundary. The native Winit adapter remains callback-driven rather than implementing the
poll-based trait. It normalizes lifecycle/input events, synchronizes physical
framebuffer dimensions on resize and DPI transitions, and tracks minimized
zero-sized drawables separately from retained framebuffer storage so restoring
a window always emits a fresh resize event. Windows, Linux (X11 and Wayland sessions) and macOS are target platforms for
the shared desktop adapter. CI compilation is not proof of interactive desktop
behavior; physical validation and explicit capability reporting remain release
gates.

## 4. Core API rules

- Use explicit pixel formats, color spaces and alpha conventions. Document whether colors are linear or sRGB at each boundary.
- Use typed resource handles with generation/lifetime validation rather than exposing raw pointers.
- Define resource ownership and synchronization rules before adding asynchronous execution.
- Make dimensions, strides, alignment and buffer lengths explicit for external memory.
- Keep backend selection and feature queries separate from drawing commands.
- Return structured errors; avoid panics for invalid user-provided render descriptions.
- Define fallback behavior when a backend does not support a requested feature.
- Keep unsafe code minimal, isolated and documented.

## 5. Software renderer

The software renderer is the reference backend and the first real implementation target.

### Implemented CPU 2D pipeline
The current CPU implementation includes validated framebuffers and external
surface export; rectangles, lines, triangles, circles, ellipses and rounded
rectangles; vector path fill/stroke with clipping and antialiasing; linear,
radial and conic gradients; texture sampling, atlas regions, nine-slice and
mipmaps; affine layer composition and damage regions; ordered display lists;
OpenType text shaping/bidi preparation; and retained UI/input primitives.
The display-list renderer retains reusable texture-sampling scratch storage.
These capabilities do not imply complete SVG, browser CSS, full Unicode line
breaking or GPU compatibility. Remaining 2D V1 work is hardening, real-host
validation, integration and performance optimization.

### 3D pipeline
3D is intentionally deferred until after GhostEngine 2D V1 is complete and hardware acceleration has a working, validated foundation. Do not start a separate software-3D milestone between 2D V1 and GPU acceleration. The eventual 3D pipeline will reuse the GPU resource and command architecture:
1. Vertex transformation.
2. Homogeneous clipping.
3. Perspective divide and viewport mapping.
4. Triangle setup and rasterization.
5. Perspective-correct varying interpolation.
6. Depth test/write.
7. Texture sampling and material evaluation.
8. Basic lighting.

A programmable shader language is a later design decision. Begin with a small, explicit material model rather than promising arbitrary GPU shader compatibility.

## 6. Resource and memory model

- Distinguish CPU pixel storage from backend-owned GPU resources.
- Describe external memory with pointer/length/stride/format contracts and strict lifetime requirements.
- Use explicit create/update/destroy operations or RAII-owned handles.
- Avoid hidden global resource state.
- Keep explicit memory budgets and eviction policies for texture, path and glyph caches; avoid unbounded growth in long-running applications.
- Treat device loss and backend reset as GPU-backend concerns; core resources should be recreatable where feasible.

## 7. Windows, Linux and macOS; ArchiaOS later

The desktop host targets Windows, Linux and macOS through one public GhostEngine API. The current native implementation delegates OS-specific window/event/presentation work to Winit and Softbuffer. On Linux, compatibility is determined by the available display protocol and system libraries (not by a distro-specific GhostEngine API); validate X11 and Wayland separately. Keep native dependencies feature-gated and outside headless builds.

ArchiaOS integration is deferred until that operating system is ready. A future port may reuse the CPU renderer through a host-supplied framebuffer or surface descriptor. A no_std-compatible subset and bare-metal-specific integration are future investigations, not current implementation requirements.

## 8. Optional WGPU acceleration for 2D

The optional WGPU backend is implemented in `gpu.rs` and uses GhostEngine-owned draw descriptions, ordered display-list batches, resource caches and off-screen render targets. The current implementation includes instanced rectangles, triangle meshes, cached texture sampling, nine-slice texture batches, shader-evaluated linear/radial/conic gradients, path tessellation, selected native stroke meshes and capability-gated MSAA. The `gpu-wgpu` feature controls off-screen GPU rendering; `gpu-native-window` additionally enables a WGPU surface host that selects a surface-compatible adapter, owns the off-screen target and native surface, handles resize/minimize/restore, and presents without CPU readback. The CPU renderer and CPU/Softbuffer host remain independently available as the compatibility path and correctness reference.

This implementation is not equivalent to complete GPU acceleration. Some complex strokes, antialiasing paths and unsupported gradient cases still use CPU coverage/rasterization before uploading generated geometry or rectangles. Automatic device recreation/resource restoration, broad cross-vendor validation, GPU-vs-CPU pixel comparisons and physical end-to-end benchmarks remain open. Native GPU presentation is implemented in source but still requires exact-HEAD CI and physical-device validation. See [GPU_ACCELERATION.md](GPU_ACCELERATION.md) for the concrete feature matrix and exit gates.

3D development remains deferred until the 2D GPU foundation has broad feature coverage, correctness validation and real-device performance evidence. It reuses that backend and resource architecture rather than introducing an unrelated renderer.


The common synchronous `HostBackend` contract is currently implemented by
the deterministic headless backend. The native Winit adapter provides an
application-facing callback runner through `DesktopHost::run_with_config`
and `run_with_config_control`. It delivers normalized lifecycle/input events,
owns event-loop dispatch, presents the CPU framebuffer and supports `HostRunControl::Wait`, `HostRunControl::Redraw`,
`HostRunControl::RedrawAfter(Duration)` and `HostRunControl::Exit` outcomes. Paced and continuous redraw requests are suspended while the normalized drawable size is
zero. Pending animation deadlines are discarded while minimized; a restore/resize event
requests a new frame so the application can resume its own cadence without a hidden busy loop. It deliberately does not implement the
poll-based `HostBackend` trait: Winit owns a callback-driven event loop, and the
engine must not pretend it can synchronously poll that loop from an arbitrary
caller thread. Keep both lifecycle models explicit rather than hiding the
difference behind a blocking or synthetic polling abstraction.

## 9. Testing strategy

- Unit tests for math, clipping, format conversion, blending and resource validation.
- Pixel tests using tiny known scenes and golden buffers.
- Property/fuzz tests for dimensions, strides, clipping bounds and malformed commands.
- Integration tests that execute the same supported scene through software and GPU backends.
- CI must run the software suite without a GPU, display server or network access.
- Benchmarks should report scene, resolution, hardware and build profile.

## 10. Dependency and licensing policy

Before adding a dependency, record its purpose, license, transitive-license considerations, maintenance status and whether it is optional. Prefer MIT, Apache-2.0 and BSD-compatible components. A dependency may assist with platform integration, parsing or acceleration, but must not replace GhostEngine's core renderer or make a proprietary product mandatory.

## 11. Open decisions

Resolve these through small prototypes and documented decisions rather than speculative abstraction:
- exact public API shape and stability policy;
- math crate versus internal math types;
- remaining advanced text-layout gaps, full Unicode line breaking and broader font fallback policy;
- image decoder selection;
- threading and job scheduling model;
- color management and HDR scope;
- shader/material model;
- optional GPU backend order;
- precise `no_std` feature boundary.


## Platform backend decision

The definitive public-to-native dispatch model, Linux distribution compatibility boundary and physical validation requirements are documented in [PLATFORM_BACKENDS.md](PLATFORM_BACKENDS.md). That document clarifies that Winit/Softbuffer provide the target-specific native OS implementations behind one GhostEngine API; GhostEngine does not maintain duplicate renderer APIs or distro-specific Linux backends.
