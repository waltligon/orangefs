#!/bin/bash
# Live end-to-end test for ofs-revocation-sidecar against a key-mode
# OrangeFS server with SIGHUP trust reload (Milestone 3 or later).
#
# usage: test/run-live.sh [install-prefix] [sidecar-binary]
#   install-prefix   key-mode install (default: ../ofs-inst next to this crate)
#   sidecar-binary   default: target/release/ofs-revocation-sidecar (built if missing)
#
# Ports (override with env): OFS_PORT=3570, FEED_PORT=3580, SSF_PORT=3581.
# Work dir: /tmp/ofs-rev-live.<OFS_PORT>. Only processes started from this
# work dir are stopped.
set -u
HERE=$(cd "$(dirname "$0")/.." && pwd)
INST=${1:-$(cd "$HERE/.." 2>/dev/null && pwd)/ofs-inst}
BIN=${2:-$HERE/target/release/ofs-revocation-sidecar}
OFS_PORT=${OFS_PORT:-3570}
FEED_PORT=${FEED_PORT:-3580}
SSF_PORT=${SSF_PORT:-3581}
ADM=$INST/bin
CKEY=$INST/etc/pvfs2-clientkey.pem
W=/tmp/ofs-rev-live.$OFS_PORT
MNT=/mnt/ofs-rev-$OFS_PORT
ISSUER="https://edge.example/t/org-a"
AUD="orangefs-sidecar"
PASS=0; FAIL=0

if [ ! -x "$BIN" ]; then
  (cd "$HERE" && PATH="$HOME/.cargo/bin:$PATH" cargo build --release --locked) || exit 2
fi
[ -x "$INST/sbin/pvfs2-server" ] || { echo "no pvfs2-server at $INST"; exit 2; }

for p in $OFS_PORT $FEED_PORT $SSF_PORT; do
  if ss -ltn 2>/dev/null | awk '{print $4}' | grep -qE "[:.]$p\$"; then
    echo "port $p is already in use; aborting"; exit 2
  fi
done

