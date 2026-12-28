#!/bin/bash
# Live key-mode smoke tests for the crypto-agile signature envelope.
# usage: agile-smoke.sh <install-prefix> <base-tcp-port>
# Needs a key-mode build installed at <install-prefix> (make install); it
# overwrites <install-prefix>/etc/pvfs2-clientkey.pem and uses /tmp.
# Each scenario starts a single local server with its own keys/config and
# drives it with the admin tools (credentials come from pvfs2-gencred, which
# signs with the client key; capabilities are signed by the server).
set -u
INST=$1; BASE=$2
ADM=$INST/bin
export LD_LIBRARY_PATH=$INST/lib
CKEY=$INST/etc/pvfs2-clientkey.pem
mkdir -p $INST/etc
PASS=0; FAIL=0

genkey() { # type out
  case $1 in
    rsa)     openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out $2 2>/dev/null;;
    rsa3072) openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out $2 2>/dev/null;;
    ed25519) openssl genpkey -algorithm ED25519 -out $2 2>/dev/null;;
    p256)    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out $2 2>/dev/null;;
    p384)    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-384 -out $2 2>/dev/null;;
  esac
  chmod 600 $2
}
pub() { openssl pkey -in $1 -pubout 2>/dev/null; }
# key id = first 16 bytes of SHA-256 over the DER SubjectPublicKeyInfo
kid() { openssl pkey -in $1 -pubout -outform DER 2>/dev/null | openssl dgst -sha256 -binary | head -c16 | od -An -tx1 | tr -d ' \n'; }

