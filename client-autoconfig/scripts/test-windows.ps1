# Windows build and unit tests. Live WinFsp mounts are not run here.
$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")
cargo test --workspace --exclude ofs-panel
cargo build -p ofs-panel
Write-Host "Windows unit tests and panel build finished. Named-pipe service registration still needs the installer wiring in docs/INTEGRATION.md."
