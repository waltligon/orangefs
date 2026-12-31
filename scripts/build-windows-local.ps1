# Local Windows MSVC build of the WinFsp client, unit tests, bundle, and MSI.
# Reproduces the former .github/workflows/windows-msvc.yml steps without
# GitHub Actions. Run from any PowerShell; the script enters the VS x64
# developer environment itself.
#
# Prerequisites (same as the old workflow):
#   Visual Studio 2022 Build Tools (MSVC x64 + Windows SDK)
#   CMake, WinFsp SDK (Developer feature), OpenSSL 3 (vcpkg x64-windows),
#   win_flex/win_bison, Rust (cargo), WiX Toolset 3.14
#
# Usage:
#   powershell -File scripts\build-windows-local.ps1
param(
    [string]$RepoRoot = "",
    [string]$OpenSslRoot = "",
    [string]$WinFspRoot = "",
    [string]$VcpkgRoot = "C:\vcpkg",
    [switch]$SkipRust,
    [switch]$SkipMsi
)

$ErrorActionPreference = "Stop"
if (-not $RepoRoot) {
    $RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
}
$RepoRoot = (Resolve-Path $RepoRoot).Path
Set-Location $RepoRoot

function Fail([string]$msg) { throw $msg }

function Invoke-Native {
    param([Parameter(Mandatory = $true)][string]$File, [string[]]$ArgumentList)
    & $File @ArgumentList
    if ($LASTEXITCODE -ne 0) {
        Fail "$File exited $LASTEXITCODE"
    }
}

