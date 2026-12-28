#!/bin/bash
# Live key-mode smoke test for RevokedKeyIDsFile (revocations outside
# fs.conf, re-read on SIGHUP), the server-side credential lifetime ceiling
# (MaxCredentialTimeoutSecs) and the pvfs2-ls / pvfs2-stat exit status on
# permission errors.
# usage: [CACHES=no] revoke-file-smoke.sh <install-prefix> <tcp-port> <cred-ttl-check>
# Needs a key-mode build installed at <install-prefix> (make install) and
# the cred-ttl-check helper built against it; it overwrites
# <install-prefix>/etc/pvfs2-clientkey.pem and uses /tmp.
set -u
INST=$1; PORT=$2; CTC=$3
CACHES=$(printenv CACHES || echo yes)
ADM=$INST/bin
export LD_LIBRARY_PATH=$INST/lib
CKEY=$INST/etc/pvfs2-clientkey.pem
mkdir -p $INST/etc
PASS=0; FAIL=0
W=/tmp/ofs-revfile.$PORT; rm -rf $W; mkdir -p $W
T=$W/keys; mkdir -p $T
MNT=/mnt/ofs-revfile-$PORT
PID=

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
  printf "%-4s %-66s expect=%-6s got=%s\n" $r "$1" "$2" "$3"
}
io() { # label want: 20 MB write + read back + ls, as the current CKEY
  local f=$MNT/d/f$RANDOM got=deny
  if $ADM/pvfs2-cp $W/in.bin $f >/dev/null 2>&1 &&
     $ADM/pvfs2-cp $f $W/out.bin >/dev/null 2>&1 &&
     cmp -s $W/in.bin $W/out.bin && $ADM/pvfs2-ls $MNT/d >/dev/null 2>&1
  then got=ok; fi
  rm -f $W/out.bin
  res "$1" "$2" $got
}
rc() { "$@" >/dev/null 2>&1; local r=$?; [ $r -eq 0 ] && echo 0 || echo nonzero; }
ttl() { # timeout [sleep] -> ok|deny
  local r; $CTC "$@" >$W/ctc.out 2>&1; r=$?
  case $r in 0) echo ok;; 1) echo deny;; *) echo "error$r";; esac
}
reloads() { grep -cE 'Security: reload (OK|FAILED)' $W/server.log; }
hup() {
  local n0; n0=$(reloads)
  kill -HUP $PID
  for i in $(seq 1 50); do [ $(reloads) -gt $n0 ] && break; sleep 0.2; done
  grep -E 'Security: reload (OK|FAILED)' $W/server.log | tail -1 | sed 's/^/     log: /'
}
last() { grep -E 'Security: reload (OK|FAILED)' $W/server.log | tail -1; }
alive() { [ -n "$PID" ] && kill -0 $PID 2>/dev/null && echo ok || echo dead; }
use() { cp $1 $CKEY; }
confsum() { sha256sum $W/fs.conf | cut -c1-64; }
start() {
  PID=
  $INST/sbin/pvfs2-server $W/fs.conf -a localhost -p $W/server.pid >/dev/null 2>&1
  for i in $(seq 1 25); do
    sleep 0.2
    [ -s $W/server.pid ] && kill -0 $(cat $W/server.pid) 2>/dev/null && break
  done
  sleep 1
  [ -s $W/server.pid ] && kill -0 $(cat $W/server.pid) 2>/dev/null && PID=$(cat $W/server.pid)
}
stop() {
  [ -n "$PID" ] && kill $PID 2>/dev/null
  for i in $(seq 1 25); do pgrep -f "$W/fs.conf" >/dev/null || break; sleep 0.2; done
  pkill -9 -f "$W/fs.conf" 2>/dev/null; rm -f $W/server.pid; PID=
}

genkey ed25519 $T/server.pem; genkey ed25519 $T/A.pem; genkey p256 $T/B.pem
genkey ed25519 $T/C.pem
KIDA=$(kid $T/A.pem); KIDB=$(kid $T/B.pem)
TS=$W/truststore
{ echo "S:localhost"; pub $T/server.pem; echo "C:$(hostname)"; pub $T/A.pem
  echo "C:$(hostname)"; pub $T/B.pem; } > $TS
RF=$W/revoked-kids
printf '# revoked client key ids, one per line\n\n' > $RF
head -c 20000000 /dev/urandom > $W/in.bin

