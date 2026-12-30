#!/bin/bash
# setup-orangefs.sh - create a throwaway key-mode OrangeFS deployment for CI.
#
# Writes under $OFS_CI_ROOT (default /tmp/ofs-mac-ci):
#   keys/, fs.conf, pvfs2tab, storage/, server.pid
# Starts pvfs2-server in the background.
set -euo pipefail

ROOT="${OFS_CI_ROOT:-/tmp/ofs-mac-ci}"
PREFIX="${OFS_PREFIX:-/opt/orangefs}"
PORT="${OFS_SERVER_PORT:-3334}"
ALIAS="${OFS_SERVER_ALIAS:-localhost}"
# Credential issuers are "C:<hostname>" from gethostname(), which on
# macOS is often the .local name. hostname -s would not match.
CLIENT_ALIAS="${OFS_ISSUER_HOST:-$(hostname 2>/dev/null || hostname -s)}"
FSNAME="${OFS_FSNAME:-orangefs}"
MNTPOINT="${OFS_FS:-/mnt/orangefs}"

GENCONFIG="$PREFIX/bin/pvfs2-genconfig"
SERVER="$PREFIX/sbin/pvfs2-server"
[ -x "$GENCONFIG" ] || GENCONFIG="$PREFIX/bin/pvfs2-genconfig"
[ -x "$SERVER" ] || SERVER="$(command -v pvfs2-server || true)"
[ -x "$GENCONFIG" ] || { echo "pvfs2-genconfig not found under $PREFIX" >&2; exit 1; }
[ -x "$SERVER" ] || { echo "pvfs2-server not found" >&2; exit 1; }

if [ -f "$ROOT/server.pid" ]; then
    kill "$(cat "$ROOT/server.pid")" 2>/dev/null || true
fi
# A previous CI server on the same port would otherwise keep serving an
# old keystore and reject the new client key.
if command -v fuser >/dev/null 2>&1; then
    fuser -k "${PORT}/tcp" >/dev/null 2>&1 || true
fi
pkill -f "pvfs2-server .*${PORT}" >/dev/null 2>&1 || true
if command -v lsof >/dev/null 2>&1; then
    lsof -ti tcp:"$PORT" 2>/dev/null | xargs kill >/dev/null 2>&1 || true
fi
sleep 0.2

rm -rf "$ROOT"
mkdir -p "$ROOT/keys" "$ROOT/storage" "$ROOT/log"

openssl genrsa -out "$ROOT/keys/serverkey.pem" 2048 >/dev/null 2>&1
openssl genrsa -out "$ROOT/keys/clientkey.pem" 2048 >/dev/null 2>&1
chmod 600 "$ROOT/keys/serverkey.pem" "$ROOT/keys/clientkey.pem"
{
    echo "S:${ALIAS}"
    openssl rsa -in "$ROOT/keys/serverkey.pem" -pubout 2>/dev/null
    echo "C:${CLIENT_ALIAS}"
    openssl rsa -in "$ROOT/keys/clientkey.pem" -pubout 2>/dev/null
} > "$ROOT/keys/keystore"
chmod 600 "$ROOT/keys/keystore"

"$GENCONFIG" --quiet --protocol tcp --tcpport "$PORT" \
    --ioservers "$ALIAS" --metaservers "$ALIAS" \
    --storage "$ROOT/storage" --logfile "$ROOT/log/server.log" \
    --keystore "$ROOT/keys/keystore" --serverkey "$ROOT/keys/serverkey.pem" \
    "$ROOT/fs.conf"

echo "tcp://${OFS_SERVER_HOST:-127.0.0.1}:${PORT}/${FSNAME} ${MNTPOINT} pvfs2 default 0 0" > "$ROOT/pvfs2tab"

"$SERVER" "$ROOT/fs.conf" -a "$ALIAS" -f
"$SERVER" "$ROOT/fs.conf" -a "$ALIAS"
sleep 1
if command -v pidof >/dev/null 2>&1; then
    pid="$(pidof pvfs2-server || true)"
else
    pid="$(pgrep -n -x pvfs2-server || true)"
fi
[ -n "$pid" ] && echo "$pid" > "$ROOT/server.pid"
echo "OFS_CI_ROOT=$ROOT"
echo "PVFS2TAB_FILE=$ROOT/pvfs2tab"
echo "OFS_CLIENT_KEY=$ROOT/keys/clientkey.pem"
echo "OFS_ISSUER_HOST=$CLIENT_ALIAS"
