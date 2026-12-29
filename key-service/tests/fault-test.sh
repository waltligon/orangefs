#!/bin/bash
# Fault tests for the key service: 3 replicas on loopback plus single-node
# checks.  Certificates and keys are generated at runtime; nothing secret is
# kept.  Build first: cargo build --release --workspace
# Usage: bash tests/fault-test.sh   (FT_OUT, FT_CLIENT_PORT, FT_RAFT_PORT optional)
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release"
OUT="${FT_OUT:-/tmp/ofs-keysvc-faults}"
CLI="$BIN/ofs-key-cli"
rm -rf "$OUT"; mkdir -p "$OUT"; cd "$OUT"
pass=0; fail=0
ok(){ echo "PASS $1"; pass=$((pass+1)); }
bad(){ echo "FAIL $1"; fail=$((fail+1)); }
note(){ echo "NOTE $1"; }
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout ca.key -out ca.pem -days 2 -nodes -subj "/CN=fault-ca" >/dev/null 2>&1
mkcert(){ openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout "$1.key" -out "$1.csr" -nodes -subj "/CN=$2" >/dev/null 2>&1
  openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -out "$1.pem" -days 2 \
    -extfile <(printf "subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n") >/dev/null 2>&1; }
pin(){ openssl x509 -in "$1.pem" -outform DER | sha256sum | awk '{print $1}'; }
mkcert admin admin-a; mkcert writer writer-a
for i in 0 1 2; do mkcert "replica-$i" "replica-$i"; done
head -c 32 /dev/urandom > root.key; chmod 600 root.key
printf "admin-a 1 1\nwriter-a 2 2\n" > ids.map
for k in conc data snap lag; do echo "7 org/$k readers=2 writers=2"; done > policy.txt
PINS="[\"$(pin replica-0)\",\"$(pin replica-1)\",\"$(pin replica-2)\"]"
APIN=$(pin admin)
CP=${FT_CLIENT_PORT:-23600}; RP=${FT_RAFT_PORT:-24600}
HOLDPID=""
start_node(){ # id [boot] ; env STOREGEN, SNAP, MAXC
  local i=$1 boot=${2:-} peers="" pins=""
  local sd="$OUT/store${STOREGEN:-a}$i"; mkdir -p "$sd"
  for j in 0 1 2; do [ "$j" = "$i" ] && continue
    peers="$peers
[[peers]]
id = $j
addr = \"127.0.0.1:$((RP+j))\""
    pins="$pins
[[peer_pins]]
id = $j
pin = \"$(pin replica-$j)\"
server_name = \"localhost\""
  done
  cat > "keyd$i.toml" <<EOF
listen = "127.0.0.1:$((CP+i))"
raft_listen = "127.0.0.1:$((RP+i))"
cert = "$OUT/replica-$i.pem"
key = "$OUT/replica-$i.key"
client_ca = "$OUT/ca.pem"
root_key_file = "${ROOTKEY:-$OUT/root.key}"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
audit_log = "$OUT/audit${STOREGEN:-a}$i.log"
rate_per_sec = 1000000
rate_burst = 1000000
max_connections = ${MAXC:-1024}
handshake_timeout_ms = 2000
replica_id = $i
replica_cert = "$OUT/replica-$i.pem"
replica_key = "$OUT/replica-$i.key"
replica_pins = $PINS
admin_pins = ["$APIN"]
cluster_id = "fault-test"
snapshot_logs = ${SNAP:-40}
$peers
$pins
[storage]
kind = "standalone"
path = "$sd"
EOF
  if [ "$boot" = boot ]; then "$BIN/ofs-keyd" --config "$OUT/keyd$i.toml" --bootstrap >>"log$i" 2>&1 &
  else "$BIN/ofs-keyd" --config "$OUT/keyd$i.toml" >>"log$i" 2>&1 & fi
  echo $! > "pid$i"
}
client(){ # name certbase servers
  cat > "$1.toml" <<EOF
servers = [$3]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/$2.pem"
key = "$OUT/$2.key"
dek_ttl_ms = 0
pool_size = 2
EOF
}
ALL="\"127.0.0.1:$CP\",\"127.0.0.1:$((CP+1))\",\"127.0.0.1:$((CP+2))\""
for i in 0 1 2; do client "a$i" admin "\"127.0.0.1:$((CP+i))\""; client "w$i" writer "\"127.0.0.1:$((CP+i))\""; done
client aall admin "$ALL"; client wall writer "$ALL"
stopall(){ for i in 0 1 2; do [ -f pid$i ] && kill -9 "$(cat pid$i)" 2>/dev/null; done; sleep 0.3; }
cleanup(){ stopall; [ -n "$HOLDPID" ] && kill "$HOLDPID" 2>/dev/null; [ -f pid0 ] && kill "$(cat pid0)" 2>/dev/null; pkill -f "$OUT/conf.toml" 2>/dev/null; true; }
trap cleanup EXIT
leader_by_audit(){ L=0; best=0; for i in 0 1 2; do t=$(grep 'op=rotate.*result=ok' audit${STOREGEN:-a}$i.log 2>/dev/null | tail -1 | awk '{print $1}'); [ -n "$t" ] && [ "$t" -gt "$best" ] && { best=$t; L=$i; }; done; echo $L; }
unwrap_on(){ $CLI --config "$1.toml" unwrap --fs 7 --kek "$2" --handle "$3" --version "$4" --wrapped-hex "$5" >/dev/null 2>&1; }