# start <name> <port> <serverkey> <keystore> [extra <Security> lines...]
start() {
  N=$1; PORT=$2; SK=$3; KS=$4; shift 4
  W=/tmp/ofs-agile.$PORT; rm -rf $W; mkdir -p $W
  echo "tcp://localhost:$PORT/orangefs /mnt/ofs-agile-$PORT pvfs2 defaults 0 0" > $W/tab
  export PVFS2TAB_FILE=$W/tab
  perl $ADM/pvfs2-genconfig --quiet --protocol tcp --tcpport $PORT \
    --ioservers localhost --metaservers localhost --storage $W/data --metadata $W/meta \
    --logfile $W/server.log --keystore $KS --serverkey $SK $W/fs.conf < /dev/null || return 2
  for l in "$@"; do sed -i "/<Security>/a\\        $l" $W/fs.conf; done
  $INST/sbin/pvfs2-server $W/fs.conf -f -a localhost >/dev/null 2>&1
  $INST/sbin/pvfs2-server $W/fs.conf -a localhost -p $W/server.pid >/dev/null 2>&1
  sleep 2
  MNT=/mnt/ofs-agile-$PORT
}
stop() { kill $(cat $W/server.pid 2>/dev/null) 2>/dev/null; sleep 1; pkill -f "$W/fs.conf" 2>/dev/null; }
# io <label> <expect ok|deny>  (mkdir + 20 MB write/read + ls)
io() {
  local label=$1 want=$2 got
  head -c 20000000 /dev/urandom > $W/in.bin
  if $ADM/pvfs2-mkdir $MNT/d >/dev/null 2>&1 &&
     $ADM/pvfs2-cp $W/in.bin $MNT/d/f >/dev/null 2>&1 &&
     $ADM/pvfs2-cp $MNT/d/f $W/out.bin >/dev/null 2>&1 &&
     cmp -s $W/in.bin $W/out.bin && $ADM/pvfs2-ls $MNT/d >/dev/null 2>&1
  then got=ok; else got=deny; fi
  if [ $got = $want ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-58s expect=%-4s got=%s\n" $r "$label" $want $got
}
# reuse an existing mkdir'd dir for repeated io on the same server
io2() {
  local label=$1 want=$2 got
  if $ADM/pvfs2-cp $W/in.bin $MNT/d/f$RANDOM >/dev/null 2>&1 && $ADM/pvfs2-ls $MNT/d >/dev/null 2>&1
  then got=ok; else got=deny; fi
  if [ $got = $want ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-58s expect=%-4s got=%s\n" $r "$label" $want $got
}
keystore() { # out srvkey clikey [clikey2]
  { echo "S:localhost"; pub $2; echo "C:$(hostname)"; pub $3
    [ -n "${4:-}" ] && { echo "C:$(hostname)"; pub $4; } ; } > $1
}
serr() { grep -ciE 'error|denied' $W/server.log; }

T=/tmp/ofs-agile-keys; rm -rf $T; mkdir -p $T
P=$BASE

# 1-5: algorithm matrix (server key / client key)
for pair in rsa:rsa ed25519:ed25519 p256:p256 p384:rsa3072 ed25519:p256; do
  s=${pair%%:*}; c=${pair##*:}
  genkey $s $T/s-$P.pem; genkey $c $CKEY
  keystore $T/ks-$P $T/s-$P.pem $CKEY
  start m $P $T/s-$P.pem $T/ks-$P
  io "server=$s client=$c (envelope, default policy)" ok
  echo "     server log error lines: $(serr)"
  stop; P=$((P+1))
done

# 6: legacy RSA/SHA-1 client rejected by default policy
genkey rsa $T/s-$P.pem; genkey rsa $CKEY; keystore $T/ks-$P $T/s-$P.pem $CKEY
start l $P $T/s-$P.pem $T/ks-$P
PVFS2_SIGNING_ALG=legacy-rsa-sha1 io "legacy-rsa-sha1 client, default policy" deny
grep -m1 -i "legacy" $W/server.log | sed 's/^/     log: /'
stop; P=$((P+1))

# 7: legacy client accepted with LegacyCryptoCompat yes (rolling upgrade)
start l2 $P $T/s-$((P-1)).pem $T/ks-$((P-1)) "LegacyCryptoCompat yes"
PVFS2_SIGNING_ALG=legacy-rsa-sha1 io "legacy-rsa-sha1 client, LegacyCryptoCompat yes" ok
io2 "modern client on same LegacyCryptoCompat server" ok
stop; P=$((P+1))

# 8: algorithm allow-list: ed25519 only, RSA-PSS client denied
genkey ed25519 $T/s-$P.pem; genkey rsa $CKEY; keystore $T/ks-$P $T/s-$P.pem $CKEY
start a $P $T/s-$P.pem $T/ks-$P "AllowedAlgorithms ed25519"
io "rsa-pss client vs AllowedAlgorithms ed25519" deny
stop; P=$((P+1))

# 9: zero-downtime client key rotation, then revocation of the old kid
genkey ed25519 $T/s-$P.pem; genkey ed25519 $T/c-old.pem; genkey p256 $T/c-new.pem
keystore $T/ks-$P $T/s-$P.pem $T/c-old.pem $T/c-new.pem
cp $T/c-old.pem $CKEY
start r $P $T/s-$P.pem $T/ks-$P
io "rotation: old client key (both kids trusted)" ok
cp $T/c-new.pem $CKEY
io2 "rotation: new client key (both kids trusted)" ok
stop; P=$((P+1))
OLDKID=$(kid $T/c-old.pem)
cp $T/c-old.pem $CKEY
start r2 $P $T/s-$((P-1)).pem $T/ks-$((P-1)) "RevokedKeyIDs $OLDKID"
io "revoked old kid ($OLDKID) rejected" deny
cp $T/c-new.pem $CKEY
io "new kid still accepted after revocation" ok
stop; P=$((P+1))

# 10: server refuses to start with a ServerKey that cannot meet policy
genkey rsa $T/s-$P.pem; genkey rsa $CKEY; keystore $T/ks-$P $T/s-$P.pem $CKEY
start b $P $T/s-$P.pem $T/ks-$P "AllowedAlgorithms ed25519"
if pgrep -f "$W/fs.conf" >/dev/null; then FAIL=$((FAIL+1)); echo "FAIL server started with disallowed signing algorithm";
else PASS=$((PASS+1)); echo "PASS server refuses RSA ServerKey under AllowedAlgorithms ed25519"; grep -m1 -i "SigningAlgorithm\|policy" $W/server.log | sed 's/^/     log: /'; fi
stop

echo "agile-smoke: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ]
