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
# crypto-agile signature envelope and kid key ring (stand-alone, OpenSSL only)
SEC="$OBJ/src/common/security"
if [ -f "$SEC/pint-crypto-agile.c" ]; then
  echo "== crypto-agile-test ($OBJ)"
  $CC -g -O1 -Wall -Wextra -Wno-unused-parameter -I"$SEC" \
      "$HERE/crypto-agile-test.c" "$SEC/pint-crypto-agile.c" \
      "$SEC/pint-keyring.c" -o "$OUT/crypto-agile-test" \
      -lcrypto -lpthread || exit 2
  "$OUT/crypto-agile-test" || rc=1
else
  echo "== crypto-agile-test skipped (tree has no pint-crypto-agile.c)"
fi
# optional client-side object encryption (stand-alone, OpenSSL only)
if [ -f "$SEC/pint-crypto-enc.c" ]; then
  echo "== crypto-enc-test ($OBJ)"
  $CC -g -O1 -Wall -Wextra -Wno-unused-parameter -I"$SEC" \
      "$HERE/crypto-enc-test.c" "$SEC/pint-crypto-enc.c" \
      -o "$OUT/crypto-enc-test" -lcrypto || exit 2
  "$OUT/crypto-enc-test" || rc=1
else
  echo "== crypto-enc-test skipped (tree has no pint-crypto-enc.c)"
fi
# pre-consolidation review fixes: issuer roles, capability lifetime
# ceiling, fail-closed issuers, AdminIssuers squash, canonical payloads
if [ -f "$SEC/pint-issuer-policy.c" ]; then
  echo "== panel-fixes-test ($OBJ)"
  $CC -g -O1 -Wall -Wextra -Wno-unused-parameter -I"$SEC" \
      "$HERE/panel-fixes-test.c" "$SEC/pint-crypto-agile.c" \
      "$SEC/pint-keyring.c" "$SEC/pint-issuer-policy.c" \
      -o "$OUT/panel-fixes-test" -lcrypto -lpthread || exit 2
  "$OUT/panel-fixes-test" || rc=1
else
  echo "== panel-fixes-test skipped (tree has no pint-issuer-policy.c)"
fi
# Milestone 3: CryptoProfile presets, key ring references and foreach
if grep -q PINT_sig_policy_from_config "$SEC/pint-crypto-agile.h" 2>/dev/null; then
  echo "== trust-profile-test ($OBJ)"
  $CC -g -O1 -Wall -Wextra -Wno-unused-parameter -I"$SEC" \
      "$HERE/trust-profile-test.c" "$SEC/pint-crypto-agile.c" \
      "$SEC/pint-keyring.c" -o "$OUT/trust-profile-test" \
      -lcrypto -lpthread || exit 2
  "$OUT/trust-profile-test" || rc=1
else
  echo "== trust-profile-test skipped (tree has no CryptoProfile)"
fi
# Milestone 3: TrustStore / CryptoProfile in the configuration parser
if grep -q crypto_profile "$OBJ/src/common/misc/server-config.h" 2>/dev/null; then
  echo "== trust-config-test ($OBJ)"
  $CC -g -O1 -w $INC -D_GNU_SOURCE \
      "$HERE/trust-config-test.c" -o "$OUT/trust-config-test" $LIBS || exit 2
  "$OUT/trust-config-test" || rc=1
else
  echo "== trust-config-test skipped (tree has no TrustStore)"
fi
# Milestone 3: live trust store reload against the real security caches
if [ -f "$SEC/pint-security-policy-server.o" ] &&
   grep -q PINT_security_policy_reload "$SEC/pint-security-policy.h"; then
  echo "== trust-reload-test ($OBJ)"
  RLOBJS=""
  for o in pint-security-policy pint-keyring pint-crypto-agile seccache capcache credcache certcache pint-cert; do
    f="$SEC/$o-server.o"; [ -f "$f" ] && RLOBJS="$RLOBJS $f"
  done
  $CC -g -O1 -w $INC -D_GNU_SOURCE -D__PVFS2_SERVER__ \
      "$HERE/trust-reload-test.c" $RLOBJS -o "$OUT/trust-reload-test" $LIBS || exit 2
  "$OUT/trust-reload-test" || rc=1
else
  echo "== trust-reload-test skipped (no server security objects)"
fi
rm -rf "$OUT"
exit $rc
