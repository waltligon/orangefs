#!/bin/bash
# Claimed-behavior tests for the key-service hardening pass.
# Certificates and keys are generated at runtime and never committed.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release"
OUT="${KEYSVC_FEATURE_OUT:-/tmp/ofs-keysvc-feature}"
rm -rf "$OUT"; mkdir -p "$OUT"
cd "$OUT"
pass=0; fail=0
ok(){ echo "PASS $1"; pass=$((pass+1)); }
bad(){ echo "FAIL $1"; fail=$((fail+1)); }

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout ca.key -out ca.pem -days 2 -nodes -subj "/CN=feat-ca" >/dev/null 2>&1
mkcert() {
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout "$1.key" -out "$1.csr" -nodes -subj "/CN=$2" >/dev/null 2>&1
  openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -out "$1.pem" -days 2 \
    -extfile <(printf "subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n") >/dev/null 2>&1
}
mkcert admin admin-a
mkcert writer writer-a
mkcert reader reader-a
mkcert impostor admin-a
head -c 32 /dev/urandom > root.key; chmod 600 root.key
cat > ids.map << EOF
admin-a 1 1
writer-a 2 2
reader-a 3 3
EOF
printf "7 org/data readers=3 writers=2\n7 org/conc readers=3 writers=2\n7 org/lag readers=3 writers=2\n7 org/snap readers=3 writers=2\n" > policy.txt
: > revoked.txt

for i in 0 1 2; do mkcert "replica-$i" "replica-$i"; done
PINS=""
for i in 0 1 2; do
  h=$(openssl x509 -in "replica-$i.pem" -outform DER | sha256sum | awk '{print $1}')
  PINS="$PINS\"$h\","
done
PINS="[${PINS%,}]"
APIN=$(openssl x509 -in admin.pem -outform DER | sha256sum | awk '{print $1}')

start_node() {
  local i=$1 boot=${2:-}
  mkdir -p "store$i"
  local port=$((19600+i)) rport=$((20600+i))
  local peers="" pins=""
  for j in 0 1 2; do
    [ "$j" = "$i" ] && continue
    peers="$peers
[[peers]]
id = $j
addr = \"127.0.0.1:$((20600+j))\""
    h=$(openssl x509 -in "replica-$j.pem" -outform DER | sha256sum | awk '{print $1}')
    pins="$pins
[[peer_pins]]
id = $j
pin = \"$h\"
server_name = \"localhost\""
  done
  cat > "keyd$i.toml" << EOF
listen = "127.0.0.1:$port"
raft_listen = "127.0.0.1:$rport"
cert = "$OUT/replica-$i.pem"
key = "$OUT/replica-$i.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
revocation_file = "$OUT/revoked.txt"
audit_log = "$OUT/audit$i.log"
rate_per_sec = 100000
rate_burst = 100000
replica_id = $i
replica_cert = "$OUT/replica-$i.pem"
replica_key = "$OUT/replica-$i.key"
replica_pins = $PINS
admin_pins = ["$APIN"]
cluster_id = "feature-test"
snapshot_logs = ${SNAP:-200}
$peers
$pins
[storage]
kind = "standalone"
path = "$OUT/store$i"
EOF
  if [ "$boot" = boot ]; then
    "$BIN/ofs-keyd" --config "$OUT/keyd$i.toml" --bootstrap >"log$i" 2>&1 &
  else
    "$BIN/ofs-keyd" --config "$OUT/keyd$i.toml" >"log$i" 2>&1 &
  fi
  echo $! > "pid$i"
}

client() {
  cat > "$1.$2.toml" << EOF
servers = [$3]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/$1.pem"
key = "$OUT/$1.key"
dek_ttl_ms = ${4:-0}
dek_cache_max = 64
pool_size = 2
EOF
}

CLI="$BIN/ofs-key-cli"
start_node 0 boot
start_node 1
start_node 2
sleep 3
ALL='"127.0.0.1:19600","127.0.0.1:19601","127.0.0.1:19602"'
client admin 19600 '"127.0.0.1:19600"'
client admin 19601 '"127.0.0.1:19601"'
client admin all "$ALL"
client writer 19600 '"127.0.0.1:19600"'
client writer all "$ALL"
client reader 19600 '"127.0.0.1:19600"'
client impostor 19600 '"127.0.0.1:19600"'

# bootstrap is one-time
if "$BIN/ofs-keyd" --config "$OUT/keyd0.toml" --bootstrap > boot2.log 2>&1; then
  bad "second bootstrap refused"
