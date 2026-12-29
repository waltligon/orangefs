#!/bin/bash
# Check generated managed config against the Windows and Mac client branches
# without modifying those branches.
set -u
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
PASS=0
FAIL=0
res() {
  if [ "$3" = "$2" ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-68s expect=%-6s got=%s\n" "$r" "$1" "$2" "$3"
}

WIN_REF=${WIN_REF:-origin/feat/windows-winfsp-client}
MAC_REF=${MAC_REF:-origin/feat/macos-nfs-client}

git -C "$ROOT" rev-parse --verify "$WIN_REF" >/dev/null
git -C "$ROOT" rev-parse --verify "$MAC_REF" >/dev/null

WIN_CFG=$(git -C "$ROOT" show "$WIN_REF:src/client/windows/client-service/config.c")
WIN_MOUNT=$(git -C "$ROOT" show "$WIN_REF:src/client/windows/client-service/mount-config.h")
MAC_CFG=$(git -C "$ROOT" show "$MAC_REF:macos-client/ofs-mac-nfs/src/config.rs")

res "Windows client still has mount keyword" ok "$(printf '%s' "$WIN_CFG" | grep -q '"mount"' && echo ok || echo no)"
res "Windows mount parser accepts root= and label=" ok "$(printf '%s' "$WIN_MOUNT" | grep -q 'root=' && echo ok || echo no)"
res "Windows cert-dir-prefix callback exists" ok "$(printf '%s' "$WIN_CFG" | grep -q 'cert-dir-prefix' && echo ok || echo no)"
res "Windows security keywords still need enabling" yes "$(printf '%s' "$WIN_CFG" | grep -q 'security-mode' && echo yes || echo no)"
res "Windows include-dir not yet in parser" absent "$(printf '%s' "$WIN_CFG" | grep -q 'include-dir' && echo present || echo absent)"

res "Mac config reads client_key" ok "$(printf '%s' "$MAC_CFG" | grep -q 'client_key' && echo ok || echo no)"
res "Mac include line not yet in parser" absent "$(printf '%s' "$MAC_CFG" | grep -q '"include"' && echo present || echo absent)"
res "Mac certificate key not yet in parser" absent "$(printf '%s' "$MAC_CFG" | grep -q 'client_cert' && echo present || echo absent)"

echo "contract-clients: $PASS passed, $FAIL failed"
echo "The Windows and Mac branches were read only. Wiring include-dir/include and certificate keywords is the next integration step."
[ "$FAIL" -eq 0 ]
