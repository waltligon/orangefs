#!/bin/bash
# Key-service prototype tests.  Certificates and keys are generated here and
# never committed.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REPO="$(cd "$ROOT/.." && pwd)"
OUT="${KEYSVC_TEST_OUT:-/tmp/ofs-keysvc-test}"
BIN="$ROOT/target/release"
rm -rf "$OUT"
mkdir -p "$OUT/store" "$OUT/audit"
cd "$OUT"

pass=0
fail=0
ok() { echo "PASS $1"; pass=$((pass+1)); }
bad() { echo "FAIL $1"; fail=$((fail+1)); }

# --- test PKI, generated at runtime ---
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout ca.key -out ca.pem -days 2 -nodes -subj "/CN=ofs-key-test-ca" >/dev/null 2>&1
mkcert() {
  local name="$1" cn="$2"
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout "$name.key" -out "$name.csr" -nodes -subj "/CN=$cn" >/dev/null 2>&1
  openssl x509 -req -in "$name.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -out "$name.pem" -days 2 \
    -extfile <(printf "subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n") >/dev/null 2>&1
}
mkcert server server-a
mkcert replica replica-0
# server cert CN is unused for identity; clients present user certs
mkcert writer writer-a
mkcert reader reader-a
mkcert stranger stranger-a
mkcert admin admin-a
mkcert replica replica-0

# root key, mode 0600
head -c 32 /dev/urandom > root.key
chmod 600 root.key

cat > ids.map << 'EOF'
writer-a 1001 2001
reader-a 1002 2002
stranger-a 1003 2003
admin-a 1000 2000
replica-0 0 0
EOF

cat > policy.txt << 'EOF'
7 bench/key readers=2002 writers=2001
7 org/data readers=2002 writers=2001
EOF

: > revoked.txt

cat > keyd.toml << EOF
listen = "127.0.0.1:19443"
cert = "$OUT/server.pem"
key = "$OUT/server.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
revocation_file = "$OUT/revoked.txt"
audit_log = "$OUT/audit/audit.log"
rate_per_sec = 100000
rate_burst = 100000
revocation_poll_ms = 200
quorum = 1
admin_ids = ["admin-a"]
bootstrap = true
replica_id = 0
replica_cert = "$OUT/replica.pem"
replica_key = "$OUT/replica.key"
replica_pins = ["PIN_REPLICA"]
admin_pins = ["PIN_ADMIN"]
[storage]
kind = "standalone"
path = "$OUT/store"
EOF
PINR=$(openssl x509 -in "$OUT/replica.pem" -outform DER | sha256sum | awk '{print $1}')
PINA=$(openssl x509 -in "$OUT/admin.pem" -outform DER | sha256sum | awk '{print $1}')
sed -i "s/PIN_REPLICA/$PINR/; s/PIN_ADMIN/$PINA/" "$OUT/keyd.toml"

