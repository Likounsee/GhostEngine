# Windows validation

GhostEngine provides a single PowerShell runner for the local Windows V1 validation pass.

## Requirements

- Windows PowerShell 5.1 or PowerShell 7+
- Git available on `PATH`
- Rust installed with rustup
- The MSVC C++ build tools installed (Visual Studio Build Tools with the C++ workload)

## Run

From the repository root, on the `GhostEngine` branch:

```powershell
git checkout GhostEngine
git pull --ff-only origin GhostEngine
.\ghostengine\scripts\validate-windows.ps1
```

The script checks that the working tree is clean before updating the branch. It then runs formatting, the feature/test matrix, Clippy, rustdoc, package validation, and the headless/image/vector examples. It continues after a failed step so the full report is collected.

## Reports

The script writes two files under `%LOCALAPPDATA%\GhostEngine\Validation` (outside the repository, so the reports never make the Git working tree appear dirty):

- `windows-validation-<timestamp>.txt`: concise PASS/FAIL summary and tested commit SHA.
- `windows-validation-<timestamp>.log`: full command output, including warnings and errors.

Send the summary and relevant log sections when reporting results.

## Existing local changes

By default, the script refuses to pull if the Git working tree is dirty, to protect local work. To deliberately test the current checkout without updating it, run:

```powershell
.\ghostengine\scripts\validate-windows.ps1 -SkipGitUpdate
```

This does not discard or modify local changes; the report records the current commit SHA.
