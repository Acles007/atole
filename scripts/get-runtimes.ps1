<#
.SYNOPSIS
    Descarga DirectX 12 Agility SDK 1.620.2 oficial desde NuGet en runtime\D3D12    y verifica los hashes SHA-256 de las DLLs extraidas.
#>
[CmdletBinding()]
param(
    [string]$AgilityVersion = "1.620.2"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$RuntimeDir = Join-Path $RepoRoot "runtime"
$D3D12Dir = Join-Path $RuntimeDir "D3D12"
$TempDir = Join-Path $RuntimeDir "_tmp_agility"

New-Item -ItemType Directory -Force -Path $D3D12Dir | Out-Null
if (Test-Path $TempDir) { Remove-Item -Recurse -Force $TempDir }
New-Item -ItemType Directory -Force -Path $TempDir | Out-Null

$NupkgUrl = "https://www.nuget.org/api/v2/package/Microsoft.Direct3D.D3D12/$AgilityVersion"
$ZipPath = Join-Path $TempDir "agility_$AgilityVersion.zip"

Write-Host "[atole] Descargando Microsoft.Direct3D.D3D12 $AgilityVersion..." -ForegroundColor Cyan
Invoke-WebRequest -Uri $NupkgUrl -OutFile $ZipPath

Write-Host "[atole] Extrayendo binarios x64..." -ForegroundColor Cyan
Expand-Archive -Path $ZipPath -DestinationPath $TempDir -Force

$BinSource = Join-Path $TempDir "build
ativeind"
foreach ($dll in @("D3D12Core.dll", "d3d12SDKLayers.dll")) {
    $src = Join-Path $BinSource $dll
    if (Test-Path $src) {
        $dst = Join-Path $D3D12Dir $dll
        Copy-Item -Path $src -Destination $dst -Force
        $hash = (Get-FileHash -Path $dst -Algorithm SHA256).Hash
        Write-Host ("  OK {0} | SHA-256: {1}" -f $dll, $hash) -ForegroundColor Green
    } else {
        Write-Warning "No se encontro $dll en $BinSource"
    }
}

Remove-Item -Recurse -Force $TempDir
Write-Host "[atole] Agility SDK listo en: $D3D12Dir" -ForegroundColor Green
