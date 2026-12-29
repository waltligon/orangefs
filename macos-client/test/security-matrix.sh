#!/bin/bash
# Security-mode matrix for the Mac bridge: none, key (each signing
# algorithm), and pki (including CA reload), plus negative cases.
# Rebuilds OrangeFS into separate prefixes. Leaves the key-mode install
# at /opt/orangefs when it finishes a key section only if OFS_SEC_ONLY=key.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
SRC="$(cd "$HERE/../.." && pwd)"
unset PVFS2CERT_FILE PVFS2KEY_FILE OFS_CLIENT_CERT OFS_CLIENT_KEY OFS_ISSUER_HOST OFS_NO_SECURITY
PASS=0
FAIL=0
pass() { echo "PASS $*"; PASS=$((PASS+1)); }
fail() { echo "FAIL $*"; FAIL=$((FAIL+1)); }

probe() { # label expect conf
  local label="$1" expect="$2" conf="$3"
  if OFS_SEC_LIVE=1 OFS_SEC_EXPECT="$expect" OFS_SEC_LABEL="$label" OFS_ENC_CONF="$conf" \
      cargo test --release --features orangefs --test sec_probe -- --nocapture \
      > /tmp/ofs-sec-probe.log 2>&1; then
    pass "$label"
  else
    fail "$label"
    tail -20 /tmp/ofs-sec-probe.log || true
  fi
}

write_conf() { # path key cert alg ttl refresh [issuer]
  local path="$1" key="$2" cert="$3" alg="$4" ttl="$5" refresh="$6"
  local issuer="${7:-${OFS_ISSUER_HOST:-$(hostname -s)}}"
  {
    echo "listen = 127.0.0.1:0"
    echo "uid = $(id -u)"
    echo "gid = $(id -g)"
    [ -n "$key" ] && echo "client_key = $key"
    [ -n "$cert" ] && echo "client_cert = $cert"
    echo "issuer_host = $issuer"
    [ -n "$alg" ] && echo "signing_alg = $alg"
    echo "cred_ttl = $ttl"
    echo "cred_refresh = $refresh"
    echo "[export fs1]"
    echo "backend = orangefs"
    echo "tabfile = $PVFS2TAB_FILE"
    echo "fs = /mnt/orangefs"
  } > "$path"
}

build_mode() { # mode prefix
  local mode="$1" prefix="$2"
  cd "$SRC"
  make clean >/dev/null 2>&1 || true
  ./configure --prefix="$prefix" --enable-shared --enable-security="$mode" \
    --disable-usrint --disable-karma >/tmp/ofs-conf-$mode.log
  make -j"$(nproc)" >/tmp/ofs-make-$mode.log
  sudo make install >/tmp/ofs-inst-$mode.log
  sudo ldconfig
}

kid() {
  openssl pkey -in "$1" -pubout -outform DER 2>/dev/null \
    | openssl dgst -sha256 -binary | head -c16 | od -An -tx1 | tr -d ' \n'
}

