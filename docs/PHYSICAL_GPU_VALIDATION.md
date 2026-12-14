# Physical GPU validation

This document separates adapter-backed CI from physical-device evidence. Hosted runners and software adapters are useful regression checks, but they do not establish D3D12 or Metal behavior on desktop hardware.

## 4x MSAA on Windows / D3D12

Run from the repository root in a Windows terminal with the Rust toolchain installed:

```powershell
cargo test --manifest-path ghostengine/Cargo.toml -p ghostengine --features gpu-wgpu physical_backend_4x_msaa_validation -- --ignored --nocapture
```

The test creates a WGPU instance restricted to D3D12, rejects software adapters, prints adapter/driver metadata, checks RGBA8 4x+resolve capability, forces a 4x render target, then renders an ordered fixture containing translucent hard-edge fills, a clipped antialiased fill, a clipped antialiased stroke and a post-clip hard-edge draw. It checks ordered batch routing and compares fully covered pixels with the CPU reference.

The test is intentionally ignored in normal CI and does not change production sample-count selection. A passing run is evidence for only the exact adapter, driver, OS and commit printed in the log. It does not validate Metal.

## 4x MSAA on macOS / Metal

Run the same command on a physical Mac. The test creates a WGPU instance restricted to Metal and applies the same assertions. A hosted macOS CI runner is not a substitute for this physical run.

## Required report

Keep the complete command output and record:

- GhostEngine commit SHA.
- OS version and architecture.
- Adapter name, vendor/device IDs, device type and driver information.
- WGPU backend (must be `Dx12` on Windows or `Metal` on macOS).
- Whether 4x and resolve are advertised.
- Test result and any WGPU validation errors.

A failed capability check means 4x is unsupported on that adapter; it is not permission to enable 4x globally. Production selection deliberately remains 4x-or-1x until both backend-specific physical validation and the wider pixel/performance matrix are complete.


## Recorded physical result — Windows / D3D12

At commit `a3b2be11c260649aa905e5711dd079453e941cfa`, the maintainer ran the 4x MSAA validation test on an AMD Radeon 780M Graphics integrated GPU using the D3D12 backend (driver `32.0.32029.2010`). The test passed: `physical_backend_4x_msaa_validation ... ok`, with one native MSAA batch, zero CPU-coverage batches, and exact parity at the previously failing hard-edge baseline pixel. This record confirms the tested adapter/driver/commit only; the OS build, system architecture, and physical Metal behavior were not included in the supplied report.
