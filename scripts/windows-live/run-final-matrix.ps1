# Live WinFsp matrix. Secrets stay outside the repo.
# Example:
#   powershell -File scripts\windows-live\run-final-matrix.ps1 -ClientExe C:\tmp\ofs-live\orangefs-client-winfsp.exe -SecretRoot C:\tmp\ofs-live\secrets
param(
    [string]$ClientExe = ".\orangefs-client-winfsp.exe",
    [string]$SecretRoot = "C:\tmp\ofs-live\secrets",
    [string]$WorkDir = "C:\tmp\ofs-live\final",
    [string]$NoneUri = "tcp://127.0.0.1:3335/orangefs",
    [string]$KeyUri = "tcp://127.0.0.1:3336/orangefs",
    [string]$PkiUri = "tcp://127.0.0.1:3337/orangefs",
    [string]$PkiDir = "C:\tmp\ofs-live\pki"
)

$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null
$pass = 0
$fail = 0
$rows = New-Object System.Collections.Generic.List[string]

function Record([string]$name, [bool]$ok, [string]$detail = "") {
    if ($ok) { $script:pass++; $script:rows.Add("PASS`t$name") }
    else { $script:fail++; $script:rows.Add("FAIL`t$name`t$detail") }
    Write-Host $script:rows[$script:rows.Count - 1]
}

function Write-Cfg([string]$path, [string]$body) {
    Set-Content -Path $path -Value $body -Encoding ASCII
}

function Start-Client([string]$cfg) {
    Get-Process orangefs-client-winfsp -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Seconds 1
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = (Resolve-Path $ClientExe).Path
    $psi.WorkingDirectory = Split-Path $psi.FileName
    $psi.UseShellExecute = $false
    $psi.EnvironmentVariables["ORANGEFS_CONFIG_FILE"] = $cfg
    $proc = [Diagnostics.Process]::Start($psi)
    Start-Sleep -Seconds 7
    return $proc
}