# ---------- key mode, current install ----------
if [ "${OFS_SEC_SKIP_KEY:-}" != 1 ]; then
  PREFIX=/opt/orangefs
  export OFS_PREFIX="$PREFIX" LD_LIBRARY_PATH="$PREFIX/lib"
  unset OFS_NO_SECURITY
  build_mode key "$PREFIX"
  eval "$("$HERE/setup-orangefs.sh" | sed -n 's/^\(PVFS2TAB_FILE\|OFS_CLIENT_KEY\|OFS_ISSUER_HOST\)=/export \1=/p')"
  export PVFS2TAB_FILE OFS_CLIENT_KEY OFS_ISSUER_HOST
  cd "$HERE/../ofs-mac-nfs"
  OFS_PREFIX="$PREFIX" OFS_SRC="$SRC" cargo build --release --features orangefs >/tmp/ofs-mac-build.log

  W=/tmp/ofs-sec-key
  rm -rf "$W"; mkdir -p "$W"
  # one key per algorithm, all trusted by the running server
  declare -A KEYS
  gen() { # name openssl-args...
    local name="$1"; shift
    openssl genpkey "$@" -out "$W/$name.key" >/dev/null 2>&1
    chmod 600 "$W/$name.key"
    KEYS[$name]="$W/$name.key"
  }
  gen ed25519 -algorithm ED25519
  gen p256 -algorithm EC -pkeyopt ec_paramgen_curve:P-256
  gen p384 -algorithm EC -pkeyopt ec_paramgen_curve:P-384
  gen rsa -algorithm RSA -pkeyopt rsa_keygen_bits:2048

  KS=/tmp/ofs-mac-ci/keys/keystore
  {
    echo "S:localhost"
    openssl rsa -in /tmp/ofs-mac-ci/keys/serverkey.pem -pubout 2>/dev/null
    echo "C:${OFS_ISSUER_HOST}"
    openssl rsa -in "$OFS_CLIENT_KEY" -pubout 2>/dev/null
    for n in ed25519 p256 p384 rsa; do
      echo "C:$n"
      openssl pkey -in "$W/$n.key" -pubout 2>/dev/null
    done
  } > "$KS"
  chmod 600 "$KS"
  kill "$(cat /tmp/ofs-mac-ci/server.pid)" || true
  sleep 0.4
  "$PREFIX/sbin/pvfs2-server" /tmp/ofs-mac-ci/fs.conf -a localhost
  sleep 1
  pidof pvfs2-server > /tmp/ofs-mac-ci/server.pid

  for spec in "ed25519 ed25519" "p256 ecdsa-p256-sha256" "p384 ecdsa-p384-sha384" "rsa rsa-pss-sha256" "rsa rsa-pss-sha384"; do
    set -- $spec
    write_conf "$W/$1-$2.conf" "${KEYS[$1]}" "" "$2" 3600 true "$1"
    probe "key $2" ok "$W/$1-$2.conf"
  done
  write_conf "$W/rsa-default.conf" "$OFS_CLIENT_KEY" "" "" 3600 true
  probe "key default rsa client" ok "$W/rsa-default.conf"

  # wrong key
  openssl genpkey -algorithm ED25519 -out "$W/wrong.key" >/dev/null 2>&1
  chmod 600 "$W/wrong.key"
  write_conf "$W/wrong.conf" "$W/wrong.key" "" ed25519 3600 true
  probe "key wrong key" deny "$W/wrong.conf"

  # expired credential, no refresh
  write_conf "$W/expired.conf" "$OFS_CLIENT_KEY" "" "" 0 false
  probe "key expired credential" deny "$W/expired.conf"

  # revoked key
  RK="$W/revoked"
  : > "$RK"
  if ! grep -q RevokedKeyIDsFile /tmp/ofs-mac-ci/fs.conf; then
    sed -i "/<Security>/a\\        RevokedKeyIDsFile $RK" /tmp/ofs-mac-ci/fs.conf
  fi
  echo "$(kid "${KEYS[ed25519]}")" > "$RK"
  kill "$(cat /tmp/ofs-mac-ci/server.pid)" || true
  sleep 0.5
  "$PREFIX/sbin/pvfs2-server" /tmp/ofs-mac-ci/fs.conf -a localhost
  sleep 1
  pidof pvfs2-server > /tmp/ofs-mac-ci/server.pid
  write_conf "$W/revoked.conf" "${KEYS[ed25519]}" "" ed25519 3600 true ed25519
  probe "key revoked key" deny "$W/revoked.conf"
  write_conf "$W/still.conf" "${KEYS[p256]}" "" ecdsa-p256-sha256 3600 true p256
  probe "key unrevoked sibling key" ok "$W/still.conf"

  echo "--- encryption matrix in key mode ---"
  bash "$HERE/enc-matrix.sh" && pass "encryption matrix key" || fail "encryption matrix key"
fi

