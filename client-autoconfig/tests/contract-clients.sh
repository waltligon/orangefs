#!/bin/bash
# Check generated managed config against the current client branches
# without modifying those branches.
set -u
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
PASS=0
FAIL=0
res() {
  if [ "$3" = "$2" ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-68s expect=%-6s got=%s\n" "$r" "$1" "$2" "$3"
}

WIN_REF=${WIN_REF:-origin/cursor/windows-winfsp-security-985b}
MAC_REF=${MAC_REF:-origin/feat/macos-nfs-client}

git -C "$ROOT" rev-parse --verify "$WIN_REF" >/dev/null
git -C "$ROOT" rev-parse --verify "$MAC_REF" >/dev/null

WIN_CFG=$(git -C "$ROOT" show "$WIN_REF:src/client/windows/client-service/config.c")
MAC_CFG=$(git -C "$ROOT" show "$MAC_REF:macos-client/ofs-mac-nfs/src/config.rs")

res "Windows accepts user-mode certificate" ok "$(printf '%s' "$WIN_CFG" | grep -q 'certificate' && echo ok || echo no)"
res "Windows accepts security-mode certificate" ok "$(printf '%s' "$WIN_CFG" | grep -q 'security-mode' && echo ok || echo no)"
res "Windows cert-dir-prefix is enabled" ok "$(printf '%s' "$WIN_CFG" | grep -q '"cert-dir-prefix"' && echo ok || echo no)"
res "Windows quotes config arguments" ok "$(printf '%s' "$WIN_CFG" | grep -q 'quote_flag' && echo ok || echo no)"
res "Windows include-dir still required" absent "$(printf '%s' "$WIN_CFG" | grep -q 'include-dir' && echo present || echo absent)"

res "Mac accepts client_cert" ok "$(printf '%s' "$MAC_CFG" | grep -q 'client_cert' && echo ok || echo no)"
res "Mac accepts tabfile" ok "$(printf '%s' "$MAC_CFG" | grep -q 'tabfile' && echo ok || echo no)"
res "Mac rejects unknown security_mode today" absent "$(printf '%s' "$MAC_CFG" | grep -q 'security_mode' && echo present || echo absent)"
res "Mac include line still required" absent "$(printf '%s' "$MAC_CFG" | grep -q '"include"' && echo present || echo absent)"

echo "contract-clients: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
