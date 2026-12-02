# GhostEngine 2D V1.2 — desktop validation record

This record is intentionally separate from CI. A successful compile or headless test does not prove that a native desktop window behaves correctly on a physical machine.

## User-reported physical validation — Windows

- Result: **PASS** — the maintainer reports that the GhostEngine 2D tests were run on their Windows PC and that everything worked.
- Test machine, Windows version, display resolution/DPI, Rust toolchain and exact tested commit: not recorded in the report supplied for this release.
- Detailed per-check logs: not supplied; this record preserves the maintainer's overall pass report without inventing machine details.

## User-reported physical validation — Linux

- Result: **PASS** — the maintainer reports that the GhostEngine 2D tests were run on their Linux PC and that everything worked.
- Test machine, distribution/kernel version, desktop session/compositor, display resolution/DPI, Rust toolchain and exact tested commit: not recorded in the report supplied for this release.
- Detailed per-check logs: not supplied; this record preserves the maintainer's overall pass report without inventing machine details.

## Validation scope

The maintainer confirms that the physical tests on both PCs completed successfully, with no errors reported. The report covers the 2D candidate as tested by the maintainer; the individual checks below have not been independently itemized in this record.

| Check | Windows PC | Linux PC |
|---|---|---|
| Native window opens and presents frames | PASS — user-reported | PASS — user-reported |
| Rendering and redraw/animation | PASS — user-reported | PASS — user-reported |
| Window interaction and lifecycle | PASS — user-reported | PASS — user-reported |
| Input and desktop interaction | PASS — user-reported | PASS — user-reported |
| No blocking errors or crashes during the reported tests | PASS — user-reported | PASS — user-reported |

## Platform coverage boundary

- Windows: physical validation reported successful.
- Linux: physical validation reported successful.
- macOS: no physical Mac is available to the maintainer. Hosted macOS CI remains part of the V1 automated matrix. Physical macOS runtime behavior is unverified and is not claimed; obtaining a Mac is not a blocker for this V1 candidate.

Do not interpret the missing hardware metadata as a test failure; it is a documentation limitation. Before making detailed hardware-specific performance claims, record the exact machine, OS version, display scale, toolchain, commit and benchmark output.
