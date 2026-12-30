#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Runs the isolated Windows live Ego Lite (ego-browser) matrix for WU-1.2.
.DESCRIPTION
    Executes the `crates/cua-browser` live integration tests (`--ignored --nocapture --test-threads=1`)
    strictly against newly generated random `rcua-<uuid>` TaskSpaces and `about:blank` synthetic DOM.
    Never touches pre-existing user TaskSpaces, profiles, browser cache, or global cleanup.
#>
[CmdletBinding()]
param(
    [string]$EvidenceDir = "evidence/wu-1.2/ego",
    [switch]$IncludeSdkAndFormA
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "../../..")
Push-Location $RepoRoot
try {
    $ResolvedEvidence = Join-Path $RepoRoot $EvidenceDir
    New-Item -ItemType Directory -Force -Path $ResolvedEvidence | Out-Null

    Write-Host "[live.ps1] Checking local ego-browser CLI version..."
    & ego-browser --version
    if ($LASTEXITCODE -ne 0) {
        throw "ego-browser --version failed with exit code $LASTEXITCODE"
    }

    $env:RCUA_EGO_EVIDENCE_DIR = $ResolvedEvidence
    Write-Host "[live.ps1] Running crates/cua-browser live matrix (--ignored --test-threads=1)..."
    & cargo test --manifest-path crates/cua-browser/Cargo.toml --test ego_live -- --ignored --nocapture --test-threads=1
    if ($LASTEXITCODE -ne 0) {
        throw "ego_live failed with exit code $LASTEXITCODE"
    }

    if ($IncludeSdkAndFormA) {
        Write-Host "[live.ps1] Running Form A isolation and MCP/SDK gates..."
        $metadata = & cargo metadata --locked --format-version 1 | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0) { throw 'Failed to resolve SDK' }
        $manifest = ($metadata.packages | Where-Object name -eq 'divekit-devices').manifest_path
        $sdk = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $manifest))
        & cargo test --manifest-path (Join-Path $sdk 'Cargo.toml') -p divekit-bridge --no-default-features --locked
        if ($LASTEXITCODE -ne 0) { throw "divekit-bridge tests failed" }

        & cargo test --locked --lib mcp
        if ($LASTEXITCODE -ne 0) { throw "mcp lib tests failed" }

        & cargo test --locked --test mcp_suite --test mcp_queue_stop
        if ($LASTEXITCODE -ne 0) { throw "mcp integration tests failed" }

        $env:CUA_REQUIRE_C_COMPILER = "1"
        & cargo test --manifest-path (Join-Path $sdk 'bindings/Cargo.toml') --locked --workspace
        if ($LASTEXITCODE -ne 0) { throw "sdk workspace tests failed" }
    }

    Write-Host "[live.ps1] Live Ego matrix completed cleanly. Evidence directory: $ResolvedEvidence"
}
finally {
    Pop-Location
}
