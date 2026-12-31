# Remaining Windows checks for a LAN run.
# Secrets stay outside the repo. Copy client-secrets from start-test-servers.sh.
#
#   powershell -File scripts\windows-live\run-remaining-checks.ps1 `
#     -ClientExe C:\OrangeFS\orangefs-client-winfsp.exe `
#     -SecretRoot C:\ofs-live\client-secrets `
#     -PkiDir C:\ofs-live\client-secrets\pki `
#     -ServerHost 192.168.1.10
param(
    [string]$ClientExe = ".\orangefs-client-winfsp.exe",
    [string]$SecretRoot = "C:\ofs-live\client-secrets",
    [string]$PkiDir = "C:\ofs-live\client-secrets\pki",
    [string]$ServerHost = "127.0.0.1",
    [string]$WorkDir = "C:\ofs-live\remaining",
    [switch]$IncludeService
)

$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null
$noneUri = "tcp://${ServerHost}:3335/orangefs"
$keyUri = "tcp://${ServerHost}:3336/orangefs"
$pkiUri = "tcp://${ServerHost}:3337/orangefs"
$key = Join-Path $SecretRoot "key\alg\ed25519.pem"
$ring = Join-Path $SecretRoot "enc\kek.ring"
$pass = 0
$fail = 0
function Record([string]$name, [bool]$ok, [string]$detail = "") {
    if ($ok) { $script:pass++; Write-Host "PASS`t$name" }
    else { $script:fail++; Write-Host "FAIL`t$name`t$detail" }
}

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class OfsProc {
  [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
  public static extern bool CreateProcess(string app, string cmd, IntPtr pa, IntPtr ta, bool inherit, uint flags, IntPtr env, string dir, ref STARTUPINFO si, out PROCESS_INFORMATION pi);
  [DllImport("kernel32.dll", SetLastError=true)]
  public static extern bool GenerateConsoleCtrlEvent(uint ev, uint group);
  [DllImport("kernel32.dll", SetLastError=true)]
  public static extern bool AttachConsole(uint pid);
  [DllImport("kernel32.dll", SetLastError=true)]
  public static extern bool FreeConsole();
  [DllImport("kernel32.dll")]
  public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
  public struct STARTUPINFO { public int cb; public string reserved; public string desktop; public string title; public int x,y,xSize,ySize,xCountChars,yCountChars,fill,flags; public short show, reserved2; public IntPtr reserved3, stdin, stdout, stderr; }
  [StructLayout(LayoutKind.Sequential)]
  public struct PROCESS_INFORMATION { public IntPtr process, thread; public int pid, tid; }
}
"@

function Start-ClientGroup([string]$cfg) {
    Get-Process orangefs-client-winfsp -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Seconds 1
    $env:ORANGEFS_CONFIG_FILE = $cfg
    $exe = (Resolve-Path $ClientExe).Path
    $si = New-Object OfsProc+STARTUPINFO
    $si.cb = [Runtime.InteropServices.Marshal]::SizeOf($si)
    $pi = New-Object OfsProc+PROCESS_INFORMATION
    $ok = [OfsProc]::CreateProcess($exe, "`"$exe`"", [IntPtr]::Zero, [IntPtr]::Zero, $false, 0x00000210, [IntPtr]::Zero, (Split-Path $exe), [ref]$si, [ref]$pi)
    if (-not $ok) { throw "CreateProcess failed" }
    Start-Sleep -Seconds 8
    return $pi.pid
}

function Stop-ClientGroup([int]$processId) {
    [OfsProc]::FreeConsole() | Out-Null
    if (-not [OfsProc]::AttachConsole([uint32]$processId)) { return $false }
    [OfsProc]::SetConsoleCtrlHandler([IntPtr]::Zero, $true) | Out-Null
    [OfsProc]::GenerateConsoleCtrlEvent(1, [uint32]$processId) | Out-Null
    $deadline = (Get-Date).AddSeconds(20)
    while ((Get-Date) -lt $deadline) {
        if (-not (Get-Process -Id $processId -ErrorAction SilentlyContinue)) {
            [OfsProc]::FreeConsole() | Out-Null
            return $true
        }
        Start-Sleep -Milliseconds 200
    }
    [OfsProc]::FreeConsole() | Out-Null
    return $false
}

$modes = @(
    @{ Name = "none"; Drive = "O:"; Body = "mount O: $noneUri`nuser-mode list`nuser $env:USERNAME 0:0`nuser SYSTEM 0:0`nsecurity-mode none`nkek-ring $ring" },
    @{ Name = "key"; Drive = "P:"; Body = "mount P: $keyUri`nuser-mode list`nuser $env:USERNAME 0:0`nuser SYSTEM 0:0`nsecurity-mode key`nkey-file $key`nsigning-alg ed25519`nsecurity-timeout 3600`nkek-ring $ring" },
    @{ Name = "pki"; Drive = "Q:"; Body = "mount Q: $pkiUri`nuser-mode server`nsecurity-mode pki`nca-file $PkiDir\ca.pem`ncert-dir-prefix $PkiDir\%USERNAME%.pem`nkey-file $PkiDir\%USERNAME%.key`nkek-ring $ring" }
)

foreach ($mode in $modes) {
    $cfg = Join-Path $WorkDir "cycle-$($mode.Name).cfg"
    Set-Content -Path $cfg -Value $mode.Body -Encoding ASCII
    for ($i = 1; $i -le 3; $i++) {
        $before = Get-Date
        $processId = Start-ClientGroup $cfg
        $path = "$($mode.Drive)\cycle-$($mode.Name)-$i.txt"
        $io = $false
        try {
            [IO.File]::WriteAllText($path, "cycle-$i")
            1..20 | ForEach-Object { if ([IO.File]::ReadAllText($path) -ne "cycle-$i") { throw "mismatch" } }
            $io = $true
        } catch { $io = $false }
        $stopped = Stop-ClientGroup $processId
        $crash = @(Get-WinEvent -FilterHashtable @{LogName='Application'; Id=1000; StartTime=$before} -ErrorAction SilentlyContinue |
            Where-Object { $_.Message -match 'orangefs-client-winfsp' })
        Record "console stop $($mode.Name) cycle $i" ($io -and $stopped -and $crash.Count -eq 0) "io=$io stopped=$stopped crashes=$($crash.Count)"
    }
}

if ($IncludeService) {
    foreach ($mode in $modes) {
        for ($i = 1; $i -le 3; $i++) {
            if ((Get-Service "OrangeFS Client").Status -ne "Stopped") { Stop-Service "OrangeFS Client" -Force }
            Start-Sleep -Seconds 2
            if (Test-Path "C:\OrangeFS\svc-mount") { Remove-Item "C:\OrangeFS\svc-mount" -Recurse -Force -ErrorAction SilentlyContinue }
            New-Item -ItemType Directory -Force -Path "C:\OrangeFS\svc-mount" | Out-Null
            $body = $mode.Body -replace "mount [OPQ]:", "mount C:\OrangeFS\svc-mount"
            Set-Content "C:\Program Files\OrangeFS\orangefs.cfg" $body -Encoding ASCII
            $before = Get-Date
            Start-Service "OrangeFS Client"
            Start-Sleep -Seconds 8
            $io = $false
            try {
                [IO.File]::WriteAllText("C:\OrangeFS\svc-mount\svc.txt", "svc")
                $io = ([IO.File]::ReadAllText("C:\OrangeFS\svc-mount\svc.txt") -eq "svc")
            } catch { $io = $false }
            Stop-Service "OrangeFS Client" -Force
            Start-Sleep -Seconds 3
            $crash = @(Get-WinEvent -FilterHashtable @{LogName='Application'; Id=1000; StartTime=$before} -ErrorAction SilentlyContinue |
                Where-Object { $_.Message -match 'orangefs-client-winfsp' })
            $stopped = ((Get-Service "OrangeFS Client").Status -eq "Stopped") -and -not (Get-Process orangefs-client-winfsp -ErrorAction SilentlyContinue)
            Record "service stop $($mode.Name) cycle $i" ($io -and $stopped -and $crash.Count -eq 0) "io=$io stopped=$stopped crashes=$($crash.Count)"
        }
    }
}

& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "run-enc-checks.ps1") `
    -Root "O:\mixed" -Manifest (Join-Path $WorkDir "manifest-none.txt") `
    -KekFile (Join-Path $SecretRoot "enc\kek.id")
Record "enc checks none" ($LASTEXITCODE -eq 0) "exit=$LASTEXITCODE"

& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "run-final-matrix.ps1") `
    -ClientExe $ClientExe -SecretRoot $SecretRoot -WorkDir (Join-Path $WorkDir "matrix") `
    -NoneUri $noneUri -KeyUri $keyUri -PkiUri $pkiUri -PkiDir $PkiDir
Record "final matrix" ($LASTEXITCODE -eq 0) "exit=$LASTEXITCODE"

$cfg = Join-Path $WorkDir "move.cfg"
Set-Content -Path $cfg -Value $modes[0].Body -Encoding ASCII
$processId = Start-ClientGroup $cfg
& powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "run-move-boundary.ps1") -Root "O:\mixed"
Record "move boundary" ($LASTEXITCODE -eq 0) "exit=$LASTEXITCODE"
Stop-ClientGroup $processId | Out-Null

Write-Host "RESULT remaining pass=$pass fail=$fail"
if ($fail -ne 0) { exit 1 }
