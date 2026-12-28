#!/bin/bash
# Live key-mode smoke test for SIGHUP reload of the security trust state
# (Milestone 3): TrustStore, RevokedKeyIDs and CryptoProfile change on a
# running server without a restart, and a bad reload is fail-safe.
# usage: sighup-smoke.sh <install-prefix> <tcp-port>
# Needs a key-mode build installed at <install-prefix> (make install); it
# overwrites <install-prefix>/etc/pvfs2-clientkey.pem and uses /tmp.
set -u
INST=$1; PORT=$2
ADM=$INST/bin
export LD_LIBRARY_PATH=$INST/lib
CKEY=$INST/etc/pvfs2-clientkey.pem
mkdir -p $INST/etc
PASS=0; FAIL=0
W=/tmp/ofs-sighup.$PORT; rm -rf $W; mkdir -p $W
T=$W/keys; mkdir -p $T
MNT=/mnt/ofs-sighup-$PORT

genkey() { # type out
  case $1 in
    ed25519) openssl genpkey -algorithm ED25519 -out $2 2>/dev/null;;
    p256)    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out $2 2>/dev/null;;
  esac
  chmod 600 $2
}
pub() { openssl pkey -in $1 -pubout 2>/dev/null; }
kid() { openssl pkey -in $1 -pubout -outform DER 2>/dev/null | openssl dgst -sha256 -binary | head -c16 | od -An -tx1 | tr -d ' \n'; }
res() { # label want got
  if [ "$3" = "$2" ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-64s expect=%-4s got=%s\n" $r "$1" "$2" "$3"
}
# io <label> <expect ok|deny>: 20 MB write + read back + ls, as the current CKEY
io() {
  local f=$MNT/d/f$RANDOM got=deny
  if $ADM/pvfs2-cp $W/in.bin $f >/dev/null 2>&1 &&
     $ADM/pvfs2-cp $f $W/out.bin >/dev/null 2>&1 &&
     cmp -s $W/in.bin $W/out.bin && $ADM/pvfs2-ls $MNT/d >/dev/null 2>&1
  then got=ok; fi
  rm -f $W/out.bin
  res "$1" "$2" $got
}
reloads() { grep -cE 'Security: reload (OK|FAILED)' $W/server.log; }
# hup: send SIGHUP and wait for the reload summary line
hup() {
  local n0; n0=$(reloads)
  kill -HUP $PID
  for i in $(seq 1 50); do [ $(reloads) -gt $n0 ] && break; sleep 0.2; done
  grep -E 'Security: reload (OK|FAILED)' $W/server.log | tail -1 | sed 's/^/     log: /'
}
alive() { kill -0 $PID 2>/dev/null && echo ok || echo dead; }
use() { cp $1 $CKEY; }

genkey ed25519 $T/server.pem; genkey ed25519 $T/A.pem; genkey p256 $T/B.pem
KIDA=$(kid $T/A.pem)
TS=$W/truststore
{ echo "S:localhost"; pub $T/server.pem; echo "C:$(hostname)"; pub $T/A.pem; } > $TS
head -c 20000000 /dev/urandom > $W/in.bin

echo "tcp://localhost:$PORT/orangefs $MNT pvfs2 defaults 0 0" > $W/tab
export PVFS2TAB_FILE=$W/tab
perl $ADM/pvfs2-genconfig --quiet --protocol tcp --tcpport $PORT \
  --ioservers localhost --metaservers localhost --storage $W/data --metadata $W/meta \
  --logfile $W/server.log --keystore $TS --serverkey $T/server.pem $W/fs.conf < /dev/null || exit 2
# unified names: TrustStore instead of KeyStore, explicit CryptoProfile
sed -i -E 's/^(\s*)Keystore /\1TrustStore /' $W/fs.conf
sed -i "/<Security>/a\\        CryptoProfile modern" $W/fs.conf
grep -E 'TrustStore|CryptoProfile|ServerKey' $W/fs.conf | sed 's/^\s*/     conf: /'
$INST/sbin/pvfs2-server $W/fs.conf -f -a localhost >/dev/null 2>&1
$INST/sbin/pvfs2-server $W/fs.conf -a localhost -p $W/server.pid >/dev/null 2>&1
sleep 2
PID=$(cat $W/server.pid 2>/dev/null)
[ -n "$PID" ] || { echo "FAIL server did not start"; exit 1; }
echo "     server pid $PID"

# 1: start-up with TrustStore + CryptoProfile; key A trusted, B not
use $T/A.pem
$ADM/pvfs2-mkdir $MNT/d >/dev/null 2>&1
io "1a key A I/O (TrustStore/CryptoProfile config)" ok
use $T/B.pem
io "1b key B before it is in the TrustStore" deny

# 2: add key B to the TrustStore, SIGHUP
{ echo "C:$(hostname)"; pub $T/B.pem; } >> $TS
hup
use $T/B.pem
io "2a key B immediately after SIGHUP (no restart)" ok
use $T/A.pem
io "2b key A still trusted" ok
io "2c key A again (credential now cached)" ok

# 3: revoke A's kid in the config, SIGHUP
sed -i "/<Security>/a\\        RevokedKeyIDs $KIDA" $W/fs.conf
hup
use $T/A.pem
io "3a key A rejected right after SIGHUP (kid $KIDA)" deny
use $T/B.pem
io "3b key B keeps working" ok
P=$(grep -E 'Security: reload OK' $W/server.log | tail -1 | grep -oE 'purged [0-9]+ cached entries for [0-9]+ kids')
echo "     $P"
res "3c reload reported one newly revoked kid" ok \
    $(grep -E 'Security: reload OK' $W/server.log | tail -1 | grep -q '(1 new)' && echo ok || echo no)

# 4: corrupt the TrustStore, SIGHUP: fail-safe
cp $TS $TS.good
{ echo "S:localhost"; echo "-----BEGIN PUBLIC KEY-----"; echo "garbage"; echo "-----END PUBLIC KEY-----"; } > $TS
hup
res "4a server alive after a bad TrustStore" ok $(alive)
res "4b reload reported FAILED, previous trust kept" ok \
    $(grep -E 'Security: reload' $W/server.log | tail -1 | grep -q 'FAILED' && echo ok || echo no)
use $T/B.pem
io "4c key B still works with the previous trust store" ok
use $T/A.pem
io "4d key A still revoked" deny
: > $TS
hup
res "4e empty TrustStore refused, server alive" ok \
    $( [ $(alive) = ok ] && grep -E 'Security: reload' $W/server.log | tail -1 | grep -q FAILED && echo ok || echo no)
cp $TS.good $TS

# 5: CryptoProfile strict live (P-256 key B refused), then back to modern
sed -i -E 's/CryptoProfile modern/CryptoProfile strict/' $W/fs.conf
hup
use $T/B.pem
io "5a CryptoProfile strict: P-256 key B refused" deny
sed -i -E 's/CryptoProfile strict/CryptoProfile modern/' $W/fs.conf
hup
io "5b CryptoProfile modern again: key B accepted" ok

# 6: lift the revocation
sed -i "/RevokedKeyIDs/d" $W/fs.conf
hup
use $T/A.pem
io "6a revocation lifted: key A accepted" ok

# 7: SIGHUP burst; still one server, same pid
for i in $(seq 1 20); do kill -HUP $PID; done
sleep 3
res "7a server alive after 20 back-to-back SIGHUPs" ok $(alive)
use $T/B.pem
io "7b key B I/O after the burst" ok
res "7c same server pid throughout (never restarted)" ok \
    $( [ "$(pgrep -f "$W/fs.conf" | head -1)" = "$PID" ] && echo ok || echo no)

grep -ciE 'segfault|SIGSEGV|\[bt\]' $W/server.log | sed 's/^/     crash lines in log: /'
kill $PID 2>/dev/null; sleep 2; pkill -f "$W/fs.conf" 2>/dev/null
res "8 no server process left" ok $(pgrep -f "$W/fs.conf" >/dev/null && echo left || echo ok)
echo "sighup-smoke: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ]
