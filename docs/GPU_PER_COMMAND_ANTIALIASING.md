# Per-command GPU antialiasing design

## Status

**Ordered mixed-sample execution is implemented. Native-MSAA runs render into a transparent
multisample overlay, resolve into a dedicated single-sample texture, and composite that
premultiplied overlay over the authoritative target. The overlay path passes the Linux GPU
suite and the mixed translucent-resource coverage. The forced native 2x path remains
unverified on Windows and macOS: both backends advertise 2x format support but the path
interior resolves transparent instead of producing its expected color. Production therefore
continues to select 4x when supported, otherwise 1x CPU coverage. Physical-device coverage
remains open.**

Translation tags ordered batches as `HardEdge`, `CpuCoverage`, or `GpuMultisample`.
Adjacent batches are coalesced only when both primitive type and coverage semantics match.
The encoder traverses maximal contiguous coverage runs without sorting or changing command
order.

The authoritative image is a single-sample RGBA8 target. Hard-edge and CPU-coverage runs
render directly into it with sample-count-1 pipelines. A native-MSAA run renders its
eligible geometry into a reusable multisample attachment cleared to transparent. The
attachment resolves into a separate single-sample overlay texture. A premultiplied
source-over composite pass then blends that overlay onto the authoritative target.
This avoids copying the authoritative image into every MSAA sample and avoids resolving
a seeded multisample image back over itself. When the adapter cannot multisample the
target format, translation uses the CPU-coverage fallback.

The resolved overlay texture and its composite bind group are allocated only when the
selected target sample count is greater than one. They are rebuilt together when the target
is resized. Target recreation after device loss constructs a fresh set of all resources.

Do not treat successful compilation alone as proof of correct compositing. The new overlay
path must pass the complete GPU pixel-reference matrix on Windows, Linux and macOS before
any additional sample count can be enabled in production. Representative physical GPUs
must still validate pixel output and fallback behavior.

## Rendering model

For each ordered run:

1. **Hard-edge run:** encode rectangle, triangle, texture and gradient draws directly into
   the authoritative single-sample target with `Load`.
2. **CPU-coverage run:** encode its precomputed coverage into the same single-sample target.
   Do not multisample CPU-generated coverage a second time.
3. **GPU-MSAA run:** clear the multisample scratch attachment to transparent, draw every
   batch in the run in original order, resolve into the reusable single-sample overlay,
   then composite that overlay onto the authoritative target with premultiplied source-over
   blending.

A sequence such as `hard, AA, hard, AA` remains four ordered runs. Runs may be coalesced
only when adjacent and semantically identical. Never sort or globally group batches by
primitive type. Each overlay composite completes before the next run begins.

## Translation contract

Translation carries rendering intent alongside each ordered batch through
`GpuBatchCoverage`:

- `HardEdge`: geometry intended to retain pixel-center coverage;
- `CpuCoverage`: edge coverage already encoded in CPU-generated pixel/rectangle alpha;
- `GpuMultisample`: native GPU geometry whose edge coverage is produced by MSAA.

The distinction is not identical to the public antialias boolean. For example, an
antialiased line currently expands to CPU coverage rectangles, while eligible antialiased
path fills can become native GPU triangles when multisampling is available. Unsupported
stroke/path cases can fall back to CPU coverage. Translation classifies the emitted
representation, not merely the source command name.

A command that emits multiple primitive batches must keep those batches adjacent and in
the same semantic run. The validator continues to prove that rectangle, triangle, texture
and gradient ranges are contiguous, complete, non-overlapping and in bounds.

## GPU resources and pipelines

The implementation uses:

- sample-count-1 pipelines for hard-edge and CPU-coverage draws;
- sample-count-N pipelines for native AA draws, using only counts supported by the target
  format (production currently selects 4x or 1x);
- a reusable multisample render attachment;
- a reusable single-sample resolve texture with `RENDER_ATTACHMENT | TEXTURE_BINDING`
  usage;
- a fullscreen composite pipeline that samples the resolved overlay and uses premultiplied
  source-over blending;
- resize handling that recreates the resolve texture, view and bind group alongside the
  target;
- target recreation that rebuilds all scratch resources on the replacement device.

