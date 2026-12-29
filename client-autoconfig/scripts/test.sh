#!/bin/bash
# Local test entry point. Does not use GitHub Actions.
set -euo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
ROOT=$(cd "$HERE/.." && pwd)
cd "$HERE"
PASS=0
FAIL=0

run() {
  local name=$1; shift
  echo "== $name"
  if "$@"; then
    PASS=$((PASS+1))
  else
    FAIL=$((FAIL+1))
    echo "FAILED: $name"
  fi
}

cargo test --workspace --exclude ofs-panel
run "unit tests" true

if [ -x /opt/ofs-pki/sbin/pvfs2-server ]; then
  run "pki revocation live" "$HERE/tests/pki-revoke-live.sh" /opt/ofs-pki 3434 3435
  cargo build --workspace --exclude ofs-panel
  run "linux e2e" "$HERE/tests/e2e-linux.sh"
  run "sidecar revocation e2e" "$HERE/tests/e2e-sidecar.sh"
  run "panel agent socket" "$HERE/tests/panel-agent.sh"
else
  echo "skip live OrangeFS tests: /opt/ofs-pki is not installed"
fi

if git -C "$ROOT" rev-parse --verify origin/feat/windows-winfsp-client >/dev/null 2>&1; then
  run "client contract" "$HERE/tests/contract-clients.sh"
fi

echo "scripts/test.sh: $PASS suites passed, $FAIL suites failed"
[ "$FAIL" -eq 0 ]