# ---------- none ----------
if [ "${OFS_SEC_SKIP_NONE:-}" != 1 ]; then
  echo "--- building security=none ---"
  build_mode none /opt/orangefs-none
  PREFIX=/opt/orangefs-none
  export OFS_PREFIX="$PREFIX" LD_LIBRARY_PATH="$PREFIX/lib" OFS_NO_SECURITY=1
  eval "$("$HERE/setup-orangefs.sh" | sed -n 's/^\(PVFS2TAB_FILE\|OFS_CLIENT_KEY\|OFS_ISSUER_HOST\)=/export \1=/p')"
  # A none-mode server ignores the keystore; drop the client key so the
  # bridge issues an unsigned credential.
  unset OFS_CLIENT_KEY
  cd "$HERE/../ofs-mac-nfs"
  OFS_NO_SECURITY=1 OFS_PREFIX="$PREFIX" OFS_SRC="$SRC" cargo build --release --features orangefs >/tmp/ofs-mac-build-none.log
  write_conf /tmp/ofs-none.conf "" "" "" 3600 true
  probe "none unsigned credential" ok /tmp/ofs-none.conf
  bash "$HERE/enc-matrix.sh" && pass "encryption matrix none" || fail "encryption matrix none"
fi

# ---------- pki ----------
if [ "${OFS_SEC_SKIP_PKI:-}" != 1 ]; then
  unset OFS_NO_SECURITY
  echo "--- building security=pki ---"
  build_mode pki /opt/orangefs-pki
  PREFIX=/opt/orangefs-pki
  export OFS_PREFIX="$PREFIX" LD_LIBRARY_PATH="$PREFIX/lib"
  cd "$HERE/../ofs-mac-nfs"
  OFS_PREFIX="$PREFIX" OFS_SRC="$SRC" cargo build --release --features orangefs >/tmp/ofs-mac-build-pki.log

  W=/tmp/ofs-sec-pki
  rm -rf "$W"; mkdir -p "$W/ldap/db" "$W/pki"
  LPORT=3389
  PORT=3336
  cat > "$W/ldap/slapd.conf" <<EOF
include /etc/ldap/schema/core.schema
include /etc/ldap/schema/cosine.schema
include /etc/ldap/schema/inetorgperson.schema
include /etc/ldap/schema/nis.schema
modulepath /usr/lib/ldap
moduleload back_mdb
pidfile $W/ldap/slapd.pid
database mdb
maxsize 10485760
suffix "dc=ofs,dc=test"
directory $W/ldap/db
access to * by * read
EOF
  cat > "$W/ldap/users.ldif" <<EOF
dn: dc=ofs,dc=test
objectClass: dcObject
objectClass: organization
o: ofs-test
dc: ofs

dn: ou=people,dc=ofs,dc=test
objectClass: organizationalUnit
ou: people

