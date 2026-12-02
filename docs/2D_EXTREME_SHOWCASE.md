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

## Live CPU profiler

The showcase starts a source-aware CPU profiler automatically. While the window is open, the PowerShell terminal prints a live list of the most expensive instrumented scopes approximately once per second. Close the window normally to print and save the complete report as `ghostengine-profile-<timestamp>.txt` in the current working directory.

Each report entry includes:

- Cumulative time, call count, average time per call and maximum time for one call
- Operation name (for example `stage.particles`, `rasterizer::draw_line_aa`, `path::fill_path_non_zero_aa`, `stroke::stroke_path_aa`, `texture::draw_texture_clipped`, or `native_window::present`)
- Source file, line number and Rust module path
- The exact command used to launch the process

The profiler measures both complete showcase stages and selected engine entry points. Scope timings are **inclusive**: a stage contains the time spent in its nested engine calls, so do not add stage and engine totals together. Use the most specific entries to locate a hot function, and the stage entries to understand which part of the scene triggers it.

Profiling is enabled by default for this showcase. Add `--no-profile` to disable collection and live output when measuring uninstrumented frame rate:

```powershell
cargo run --release -p ghostengine --features native-window --example ghostengine_2d_extreme_showcase -- --preset extreme --size 1920x1080 --no-profile
```

The profiler is opt-in at the library level: normal GhostEngine applications incur no scope-timing cost unless they start a profiling session. Instrumentation itself adds some overhead while active, so compare performance with `--no-profile` after using the report to identify hotspots.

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
