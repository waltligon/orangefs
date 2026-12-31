# Cross-policy moves are refused with the cross-device error.
# Mount must already expose the mixed tree.
param(
    [string]$Root = "O:\mixed"
)
$ErrorActionPreference = "Stop"
$pass = 0; $fail = 0
$tag = Get-Date -Format "HHmmssfff"
function Record($name, $ok, $detail = "") {
    if ($ok) { $script:pass++; Write-Host "PASS`t$name" }
    else { $script:fail++; Write-Host "FAIL`t$name`t$detail" }
}

Add-Type -TypeDefinition @"
using System.Runtime.InteropServices;
public static class MoveApi {
  [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
  public static extern bool MoveFileEx(string a, string b, int flags);
}
"@

$plain = Join-Path $Root "plain\boundary-$tag.txt"
$dest = Join-Path $Root "enc-a\boundary-$tag.txt"
[IO.File]::WriteAllText($plain, "boundary")
$ok = [MoveApi]::MoveFileEx($plain, $dest, 0)
$err = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
Record "file rename refused" ((-not $ok) -and $err -eq 17 -and (Test-Path $plain) -and -not (Test-Path $dest)) "err=$err"

$dir = Join-Path $Root "plain\boundary-dir-$tag"
New-Item -ItemType Directory -Force $dir | Out-Null
$ok = [MoveApi]::MoveFileEx($dir, (Join-Path $Root "enc-a\boundary-dir-$tag"), 0)
$err = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
Record "directory move refused" ((-not $ok) -and $err -eq 17 -and (Test-Path $dir)) "err=$err"

$sameSrc = Join-Path $Root "enc-a\same-$tag.txt"
$sameDst = Join-Path $Root "enc-a\same-$tag-b.txt"
[IO.File]::WriteAllText($sameSrc, "same")
$ok = [MoveApi]::MoveFileEx($sameSrc, $sameDst, 0)
Record "same-policy rename" ($ok -and (Test-Path $sameDst))

Write-Host "RESULT move pass=$pass fail=$fail"
if ($fail -ne 0) { exit 1 }
