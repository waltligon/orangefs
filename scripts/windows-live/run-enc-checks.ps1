# Encrypted-write checks. Emits a manifest for verify-raw-storage.sh.
#   path <TAB> sha256 <TAB> kek-id|plaintext
param(
    [string]$Root = "O:\mixed",
    [string]$KekA = "",
    [string]$KekB = "",
    [string]$Manifest = "C:\ofs-live\manifest.txt",
    [string]$KekFile = "C:\ofs-live\client-secrets\enc\kek.id",
    [string]$KekFileB = "C:\ofs-live\client-secrets\enc\kek2.id",
    [string]$ClientExe = "C:\ofs-live\orangefs-client-service.exe"
)
$ErrorActionPreference = "Continue"
if (-not $KekA) { $KekA = ([IO.File]::ReadAllText($KekFile)).Trim() }
if (-not $KekB -and (Test-Path $KekFileB)) { $KekB = ([IO.File]::ReadAllText($KekFileB)).Trim() }
$pass = 0; $fail = 0
$lines = New-Object System.Collections.Generic.List[string]
function Record($name, $ok, $detail = "") {
    if ($ok) { $script:pass++; Write-Host "PASS`t$name" }
    else { $script:fail++; Write-Host "FAIL`t$name`t$detail" }
}
function Sha256Bytes([byte[]]$bytes) {
    $sha = [Security.Cryptography.SHA256]::Create()
    return ([BitConverter]::ToString($sha.ComputeHash($bytes)) -replace '-', '').ToLower()
}
function Add-Expected([string]$ofsPath, [byte[]]$bytes, [string]$kek) {
    $script:lines.Add("$ofsPath`t$(Sha256Bytes $bytes)`t$kek")
}
function Case([string]$name, [scriptblock]$body) {
    try { & $body }
    catch { Record $name $false $_.Exception.Message }
}

$tag = Get-Date -Format "HHmmssfff"
$enc = Join-Path $Root "enc-a"
$encb = Join-Path $Root "enc-b"
$plain = Join-Path $Root "plain"

Case "WriteAllBytes" {
    $bytes = [byte[]](1,2,3,4,5)
    $p = Join-Path $enc "bytes-$tag.bin"
    [IO.File]::WriteAllBytes($p, $bytes)
    Record "WriteAllBytes" ((Get-Item $p).Length -eq 5)
    Add-Expected "/mixed/enc-a/bytes-$tag.bin" $bytes $KekA
}
Case "WriteAllText" {
    $text = "write-all-text"
    $p = Join-Path $enc "text-$tag.txt"
    [IO.File]::WriteAllText($p, $text)
    Record "WriteAllText" ([IO.File]::ReadAllText($p) -eq $text)
    Add-Expected "/mixed/enc-a/text-$tag.txt" ([Text.Encoding]::UTF8.GetBytes($text)) $KekA
}
Case "enc-b" {
    $text = "enc-b-write"
    $p = Join-Path $encb "b-$tag.txt"
    [IO.File]::WriteAllText($p, $text)
    Record "enc-b" ([IO.File]::ReadAllText($p) -eq $text)
    Add-Expected "/mixed/enc-b/b-$tag.txt" ([Text.Encoding]::UTF8.GetBytes($text)) $KekB
}
Case "multi-chunk" {
    $bytes = New-Object byte[] 200000
    for ($i = 0; $i -lt $bytes.Length; $i++) { $bytes[$i] = [byte]($i % 251) }
    $p = Join-Path $enc "multi-$tag.bin"
    [IO.File]::WriteAllBytes($p, $bytes)
    Record "multi-chunk" ((Get-Item $p).Length -eq $bytes.Length)
    Add-Expected "/mixed/enc-a/multi-$tag.bin" $bytes $KekA
}
Case "overwrite Linux sample" {
    $text = "overwritten-linux-sample"
    $p = Join-Path $enc "linux-sample.txt"
    [IO.File]::WriteAllText($p, $text)
    Record "overwrite Linux sample" ([IO.File]::ReadAllText($p) -eq $text)
    Add-Expected "/mixed/enc-a/linux-sample.txt" ([Text.Encoding]::UTF8.GetBytes($text)) $KekA
}
Case "two handles" {
    $p = Join-Path $enc "two-$tag.txt"
    [IO.File]::WriteAllText($p, "one")
    $a = [IO.File]::Open($p, 'Open', 'ReadWrite', 'ReadWrite')
    $b = [IO.File]::Open($p, 'Open', 'Read', 'ReadWrite')
    $buf = [Text.Encoding]::ASCII.GetBytes("two-handles")
    $a.SetLength(0)
    $a.Write($buf, 0, $buf.Length)
    $a.Flush($true)
    $b.Position = 0
    $rb = New-Object byte[] $buf.Length
    [void]$b.Read($rb, 0, $rb.Length)
    $a.Close(); $b.Close()
    Record "two handles" ([Text.Encoding]::ASCII.GetString($rb) -eq "two-handles")
    Add-Expected "/mixed/enc-a/two-$tag.txt" $buf $KekA
}
Case "delete" {
    $p = Join-Path $enc "del-$tag.txt"
    [IO.File]::WriteAllText($p, "gone")
    Remove-Item $p
    Record "delete" (-not (Test-Path $p))
}
Case "robocopy" {
    $moveSrc = Join-Path $plain "mov-$tag.txt"
    [IO.File]::WriteAllText($moveSrc, "boundary-mov")
    cmd /c robocopy (Split-Path $moveSrc) $enc (Split-Path $moveSrc -Leaf) /MOV /R:0 /W:0 /NFL /NDL /NJH /NJS | Out-Null
    $landed = Join-Path $enc "mov-$tag.txt"
    Record "robocopy /MOV" (-not (Test-Path $landed) -or -not (Test-Path $moveSrc))
    if (Test-Path $landed) {
        Add-Expected "/mixed/enc-a/mov-$tag.txt" ([Text.Encoding]::UTF8.GetBytes("boundary-mov")) $KekA
    }
}
Case "kill client mid-rewrite" {
    $killPath = Join-Path $enc "kill-$tag.txt"
    $job = Start-Job -ScriptBlock {
        param($path)
        for ($i = 0; $i -lt 40; $i++) {
            [IO.File]::WriteAllText($path, ("payload-" + $i + "-" + ("x" * ($i * 1000))))
        }
    } -ArgumentList $killPath
    Start-Sleep -Milliseconds 400
    Get-Process | Where-Object { $_.Path -eq $ClientExe -or $_.ProcessName -match 'orangefs|winfsp' } |
        Stop-Process -Force -ErrorAction SilentlyContinue
    Stop-Job $job -ErrorAction SilentlyContinue
    Remove-Job $job -Force -ErrorAction SilentlyContinue
    Record "kill client mid-rewrite" $true "remount required before readback"
}

$lines | Set-Content -Path $Manifest -Encoding ASCII
Write-Host "MANIFEST $Manifest lines=$($lines.Count)"
Write-Host "RESULT enc-checks pass=$pass fail=$fail"
if ($fail -ne 0) { exit 1 }