echo "tcp://localhost:$PORT/orangefs $MNT pvfs2 defaults 0 0" > $W/tab
export PVFS2TAB_FILE=$W/tab
perl $ADM/pvfs2-genconfig --quiet --protocol tcp --tcpport $PORT \
  --ioservers localhost --metaservers localhost --storage $W/data --metadata $W/meta \
  --logfile $W/server.log --keystore $TS --serverkey $T/server.pem $W/fs.conf < /dev/null || exit 2
sed -i -E 's/^(\s*)Keystore /\1TrustStore /' $W/fs.conf
sed -i "/<Security>/a\\        RevokedKeyIDsFile $RF" $W/fs.conf
grep -E 'TrustStore|RevokedKeyIDs|ServerKey|Timeout' $W/fs.conf | sed 's/^\s*/     conf: /'
SUM0=$(confsum)
$INST/sbin/pvfs2-server $W/fs.conf -f -a localhost >/dev/null 2>&1
start
[ -n "$PID" ] || { echo "FAIL server did not start"; tail -5 $W/server.log; exit 1; }
echo "     server pid $PID"

# 1: start-up with a comment-only RevokedKeyIDsFile; exit codes
res "1a start-up log: RevokedKeyIDsFile with 0 revoked key ids" ok \
    $(grep -q "RevokedKeyIDsFile $RF: 0 revoked key ids" $W/server.log && echo ok || echo no)
use $T/A.pem
$ADM/pvfs2-mkdir $MNT/d >/dev/null 2>&1
io "1b key A I/O" ok
use $T/B.pem
io "1c key B I/O" ok
use $T/A.pem
res "1d trusted key: pvfs2-ls exit status" 0 $(rc $ADM/pvfs2-ls $MNT/d)
res "1e trusted key: pvfs2-ls -l exit status" 0 $(rc $ADM/pvfs2-ls -l $MNT/d)
res "1f trusted key: pvfs2-stat exit status" 0 $(rc $ADM/pvfs2-stat $MNT/d)
res "1g trusted key: pvfs2-ls of a missing path exits non-zero" nonzero $(rc $ADM/pvfs2-ls $MNT/nosuch)
res "1h trusted key: pvfs2-stat of a missing path exits non-zero" nonzero $(rc $ADM/pvfs2-stat $MNT/nosuch)
use $T/C.pem
res "1i untrusted key: pvfs2-ls exits non-zero (EPERM)" nonzero $(rc $ADM/pvfs2-ls $MNT/d)
res "1j untrusted key: pvfs2-ls -l exits non-zero" nonzero $(rc $ADM/pvfs2-ls -l $MNT/d)
res "1k untrusted key: pvfs2-ls -R exits non-zero" nonzero $(rc $ADM/pvfs2-ls -R $MNT/)
res "1l untrusted key: pvfs2-stat exits non-zero (EPERM)" nonzero $(rc $ADM/pvfs2-stat $MNT/d)
$ADM/pvfs2-ls $MNT/d 2>&1 | head -2 | sed 's/^/     untrusted pvfs2-ls: /'

# 2: revoke A by adding its kid to the file, SIGHUP
use $T/A.pem; $ADM/pvfs2-ls $MNT/d >/dev/null 2>&1   # A credential now cached
echo "$KIDA   # client key A" >> $RF
hup
# CACHES=no for builds without the credential/capability caches
if [ "$CACHES" = no ]; then PURGED='purged 0 cached entries for 1 kids'; else PURGED='purged [1-9][0-9]* cached entries for 1 kids'; fi
res "2a reload OK, one newly revoked kid, cached entries purged" ok \
    $(last | grep -q 'reload OK' && last | grep -q '(1 new)' && last | grep -qE "$PURGED" && echo ok || echo no)
res "2b log: RevokedKeyIDsFile with 1 revoked key id" ok \
    $(grep "RevokedKeyIDsFile $RF:" $W/server.log | tail -1 | grep -q ': 1 revoked key id$' && echo ok || echo no)
use $T/A.pem
io "2c key A rejected right after SIGHUP" deny
res "2d revoked key: pvfs2-ls exits non-zero" nonzero $(rc $ADM/pvfs2-ls $MNT/d)
res "2e revoked key: pvfs2-stat exits non-zero" nonzero $(rc $ADM/pvfs2-stat $MNT/d)
use $T/B.pem
io "2f key B keeps working" ok
res "2g fs.conf byte-identical after revoking a key" $SUM0 $(confsum)

# 3: malformed file: reload fails, previous revocations stay
cp $RF $RF.good
echo "not-a-key-id" >> $RF
hup
res "3a malformed file: reload FAILED, server alive" FAILED:ok "$(last | grep -oE 'reload (OK|FAILED)' | cut -d' ' -f2):$(alive)"
res "3b log names the malformed RevokedKeyIDsFile" ok \
    $(grep -q "RevokedKeyIDsFile $RF: malformed key id" $W/server.log && echo ok || echo no)