else
  ok "second bootstrap refused"
fi

# admin by pin only: same CN, different cert
if $CLI --config impostor.19600.toml rotate --fs 7 --kek org/data >/dev/null 2>&1; then
  bad "admin CN without pin denied"
else
  ok "admin CN without pin denied"
fi

# leader forwarding: rotate via follower
if $CLI --config admin.19601.toml rotate --fs 7 --kek org/data | grep -q version; then
  ok "rotate forwarded from follower"
else
  bad "rotate forwarded from follower"; cat log0 log1
fi

# T1 concurrent rotates with creates; every DEK must unwrap
$CLI --config admin.19600.toml rotate --fs 7 --kek org/conc >/dev/null
: > creates.txt
( for h in $(seq 100 220); do echo "$h $($CLI --config writer.19600.toml create --fs 7 --kek org/conc --handle $h)"; done > creates.txt ) &
CP=$!
for round in 1 2 3 4; do
  P=""
  for k in 1 2 3; do $CLI --config admin.all.toml rotate --fs 7 --kek org/conc > "rot.$round.$k" 2>&1 & P="$P $!"; done
  wait $P
done
wait $CP
lost=0; seen=0
while read -r h rest; do
  ver=$(echo "$rest" | awk '{print $2}')
  wr=$(echo "$rest" | awk '{print $4}')
  [ -n "$wr" ] || continue
  seen=$((seen+1))
  if ! $CLI --config writer.19600.toml unwrap --fs 7 --kek org/conc --handle "$h" --version "$ver" --wrapped-hex "$wr" >/dev/null 2>&1; then
    lost=$((lost+1))
  fi
done < creates.txt
if [ "$seen" -gt 50 ] && [ "$lost" -eq 0 ]; then
  ok "concurrent rotate lost 0 of $seen DEKs"
else
  bad "concurrent rotate lost $lost of $seen DEKs"
fi

# versions returned by concurrent rotates are unique within a round
dup=0
for round in 1 2 3 4; do
  vals=$(awk '/version/{print $2}' rot.$round.* | sort)
  uniq=$(echo "$vals" | uniq | wc -l)
  n=$(echo "$vals" | wc -l)
  if [ "$uniq" -ne "$n" ]; then dup=1; fi
done
[ "$dup" -eq 0 ] && ok "concurrent rotates returned distinct versions" || bad "concurrent rotates returned duplicate versions"

# audit has oid, req, fingerprint
W=$($CLI --config writer.19600.toml create --fs 7 --kek org/data --handle 7)
if grep -q "op=create" audit0.log && grep -q "req=" audit0.log && grep -q "fp=" audit0.log && grep -q "oid=" audit0.log; then
  ok "audit records oid req and fingerprint"
else
  bad "audit records oid req and fingerprint"
fi
if grep -Eq "op=rotate fs=7 kek=org/[a-z]+ ver=[0-9]+ oid=- result=ok req=[0-9]+ fp=[0-9a-f]{64}" audit0.log audit1.log audit2.log; then
  ok "rotate is audited with fs, KEK, committed version, request id and fingerprint"
else
  bad "rotate is audited with fs, KEK, committed version, request id and fingerprint"
fi

# per-item rate limit: restart node 0 alone is not a quorum. Use a one-node cluster.
kill "$(cat pid0)" "$(cat pid1)" "$(cat pid2)" 2>/dev/null || true
sleep 0.3

# kill -9 audit retention on a fresh one-node service
mkdir -p storeA auditA
mkcert serverA server-a
mkcert replicaA replica-a
PINR=$(openssl x509 -in replicaA.pem -outform DER | sha256sum | awk '{print $1}')
cat > keydA.toml << EOF
listen = "127.0.0.1:19610"
raft_listen = "127.0.0.1:20610"
cert = "$OUT/serverA.pem"
key = "$OUT/serverA.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
audit_log = "$OUT/auditA/audit.log"
admin_pins = ["$APIN"]
replica_cert = "$OUT/replicaA.pem"
replica_key = "$OUT/replicaA.key"
replica_pins = ["$PINR"]
rate_per_sec = 100000
rate_burst = 100000
[storage]
kind = "standalone"
path = "$OUT/storeA"
EOF
client admin A '"127.0.0.1:19610"'
client writer A '"127.0.0.1:19610"'
client reader A '"127.0.0.1:19610"' 30000
"$BIN/ofs-keyd" --config "$OUT/keydA.toml" --bootstrap > logA 2>&1 &
echo $! > pidA
sleep 0.6
$CLI --config admin.A.toml rotate --fs 7 --kek org/data >/dev/null
for h in $(seq 1 20); do $CLI --config writer.A.toml create --fs 7 --kek org/data --handle "$h" >/dev/null; done
kill -9 "$(cat pidA)"
lines=$(grep -c "op=create" auditA/audit.log || true)
if [ "$lines" -ge 20 ]; then ok "kill -9 left $lines create audit lines"; else bad "kill -9 left $lines create audit lines"; fi

