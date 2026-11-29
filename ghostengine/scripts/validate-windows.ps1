[CmdletBinding()]
param(
    [switch]$SkipGitUpdate
)

$ErrorActionPreference = "Continue"
$WorkspaceRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$RepositoryRoot = (Resolve-Path (Join-Path $WorkspaceRoot "..")).Path
$Timestamp = Get-Date -Format "yyyyMMdd-HHmmss"
$ReportDirectory = Join-Path ([Environment]::GetFolderPath("LocalApplicationData")) "GhostEngine\Validation"
$ReportPath = Join-Path $ReportDirectory "windows-validation-$Timestamp.txt"
$TranscriptPath = Join-Path $ReportDirectory "windows-validation-$Timestamp.log"
$Results = New-Object System.Collections.Generic.List[object]

New-Item -ItemType Directory -Force -Path $ReportDirectory | Out-Null
Start-Transcript -Path $TranscriptPath -Force | Out-Null

function Invoke-ValidationStep {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][scriptblock]$Action
    )

    Write-Host ""
    Write-Host ("=" * 78) -ForegroundColor DarkGray
    Write-Host "START: $Name" -ForegroundColor Cyan
    Write-Host ("=" * 78) -ForegroundColor DarkGray

    $script:LASTEXITCODE = 0
    $Succeeded = $false
    $ExitCode = 0

    try {
        Push-Location $WorkspaceRoot
        & $Action
        if ($null -ne $LASTEXITCODE) {
            $ExitCode = [int]$LASTEXITCODE
        }
        else {
            $ExitCode = 0
        }
        $Succeeded = ($ExitCode -eq 0)
    }
    catch {
        Write-Host "EXCEPTION: $_" -ForegroundColor Red
        $ExitCode = 1
        $Succeeded = $false
    }
    finally {
        Pop-Location
    }

    $Status = if ($Succeeded) { "PASS" } else { "FAIL" }
    $Color = if ($Succeeded) { "Green" } else { "Red" }
    Write-Host "RESULT: $Status (exit code: $ExitCode) - $Name" -ForegroundColor $Color

    $script:Results.Add([pscustomobject]@{
        Name = $Name
        Status = $Status
        ExitCode = $ExitCode
    }) | Out-Null
}

Write-Host "GhostEngine - Windows validation" -ForegroundColor Cyan
Write-Host "Workspace: $WorkspaceRoot"
Write-Host "Report:    $ReportPath"
Write-Host ""

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Host "ERREUR: cargo est introuvable. Installe Rust via rustup puis relance ce script." -ForegroundColor Red
    Stop-Transcript | Out-Null
    exit 2
}

if (-not $SkipGitUpdate) {
    $Branch = (& git -C $RepositoryRoot branch --show-current 2>&1 | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $Branch -ne "GhostEngine") {
        Write-Host "ERREUR: place-toi sur la branche GhostEngine avant de lancer ce script." -ForegroundColor Red
        Write-Host "Branche détectée: $Branch"
        Stop-Transcript | Out-Null
        exit 2
    }

    $GitStatus = & git -C $RepositoryRoot status --porcelain
    if ($LASTEXITCODE -ne 0) {
        Write-Host "ERREUR: impossible de vérifier l'état Git." -ForegroundColor Red
        Stop-Transcript | Out-Null
        exit 2
    }
    if ($GitStatus) {
        Write-Host "ERREUR: des modifications locales non commitées sont présentes." -ForegroundColor Red
        Write-Host "Le script ne fera pas de pull pour éviter d'écraser ton travail."
        Write-Host "Commit/stash tes changements ou relance avec -SkipGitUpdate si tu veux tester l'état local."
        Stop-Transcript | Out-Null
        exit 2
    }

    Invoke-ValidationStep "Mise à jour de la branche GhostEngine" {
        git -C $RepositoryRoot pull --ff-only origin GhostEngine
    }
}

Invoke-ValidationStep "Mise à jour de Rust stable" {
    rustup update stable
}

Invoke-ValidationStep "Installation des composants rustfmt et clippy" {
    rustup component add rustfmt clippy
}

Invoke-ValidationStep "Versions Rust et Cargo" {
    rustc --version
    if ($LASTEXITCODE -ne 0) { throw "rustc --version a échoué (code $LASTEXITCODE)." }
    cargo --version
}