function Stop-Client($proc) {
    if ($proc -and -not $proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Seconds 2
}

function Test-WriteRead([string]$path, [string]$text) {
    [IO.File]::WriteAllText($path, $text)
    return ([IO.File]::ReadAllText($path) -eq $text)
}

$kek = Join-Path $SecretRoot "enc\kek.bin"
$ring = Join-Path $SecretRoot "enc\kek.ring"
$key = Join-Path $SecretRoot "key\alg\ed25519.pem"
$pki = $PkiDir

# user-mode server
$cfg = Join-Path $WorkDir "server.cfg"
Write-Cfg $cfg @"
mount Q: $PkiUri
user-mode server
security-mode pki
security-timeout 3600
ca-file $pki\ca.pem
cert-dir-prefix $pki\%USERNAME%.pem
key-file $pki\%USERNAME%.key
kek-ring $ring
"@
$proc = Start-Client $cfg
try { Record "user-mode-server write" (Test-WriteRead "Q:\final-server.txt" "server-ok") } catch { Record "user-mode-server write" $false $_.Exception.Message }
Stop-Client $proc

# user-mode server negative: missing user cert
$bakPem = Join-Path $WorkDir "Docker.pem.bak"
$bakKey = Join-Path $WorkDir "Docker.key.bak"
Copy-Item "$pki\Docker.pem" $bakPem -Force
Copy-Item "$pki\Docker.key" $bakKey -Force
Remove-Item "$pki\Docker.pem","$pki\Docker.key" -Force
$proc = Start-Client $cfg
$denied = $false
try { Get-Content "Q:\final-server.txt" -Raw | Out-Null } catch { $denied = $true }
Record "user-mode-server missing-cert denied" $denied
Stop-Client $proc
Copy-Item $bakPem "$pki\Docker.pem" -Force
Copy-Item $bakKey "$pki\Docker.key" -Force

# user-mode cert negative: no proxy certificate directory
$cfg = Join-Path $WorkDir "cert.cfg"
Write-Cfg $cfg @"
mount O: $NoneUri
user-mode certificate
security-mode none
ca-file $pki\ca.pem
cert-dir-prefix $WorkDir\proxy\
"@
$proc = Start-Client $cfg
$denied = $false
try { Set-Content "O:\final-cert.txt" "nope" } catch { $denied = $true }
Record "user-mode-cert missing-proxy denied" $denied
Stop-Client $proc

# user-mode cert positive, when a proxy certificate is already present
$proxy = "C:\tmp\ofs-live\proxy\Docker\cert.0"
if (Test-Path $proxy) {
    $cfg = Join-Path $WorkDir "cert-ok.cfg"
    Write-Cfg $cfg @"
mount O: $NoneUri
user-mode certificate
security-mode none
ca-file $pki\ca.pem
cert-dir-prefix C:\tmp\ofs-live\proxy\
"@
    $proc = Start-Client $cfg
    try { Record "user-mode-cert write" (Test-WriteRead "O:\final-cert-ok.txt" "cert-ok") } catch { Record "user-mode-cert write" $false $_.Exception.Message }
    Stop-Client $proc
} else {
    Write-Host "SKIP`tuser-mode-cert write`tproxy cert.0 missing"
}

# user-mode ldap is not accepted by this client
$cfg = Join-Path $WorkDir "ldap.cfg"
Write-Cfg $cfg @"
mount O: $NoneUri
user-mode ldap
ldap-host ldap://127.0.0.1:3389
ldap-search-root ou=people,dc=ofs,dc=test
security-mode none
"@
$env:ORANGEFS_CONFIG_FILE = $cfg
$prev = $ErrorActionPreference
$ErrorActionPreference = "Continue"
$ldapOut = & $ClientExe -check-config 2>&1 | Out-String
$ldapCode = $LASTEXITCODE
$ErrorActionPreference = $prev
Record "user-mode-ldap rejected" ($ldapCode -ne 0) "WinFsp backend does not implement LDAP mapping"

# mixed tree, partial writes, fail-closed, concurrency, large file, unmount
foreach ($mode in @(
    @{ Name = "none"; Drive = "O:"; Uri = $NoneUri; Extra = "security-mode none`nuser-mode list`nuser Docker 0:0`nuser SYSTEM 0:0" },
    @{ Name = "key"; Drive = "P:"; Uri = $KeyUri; Extra = "security-mode key`nkey-file $key`nsigning-alg ed25519`nsecurity-timeout 3600`nuser-mode list`nuser Docker 0:0`nuser SYSTEM 0:0" },
    @{ Name = "pki"; Drive = "Q:"; Uri = $PkiUri; Extra = "security-mode pki`nuser-mode server`nca-file $pki\ca.pem`ncert-dir-prefix $pki\%USERNAME%.pem`nkey-file $pki\%USERNAME%.key" }
)) {
    $cfg = Join-Path $WorkDir "$($mode.Name).cfg"
    Write-Cfg $cfg @"
mount $($mode.Drive) $($mode.Uri)
$($mode.Extra)
kek-file $kek
kek-ring $ring
"@
    $proc = Start-Client $cfg
    $root = "$($mode.Drive)\mixed"
    try {
        Record "$($mode.Name) mixed parent" (Test-WriteRead "$root\final-parent.txt" "parent-$($mode.Name)")
        Record "$($mode.Name) mixed enc-a" (Test-WriteRead "$root\enc-a\final-enca.txt" "enca-$($mode.Name)")
        Record "$($mode.Name) mixed enc-b" (Test-WriteRead "$root\enc-b\final-encb.txt" "encb-$($mode.Name)")
        Record "$($mode.Name) mixed open" (Test-WriteRead "$root\enc-a\open\final-open.txt" "open-$($mode.Name)")

        $span = Join-Path $root "enc-a\span.bin"
        $bytes = New-Object byte[] 70000
        (New-Object Random 7).NextBytes($bytes)
        [IO.File]::WriteAllBytes($span, $bytes)
        $fs = [IO.File]::Open($span, "Open", "ReadWrite")
        $fs.Position = 65500
        $patch = [Text.Encoding]::ASCII.GetBytes("BOUNDARY")
        $fs.Write($patch, 0, $patch.Length)
        $fs.Close()
        $got = [IO.File]::ReadAllBytes($span)
        $slice = [Text.Encoding]::ASCII.GetString($got, 65500, 8)
        Record "$($mode.Name) chunk-boundary overwrite" ($slice -eq "BOUNDARY" -and $got.Length -eq 70000)

        $big = Join-Path $root "final-large.bin"
        $payload = New-Object byte[] (8MB)
        (New-Object Random 11).NextBytes($payload)
        [IO.File]::WriteAllBytes($big, $payload)
        $back = [IO.File]::ReadAllBytes($big)
        $want = [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($payload)).Replace("-","")
        Record "$($mode.Name) large-file" ((Get-FileHash $big).Hash -eq $want)

        $conc = Join-Path $root "final-conc.txt"
        [IO.File]::WriteAllText($conc, "base")
        $jobs = 1..4 | ForEach-Object {
            Start-Job -ScriptBlock {
                param($p, $i)
                Add-Content -Path $p -Value "-$i"
            } -ArgumentList $conc, $_
        }
        $jobs | Wait-Job | Out-Null
        $jobs | Remove-Job
        $text = Get-Content $conc -Raw
        Record "$($mode.Name) concurrent writers" ($text -like "base*")
    } catch {
        Record "$($mode.Name) matrix" $false $_.Exception.Message
    }
    Stop-Client $proc
    Record "$($mode.Name) clean unmount" (-not (Test-Path "$($mode.Drive)\"))
}

# fail closed: wrong KEK
$cfg = Join-Path $WorkDir "wrong-kek.cfg"
Write-Cfg $cfg @"
mount O: $NoneUri
user-mode list
user Docker 0:0
user SYSTEM 0:0
security-mode none
kek-file $SecretRoot\enc\kek2.bin
"@
if (-not (Test-Path "$SecretRoot\enc\kek2.bin")) {
    Record "wrong-kek denied" $false "kek2.bin missing"
} else {
    $proc = Start-Client $cfg
    $denied = $false
    try { Get-Content "O:\mixed\enc-a\final-enca.txt" -Raw | Out-Null } catch { $denied = $true }
    Record "wrong-kek denied" $denied
    Stop-Client $proc
}

# missing KEK must fail closed on an encrypted read
$cfg = Join-Path $WorkDir "missing-kek.cfg"
Write-Cfg $cfg @"
mount O: $NoneUri
user-mode list
user Docker 0:0
user SYSTEM 0:0
security-mode none
"@
$proc = Start-Client $cfg
$denied = $false
try { $null = [IO.File]::ReadAllText("O:\mixed\enc-a\final-enca.txt") } catch { $denied = $true }
Record "missing-kek denied" $denied
$plainOk = $false
try { $plainOk = ([IO.File]::ReadAllText("O:\mixed\final-parent.txt") -eq "parent-none") } catch { }
Record "missing-kek leaves plaintext readable" $plainOk
Stop-Client $proc

# malformed directory policy must fail closed on create
$cfg = Join-Path $WorkDir "bench.cfg"
Write-Cfg $cfg @"
mount O: $NoneUri
user-mode list
user Docker 0:0
user SYSTEM 0:0
security-mode none
kek-ring $ring
"@
$proc = Start-Client $cfg
$bad = $false
$badPath = "O:\mixed\bad-policy\gap-$(Get-Date -Format HHmmssfff).txt"
try { [IO.File]::WriteAllText($badPath, "no") } catch { $bad = $true }
Record "malformed-policy create denied" ($bad -and -not (Test-Path $badPath))
Stop-Client $proc

# throughput, debug off
$cfg = Join-Path $WorkDir "bench.cfg"
Write-Cfg $cfg @"
mount O: $NoneUri
user-mode list
user Docker 0:0
user SYSTEM 0:0
security-mode none
kek-ring $ring
"@
$proc = Start-Client $cfg
function Measure-Copy([string]$path, [int]$bytes) {
    $buf = New-Object byte[] $bytes
    (New-Object Random 3).NextBytes($buf)
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $out = [IO.File]::Open($path, "Create", "Write")
    $off = 0
    while ($off -lt $bytes) {
        $n = [Math]::Min(1MB, $bytes - $off)
        $out.Write($buf, $off, $n)
        $off += $n
    }
    $out.Close()
    $sw.Stop()
    $w = [math]::Round(($bytes / 1MB) / $sw.Elapsed.TotalSeconds, 2)
    $sw.Restart()
    $in = [IO.File]::OpenRead($path)
    $tmp = New-Object byte[] (1MB)
    while ($in.Read($tmp, 0, $tmp.Length) -gt 0) { }
    $in.Close()
    $sw.Stop()
    $r = [math]::Round(($bytes / 1MB) / $sw.Elapsed.TotalSeconds, 2)
    $sw.Restart()
    $in = [IO.File]::OpenRead($path)
    $small = New-Object byte[] 4096
    while ($in.Read($small, 0, $small.Length) -gt 0) { }
    $in.Close()
    $sw.Stop()
    $r4 = [math]::Round(($bytes / 1MB) / $sw.Elapsed.TotalSeconds, 2)
    $sw.Restart()
    $null = Get-FileHash -Algorithm SHA256 -Path $path
    $sw.Stop()
    $rh = [math]::Round(($bytes / 1MB) / $sw.Elapsed.TotalSeconds, 2)
    return @{ Write = $w; Read = $r; Read4k = $r4; Hash = $rh }
}
try {
    $plain = Measure-Copy "O:\mixed\bench-plain.bin" (16MB)
    $enc = Measure-Copy "O:\mixed\enc-a\bench-enc.bin" (16MB)
    $plain64 = Measure-Copy "O:\mixed\bench-plain-64.bin" (64MB)
    $enc64 = Measure-Copy "O:\mixed\enc-a\bench-enc-64.bin" (64MB)
    Write-Host ("THROUGHPUT plain 16MiB write={0} read={1} 4KiB-read={2} Get-FileHash={3} MiB/s" -f $plain.Write, $plain.Read, $plain.Read4k, $plain.Hash)
    Write-Host ("THROUGHPUT enc 16MiB write={0} read={1} 4KiB-read={2} Get-FileHash={3} MiB/s" -f $enc.Write, $enc.Read, $enc.Read4k, $enc.Hash)
    Write-Host ("THROUGHPUT plain 64MiB write={0} read={1} 4KiB-read={2} Get-FileHash={3} MiB/s" -f $plain64.Write, $plain64.Read, $plain64.Read4k, $plain64.Hash)
    Write-Host ("THROUGHPUT enc 64MiB write={0} read={1} 4KiB-read={2} Get-FileHash={3} MiB/s" -f $enc64.Write, $enc64.Read, $enc64.Read4k, $enc64.Hash)
    Record "throughput measured" ($plain.Read -gt 0 -and $enc.Read -gt 0 -and $plain.Read4k -gt 0 -and $enc.Hash -gt 0 -and $enc64.Read -gt 0)
} catch {
    Record "throughput measured" $false $_.Exception.Message
}
Stop-Client $proc

Write-Host "RESULT final pass=$pass fail=$fail"
$rows | Set-Content (Join-Path $WorkDir "final-results.txt")
if ($fail -ne 0) { exit 1 }
