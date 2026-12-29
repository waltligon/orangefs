#!/bin/bash
# Pinned key-service benchmark suite.  Raw lines go to stdout.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release"
OUT="${KEYSVC_BENCH_OUT:-/tmp/ofs-keysvc-bench}"
rm -rf "$OUT"; mkdir -p "$OUT/store" "$OUT/audit"
cd "$OUT"

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout ca.key -out ca.pem -days 2 -nodes -subj "/CN=bench-ca" >/dev/null 2>&1
mkcert() {
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout "$1.key" -out "$1.csr" -nodes -subj "/CN=$2" >/dev/null 2>&1
  openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -out "$1.pem" -days 2 \
    -extfile <(printf "subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n") >/dev/null 2>&1
}
mkcert server server-a
mkcert replica replica-a
mkcert admin admin-a
head -c 32 /dev/urandom > root.key; chmod 600 root.key
APIN=$(openssl x509 -in admin.pem -outform DER | sha256sum | awk '{print $1}')
RPIN=$(openssl x509 -in replica.pem -outform DER | sha256sum | awk '{print $1}')

# eight identities and four keys
: > ids.map
: > policy.txt
cfgs=""
for i in 1 2 3 4 5 6 7 8; do
  mkcert "user$i" "user-$i"
  echo "user-$i $((1000+i)) $((2000+i))" >> ids.map
  echo "user$i.pem" >/dev/null
done
echo "admin-a 1 1" >> ids.map
for k in 1 2 3 4; do
  readers=""; writers=""
  for i in 1 2 3 4 5 6 7 8; do
    readers="$readers,$((2000+i))"
    writers="$writers,$((2000+i))"
  done
  echo "7 org/k$k readers=${readers#,} writers=${writers#,}" >> policy.txt
done
echo "7 org/data readers=2001,2002,2003,2004,2005,2006,2007,2008 writers=2001,2002,2003,2004,2005,2006,2007,2008" >> policy.txt

cat > keyd.toml << EOF
listen = "127.0.0.1:19810"
raft_listen = "127.0.0.1:20810"
cert = "$OUT/server.pem"
key = "$OUT/server.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
audit_log = "$OUT/audit/audit.log"
rate_per_sec = 1000000000
rate_burst = 1000000000
admin_pins = ["$APIN"]
replica_cert = "$OUT/replica.pem"
replica_key = "$OUT/replica.key"
replica_pins = ["$RPIN"]
[storage]
kind = "standalone"
path = "$OUT/store"
EOF

