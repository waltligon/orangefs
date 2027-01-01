#!/bin/bash
# Live test: a rotate retry that carries the same request id returns the
# version the original rotate produced, even if single-node ofs-keyd was
# killed and restarted between the two.  Also checks that a retry without an
# id still rotates (old client behaviour).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${BIN:-$ROOT/target/release}"
OUT="${KEYSVC_RID_OUT:-/tmp/ofs-keysvc-rid-test}"
PORT=19543
rm -rf "$OUT"; mkdir -p "$OUT/store" "$OUT/audit"; cd "$OUT"
pass=0; fail=0
ok() { echo "PASS $1"; pass=$((pass+1)); }
bad() { echo "FAIL $1 ${2:-}"; fail=$((fail+1)); }

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout ca.key -out ca.pem -days 2 -nodes -subj "/CN=ofs-key-test-ca" >/dev/null 2>&1
mkcert() {
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout "$1.key" -out "$1.csr" -nodes -subj "/CN=$2" >/dev/null 2>&1
  openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -out "$1.pem" -days 2 \
    -extfile <(printf "subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth") >/dev/null 2>&1
}
mkcert server server-a; mkcert replica replica-0; mkcert admin admin-a
head -c 32 /dev/urandom > root.key; chmod 600 root.key
printf 'admin-a 1000 2000\nreplica-0 0 0\n' > ids.map
printf '7 org/data readers=1000 writers=1000\n' > policy.txt
: > revoked.txt
PINR=$(openssl x509 -in replica.pem -outform DER | sha256sum | awk '{print $1}')
PINA=$(openssl x509 -in admin.pem -outform DER | sha256sum | awk '{print $1}')
cat > keyd.toml << EOF2
listen = "127.0.0.1:$PORT"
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
replica_pins = ["$PINR"]
admin_pins = ["$PINA"]
[storage]
kind = "standalone"
path = "$OUT/store"
EOF2
cat > admin.client.toml << EOF2
servers = ["127.0.0.1:$PORT"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/admin.pem"
key = "$OUT/admin.key"
dek_ttl_ms = 0
dek_cache_max = 8
EOF2

CLI="$BIN/ofs-key-cli"
start() {
  local boot="$1"
  "$BIN/ofs-keyd" --config keyd.toml $boot >> keyd.log 2>&1 &
  echo $! > keyd.pid
  for i in $(seq 1 600); do
    $CLI --config admin.client.toml health >/dev/null 2>&1 && return 0
    kill -0 "$(cat keyd.pid)" 2>/dev/null || break
    sleep 0.1
  done
  echo "keyd did not become healthy"; tail -5 keyd.log; return 1
}
stop_hard() { kill -9 "$(cat keyd.pid)" 2>/dev/null; wait "$(cat keyd.pid)" 2>/dev/null; }
rot() { $CLI --config admin.client.toml rotate --fs 7 --kek "$1" ${2:+--request-id $2} 2>&1; }

start --bootstrap || exit 1
IDA=$(openssl rand -hex 16)
IDB=$(openssl rand -hex 16)

r=$(rot org/data "$IDA"); [ "$r" = "version 1" ] && ok "rotate with id A creates version 1" || bad "rotate with id A creates version 1" "$r"
stop_hard
start "" || exit 1
r=$(rot org/data "$IDA"); [ "$r" = "version 1" ] && ok "retry with id A after kill -9 and restart returns version 1" || bad "retry with id A after kill -9 and restart returns version 1" "$r"
r=$(rot org/data "$IDA"); [ "$r" = "version 1" ] && ok "second retry with id A still returns version 1" || bad "second retry with id A still returns version 1" "$r"
stop_hard
start "" || exit 1
r=$(rot org/data "$IDA"); [ "$r" = "version 1" ] && ok "retry with id A after a second restart returns version 1" || bad "retry with id A after a second restart returns version 1" "$r"
r=$(rot org/data "$IDB"); [ "$r" = "version 2" ] && ok "rotate with new id B creates version 2" || bad "rotate with new id B creates version 2" "$r"
r=$(rot org/data "$IDA"); [ "$r" = "version 1" ] && ok "retry with id A after B returns version 1, not 2 or 3" || bad "retry with id A after B" "$r"
r=$(rot org/data); [ "$r" = "version 3" ] && ok "rotate without id creates version 3" || bad "rotate without id creates version 3" "$r"
r=$(rot org/data); [ "$r" = "version 4" ] && ok "second rotate without id creates version 4 (old client behaviour)" || bad "second rotate without id" "$r"
r=$(rot org/data "$IDB"); [ "$r" = "version 2" ] && ok "retry with id B returns version 2" || bad "retry with id B returns version 2" "$r"
stop_hard
echo "RESULT $pass passed, $fail failed (rotate id restart)"
[ $fail = 0 ]
