#!/bin/bash
# Pinned key-service benchmark suite.  Raw lines go to stdout.
# Env: KEYD_CPUS, GEN_CPUS, SECS, REPEAT, KEK_COUNTS (see the run section).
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

# ---------------------------------------------------------------- run
# Pinning: keyd on KEYD_CPUS, generators on GEN_CPUS.  Defaults fit an
# 8-vCPU box.  SECS is the length of each run; REPEAT repeats key runs.
stop_all(){ pkill -f "$OUT/keyd.toml" 2>/dev/null || true; pkill -f "$OUT/c[0-2].toml" 2>/dev/null || true; }
trap stop_all EXIT
KEYD_CPUS="${KEYD_CPUS:-0-3}"
GEN_CPUS="${GEN_CPUS:-4-7}"
SECS="${SECS:-10}"
REPEAT="${REPEAT:-2}"
KEK_COUNTS="${KEK_COUNTS:-1000 10000 30000}"
taskset -c "$KEYD_CPUS" "$BIN/ofs-keyd" --config "$OUT/keyd.toml" --bootstrap > keyd.log 2>&1 &
echo $! > keyd.pid
sleep 0.6
CLI="$BIN/ofs-key-cli"
for k in org/data org/k1 org/k2 org/k3 org/k4; do
  $CLI --config admin.toml rotate --fs 7 --kek "$k" >/dev/null
done

