#!/bin/bash
# Live end-to-end test: isolated OrangeFS server + ofs-s3-gw + boto3 suite.
#
# usage: test/run-live.sh <ofs-install-prefix> [ofs-port] [gateway-port]
# Everything lives under /tmp/ofs-s3-<ofs-port>; all processes started here
# are stopped on exit.  Requires a key-security OrangeFS build installed at
# <prefix> and a python3 with boto3 + cryptography (PYTHON=...).
set -u
INST=$(readlink -f "$1"); PORT=${2:-3610}; GWPORT=${3:-3620}
HERE=$(cd "$(dirname "$0")/.." && pwd)
W=/tmp/ofs-s3-$PORT
PY=${PYTHON:-python3}
GW=${GW_BIN:-$HERE/target/release/ofs-s3-gw}
MNT=/mnt/ofs-s3-$PORT
export LD_LIBRARY_PATH=$INST/lib PVFS2TAB_FILE=$W/pvfs2tab

cleanup() {
  [ -f $W/gw.pid ] && kill $(cat $W/gw.pid) 2>/dev/null
  [ -f $W/gw2.pid ] && kill $(cat $W/gw2.pid) 2>/dev/null
  [ -f $W/gw3.pid ] && kill $(cat $W/gw3.pid) 2>/dev/null
  [ -f $W/mock.pid ] && kill $(cat $W/mock.pid) 2>/dev/null
  sleep 1
  [ -f $W/server.pid ] && kill $(cat $W/server.pid) 2>/dev/null
  sleep 2
  pkill -f "$W/fs.conf" 2>/dev/null
  pkill -f "$W/gateway.toml" 2>/dev/null
  pkill -f "$W/gateway2.toml" 2>/dev/null
  pkill -f "$W/gateway3.toml" 2>/dev/null
  sleep 1
  echo "leftover processes:"; pgrep -af "$W/" || echo "  none"
}
trap cleanup EXIT

rm -rf $W; mkdir -p $W; chmod 700 $W
# --- keys: server key, host client key (compiled-in path of this build) ---
openssl genpkey -algorithm ED25519 -out $W/serverkey.pem 2>/dev/null
mkdir -p $INST/etc
[ -f $INST/etc/pvfs2-clientkey.pem ] || openssl genpkey -algorithm ED25519 -out $INST/etc/pvfs2-clientkey.pem 2>/dev/null
chmod 600 $W/serverkey.pem $INST/etc/pvfs2-clientkey.pem
{ echo "S:localhost"; openssl pkey -in $W/serverkey.pem -pubout 2>/dev/null
  echo "C:$(hostname)"; openssl pkey -in $INST/etc/pvfs2-clientkey.pem -pubout 2>/dev/null; } > $W/keystore
# --- OrangeFS server ---
perl $INST/bin/pvfs2-genconfig --quiet --protocol tcp --tcpport $PORT \
  --ioservers localhost --metaservers localhost --storage $W/data --metadata $W/meta \
  --logfile $W/server.log --keystore $W/keystore --serverkey $W/serverkey.pem $W/fs.conf < /dev/null || exit 2
# BOUNDARY=on starts the server with EncBoundaryEnforce yes (default: as generated).
if [ "${BOUNDARY:-off}" = on ]; then
  sed -i "s/EncBoundaryEnforce no/EncBoundaryEnforce yes/" $W/fs.conf
  grep -q "EncBoundaryEnforce yes" $W/fs.conf || printf '\tEncBoundaryEnforce yes\n' >> $W/fs.conf
fi
grep -i EncBoundaryEnforce $W/fs.conf
echo "tcp://localhost:$PORT/orangefs $MNT pvfs2 defaults 0 0" > $W/pvfs2tab
$INST/sbin/pvfs2-server $W/fs.conf -f -a localhost > $W/mkfs.out 2>&1
$INST/sbin/pvfs2-server $W/fs.conf -a localhost -p $W/server.pid > $W/server.out 2>&1
sleep 2
$INST/bin/pvfs2-ping -m $MNT > $W/ping.out 2>&1 || { echo "server not up"; tail $W/ping.out; exit 3; }
echo "OrangeFS server up on port $PORT"
# S3 namespace root (world-writable so mapped identities can create buckets) + a directory OUTSIDE it
$INST/bin/pvfs2-mkdir $MNT/s3 && $INST/bin/pvfs2-chmod 777 $MNT/s3
$INST/bin/pvfs2-mkdir $MNT/outside && echo "top secret outside the S3 root" > $W/secret.txt && \
  $INST/bin/pvfs2-cp $W/secret.txt $MNT/outside/secret.txt >/dev/null
