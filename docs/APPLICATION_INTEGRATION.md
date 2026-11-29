# GhostEngine — application integration and V1 boundary

This document defines the application-facing contract for GhostEngine 2D V1. It does not depend on any production application being migrated to GhostEngine today.

## One application API

Applications use the public Rust crate API (`ghostengine`) and its `prelude`. They do not select Win32, X11, Wayland, Cocoa, or a Linux distribution backend.

```text
Application
    |
    v
GhostEngine public API / prelude
    |
    +-- CPU 2D renderer, framebuffer, display lists, UI and resources
    |
    v
DesktopHost (common native host API)
    |
    v
Winit + Softbuffer platform adapter
    |
    +-- Windows native window/event/presentation services
    +-- Linux native window/event/presentation services (X11 or Wayland)
    +-- macOS native window/event/presentation services
```

The operating-system-specific implementation is selected by the native windowing stack for the target platform. GhostEngine does not maintain a separate renderer or public API for each OS, and it does not create backends for Debian, Fedora, Ubuntu, Arch, or other Linux distributions. Distribution compatibility depends on the available X11/Wayland runtime and system libraries, not on distro-specific GhostEngine code.

Headless consumers use `HeadlessHost` and do not need a display server. The lower-level `HostBackend` contract remains available for applications that provide their own host integration. The Winit desktop lifecycle is callback-driven because Winit owns the event loop; it is not disguised as a synchronous polling API.

## Responsibility boundary

The application owns its domain-specific work:
- a browser owns HTML parsing, DOM, CSS, layout and hit-testing;
- a launcher owns game discovery, catalog data, navigation and application state;
- an editor owns its document model, editing commands and layout.

The application sends prepared drawing operations, UI state, textures and text to GhostEngine. GhostEngine owns 2D rasterization, text/image drawing, clipping, composition, framebuffer generation and desktop presentation.

## Integration evidence

Automated CI compiles an independent Cargo consumer against the packaged GhostEngine crate with `native-window` enabled. It type-checks the public `DesktopHost` callback API on Windows, Linux and macOS without opening a window on a hosted runner. A separate headless consumer path executes a small framebuffer rendering assertion.

This proves that an external Rust crate can consume the packaged public API. It does not prove that a production app has been migrated, nor does it replace interactive tests on physical desktops.

## V1 boundary

A production Amethys Launcher, Archia Browser, PeaceEmu or Office migration is not required to release GhostEngine 2D V1. No test-only application prototype is kept in this repository as a substitute for a real consumer integration. The independent packaged-crate smoke test is the maintained integration contract.

Remaining platform acceptance is tracked in [PLATFORM_VALIDATION.md](PLATFORM_VALIDATION.md) and [RELEASE_CHECKLIST.md](RELEASE_CHECKLIST.md).
