#!/bin/bash
# LDAP lookup against a local slapd.  slapd is started by this script.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release"
OUT="${KEYSVC_LDAP_OUT:-/tmp/ofs-keysvc-ldap}"
rm -rf "$OUT"; mkdir -p "$OUT/ldap" "$OUT/store" "$OUT/audit"
cd "$OUT"
pass=0; fail=0
ok(){ echo "PASS $1"; pass=$((pass+1)); }
bad(){ echo "FAIL $1"; fail=$((fail+1)); }

PATH="$PATH:/usr/sbin:/sbin"
if ! command -v slapd >/dev/null || ! command -v slapadd >/dev/null; then
  echo "SKIP ldap: slapd is not installed"
  exit 0
fi

# Minimal slapd config.  The directory admin password is generated per run.
LDAP_PW="$(openssl rand -hex 16)"
mkdir -p ldap/db
cat > ldap/slapd.conf << EOF
include /etc/ldap/schema/core.schema
include /etc/ldap/schema/cosine.schema
include /etc/ldap/schema/nis.schema
include /etc/ldap/schema/inetorgperson.schema
modulepath /usr/lib/ldap
moduleload back_mdb
pidfile $OUT/ldap/slapd.pid
argsfile $OUT/ldap/slapd.args
database mdb
maxsize 10485760
suffix "dc=example,dc=org"
rootdn "cn=admin,dc=example,dc=org"
rootpw $LDAP_PW
directory $OUT/ldap/db
EOF
cat > ldap/data.ldif << EOF
dn: dc=example,dc=org
objectClass: dcObject
objectClass: organization
o: example
dc: example

dn: cn=writer-a,dc=example,dc=org
objectClass: inetOrgPerson
objectClass: posixAccount
cn: writer-a
sn: writer
uid: writer-a
uidNumber: 2001
gidNumber: 2001
homeDirectory: /tmp
EOF
slapadd -f ldap/slapd.conf -l ldap/data.ldif >/dev/null
slapd -f "$OUT/ldap/slapd.conf" -h "ldap://127.0.0.1:1389"
sleep 0.4
if ! ldapsearch -x -H ldap://127.0.0.1:1389 -b dc=example,dc=org "(cn=writer-a)" uidNumber | grep -q 2001; then
  echo "FAIL slapd did not serve the test entry"
  kill "$(cat ldap/slapd.pid)" 2>/dev/null || true
  exit 1
fi

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout ca.key -out ca.pem -days 2 -nodes -subj "/CN=ldap-ca" >/dev/null 2>&1
mkcert() {
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout "$1.key" -out "$1.csr" -nodes -subj "/CN=$2" >/dev/null 2>&1
  openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -out "$1.pem" -days 2 \
    -extfile <(printf "subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n") >/dev/null 2>&1
}
mkcert server server-a
mkcert replica replica-a
mkcert writer writer-a
mkcert inject 'writer-a)(cn=*'
mkcert admin admin-a
head -c 32 /dev/urandom > root.key; chmod 600 root.key
# identity map is a fallback; LDAP is authoritative when configured
echo "admin-a 1 1" > ids.map
echo "7 org/data readers=2001 writers=2001" > policy.txt
APIN=$(openssl x509 -in admin.pem -outform DER | sha256sum | awk '{print $1}')
RPIN=$(openssl x509 -in replica.pem -outform DER | sha256sum | awk '{print $1}')
cat > keyd.toml << EOF
listen = "127.0.0.1:19710"
raft_listen = "127.0.0.1:20710"
cert = "$OUT/server.pem"
key = "$OUT/server.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
audit_log = "$OUT/audit/audit.log"
admin_pins = ["$APIN"]
replica_cert = "$OUT/replica.pem"
replica_key = "$OUT/replica.key"
replica_pins = ["$RPIN"]
[ldap]
url = "ldap://127.0.0.1:1389"
search_root = "dc=example,dc=org"
timeout_ms = 2000
max_staleness_ms = 30000
[storage]
kind = "standalone"
path = "$OUT/store"
EOF
cat > admin.toml << EOF
servers = ["127.0.0.1:19710"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/admin.pem"
key = "$OUT/admin.key"
dek_ttl_ms = 0
EOF
cat > writer.toml << EOF
servers = ["127.0.0.1:19710"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/writer.pem"
key = "$OUT/writer.key"
dek_ttl_ms = 0
EOF
cat > inject.toml << EOF
servers = ["127.0.0.1:19710"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/inject.pem"
key = "$OUT/inject.key"
dek_ttl_ms = 0
EOF

"$BIN/ofs-keyd" --config "$OUT/keyd.toml" --bootstrap > keyd.log 2>&1 &
echo $! > keyd.pid
sleep 0.6
CLI="$BIN/ofs-key-cli"
$CLI --config admin.toml rotate --fs 7 --kek org/data >/dev/null
W=$($CLI --config writer.toml create --fs 7 --kek org/data --handle 4)
if echo "$W" | grep -q wrapped; then ok "ldap mapped writer can create"; else bad "ldap mapped writer can create"; cat keyd.log; fi

# filter injection CN must not match writer-a
if $CLI --config inject.toml create --fs 7 --kek org/data --handle 5 >/dev/null 2>&1; then
  bad "ldap filter injection rejected"
else
  ok "ldap filter injection rejected"
fi

# deprovision: delete the LDAP entry while the writer holds an open
# connection; that connection must be cut off, and new connections fail closed
"$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/data --objects 20 --seconds 10 --mode unwrap --concurrency 2 > depro.out 2>&1 &
BP=$!
sleep 2
ldapdelete -x -H ldap://127.0.0.1:1389 -D "cn=admin,dc=example,dc=org" -w "$LDAP_PW" "cn=writer-a,dc=example,dc=org"
sleep 3
if $CLI --config writer.toml create --fs 7 --kek org/data --handle 6 >/dev/null 2>&1; then
  bad "deprovisioned ldap user denied"
else
  ok "deprovisioned ldap user denied"
fi
wait $BP && brc=0 || brc=$?
if [ "$brc" != 0 ] && ! grep -q "mode=unwrap" depro.out; then
  ok "deprovisioned ldap user cut off on an already open connection"
else
  bad "deprovisioned ldap user kept unwrapping on an open connection"
fi

kill "$(cat keyd.pid)" 2>/dev/null || true
pkill -f "slapd -f $OUT/ldap/slapd.conf" 2>/dev/null || true
echo "RESULT pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