# --- STS trust material (test-only, generated per run, never committed) ---
openssl rand -hex 32 > $W/master.key; chmod 600 $W/master.key
openssl genpkey -algorithm ed25519 -out $W/issuer-ed25519.pem 2>/dev/null
openssl pkey -in $W/issuer-ed25519.pem -pubout -out $W/issuer-ed25519.pub.pem
: > $W/revoked-subjects
cat > $W/gateway.toml <<EOF
listen = "127.0.0.1:$GWPORT"
region = "us-east-1"

[orangefs]
root = "/s3"
client_key = "$INST/etc/pvfs2-clientkey.pem"
blocking_threads = 8
io_chunk_bytes = 4194304

[sts]
master_key_file = "$W/master.key"
jwt_issuer = "https://issuer.test.example.org"
jwt_audience = "ofs-s3-gateway"
jwt_public_key = "$W/issuer-ed25519.pub.pem"
jwt_algorithms = ["EdDSA"]
revoked_subjects_file = "$W/revoked-subjects"
default_session_secs = 3600
max_session_secs = 3600

[[identity]]
subject = "agent-a@org-one.example"
uid = 2001
gid = 2001

[[identity]]
subject = "agent-b@org-two.example"
uid = 2002
gid = 2002

[[identity]]
subject = "agent-revoked@org-one.example"
uid = 2003
gid = 2003

[[identity]]
subject = "agent-late-revoke@org-one.example"
uid = 2004
gid = 2004

# the local test user's own uid, so the POSIX CLI tools (which sign as the
# invoking user) can write into this identity's bucket
[[identity]]
subject = "agent-posix@org-one.example"
uid = $(id -u)
gid = $(id -g)
EOF
[ "$(id -u)" = 0 ] && { echo "run as an unprivileged user"; exit 5; }
RUST_LOG=${RUST_LOG:-info} $GW --config $W/gateway.toml > $W/gw.log 2>&1 &
echo $! > $W/gw.pid
for i in $(seq 1 50); do grep -q listening $W/gw.log && break; sleep 0.2; done
grep listening $W/gw.log || { echo "gateway failed"; cat $W/gw.log; exit 4; }
# second, independent gateway process sharing only the master key and trust
# config (active-active redundancy: sessions minted on one verify on the other)
GWPORT2=$((GWPORT + 1))
sed "s/127.0.0.1:$GWPORT/127.0.0.1:$GWPORT2/" $W/gateway.toml > $W/gateway2.toml
RUST_LOG=${RUST_LOG:-info} $GW --config $W/gateway2.toml > $W/gw2.log 2>&1 &
echo $! > $W/gw2.pid
for i in $(seq 1 50); do grep -q listening $W/gw2.log && break; sleep 0.2; done
# --- hardened gateway 3: native TLS, live JWKS, signed revocation feed,
#     delegated session policies, encrypted objects (all test-only material) ---
GWPORT3=$((GWPORT + 2)); MOCKPORT=$((PORT + 20))
cat > $W/openssl-ext.cnf <<EOF
[srv]
subjectAltName = IP:127.0.0.1, DNS:localhost
basicConstraints = CA:FALSE
keyUsage = digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
EOF
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj "/CN=ofs-s3 test CA" \
  -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" \
  -keyout $W/ca.key -out $W/ca.pem 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=localhost" -keyout $W/tls.key -out $W/tls.csr 2>/dev/null
openssl x509 -req -in $W/tls.csr -CA $W/ca.pem -CAkey $W/ca.key -CAcreateserial -days 1 \
  -extfile $W/openssl-ext.cnf -extensions srv -out $W/tls.pem 2>/dev/null
chmod 600 $W/tls.key $W/ca.key
for k in jwks-k1 jwks-k2 feed-signer evil; do openssl genpkey -algorithm ed25519 -out $W/$k.pem 2>/dev/null; done
openssl pkey -in $W/feed-signer.pem -pubout -out $W/feed-signer.pub.pem
openssl rand -hex 32 > $W/kek-a.hex; openssl rand -hex 32 > $W/kek-b.hex; chmod 600 $W/kek-a.hex $W/kek-b.hex
$PY $HERE/test/mock-trust.py $MOCKPORT $W $W/tls.pem $W/tls.key > $W/mock.log 2>&1 &
echo $! > $W/mock.pid
for i in $(seq 1 50); do grep -q "mock trust up" $W/mock.log && break; sleep 0.2; done
cat > $W/gateway3.toml <<EOF
listen = "127.0.0.1:$GWPORT3"
region = "us-east-1"

[tls]
cert_file = "$W/tls.pem"
key_file = "$W/tls.key"

[orangefs]
root = "/s3"
client_key = "$INST/etc/pvfs2-clientkey.pem"
blocking_threads = 8
io_chunk_bytes = 1048576

[sts]
master_key_file = "$W/master.key"
jwt_issuer = "https://issuer.test.example.org"
jwt_audience = "ofs-s3-gateway"
jwt_algorithms = ["EdDSA"]
default_session_secs = 3600
max_session_secs = 3600

