# GhostEngine 2D V1 — remaining work and validation plan

This file separates implementation work from release evidence. The 2D engine and its single desktop integration path are implemented; the remaining work is primarily exact-commit verification, real-platform coverage, reproducible physical benchmarks and release sign-off.

## Architecture accepted for V1

Applications use one public API: `ghostengine::prelude` and `DesktopHost`.

```text
Consumer application
        |
GhostEngine public API / prelude
        |
CPU 2D renderer + common host/event contract
        |
DesktopHost facade
        |
Winit (window, event loop, DPI, input, IME)
        |
Softbuffer (CPU framebuffer presentation)
        |
Target implementation selected by the platform stack
   +---- Windows
   +---- Linux: X11 or Wayland
   +---- macOS
```

Winit and Softbuffer own the native OS bridge in this V1. GhostEngine does not maintain a second set of thin wrappers around Win32, X11, Wayland and AppKit. Applications never choose a distro-specific backend. Debian, Ubuntu, Fedora, Arch and derivatives use the matching Linux target build, subject to ABI, runtime libraries and the active X11/Wayland session.

This is a deliberate V1 boundary: if a future version replaces Winit/Softbuffer with GhostEngine-owned OS bindings, it must preserve the same public facade and common host contract. It is not a V1 requirement and should not be started before the current integration is validated.

## Remaining release gates

### 1. Exact-commit automated validation

- [ ] Obtain a green GitHub Actions run for the final release-candidate commit on Windows, Linux and macOS.
- [ ] Obtain a green Rust 1.87 MSRV job.
- [ ] Confirm formatting, Clippy with warnings denied and rustdoc with warnings denied.
- [ ] Confirm scalar fallback, SIMD-only, parallel-only, native-input, native-window and all-feature test configurations.
- [ ] Confirm the packaged crate builds with `--locked` and the independent consumer smoke test runs successfully.
- [ ] Confirm the external consumer compiles the `DesktopHost` callback API on all three hosted OS runners.

**How to close:** run the existing `GhostEngine CI` workflow on the final branch HEAD, inspect all four jobs and retain the successful run URL and SHA. A queued, cancelled or older-SHA run does not count.

### 2. Physical desktop validation

- [x] Windows functional validation has been reported by the maintainer.
- [x] Linux functional validation has been reported by the maintainer.
- [ ] Record the exact Linux distribution/version and test both X11 and Wayland sessions separately.
- [ ] Perform a physical macOS test if macOS remains a supported V1 target.
- [ ] Record the commit, OS/session, display scale, window resize/minimize/restore behavior, keyboard/text/IME, clipboard availability and close lifecycle.

**How to close:** run the native UI and animation examples on each available desktop session; exercise startup, redraw, resize, minimize/restore, text input, clipboard, close and repeated open/close. Record unavailable capabilities as unavailable rather than treating them as successful.

### 3. Physical performance evidence

- [ ] Run the release CPU benchmark on the reference Windows desktop.
- [ ] Run the same workloads on a physical Linux system.
- [ ] Run physical macOS benchmarks if macOS remains a supported target.
- [ ] Record CPU model, RAM, OS version, Rust version, commit, feature set, iteration count and raw output.

**How to close:** use the documented `cpu_raster_bench` protocol in `PERFORMANCE.md`; compare identical workload rows. Hosted CI measurements remain diagnostic and must not be presented as physical-device results.

### 4. Dependency and license sign-off

- [x] Track the workspace lockfile.
- [x] Remove the retired minifb adapter from the crate manifest and root lockfile dependency list.
- [x] Keep the permissive SPDX allowlist in `ghostengine/deny.toml` aligned with the observed dependency license expressions.
- [ ] Confirm `cargo deny --all-features check licenses` passes against the final lockfile.
- [ ] Review the generated third-party notices and the complete resolved dependency report before release.

**How to close:** use the Linux CI audit artifact from the exact final commit; inspect the report and notices rather than relying only on a successful command.

### 5. Package and release

- [ ] Verify `cargo package -p ghostengine --list` contains source, README, MIT/Apache licenses, third-party notices and fixture attributions.
- [ ] Verify `cargo package -p ghostengine --locked` succeeds.
- [ ] Verify the packaged crate works from the independent consumer project.
- [ ] Choose the final crate SemVer version and update release notes only after gates 1–4 pass.
- [ ] Tag and publish the GitHub source/archive release.

**How to close:** follow `RELEASE_CHECKLIST.md`; tag only the exact SHA whose CI and package checks passed. crates.io publication remains out of scope for this V1 release.

## Explicitly not required for 2D V1

- Production migrations of Archia Browser, Amethys Launcher, PeaceEmu or Office.
- GPU acceleration, Vulkan/DirectX/Metal/WebGPU integration or 3D.
- Separate GhostEngine APIs for each OS or separate backends for Linux distributions.
- crates.io publication, FFI or non-Rust bindings.

These are later project phases, not reasons to keep the current 2D V1 release open.
