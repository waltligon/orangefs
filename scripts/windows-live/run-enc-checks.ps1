# Encrypted-write checks. Emits a manifest for verify-raw-storage.sh.
#   path <TAB> sha256 <TAB> kek-id|plaintext
param(
    [string]$Root = "O:\mixed",
    [string]$KekA = "",
    [string]$Manifest = "C:\ofs-live\manifest.txt",
    [string]$KekFile = "C:\ofs-live\client-secrets\enc\kek.id"
)
$ErrorActionPreference = "Stop"
if (-not $KekA) { $KekA = (Get-Content $KekFile -Raw).Trim() }
$pass = 0; $fail = 0
$lines = New-Object System.Collections.Generic.List[string]
function Record($name, $ok, $detail = "") {
    if ($ok) { $script:pass++; Write-Host "PASS`t$name" }
    else { $script:fail++; Write-Host "FAIL`t$name`t$detail" }
}
function Sha256([string]$path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    $fs = [IO.File]::OpenRead($path)
    try { return ([BitConverter]::ToString($sha.ComputeHash($fs)) -replace '-', '').ToLower() }
    finally { $fs.Close() }
}
function Add-Manifest([string]$winPath, [string]$ofsPath, [string]$kek) {
    $hash = Sha256 $winPath
    $script:lines.Add("$ofsPath`t$hash`t$kek")
}

$tag = Get-Date -Format "HHmmssfff"
$enc = Join-Path $Root "enc-a"
$plain = Join-Path $Root "plain"

# WriteAllBytes
$p = Join-Path $enc "bytes-$tag.bin"
[IO.File]::WriteAllBytes($p, [byte[]](1,2,3,4,5))
Record "WriteAllBytes" ((Get-Item $p).Length -eq 5)
Add-Manifest $p "/mixed/enc-a/bytes-$tag.bin" $KekA

# WriteAllText
$p = Join-Path $enc "text-$tag.txt"
[IO.File]::WriteAllText($p, "write-all-text")
Record "WriteAllText" ([IO.File]::ReadAllText($p) -eq "write-all-text")
Add-Manifest $p "/mixed/enc-a/text-$tag.txt" $KekA

# CreateNew with Flush
$p = Join-Path $enc "createflush-$tag.txt"
$fs = [IO.File]::Open($p, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
$buf = [Text.Encoding]::ASCII.GetBytes("flush-me")
$fs.Write($buf, 0, $buf.Length)
$fs.Flush($true)
$fs.Close()
Record "CreateNew Flush" ([IO.File]::ReadAllText($p) -eq "flush-me")
Add-Manifest $p "/mixed/enc-a/createflush-$tag.txt" $KekA

# cmd copy
$src = Join-Path $env:TEMP "ofs-copy-$tag.txt"
Set-Content -Path $src -Value "cmd-copy" -NoNewline
$dst = Join-Path $enc "cmdcopy-$tag.txt"
cmd /c copy /Y $src $dst | Out-Null
Record "cmd copy" ((Get-Content $dst -Raw) -eq "cmd-copy")
Add-Manifest $dst "/mixed/enc-a/cmdcopy-$tag.txt" $KekA

# zero-length
$p = Join-Path $enc "empty-$tag.txt"
[IO.File]::WriteAllBytes($p, [byte[]]@())
Record "zero-length" ((Get-Item $p).Length -eq 0)
Add-Manifest $p "/mixed/enc-a/empty-$tag.txt" $KekA

# overwrite
$p = Join-Path $enc "overwrite-$tag.txt"
[IO.File]::WriteAllText($p, "first")
[IO.File]::WriteAllText($p, "second-value")
Record "overwrite" ([IO.File]::ReadAllText($p) -eq "second-value")
Add-Manifest $p "/mixed/enc-a/overwrite-$tag.txt" $KekA

# append
$p = Join-Path $enc "append-$tag.txt"
[IO.File]::WriteAllText($p, "abc")
[IO.File]::AppendAllText($p, "def")
Record "append" ([IO.File]::ReadAllText($p) -eq "abcdef")
Add-Manifest $p "/mixed/enc-a/append-$tag.txt" $KekA

# plaintext control
$p = Join-Path $plain "plain-$tag.txt"
[IO.File]::WriteAllText($p, "plain-ok")
Record "plaintext write" ([IO.File]::ReadAllText($p) -eq "plain-ok")
Add-Manifest $p "/mixed/plain/plain-$tag.txt" "plaintext"

# robocopy /MOV across a policy boundary must not land plaintext in enc-a
$moveSrc = Join-Path $plain "mov-$tag.txt"
[IO.File]::WriteAllText($moveSrc, "boundary-mov")
$moveDstDir = $enc
cmd /c robocopy (Split-Path $moveSrc) $moveDstDir (Split-Path $moveSrc -Leaf) /MOV /NFL /NDL /NJH /NJS | Out-Null
$landed = Join-Path $enc "mov-$tag.txt"
Record "robocopy /MOV across boundary refused or copied without leaving source plaintext only" (
    -not (Test-Path $landed) -or ((Test-Path $landed) -and -not (Test-Path $moveSrc))
) "landed=$(Test-Path $landed) source=$(Test-Path $moveSrc)"
if (Test-Path $landed) { Add-Manifest $landed "/mixed/enc-a/mov-$tag.txt" $KekA }

# kill a writer during rewrites
$killPath = Join-Path $enc "kill-$tag.txt"
$job = Start-Job -ScriptBlock {
    param($path)
    for ($i = 0; $i -lt 40; $i++) {
        [IO.File]::WriteAllText($path, ("payload-" + $i + "-" + ("x" * ($i * 100))))
    }
} -ArgumentList $killPath
Start-Sleep -Milliseconds 400
Stop-Job $job -ErrorAction SilentlyContinue
Remove-Job $job -Force -ErrorAction SilentlyContinue
$alive = Test-Path $killPath
$readable = $false
if ($alive) {
    try { [void][IO.File]::ReadAllBytes($killPath); $readable = $true } catch { $readable = $false }
}
Record "process kill during rewrite leaves a readable file" ($alive -and $readable)
if ($alive -and $readable) { Add-Manifest $killPath "/mixed/enc-a/kill-$tag.txt" $KekA }

$lines | Set-Content -Path $Manifest -Encoding ASCII
Write-Host "MANIFEST $Manifest lines=$($lines.Count)"
Write-Host "RESULT enc-checks pass=$pass fail=$fail"
if ($fail -ne 0) { exit 1 }