The overlay is transparent outside the native-MSAA geometry. This means the composite pass
preserves the authoritative target where the MSAA run did not draw, without requiring a
full-frame snapshot, copy, or seed pass. Transparent overlay fragments are discarded by the
composite shader so they cannot affect pixels outside native-AA geometry.

Texture cache entries, gradient lookup resources and vertex buffers remain shared across
runs. Run segmentation does not trigger per-run CPU texture re-upload or LUT regeneration.

## Alpha and ordering invariants

- Preserve the existing premultiplied-alpha convention at every render-target boundary.
- Clear the frame target once using the translated frame clear color.
- Clear each MSAA overlay run to transparent before drawing its geometry.
- Resolve each native-AA run exactly once into the dedicated overlay texture.
- Composite the resolved premultiplied overlay with source factor `One` and destination
  factor `OneMinusSrcAlpha`; do not multiply its RGB by alpha a second time.
- Discard zero-alpha overlay fragments before composition.
- Preserve the original order of every display-list command, including translucent
  interleavings across rectangles, triangles, textures and gradients.
- A `Clear` command resets the accumulated target and discards all prior runs during
  translation.
- Do not use CPU readback to composite or resolve an AA run.

## Regression coverage

Adapter-backed tests cover:

1. coverage-run segmentation preserves source order and merges only adjacent compatible
   batches;
2. hard-edge and CPU-coverage translation classifications remain distinct;
3. existing mixed-AA tests preserve hard edges when CPU coverage is used;
4. existing translucent primitive tests preserve source-over order in the single-sample path;
5. native-MSAA runs are exercised between hard-edge runs, including repeated resolve runs;
6. a dedicated translucent hard-edge/AA/hard-edge sequence compares more than half
   the target pixel-by-pixel against a layered CPU source-over reference, excluding only a
   narrow band around the AA triangle boundary, and checks an untouched background pixel;
7. a dedicated translucent-resource sequence places a linear gradient and texture
   before a native-MSAA path, then another texture and gradient after its resolve;
8. a Clear following both hard-edge and antialiased path commands discards all prior
   content, including geometry that would otherwise enter an MSAA run;
9. target resize rebuilds the native-MSAA resolve resources before another native-AA render;
10. adapters with no supported MSAA count take the single-sample fallback branch;
11. the enabled 4x native sample count advertised by the active adapter creates a real
    multisample attachment, target selection matches the adapter's highest validated count,
    and CPU-coverage mode remains single-sample;
12. the complete display-list renderer is exercised at enabled adapter-supported native
    counts through a test-only sample-count override, with hard-edge pixels, untouched clear
    pixels, per-coverage execution counters and CPU-reference parity; the same test runs the
    CPU-coverage fallback at 1x;
13. a focused forced-2x regression verifies that prior hard-edge content is preserved,
    the resolved overlay remains transparent outside geometry, and an interior path pixel
    resolves to the expected color. It is exercised on Linux only while Windows and macOS
    have backend-specific 2x failures;
14. a controlled `Device::destroy()` event reaches the registered WGPU device-lost callback,
    rejects full and regional readback, rendering and resize with `GpuRenderError::DeviceLost`,
    leaves caller-owned readback storage and target dimensions unchanged, and permits target
    recreation on a replacement context while restoring cached CPU texture assets and
    native-MSAA resources.

Still required before completion:

- fix the native 2x path on Metal and D3D12, then run forced-2x and mixed translucent-resource
  pixel-parity tests on all three backends; keep production 2x disabled until that is proven;
- broader pixel-reference comparisons for translucent hard/AA/hard and overlapping
  native-MSAA runs, especially edge pixels where CPU supersampling and GPU MSAA differ;
- physical device-loss scenarios such as driver resets, TDRs, GPU removal and recovery
  on representative hardware; the automated `Device::destroy()` test validates WGPU's
  callback and GhostEngine's recovery path but is not a substitute for those events;
- successful full CI and GPU workflow for the current follow-up commit.

## Rollout

The existing `GpuAntialiasingMode::Multisample` executes the translated per-run coverage
semantics. Keep the public default unchanged until the full GPU CI matrix and pixel-parity
suite pass. Do not claim completion based only on the presence of the run encoder or a
successful build.
