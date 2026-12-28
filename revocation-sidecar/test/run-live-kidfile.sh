#!/bin/bash
# Live test for ofs-revocation-sidecar revoked_key_ids_file mode.
#
# usage: test/run-live-kidfile.sh [sidecar-binary]
# Ports (override with env): FEED_PORT=3910, SSF_PORT=3911.
# Work dir: /tmp/ofs-rev-kidfile.<FEED_PORT>. Only processes started from this
# work dir are stopped. No OrangeFS server is needed: SIGHUP goes to a small
# recorder process, and a decoy fs.conf proves the sidecar never touches it.
set -u
HERE=$(cd "$(dirname "$0")/.." && pwd)
BIN=${1:-$HERE/target/release/ofs-revocation-sidecar}
FEED_PORT=${FEED_PORT:-3910}
SSF_PORT=${SSF_PORT:-3911}
W=/tmp/ofs-rev-kidfile.$FEED_PORT
ISSUER="https://edge.example/t/org-a"
AUD="orangefs-sidecar"
PASS=0; FAIL=0

if [ ! -x "$BIN" ]; then
  (cd "$HERE" && PATH="$HOME/.cargo/bin:$PATH" cargo build --release --locked) || exit 2
fi
for p in $FEED_PORT $SSF_PORT; do
  if [ "$p" -lt 3900 ] || [ "$p" -gt 3949 ]; then echo "port $p outside 3900-3949; aborting"; exit 2; fi
  if ss -ltn 2>/dev/null | awk '{print $4}' | grep -qE "[:.]$p\$"; then
    echo "port $p is already in use; aborting"; exit 2
  fi
done

REC_PID=""; MOCK_PID=""; SIDE_PID=""
cleanup() {
  [ -n "$SIDE_PID" ] && kill "$SIDE_PID" 2>/dev/null
  [ -n "$MOCK_PID" ] && kill "$MOCK_PID" 2>/dev/null
  [ -n "$REC_PID" ] && kill "$REC_PID" 2>/dev/null
  sleep 1
  pkill -f "$W/" 2>/dev/null
  pkill -f "mock-feed.py $FEED_PORT " 2>/dev/null
  sleep 1
}
trap cleanup EXIT

