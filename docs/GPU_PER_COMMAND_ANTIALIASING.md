# Per-command GPU antialiasing design

## Status

**Translation metadata implemented; mixed-sample execution not yet enabled.** The current
`GpuAntialiasingMode::Multisample` still uses one multisampled attachment and one render
pass for the entire display list. It therefore antialiases hard-edge commands too.
Translation now labels each emitted ordered batch as `HardEdge`, `CpuCoverage`, or
`GpuMultisample`, and adjacent batches are coalesced only when both primitive type and
coverage semantics match. A tested `display_list_coverage_runs` helper derives maximal contiguous runs across
primitive types while preserving the original batch order. The current encoder now traverses
the batch stream through those runs, so run boundaries are part of the actual encoding path
without changing the existing single-pass attachment strategy. The encoder still uses the
target's configured sample count for every run; per-run sample-count switching, scratch
resolve and compositing are not implemented yet. `GpuAntialiasingMode::CpuCoverage` remains the
correctness fallback when hard edges and CPU-generated coverage must coexist.

This document records the implementation boundary so a future change does not accidentally
reorder display-list commands or change alpha compositing.

## Required rendering model

The renderer must keep one single-sample RGBA8 target as the authoritative accumulated
framebuffer. A multisample attachment is scratch storage for *one contiguous run* of
GPU-native antialiased commands, not the framebuffer for the whole frame.

For each ordered run:

1. **Hard-edge run:** encode its existing rectangle, triangle, texture and gradient draws
   directly into the single-sample target. Load the target; do not resolve or clear it.
2. **GPU-MSAA run:** clear a reusable multisample scratch attachment to transparent,
   encode every draw in the run in original order using sample-count-matched pipelines,
   and resolve into a reusable single-sample layer texture.
3. Composite that resolved layer over the authoritative target with premultiplied
   source-over blending, then continue with the next run.
4. CPU-coverage output is treated as single-sample content. It must not be sent through
   the multisample path a second time.

A run boundary is observable: the sequence `hard, AA, hard, AA` must remain four ordered
runs. Runs may be coalesced only when they are adjacent and have identical rendering
semantics. Never sort or globally group batches by primitive type.

## Translation contract

Translation carries rendering intent alongside each ordered batch through
`GpuBatchCoverage`. The intent distinguishes at least:

- `HardEdge`: geometry intended to retain pixel-center coverage;
- `CpuCoverage`: edge coverage already encoded in CPU-generated pixel/rectangle alpha;
- `GpuMultisample`: native GPU geometry whose edge coverage is produced by MSAA.

The distinction is not identical to the public `antialias` boolean. For example, an
antialiased line currently expands to CPU coverage rectangles, while eligible antialiased
path fills can become native GPU triangles when multisampling is available. Unsupported
stroke/path cases can also fall back to CPU coverage. Translation must classify the
*emitted representation*, not merely the source command name.

A command that emits multiple primitive batches must keep those batches adjacent and in
the same semantic run. The validator must continue proving that every rectangle,
triangle, texture and gradient range is contiguous, complete, non-overlapping and in
bounds. It must additionally reject malformed run metadata (empty runs, gaps, overlap,
or ranges outside the batch stream).

## GPU resources and pipelines

The implementation needs:

- sample-count-1 pipelines for hard-edge draws;
- sample-count-N pipelines for native AA draws, created only for sample counts supported
  by the target format (currently 4x, 2x, or 1x);
- a reusable multisample render attachment;
- a reusable single-sample resolve/layer texture with render-attachment and texture-binding
  usage;
- a composite pipeline and bind group that sample the resolved layer and blend it over the
  authoritative target;
- resize/device-recreation handling for both scratch resources and their bind groups.

The existing texture, gradient lookup and vertex resources should remain shared. Run
segmentation must not force per-run re-upload of immutable texture data or gradient LUTs.
All texture-cache entries referenced by the frame must remain resident until command
encoding/submission has consumed them, preserving the current cache-budget restoration
behavior on every error path.

## Alpha and ordering invariants

- Preserve the existing premultiplied-alpha convention at every render-target boundary.
- Clear the MSAA scratch layer to transparent, not to the frame clear color.
- Composite each resolved AA layer exactly once using source-over.
- Preserve the original order of every display-list command, including translucent
  interleavings across rectangles, triangles, textures and gradients.
- A `Clear` command resets the accumulated target and discards all prior runs.
- Do not use CPU readback to composite or resolve an AA run.

## Required regression coverage

Before enabling the new mode, add adapter-backed tests for:

1. hard-edge geometry before and after a GPU-MSAA run remains pixel-center crisp;
2. CPU-coverage geometry is not multisampled a second time;
3. translucent overlapping primitives inside one AA run match a CPU source-over layer
   reference within documented RGBA8 quantization tolerance;
4. translucent hard/AA/hard interleavings preserve exact run order;
5. textures and gradients interleaved with AA geometry retain their original ordering;
6. `Clear` between runs resets both color and run state;
7. 4x, 2x and 1x adapter fallback paths;
8. resize and device recreation rebuild all scratch resources;
9. an adapter without MSAA support retains the CPU-coverage fallback.

The existing mixed-AA hard-edge and translucent-order tests are prerequisites, not proof
that this feature is implemented.

## Rollout

Keep the public default on the current target-wide mode until the per-command path passes
the full GPU CI matrix and parity suite. Expose a distinct opt-in mode only after the
translation metadata, render-pass segmentation, compositing and fallback behavior are
complete. Do not silently change the semantics of the existing `Multisample` mode.
