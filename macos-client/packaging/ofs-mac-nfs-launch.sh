#!/bin/bash
# Select the bundled ofs-mac-nfs build for the configured security mode.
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
    got="$(sed -n 's/^[[:space:]]*security[[:space:]]*=[[:space:]]*//p' "$CONF" | tail -n 1 | tr -d '"' | tr '[:upper:]' '[:lower:]')"
    [ -n "$got" ] && MODE="$got"
fi
case "$MODE" in
    none|key|pki) ;;
    *) echo "ofs-mac-nfs: security must be none, key, or pki" >&2; exit 2 ;;
esac
BIN="$HERE/ofs-mac-nfs-$MODE"
[ -x "$BIN" ] || { echo "ofs-mac-nfs: missing $BIN" >&2; exit 1; }
exec "$BIN" "$@"
