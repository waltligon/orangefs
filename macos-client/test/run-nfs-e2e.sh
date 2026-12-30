#!/bin/bash
# run-nfs-e2e.sh - automated live loopback NFSv3 integration test.
#
# Builds ofs-mac-nfs, runs unit tests, then starts the daemon on
# 127.0.0.1:<ephemeral port> with two local exports (/fs1, /fs2) and drives
# it with a real NFSv3/MOUNT RPC client (tests/nfs_e2e.rs, nfs3_client).
# Verifies MOUNT, GETATTR, LOOKUP, MKDIR, CREATE, WRITE, READ (sha256 match),
# SETATTR, COMMIT, READDIR (+ cookie pagination), READDIRPLUS, FSSTAT,
# FSINFO, PATHCONF, RENAME, REMOVE, RMDIR, multi-export isolation and the
# refusal to bind a non-loopback address. Fails if any daemon is left running.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
cd "$HERE/../ofs-mac-nfs" || exit 1

echo "== cargo build --release"
cargo build --release || exit 1
echo "== cargo test (unit tests)"
cargo test --release --lib --bins || exit 1
echo "== live loopback NFSv3 RPC test"
cargo test --release --test nfs_e2e -- --nocapture
rc=$?

sleep 0.5
left=$(pgrep -f "ofs-mac-nfs --listen" | wc -l)
if [ "$left" != "0" ]; then
    echo "FAIL: $left ofs-mac-nfs process(es) left running"
    pgrep -af "ofs-mac-nfs --listen"
    rc=1
else
    echo "PASS no ofs-mac-nfs processes left running"
fi
exit $rc
