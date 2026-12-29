# Build the OrangeFS WinFsp client MSI with WiX 3.
# Usage:
#   installer\build-msi.ps1 -StageDir dist\orangefs-client-winfsp-x64 -OutDir dist
param(
    [Parameter(Mandatory = $true)][string]$StageDir,
    [string]$OutDir = "dist",
    [string]$ProductVersion = "2.11.0",
    [string]$WinFspMsi = ""
)
# WinFspMsi is copied beside the product MSI as the runtime prerequisite.

$ErrorActionPreference = "Stop"
$StageDir = (Resolve-Path $StageDir).Path
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path $OutDir).Path

$needed = @(
    "orangefs-client-winfsp.exe",
    "libcrypto-3-x64.dll",
    "libssl-3-x64.dll",
    "vcruntime140.dll",
    "vcruntime140_1.dll",
    "orangefs.cfg.sample",
    "windows-winfsp-client.md",
    "ofs-agent.exe",
    "ofs-panel.exe"
)
foreach ($n in $needed) {
    if (-not (Test-Path (Join-Path $StageDir $n))) {
        throw "stage dir is missing $n"
    }
}

if (-not $WinFspMsi) {
    $candidates = @(
        (Join-Path $OutDir "winfsp.msi"),
        "$env:TEMP\winfsp.msi"
    )
    foreach ($c in $candidates) {
        if (Test-Path $c) { $WinFspMsi = $c; break }
    }
}
if (-not $WinFspMsi -or -not (Test-Path $WinFspMsi)) {
    $url = "https://github.com/winfsp/winfsp/releases/download/v2.0/winfsp-2.0.23075.msi"
    $WinFspMsi = Join-Path $OutDir "winfsp.msi"
    Write-Host "downloading WinFsp MSI from $url"
    Invoke-WebRequest -Uri $url -OutFile $WinFspMsi
}
$WinFspMsi = (Resolve-Path $WinFspMsi).Path

$candle = Get-Command candle.exe -ErrorAction SilentlyContinue
$light = Get-Command light.exe -ErrorAction SilentlyContinue
if (-not $candle -or -not $light) {
    $wix = @(
        "${env:ProgramFiles(x86)}\WiX Toolset v3.14\bin",
        "${env:ProgramFiles(x86)}\WiX Toolset v3.11\bin",
        "$env:WIX\bin"
    ) | Where-Object { $_ -and (Test-Path (Join-Path $_ "candle.exe")) } | Select-Object -First 1
    if (-not $wix) { throw "WiX 3 candle.exe/light.exe not found" }
    $env:PATH = "$wix;$env:PATH"
}

$wixobj = Join-Path $OutDir "orangefs-winfsp.wixobj"
$msi = Join-Path $OutDir "orangefs-client-winfsp-x64.msi"
$wxs = Join-Path $PSScriptRoot "orangefs-winfsp.wxs"
$bundled = Join-Path $OutDir "winfsp.msi"
if ((Resolve-Path $WinFspMsi).Path -ne $bundled) {
    Copy-Item $WinFspMsi $bundled -Force
}

& candle.exe -nologo -arch x64 `
    "-dStageDir=$StageDir" `
    "-dProductVersion=$ProductVersion" `
    -out $wixobj $wxs
if ($LASTEXITCODE -ne 0) { throw "candle failed" }

& light.exe -nologo -out $msi $wixobj
if ($LASTEXITCODE -ne 0) { throw "light failed" }

Write-Host "wrote $msi"
Get-Item $msi | Select-Object FullName, Length
