#!/bin/bash
# Select the bundled ofs-mac-nfs build for the configured security mode.
# One daemon serves exactly one mode. Exports that need different modes
# need separate configs, daemons, and ports.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
CONF=""
prev=""
for arg in "$@"; do
    if [ "$prev" = "--config" ] || [ "$prev" = "-c" ]; then
        CONF="$arg"
    fi
    prev="$arg"
done
if [ -z "$CONF" ]; then
    CONF="${OFS_MAC_CONF:-$HOME/Library/Application Support/OrangeFS/mac-nfs.conf}"
fi
MODE="key"
if [ -f "$CONF" ]; then
    # Match the Rust parser: trim, drop an inline comment, drop quotes.
    got="$(awk -F= '
        $1 ~ /^[[:space:]]*security[[:space:]]*$/ {
            v=$2
            sub(/[[:space:]]*#.*/, "", v)
            gsub(/^[[:space:]]+|[[:space:]]+$/, "", v)
            gsub(/^"|"$/, "", v)
            print tolower(v)
        }' "$CONF" | tail -n 1)"
    [ -n "$got" ] && MODE="$got"
fi
case "$MODE" in
    none|key|pki) ;;
    *) echo "ofs-mac-nfs: security must be none, key, or pki" >&2; exit 2 ;;
esac
BIN="$HERE/ofs-mac-nfs-$MODE"
[ -x "$BIN" ] || { echo "ofs-mac-nfs: missing $BIN" >&2; exit 1; }
export OFS_MAC_MODE="$MODE"
exec "$BIN" "$@"
