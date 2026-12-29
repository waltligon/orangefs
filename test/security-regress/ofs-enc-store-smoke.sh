#!/bin/bash
# Live OFSENC1 store tests against a running server.
# usage: ofs-enc-store-smoke.sh <install-prefix> <mnt-prefix> <tab> <kek-ring>
set -eu
INST=${1:?prefix}
MNT=${2:?mnt prefix}
TAB=${3:?tab}
RING=${4:?kek ring}
ROOT=$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)
BINDIR=$INST/bin
LIBDIR=$INST/lib
export LD_LIBRARY_PATH=$LIBDIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
export PVFS2TAB_FILE=$TAB
CC=${CC:-gcc}
TEST=/tmp/ofs-enc-store-test.$$
# Prefixes from build-modes.sh stage pvfs2-config.h and libpvfs2 here.
test -f "$INST/include/pvfs2-config.h"
test -e "$LIBDIR/libpvfs2.so"

$CC -std=gnu99 -O2 -Wall -DOFS_ENC_STORE_FAULTS \
  -I"$INST/include" -I"$ROOT/include" -I"$ROOT/src/common/misc" \
  -I"$ROOT/src/common/security" -I"$ROOT/src/client/enc" -I"$ROOT" \
  -I"$ROOT/src/client/sysint" -I"$ROOT/src/common/gen-locks" \
  -I"$ROOT/src/common/quicklist" -I"$ROOT/src/common/quickhash" \
  -I"$ROOT/src/proto" -I"$ROOT/src/common/misc" -I"$ROOT/src/io/trove" \
  -I"$ROOT/src/io/description" -I"$ROOT/src/io/job" -I"$ROOT/src/io/dev" \
  -I"$ROOT/src/common/gossip" \
  -I"$ROOT/src/io/bmi" -I"$ROOT/src/io/flow" -I"$ROOT/src/common/id-generator" \
  "$ROOT/test/security-regress/ofs-enc-store-test.c" \
  "$ROOT/src/client/enc/ofs-enc-store.c" \
  -o "$TEST" -L"$LIBDIR" -lpvfs2 -lcrypto -lpthread

"$TEST" "$MNT" "$RING"
rc=$?

# Denied reads and writes must fail promptly, and chmod must renew access.
PERM=/tmp/io-perm-timing.$$
$CC -std=gnu99 -O2 -Wall \
  -I"$INST/include" -I"$ROOT/include" -I"$ROOT/src/common/misc" -I"$ROOT" \
  "$ROOT/test/security-regress/io-perm-timing.c" \
  -o "$PERM" -L"$LIBDIR" -lpvfs2 -lpthread
if ! "$PERM" "$MNT"; then
  rc=1
fi
# PKI admin may be root.  Time the denial as the mapped docker user.
if [ -n "${PVFS2CERT_FILE:-}" ] && [ -f "$(dirname "$PVFS2CERT_FILE")/docker.pem" ]; then
  "$BINDIR/pvfs2-chmod" 0600 "$MNT/enc-suite/io-perm-timing.bin" 2>/dev/null || true
  if ! PVFS2CERT_FILE="$(dirname "$PVFS2CERT_FILE")/docker.pem" \
       PVFS2KEY_FILE="$(dirname "$PVFS2CERT_FILE")/docker.key" \
       "$PERM" "$MNT/enc-suite/io-perm-timing.bin" deny-only; then
    rc=1
  fi
fi
rm -f "$PERM"

# Independent verification of one rewritten object.
OBJ=$MNT/enc-suite/enc/a
HDR=$("$BINDIR/pvfs2-xattr" -t -k user.ofs.enc.hdr "$OBJ" 2>/dev/null || true)
echo "verify-header=$HDR"
case "$HDR" in
  *OFSENC1\;*) echo "verify-xattr=ok" ;;
  *) echo "FAIL verify xattr header" >&2; rc=1 ;;
esac
RAW=$(mktemp)
PLAIN=$(mktemp)
"$BINDIR/pvfs2-cp" "$OBJ" "$RAW" >/dev/null
if grep -qa 'OFSENC-STORE-MARKER-PLAINTEXT' "$RAW"; then
  echo "FAIL plaintext marker present in raw object" >&2
  rc=1
else
  echo "verify-raw-ciphertext=ok"
fi
"$BINDIR/pvfs2-enc" get --kek-ring "$RING" "$OBJ" "$PLAIN" >/dev/null
if [ "$(cat "$PLAIN")" = "OFSENC-STORE-MARKER-PLAINTEXT" ]; then
  echo "verify-pvfs2-enc-get=ok"
else
  echo "FAIL pvfs2-enc get mismatch" >&2
  rc=1
fi
rm -f "$RAW" "$PLAIN" "$TEST"
exit $rc
