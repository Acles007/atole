<#
.SYNOPSIS
    Ejecuta pruebas locales controladas de ATOLE garantizando captura apagada
    en corridas cronometradas (regla de rendimiento estilo VODKA).
#>
[CmdletBinding()]
param(
    [ValidateSet("smoke", "bench", "visual")]
    [string]$Mode = "smoke"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $RepoRoot

try {
    Write-Host "[atole] 1/2 Ejecutando cargo test --workspace..." -ForegroundColor Cyan
    cargo test --workspace
    if ($LASTEXITCODE -ne 0) { throw "cargo test fallo" }

    if ($Mode -eq "bench") {
        $env:ATOLE_CAPTURE = "0"
    } elseif ($Mode -eq "visual") {
        $env:ATOLE_CAPTURE = "1"
    } else {
        $env:ATOLE_CAPTURE = "0"
    }

    Write-Host "[atole] 2/2 Ejecutando atole-cli (Mode=$Mode, ATOLE_CAPTURE=$env:ATOLE_CAPTURE)..." -ForegroundColor Cyan
    cargo run --quiet -p atole-cli
    if ($LASTEXITCODE -ne 0) { throw "atole-cli fallo" }
}
finally {
    Pop-Location
}