Invoke-ValidationStep "SHA du commit testé" {
    git -C $RepositoryRoot rev-parse HEAD
}

Invoke-ValidationStep "Formatage rustfmt" {
    cargo fmt --all -- --check
}

Invoke-ValidationStep "Tests complets - toutes les fonctionnalités" {
    cargo test --workspace --all-targets --all-features
}

Invoke-ValidationStep "Tests sans fonctionnalités par défaut" {
    cargo test --workspace --all-targets --no-default-features
}

Invoke-ValidationStep "Tests SIMD uniquement" {
    cargo test --workspace --all-targets --no-default-features --features simd
}

Invoke-ValidationStep "Tests rendu parallèle uniquement" {
    cargo test --workspace --all-targets --no-default-features --features parallel-rendering
}

Invoke-ValidationStep "Tests entrées natives" {
    cargo test --workspace --all-targets --no-default-features --features native-input
}

Invoke-ValidationStep "Tests fenêtres natives" {
    cargo test --workspace --all-targets --no-default-features --features native-window
}

Invoke-ValidationStep "Clippy - toutes fonctionnalités et toutes cibles" {
    cargo clippy --workspace --all-targets --all-features -- -D warnings
}

Invoke-ValidationStep "Génération de la documentation Rust" {
    $PreviousRustdocFlags = $env:RUSTDOCFLAGS
    try {
        $env:RUSTDOCFLAGS = "-D warnings"
        cargo doc --workspace --all-features --no-deps
    }
    finally {
        if ($null -eq $PreviousRustdocFlags) {
            Remove-Item Env:RUSTDOCFLAGS -ErrorAction SilentlyContinue
        }
        else {
            $env:RUSTDOCFLAGS = $PreviousRustdocFlags
        }
    }
}

Invoke-ValidationStep "Vérification de la publication du crate" {
    cargo package -p ghostengine --locked
}

Invoke-ValidationStep "Exemple headless" {
    cargo run -p ghostengine --release --example headless_host_demo
}

Invoke-ValidationStep "Exemple première image" {
    cargo run -p ghostengine --release --example first_image -- target/ghostengine-first-image.ppm
}

Invoke-ValidationStep "Exemple chemins vectoriels" {
    cargo run -p ghostengine --release --example vector_path_showcase -- target/ghostengine-vector-showcase.ppm
}

Invoke-ValidationStep "Exemple pipeline de décodage d'image" {
    cargo run --manifest-path Cargo.toml --release --features image-decoding --example image_pipeline_demo -- crates/ghostengine/tests/fixtures/image-pipeline-input.ppm target/ghostengine-image-pipeline.ppm
}

$Passed = @($Results | Where-Object { $_.Status -eq "PASS" }).Count
$Failed = @($Results | Where-Object { $_.Status -eq "FAIL" }).Count

$Summary = @()
$Summary += "GhostEngine - Windows validation report"
$Summary += "Date: $(Get-Date -Format o)"
$Summary += "Repository: $RepositoryRoot"
$Summary += "Workspace: $WorkspaceRoot"
$Summary += "Commit: $((& git -C $RepositoryRoot rev-parse HEAD 2>&1 | Out-String).Trim())"
$Summary += ""
$Summary += "Passed: $Passed"
$Summary += "Failed: $Failed"
$Summary += ""
$Summary += "Detailed results:"
foreach ($Result in $Results) {
    $Summary += ("[{0}] (exit {1}) {2}" -f $Result.Status, $Result.ExitCode, $Result.Name)
}
$Summary | Set-Content -Path $ReportPath -Encoding UTF8

Write-Host ""
Write-Host ("=" * 78) -ForegroundColor DarkGray
Write-Host "WINDOWS VALIDATION FINISHED" -ForegroundColor Cyan
Write-Host "Passed: $Passed" -ForegroundColor Green
if ($Failed -gt 0) {
    Write-Host "Failed: $Failed" -ForegroundColor Red
}
else {
    Write-Host "Failed: 0" -ForegroundColor Green
}
Write-Host "Summary:    $ReportPath"
Write-Host "Full log:   $TranscriptPath"
Write-Host ("=" * 78) -ForegroundColor DarkGray

Stop-Transcript | Out-Null
if ($Failed -gt 0) {
    exit 1
}
exit 0