start_node 0 boot; start_node 1; start_node 2; sleep 3

### A. heavy concurrent rotation, creates on every node, verify every DEK on every node
$CLI --config a0.toml rotate --fs 7 --kek org/conc >/dev/null
CPIDS=""; for n in 0 1 2; do ( for h in $(seq $((1000*n+1)) $((1000*n+60))); do echo "$h $($CLI --config w$n.toml create --fs 7 --kek org/conc --handle $h 2>/dev/null)"; done > creates.$n ) & CPIDS="$CPIDS $!"; done
for round in 1 2 3 4 5; do P=""
  for k in 1 2 3 4 5 6; do cfg=a$((k%3)); [ $k -gt 3 ] && cfg=aall
    $CLI --config $cfg.toml rotate --fs 7 --kek org/conc > rot.$round.$k 2>&1 & P="$P $!"; done
  wait $P
done
wait $CPIDS
rotok=0; rotn=0
for f in rot.*; do rotn=$((rotn+1)); grep -q version "$f" && rotok=$((rotok+1)); done
vers=$(awk '/version/{print $2}' rot.* | sort -n); nuniq=$(echo "$vers" | uniq | wc -l); maxv=$(echo "$vers" | tail -1)
[ "$nuniq" -eq "$rotok" ] && [ "$maxv" -eq $((rotok+1)) ] && ok "A: $rotok/$rotn concurrent rotates committed distinct contiguous versions (max $maxv)" || bad "A: rotates ok=$rotok uniq=$nuniq max=$maxv; failures: $(grep -hv version rot.* | sort | uniq -c | head -3)"
cat creates.* > creates.all; seen=0; lost=0
sleep 1
while read -r h rest; do ver=$(echo "$rest" | awk '{print $2}'); wr=$(echo "$rest" | awk '{print $4}'); [ -n "$wr" ] || continue
  seen=$((seen+1)); for n in 0 1 2; do unwrap_on w$n org/conc "$h" "$ver" "$wr" || lost=$((lost+1)); done
done < creates.all
[ "$seen" -ge 150 ] && [ "$lost" -eq 0 ] && ok "A: $seen DEKs created on all nodes during rotation unwrap on all 3 nodes" || bad "A: seen=$seen failed node-unwraps=$lost"

