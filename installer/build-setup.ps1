# Build the chained setup EXE: WinFsp 2.2 runtime, then the OrangeFS client.
param(
    [Parameter(Mandatory = $true)][string]$StageDir,
    [string]$OutDir = "dist",
    [string]$ProductVersion = "2.10.2",
    [string]$WinFspMsi = ""
)

$ErrorActionPreference = "Stop"
$expected = "36CE01F9EEDBBE6842B7FB4BEDC79D7D4F71983E8ACEB6877B46A07B331C7E19"
$OutDir = (Resolve-Path (New-Item -ItemType Directory -Force -Path $OutDir)).Path

if (-not $WinFspMsi) {
    $WinFspMsi = Join-Path $OutDir "winfsp-2.2.26323.msi"
    if (-not (Test-Path $WinFspMsi)) {
        Invoke-WebRequest -Uri "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi" -OutFile $WinFspMsi
    }
}
$hash = (Get-FileHash -Algorithm SHA256 -Path $WinFspMsi).Hash
if ($hash -ne $expected) { throw "WinFsp MSI hash $hash does not match $expected" }

& (Join-Path $PSScriptRoot "build-msi.ps1") -StageDir $StageDir -OutDir $OutDir -ProductVersion $ProductVersion -WinFspMsi $WinFspMsi
if ($LASTEXITCODE -ne 0) { throw "client MSI build failed" }

$candle = Get-Command candle.exe -ErrorAction SilentlyContinue
if (-not $candle) {
    $wix = "C:\tmp\ofs-setup\wix"
    if (Test-Path (Join-Path $wix "candle.exe")) { $env:PATH = "$wix;$env:PATH" }
}
$bundleObj = Join-Path $OutDir "orangefs-winfsp-bundle.wixobj"
$setup = Join-Path $OutDir "orangefs-client-winfsp-setup.exe"
& candle.exe -nologo -ext WixBalExtension `
    "-dProductVersion=$ProductVersion" `
    "-dWinFspMsi=$WinFspMsi" `
    "-dClientMsi=$(Join-Path $OutDir 'orangefs-client-winfsp-x64.msi')" `
    -out $bundleObj (Join-Path $PSScriptRoot "orangefs-winfsp-bundle.wxs")
if ($LASTEXITCODE -ne 0) { throw "bundle candle failed" }
& light.exe -nologo -ext WixBalExtension -out $setup $bundleObj
if ($LASTEXITCODE -ne 0) { throw "bundle light failed" }
Write-Host "wrote $setup"
