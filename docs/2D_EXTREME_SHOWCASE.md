# GhostEngine 2D Extreme Showcase

The showcase is a live native desktop application, not an exported screenshot. It exercises the CPU renderer continuously in a visible window and is intended as a final 2D V1 stress scene before GPU work begins.

## Run

From the repository workspace root:

\`\`\`bash
cargo run --release -p ghostengine --example ghostengine_2d_extreme_showcase --features native-window
\`\`\`

The default launch uses the `extreme` preset. Choose a lower load profile or a different resolution when needed:

\`\`\`bash
cargo run --release -p ghostengine --example ghostengine_2d_extreme_showcase --features native-window -- --preset normal
cargo run --release -p ghostengine --example ghostengine_2d_extreme_showcase --features native-window -- --preset high --size 1920x1080
cargo run --release -p ghostengine --example ghostengine_2d_extreme_showcase --features native-window -- --preset extreme --size 2560x1440
cargo run --release -p ghostengine --example ghostengine_2d_extreme_showcase --features native-window -- --preset extreme --size 3840x2160
\`\`\`

The window can be closed normally. If no supported system TTF font is found, the animated scene still runs; only text telemetry is omitted.

## Workload

| Subsystem | Stress applied |
| --- | --- |
| Framebuffer / fills | Full-window gradient background and repeated frame clears |
| Antialiasing | Hundreds to thousands of subpixel-positioned circles and lines |
| Vector paths | Animated cubic Bézier ribbons, fills and round-joined strokes |
| Arc rasterization | Multiple rotating, partial concentric arcs |
| Alpha composition | Translucent glow layers, trails, particles and UI panels |
| Animation | Independent orbital frequencies, pulse phases and moving geometry |
| Text | Live telemetry and frame counters when a system font is available |
| Textures / display lists | Procedural RGBA sprite, bilinear sampling and retained display-list replay |
| Window host | Native window surface, redraw scheduling and real-time frame loop |

Preset workloads:

| Preset | Particles | Bézier ribbons | Orbiting beacons | Star points |
| --- | ---: | ---: | ---: | ---: |
| Normal | 420 | 5 | 36 | 420 |
| High | 1,400 | 11 | 96 | 1,200 |
| Extreme | 3,200 | 18 | 180 | 2,400 |

The values are per frame. The scene intentionally combines many small primitives with more expensive path, texture, display-list and full-frame operations so it can expose both draw-call overhead and rasterization/compositing costs.

## Reading the telemetry

- **FPS** is derived from a rolling window of recent frame intervals.
- **FRAME** is the rolling average frame interval in milliseconds, including time between callbacks.
- **RENDER** is the time spent drawing the scene up to the telemetry panel.
- **PARTICLES** is the configured particle count for the selected preset.

These are live diagnostic numbers, not a standardized benchmark score. Compare runs only with the same build mode, preset, resolution, machine power profile and window conditions. Close other GPU/CPU-heavy applications and allow the machine to reach a stable temperature before recording results.

For reproducible operation-level measurements, keep using the existing \`cpu_raster_bench\` example. The live showcase complements that benchmark; it does not replace it.

## Suggested validation sequence

1. Run \`normal\` at 1280x720 to check basic window creation and visual output.
2. Run \`high\` at 1920x1080 for a realistic sustained workload.
3. Run \`extreme\` at 1920x1080 and 2560x1440 to stress CPU rasterization and memory bandwidth.
4. Run \`extreme\` at 3840x2160 only if the machine has enough memory and can tolerate very low frame rates.
5. Watch for visual corruption, flicker, unbounded memory growth, crashes, or a failure to close cleanly.
6. Record the machine, build mode, preset, resolution, average frame time and observed stability when comparing later CPU and GPU backends.

A low FPS result in Extreme mode is not automatically a defect: this preset is deliberately a worst-case load. Crashes, incorrect pixels, runaway memory use, or a renderer that stops making progress are defects worth investigating.