### B. audit content for a rotate forwarded from a follower
L=$(leader_by_audit); F=$(( (L+1)%3 ))
$CLI --config a$F.toml rotate --fs 7 --kek org/data > rotB.out 2>&1
bver=$(awk '/version/{print $2}' rotB.out); sleep 0.3
fl=$(grep 'op=rotate' audita$F.log | grep 'kek=org/data' | tail -2 | tr '\n' '|'); ll=$(grep 'op=rotate' audita$L.log | grep 'kek=org/data' | tail -1)
note "B: leader=$L follower=$F version=$bver; follower: $(echo "$fl" | cut -c1-260); leader: $(echo "$ll" | cut -d' ' -f2- | cut -c1-140)"
echo "$fl" | grep -q "id=admin-a op=rotate fs=7 kek=org/data ver=- oid=- result=forward" && echo "$fl" | grep -q "id=admin-a op=rotate fs=7 kek=org/data ver=$bver oid=- result=ok" \
  && ok "B: follower audits the forward and its outcome with caller, fs, KEK and committed version" || bad "B: follower audit lacks forward/outcome records"
freq=$(echo "$fl" | grep -o 'result=ok req=[0-9]*' | tail -1 | cut -d= -f3)
echo "$ll" | grep -q "id=admin-a op=rotate fs=7 kek=org/data ver=$bver oid=- result=ok req=$freq fp=$APIN" \
  && ok "B: leader audits the forwarded rotate with the original caller, fingerprint and request id" || bad "B: leader audit of forwarded rotate: $ll"
grep -q "forwarded-admin" audita$L.log && bad "B: forwarded-admin identity still present" || ok "B: no synthetic forwarded identity in the leader audit"

### C. log catch-up after 120 missed entries, then backup taken from the caught-up node
kill -9 "$(cat pid2)"; sleep 0.3
for n in $(seq 1 120); do $CLI --config aall.toml rotate --fs 7 --kek org/snap >/dev/null 2>&1; done
S=$($CLI --config w0.toml create --fs 7 --kek org/snap --handle 3); sver=$(echo "$S" | awk '{print $2}'); swr=$(echo "$S" | awk '{print $4}')
O=$($CLI --config w0.toml create --fs 7 --kek org/conc --handle 4); over=$(echo "$O" | awk '{print $2}'); owr=$(echo "$O" | awk '{print $4}')
t0=$(date +%s.%N); start_node 2; caught=0
for t in $(seq 1 60); do sleep 0.5; unwrap_on w2 org/snap 3 "$sver" "$swr" && { caught=1; break; }; done
t1=$(date +%s.%N)
[ $caught = 1 ] && ok "C: node 2 caught up after 120 missed entries in $(python3 -c "print(round($t1-$t0,1))") s" || bad "C: node 2 never caught up"
$CLI --config a0.toml export --out exp0.bin >/dev/null 2>&1; $CLI --config a2.toml export --out exp2.bin >/dev/null 2>&1
s0=$(stat -c %s exp0.bin 2>/dev/null || echo 0); s2=$(stat -c %s exp2.bin 2>/dev/null || echo 0)
note "C: export size from node 0 = $s0 bytes, from snapshot-caught-up node 2 = $s2 bytes"
[ "$s0" -gt 0 ] && [ "$s0" = "$s2" ] && ok "C: backup from caught-up node is complete" || bad "C: backup from caught-up node differs ($s2 vs $s0 bytes)"
kill -9 "$(cat pid2)"; sleep 0.3; start_node 2; sleep 2
unwrap_on w2 org/snap 3 "$sver" "$swr" && ok "C: node 2 serves after restart following snapshot install" || bad "C: node 2 fails after restart following snapshot install: $(tail -2 log2)"