SERVER_PID=""; MOCK_PID=""; SIDE_PID=""
cleanup() {
  [ -n "$SIDE_PID" ] && kill "$SIDE_PID" 2>/dev/null
  [ -n "$MOCK_PID" ] && kill "$MOCK_PID" 2>/dev/null
  [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null
  sleep 1
  # Only processes whose command line references this test's work dir.
  pkill -f "$W/" 2>/dev/null
  pkill -f "mock-feed.py $FEED_PORT " 2>/dev/null
  sleep 1
}
trap cleanup EXIT

rm -rf "$W"; mkdir -p "$W/keys" "$INST/etc"
export LD_LIBRARY_PATH=$INST/lib
# The client tools run pvfs2-gencred from the compiled-in install prefix, so
# point them at this snapshot's client key explicitly.
export PVFS2KEY_FILE=$CKEY

res() { # label want got
  if [ "$3" = "$2" ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-70s expect=%-6s got=%s\n" $r "$1" "$2" "$3"
}
genkey() { openssl genpkey -algorithm ED25519 -out "$1" 2>/dev/null; chmod 600 "$1"; }
pub() { openssl pkey -in "$1" -pubout 2>/dev/null; }
kid() { openssl pkey -in "$1" -pubout -outform DER 2>/dev/null | openssl dgst -sha256 -binary | head -c16 | od -An -tx1 | tr -d ' \n'; }
use() { cp "$1" "$CKEY"; }
io() { # label expect(ok|deny)
  local f=$MNT/d/f$RANDOM got=deny
  if $ADM/pvfs2-cp $W/in.bin $f >/dev/null 2>&1 &&
     $ADM/pvfs2-cp $f $W/out.bin >/dev/null 2>&1 &&
     cmp -s $W/in.bin $W/out.bin && $ADM/pvfs2-ls $MNT/d >/dev/null 2>&1
  then got=ok; fi
  rm -f $W/out.bin
  res "$1" "$2" $got
}
confsum() { sha256sum "$W/fs.conf" | cut -d' ' -f1; }
revline() { grep -i '^[[:space:]]*RevokedKeyIDs' "$W/fs.conf" | sed 's/^[[:space:]]*//' | tr '\n' ' '; }
purges() { grep -cE 'Security: reload OK' "$W/server.log"; }
wait_for_reload() {
  for i in $(seq 1 100); do [ "$(purges)" -gt "$1" ] && return 0; sleep 0.2; done
  return 1
}
wait_log() { # file pattern seconds
  for i in $(seq 1 $(( $3 * 5 ))); do grep -q -- "$2" "$1" && return 0; sleep 0.2; done
  return 1
}

K=$W/keys
genkey $K/server.pem; genkey $K/A.pem; genkey $K/B.pem; genkey $K/static.pem
genkey $K/feed.pem; genkey $K/wrong.pem
KIDA=$(kid $K/A.pem); KIDB=$(kid $K/B.pem); KIDS=$(kid $K/static.pem)
echo "     kid A=$KIDA B=$KIDB static=$KIDS"
TS=$W/truststore
{ echo "S:localhost"; pub $K/server.pem
  echo "C:$(hostname)"; pub $K/A.pem
  echo "C:$(hostname)"; pub $K/B.pem; } > $TS
head -c 4000000 /dev/urandom > $W/in.bin

echo "tcp://localhost:$OFS_PORT/orangefs $MNT pvfs2 defaults 0 0" > $W/tab
export PVFS2TAB_FILE=$W/tab
perl $ADM/pvfs2-genconfig --quiet --protocol tcp --tcpport $OFS_PORT \
  --ioservers localhost --metaservers localhost --storage $W/data --metadata $W/meta \
  --logfile $W/server.log --keystore $TS --serverkey $K/server.pem $W/fs.conf < /dev/null || exit 2
sed -i -E 's/^(\s*)Keystore /\1TrustStore /' $W/fs.conf
sed -i "/<Security>/a\\        CryptoProfile modern" $W/fs.conf
# a static, manually configured revocation that the sidecar must preserve
sed -i "/<Security>/a\\        RevokedKeyIDs $KIDS" $W/fs.conf
grep -E 'TrustStore|CryptoProfile|RevokedKeyIDs' $W/fs.conf | sed 's/^\s*/     conf: /'

# 1: start the isolated server
$INST/sbin/pvfs2-server $W/fs.conf -f -a localhost >$W/init.log 2>&1
$INST/sbin/pvfs2-server $W/fs.conf -a localhost -p $W/server.pid >/dev/null 2>&1
sleep 2
SERVER_PID=$(cat $W/server.pid 2>/dev/null)
[ -n "$SERVER_PID" ] || { echo "FAIL server did not start"; cat $W/init.log; exit 1; }
echo "     server pid $SERVER_PID"
use $K/A.pem
$ADM/pvfs2-mkdir $MNT/d >/dev/null 2>&1
io "1a key A client I/O" ok
io "1b key A again (credential cached)" ok
use $K/B.pem
io "1c key B client I/O" ok
io "1d key B again (credential cached)" ok

# subject -> kid map (JSON), sidecar config
cat > $W/subjects.json <<EOF
{
  "subject-key-a": ["$KIDA"],
  "subject-key-b": ["$KIDB"]
}
EOF
pub $K/feed.pem > $W/feed-pub.pem
cat > $W/sidecar.toml <<EOF
orangefs_config = "$W/fs.conf"
server_pid_file = "$W/server.pid"
subject_kid_map = "$W/subjects.json"
preserve_existing_revoked = true
poll_interval_secs = 1
state_file = "$W/sidecar-state.json"
ssf_listen = "127.0.0.1:$SSF_PORT"
ssf_trusted_keys = ["$W/feed-pub.pem"]
ssf_issuer = "$ISSUER"
ssf_audience = "$AUD"

[[feeds]]
url = "http://127.0.0.1:$FEED_PORT/.well-known/revoked-subjects"
trusted_key_files = ["$W/feed-pub.pem"]
issuer = "$ISSUER"
poll_interval_secs = 1
EOF

# 2: mock feed (serving a tampered feed from the start) + sidecar
python3 $HERE/test/mock-feed.py $FEED_PORT $K/feed.pem $K/wrong.pem "$ISSUER" >$W/mock.log 2>&1 &
MOCK_PID=$!
for i in $(seq 1 50); do curl -s -o /dev/null http://127.0.0.1:$FEED_PORT/control/status && break; sleep 0.1; done
curl -s -X POST "http://127.0.0.1:$FEED_PORT/control/mode?value=tampered" >/dev/null
"$BIN" $W/sidecar.toml >$W/sidecar.log 2>&1 &
SIDE_PID=$!
for i in $(seq 1 50); do curl -s -o /dev/null http://127.0.0.1:$SSF_PORT/healthz && break; sleep 0.1; done
res "2a sidecar SSF receiver is up" ok $(curl -s http://127.0.0.1:$SSF_PORT/healthz | grep -q ok && echo ok || echo no)

# 3: bad-signature feeds are rejected fail-closed
SUM0=$(confsum)
for m in tampered wrongkey expired unsigned plain; do
  curl -s -X POST "http://127.0.0.1:$FEED_PORT/control/mode?value=$m" >/dev/null
  sleep 2.5
  res "3-$m feed rejected, fs.conf unchanged" "$SUM0" "$(confsum)"
done
wait_log $W/sidecar.log "rejected feed" 2
res "3f sidecar logged feed rejection" ok $(grep -q "rejected feed" $W/sidecar.log && echo ok || echo no)
res "3g no SIGHUP sent for bad feeds" 0 "$(grep -c 'sent SIGHUP' $W/sidecar.log)"
use $K/A.pem; io "3h key A still works after bad feeds" ok
use $K/B.pem; io "3i key B still works after bad feeds" ok

# 4: feed-driven revocation of key A's subject
curl -s -X POST "http://127.0.0.1:$FEED_PORT/control/mode?value=good" >/dev/null
curl -s -X POST "http://127.0.0.1:$FEED_PORT/control/revoke?subject=subject-key-a" >/dev/null
N0=$(purges)
wait_for_reload $N0 || echo "     (no reload observed)"
sleep 0.5
grep -E 'Security: reload' $W/server.log | tail -1 | sed 's/^/     log: /'
res "4a RevokedKeyIDs lists key A kid" ok $(revline | grep -q "$KIDA" && echo ok || echo no)
res "4b static RevokedKeyIDs entry preserved" ok $(revline | grep -q "$KIDS" && echo ok || echo no)
res "4c sidecar sent SIGHUP" ok $(grep -q "sent SIGHUP to pvfs2-server pid $SERVER_PID" $W/sidecar.log && echo ok || echo no)
res "4d server logged reload OK with cache purge" ok \
  $(grep -E 'Security: reload OK' $W/server.log | tail -1 | grep -qE 'purged [0-9]+ cached entries' && echo ok || echo no)
use $K/A.pem; io "4e key A rejected after feed revocation" deny
use $K/B.pem; io "4f key B still works" ok
sleep 3
res "4g unchanged feed does not rewrite or re-signal" 1 "$(grep -c 'sent SIGHUP' $W/sidecar.log)"

# 5: bad SSF SETs are rejected fail-closed
SUM1=$(confsum)
mukset() { # subject issuer
  printf '{"iss":"%s","iat":%s,"jti":"%s","aud":"%s","events":{"https://schemas.openid.net/secevent/caep/event-type/session-revoked":{"subject":{"format":"iss_sub","iss":"%s","sub":"%s"},"event_timestamp":%s}}}' \
    "$2" "$(date +%s)" "jti-$RANDOM$RANDOM" "$AUD" "$2" "$1" "$(date +%s)"
}
signset() { curl -s -X POST --data-binary @- "http://127.0.0.1:$FEED_PORT/control/sign-set$1"; }
post_set() { curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/secevent+jwt' --data-binary "$1" http://127.0.0.1:$SSF_PORT/ssf/events; }
BAD1=$(mukset subject-key-b "$ISSUER" | signset "?key=wrong")
res "5a SET signed by unknown key rejected (HTTP 400)" 400 "$(post_set "$BAD1")"
BAD2=$(mukset subject-key-b "$ISSUER" | signset "?tamper=1")
res "5b tampered SET rejected (HTTP 400)" 400 "$(post_set "$BAD2")"
BAD3=$(mukset subject-key-b "$ISSUER" | signset "?alg=none")
res "5c unsigned SET rejected (HTTP 400)" 400 "$(post_set "$BAD3")"
BAD4=$(mukset subject-key-b "https://evil.example" | signset "")
res "5d SET from unexpected issuer rejected (HTTP 400)" 400 "$(post_set "$BAD4")"
sleep 1
res "5e fs.conf unchanged after bad SETs" "$SUM1" "$(confsum)"
use $K/B.pem; io "5f key B still works after bad SETs" ok

# 6: SSF/CAEP session-revoked for key B's subject
GOOD=$(mukset subject-key-b "$ISSUER" | signset "")
N1=$(purges)
res "6a signed CAEP session-revoked SET accepted (HTTP 202)" 202 "$(post_set "$GOOD")"
wait_for_reload $N1 || echo "     (no reload observed)"
sleep 0.5
grep -E 'Security: reload' $W/server.log | tail -1 | sed 's/^/     log: /'
echo "     $(revline)"
res "6b RevokedKeyIDs lists key B kid" ok $(revline | grep -q "$KIDB" && echo ok || echo no)
res "6c RevokedKeyIDs still lists key A kid (feed) and static kid" ok \
  $(revline | grep -q "$KIDA" && revline | grep -q "$KIDS" && echo ok || echo no)
use $K/B.pem; io "6d key B rejected after SSF revocation" deny
use $K/A.pem; io "6e key A still rejected" deny
res "6f replayed SET acknowledged as duplicate" 202 "$(post_set "$GOOD")"
res "6g same server pid throughout (never restarted)" ok \
  $([ "$(cat $W/server.pid)" = "$SERVER_PID" ] && kill -0 $SERVER_PID 2>/dev/null && echo ok || echo no)
res "6h server logged no crash" 0 "$(grep -ciE 'segfault|SIGSEGV|\[bt\]' $W/server.log)"
echo "     sidecar log:"; sed 's/^/       /' $W/sidecar.log

# 7: cleanup
kill $SIDE_PID 2>/dev/null; wait $SIDE_PID 2>/dev/null; SIDE_PID=""
kill $MOCK_PID 2>/dev/null; wait $MOCK_PID 2>/dev/null; MOCK_PID=""
kill $SERVER_PID 2>/dev/null; sleep 2
cleanup
LEFT=$( (pgrep -f "$W/"; pgrep -f "mock-feed.py $FEED_PORT "; pgrep -f "$W/sidecar.toml") 2>/dev/null | sort -u | wc -l)
res "7 no test processes left" 0 "$LEFT"
echo "run-live: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ]