function Import-VsDevEnvironment {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    if (-not (Test-Path $vswhere)) { Fail "vswhere.exe not found; install Visual Studio Build Tools" }
    $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vs) { Fail "MSVC x64 tools not found" }
    $vcvars = Join-Path $vs "VC\Auxiliary\Build\vcvars64.bat"
    if (-not (Test-Path $vcvars)) { Fail "vcvars64.bat not found under $vs" }
    $tmp = Join-Path $env:TEMP "ofs-vcvars-env.txt"
    cmd.exe /c "`"$vcvars`" && set" | Out-File -FilePath $tmp -Encoding ascii
    Get-Content $tmp | ForEach-Object {
        $eq = $_.IndexOf("=")
        if ($eq -gt 0) {
            $name = $_.Substring(0, $eq)
            $val = $_.Substring($eq + 1)
            Set-Item -Path "Env:$name" -Value $val
        }
    }
    if (-not (Get-Command cl.exe -ErrorAction SilentlyContinue)) {
        Fail "cl.exe not on PATH after vcvars64"
    }
    Write-Host "MSVC environment: $vs"
}

function Find-OpenSslRoot {
    if ($OpenSslRoot -and (Test-Path (Join-Path $OpenSslRoot "include\openssl\opensslv.h"))) {
        return (Resolve-Path $OpenSslRoot).Path
    }
    $candidates = @(
        (Join-Path $RepoRoot "vcpkg-installed\x64-windows"),
        (Join-Path $VcpkgRoot "installed\x64-windows"),
        $env:OPENSSL_ROOT_DIR
    )
    foreach ($c in $candidates) {
        if ($c -and (Test-Path (Join-Path $c "include\openssl\opensslv.h"))) {
            return (Resolve-Path $c).Path
        }
    }
    Fail "OpenSSL 3 not found. Install with: vcpkg install openssl:x64-windows"
}

function Find-WinFspRoot {
    if ($WinFspRoot) { return $WinFspRoot }
    $root = Join-Path ${env:ProgramFiles(x86)} "WinFsp"
    if (-not (Test-Path (Join-Path $root "inc\winfsp\winfsp.h"))) {
        Fail "WinFsp SDK headers not found under $root (install WinFsp Developer feature)"
    }
    if (-not (Test-Path (Join-Path $root "lib\winfsp-x64.lib"))) {
        Fail "winfsp-x64.lib not found under $root"
    }
    return $root
}

function Find-FlexBison {
    $flex = Get-Command win_flex.exe -ErrorAction SilentlyContinue
    $bison = Get-Command win_bison.exe -ErrorAction SilentlyContinue
    if (-not $flex -or -not $bison) {
        $choco = $env:ChocolateyInstall
        if (-not $choco) { $choco = Join-Path $env:ProgramData "chocolatey" }
        if (-not $flex) {
            $hit = Get-ChildItem -Path $choco -Recurse -Filter win_flex.exe -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($hit) { $flex = $hit }
        }
        if (-not $bison) {
            $hit = Get-ChildItem -Path $choco -Recurse -Filter win_bison.exe -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($hit) { $bison = $hit }
        }
    }
    if (-not $flex -or -not $bison) { Fail "win_flex.exe / win_bison.exe not found (install winflexbison3)" }
    $flexPath = if ($flex.FullName) { $flex.FullName } else { $flex.Source }
    $bisonPath = if ($bison.FullName) { $bison.FullName } else { $bison.Source }
    return @{ Flex = $flexPath; Bison = $bisonPath }
}

function Find-WixBin {
    $candidates = @(
        "${env:ProgramFiles(x86)}\WiX Toolset v3.14\bin",
        "${env:ProgramFiles(x86)}\WiX Toolset v3.11\bin",
        $(if ($env:WIX) { Join-Path $env:WIX "bin" } else { $null })
    )
    foreach ($c in $candidates) {
        if ($c -and (Test-Path (Join-Path $c "candle.exe"))) { return $c }
    }
    Fail "WiX 3 candle.exe not found"
}

Import-VsDevEnvironment

$ossl = Find-OpenSslRoot
$env:OSSL_INC = Join-Path $ossl "include"
$env:OSSL_LIB = Join-Path $ossl "lib"
$env:PATH = "$(Join-Path $ossl 'bin');$env:PATH"
Write-Host "OpenSSL: $ossl"
Select-String -Path (Join-Path $ossl "include\openssl\opensslv.h") -Pattern "OPENSSL_VERSION_TEXT" | ForEach-Object { Write-Host $_.Line }

$winfsp = Find-WinFspRoot
$env:WINFSP_ROOT = $winfsp
$env:WINFSP_INC = Join-Path $winfsp "inc"
$env:WINFSP_LIB = Join-Path $winfsp "lib"
Write-Host "WinFsp: $winfsp"

$tools = Find-FlexBison
Write-Host "flex: $($tools.Flex)"
Write-Host "bison: $($tools.Bison)"

$buildMsvc = Join-Path $RepoRoot "build-msvc"
New-Item -ItemType Directory -Force -Path $buildMsvc | Out-Null

Write-Host "`n=== Compile-check crypto-agile, key ring, issuer policy, object encryption ==="
Push-Location $buildMsvc
foreach ($f in @("pint-crypto-agile", "pint-keyring", "pint-issuer-policy", "pint-crypto-enc")) {
    Invoke-Native cl.exe @(
        "/nologo", "/c", "/W3", "/DWIN32", "/D_CRT_SECURE_NO_WARNINGS", "/D_CRT_NONSTDC_NO_DEPRECATE",
        "/I$($env:OSSL_INC)", "/I$RepoRoot\src\common\security",
        "$RepoRoot\src\common\security\$f.c", "/Fo$f.obj"
    )
}

Write-Host "`n=== Build and run object-encryption unit tests ==="
Invoke-Native cl.exe @(
    "/nologo", "/W3", "/DWIN32", "/D_CRT_SECURE_NO_WARNINGS",
    "/I$($env:OSSL_INC)", "/I$RepoRoot\src\common\security",
    "$RepoRoot\test\security-regress\crypto-enc-test.c",
    "$RepoRoot\src\common\security\pint-crypto-enc.c",
    "/Fe:crypto-enc-test.exe", "/link", "/LIBPATH:$($env:OSSL_LIB)", "libcrypto.lib"
)
Invoke-Native ".\crypto-enc-test.exe" @()

