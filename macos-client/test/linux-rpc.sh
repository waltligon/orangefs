#!/bin/bash
# linux-rpc.sh - OrangeFS + ofs-mac-nfs userspace NFSv3 tests on Linux.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="${OFS_CI_ROOT:-/tmp/ofs-mac-ci}"
PREFIX="${OFS_PREFIX:-/opt/orangefs}"

eval "$("$HERE/setup-orangefs.sh" | sed -n 's/^\(OFS_CI_ROOT\|PVFS2TAB_FILE\|OFS_CLIENT_KEY\|OFS_ISSUER_HOST\)=/export \1=/p')"
export OFS_PREFIX="$PREFIX"
export OFS_MAC_LIVE=1
export OFS_FS=/mnt/orangefs
export LD_LIBRARY_PATH="$PREFIX/lib:${LD_LIBRARY_PATH:-}"

cd "$HERE/../ofs-mac-nfs"
cargo test --release --features orangefs --test orangefs_live -- --nocapture