client() {
  cat > "$1.toml" << EOF
servers = ["127.0.0.1:19810"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/$2.pem"
key = "$OUT/$2.key"
dek_ttl_ms = 0
pool_size = 4
EOF
}
client admin admin
client writer user1
for i in 1 2 3 4 5 6 7 8; do client "user$i" "user$i"; done
cfgs="user1.toml,user2.toml,user3.toml,user4.toml,user5.toml,user6.toml,user7.toml,user8.toml"

# Pin server to cores 0-1 and generator to cores 2-3 on this 4-core VM.
taskset -c 0-1 "$BIN/ofs-keyd" --config "$OUT/keyd.toml" --bootstrap > keyd.log 2>&1 &
echo $! > keyd.pid
sleep 0.6
CLI="$BIN/ofs-key-cli"
for k in org/data org/k1 org/k2 org/k3 org/k4; do
  $CLI --config admin.toml rotate --fs 7 --kek "$k" >/dev/null
done

cpu_during() {
  # Sample keyd CPU while a background command runs.
  local pid=$1
  shift
  python3 - "$pid" "$@" << 'PY'
import sys, time, subprocess, os
pid=int(sys.argv[1])
cmd=sys.argv[2:]
def ticks(p):
    with open(f"/proc/{p}/stat") as f:
        x=f.read().split()
    return int(x[13])+int(x[14])
hz=os.sysconf("SC_CLK_TCK")
a=ticks(pid); t0=time.time()
r=subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
dt=time.time()-t0
b=ticks(pid)
sys.stdout.write(r.stdout)
print(f"keyd_cpu_cores={(b-a)/hz/dt:.2f} bench_rc={r.returncode}")
sys.exit(r.returncode)
PY
}

rss_kb() { awk '/VmRSS/{print $2}' /proc/$1/status; }

echo "# suite start $(date -u +%FT%TZ) nproc=$(nproc)"
echo "# pin keyd=0-1 bench=2-3"
BENCH=(taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/data --objects 2000 --seconds 3)

echo "== distinct unwrap conc 16"
cpu_during "$(cat keyd.pid)" taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/data --objects 2000 --seconds 3 --mode unwrap --concurrency 16

echo "== same object unwrap conc 16"
"${BENCH[@]}" --mode unwrap --concurrency 16 --same-object

echo "== create distinct conc 16"
"${BENCH[@]}" --mode create --concurrency 16

echo "== batch unwrap 64 conc 8"
"${BENCH[@]}" --mode batch-unwrap --batch 64 --concurrency 8

echo "== pipeline depth 16 conc 4"
"${BENCH[@]}" --mode pipeline --pipeline 16 --concurrency 4

echo "== coalesce conc 16"
"${BENCH[@]}" --mode coalesce --concurrency 16

echo "== many keys: unwrap org/k1"
taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/k1 --objects 500 --seconds 2 --mode unwrap --concurrency 8

echo "== many identities"
taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --mode many-identities --configs "$cfgs" --seconds 2 --fs 7 --kek org/data

echo "== full handshakes sequential"
taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --mode handshake --concurrency 1

echo "== resumed handshakes sequential"
taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --mode handshake-resume --concurrency 1

echo "== concurrent handshakes"
taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --mode handshake-concurrent --concurrency 4

echo "== open loop 20000/s"
taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/data --objects 1000 --mode open-loop --rate 20000 --concurrency 8 --seconds 2
echo "== open loop 40000/s"
taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/data --objects 1000 --mode open-loop --rate 40000 --concurrency 8 --seconds 2

echo "== unpinned 4-core distinct unwrap"
kill "$(cat keyd.pid)" 2>/dev/null || true
sleep 0.2
"$BIN/ofs-keyd" --config "$OUT/keyd.toml" > keyd-unpinned.log 2>&1 &
echo $! > keyd.pid
sleep 0.5
cpu_during "$(cat keyd.pid)" "$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/data --objects 2000 --seconds 3 --mode unwrap --concurrency 16

echo "== idle 200 connections"
rss0=$(rss_kb $(cat keyd.pid))
taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --mode idle --concurrency 200 --seconds 2
rss1=$(rss_kb $(cat keyd.pid))
echo "idle_rss_kb_before=$rss0 after=$rss1 delta_kb=$((rss1-rss0)) per_conn_kb=$(python3 - << PY
print(round(($rss1-$rss0)/200, 2))
PY
)"

echo "== rotation under load"
# background unwrap load, rotate 10 times, report unwrap errors
taskset -c 2-3 "$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/data --objects 500 --seconds 4 --mode unwrap --concurrency 8 > rotate-load.out &
BP=$!
sleep 0.5
rok=0
for i in $(seq 1 10); do
  if $CLI --config admin.toml rotate --fs 7 --kek org/data | grep -q version; then rok=$((rok+1)); fi
done
wait $BP || true
echo "rotate_under_load ok=$rok/10"
cat rotate-load.out

echo "== failover gap"
# one-node service: kill and measure time until a new process serves unwrap
W=$($CLI --config writer.toml create --fs 7 --kek org/data --handle 99)
ver=$(echo "$W" | awk '{print $2}'); wr=$(echo "$W" | awk '{print $4}')
kill -9 "$(cat keyd.pid)"
t0=$(date +%s.%N)
taskset -c 0-1 "$BIN/ofs-keyd" --config "$OUT/keyd.toml" > keyd2.log 2>&1 &
echo $! > keyd.pid
ok=0
for i in $(seq 1 50); do
  if $CLI --config writer.toml unwrap --fs 7 --kek org/data --handle 99 --version "$ver" --wrapped-hex "$wr" >/dev/null 2>&1; then
    ok=1; break
  fi
  sleep 0.05
done
t1=$(date +%s.%N)
echo "failover_gap_s=$(python3 - << PY
print(round($t1-$t0, 3))
PY
) recovered=$ok"
echo "keyd_rss_kb=$(rss_kb $(cat keyd.pid))"
kill "$(cat keyd.pid)" 2>/dev/null || true
echo "# suite end"