use $T/A.pem
io "3c key A still revoked" deny
use $T/B.pem
io "3d key B still works" ok
printf '%s0\n' "$KIDB" > $RF
hup
res "3e 33-digit kid: reload FAILED, B not revoked" FAILED:ok \
    "$(last | grep -oE 'reload (OK|FAILED)' | cut -d' ' -f2):$( use $T/B.pem; rc $ADM/pvfs2-ls $MNT/d | sed 's/^0$/ok/')"

# 4: missing / unreadable file
rm -f $RF
hup
res "4a missing file: reload FAILED, server alive" FAILED:ok "$(last | grep -oE 'reload (OK|FAILED)' | cut -d' ' -f2):$(alive)"
res "4b log: cannot read RevokedKeyIDsFile" ok \
    $(grep -q "RevokedKeyIDsFile $RF: cannot read" $W/server.log && echo ok || echo no)
use $T/A.pem
io "4c key A still revoked" deny
mkdir $RF
hup
res "4d directory instead of a file: reload FAILED" FAILED "$(last | grep -oE 'reload (OK|FAILED)' | cut -d' ' -f2)"
rmdir $RF
use $T/B.pem
io "4e key B still works" ok

# 5: two kids on one line, then a comment-only file lifts both
printf '# both\n%s, %s\n' "$KIDA" "$KIDB" > $RF
hup
use $T/B.pem
io "5a A and B revoked from one comma separated line: B rejected" deny
res "5b reload reported 2 revoked kids" ok $(last | grep -q ' 2 revoked kids' && echo ok || echo no)
printf '# nothing revoked\n' > $RF
hup
use $T/A.pem
io "5c comment-only file: key A accepted again" ok
use $T/B.pem
io "5d key B accepted again" ok
res "5e fs.conf still byte-identical" $SUM0 $(confsum)

# 6: restart with a kid in the file (start-up load), fs.conf unchanged
cp $RF.good $RF
OLDPID=$PID
stop; start
res "6a server restarted (new pid)" ok $( [ -n "$PID" ] && [ "$PID" != "$OLDPID" ] && echo ok || echo no)
use $T/A.pem
io "6b key A rejected after restart (file read at start-up)" deny
use $T/B.pem
io "6c key B works after restart" ok
res "6d restarted server serves the same fs.conf bytes" $SUM0 $(confsum)

# 7: start-up with a missing or malformed file fails cleanly
stop
rm -f $RF
start
res "7a start-up with a missing RevokedKeyIDsFile refused" dead $(alive)
echo "zz" > $RF
start
res "7b start-up with a malformed RevokedKeyIDsFile refused" dead $(alive)
: > $RF
start
res "7c start-up with an empty RevokedKeyIDsFile" ok $(alive)

# 8: credential lifetime ceiling (MaxCredentialTimeoutSecs default 3600 + 300)
use $T/A.pem
res "8a 60 s credential accepted" ok $(ttl 60)
res "8b default 3600 s credential accepted" ok $(ttl 3600)
res "8c 3900 s credential (ceiling incl. skew) accepted" ok $(ttl 3900)
res "8d 4000 s credential rejected" deny $(ttl 4000)
res "8e 1-day credential rejected" deny $(ttl 86400)
res "8f ten-year (315360000 s) credential rejected" deny $(ttl 315360000)
res "8g expired credential (5 s, used after 7 s) rejected" deny $(ttl 5 7)
res "8h log: lifetime exceeds MaxCredentialTimeoutSecs" ok \
    $(grep -q 'rejected: remaining lifetime .* exceeds MaxCredentialTimeoutSecs 3600 + 300 s clock skew' $W/server.log && echo ok || echo no)
io "8i normal I/O still fine" ok
stop
sed -i "/<Security>/a\\        MaxCredentialTimeoutSecs 86400" $W/fs.conf
start
res "8j MaxCredentialTimeoutSecs 86400: 1-day credential accepted" ok $(ttl 86400)
res "8k MaxCredentialTimeoutSecs 86400: ten-year credential rejected" deny $(ttl 315360000)

grep -ciE 'segfault|SIGSEGV|\[bt\]' $W/server.log | sed 's/^/     crash lines in log: /'
stop
res "9 no server process left" ok $(pgrep -f "$W/fs.conf" >/dev/null && echo left || echo ok)
echo "revoke-file-smoke: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ]