# per-item rate limit
kill "$(cat pidA)" 2>/dev/null || true
sleep 0.2
sed -i 's/rate_per_sec = 100000/rate_per_sec = 2/; s/rate_burst = 100000/rate_burst = 3/' keydA.toml
"$BIN/ofs-keyd" --config "$OUT/keydA.toml" > logA2 2>&1 &
echo $! > pidA
sleep 0.4
WRAP=$($CLI --config writer.A.toml create --fs 7 --kek org/data --handle 1 | awk '{print $4}')
sleep 1.2
limited=0
for i in 1 2 3 4 5 6; do
  if ! $CLI --config reader.A.toml unwrap --fs 7 --kek org/data --handle 1 --version 1 --wrapped-hex "$WRAP" >/dev/null 2>&1; then
    limited=1
  fi
done
[ "$limited" = 1 ] && ok "rate limit fires after the burst" || bad "rate limit fires after the burst"
# restore a high limit for the cache test
kill "$(cat pidA)" 2>/dev/null || true
sleep 0.2
sed -i 's/rate_per_sec = 2/rate_per_sec = 100000/; s/rate_burst = 3/rate_burst = 100000/' keydA.toml
"$BIN/ofs-keyd" --config "$OUT/keydA.toml" > logA2b 2>&1 &
echo $! > pidA
sleep 0.4

# client cache purge on denial: cache TTL long, then revoke, cached unwrap must fail after denial path
# Use reader with ttl 30s. First unwrap caches. Then revoke. Next unwrap must miss cache and fail.
$CLI --config reader.A.toml unwrap --fs 7 --kek org/data --handle 1 --version 1 --wrapped-hex "$WRAP" >/dev/null
echo reader-a >> revoked.txt
# one-node service polls revocation; also SetRevoked
$CLI --config admin.A.toml set-revoked --ids reader-a >/dev/null || true
sleep 0.3
if $CLI --config reader.A.toml unwrap --fs 7 --kek org/data --handle 1 --version 1 --wrapped-hex "$WRAP" >/dev/null 2>&1; then
  bad "revoked reader denied on a new process (in-process cache purge is fault-test G3)"
else
  ok "revoked reader denied on a new process (in-process cache purge is fault-test G3)"
fi
: > revoked.txt
kill "$(cat pidA)" 2>/dev/null || true

# TLS resumption
"$BIN/ofs-keyd" --config "$OUT/keydA.toml" > logA3 2>&1 &
echo $! > pidA
sleep 0.4
# writer.A client config
$CLI --config writer.A.toml handshake | grep -q "resumed=false" && ok "first handshake is full" || bad "first handshake is full"
"$BIN/ofs-key-bench" --config writer.A.toml --mode handshake-resume --concurrency 1 > resume.out
resumed=$(sed -n 's/.*resumed=\([0-9]*\).*/\1/p' resume.out | head -1)
if [ "${resumed:-0}" -ge 190 ]; then
  ok "handshake resumption $resumed/200"
else
  bad "handshake resumption"
  cat resume.out
fi
kill "$(cat pidA)" 2>/dev/null || true

# three-node lag, snapshot, failover, leader crash
SNAP=40
start_node 0
start_node 1
start_node 2
sleep 3
client admin 19600 '"127.0.0.1:19600"'
client writer 19600 '"127.0.0.1:19600"'
client writer 19602 '"127.0.0.1:19602"'
client writer all "$ALL"
client admin all "$ALL"
$CLI --config admin.19600.toml rotate --fs 7 --kek org/lag >/dev/null
kill -9 "$(cat pid2)"; sleep 0.3
for n in $(seq 1 1000); do $CLI --config admin.all.toml rotate --fs 7 --kek org/lag >/dev/null; done
L=$($CLI --config writer.19600.toml create --fs 7 --kek org/lag --handle 9)
ver=$(echo "$L" | awk '{print $2}'); wr=$(echo "$L" | awk '{print $4}')
start_node 2
caught=0
for t in 1 2 3 4 5 6 7 8 9 10; do
  sleep 1
  if $CLI --config writer.19602.toml unwrap --fs 7 --kek org/lag --handle 9 --version "$ver" --wrapped-hex "$wr" >/dev/null 2>&1; then
    caught=1; break
  fi