Write-Host "`n=== Compile-check Windows client credential signing (cred.c) ==="
$inc = @(
    "/I$($env:OSSL_INC)",
    "/I$RepoRoot\include\windows", "/I$RepoRoot\windows\dokany\include",
    "/I$RepoRoot\src\common\misc", "/I$RepoRoot\src\common\gen-locks", "/I$RepoRoot\src\io\bmi",
    "/I$RepoRoot\src\io\trove", "/I$RepoRoot\src\common\gossip", "/I$RepoRoot\src\common\id-generator",
    "/I$RepoRoot\src\common\windows", "/I$RepoRoot\src\common\quicklist", "/I$RepoRoot\src\common\quickhash",
    "/I$RepoRoot\src\io\description", "/I$RepoRoot\src\proto", "/I$RepoRoot\src\io\dev", "/I$RepoRoot\src\io\job",
    "/I$RepoRoot\src\common\security", "/I$RepoRoot\include", "/I$RepoRoot",
    "/I$RepoRoot\src\client\windows\client-service"
)
Invoke-Native cl.exe (@(
    "/nologo", "/c", "/W3", "/DWIN32", "/D_CRT_SECURE_NO_WARNINGS", "/D_CRT_NONSTDC_NO_DEPRECATE"
) + $inc + @(
    "$RepoRoot\src\client\windows\client-service\cred.c", "/Focred.obj"
))
Pop-Location

Write-Host "`n=== Build and run WinFsp multi-mount unit tests (CMake, /W4 /WX) ==="
Invoke-Native cmake @(
    "-S", "src\client\windows\client-service", "-B", "build-winfsp", "-G", "NMake Makefiles",
    "-DCMAKE_BUILD_TYPE=Release", "-DOFS_WITH_WINFSP=ON", "-DWINFSP_ROOT=$winfsp"
)
Invoke-Native cmake @("--build", "build-winfsp")
Invoke-Native ctest @("--test-dir", "build-winfsp", "--output-on-failure")
Invoke-Native ".\build-winfsp\test-winfsp-unit.exe" @()

Write-Host "`n=== Compile-check WinFsp backend and client service (/W3 /WX) ==="
Push-Location $buildMsvc
$cs = "$RepoRoot\src\client\windows\client-service"
$winfspInc = @(
    "/I$($env:WINFSP_INC)", "/I$($env:OSSL_INC)",
    "/I$RepoRoot\include\windows",
    "/I$RepoRoot\src\common\misc", "/I$RepoRoot\src\common\gen-locks", "/I$RepoRoot\src\io\bmi",
    "/I$RepoRoot\src\io\trove", "/I$RepoRoot\src\common\gossip", "/I$RepoRoot\src\common\id-generator",
    "/I$RepoRoot\src\common\windows", "/I$RepoRoot\src\common\quicklist", "/I$RepoRoot\src\common\quickhash",
    "/I$RepoRoot\src\io\description", "/I$RepoRoot\src\proto", "/I$RepoRoot\src\io\dev", "/I$RepoRoot\src\io\job",
    "/I$RepoRoot\src\common\security", "/I$RepoRoot\include", "/I$RepoRoot", "/I$RepoRoot\src\client\enc",
    "/I$cs"
)
foreach ($f in @("winfsp-interface", "fs", "config", "service-main", "cred", "mount-config", "mount-table", "winfsp-util", "winfsp-enc")) {
    Invoke-Native cl.exe (@(
        "/nologo", "/c", "/W3", "/WX", "/DWIN32", "/DORANGEFS_WINFSP",
        "/D_CRT_SECURE_NO_WARNINGS", "/D_CRT_NONSTDC_NO_DEPRECATE"
    ) + $winfspInc + @(
        "$cs\$f.c", "/Fowinfsp-$f.obj"
    ))
}
Invoke-Native cl.exe @(
    "/nologo", "/c", "/W3", "/WX", "/DWIN32", "/D_CRT_SECURE_NO_WARNINGS", "/D_CRT_NONSTDC_NO_DEPRECATE",
    "/I$($env:OSSL_INC)", "/I$RepoRoot\include\windows",
    "/I$RepoRoot\src\common\misc", "/I$RepoRoot\src\common\gen-locks", "/I$RepoRoot\src\io\bmi",
    "/I$RepoRoot\src\io\trove", "/I$RepoRoot\src\common\gossip", "/I$RepoRoot\src\common\id-generator",
    "/I$RepoRoot\src\common\windows", "/I$RepoRoot\src\common\quicklist", "/I$RepoRoot\src\common\quickhash",
    "/I$RepoRoot\src\io\description", "/I$RepoRoot\src\proto", "/I$RepoRoot\src\io\dev", "/I$RepoRoot\src\io\job",
    "/I$RepoRoot\src\common\security", "/I$RepoRoot\include", "/I$RepoRoot",
    "/I$RepoRoot\src\client\enc", "/I$RepoRoot\src\client\sysint",
    "$RepoRoot\src\client\enc\ofs-enc-store.c", "/Foofs-enc-store.obj"
)

