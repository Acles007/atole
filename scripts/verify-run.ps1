<#
.SYNOPSIS
    Ejecuta pruebas locales controladas de ATOLE garantizando captura apagada
    en corridas cronometradas (regla de rendimiento estilo VODKA).
#>
[CmdletBinding()]
param(
    [ValidateSet("smoke", "bench", "visual")]
    [string]$Mode = "smoke",
    [string]$GameDir = $env:ATOLE_GAME_DIR
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $RepoRoot

try {
    if ([string]::IsNullOrWhiteSpace($GameDir)) {
        $localContext = Join-Path $RepoRoot "AGENTS.local.md"
        if (Test-Path -LiteralPath $localContext) {
            $line = Get-Content -LiteralPath $localContext |
                Where-Object { $_ -match 'Local test title dir:' } |
                Select-Object -First 1
            if ($line -and $line -match '`([^`]+)`') {
                $GameDir = $Matches[1]
            }
        }
    }
    if ([string]::IsNullOrWhiteSpace($GameDir)) {
        throw "No test title directory configured: pass -GameDir, set ATOLE_GAME_DIR, or define it in AGENTS.local.md"
    }
    if (-not (Test-Path -LiteralPath $GameDir -PathType Container)) {
        throw "Configured test title directory does not exist"
    }
    $env:ATOLE_GAME_DIR = $GameDir

    $agilityCore = Join-Path $RepoRoot "runtime\D3D12\D3D12Core.dll"
    $agilityLayers = Join-Path $RepoRoot "runtime\D3D12\d3d12SDKLayers.dll"
    if (-not (Test-Path -LiteralPath $agilityCore) -or -not (Test-Path -LiteralPath $agilityLayers)) {
        throw "Agility SDK 1.620.2 runtime missing from runtime\D3D12; run scripts/get-runtimes.ps1"
    }

    Write-Host "[atole] 1/2 Ejecutando cargo test --workspace..." -ForegroundColor Cyan
    cargo test --workspace
    if ($LASTEXITCODE -ne 0) { throw "cargo test fallo" }

    if ($Mode -eq "bench") {
        $env:ATOLE_CAPTURE = "0"
        $env:MESH_HYBRID_CAPTURE = "0"
    } elseif ($Mode -eq "visual") {
        $env:ATOLE_CAPTURE = "1"
    } else {
        $env:ATOLE_CAPTURE = "0"
        $env:MESH_HYBRID_CAPTURE = "0"
    }

    Write-Host "[atole] 2/2 Ejecutando atole-cli (Mode=$Mode, ATOLE_CAPTURE=$env:ATOLE_CAPTURE)..." -ForegroundColor Cyan
    if ($Mode -eq "smoke") {
        cargo run --quiet -p atole-cli -- --smoke --game-dir "$GameDir"
    } else {
        cargo run --quiet -p atole-cli -- --game-dir "$GameDir"
    }
    if ($LASTEXITCODE -ne 0) { throw "atole-cli fallo" }
}
finally {
    Pop-Location
}