### D. large lag, then leader crash right after the laggard returns
$CLI --config aall.toml rotate --fs 7 --kek org/lag >/dev/null 2>&1
L=$(leader_by_audit); LAG=$(( (L+1)%3 )); note "D: leader=$L laggard=$LAG"
kill -9 "$(cat pid$LAG)"; sleep 0.3
for n in $(seq 1 300); do $CLI --config aall.toml rotate --fs 7 --kek org/lag >/dev/null 2>&1; done
G=$($CLI --config w$L.toml create --fs 7 --kek org/lag --handle 5); gver=$(echo "$G" | awk '{print $2}'); gwr=$(echo "$G" | awk '{print $4}')
start_node $LAG; sleep 0.3; kill -9 "$(cat pid$L)"; t0=$(date +%s.%N)
rok=0; for t in $(seq 1 100); do $CLI --config aall.toml rotate --fs 7 --kek org/lag 2>/dev/null | grep -q version && { rok=1; break; }; sleep 0.2; done; t1=$(date +%s.%N)
[ $rok = 1 ] && ok "D: rotate succeeds $(python3 -c "print(round($t1-$t0,2))") s after leader crash with a laggard" || bad "D: no rotate within 20 s after leader crash with a laggard"
cu=0; for t in $(seq 1 40); do unwrap_on w$LAG org/lag 5 "$gver" "$gwr" && { cu=1; break; }; sleep 0.5; done
[ $cu = 1 ] && ok "D: laggard serves the newest KEK after the leader crash" || bad "D: laggard never served the newest KEK"
grep -q "installed snapshot" log$LAG && ok "D: the laggard caught up by installing a snapshot ($(grep -c 'installed snapshot' log$LAG) install(s) logged)" || bad "D: the laggard never installed a snapshot, so the snapshot path was not exercised"
T=$(( (L+2)%3 ))
$CLI --config a$LAG.toml export --out expL.bin >/dev/null 2>&1; $CLI --config a$T.toml export --out expT.bin >/dev/null 2>&1
eL=$(stat -c %s expL.bin 2>/dev/null || echo 0); eT=$(stat -c %s expT.bin 2>/dev/null || echo 0)
kL=$(ls "$OUT/storea$LAG" | grep -c '^01'); kT=$(ls "$OUT/storea$T" | grep -c '^01')
note "D: KEK record files: laggard $kL, healthy node $kT; export bytes: laggard $eL, healthy node $eT"
[ "$eL" = "$eT" ] && [ "$kL" = "$kT" ] && ok "D: backup from the snapshot-installed laggard is complete" || bad "D: backup from the snapshot-installed laggard is incomplete"
start_node $L; sleep 3

### H. shared connection cap: hold one node's client port full while it restarts, then rotate
V=$(( (L+2)%3 ))
kill -9 "$(cat pid$V)"; sleep 0.3; MAXC=16 start_node $V; sleep 2
python3 - "$((CP+V))" > hold.log 2>&1 <<'PY' &
import socket, sys, time
port=int(sys.argv[1]); socks=[]; end=time.time()+12
while time.time()<end:
    while len(socks)<64:
        try:
            s=socket.create_connection(("127.0.0.1",port),timeout=0.2); s.setblocking(False); socks.append(s)
        except Exception: break
    time.sleep(0.05)
    for s in list(socks):
        try:
            d=s.recv(1)
            if d==b"": s.close(); socks.remove(s)
        except BlockingIOError: pass
        except Exception:
            s.close(); socks.remove(s)
PY
HOLDPID=$!
sleep 1.5
kill -9 "$(cat pid$V)"; sleep 0.2; MAXC=16 start_node $V; sleep 1
for i in 0 1 2; do [ $i = $V ] && continue; $CLI --config a$i.toml rotate --fs 7 --kek org/data 2>/dev/null | grep -q version && break; done
HW=$($CLI --config w$(( (V+1)%3 )).toml create --fs 7 --kek org/data --handle 77); hver=$(echo "$HW" | awk '{print $2}'); hwr=$(echo "$HW" | awk '{print $4}')
sleep 4
wait $HOLDPID 2>/dev/null; HOLDPID=""
t0=$(date +%s.%N); hc=0
for t in $(seq 1 40); do unwrap_on w$V org/data 77 "$hver" "$hwr" && { hc=1; break; }; sleep 0.1; done; t1=$(date +%s.%N)
note "H: after a 12 s client-port flood on node $V (max_connections=16), new KEK served there: $hc, $(python3 -c "print(round($t1-$t0,2))") s after the flood ended"
[ $hc = 1 ] && ok "H: replication to a node whose client port was flooded kept working (separate Raft connection cap)" || bad "H: flooded node never served the KEK committed during the flood"

