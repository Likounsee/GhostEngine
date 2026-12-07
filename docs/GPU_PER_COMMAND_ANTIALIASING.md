# Per-command GPU antialiasing design

## Status

**Ordered mixed-sample execution is implemented; the GPU backend workflow has passed on
Linux, Windows and macOS. The full lint/test matrix must still pass on the latest
follow-up commits. Physical-device coverage beyond hosted CI remains open.**

Translation tags ordered batches as `HardEdge`, `CpuCoverage`, or `GpuMultisample`.
Adjacent batches are coalesced only when both primitive type and coverage semantics match.
The encoder traverses maximal contiguous coverage runs without sorting or changing command
order.

The authoritative image is a single-sample RGBA8 target. Hard-edge and CPU-coverage runs
render directly into it with sample-count-1 pipelines. A native-MSAA run snapshots the
current authoritative image, seeds every sample of the reusable multisample attachment
from that snapshot, draws the run with sample-count-N pipelines, and resolves back into
the authoritative target. This retains prior hard-edge and CPU-coverage pixels while
allowing native GPU edge coverage. When the adapter cannot multisample the target format,
translation uses the CPU-coverage fallback.

The snapshot texture and seed bind group are allocated only when the selected target
sample count is greater than one; single-sample/fallback targets avoid this extra
full-resolution allocation. The snapshot texture and bind group are rebuilt together when
the target is resized. Target recreation after device loss constructs a fresh set of all
resources.

The implementation is not yet considered complete: representative physical GPUs must
validate pixel output and fallback behavior. The GPU backend workflow passed on commit
a951274; Rust 1.87 passed on the subsequent validation run, but its full lint/test matrix
was superseded before completion. The current ordered translucent pixel-reference test
and target-recreation assertions require a green CI run on their exact commit. Do not treat
successful compilation alone as proof of correct compositing.

## Rendering model

For each ordered run:

1. **Hard-edge run:** encode rectangle, triangle, texture and gradient draws directly into
   the authoritative single-sample target with `Load`.
2. **CPU-coverage run:** encode its precomputed coverage into the same single-sample target.
   Do not multisample CPU-generated coverage a second time.
3. **GPU-MSAA run:** copy the authoritative target to the reusable single-sample snapshot,
   clear the multisample scratch attachment, seed all samples from the snapshot, draw every
   batch in the run in original order, and resolve directly into the authoritative target.

The seed pass is essential: resolving a transparent scratch layer over the target with the
wrong blend convention can erase or double-compose earlier commands. Seeding every sample
from the current accumulated image makes the resolve represent the complete composited
result of the run.

A sequence such as `hard, AA, hard, AA` remains four ordered runs. Runs may be coalesced
only when adjacent and semantically identical. Never sort or globally group batches by
primitive type.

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
  format (currently 4x, 2x, or 1x);
- a reusable multisample render attachment;
- a reusable single-sample snapshot texture with `COPY_DST | TEXTURE_BINDING` usage;
- a seed pipeline and bind group that initialize every MSAA sample from the snapshot;
- resize handling that recreates the snapshot and bind group alongside the target;
- target recreation that rebuilds all scratch resources on the replacement device.

Texture cache entries, gradient lookup resources and vertex buffers remain shared across
runs. Run segmentation does not trigger per-run CPU texture re-upload or LUT regeneration.

## Alpha and ordering invariants

- Preserve the existing premultiplied-alpha convention at every render-target boundary.
- Clear the frame target once using the translated frame clear color.
- Clear the MSAA scratch attachment to transparent before seeding it from the snapshot.
- Seed every MSAA sample with the already accumulated authoritative image.
- Resolve each native-AA run exactly once, directly into the authoritative target.
- Preserve the original order of every display-list command, including translucent
  interleavings across rectangles, triangles, textures and gradients.
- A `Clear` command resets the accumulated target and discards all prior runs during
  translation.
- Do not use CPU readback to composite or resolve an AA run.

## Regression coverage

Adapter-backed tests currently cover:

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
   before a native-MSAA path, then another texture and gradient after its resolve; this
   sequence is executed at every adapter-supported native sample count (4x and/or 2x), and
   more than half of each target is compared pixel-by-pixel with the layered CPU display-list
   reference, excluding only the narrow AA contour band;
8. a Clear following both hard-edge and antialiased path commands discards all prior
   content, including geometry that would otherwise enter an MSAA run;
9. target resize rebuilds the MSAA snapshot resources before another native-AA render;
10. adapters with no supported MSAA count take the single-sample fallback branch;
11. every native sample count advertised by the active adapter (4x and/or 2x) creates a real
    multisample attachment, target selection matches the adapter's highest supported count,
    and CPU-coverage mode remains single-sample;
12. the complete display-list renderer is exercised at each adapter-supported native count
    (4x and/or 2x) through a test-only sample-count override, with hard-edge pixels,
    untouched clear pixels, per-coverage execution counters and CPU-reference parity over
    more than half of the target checked; the same test runs the CPU-coverage fallback at 1x;
13. a controlled `Device::destroy()` event reaches the registered WGPU device-lost callback,
    rejects full and regional readback, rendering and resize with `GpuRenderError::DeviceLost`,
    leaves caller-owned readback storage and target dimensions unchanged, and permits target
    recreation on a replacement context while restoring cached CPU texture assets and
    native-MSAA resources.

Still required before completion:

- broader pixel-reference comparisons for translucent hard/AA/hard and overlapping
  native-MSAA runs, especially edge pixels where CPU supersampling and GPU MSAA differ;
- physical device-loss scenarios such as driver resets, TDRs, GPU removal and recovery
  on representative hardware; the automated `Device::destroy()` test validates WGPU's
  callback and GhostEngine's recovery path but is not a substitute for those events;
- successful full CI and GPU workflow for the current follow-up commit.

## Rollout

The existing `GpuAntialiasingMode::Multisample` now executes the translated per-run
coverage semantics. Keep the public default unchanged until the full GPU CI matrix and
pixel-parity suite pass. Do not claim completion based only on the presence of the run
encoder or a successful build.