Write-Host "`n=== Link-check WinFsp imports against winfsp-x64.lib ==="
$imports = dumpbin /symbols winfsp-winfsp-interface.obj | Select-String "UNDEF" |
    ForEach-Object { ($_.Line -split "\|")[1].Trim().Split(" ")[0] } |
    Where-Object { $_ -match "^(__imp_)?Fsp" } | ForEach-Object { $_ -replace "^__imp_", "" } | Sort-Object -Unique
$exports = dumpbin /exports "$($env:WINFSP_LIB)\winfsp-x64.lib" | Out-String
$missing = @($imports | Where-Object { $exports -notmatch "\b$_\b" })
Write-Host "WinFsp entry points used by the backend: $($imports.Count)"
$imports | ForEach-Object { Write-Host "  $_" }
if ($imports.Count -eq 0) { Fail "no WinFsp imports found" }
if ($missing.Count -gt 0) { Fail "missing WinFsp exports: $($missing -join ', ')" }
Write-Host "all WinFsp imports resolve in winfsp-x64.lib"
Pop-Location

Write-Host "`n=== Build orangefs-client-winfsp.exe (Release x64) ==="
Invoke-Native cmake @(
    "-S", "src\client\windows\client-service", "-B", "build-client", "-G", "NMake Makefiles",
    "-DCMAKE_BUILD_TYPE=Release", "-DOFS_BUILD_CLIENT=ON", "-DOFS_WITH_WINFSP=ON",
    "-DWINFSP_ROOT=$winfsp",
    "-DOPENSSL_ROOT_DIR=$ossl",
    "-DFLEX_EXECUTABLE=$($tools.Flex)", "-DBISON_EXECUTABLE=$($tools.Bison)"
)
Invoke-Native cmake @("--build", "build-client")
Invoke-Native ctest @("--test-dir", "build-client", "--output-on-failure")

$dist = Join-Path $RepoRoot "dist"
$stage = Join-Path $dist "orangefs-client-winfsp-x64"
Write-Host "`n=== Bundle orangefs-client-winfsp-x64 ==="
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item "build-client\orangefs-client-winfsp.exe" $stage
Copy-Item "build-winfsp\test-winfsp-unit.exe" $stage
Copy-Item "build-msvc\crypto-enc-test.exe" $stage
$bin = Join-Path $ossl "bin"
$dlls = @(Get-ChildItem $bin -Filter "libcrypto-*-x64.dll") + @(Get-ChildItem $bin -Filter "libssl-*-x64.dll")
if ($dlls.Count -lt 2) { Fail "OpenSSL runtime DLLs not found in $bin" }
$dlls | ForEach-Object { Copy-Item $_.FullName $stage }
$crt = Get-ChildItem "$env:VCToolsRedistDir\x64" -Directory -Filter "Microsoft.VC*.CRT" | Select-Object -First 1
if (-not $crt) { Fail "VC++ runtime redist not found under $env:VCToolsRedistDir" }
Get-ChildItem $crt.FullName -Filter "vcruntime140*.dll" | ForEach-Object { Copy-Item $_.FullName $stage }
Copy-Item "src\client\windows\client-service\orangefs.cfg.sample" "$stage\orangefs.cfg.sample"
Copy-Item "doc\windows-winfsp-client.md" $stage
git rev-parse HEAD | Out-File -Encoding ascii "$stage\BUILD-COMMIT.txt"
Get-ChildItem $stage | Select-Object Name, Length | Format-Table -AutoSize

