#!/bin/bash
# Build and run the security regression tests against a configured and
# built OrangeFS tree (in-tree build).  usage: run-tests.sh <built-tree>
set -u
OBJ=$(cd "$1" && pwd)
HERE=$(cd "$(dirname "$0")" && pwd)
T=$(printenv TMPDIR || echo /tmp)
OUT=$T/ofs-security-regress.$$
mkdir -p "$OUT"
INC="-I$OBJ -I$OBJ/include $(find "$OBJ/src" -type d -printf '-I%p ')"
CC=$(printenv CC || echo gcc)
# the build tree has only the unversioned .so; provide its soname
SONAME=$(objdump -p "$OBJ/lib/libpvfs2.so" | awk '/SONAME/{print $2}')
[ -n "$SONAME" ] && ln -sf "$OBJ/lib/libpvfs2.so" "$OUT/$SONAME"
LIBS="-L$OBJ/lib -Wl,-rpath,$OUT -lpvfs2 -lssl -lcrypto -lpthread -lm -ldl -lrt"
rc=0
# unpatched trees lack the decode bounds; run only the message-level checks
LEGACY=""
grep -q PINT_decode_limit "$OBJ/src/proto/endecode-funcs.h" || LEGACY="-DLEGACY_TREE"

echo "== wire-decode-test ($OBJ)"
$CC -g -O1 -w $INC -D_GNU_SOURCE $LEGACY \
    "$HERE/wire-decode-test.c" -o "$OUT/wire-decode-test" $LIBS || exit 2
"$OUT/wire-decode-test" || rc=1

if [ -f "$OBJ/src/common/security/seccache-server.o" ]; then
  echo "== seccache-test ($OBJ)"
  SECOBJS=""
  for o in seccache capcache credcache certcache cert-util; do
    f="$OBJ/src/common/security/$o-server.o"; [ -f "$f" ] && SECOBJS="$SECOBJS $f"
  done
  CERTDEF=""
  grep -q '^#define ENABLE_SECURITY_CERT 1' "$OBJ/pvfs2-config.h" && CERTDEF="-DTEST_CERT"
  $CC -g -O1 -w $INC -D_GNU_SOURCE -D__PVFS2_SERVER__ $CERTDEF \
      "$HERE/seccache-test.c" $SECOBJS -o "$OUT/seccache-test" $LIBS || exit 2
  "$OUT/seccache-test" || rc=1
else
  echo "== seccache-test skipped (server security caches not built)"
fi
rm -rf "$OUT"
exit $rc
