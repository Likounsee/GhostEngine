# GhostEngine 2D V1.2 — release checklist

This checklist is the final gate for a versioned 2D V1 release. It deliberately excludes GPU acceleration, 3D and production consumer-application migration. For the concrete remaining tasks and the procedure to close each one, see [V1_REMAINING_WORK.md](V1_REMAINING_WORK.md).

## 1. Source and automated validation

- [x] Record the previously validated 2D baseline commit `64cae9212bd5872e174137b24db0d277e57bef00` and its historical green CI run `46181055239` (Windows, Linux, macOS; Rust 1.87).
- [ ] Validate the exact current release-candidate HEAD with a completed, green GitHub Actions run on Windows, Linux and macOS using the latest stable Rust; retain the separate Rust 1.87 MSRV compatibility job. The Linux host job resolves the complete feature/target dependency graph, then regenerates the dependency report and third-party notices. If the lockfile or generated files change, they are committed together; wait for the follow-up full matrix and record that final SHA, not the pre-generation run. The distro-container jobs wait for the host matrix and then check out the updated branch head (or the PR merge SHA), so they compile against the same refreshed lockfile.
- [ ] Confirm formatting, Clippy with warnings denied and public API docs with warnings denied on the current release candidate.
- [ ] Run and pass the all-feature test suite, scalar fallback, SIMD-only and parallel-rendering-only test configurations on Windows, Linux and macOS hosted runners.
- [ ] Confirm all headless examples, image decoding/mipmap showcase and independent packaged-crate consumer smoke test pass on the current release candidate.
- [x] Review the public API for accidental unstable/internal exports and document intentional compatibility limits.
- [ ] Reconfirm no known critical correctness, memory-safety, lifecycle or input defects remain after the release-preparation changes.

## 2. Real desktop validation

- [x] Windows physical test: maintainer confirms the 2D tests completed successfully with no errors reported.
- [x] Linux physical test: maintainer confirms the 2D tests completed successfully with no errors reported.
- [x] Physical macOS test is not required for this maintainer's V1 validation because no Mac is available. Hosted macOS CI remains mandatory for compile/test coverage; physical macOS runtime behavior is explicitly unverified and must not be claimed.
- [x] Record the Windows/Linux user-reported outcomes in [PLATFORM_VALIDATION.md](PLATFORM_VALIDATION.md). Exact hardware/OS metadata and per-check logs were not supplied, so they are not invented.

## 3. Reliability and resource bounds

- [x] Run repeated insert/evict/invalidate cycles for texture, path, glyph and layer caches; record memory behavior and stale-handle outcomes (unified cache lifecycle stress test passes the cross-platform CI matrix).
- [x] Physical native desktop validation on Windows and Linux has been reported successful by the maintainer. Detailed per-cycle logs were not supplied.
- [x] Audit allocation-bearing raster scratch paths and compatibility wrappers; add fallible polygon, rectangle and triangle antialiased-outline APIs, reserve required buffers before framebuffer mutation, export the APIs and cover them with equivalence tests.
- [x] Keep deterministic pixel/golden tests for representative optimized rendering paths and cache/composition behavior.
- [x] Record known API/platform limitations and validation boundaries in the public docs.

## 4. Performance evidence

- [ ] After all code, CI, package and dependency gates pass, run and record quantitative release benchmarks on reference desktop hardware for Windows and Linux.
- [x] No physical macOS benchmark is planned because no Mac is available; keep hosted macOS results labelled as virtual CI diagnostics.
- [x] Record the latest three-platform CI benchmark metadata and mixed-scene results in [PERFORMANCE.md](PERFORMANCE.md); these are virtual CI diagnostics only.
- [x] Profile a representative mixed scene (text + UI + images + layers) on all three CI platforms; see [PERFORMANCE.md](PERFORMANCE.md).
- [x] Compare CI results against the existing [performance baseline](PERFORMANCE.md), identify the 4K fractional trilinear hotspot and preserve correctness tests.
- [x] Keep virtual CI results explicitly separate from physical desktop benchmarks; do not claim universal 60 FPS.
- [x] Record that Windows/Linux functional tests passed, while noting that no quantitative physical benchmark output was supplied.

## 5. Documentation and licensing

- [x] Verify headless example commands and required Cargo features in CI; interactive native examples have been physically tested on Windows and Linux per maintainer report.
- [x] Document physical Windows/Linux test outcomes and the absence of a physical macOS report.
- [ ] Review direct and transitive dependency licenses from the exact resolved release dependency graph; preserve the audit output and include required notices in the release archive. The currently committed audit and notices are stale (they include the removed `minifb` package and omit newer lockfile entries); do not sign off until the Linux CI regeneration step updates them and the follow-up matrix validates the updated package.
- [x] Add and preserve the exact `ghostengine/Cargo.lock` used for the release candidate. The lockfile is now tracked in the `GhostEngine` branch; the final green CI run must validate it with `--locked`.
- [x] Verify bundled font/image fixtures are clearly identified as test assets and their licenses/attributions are included.
- [x] Review README, FEATURES, ARCHITECTURE, API docs and migration guidance for consistency.
- [x] Confirm MIT and Apache-2.0 license files are present.

The dependency audit must use the exact lockfile intended for the release. Do not infer dependency licenses from crate names. Do not mark the audit complete until the full transitive report has been reviewed.

## 6. Package and consumer verification

- [ ] Confirm `cargo package -p ghostengine --list` contains all required source, README, license and fixture attribution files.
- [ ] Confirm `cargo package -p ghostengine --locked` succeeds using the committed release lockfile.
- [ ] Build and test the packaged crate, not only the repository workspace.
- [ ] Build and run the packaged `.crate` from an independent Cargo consumer project. The CI workflow contains a headless public-API smoke test and now also compiles the `native-window` API from that external consumer on Windows, Linux and macOS; the latest run must complete green before this item is closed.
- [ ] Validate the external native-window quickstart interactively on physical Windows and Linux (including X11/Wayland where available); record runtime dependencies and capabilities. Physical macOS runtime validation is unverified because no Mac is available.

## 7. Versioned release

Physical Windows/Linux benchmarks are intentionally the final measurement phase after the implementation, CI, package and dependency gates are closed. They must not be confused with code-completion blockers. No physical macOS benchmark or machine test is expected from the maintainer.

- [ ] Choose the version only after sections 1–6 are satisfied.
- [ ] Update the crate version and release notes together.
- [ ] Tag the exact validated commit and publish the source/archive with release notes and notices.
- [ ] Do not publish to crates.io as part of this 2D V1.2 GitHub release; crates.io distribution remains deferred until the later GPU/3D phase.

## Current boundary

Production application migration (Amethys Launcher, Archia Browser, PeaceEmu or Office), GPU acceleration, 3D, crates.io publication and non-Rust FFI/bindings are not blockers for this GitHub 2D release. The maintained external-consumer smoke test verifies the packaged crate boundary without pretending to be a production app.