cpu_during() {
  # Sample keyd CPU while a command runs.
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
G() { taskset -c "$GEN_CPUS" "$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/data --objects 2000 "$@"; }

echo "# suite start $(date -u +%FT%TZ) nproc=$(nproc) load=$(cut -d' ' -f1-3 /proc/loadavg)"
echo "# pin keyd=$KEYD_CPUS generators=$GEN_CPUS secs=$SECS repeat=$REPEAT"

for r in $(seq 1 "$REPEAT"); do
  echo "== Op::Unwrap closed loop, conc 16, run $r"
  cpu_during "$(cat keyd.pid)" taskset -c "$GEN_CPUS" "$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/data --objects 2000 --seconds "$SECS" --mode unwrap --concurrency 16
done
echo "== create distinct, conc 16"
G --seconds "$SECS" --mode create --concurrency 16
for r in $(seq 1 "$REPEAT"); do
  echo "== batch unwrap 64, conc 8, run $r"
  G --seconds "$SECS" --mode batch-unwrap --batch 64 --concurrency 8
done
echo "== coalesced get_dek, conc 16"
G --seconds "$SECS" --mode coalesce --concurrency 16
for rate in 20000 40000 60000; do
  for r in $(seq 1 "$REPEAT"); do
    echo "== open loop $rate/s, single unwraps, run $r"
    cpu_during "$(cat keyd.pid)" taskset -c "$GEN_CPUS" "$BIN/ofs-key-bench" --config writer.toml --fs 7 --kek org/data --objects 2000 --seconds "$SECS" --mode open-loop --rate "$rate" --concurrency 4
  done
done
for rate in 3125 6250; do
  echo "== open loop $rate batches/s x 64 = $((rate*64)) keys/s"
  G --seconds "$SECS" --mode open-loop --rate "$rate" --batch 64 --concurrency 4
done

multi() { # procs mode extra...
  local n=$1; shift
  local pids=""
  for i in $(seq 1 "$n"); do
    taskset -c "$GEN_CPUS" "$BIN/ofs-key-bench" --config "user$i.toml" --fs 7 --kek org/data --objects 500 --seconds "$SECS" "$@" > "multi.$i" 2>&1 & pids="$pids $!"
  done
  python3 - "$(cat keyd.pid)" "$SECS" > multi.cpu << 'PY' &
import sys, time, os
pid=int(sys.argv[1]); secs=float(sys.argv[2])
def ticks(p):
    with open(f"/proc/{p}/stat") as f:
        x=f.read().split()
    return int(x[13])+int(x[14])
hz=os.sysconf("SC_CLK_TCK"); time.sleep(1.5); a=ticks(pid); t0=time.time(); time.sleep(max(1.0, secs-3)); b=ticks(pid)
print(f"keyd_cpu_cores={(b-a)/hz/(time.time()-t0):.2f}")
PY
  local cpupid=$!
  wait $pids
  wait $cpupid
  cat multi.[0-9]*
  python3 - multi.[0-9]* << 'PY'
import re, sys
tot=0.0; p99=[]
for f in sys.argv[1:]:
    t=open(f).read()
    m=re.search(r'(?:achieved_keys|rate)=([0-9.]+)', t); tot+=float(m.group(1)) if m else 0
    m=re.search(r'p99_us=([0-9.]+)', t); p99.append(float(m.group(1)) if m else -1)
print(f"multi_total_rate={tot:.1f}/s worst_p99_us={max(p99):.1f} procs={len(sys.argv)-1}")
PY
  cat multi.cpu
  rm -f multi.[0-9]* multi.cpu
}
echo "== multi-generator: 4 processes x Op::Unwrap closed loop conc 4"
multi 4 --mode unwrap --concurrency 4
echo "== multi-generator: 8 processes x Op::Unwrap closed loop conc 4"
multi 8 --mode unwrap --concurrency 4
echo "== multi-generator: 4 processes x open loop 10000/s (40000/s total)"
multi 4 --mode open-loop --rate 10000 --concurrency 2
echo "== multi-generator: 4 processes x open loop 20000/s (80000/s total)"
multi 4 --mode open-loop --rate 20000 --concurrency 2

echo "== full handshakes sequential"
taskset -c "$GEN_CPUS" "$BIN/ofs-key-bench" --config writer.toml --mode handshake --concurrency 1
echo "== resumed handshakes sequential"
taskset -c "$GEN_CPUS" "$BIN/ofs-key-bench" --config writer.toml --mode handshake-resume --concurrency 1

echo "== idle 200 connections"
rss0=$(rss_kb $(cat keyd.pid))
taskset -c "$GEN_CPUS" "$BIN/ofs-key-bench" --config writer.toml --mode idle --concurrency 200 --seconds 2
rss1=$(rss_kb $(cat keyd.pid))
echo "idle_rss_kb_before=$rss0 after=$rss1 per_conn_kb=$(python3 -c "print(round(($rss1-$rss0)/200, 2))")"

echo "== rotate latency, startup time and RSS against KEK version count"
done_n=5
for target in $KEK_COUNTS; do
  n=$((target-done_n))
  [ "$n" -gt 0 ] && taskset -c "$GEN_CPUS" "$BIN/ofs-key-bench" --config admin.toml --fs 7 --kek org/k1 --mode rotate-scale --keys "$n"
  done_n=$target
  # unwrap still served while the table is large
  G --seconds 3 --mode unwrap --concurrency 16 | sed "s/^/kek_versions=$target /"
  kill "$(cat keyd.pid)"; sleep 0.3
  t0=$(date +%s.%N)
  taskset -c "$KEYD_CPUS" "$BIN/ofs-keyd" --config "$OUT/keyd.toml" >> keyd.log 2>&1 &
  echo $! > keyd.pid
  for i in $(seq 1 600); do $CLI --config admin.toml health >/dev/null 2>&1 && break; sleep 0.05; done
  t1=$(date +%s.%N)
  echo "kek_versions=$target startup_s=$(python3 -c "print(round($t1-$t0,3))") keyd_rss_kb=$(rss_kb $(cat keyd.pid)) store_records=$(ls store | wc -l)"
done
kill "$(cat keyd.pid)" 2>/dev/null || true

echo "== 3-node leader kill failover"
for i in 0 1 2; do mkcert "rep$i" "replica-$i"; done
pin(){ openssl x509 -in "$1.pem" -outform DER | sha256sum | awk '{print $1}'; }
PINS="[\"$(pin rep0)\",\"$(pin rep1)\",\"$(pin rep2)\"]"
CP=19900; RP=20900
node() {
  local i=$1 boot=${2:-} peers=""
  for j in 0 1 2; do [ "$j" = "$i" ] && continue
    peers="$peers
[[peers]]
id = $j
addr = \"127.0.0.1:$((RP+j))\"
[[peer_pins]]
id = $j
pin = \"$(pin rep$j)\"
server_name = \"localhost\""
  done
  mkdir -p "$OUT/cstore$i"
  cat > "c$i.toml" << EOF
listen = "127.0.0.1:$((CP+i))"
raft_listen = "127.0.0.1:$((RP+i))"
cert = "$OUT/rep$i.pem"
key = "$OUT/rep$i.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
audit_log = "$OUT/caudit$i.log"
rate_per_sec = 1000000000
rate_burst = 1000000000
replica_id = $i
replica_cert = "$OUT/rep$i.pem"
replica_key = "$OUT/rep$i.key"
replica_pins = $PINS
admin_pins = ["$APIN"]
cluster_id = "bench"
$peers
[storage]
kind = "standalone"
path = "$OUT/cstore$i"
EOF
  if [ "$boot" = boot ]; then taskset -c "$KEYD_CPUS" "$BIN/ofs-keyd" --config "$OUT/c$i.toml" --bootstrap >> "clog$i" 2>&1 &
  else taskset -c "$KEYD_CPUS" "$BIN/ofs-keyd" --config "$OUT/c$i.toml" >> "clog$i" 2>&1 & fi
  echo $! > "cpid$i"
}
cat > call.toml << EOF
servers = ["127.0.0.1:$CP","127.0.0.1:$((CP+1))","127.0.0.1:$((CP+2))"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/admin.pem"
key = "$OUT/admin.key"
dek_ttl_ms = 0
EOF
node 0 boot; node 1; node 2; sleep 3
$CLI --config call.toml rotate --fs 7 --kek org/data >/dev/null
for r in 1 2 3; do
  $CLI --config call.toml rotate --fs 7 --kek org/data >/dev/null; sleep 0.3
  L=-1; best=0
  for i in 0 1 2; do t=$(grep 'result=intent' "caudit$i.log" 2>/dev/null | tail -1 | awk '{print $1}' || true); [ -n "$t" ] && [ "$t" -gt "$best" ] && { best=$t; L=$i; }; done
  kill -9 "$(cat cpid$L)"; t0=$(date +%s.%N)
  ok=0; for t in $(seq 1 400); do $CLI --config call.toml rotate --fs 7 --kek org/data 2>/dev/null | grep -q version && { ok=1; break; }; sleep 0.02; done
  t1=$(date +%s.%N)
  echo "failover run=$r killed_leader=$L rotate_ok=$ok seconds_to_first_committed_rotate=$(python3 -c "print(round($t1-$t0,3))")"
  node "$L"; sleep 3
done
for i in 0 1 2; do kill "$(cat cpid$i)" 2>/dev/null || true; done
echo "# suite end load=$(cut -d' ' -f1-3 /proc/loadavg)"
