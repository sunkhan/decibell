<#
.SYNOPSIS
    Builds org.decibell.dota2-tooltips for wasm32-unknown-unknown and packages
    dist\org.decibell.dota2-tooltips.dcplugin with plugin.toml and plugin.wasm
    at the archive root.
#>
param(
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

$pluginDir = $PSScriptRoot
Push-Location $pluginDir
try {
    if (-not $SkipBuild) {
        cargo build --target wasm32-unknown-unknown --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    }

    $manifestPath = Join-Path $pluginDir "plugin.toml"
    $wasmSource = Join-Path $pluginDir "target\wasm32-unknown-unknown\release\dota2_tooltips.wasm"
    if (-not (Test-Path $manifestPath)) {
        throw "Missing manifest: $manifestPath"
    }
    if (-not (Test-Path $wasmSource)) {
        throw "Missing built WASM: $wasmSource"
    }

    $distDir = Join-Path $pluginDir "dist"
    New-Item -ItemType Directory -Path $distDir -Force | Out-Null

    $stageDir = Join-Path ([System.IO.Path]::GetTempPath()) ("decibell-dota2-pkg-" + [System.Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
    try {
        Copy-Item -Path $manifestPath -Destination (Join-Path $stageDir "plugin.toml") -Force
        Copy-Item -Path $wasmSource -Destination (Join-Path $stageDir "plugin.wasm") -Force

        $archivePath = Join-Path $distDir "org.decibell.dota2-tooltips.dcplugin"
        if (Test-Path $archivePath) {
            Remove-Item -Path $archivePath -Force
        }

        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [System.IO.Compression.ZipFile]::CreateFromDirectory($stageDir, $archivePath)

        $sizeBytes = (Get-Item $archivePath).Length
        Write-Host "Packaged $archivePath ($sizeBytes bytes)"
    }
    finally {
        if (Test-Path $stageDir) {
            Remove-Item -Path $stageDir -Recurse -Force
        }
    }
}
finally {
    Pop-Location
}