Write-Host "`n=== Smoke test bundle ==="
$exe = "$stage\orangefs-client-winfsp.exe"
$deps = dumpbin /nologo /dependents $exe | Out-String
Write-Host $deps
$parts = $deps -split "Image has the following delay load dependencies:"
if ($parts.Count -lt 2) { Fail "no delay load dependencies section" }
$direct = $parts[0]
$delay = ($parts[1] -split "Summary")[0]
if ($delay -notmatch "winfsp-x64\.dll") { Fail "winfsp-x64.dll is not delay loaded" }
if ($direct -match "winfsp-x64\.dll") { Fail "winfsp-x64.dll is a direct (non delay) import" }
foreach ($d in @("libcrypto-3-x64.dll", "libssl-3-x64.dll")) {
    if ($direct -notmatch [regex]::Escape($d)) { Fail "$d is not imported" }
    if (-not (Test-Path "$stage\$d")) { Fail "$d is not bundled" }
}
$mods = @($exe) + @(Get-ChildItem $stage -Filter "*.dll" | ForEach-Object { $_.FullName })
foreach ($m in $mods) {
    $d = dumpbin /nologo /dependents $m | Out-String
    $names = [regex]::Matches($d, "(?m)^\s+(\S+\.dll)\s*$") | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique
    foreach ($n in $names) {
        if ($n -match "^(api-ms-|ext-ms-)") { continue }
        if ($n -eq "winfsp-x64.dll") { continue }
        if ($n -match "^(vcruntime|msvcp|concrt)") {
            if (-not (Test-Path "$stage\$n")) { Fail "$(Split-Path $m -Leaf) needs $n, which is not bundled" }
            continue
        }
        if ((Test-Path "$env:WINDIR\System32\$n") -or (Test-Path "$stage\$n")) { continue }
        Fail "$(Split-Path $m -Leaf) imports $n, which is neither an OS DLL nor bundled"
    }
    Write-Host "$(Split-Path $m -Leaf): $($names -join ', ')"
}
Write-Host "dependency check ok"
$savedPath = $env:PATH
$env:PATH = ($env:PATH -split ";" | Where-Object { $_ -notmatch "vcpkg" }) -join ";"
Push-Location $stage
& .\orangefs-client-winfsp.exe -version
if ($LASTEXITCODE -ne 0) { Fail "-version exited $LASTEXITCODE" }
$env:ORANGEFS_CONFIG_FILE = "$stage\orangefs.cfg.sample"
& .\orangefs-client-winfsp.exe -check-config
if ($LASTEXITCODE -ne 0) { Fail "-check-config exited $LASTEXITCODE" }
$bad = Join-Path $env:TEMP "ofs-bad.cfg"
Set-Content -Path $bad -Value @("mount O:", "mount o:\")
$env:ORANGEFS_CONFIG_FILE = $bad
& .\orangefs-client-winfsp.exe -check-config
if ($LASTEXITCODE -eq 0) { Fail "-check-config accepted a duplicate mount" }
& .\test-winfsp-unit.exe
if ($LASTEXITCODE -ne 0) { Fail "bundled unit tests failed" }
& .\crypto-enc-test.exe
if ($LASTEXITCODE -ne 0) { Fail "bundled crypto-enc-test failed" }
Pop-Location
$env:PATH = $savedPath
Remove-Item Env:ORANGEFS_CONFIG_FILE -ErrorAction SilentlyContinue

if (-not $SkipRust) {
    Write-Host "`n=== Build ofs-agent and ofs-panel (Rust, MSVC) ==="
    $cargo = Get-Command cargo.exe -ErrorAction SilentlyContinue
    if (-not $cargo) {
        $cargoUser = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
        if (Test-Path $cargoUser) {
            $env:PATH = "$(Split-Path $cargoUser);$env:PATH"
        }
    }
    if (-not (Get-Command cargo.exe -ErrorAction SilentlyContinue)) { Fail "cargo.exe not found" }
    Push-Location (Join-Path $RepoRoot "client-autoconfig")
    Invoke-Native cargo @("build", "--release", "--locked", "-p", "ofs-agent", "-p", "ofs-panel")
    Copy-Item "target\release\ofs-agent.exe", "target\release\orangefs-client.exe", "target\release\ofs-panel.exe" $stage
    Get-ChildItem $stage -Filter "*.exe" | Select-Object Name, Length | Format-Table -AutoSize

    Write-Host "`n=== Agent Windows tests (pipe, files, managed config) ==="
    $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
    if ($isAdmin) { $env:OFS_EXPECT_ADMIN = "1" } else { Remove-Item Env:OFS_EXPECT_ADMIN -ErrorAction SilentlyContinue }
    cargo test --release --locked -p ofs-agent --test windows_pipe --test windows_files --test managed_config -- --test-threads=1 --nocapture
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "agent tests exited $LASTEXITCODE (old workflow used continue-on-error)"
        $script:AgentTestsFailed = $true
    }
    else {
        $script:AgentTestsFailed = $false
    }
    Pop-Location
}

