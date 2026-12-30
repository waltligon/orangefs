#!/bin/bash
# vm-suite.sh - everything the Mac client can be verified on without macOS.
#
#   bash macos-client/test/vm-suite.sh
#
# Runs the local-directory NFSv3 RPC suite, the key-mode OrangeFS RPC suite
# (including the 100 MiB round trip), and the security-mode plus mixed
# encryption matrix with Linux pvfs2-enc cross-checks.
# mount_nfs, .pkg, .dmg, install, and uninstall need a real Mac:
#   bash macos-client/test/mac-suite.sh
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
PREFIX="${OFS_PREFIX:-/opt/orangefs}"

echo "== local-directory NFSv3 RPC"
bash "$HERE/run-nfs-e2e.sh"

echo "== key-mode OrangeFS NFSv3 RPC"
export OFS_PREFIX="$PREFIX"
bash "$HERE/linux-rpc.sh"

echo "== encrypted write races, lock takeover, restart, dirty buffers"
bash "$HERE/enc-race.sh"

echo "== security modes, signing algorithms, mixed encryption"
bash "$HERE/security-matrix.sh"

echo "VM SUITE DONE"