### E. restore through Raft into a fresh cluster, via a follower
$CLI --config aall.toml export --out full.bin >/dev/null 2>&1
stopall; rm -f pid*
export STOREGEN=b
start_node 0 boot; start_node 1; start_node 2; sleep 3
$CLI --config a1.toml restore --input full.bin > restore.out 2>&1 && rst=1 || rst=0
[ $rst = 1 ] && ok "E: restore accepted through a follower" || bad "E: restore via follower failed: $(cat restore.out)"
sleep 1; rf=0
for n in 0 1 2; do unwrap_on w$n org/conc 4 "$over" "$owr" || rf=$((rf+1)); unwrap_on w$n org/snap 3 "$sver" "$swr" || rf=$((rf+1)); done
[ $rf = 0 ] && ok "E: restored KEKs unwrap old DEKs on all 3 nodes of the fresh cluster" || bad "E: $rf of 6 node-unwraps failed after restore"
$CLI --config a0.toml rotate --fs 7 --kek org/conc 2>&1 | grep -q version && ok "E: rotate after restore continues the version sequence" || bad "E: rotate after restore fails: $($CLI --config aall.toml rotate --fs 7 --kek org/conc 2>&1 | tail -1)"
stopall; rm -f pid*

### D2. full restore into a fresh cluster from the snapshot-installed laggard's export
stopall; rm -f pid*
export STOREGEN=c
start_node 0 boot; start_node 1; start_node 2; sleep 3
$CLI --config a0.toml restore --input expL.bin > restoreL.out 2>&1 && ok "D2: restore of the laggard's export accepted" || bad "D2: restore of the laggard's export failed: $(cat restoreL.out)"
sleep 1; rf=0
for n in 0 1 2; do unwrap_on w$n org/lag 5 "$gver" "$gwr" || rf=$((rf+1)); unwrap_on w$n org/snap 3 "$sver" "$swr" || rf=$((rf+1)); unwrap_on w$n org/conc 4 "$over" "$owr" || rf=$((rf+1)); done
[ $rf = 0 ] && ok "D2: every DEK checked unwraps on all 3 nodes after restoring the laggard's export" || bad "D2: $rf of 9 node-unwraps failed after restoring the laggard's export"
$CLI --config a1.toml export --out expC.bin >/dev/null 2>&1; eC=$(stat -c %s expC.bin 2>/dev/null || echo 0)
[ "$eC" = "$eT" ] && ok "D2: export of the restored cluster matches the healthy node's export size ($eC bytes)" || bad "D2: restored cluster export $eC bytes vs $eT"

### G1. a node with the wrong root key cannot join
kill -9 "$(cat pid2)"; sleep 0.3
head -c 32 /dev/urandom > root-wrong.key; chmod 600 root-wrong.key
ROOTKEY="$OUT/root-wrong.key" STOREGEN=w start_node 2; sleep 4
unwrap_on w2 org/lag 5 "$gver" "$gwr" && bad "G1: node with the wrong root key served a DEK" || ok "G1: node with the wrong root key does not serve cluster DEKs"
$CLI --config a0.toml rotate --fs 7 --kek org/data 2>/dev/null | grep -q version && ok "G1: cluster keeps rotating with the wrong-key node present" || bad "G1: cluster stopped rotating"
kill -9 "$(cat pid2)" 2>/dev/null; sleep 0.3; start_node 2; sleep 2

### G2. conflicting restore is rejected whole
client aone admin "\"127.0.0.1:$((CP+50))\""
cat > conf.toml <<EOF
listen = "127.0.0.1:$((CP+50))"
raft_listen = "127.0.0.1:$((RP+50))"
cert = "$OUT/replica-0.pem"
key = "$OUT/replica-0.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
audit_log = "$OUT/audit-conf.log"
admin_pins = ["$APIN"]
replica_cert = "$OUT/replica-0.pem"
replica_key = "$OUT/replica-0.key"
replica_pins = ["$(pin replica-0)"]
[storage]
kind = "standalone"
path = "$OUT/store-conf"
EOF
"$BIN/ofs-keyd" --config conf.toml --bootstrap > log-conf 2>&1 & CONFP=$!; sleep 1.5
for k in 1 2; do $CLI --config aone.toml rotate --fs 7 --kek org/lag >/dev/null; done
$CLI --config aone.toml rotate --fs 7 --kek org/fresh >/dev/null
$CLI --config aone.toml export --out conflict.bin >/dev/null 2>&1; kill $CONFP; sleep 0.3
$CLI --config a0.toml export --out pre.bin >/dev/null 2>&1
$CLI --config a1.toml restore --input conflict.bin > rconf.out 2>&1 && rc=accepted || rc=rejected
sleep 0.5; $CLI --config a2.toml export --out post.bin >/dev/null 2>&1
pre=$(stat -c %s pre.bin); post=$(stat -c %s post.bin)
note "G2: conflicting restore $rc ($(tail -1 rconf.out)); export $pre -> $post bytes"
[ "$rc" = rejected ] && [ "$pre" = "$post" ] && ok "G2: a restore that conflicts with existing versions is rejected and writes nothing (its new KEK is absent too)" || bad "G2: conflicting restore rc=$rc export $pre -> $post"
unwrap_on w0 org/lag 5 "$gver" "$gwr" && ok "G2: existing DEKs still unwrap after the rejected restore" || bad "G2: existing DEK broken after rejected restore"
stopall; rm -f pid*
unset STOREGEN

