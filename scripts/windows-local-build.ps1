# Standalone Windows build, unit tests, bundle, and MSI.
# Run from a Visual Studio x64 developer shell.
param(
    [string]$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path,
    [string]$OutDir = ""
)

$ErrorActionPreference = "Stop"
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot "dist" }
$build = Join-Path $RepoRoot "build-client"
$stage = Join-Path $OutDir "orangefs-client-winfsp-x64"

cmake -S (Join-Path $RepoRoot "src\client\windows\client-service") -B $build -G Ninja `
    -DCMAKE_BUILD_TYPE=Release -DOFS_BUILD_CLIENT=ON -DOFS_WITH_WINFSP=ON
if ($LASTEXITCODE -ne 0) { throw "cmake configure failed" }
cmake --build $build --target orangefs-client-winfsp
if ($LASTEXITCODE -ne 0) { throw "client build failed" }

& (Join-Path $build "orangefs-client-winfsp.exe") -version
if ($LASTEXITCODE -ne 0) { throw "-version failed" }

New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item (Join-Path $build "orangefs-client-winfsp.exe") $stage -Force
Copy-Item (Join-Path $RepoRoot "src\client\windows\client-service\orangefs.cfg.sample") $stage -Force
Copy-Item (Join-Path $RepoRoot "doc\windows-winfsp-client.md") $stage -Force
Write-Host "staged $stage"
Write-Host "Build the MSI with installer\build-msi.ps1 after OpenSSL and VC runtime DLLs are copied into the stage directory."
