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

# Sequence check for the built MSI. Windows Installer fails an upgrade with
# error 2613 when RemoveExistingProducts is not between InstallValidate and
# InstallInitialize, immediately after InstallInitialize, or between
# InstallExecute (or InstallExecuteAgain) and InstallFinalize. light.exe runs
# ICE validation, but a build can still pass with this mistake, so check the
# tables directly.
function Read-MsiTable([string]$Path, [string]$Sql) {
    $installer = New-Object -ComObject WindowsInstaller.Installer
    $db = $installer.GetType().InvokeMember('OpenDatabase', 'InvokeMethod', $null, $installer, @($Path, 0))
    $view = $db.GetType().InvokeMember('OpenView', 'InvokeMethod', $null, $db, @($Sql))
    $view.GetType().InvokeMember('Execute', 'InvokeMethod', $null, $view, $null) | Out-Null
    $rows = @()
    while ($true) {
        $rec = $view.GetType().InvokeMember('Fetch', 'InvokeMethod', $null, $view, $null)
        if ($null -eq $rec) { break }
        $n = $rec.GetType().InvokeMember('FieldCount', 'GetProperty', $null, $rec, $null)
        $fields = @()
        for ($k = 1; $k -le $n; $k++) {
            $fields += $rec.GetType().InvokeMember('StringData', 'GetProperty', $null, $rec, @($k))
        }
        $rows += , $fields
    }
    return , $rows
}

$seq = @{}
foreach ($row in (Read-MsiTable $msi 'SELECT `Action`, `Sequence` FROM `InstallExecuteSequence`')) {
    $seq[$row[0]] = [int]$row[1]
}
$deferred = @{}
$customActions = @{}
$hasCustomActions = (Read-MsiTable $msi 'SELECT `Name` FROM `_Tables` WHERE `Name` = ''CustomAction''').Count -gt 0
$customRows = if ($hasCustomActions) { Read-MsiTable $msi 'SELECT `Action`, `Type` FROM `CustomAction`' } else { @() }
foreach ($row in $customRows) {
    $customActions[$row[0]] = $true
    # msidbCustomActionTypeInScript (0x400): deferred, rollback or commit action.
    if (([int]$row[1] -band 0x400) -ne 0) { $deferred[$row[0]] = $true }
}

if ($seq.ContainsKey('RemoveExistingProducts')) {
    $rep = $seq['RemoveExistingProducts']
    $iv = $seq['InstallValidate']
    $ii = $seq['InstallInitialize']
    $fin = $seq['InstallFinalize']
    $problems = @()

    if ($rep -gt $iv -and $rep -lt $ii) {
        $where = 'between InstallValidate and InstallInitialize'
    }
    elseif ($rep -gt $ii) {
        $between = @($seq.Keys | Where-Object { $seq[$_] -gt $ii -and $seq[$_] -lt $rep })
        $exec = @('InstallExecute', 'InstallExecuteAgain') | Where-Object { $seq.ContainsKey($_) -and $seq[$_] -lt $rep }
        if ($between.Count -eq 0) {
            $where = 'immediately after InstallInitialize'
        }
        elseif ($exec.Count -gt 0 -and $rep -lt $fin) {
            $where = 'between InstallExecute and InstallFinalize'
        }
        else {
            $problems += "RemoveExistingProducts ($rep) is after InstallInitialize ($ii) but not immediately after it: $($between -join ', ') in between (error 2613)"
        }
    }
    else {
        $problems += "RemoveExistingProducts ($rep) is sequenced before InstallValidate ($iv)"
    }

    # An immediate custom action before InstallInitialize must come after
    # CostFinalize so that directory properties such as INSTALLDIR resolve.
    $cost = $seq['CostFinalize']
    foreach ($a in $seq.Keys) {
        if ($seq[$a] -lt $ii -and -not $deferred.ContainsKey($a)) {
            $isCustom = $customActions.ContainsKey($a)
            if ($isCustom -and $seq[$a] -lt $cost) {
                $problems += "immediate custom action $a ($($seq[$a])) runs before CostFinalize ($cost)"
            }
        }
    }

    if ($problems.Count -gt 0) {
        $problems | ForEach-Object { Write-Host "MSI sequence check failed: $_" }
        throw "MSI sequence check failed for $msi"
    }
    Write-Host "MSI sequence check passed: RemoveExistingProducts $where"
}

Write-Host "wrote $msi"
Get-Item $msi | Select-Object FullName, Length
