#!/bin/bash
# Three key-service replicas, quorum 2.  Certificates generated at runtime.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release"
OUT=/tmp/ofs-keysvc-quorum
rm -rf "$OUT"; mkdir -p "$OUT"
cd "$OUT"
pass=0; fail=0
ok(){ echo "PASS $1"; pass=$((pass+1)); }
bad(){ echo "FAIL $1"; fail=$((fail+1)); }

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout ca.key -out ca.pem -days 2 -nodes -subj "/CN=q-ca" >/dev/null 2>&1
mkcert() {
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout "$1.key" -out "$1.csr" -nodes -subj "/CN=$2" >/dev/null 2>&1
  openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -out "$1.pem" -days 2 \
    -extfile <(printf "subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n") >/dev/null 2>&1
}
mkcert admin admin-a
mkcert writer writer-a
# pins filled after all replica certs exist
head -c 32 /dev/urandom > root.key; chmod 600 root.key
cat > ids.map << EOF
admin-a 1 1
writer-a 2 2
replica-0 0 0
replica-1 0 0
replica-2 0 0
EOF
echo "7 org/data readers=2 writers=2" > policy.txt

for i in 0 1 2; do
  mkcert "replica-$i" "replica-$i"
done
PINS=""
for i in 0 1 2; do
  h=$(openssl x509 -in "replica-$i.pem" -outform DER | sha256sum | awk '{print $1}')
  PINS="$PINS\"$h\","
done
PINS="[${PINS%,}]"
for i in 0 1 2; do
  mkdir -p "store$i"
  port=$((19500+i))
  rport=$((20500+i))
  peers=""
  pins=""
  for j in 0 1 2; do
    [ "$j" = "$i" ] && continue
    peers="$peers
[[peers]]
id = $j
addr = \"127.0.0.1:$((20500+j))\""
    h=$(openssl x509 -in "replica-$j.pem" -outform DER | sha256sum | awk '{print $1}')
    pins="$pins
[[peer_pins]]
id = $j
pin = \"$h\"
server_name = \"localhost\""
  done
  APIN=$(openssl x509 -in admin.pem -outform DER | sha256sum | awk '{print $1}')
  cat > "keyd$i.toml" << EOF
listen = "127.0.0.1:$port"
raft_listen = "127.0.0.1:$rport"
cert = "$OUT/replica-$i.pem"
key = "$OUT/replica-$i.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
audit_log = "$OUT/audit$i.log"
quorum = 2
replica_id = $i
replica_cert = "$OUT/replica-$i.pem"
replica_key = "$OUT/replica-$i.key"
replica_pins = $PINS
admin_pins = ["$APIN"]
cluster_id = "quorum-test"
$peers
$pins
[storage]
kind = "standalone"
path = "$OUT/store$i"
EOF
  if [ "$i" = 0 ]; then
    "$BIN/ofs-keyd" --config "$OUT/keyd$i.toml" --bootstrap >"log$i" 2>&1 &
  else
    "$BIN/ofs-keyd" --config "$OUT/keyd$i.toml" >"log$i" 2>&1 &
  fi
  echo $! > "pid$i"
done
sleep 3

client() {
  local cert=$1 port=$2
  cat > "$cert.$port.toml" << EOF
servers = ["127.0.0.1:$port"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/$cert.pem"
key = "$OUT/$cert.key"
dek_ttl_ms = 0
EOF
}
client admin 19500
client writer 19500
client writer 19501
client writer 19502
sleep 2

if "$BIN/ofs-key-cli" --config admin.19500.toml rotate --fs 7 --kek org/data | grep -q version; then
  ok "quorum rotate with 3 up"
else
  bad "quorum rotate with 3 up"; cat log0; fi

W=$("$BIN/ofs-key-cli" --config writer.19500.toml create --fs 7 --kek org/data --handle 1 | awk '{print $4}')
# replica 1 and 2 should unwrap the same blob after commit
if "$BIN/ofs-key-cli" --config writer.19501.toml unwrap --fs 7 --kek org/data --handle 1 --version 1 --wrapped-hex "$W" | grep -q ok; then
  ok "replica 1 unwraps committed version"
else
  bad "replica 1 unwraps committed version"
fi

# one server down: rotate still reaches quorum 2
kill "$(cat pid2)" || true
sleep 0.2
if "$BIN/ofs-key-cli" --config admin.19500.toml rotate --fs 7 --kek org/data | grep -q "version 2"; then
  ok "rotate with one replica down"
else
  bad "rotate with one replica down"
fi

# two servers down: rotate must fail
kill "$(cat pid1)" || true
sleep 0.2
if "$BIN/ofs-key-cli" --config admin.19500.toml rotate --fs 7 --kek org/data >/dev/null 2>&1; then
  bad "rotate with two replicas down should fail"
else
  ok "rotate fails with two replicas down"
fi

# restart the two and repair by fetching? they reload local store. replica 1 committed version 2.
# concurrent rotation on a fresh key with all three up
for i in 1 2; do
  "$BIN/ofs-keyd" --config "$OUT/keyd$i.toml" >"log$i" 2>&1 &
  echo $! > "pid$i"
done
sleep 0.4
client admin 19500
set +e
"$BIN/ofs-key-cli" --config admin.19500.toml rotate --fs 7 --kek org/conc > r1.out 2>&1 &
p1=$!
# second proposer on replica 1
client admin 19501
"$BIN/ofs-key-cli" --config admin.19501.toml rotate --fs 7 --kek org/conc > r2.out 2>&1 &
p2=$!
wait $p1; s1=$?
wait $p2; s2=$?
set -e
echo "concurrent rc $s1 $s2"
echo "r1: $(cat r1.out) r2: $(cat r2.out)"
# Concurrent rotates must commit distinct versions.  Same version twice is a failure.
if [ $s1 -eq 0 ] && [ $s2 -eq 0 ]; then
  v1=$(awk '/version/{print $2}' r1.out)
  v2=$(awk '/version/{print $2}' r2.out)
  if [ -n "$v1" ] && [ -n "$v2" ] && [ "$v1" != "$v2" ]; then
    ok "concurrent rotate committed distinct versions $v1 and $v2"
  else
    bad "concurrent rotate produced the same version $v1 $v2"
  fi
elif [ $s1 -eq 0 ] || [ $s2 -eq 0 ]; then
  ok "concurrent rotate: one proposer failed closed"
else
  bad "concurrent rotate: both failed"
fi

kill "$(cat pid0)" "$(cat pid1)" "$(cat pid2)" 2>/dev/null || true
echo "RESULT pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