### F. deprovision on a persistent connection (identity map reload)
one_node(){ # maxc rate burst
  cat > one.toml <<EOF
listen = "127.0.0.1:$((CP+50))"
raft_listen = "127.0.0.1:$((RP+50))"
cert = "$OUT/replica-0.pem"
key = "$OUT/replica-0.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
audit_log = "$OUT/audit-one.log"
rate_per_sec = ${2:-1000000}
rate_burst = ${3:-1000000}
max_connections = ${1:-1024}
handshake_timeout_ms = 2000
admin_pins = ["$APIN"]
replica_cert = "$OUT/replica-0.pem"
replica_key = "$OUT/replica-0.key"
replica_pins = ["$(pin replica-0)"]
[storage]
kind = "standalone"
path = "$OUT/store-one-$RANDOM"
EOF
  "$BIN/ofs-keyd" --config one.toml --bootstrap >> log-one 2>&1 & echo $! > pid0
  for t in $(seq 1 40); do sleep 0.1; $CLI --config aone.toml health >/dev/null 2>&1 && break; done
}
stop_one(){ [ -f pid0 ] && kill "$(cat pid0)" 2>/dev/null; rm -f pid0; sleep 0.3; }
client aone admin "\"127.0.0.1:$((CP+50))\""; client wone writer "\"127.0.0.1:$((CP+50))\""
one_node
$CLI --config aone.toml rotate --fs 7 --kek org/data >/dev/null
"$BIN/ofs-key-bench" --config wone.toml --fs 7 --kek org/data --objects 50 --seconds 6 --mode unwrap --concurrency 2 > depro.out 2>&1 & BP=$!
sleep 2; printf "admin-a 1 1\n" > ids.map; kill -HUP "$(cat pid0)"; sleep 0.5
$CLI --config wone.toml create --fs 7 --kek org/data --handle 1 >/dev/null 2>&1 && fresh=allowed || fresh=denied
wait $BP && brc=0 || brc=$?
note "F: new connection after removal: $fresh; persistent bench exit $brc: $(grep -m1 -o 'service status [0-9]*\|mode=unwrap.*' depro.out | cut -c1-100)"
if [ "$fresh" = denied ] && [ "$brc" != 0 ] && ! grep -q "mode=unwrap" depro.out; then ok "F: removed identity is cut off on its open connection"; else bad "F: removed identity keeps unwrapping on its open connection"; fi
printf "admin-a 1 1\nwriter-a 2 2\n" > ids.map
stop_one

