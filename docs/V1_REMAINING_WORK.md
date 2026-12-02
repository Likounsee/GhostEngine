# GhostEngine 2D V1 — remaining work and validation plan

This file separates implementation work from release evidence. The 2D engine and its single desktop integration path are implemented. The current priority is to close code, CI, package, dependency and documentation validation. Physical Windows/Linux benchmarks are deliberately postponed until those gates are closed. No physical macOS machine is available; macOS remains covered by hosted CI, with physical runtime validation explicitly unverified.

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
- [ ] Run `cargo test --workspace --all-targets --all-features`, then the scalar fallback (`--no-default-features`), SIMD-only (`--no-default-features --features simd`) and parallel-rendering-only (`--no-default-features --features parallel-rendering`) test suites on each hosted OS. Also require formatting, Clippy with warnings denied and rustdoc with warnings denied.
- [ ] Run and pass the all-feature test suite, scalar fallback tests, SIMD-only tests and parallel-rendering-only tests on Windows, Linux and macOS hosted runners.
- [ ] Confirm native-input and native-window integration tests are included in the all-feature suite.
- [ ] Confirm the packaged crate builds with `--locked` and the independent consumer smoke test runs successfully.
- [ ] Confirm the external consumer compiles the `DesktopHost` callback API on all three hosted OS runners.

**How to close:** run the existing `GhostEngine CI` workflow on the final branch HEAD and inspect all seven jobs: the Windows, Ubuntu and macOS host jobs, the Rust 1.87 MSRV job, and the Debian 12, Fedora and Arch Linux container-build jobs. The Linux host job first resolves the complete workspace feature/target dependency graph, then regenerates `THIRD_PARTY_LICENSES.md` and `DEPENDENCY_LICENSE_AUDIT.txt`. It commits the refreshed `Cargo.lock` and generated license files together if any changed. That generated-documents commit intentionally triggers a second full matrix; use the successful run for that second, final branch SHA as the release evidence. A queued, cancelled, older-SHA or pre-regeneration run does not count. The workflow can also be started manually with `workflow_dispatch`.

### 2. Linux distribution container build coverage

- [ ] Compile the complete native-window integration and all examples on Debian 12, Fedora and Arch Linux using their native system packages.
- [ ] Confirm the distro matrix passes on the exact release-candidate commit.
- [ ] Treat this as build compatibility evidence, not proof that every historical distro release, compositor or desktop session works.

**How to close:** `linux-distros` waits for the entire `rust` matrix to finish. On a push or manual run of the `GhostEngine` branch, each container then checks out the latest branch head (so it includes any lockfile/license refresh committed by the Linux host job); on pull requests it checks out the PR merge SHA. It installs each distribution's native X11/Wayland build dependencies, then runs `cargo check --workspace --all-targets --locked --all-features`. The normal Ubuntu/Windows/macOS matrix remains mandatory. Physical X11 and Wayland interaction still needs separate evidence.

### 3. Physical desktop validation

- [x] Windows functional validation has been reported by the maintainer.
- [x] Linux functional validation has been reported by the maintainer.
- [ ] Record the exact Linux distribution/version and test both X11 and Wayland sessions separately.
- [x] Physical macOS testing is not a V1 blocker because no Mac is available. Keep macOS hosted CI enabled and report physical macOS runtime behavior as unverified; do not claim a physical test.
- [ ] Record the commit, OS/session, display scale, window resize/minimize/restore behavior, keyboard/text/IME, clipboard availability and close lifecycle.

**How to close:** run the native UI and animation examples on each available desktop session; exercise startup, redraw, resize, minimize/restore, text input, clipboard, close and repeated open/close. Record unavailable capabilities as unavailable rather than treating them as successful.

### 4. Physical performance evidence — deliberately postponed

- [ ] After code, CI, package, dependency and release-readiness gates are closed, run the release CPU benchmark on the reference Windows desktop.
- [ ] After those same gates are closed, run identical workloads on a physical Linux system.
- [x] No macOS benchmark is planned because no physical Mac is available; retain hosted macOS CI diagnostics only.
- [ ] Record CPU model, RAM, OS version, Rust version, commit, feature set, iteration count and raw output for Windows and Linux.

**How to close:** this is the final measurement phase, not a reason to interrupt integration hardening. Use the documented `cpu_raster_bench` protocol in `PERFORMANCE.md`; compare identical workload rows. Hosted CI measurements remain diagnostic and must not be presented as physical-device results.

### 5. Dependency and license sign-off

- [x] Track the workspace lockfile.
- [x] Remove the retired minifb adapter from the crate manifest and root lockfile dependency list.
- [x] Keep `ghostengine/deny.toml` and `ghostengine/about.toml` aligned to the same approved SPDX license expressions; the two tools must accept the same transitive dependency graph.
- [ ] Confirm `cargo deny --all-features check licenses` passes against the final lockfile.
- [ ] Review the generated third-party notices and the complete resolved dependency report before release. The currently committed report/notices are stale relative to the lockfile (they still list removed `minifb` and other old graph entries); the Linux CI generation step must refresh them, and its follow-up matrix must pass.

**How to close:** use the Linux CI audit artifact from the exact final commit; inspect the report and notices rather than relying only on a successful command.

### 6. Package and release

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

## Execution order agreed for this release

1. Finish code and integration hardening; remove stale prototype-only references and keep one public desktop path.
2. Obtain exact-HEAD green CI (Windows, Linux, macOS hosted runners and Rust 1.87).
3. Close license, package and independent-consumer checks.
4. Review the release checklist and prepare the V1 candidate.
5. Only then run physical Windows and Linux performance benchmarks. No physical Mac is required or claimed.
