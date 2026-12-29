#!/bin/bash
# Live test: RevokedKeyIDsFile blocks pki-mode user-certificate keys.
# usage: pki-revoke-live.sh <pki-install-prefix> <tcp-port> [ldap-port]
set -u
INST=${1:-/opt/ofs-pki}
PORT=${2:-3434}
LPORT=${3:-$((PORT+1))}
ADM=$INST/bin
export LD_LIBRARY_PATH=$INST/lib
W=/tmp/ofs-pki-revoke-$PORT
rm -rf "$W"
mkdir -p "$W/pki" "$W/ldap/db" "$W/mnt"
T=$W/pki
L=$W/ldap
MNT=$W/mnt
PASS=0
FAIL=0
PID=
SLAPD_PID=

res() {
  if [ "$3" = "$2" ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-70s expect=%-6s got=%s\n" "$r" "$1" "$2" "$3"
}
cleanup() {
  [ -n "${PID:-}" ] && kill "$PID" 2>/dev/null
  [ -n "${SLAPD_PID:-}" ] && kill "$SLAPD_PID" 2>/dev/null
  sleep 1
  pkill -f "$W/fs.conf" 2>/dev/null || true
  pkill -f "$L/slapd.conf" 2>/dev/null || true
}
trap cleanup EXIT

cat > "$L/slapd.conf" <<EOF
include /etc/ldap/schema/core.schema
include /etc/ldap/schema/cosine.schema
include /etc/ldap/schema/inetorgperson.schema
include /etc/ldap/schema/nis.schema
modulepath /usr/lib/ldap
moduleload back_mdb
pidfile $L/slapd.pid
database mdb
maxsize 10485760
suffix "dc=ofs,dc=test"
directory $L/db
access to * by * read
EOF
user() {
  printf 'dn: cn=%s,ou=people,dc=ofs,dc=test\nobjectClass: inetOrgPerson\nobjectClass: posixAccount\ncn: %s\nsn: %s\nuid: %s\nuidNumber: %s\ngidNumber: %s\nhomeDirectory: /nonexistent\n\n' \
    "$1" "$1" "$1" "$1" "$2" "$3"
}
{
  printf 'dn: dc=ofs,dc=test\nobjectClass: dcObject\nobjectClass: organization\no: ofs-test\ndc: ofs\n\n'
  printf 'dn: ou=people,dc=ofs,dc=test\nobjectClass: organizationalUnit\nou: people\n\n'
  user ofs-usera 5001 5001
  user ofs-userb 5002 5002
  user ofs-admin 0 0
} > "$L/users.ldif"
slapadd -f "$L/slapd.conf" -l "$L/users.ldif" >"$L/slapadd.log" 2>&1 || { echo FAIL slapadd; cat "$L/slapadd.log"; exit 2; }
slapd -f "$L/slapd.conf" -h "ldap://127.0.0.1:$LPORT/"
for i in $(seq 1 25); do [ -f "$L/slapd.pid" ] && break; sleep 0.2; done
SLAPD_PID=$(cat "$L/slapd.pid" 2>/dev/null || true)

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
  -subj "/O=ofs-test/CN=ofs-ca" -addext basicConstraints=critical,CA:TRUE \
  -addext keyUsage=critical,keyCertSign,cRLSign \
  -keyout "$T/ca.key" -out "$T/ca.pem" >/dev/null 2>&1
ucert() {
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/O=ofs-test/CN=$1" \
    -keyout "$T/$1.key" -out "$T/$1.csr" >/dev/null 2>&1
  openssl x509 -req -in "$T/$1.csr" -CA "$T/ca.pem" -CAkey "$T/ca.key" -CAcreateserial \
    -days 1 -out "$T/$1.pem" >/dev/null 2>&1
  chmod 600 "$T/$1.key"
}
ucert ofs-usera
ucert ofs-userb
ucert ofs-admin
openssl genpkey -algorithm ED25519 -out "$T/server.key" 2>/dev/null
chmod 600 "$T/server.key"
{ echo "S:localhost"; openssl pkey -in "$T/server.key" -pubout 2>/dev/null; } > "$T/keystore"
kid() { openssl pkey -in "$1" -pubout -outform DER 2>/dev/null | openssl dgst -sha256 -binary | head -c16 | od -An -tx1 | tr -d ' \n'; }
KIDA=$(kid "$T/ofs-usera.key")

echo "tcp://localhost:$PORT/orangefs $MNT pvfs2 defaults 0 0" > "$W/tab"
export PVFS2TAB_FILE=$W/tab
perl "$ADM/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$PORT" \
  --ioservers localhost --metaservers localhost --storage "$W/data" --metadata "$W/meta" \
  --logfile "$W/server.log" --cafile "$T/ca.pem" --serverkey "$T/server.key" \
  --ldaphosts "ldap://127.0.0.1:$LPORT" --ldapsearchroot "ou=people,dc=ofs,dc=test" \
  "$W/fs.conf" < /dev/null || exit 2
sed -i -E 's/^(\s*)CAFile /\1TrustStore /' "$W/fs.conf"
sed -i "/<Security>/a\\        KeyStore $T/keystore" "$W/fs.conf"
sed -i "/<Security>/a\\        AdminIssuers /O=ofs-test/CN=ofs-admin" "$W/fs.conf"
sed -i "/<Security>/a\\        CryptoProfile modern" "$W/fs.conf"
RF=$W/revoked-kids
printf '# revoked user-certificate key ids\n' > "$RF"
sed -i "/<Security>/a\\        RevokedKeyIDsFile $RF" "$W/fs.conf"

"$INST/sbin/pvfs2-server" "$W/fs.conf" -f -a localhost >"$W/mkfs.log" 2>&1
"$INST/sbin/pvfs2-server" "$W/fs.conf" -a localhost -p "$W/server.pid" >/dev/null 2>&1
sleep 1
PID=$(cat "$W/server.pid" 2>/dev/null || true)
alive() { [ -n "${PID:-}" ] && kill -0 "$PID" 2>/dev/null && echo ok || echo dead; }
res "pki server started" ok "$(alive)"
[ "$(alive)" = ok ] || { tail -30 "$W/server.log"; exit 1; }

as() { local cn=$1; shift; PVFS2CERT_FILE=$T/$cn.pem PVFS2KEY_FILE=$T/$cn.key "$@"; }
head -c 200000 /dev/urandom > "$W/in.bin"
io() {
  local cn=$1 want=$2 label=$3
  local f=$MNT/d/f$RANDOM got=deny
  if as "$cn" "$ADM/pvfs2-cp" "$W/in.bin" "$f" >/dev/null 2>&1 &&
     as "$cn" "$ADM/pvfs2-cp" "$f" "$W/out.bin" >/dev/null 2>&1 &&
     cmp -s "$W/in.bin" "$W/out.bin" && as "$cn" "$ADM/pvfs2-ls" "$MNT/d" >/dev/null 2>&1
  then got=ok; fi
  rm -f "$W/out.bin"
  res "$label" "$want" "$got"
}

as ofs-admin "$ADM/pvfs2-mkdir" "$MNT/d" >/dev/null 2>&1
as ofs-admin "$ADM/pvfs2-chmod" 777 "$MNT/d" >/dev/null 2>&1
io ofs-usera ok "user A I/O before revocation"
io ofs-userb ok "user B I/O before revocation"
as ofs-usera "$ADM/pvfs2-ls" "$MNT/d" >/dev/null 2>&1

echo "$KIDA   # user A certificate key" >> "$RF"
kill -HUP "$PID"
sleep 1
res "reload OK after adding user A kid" ok "$(grep 'Security: reload' "$W/server.log" | tail -1 | grep -q 'reload OK' && echo ok || echo no)"
io ofs-usera deny "user A I/O after RevokedKeyIDsFile + SIGHUP"
res "user A pvfs2-ls rejected after revocation" nonzero "$(as ofs-usera "$ADM/pvfs2-ls" "$MNT/d" >/dev/null 2>&1 && echo 0 || echo nonzero)"
io ofs-userb ok "user B still works after A is revoked"

kill "$PID"; sleep 1
"$INST/sbin/pvfs2-server" "$W/fs.conf" -a localhost -p "$W/server.pid" >/dev/null 2>&1
sleep 1
PID=$(cat "$W/server.pid")
io ofs-usera deny "user A rejected after restart with kid in file"
io ofs-userb ok "user B works after restart"

echo "pki-revoke-live: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