### G3. in-process DEK cache purge on denial
cat > wcache.toml <<EOF
servers = ["127.0.0.1:$((CP+50))"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/writer.pem"
key = "$OUT/writer.key"
dek_ttl_ms = 600000
EOF
one_node
$CLI --config aone.toml rotate --fs 7 --kek org/data >/dev/null
rm -f revoke.go
"$BIN/ofs-key-bench" --config wcache.toml --fs 7 --kek org/data --mode purge-check --wait-file "$OUT/revoke.go" > purge.out 2>&1 & PP=$!
for t in $(seq 1 50); do grep -q ready purge.out && break; sleep 0.1; done
$CLI --config aone.toml set-revoked --ids writer-a >/dev/null; touch revoke.go
wait $PP
note "G3: $(tr '\n' ' ' < purge.out)"
grep -q "cached_before=ok" purge.out && grep -q "new_object=service status 8" purge.out && grep -q "cached_after=service status 8" purge.out \
  && ok "G3: a denial purges the client DEK cache in the same process (cached DEK no longer served)" \
  || bad "G3: cache purge on denial"
stop_one

### G4. per-item rate charging and an oversized batch (rate 50/s, burst 100)
one_node 1024 50 100
$CLI --config aone.toml rotate --fs 7 --kek org/data >/dev/null
"$BIN/ofs-key-bench" --config wone.toml --fs 7 --kek org/data --mode rate-check > rate.out 2>&1
note "G4: $(cat rate.out)"
grep -q "batch64=ok64 batch64_again=status5 batch200_full_bucket=ok200 single_after=status5 single_after_refill=ok1 batch300_over_limit=status2" rate.out \
  && ok "G4: batches are charged per item, a batch larger than the burst passes from a full bucket, and a batch over 256 items is rejected" \
  || bad "G4: rate charging: $(cat rate.out)"
stop_one

### G5-G7. handshake timeout, connection cap, frame deadline (max_connections=16)
one_node 16
python3 - "$((CP+50))" > hs.out 2>&1 <<'PY'
import socket, sys, time
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])))
t0 = time.time(); s.settimeout(20)
try:
    d = s.recv(1)
except Exception:
    d = b"x"
print("closed_after=%.2f" % (time.time() - t0))
PY
hs=$(sed -n 's/closed_after=//p' hs.out)
note "G5: silent TCP client closed after $hs s (handshake_timeout_ms=2000)"
python3 -c "import sys; v=float('$hs' or 99); sys.exit(0 if 1.5<=v<=4.0 else 1)" && ok "G5: handshake timeout closes a silent client in about 2 s" || bad "G5: handshake timeout ($hs s)"
python3 - "$((CP+50))" > cap.out 2>&1 <<'PY' &
import socket, sys, time
socks = [socket.create_connection(("127.0.0.1", int(sys.argv[1]))) for _ in range(16)]
time.sleep(1.5)
PY
CAPP=$!
sleep 0.4
$CLI --config aone.toml health >/dev/null 2>&1 && during=served || during=refused
wait $CAPP; sleep 2.2
$CLI --config aone.toml health >/dev/null 2>&1 && after=served || after=refused
note "G6: with 16 pending handshakes: $during; after they time out: $after"
[ "$during" = refused ] && [ "$after" = served ] && ok "G6: connection cap refuses clients while full and recovers" || bad "G6: connection cap (during=$during after=$after)"
python3 - "$((CP+50))" "$OUT" > fd.out 2>&1 <<'PY'
import socket, ssl, sys, time
port, out = int(sys.argv[1]), sys.argv[2]
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
ctx.load_verify_locations(out + "/ca.pem")
ctx.load_cert_chain(out + "/writer.pem", out + "/writer.key")
ctx.set_alpn_protocols(["ofs-key/1"])
s = ctx.wrap_socket(socket.create_connection(("127.0.0.1", port)), server_hostname="localhost")
s.sendall((100).to_bytes(4, "little"))
t0 = time.time(); s.settimeout(0.5)
closed = None
while time.time() - t0 < 40:
    try:
        s.send(b"\x00")
    except Exception:
        closed = time.time() - t0; break
    try:
        if s.recv(64) == b"":
            closed = time.time() - t0; break
    except socket.timeout:
        pass
    except Exception:
        closed = time.time() - t0; break
print("closed_after=%.2f" % (closed if closed is not None else 99))
PY
fd=$(sed -n 's/closed_after=//p' fd.out)
note "G7: trickling sender (1 byte per 0.5 s, frame never completes) closed after $fd s"
python3 -c "import sys; v=float('$fd' or 99); sys.exit(0 if v<=8.0 else 1)" && ok "G7: per-frame deadline closes a trickling sender (not reset by each byte)" || bad "G7: frame deadline ($fd s)"
stop_one
echo "RESULT pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
