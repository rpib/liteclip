# Builds LiteClip (Rust, GNU toolchain + WinLibs MinGW) and copies the exe next to this script.
$ErrorActionPreference = 'Continue'  # cargo writes progress to stderr
$mingw = Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages" -Directory -Filter 'BrechtSanders.WinLibs*' |
    ForEach-Object { Join-Path $_.FullName 'mingw64\bin' } | Where-Object { Test-Path "$_\as.exe" } | Select-Object -First 1
if (-not $mingw) { throw 'WinLibs MinGW not found: winget install BrechtSanders.WinLibs.POSIX.UCRT' }
$env:PATH = "$mingw;$env:USERPROFILE\.cargo\bin;$env:PATH"
# short target dir: avoids the 260-char path limit
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $env:LOCALAPPDATA 'liteclip-build' }
Push-Location $PSScriptRoot
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
    Copy-Item "$env:CARGO_TARGET_DIR\release\liteclip.exe" (Join-Path $PSScriptRoot 'LiteClip.exe') -Force
    Write-Host "Built: $(Join-Path $PSScriptRoot 'LiteClip.exe')"
} finally { Pop-Location }