dn: cn=ofs-user,ou=people,dc=ofs,dc=test
objectClass: inetOrgPerson
objectClass: posixAccount
cn: ofs-user
sn: ofs-user
uid: ofs-user
uidNumber: 5001
gidNumber: 5001
homeDirectory: /nonexistent
EOF
  slapadd -f "$W/ldap/slapd.conf" -l "$W/ldap/users.ldif" >"$W/ldap/slapadd.log" 2>&1
  slapd -f "$W/ldap/slapd.conf" -h "ldap://127.0.0.1:$LPORT/"
  sleep 1

  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
    -subj "/O=ofs-test/CN=ofs-ca-a" -addext basicConstraints=critical,CA:TRUE \
    -keyout "$W/pki/ca-a.key" -out "$W/pki/ca-a.pem" >/dev/null 2>&1
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
    -subj "/O=ofs-test/CN=ofs-ca-b" -addext basicConstraints=critical,CA:TRUE \
    -keyout "$W/pki/ca-b.key" -out "$W/pki/ca-b.pem" >/dev/null 2>&1
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/O=ofs-test/CN=ofs-user" \
    -keyout "$W/pki/user.key" -out "$W/pki/user.csr" >/dev/null 2>&1
  openssl x509 -req -in "$W/pki/user.csr" -CA "$W/pki/ca-a.pem" -CAkey "$W/pki/ca-a.key" \
    -CAcreateserial -days 1 -out "$W/pki/user.pem" >/dev/null 2>&1
  chmod 600 "$W/pki/user.key"
  openssl genpkey -algorithm ED25519 -out "$W/pki/server.key" >/dev/null 2>&1
  chmod 600 "$W/pki/server.key"
  { echo "S:localhost"; openssl pkey -in "$W/pki/server.key" -pubout; } > "$W/pki/keystore"
  cp "$W/pki/ca-a.pem" "$W/pki/trust.pem"

  "$PREFIX/bin/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$PORT" \
    --ioservers localhost --metaservers localhost --storage "$W/storage" \
    --logfile "$W/server.log" --cafile "$W/pki/trust.pem" --serverkey "$W/pki/server.key" \
    --ldaphosts "ldap://127.0.0.1:$LPORT" --ldapsearchroot "ou=people,dc=ofs,dc=test" \
    "$W/fs.conf" </dev/null
  sed -i -E 's/^(\s*)CAFile /\1TrustStore /' "$W/fs.conf"
  sed -i "/<Security>/a\\        KeyStore $W/pki/keystore" "$W/fs.conf"
  mkdir -p "$W/storage"
  echo "tcp://127.0.0.1:$PORT/orangefs /mnt/orangefs pvfs2 default 0 0" > "$W/tab"
  export PVFS2TAB_FILE="$W/tab"
  "$PREFIX/sbin/pvfs2-server" "$W/fs.conf" -a localhost -f
  "$PREFIX/sbin/pvfs2-server" "$W/fs.conf" -a localhost -p "$W/server.pid"
  sleep 1

  export OFS_CLIENT_KEY="$W/pki/user.key" OFS_CLIENT_CERT="$W/pki/user.pem" OFS_ISSUER_HOST=localhost
  write_conf "$W/ok.conf" "$W/pki/user.key" "$W/pki/user.pem" ecdsa-p256-sha256 3600 true
  probe "pki trusted user certificate" ok "$W/ok.conf"

  # untrusted CA
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/O=ofs-test/CN=ofs-user" \
    -keyout "$W/pki/userb.key" -out "$W/pki/userb.csr" >/dev/null 2>&1
  openssl x509 -req -in "$W/pki/userb.csr" -CA "$W/pki/ca-b.pem" -CAkey "$W/pki/ca-b.key" \
    -CAcreateserial -days 1 -out "$W/pki/userb.pem" >/dev/null 2>&1
  chmod 600 "$W/pki/userb.key"
  write_conf "$W/badca.conf" "$W/pki/userb.key" "$W/pki/userb.pem" ecdsa-p256-sha256 3600 true
  probe "pki certificate from untrusted CA" deny "$W/badca.conf"

  # CA reload: trust CA B, then the previously rejected certificate works
  cat "$W/pki/ca-a.pem" "$W/pki/ca-b.pem" > "$W/pki/trust.pem"
  kill -HUP "$(cat "$W/server.pid")"
  sleep 1
  probe "pki CAFile reload accepts newly trusted CA" ok "$W/badca.conf"

  write_conf "$W/expired.conf" "$W/pki/user.key" "$W/pki/user.pem" ecdsa-p256-sha256 0 false
  probe "pki expired credential" deny "$W/expired.conf"

  export PVFS2CERT_FILE="$W/pki/user.pem" PVFS2KEY_FILE="$W/pki/user.key"
  bash "$HERE/enc-matrix.sh" && pass "encryption matrix pki" || fail "encryption matrix pki"
  unset PVFS2CERT_FILE PVFS2KEY_FILE
  kill "$(cat "$W/ldap/slapd.pid")" 2>/dev/null || true
  kill "$(cat "$W/server.pid")" 2>/dev/null || true
fi

# restore key-mode install for later jobs
if [ "${OFS_SEC_RESTORE_KEY:-1}" = 1 ]; then
  unset OFS_NO_SECURITY
  build_mode key /opt/orangefs
fi

echo "SECURITY SUMMARY pass=$PASS fail=$FAIL"
[ "$FAIL" -eq 0 ]