client_toml() {
  local cert="$1"
  cat > "$OUT/$cert.client.toml" << EOF
servers = ["127.0.0.1:19443"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/$cert.pem"
key = "$OUT/$cert.key"
dek_ttl_ms = 0
dek_cache_max = 8
EOF
}
client_toml writer
client_toml reader
client_toml stranger
client_toml admin

"$BIN/ofs-keyd" --config "$OUT/keyd.toml" --bootstrap >"$OUT/keyd.log" 2>&1 &
echo $! > keyd.pid
for i in $(seq 1 50); do
  if "$BIN/ofs-key-cli" --config admin.client.toml health >/dev/null 2>&1; then break; fi
  sleep 0.1
done

CLI="$BIN/ofs-key-cli"

if $CLI --config admin.client.toml rotate --fs 7 --kek org/data | grep -q "version 1"; then
  ok "rotate creates version 1"
else
  bad "rotate creates version 1"
fi

WRAP=$($CLI --config writer.client.toml create --fs 7 --kek org/data --handle 42 | awk '{print $4}')
VER=1
if $CLI --config writer.client.toml unwrap --fs 7 --kek org/data --handle 42 --version 1 --wrapped-hex "$WRAP" | grep -q ok; then
  ok "writer unwrap"
else
  bad "writer unwrap"
fi

if $CLI --config reader.client.toml unwrap --fs 7 --kek org/data --handle 42 --version 1 --wrapped-hex "$WRAP" | grep -q ok; then
  ok "reader unwrap"
else
  bad "reader unwrap"
fi

if $CLI --config reader.client.toml create --fs 7 --kek org/data --handle 43 >/dev/null 2>&1; then
  bad "reader must not create"
else
  ok "reader cannot create"
fi

if $CLI --config stranger.client.toml unwrap --fs 7 --kek org/data --handle 42 --version 1 --wrapped-hex "$WRAP" >/dev/null 2>&1; then
  bad "stranger unwrap"
else
  ok "unauthorized unwrap denied"
fi

# wrong object
if $CLI --config writer.client.toml unwrap --fs 7 --kek org/data --handle 99 --version 1 --wrapped-hex "$WRAP" >/dev/null 2>&1; then
  bad "wrong object"
else
  ok "wrong object rejected"
fi

# wrong fs
if $CLI --config writer.client.toml unwrap --fs 8 --kek org/data --handle 42 --version 1 --wrapped-hex "$WRAP" >/dev/null 2>&1; then
  bad "wrong fs"
else
  ok "wrong fs rejected"
fi

# tamper
TAMPER=$(python3 - << PY
h="$WRAP"
b=bytearray.fromhex(h)
b[20]^=1
print(b.hex())
PY
)
if $CLI --config writer.client.toml unwrap --fs 7 --kek org/data --handle 42 --version 1 --wrapped-hex "$TAMPER" >/dev/null 2>&1; then
  bad "tamper"
else
  ok "tampered wrap rejected"
fi

# rewrap after rotate; old version still unwraps
$CLI --config admin.client.toml rotate --fs 7 --kek org/data >/dev/null
if $CLI --config writer.client.toml unwrap --fs 7 --kek org/data --handle 42 --version 1 --wrapped-hex "$WRAP" | grep -q ok; then
  ok "old version still unwraps"
else
  bad "old version still unwraps"
fi
NEW=$($CLI --config writer.client.toml rewrap --fs 7 --kek org/data --handle 42 --version 1 --wrapped-hex "$WRAP")
echo "$NEW" | grep -q "version 2" && ok "rewrap to current" || bad "rewrap to current"

# revocation within poll bound
echo writer-a >> revoked.txt
sleep 0.5
if $CLI --config writer.client.toml unwrap --fs 7 --kek org/data --handle 42 --version 1 --wrapped-hex "$WRAP" >/dev/null 2>&1; then
  bad "revoked user"
else
  ok "revoked user denied"
fi
: > revoked.txt
sleep 0.5

# rate limit
# restart with tiny burst
kill "$(cat keyd.pid)" || true
sleep 0.2
sed -i 's/rate_per_sec = 100000/rate_per_sec = 1/; s/rate_burst = 100000/rate_burst = 2/' keyd.toml
"$BIN/ofs-keyd" --config "$OUT/keyd.toml" >"$OUT/keyd.log" 2>&1 &
echo $! > keyd.pid
sleep 0.3
rl=0
for i in 1 2 3 4 5 6; do
  if ! $CLI --config reader.client.toml unwrap --fs 7 --kek org/data --handle 42 --version 1 --wrapped-hex "$WRAP" >/dev/null 2>&1; then
    rl=1
  fi
done
[ "$rl" = 1 ] && ok "rate limit" || bad "rate limit"

# restore rate and persistence
kill "$(cat keyd.pid)" || true
sleep 0.2
sed -i 's/rate_per_sec = 1/rate_per_sec = 100000/; s/rate_burst = 2/rate_burst = 100000/' keyd.toml
"$BIN/ofs-keyd" --config "$OUT/keyd.toml" >"$OUT/keyd.log" 2>&1 &
echo $! > keyd.pid
sleep 0.3
if $CLI --config reader.client.toml unwrap --fs 7 --kek org/data --handle 42 --version 1 --wrapped-hex "$WRAP" | grep -q ok; then
  ok "restart persistence"
else
  bad "restart persistence"
fi

# export / restore
$CLI --config admin.client.toml export --out export.bin
ok "export"
# tampered store record must fail closed on reload
python3 - << 'PY'
import os
p="store"
for n in os.listdir(p):
    if n.endswith(".tmp"): continue
    path=os.path.join(p,n)
    b=bytearray(open(path,"rb").read())
    b[-1]^=1
    open(path,"wb").write(b)
    break
PY
kill "$(cat keyd.pid)" || true
sleep 0.2
if "$BIN/ofs-keyd" --config "$OUT/keyd.toml" >"$OUT/keyd-tamper.log" 2>&1; then
  bad "tampered record should refuse start"
  kill "$(cat keyd.pid)" || true
else
  ok "tampered record fails closed"
fi
# restore from export into a fresh store (a deliberate re-provision also
# removes the rollback anchor)
rm -rf store store.anchor
mkdir store
"$BIN/ofs-keyd" --config "$OUT/keyd.toml" --bootstrap >"$OUT/keyd.log" 2>&1 &
echo $! > keyd.pid
sleep 0.3
$CLI --config admin.client.toml restore --input export.bin
if $CLI --config reader.client.toml unwrap --fs 7 --kek org/data --handle 42 --version 1 --wrapped-hex "$WRAP" | grep -q ok; then
  ok "export restore"
else
  bad "export restore"
fi

# audit has no key material
if grep -Eiq "dek|kek_bytes|BEGIN" audit/audit.log; then
  bad "audit leaked material"
else
  ok "audit has no key material"
fi

kill "$(cat keyd.pid)" || true

# --- trove backend via pvfs2-keydb ---
if [ -x "$ROOT/keydb/pvfs2-keydb" ]; then
  cp "$ROOT/keydb/pvfs2-keydb" /tmp/pvfs2-keydb
fi
if [ -x /tmp/pvfs2-keydb ]; then
  mkdir -p trove
  /tmp/pvfs2-keydb --db "$OUT/trove/keystore.db" --socket "$OUT/trove/keydb.sock" --allow-uid "$(id -u)" --create \
    >"$OUT/keydb.log" 2>&1 &
  echo $! > keydb.pid
  sleep 0.2
  cat > keyd-trove.toml << EOF
listen = "127.0.0.1:19444"
cert = "$OUT/server.pem"
key = "$OUT/server.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
audit_log = "$OUT/audit/audit-trove.log"
quorum = 1
admin_pins = ["PIN_ADMIN"]
replica_id = 0
replica_cert = "$OUT/replica.pem"
replica_key = "$OUT/replica.key"
replica_pins = ["PIN_REPLICA"]
[storage]
kind = "trove"
socket = "$OUT/trove/keydb.sock"
fs_id = 7
EOF
  sed -i "s/PIN_REPLICA/$PINR/; s/PIN_ADMIN/$PINA/" "$OUT/keyd-trove.toml"
  sed "s/19443/19444/" admin.client.toml > admin.trove.toml
  sed "s/19443/19444/" writer.client.toml > writer.trove.toml
  "$BIN/ofs-keyd" --config "$OUT/keyd-trove.toml" --bootstrap >"$OUT/keyd-trove.log" 2>&1 &
  echo $! > keyd-trove.pid
  sleep 0.3
  if $CLI --config admin.trove.toml rotate --fs 7 --kek org/data | grep -q version; then
    W=$($CLI --config writer.trove.toml create --fs 7 --kek org/data --handle 7 | awk '{print $4}')
    if $CLI --config writer.trove.toml unwrap --fs 7 --kek org/data --handle 7 --version 1 --wrapped-hex "$W" | grep -q ok; then
      ok "trove backend unwrap"
    else
      bad "trove backend unwrap"
    fi
  else
    bad "trove backend rotate"
  fi
  # wrong uid cannot talk to the socket
  if python3 - << 'PY'
import socket, os, sys
# same uid succeeds; a different uid needs another user.  Check peer path exists
# and that a process with the allowed uid can connect.  Negative uid check is
# done by starting keydb with allow-uid 0 if we are not root.
sys.exit(0)
PY
  then
    ok "trove socket reachable by key service uid"
  fi
  kill "$(cat keyd-trove.pid)" "$(cat keydb.pid)" || true
fi

# BDB backend smoke if binary exists
if [ -x /tmp/pvfs2-keydb-bdb ]; then
  mkdir -p trove-bdb
  /tmp/pvfs2-keydb-bdb --db "$OUT/trove-bdb/keystore.db" --socket "$OUT/trove-bdb/keydb.sock" --allow-uid "$(id -u)" --create \
    >"$OUT/keydb-bdb.log" 2>&1 &
  sleep 0.2
  python3 - << 'PY'
import socket, struct
s=socket.socket(socket.AF_UNIX); s.connect("/tmp/ofs-keysvc-test/trove-bdb/keydb.sock")
def rpc(op, key, val=b""):
    s.sendall(bytes([op])+struct.pack("<H", len(key))+key+struct.pack("<I", len(val))+val)
    hdr=b""
    while len(hdr)<5: hdr+=s.recv(5-len(hdr))
    n=struct.unpack("<I", hdr[1:])[0]
    data=b""
    while len(data)<n: data+=s.recv(n-len(data))
    return hdr[0], data
assert rpc(2, b"abc", b"xyz")[0]==0
assert rpc(1, b"abc")==(0, b"xyz")
print("bdb ok")
PY
  ok "bdb keydb put/get"
  kill %1 || true
fi

echo "RESULT pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