done
[ "$caught" = 1 ] && ok "laggard caught up after 1000 missed rotates" || bad "laggard caught up after 1000 missed rotates"

# snapshot install: snapshot_logs=40, another 80 rotates with node 2 down
kill -9 "$(cat pid2)"; sleep 0.3
for n in $(seq 1 80); do $CLI --config admin.all.toml rotate --fs 7 --kek org/snap >/dev/null || $CLI --config admin.19600.toml rotate --fs 7 --kek org/snap >/dev/null; done
S=$($CLI --config writer.19600.toml create --fs 7 --kek org/snap --handle 3)
sver=$(echo "$S" | awk '{print $2}'); swr=$(echo "$S" | awk '{print $4}')
start_node 2
sc=0
for t in 1 2 3 4 5 6 7 8 9 10 11 12; do
  sleep 1
  if $CLI --config writer.19602.toml unwrap --fs 7 --kek org/snap --handle 3 --version "$sver" --wrapped-hex "$swr" >/dev/null 2>&1; then
    sc=1; break
  fi
done
[ "$sc" = 1 ] && ok "catch-up after 80 missed rotates unwraps (a forced snapshot install is asserted in fault-test D)" || bad "catch-up after 80 missed rotates unwraps"

# client failover
W=$($CLI --config writer.19600.toml create --fs 7 --kek org/data --handle 5)
# org/data may not exist on this cluster
if ! echo "$W" | grep -q wrapped; then
  $CLI --config admin.all.toml rotate --fs 7 --kek org/data >/dev/null
  W=$($CLI --config writer.19600.toml create --fs 7 --kek org/data --handle 5)
fi
fver=$(echo "$W" | awk '{print $2}'); fwr=$(echo "$W" | awk '{print $4}')
kill -9 "$(cat pid0)"; sleep 0.4
okc=0
for i in $(seq 1 20); do
  if $CLI --config writer.all.toml unwrap --fs 7 --kek org/data --handle 5 --version "$fver" --wrapped-hex "$fwr" >/dev/null 2>&1; then
    okc=$((okc+1))
  fi
done
[ "$okc" -eq 20 ] && ok "client failover 20/20" || bad "client failover $okc/20"

# rotate with node 0 dead.  A laggard plus leader crash is fault-test D.
rok=0
for i in $(seq 1 20); do
  if $CLI --config admin.all.toml rotate --fs 7 --kek org/data | grep -q version; then rok=1; break; fi
  sleep 0.3
done
[ "$rok" = 1 ] && ok "rotate after leader loss" || bad "rotate after leader loss"

# Idempotent restore of the cluster's own export.  Restore into a fresh
# cluster and a conflicting restore are fault-test E, D2 and G2.
$CLI --config admin.all.toml export --out export.bin
if $CLI --config admin.all.toml restore --input export.bin; then
  ok "idempotent restore of the cluster's own export accepted"
else
  bad "idempotent restore of the cluster's own export accepted"
fi

# cluster-id mismatch
kill "$(cat pid1)" "$(cat pid2)" 2>/dev/null || true
sleep 0.2
sed -i 's/cluster_id = "feature-test"/cluster_id = "other-cluster"/' keyd1.toml
if timeout 3 "$BIN/ofs-keyd" --config "$OUT/keyd1.toml" > log1bad 2>&1; then
  bad "cluster-id mismatch refused"
else
  if grep -q "cluster-id mismatch" log1bad; then
    ok "cluster-id mismatch refused"
  else
    bad "cluster-id mismatch refused"
    cat log1bad
  fi
fi

# pipeline uses persistent connections
# restart a one-node service
"$BIN/ofs-keyd" --config "$OUT/keydA.toml" > logA4 2>&1 &
echo $! > pidA
sleep 0.4
"$BIN/ofs-key-bench" --config writer.A.toml --fs 7 --kek org/data --mode pipeline --pipeline 8 --concurrency 2 --seconds 1 > pipe.out
grep -q "mode=pipeline" pipe.out && ok "pipeline bench ran" || bad "pipeline bench ran"
kill "$(cat pidA)" 2>/dev/null || true

echo "RESULT pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
