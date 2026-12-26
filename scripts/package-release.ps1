<#
.SYNOPSIS
    Packages a clean public release archive for ATOLE containing only
    compiled ATOLE binaries, HLSL shader replacements, docs, LICENSE,
    get-runtimes.ps1, and SHA256SUMS.txt.

    Refuses to package Agility SDK binaries (D3D12Core.dll, d3d12SDKLayers.dll),
    private configs (AGENTS.local.md), game assets, logs, dumps, or compiled
    shader binaries (.dxil/.cso).
#>
[CmdletBinding()]
param(
    [string]$Version = "v0.1.0-alpha.1",
    [string]$OutDir = "dist"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$ReleaseDir = Join-Path $RepoRoot "target\release"
$OutRoot = Join-Path $RepoRoot $OutDir
$PkgName = "atole-$Version-win64"
$StageDir = Join-Path $OutRoot $PkgName
$ZipPath = Join-Path $OutRoot "$PkgName.zip"

$ExePath = Join-Path $ReleaseDir "atole-cli.exe"
if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) {
    throw "Missing release binary: $ExePath. Run 'cargo build --release --workspace' first."
}

if (Test-Path -LiteralPath $StageDir) {
    Remove-Item -Recurse -Force -LiteralPath $StageDir
}
if (Test-Path -LiteralPath $ZipPath) {
    Remove-Item -Force -LiteralPath $ZipPath
}

New-Item -ItemType Directory -Force -Path $StageDir | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $StageDir "scripts") | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $StageDir "shaders\replace") | Out-Null

# 1. Copy compiled ATOLE binary only.
Copy-Item -LiteralPath $ExePath -Destination (Join-Path $StageDir "atole-cli.exe")

# 2. Copy root documentation and license.
foreach ($doc in @("README.md", "UPSTREAM.md", "LICENSE")) {
    $src = Join-Path $RepoRoot $doc
    if (-not (Test-Path -LiteralPath $src -PathType Leaf)) {
        throw "Required release file missing: $src"
    }
    Copy-Item -LiteralPath $src -Destination (Join-Path $StageDir $doc)
}

# 3. Copy runtime downloader helper (users fetch Agility SDK 1.620.2 separately).
Copy-Item -LiteralPath (Join-Path $RepoRoot "scripts\get-runtimes.ps1") -Destination (Join-Path $StageDir "scripts\get-runtimes.ps1")

# 4. Copy shaders/replace/ text sources and sidecars only (never .dxil/.cso).
$ShadersSrc = Join-Path $RepoRoot "shaders\replace"
$ShadersDst = Join-Path $StageDir "shaders\replace"
Get-ChildItem -LiteralPath $ShadersSrc -Recurse -File | ForEach-Object {
    if ($_.Extension -in @(".dxil", ".cso", ".dll", ".exe", ".pdb", ".dmp", ".log", ".bmp", ".png")) {
        throw "Forbidden binary file found in shaders/replace: $($_.FullName)"
    }
    $rel = $_.FullName.Substring($ShadersSrc.Length).TrimStart('\', '/')
    $dest = Join-Path $ShadersDst $rel
    $parent = Split-Path -Parent $dest
    if (-not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    Copy-Item -LiteralPath $_.FullName -Destination $dest
}

# 5. Automated hygiene gate: reject forbidden filenames/extensions and private paths.
$ForbiddenNames = @(
    "D3D12Core.dll",
    "d3d12SDKLayers.dll",
    "AGENTS.local.md",
    "opencode.jsonc",
    "dxcompiler.dll",
    "dxil.dll"
)
$ForbiddenExts = @(".dmp", ".log", ".bmp", ".dxil", ".cso", ".pdb", ".pak", ".rpf", ".xvd", ".xvc")

$PackagedFiles = Get-ChildItem -LiteralPath $StageDir -Recurse -File | Sort-Object FullName
foreach ($file in $PackagedFiles) {
    if ($ForbiddenNames -contains $file.Name) {
        throw "Hygiene violation: forbidden file packaged: $($file.Name)"
    }
    if ($ForbiddenExts -contains $file.Extension.ToLowerInvariant()) {
        throw "Hygiene violation: forbidden extension packaged: $($file.FullName)"
    }
    if ($file.Extension.ToLowerInvariant() -notin @(".exe")) {
        $text = Get-Content -Raw -LiteralPath $file.FullName -ErrorAction SilentlyContinue
        if ($text) {
            if ($text -match '(?i)[A-Z]:\\Users\\|AGENTS\.local\.md|opencode\.jsonc') {
                throw "Hygiene violation: private path or token detected in $($file.FullName)"
            }
        }
    }
}

# 6. Generate SHA256SUMS.txt inside the package for all packaged files.
$HashLines = New-Object System.Collections.Generic.List[string]
foreach ($file in $PackagedFiles) {
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file.FullName).Hash.ToLowerInvariant()
    $rel = $file.FullName.Substring($StageDir.Length).TrimStart('\', '/').Replace('\', '/')
    $HashLines.Add("$hash  $rel")
}
$SumsPath = Join-Path $StageDir "SHA256SUMS.txt"
[System.IO.File]::WriteAllLines($SumsPath, $HashLines)

# 7. Create zip archive and emit archive checksum.
Compress-Archive -Path "$StageDir\*" -DestinationPath $ZipPath -CompressionLevel Optimal
$ZipHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $ZipPath).Hash.ToLowerInvariant()
$ZipSizeMb = [Math]::Round((Get-Item -LiteralPath $ZipPath).Length / 1MB, 2)
$ArchiveSumsPath = Join-Path $OutRoot "$PkgName.sha256"
[System.IO.File]::WriteAllText($ArchiveSumsPath, "$ZipHash  $PkgName.zip`n")

Write-Host "[package-release] OK: $ZipPath ($ZipSizeMb MiB)" -ForegroundColor Green
Write-Host "[package-release] Files: $($PackagedFiles.Count) + SHA256SUMS.txt" -ForegroundColor Green
Write-Host "[package-release] Archive SHA-256: $ZipHash" -ForegroundColor Green