if (-not $SkipMsi) {
    Write-Host "`n=== Build OrangeFS WinFsp MSI ==="
    $wix = Find-WixBin
    $env:PATH = "$wix;$env:PATH"
    $winfspMsi = Join-Path $dist "winfsp.msi"
    if (-not (Test-Path $winfspMsi)) {
        $url = "https://github.com/winfsp/winfsp/releases/download/v2.0/winfsp-2.0.23075.msi"
        Invoke-WebRequest -Uri $url -OutFile $winfspMsi
    }
    & (Join-Path $RepoRoot "installer\build-msi.ps1") -StageDir $stage -OutDir $dist -WinFspMsi $winfspMsi
    if ($LASTEXITCODE -ne 0) { Fail "MSI build failed" }
    $msi = Join-Path $dist "orangefs-client-winfsp-x64.msi"
    if (-not (Test-Path $msi)) { Fail "MSI was not produced" }
}

Write-Host "`n=== Package zip and SHA256SUMS ==="
$zip = Join-Path $dist "orangefs-client-winfsp-x64.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path $stage -DestinationPath $zip
$sums = Join-Path $dist "SHA256SUMS"
$lines = @()
Get-ChildItem $dist -File | Where-Object { $_.Name -ne "SHA256SUMS" } | Sort-Object Name | ForEach-Object {
    $hash = (Get-FileHash -Algorithm SHA256 $_.FullName).Hash.ToLowerInvariant()
    $lines += "$hash  $($_.Name)"
}
$lines | Set-Content -Path $sums -Encoding ascii
Get-Content $sums

if ($script:AgentTestsFailed) {
    Fail "agent Windows tests failed"
}

Write-Host "`nWindows local build complete."
Write-Host "  client: $stage\orangefs-client-winfsp.exe"
Write-Host "  zip:    $zip"
if (-not $SkipMsi) { Write-Host "  msi:    $(Join-Path $dist 'orangefs-client-winfsp-x64.msi')" }
Write-Host "  sums:   $sums"
