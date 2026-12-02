# GhostEngine 2D V1 — acceptance criteria

This is the single acceptance checklist for the reusable 2D V1 engine. V1 is a Rust library release, not a requirement to migrate Archia Browser, Amethys Launcher, PeaceEmu or the Office suite before the engine can ship.

## Required architecture

- One public GhostEngine Rust API, with `ghostengine::prelude` as the concise application import surface.
- One CPU-first 2D renderer independent of operating-system APIs.
- One common `DesktopHost` facade for desktop applications.
- The desktop facade delegates window creation, normalized events and pixel presentation to Winit and Softbuffer, which select their target-specific Windows, Linux (X11/Wayland) or macOS implementations.
- Windows, Linux and macOS are target platforms. Linux distributions are not separate backends: X11/Wayland and their runtime libraries determine desktop-session compatibility.
- `HeadlessHost` remains available for tests, servers, image generation and applications with their own host.
- Applications own domain logic and layout; GhostEngine owns drawing, rasterization, text/images, composition and presentation.

## Acceptance checklist

- [x] CPU 2D renderer, framebuffer, display lists, UI, text, textures, image decoding and composition implemented.
- [x] Platform-neutral host contract and headless implementation.
- [x] Common callback-driven desktop host backed by Winit and Softbuffer.
- [x] Public `DesktopHost` facade and concise `ghostengine::prelude` exports.
- [x] Removed the obsolete minifb window backend and browser-preview example; `native-window` is the single maintained desktop path.
- [x] External Cargo consumer smoke test is defined against the packaged crate and type-checks the public prelude plus native desktop API.
- [ ] The complete test suite passes on the exact current Windows/Linux/macOS CI matrix, including all-features, scalar fallback, SIMD-only and parallel-rendering-only configurations.
- [ ] The external-consumer smoke test completes successfully on the exact current Windows/Linux/macOS CI matrix.
- [x] Test-only Amethys Launcher prototype removed; it is not a production dependency or V1 requirement.
- [ ] Latest CI run completes green on the exact release-candidate commit.
- [x] Maintainer-reported physical Windows and Linux functional tests (details are recorded in `PLATFORM_VALIDATION.md`).
- [x] Physical macOS testing is not required from the maintainer because no Mac is available. Hosted macOS CI remains mandatory; physical macOS runtime behavior is explicitly unverified.
- [ ] Final transitive dependency license audit and bundled notices verified against the exact release lockfile.
- [ ] After all other V1 code, CI, package and dependency gates pass, record physical Windows and Linux benchmark results. No physical Mac benchmark is planned.
- [ ] Final package checks and versioned release checklist completed.

## Platform dispatch model

```text
Application
    |
GhostEngine API / prelude
    |
CPU renderer + common host contract
    |
DesktopHost
    |
Winit + Softbuffer adapter
    +-- Windows native desktop services
    +-- Linux X11 or Wayland desktop services
    +-- macOS native desktop services
```

GhostEngine's CPU renderer does not call Win32, X11, Wayland or Cocoa. The `DesktopHost` facade is the only GhostEngine API exposed to applications; Winit and Softbuffer perform the OS-specific bridge internally. This keeps the Windows/Linux/macOS implementations behind one stable API. There is no per-distribution Linux implementation and no need for each consumer to maintain OS-specific rendering code.

## Validation order

1. Finish code and integration hardening.
2. Obtain exact-HEAD green CI on Windows, Linux, macOS hosted runners and Rust 1.87.
3. Close dependency-license, packaged-crate and independent-consumer checks.
4. Complete release sign-off.
5. Run physical Windows and Linux performance benchmarks as the final measurement phase. No physical Mac is available or required from the maintainer; hosted macOS CI remains part of the support matrix.

## What does not block V1

- Migrating any production application to GhostEngine.
- GPU acceleration, Vulkan/DirectX/Metal/WebGPU integration or 3D rendering.
- ArchiaOS support.
- crates.io publication or non-Rust bindings.

See [APPLICATION_QUICKSTART.md](APPLICATION_QUICKSTART.md) for the consumer path, [PLATFORM_BACKENDS.md](PLATFORM_BACKENDS.md) for the OS dispatch contract, [V1_REMAINING_WORK.md](V1_REMAINING_WORK.md) for the concrete remaining gates and how to close them, and [RELEASE_CHECKLIST.md](RELEASE_CHECKLIST.md) for release sign-off.
