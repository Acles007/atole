[CmdletBinding()]
param(
    [switch]$AutoSync
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$LocalCfg = Join-Path $RepoRoot "AGENTS.local.md"
$UpstreamFile = Join-Path $RepoRoot "UPSTREAM.md"

if (-not (Test-Path $LocalCfg)) {
    Write-Warning "No existe AGENTS.local.md; omitiendo comparacion contra repos locales de mesh-hybrid."
    exit 0
}

$cfgText = Get-Content -Raw -Path $LocalCfg
$upstreamText = if (Test-Path $UpstreamFile) { Get-Content -Raw -Path $UpstreamFile } else { "" }


function Get-LocalPathFromCfg {
    param([string]$LabelPattern)

    $pattern = '(?im)' + $LabelPattern + '[^\r\n]*?`([^`]+)`'

    $m = [regex]::Match($cfgText, $pattern)

    if ($m.Success) {
        return $m.Groups[1].Value.Trim()
    }

    return $null
}


$targets = @(
    @{ Name = "mesh-hybrid-rs"; LocalPath = (Get-LocalPathFromCfg "Local mesh-hybrid-rs") }
    @{ Name = "mesh-hybrid";    LocalPath = (Get-LocalPathFromCfg "Local mesh-hybrid C\+\+") }
)

$outdated = $false
foreach ($t in $targets) {
    $name = $t.Name
    $src = $t.LocalPath
    $refDir = Join-Path $RepoRoot "refs\$name"

    if (-not $src -or -not (Test-Path (Join-Path $src ".git"))) {
        Write-Warning "[mesh-sync] Repo local no encontrado para $name (revisa AGENTS.local.md)."
        continue
    }

    $localHash  = (git -C $src rev-parse --short HEAD).Trim()
    $localTag   = (git -C $src describe --tags --always --dirty).Trim()
    $localSubj  = (git -C $src log -1 --format="%cs %s").Trim()
    $localDirty = (git -C $src status --porcelain)

    $refHash = if (Test-Path (Join-Path $refDir ".git")) {
        (git -C $refDir rev-parse --short HEAD).Trim()
    } else {
        "MISSING"
    }

    $inUpstream = $upstreamText.Contains($localHash)
    $status = if ($refHash -eq $localHash -and -not $localDirty) { "SYNCED" } else { "OUTDATED" }

    Write-Host ("`n[{0}] estado={1}" -f $name, $status) -ForegroundColor $(if ($status -eq "SYNCED") { "Green" } else { "Yellow" })
    Write-Host ("  local HEAD : {0} ({1}) -> {2}" -f $localHash, $localTag, $localSubj)
    Write-Host ("  refs/ HEAD : {0} | registrado en UPSTREAM.md: {1}" -f $refHash, $inUpstream)
    if ($localDirty) {
        Write-Host "  AVISO      : el repo local tiene cambios sin commitear (WIP en curso)." -ForegroundColor Magenta
    }

    if ($status -eq "OUTDATED") {
        $outdated = $true
        if ($AutoSync) {
            Write-Host "  -> Sincronizando refs/$name desde repo local..." -ForegroundColor Cyan
            if (-not (Test-Path (Join-Path $refDir ".git"))) {
                git clone $src $refDir
            } else {
                git -C $refDir remote set-url origin $src
                git -C $refDir fetch --tags origin
                git -C $refDir reset --hard FETCH_HEAD
            }
            $newRef = (git -C $refDir rev-parse --short HEAD).Trim()
            Write-Host ("  OK refs/{0} actualizado a {1}" -f $name, $newRef) -ForegroundColor Green
        }
    }
}

if ($outdated -and -not $AutoSync) {
    Write-Host "`n[mesh-sync] Hay versiones mas nuevas de mesh-hybrid. Ejecuta con -AutoSync para actualizar refs/." -ForegroundColor Yellow
}