[sts.jwks]
url = "https://127.0.0.1:$MOCKPORT/jwks"
ca_file = "$W/ca.pem"
refresh_secs = 1

[revocation]
feed_url = "https://127.0.0.1:$MOCKPORT/.well-known/revoked-subjects"
issuer = "https://trust.test.example.org"
trusted_keys = ["$W/feed-signer.pub.pem"]
ca_file = "$W/ca.pem"
poll_secs = 1

[encryption]
kek_file = "$W/kek-a.hex"
kek_id = "kek-a"
previous = [{ kek_id = "kek-b", kek_file = "$W/kek-b.hex" }]
buckets = ["enc-bucket"]
allow_request_header = true

# a human at an organization, mapped to the local test uid so the POSIX
# CLI tools can inspect (and set directory policies on) the same files
[[identity]]
subject = "human@org-one.example"
uid = $(id -u)
gid = $(id -g)
EOF
RUST_LOG=${RUST_LOG:-info} $GW --config $W/gateway3.toml > $W/gw3.log 2>&1 &
echo $! > $W/gw3.pid
for i in $(seq 1 50); do grep -q listening $W/gw3.log && break; sleep 0.2; done
grep listening $W/gw3.log || { echo "gateway 3 failed"; cat $W/gw3.log; exit 6; }
# test-only in-place byte flipper for the tamper checks (needs pvfs2-enc in $INST/bin too)
cc -O1 -I$INST/include -o $W/ofs-poke $HERE/test/ofs-poke.c -L$INST/lib -lpvfs2 -Wl,-rpath,$INST/lib || { echo "cannot build test/ofs-poke.c"; exit 7; }
[ -x $INST/bin/pvfs2-enc ] || { echo "$INST/bin/pvfs2-enc missing (needs a libpvfs2 with client-side encryption)"; exit 8; }
# Encryption-aware inspection tools.  With EncBoundaryEnforce yes the server
# refuses raw reads of ciphertext and encryption xattr writes from clients
# that do not declare encryption awareness, and the stock pvfs2-cp and
# pvfs2-xattr do not.  Build the test stand-ins (test/cp-aware.c,
# test/xattr-aware.c) and use them in place of those two tools.  OFS_BIN, if
# set by the caller, is used as is.
if [ -z "${OFS_BIN:-}" ] && [ "${BOUNDARY:-off}" = on ]; then
  mkdir -p $W/aware-bin
  for f in $INST/bin/*; do ln -sf "$f" $W/aware-bin/; done
  cc -O1 -I$INST/include -o $W/aware-bin/pvfs2-cp $HERE/test/cp-aware.c -L$INST/lib -lpvfs2 -Wl,-rpath,$INST/lib || { echo "cannot build test/cp-aware.c"; exit 7; }
  cc -O1 -I$INST/include -o $W/aware-bin/pvfs2-xattr $HERE/test/xattr-aware.c -L$INST/lib -lpvfs2 -Wl,-rpath,$INST/lib || { echo "cannot build test/xattr-aware.c"; exit 7; }
  OFS_BIN=$W/aware-bin
  echo "using encryption-aware pvfs2-cp and pvfs2-xattr from $OFS_BIN"
fi
# --- suites ---
rc=0
if [ -z "${SKIP_BASE:-}" ]; then
  OFS_BIN=${OFS_BIN:-$INST/bin} OFS_MNT=$MNT WORK=$W GW_URL=http://127.0.0.1:$GWPORT GW2_URL=http://127.0.0.1:$GWPORT2 $PY $HERE/test/e2e_s3.py
  rc=$?
fi
OFS_BIN=${OFS_BIN:-$INST/bin} OFS_MNT=$MNT WORK=$W GW_URL=http://127.0.0.1:$GWPORT GW3_URL=https://127.0.0.1:$GWPORT3 \
  MOCK_URL=https://127.0.0.1:$MOCKPORT $PY $HERE/test/e2e_hardening.py
rc2=$?
[ $rc -eq 0 ] && rc=$rc2
# Optional encryption-boundary regression checks (test/e2e_boundary.py).
if [ -n "${RUN_BOUNDARY:-}" ]; then
  BOUNDARY=${BOUNDARY:-off} OFS_BIN=${OFS_BIN:-$INST/bin} OFS_MNT=$MNT WORK=$W GW_URL=http://127.0.0.1:$GWPORT GW3_URL=https://127.0.0.1:$GWPORT3 MOCK_URL=https://127.0.0.1:$MOCKPORT $PY $HERE/test/e2e_boundary.py
  rc3=$?
  [ $rc -eq 0 ] && rc=$rc3
fi
echo "gateway internal errors/panics: $(cat $W/gw.log $W/gw2.log $W/gw3.log | grep -cE 'InternalError|panicked')"
echo "server log errors:  $(grep -ciE 'error|failed verification' $W/server.log)"
exit $rc
