# GPU stroke parity matrix

This matrix tracks the remaining validation for the analytic capsule stroke path
tracked by [issue #10](https://github.com/Likounsee/GhostEngine/issues/10).

The CPU renderer remains the pixel reference. A GPU case is considered supported
only after it passes the same geometry and pixel assertions; otherwise translation
must keep the existing CPU fallback.

## Existing coverage recorded at commit `08f5971` and follow-up parity tests

- Adapter-backed 4x-MSAA CPU-reference tests now compare stable interior/exterior pixels for acute round joins and retraced opaque segments. A further test covers a transformed self-intersecting three-segment round stroke, asserts all three native capsule instances are selected, and compares stable pixels against CPU replay. These tests are added on the active branch; exact-head CI is pending.

- Straight, single-contour, collinear, round-capped strokes in target-wide MSAA mode.
- Translation and rectangular clipping for the supported capsule path.
- Opaque bent polylines and closed contours with round joins, bounded to 4,096 segments.
- Adapter-backed comparison of fully covered and empty pixels for an opaque bent
  round-join stroke.
- Translucent single-capsule interior/exterior parity.
- Unsupported translucent multi-instance strokes and non-round caps/joins remain
  on the CPU path.

## Remaining parity cases

| Case | Geometry / rendering condition | Required assertions | Expected route until proven |
|---|---|---|---|
| Acute join | Two segments meeting at a very small interior angle | No gap, spike, or excess coverage at the join; compare fully covered pixels and edge coverage separately | CPU fallback unless exact round-join semantics are preserved |
| Retraced segment | Consecutive segments overlap in reverse directions | No doubled alpha, dark seam, or missing pixels | CPU fallback for translucent or overlapping instances |
| Self-intersection | A transformed polyline crosses itself | Stable interior/exterior pixels compared against CPU replay; assert native instance count and opaque compositing | Native opaque round-join path covered by adapter-backed test; translucent overlaps remain CPU fallback |
| Transform | Translation, rotation, and non-uniform scale | Compare transformed bounds and pixel output; include fractional coordinates and stroke-width behavior | Translation/rotation have adapter-backed stable-pixel tests; non-uniform scale and fractional transforms remain open |
| Clip intersection | Capsule crosses each edge/corner of a rectangular clip | No fragments outside clip; preserve pixels inside | CPU fallback if clip coordinates cannot be represented exactly |
| Transparency | Multi-segment stroke with partial alpha and overlapping joins | Match CPU compositing; no per-instance overdraw | CPU fallback |
| Antialiasing | 4x MSAA at joins, caps, and shallow angles | Compare edge coverage within a documented tolerance; test 1x separately | CPU coverage at 1x; MSAA route only for proven cases |
| Degenerate input | Zero-length segments, repeated points, near-zero width, non-finite coordinates | No panic, invalid GPU data, or unexpected coverage | CPU fallback or no-op, matching CPU semantics |

## Test protocol

1. Build each case once as a display-list command and render it through both CPU
   and GPU backends with identical target dimensions, transforms, clip stack,
   blend mode, and clear color. Current acute, retraced, transformed and
   self-intersection tests compare stable interior/exterior pixels; edge coverage
   remains a separate parity gate.
2. Compare exact pixels in fully covered and fully empty regions. Compare edge
   pixels with an explicit tolerance appropriate to the MSAA mode; do not hide
   interior mismatches behind a whole-image average.
3. Include both opaque and translucent variants where overlap is possible.
4. Assert the selected route and `native_capsule_instances` count. A fallback
   case must not increment the native capsule counter.
5. Keep command ordering unchanged when native and fallback batches are mixed.
6. Run the GPU-enabled unit suite on Windows, Linux, and macOS CI. Record physical
   adapter validation separately from hosted CI; do not infer physical Metal or
   native-presentation coverage from a hosted compile/test result.

## Promotion rule

Promote a topology from CPU fallback only when its geometry, clipping, transforms,
compositing, antialiasing, and command-order tests pass. Keep the fallback for all
unproven combinations. WebGPU multisample counts are 1 or 4; 2x MSAA is not a
valid target for this backend.
