#!/bin/bash
# Live check of in-process key-mode credential signing in libpvfs2.
# usage: inproc-sign-smoke.sh <install-prefix> <tcp-port> <bench-binary> [n]
# Needs a key-mode build installed at <install-prefix> and the
# inproc-sign-bench program built against it; overwrites
# <install-prefix>/etc/pvfs2-clientkey.pem and uses /tmp.
set -u
INST=$1; PORT=$2; BENCH=$3; N=${4:-500}
ADM=$INST/bin
export LD_LIBRARY_PATH=$INST/lib
CKEY=$INST/etc/pvfs2-clientkey.pem
mkdir -p $INST/etc
PASS=0; FAIL=0
ok()   { PASS=$((PASS+1)); printf "PASS %s\n" "$1"; }
bad()  { FAIL=$((FAIL+1)); printf "FAIL %s\n" "$1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
genkey() { case $1 in
  ed25519) openssl genpkey -algorithm ED25519 -out $2 2>/dev/null;;
  p256) openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out $2 2>/dev/null;;
  rsa) openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out $2 2>/dev/null;;
  esac; chmod 600 $2; }

W=/tmp/ofs-inproc.$PORT; rm -rf $W; mkdir -p $W/k
genkey ed25519 $W/k/s.pem
for t in ed25519 p256 rsa; do genkey $t $W/k/c-$t.pem; done
genkey ed25519 $W/k/c-ed25519-new.pem
{ echo "S:localhost"; openssl pkey -in $W/k/s.pem -pubout
  for t in ed25519 p256 rsa ed25519-new; do echo "C:$(hostname)"; openssl pkey -in $W/k/c-$t.pem -pubout; done; } > $W/k/ks 2>/dev/null
echo "tcp://localhost:$PORT/orangefs /mnt/ofs-inproc-$PORT pvfs2 defaults 0 0" > $W/tab
export PVFS2TAB_FILE=$W/tab
perl $ADM/pvfs2-genconfig --quiet --protocol tcp --tcpport $PORT \
  --ioservers localhost --metaservers localhost --storage $W/data --metadata $W/meta \
  --logfile $W/server.log --keystore $W/k/ks --serverkey $W/k/s.pem $W/fs.conf < /dev/null >/dev/null || exit 2
$INST/sbin/pvfs2-server $W/fs.conf -f -a localhost >/dev/null 2>&1
$INST/sbin/pvfs2-server $W/fs.conf -a localhost -p $W/server.pid >/dev/null 2>&1
sleep 2
M=/mnt/ofs-inproc-$PORT
trap 'kill $(cat $W/server.pid 2>/dev/null) 2>/dev/null; sleep 1; pkill -f "$W/fs.conf" 2>/dev/null' EXIT

io() { # mkdir + 20 MB write/read + ls
  head -c 20000000 /dev/urandom > $W/in.bin; local d=$M/d$RANDOM
  $ADM/pvfs2-mkdir $d >/dev/null 2>&1 && $ADM/pvfs2-cp $W/in.bin $d/f >/dev/null 2>&1 &&
  $ADM/pvfs2-cp $d/f $W/out.bin >/dev/null 2>&1 && cmp -s $W/in.bin $W/out.bin &&
  $ADM/pvfs2-ls $d >/dev/null 2>&1; }
dbg() { rm -f $W/dbg; PVFS2_DEBUGMASK=security PVFS2_DEBUGFILE=$W/dbg "$@" >/dev/null 2>&1; }

cp $W/k/c-ed25519.pem $CKEY; chmod 600 $CKEY
dbg $ADM/pvfs2-ls $M
check "default: credential signed in-process (no fork/exec)" "grep -q 'in-process credential signing: signed' $W/dbg && ! grep -q 'Executing pvfs2-gencred' $W/dbg"
check "  in-process credential accepted: mkdir + 20 MB I/O + ls" "io"
dbg env PVFS2_FORCE_GENCRED_EXEC=1 $ADM/pvfs2-ls $M
check "PVFS2_FORCE_GENCRED_EXEC=1: pvfs2-gencred is executed" "grep -q 'Executing pvfs2-gencred' $W/dbg && ! grep -q 'signed credential' $W/dbg"
check "  exec credential accepted: mkdir + 20 MB I/O + ls" "PVFS2_FORCE_GENCRED_EXEC=1 io"
for t in p256 rsa; do
  cp $W/k/c-$t.pem $CKEY
  dbg $ADM/pvfs2-ls $M
  check "$t client key: signed in-process and accepted" "grep -q 'in-process credential signing: signed' $W/dbg && io"
done
cp $W/k/c-rsa.pem $CKEY
check "legacy-rsa-sha1 in-process credential rejected by default policy" "! PVFS2_SIGNING_ALG=legacy-rsa-sha1 io"
check "unknown PVFS2_SIGNING_ALG falls back to pvfs2-gencred (which reports it)" "dbg env PVFS2_SIGNING_ALG=bogus $ADM/pvfs2-ls $M; grep -q 'Executing pvfs2-gencred' $W/dbg"

# unreadable key: in-process signing cannot open it and falls back to
# pvfs2-gencred unchanged (here gencred cannot read it either -> unsigned)
cp $W/k/c-ed25519.pem $CKEY; chmod 000 $CKEY
dbg $ADM/pvfs2-ls $M
check "unreadable key: falls back to executing pvfs2-gencred" "grep -q 'cannot open' $W/dbg && grep -q 'Executing pvfs2-gencred' $W/dbg"
check "  unsigned credential then denied for secure operations" "! io"
chmod 600 $CKEY

# PVFS2KEY_FILE honored by the in-process path
cp $W/k/c-p256.pem $W/k/alt.pem; chmod 600 $W/k/alt.pem
check "PVFS2KEY_FILE honored in-process" "PVFS2KEY_FILE=$W/k/alt.pem io && dbg env PVFS2KEY_FILE=$W/k/alt.pem $ADM/pvfs2-ls $M && grep -q 'loaded client key $W/k/alt.pem' $W/dbg"

# byte-for-byte: Ed25519 is deterministic, so same-second credentials from
# both paths must encode identically, also after an in-place key rotation
# (the replacement is staged beside the key so rename(2) is atomic)
cp $W/k/c-ed25519.pem $CKEY; cp $W/k/c-ed25519-new.pem $CKEY.rot; chmod 600 $CKEY.rot
ISB_EQUIV_ONLY=1 ISB_ROTATE_SRC=$CKEY.rot ISB_ROTATE_DST=$CKEY $BENCH 1 > $W/eq.out 2>&1
cat $W/eq.out | sed 's/^/     /'
check "in-process credential byte-identical to pvfs2-gencred (Ed25519)" "[ \$(grep -c '^PASS in-process credential is byte-identical' $W/eq.out) = 2 ]"
check "  key cache reloaded after in-place key rotation (same process)" "grep -q 'rotated in place' $W/eq.out"
check "  rotated key accepted by the server" "io"

# latency: credential generation and fresh-credential metadata op
for t in ed25519 p256 rsa; do
  cp $W/k/c-$t.pem $CKEY
  echo "     --- client key $t ($N iterations each)"
  $BENCH $N --live 2>&1 | grep -E '^  (gen|fresh)' | sed 's/^/   /'
done
echo "     server log error lines (excluding the expected legacy/unsigned denials): $(grep -ciE ' error' $W/server.log)"
echo "inproc-sign-smoke: $PASS passed, $FAIL failed"
[ $FAIL = 0 ]
