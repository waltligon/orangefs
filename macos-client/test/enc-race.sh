#!/bin/bash
# enc-race.sh - cross-bridge races, lock takeover after SIGKILL, restart with
# buffered writes, per-file KEK and parent, dirty-slot reuse, and a failed
# flush of another file, all through userspace NFSv3 clients (no mount).
#
# Uses the server from PVFS2TAB_FILE/OFS_CLIENT_KEY/OFS_ISSUER_HOST when
# OFS_RACE_SKIP_SERVER=1; otherwise starts one with setup-orangefs.sh.
# Builds a second daemon with OFS_ENC_FAULTS=1 so a bridge can be killed
# while it really holds a file lock.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
PREFIX="${OFS_PREFIX:-/opt/orangefs}"
export OFS_PREFIX="$PREFIX"
if [ "${OFS_RACE_SKIP_SERVER:-}" != 1 ]; then
    eval "$("$HERE/setup-orangefs.sh" | awk -F= '/^(PVFS2TAB_FILE|OFS_CLIENT_KEY|OFS_ISSUER_HOST)=/ { print "export " $0 }')"
fi
export PVFS2TAB_FILE OFS_CLIENT_KEY OFS_ISSUER_HOST
export LD_LIBRARY_PATH="$PREFIX/lib:${LD_LIBRARY_PATH:-}"
export DYLD_LIBRARY_PATH="$PREFIX/lib:${OPENSSL_LIB_DIR:-}:${DYLD_LIBRARY_PATH:-}"
export OFS_SRC="${OFS_SRC:-$ROOT}"
cd "$ROOT/macos-client/ofs-mac-nfs"
FAULT_TARGET="${CARGO_TARGET_DIR:-target}/faults"
OFS_ENC_FAULTS=1 CARGO_TARGET_DIR="$FAULT_TARGET" cargo build --release --features orangefs
export OFS_RACE_FAULT_BIN="$PWD/$FAULT_TARGET/release/ofs-mac-nfs"
[ -x "$OFS_RACE_FAULT_BIN" ] || OFS_RACE_FAULT_BIN="$FAULT_TARGET/release/ofs-mac-nfs"
OFS_RACE_LIVE=1 cargo test --release --features orangefs --test enc_race -- --nocapture --test-threads=1
