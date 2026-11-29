# GhostEngine 2D V1.2 — draft release notes

> Draft for the GitHub release. No tag or release has been created, and the crate's SemVer version remains unchanged until the maintainer chooses the final version.

## Overview

GhostEngine is an independent, CPU-first 2D rendering engine written in Rust. It produces the rendered image itself rather than wrapping an existing graphics engine or graphics API. The CPU renderer remains the required reference implementation; GPU acceleration and 3D are later phases.

## Highlights

- **2D rasterization:** clipped primitives, antialiased drawing and fills, vector paths and strokes, gradients, affine transforms and texture sampling.
- **Composition:** display lists, off-screen surfaces, retained layers, damage-region composition, opacity and source-over, multiply, screen and add blend modes.
- **Text:** TrueType/OpenType glyph rasterization, recording-time OpenType shaping, bidirectional text ordering and reusable glyph caches.
- **UI and input:** retained UI components, shared platform-independent input state, normalized keyboard, pointer, text and IME events.
- **Images:** optional BMP, JPEG, PNG and PNM decoding into CPU textures.
- **Host integration:** a deterministic headless host plus optional native presentation/input adapters. The single Winit/softbuffer desktop path supports event-driven and paced redraw without exposing Winit types through the application-facing event contract. The obsolete minifb adapter and browser-preview example have been removed.
- **Modular performance paths:** optional SIMD and parallel rendering, with scalar and serial fallbacks retained for portability and correctness.
- **Reusable Rust library:** public crate API, Cargo feature selection, examples, API documentation and a packaged-crate consumer smoke test.

## Build feature selection

- Default: CPU renderer, UI, text, SIMD and parallel-rendering.
- `window`: optional minifb window/presentation adapter.
- `native-input`: optional Winit input translation and system clipboard.
- `native-window`: optional Winit window/event loop and softbuffer presentation; implies `native-input`.
- `image-decoding`: optional BMP/JPEG/PNG/PNM decoding.
- `--no-default-features`: scalar and serial fallback validation.

See [FEATURES.md](FEATURES.md) for the complete feature matrix and commands.

## Validation status

- The maintainer reports successful physical 2D testing on Windows and Linux.
- Automated CI validates Windows, Linux and macOS, with Rust 1.87 retained as the minimum-supported toolchain check.
- The release candidate includes a committed `ghostengine/Cargo.lock`, a transitive dependency license audit, and third-party license notices packaged with the crate.
- Hosted CI benchmark results are diagnostic measurements from virtual runners, not physical desktop performance claims.
- No physical macOS validation or quantitative physical desktop benchmark results have been reported.

The final CI run for the exact release-candidate HEAD must be green before tagging.

## Explicitly out of scope for this release

- GPU acceleration and 3D rendering.
- Non-Rust FFI/bindings.
- crates.io publication.
- Production application integration; GhostEngine is validated through an independent packaged-crate consumer rather than an in-repository application prototype.

## Release decision still required

The maintainer must choose the final crate SemVer version and approve the release tag. Until then, this document remains a draft and no tag or GitHub release should be created.