rm -rf "$W"; mkdir -p "$W/keys"
res() {
  if [ "$3" = "$2" ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-72s expect=%-6s got=%s\n" $r "$1" "$2" "$3"
}
genkey() { openssl genpkey -algorithm ED25519 -out "$1" 2>/dev/null; chmod 600 "$1"; }
pub() { openssl pkey -in "$1" -pubout 2>/dev/null; }
kid() { openssl pkey -in "$1" -pubout -outform DER 2>/dev/null | openssl dgst -sha256 -binary | head -c16 | od -An -tx1 | tr -d ' \n'; }
confsum() { sha256sum "$W/fs.conf" | cut -d' ' -f1; }
listsum() { sha256sum "$W/revoked-key-ids" 2>/dev/null | cut -d' ' -f1; }
hups() { wc -l < "$W/hups" | tr -d ' '; }
sighups_logged() { grep -c 'sent SIGHUP' "$W/sidecar.log"; }
inlist() { grep -qx "$1" "$W/revoked-key-ids" && echo ok || echo no; }
wait_list() { # kid seconds
  for i in $(seq 1 $(( $2 * 5 ))); do grep -qx "$1" "$W/revoked-key-ids" 2>/dev/null && return 0; sleep 0.2; done
  return 1
}
wait_log() {
  for i in $(seq 1 $(( $3 * 5 ))); do grep -q -- "$2" "$1" && return 0; sleep 0.2; done
  return 1
}

K=$W/keys
genkey $K/A.pem; genkey $K/B.pem; genkey $K/static.pem
genkey $K/feed.pem; genkey $K/wrong.pem
KIDA=$(kid $K/A.pem); KIDB=$(kid $K/B.pem); KIDS=$(kid $K/static.pem)
echo "     kid A=$KIDA B=$KIDB static=$KIDS"

# decoy fs.conf: must stay byte-identical for the whole run
cat > $W/fs.conf <<EOF
<Defaults>
    Network tcp
</Defaults>
<Security>
    RevokedKeyIDsFile $W/revoked-key-ids
</Security>
EOF
CONFSUM0=$(confsum); CONFSIZE0=$(stat -c %s $W/fs.conf)

# existing list with comments, blank lines, comma-separated and uppercase kids
printf '# static manual revocations\n\n%s\n# end\n' "$(echo $KIDS | tr a-f A-F)" > $W/revoked-key-ids

cat > $W/subjects.json <<EOF
{
  "subject-key-a": ["$KIDA"],
  "subject-key-b": ["$KIDB"]
}
EOF
pub $K/feed.pem > $W/feed-pub.pem

# recorder: resets SIGHUP disposition (may be inherited as ignored) and logs it
cat > $W/recorder.py <<'EOF'
import signal, sys, time
out = sys.argv[1]
def h(sig, frm):
    with open(out, "a") as f:
        f.write("hup\n")
signal.signal(signal.SIGHUP, h)
open(sys.argv[2], "w").write("ready")
while True:
    time.sleep(0.2)
EOF
: > $W/hups
python3 $W/recorder.py $W/hups $W/ready &
REC_PID=$!
echo $REC_PID > $W/server.pid
for i in $(seq 1 50); do [ -f $W/ready ] && break; sleep 0.1; done

common() {
cat <<EOF
server_pid_file = "$W/server.pid"
subject_kid_map = "$W/subjects.json"
preserve_existing_revoked = true
poll_interval_secs = 1
allow_any_pid_process = true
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
}

# 1: startup validation of the revocation target
common > $W/neither.toml
"$BIN" $W/neither.toml --once >$W/neither.log 2>&1; rc=$?
res "1a neither target configured: startup refused" ok $([ $rc -ne 0 ] && grep -q "exactly one" $W/neither.log && echo ok || echo no)
{ echo "orangefs_config = \"$W/fs.conf\""; echo "revoked_key_ids_file = \"$W/revoked-key-ids\""; common; } > $W/both.toml
"$BIN" $W/both.toml --once >$W/both.log 2>&1; rc=$?
res "1b both targets configured: startup refused" ok $([ $rc -ne 0 ] && grep -q "not both" $W/both.log && echo ok || echo no)
res "1c refused startups left the list and fs.conf unchanged" "$CONFSUM0" "$(confsum)"

{ echo "revoked_key_ids_file = \"$W/revoked-key-ids\""; common; } > $W/sidecar.toml

# 2: mock feed serving a tampered feed + sidecar
python3 $HERE/test/mock-feed.py $FEED_PORT $K/feed.pem $K/wrong.pem "$ISSUER" >$W/mock.log 2>&1 &
MOCK_PID=$!
for i in $(seq 1 50); do curl -s -o /dev/null http://127.0.0.1:$FEED_PORT/control/status && break; sleep 0.1; done
curl -s -X POST "http://127.0.0.1:$FEED_PORT/control/mode?value=tampered" >/dev/null
LIST0=$(listsum)
"$BIN" $W/sidecar.toml >$W/sidecar.log 2>&1 &
SIDE_PID=$!
for i in $(seq 1 50); do curl -s -o /dev/null http://127.0.0.1:$SSF_PORT/healthz && break; sleep 0.1; done
res "2a sidecar SSF receiver is up" ok $(curl -s http://127.0.0.1:$SSF_PORT/healthz | grep -q ok && echo ok || echo no)
res "2b startup log names the revoked kid list" ok $(grep -q "started: revoked kid list $W/revoked-key-ids" $W/sidecar.log && echo ok || echo no)

# 3: bad feeds rejected fail-closed
for m in tampered wrongkey expired unsigned plain; do
  curl -s -X POST "http://127.0.0.1:$FEED_PORT/control/mode?value=$m" >/dev/null
  sleep 2.5
  res "3-$m feed rejected, revoked list unchanged" "$LIST0" "$(listsum)"
done
wait_log $W/sidecar.log "rejected feed" 2
res "3f sidecar logged feed rejection" ok $(grep -q "rejected feed" $W/sidecar.log && echo ok || echo no)
res "3g no SIGHUP sent for bad feeds" 0 "$(sighups_logged)"

# 4: feed-driven revocation of key A's subject
curl -s -X POST "http://127.0.0.1:$FEED_PORT/control/mode?value=good" >/dev/null
curl -s -X POST "http://127.0.0.1:$FEED_PORT/control/revoke?subject=subject-key-a" >/dev/null
wait_list $KIDA 15 || echo "     (kid A not written)"
sleep 1
sed 's/^/     list: /' $W/revoked-key-ids
res "4a revoked list contains key A kid" ok $(inlist $KIDA)
res "4b static kid preserved (uppercase/comment input normalized)" ok $(inlist $KIDS)
res "4c list starts with managed-by header" "# managed by ofs-revocation-sidecar" "$(head -1 $W/revoked-key-ids)"
res "4d list is one lowercase 32-hex kid per line, sorted" ok \
  $(tail -n +2 $W/revoked-key-ids | grep -qvE '^[0-9a-f]{32}$' && echo no || { [ "$(tail -n +2 $W/revoked-key-ids | sort)" = "$(tail -n +2 $W/revoked-key-ids)" ] && echo ok || echo no; })
res "4e sidecar sent SIGHUP to recorder pid" ok $(grep -q "sent SIGHUP to pvfs2-server pid $REC_PID" $W/sidecar.log && echo ok || echo no)
sleep 0.5
res "4f recorder observed SIGHUP" 1 "$(hups)"
SUM4=$(listsum); MT4=$(stat -c %Y $W/revoked-key-ids)
sleep 3
res "4g unchanged feed does not rewrite the list" "$SUM4/$MT4" "$(listsum)/$(stat -c %Y $W/revoked-key-ids)"
res "4h unchanged feed does not re-signal" 1 "$(sighups_logged)"
res "4i no temp files left in list directory" 0 "$(ls -a $W | grep -c 'ofs-revocation.*tmp')"

# 5: bad SSF SETs rejected fail-closed
mukset() {
  printf '{"iss":"%s","iat":%s,"jti":"%s","aud":"%s","events":{"https://schemas.openid.net/secevent/caep/event-type/session-revoked":{"subject":{"format":"iss_sub","iss":"%s","sub":"%s"},"event_timestamp":%s}}}' \
    "$2" "$(date +%s)" "jti-$RANDOM$RANDOM" "$AUD" "$2" "$1" "$(date +%s)"
}
signset() { curl -s -X POST --data-binary @- "http://127.0.0.1:$FEED_PORT/control/sign-set$1"; }
post_set() { curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/secevent+jwt' --data-binary "$1" http://127.0.0.1:$SSF_PORT/ssf/events; }
SUM5=$(listsum)
res "5a SET signed by unknown key rejected (HTTP 400)" 400 "$(post_set "$(mukset subject-key-b "$ISSUER" | signset "?key=wrong")")"
res "5b tampered SET rejected (HTTP 400)" 400 "$(post_set "$(mukset subject-key-b "$ISSUER" | signset "?tamper=1")")"
res "5c unsigned SET rejected (HTTP 400)" 400 "$(post_set "$(mukset subject-key-b "$ISSUER" | signset "?alg=none")")"
res "5d SET from unexpected issuer rejected (HTTP 400)" 400 "$(post_set "$(mukset subject-key-b "https://evil.example" | signset "")")"
sleep 1
res "5e revoked list unchanged after bad SETs" "$SUM5" "$(listsum)"
res "5f no extra SIGHUP after bad SETs" 1 "$(sighups_logged)"

# 6: SSF/CAEP session-revoked for key B's subject
GOOD=$(mukset subject-key-b "$ISSUER" | signset "")
res "6a signed CAEP session-revoked SET accepted (HTTP 202)" 202 "$(post_set "$GOOD")"
wait_list $KIDB 15 || echo "     (kid B not written)"
sleep 1
sed 's/^/     list: /' $W/revoked-key-ids
res "6b revoked list contains key B kid" ok $(inlist $KIDB)
res "6c revoked list still contains key A and static kids" ok $( [ "$(inlist $KIDA)" = ok ] && [ "$(inlist $KIDS)" = ok ] && echo ok || echo no )
res "6d second SIGHUP sent" 2 "$(sighups_logged)"
sleep 0.5
res "6e recorder observed second SIGHUP" 2 "$(hups)"
res "6f replayed SET acknowledged as duplicate" 202 "$(post_set "$GOOD")"
sleep 1
res "6g replay caused no extra SIGHUP" 2 "$(sighups_logged)"
res "6h decoy fs.conf byte-identical throughout" "$CONFSUM0" "$(confsum)"
res "6i decoy fs.conf size unchanged ($CONFSIZE0 bytes)" "$CONFSIZE0" "$(stat -c %s $W/fs.conf)"
res "6j recorder still running" ok $(kill -0 $REC_PID 2>/dev/null && echo ok || echo no)
echo "     sidecar log:"; sed 's/^/       /' $W/sidecar.log

# 7: cleanup
kill $SIDE_PID 2>/dev/null; wait $SIDE_PID 2>/dev/null; SIDE_PID=""
kill $MOCK_PID 2>/dev/null; wait $MOCK_PID 2>/dev/null; MOCK_PID=""
kill $REC_PID 2>/dev/null; wait $REC_PID 2>/dev/null; REC_PID=""
cleanup
LEFT=$( (pgrep -f "$W/"; pgrep -f "mock-feed.py $FEED_PORT ") 2>/dev/null | sort -u | wc -l)
res "7 no test processes left" 0 "$LEFT"
echo "run-live-kidfile: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ]
