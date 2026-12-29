#!/bin/bash
# Stand up none, key, and PKI OrangeFS servers for a LAN test.
#
#   ./start-test-servers.sh PREFIX WORKDIR WINDOWS_ISSUER SERVER_ADDR [WIN_USER]
#
# WINDOWS_ISSUER is case-sensitive and must equal C: followed by the
# Windows gethostname() output, for example C:WINDOWS-GL9BRBJ.
# SERVER_ADDR is the address Windows clients will use, not localhost,
# unless the client runs on this same host.
# WIN_USER defaults to Docker. Certificates are also written for SYSTEM
# and for WIN_USER.
#
# PKI with user-mode server needs a server built --enable-security=cert.
# The server checks the user certificate against TrustStore/CAFile and
# signs capabilities with ServerKey. LDAP is not required for
# user-mode server. user-mode ldap is not implemented by the WinFsp client.
set -eu

PREFIX=${1:?usage: start-test-servers.sh PREFIX WORKDIR WINDOWS_ISSUER SERVER_ADDR [WIN_USER]}
WORKDIR=${2:?missing WORKDIR}
ISSUER=${3:?missing WINDOWS_ISSUER}
SERVER_ADDR=${4:?missing SERVER_ADDR}
WIN_USER=${5:-Docker}
BIN=$PREFIX/bin
SBIN=$PREFIX/sbin
test -x "$SBIN/pvfs2-server" || SBIN=$PREFIX/sbin
test -x "$SBIN/pvfs2-server" || { echo "pvfs2-server not found under $PREFIX" >&2; exit 1; }
test -x "$BIN/pvfs2-genconfig" || BIN=$PREFIX/sbin
test -f "$BIN/pvfs2-genconfig" || { echo "pvfs2-genconfig not found under $PREFIX" >&2; exit 1; }

case "$ISSUER" in
    C:*) ;;
    *) echo "WINDOWS_ISSUER must start with C: and match Windows gethostname()" >&2; exit 1 ;;
esac

mkdir -p "$WORKDIR/keys" "$WORKDIR/client-secrets/key/alg" \
    "$WORKDIR/client-secrets/enc" "$WORKDIR/client-secrets/pki" "$WORKDIR/pki"

genkey() { openssl genpkey -algorithm ED25519 -out "$1"; chmod 600 "$1"; }
pub() { openssl pkey -in "$1" -pubout; }
kek_id() {
    python3 - "$1" <<'PY'
import hashlib, sys
kek = open(sys.argv[1], "rb").read()
print("k-" + hashlib.sha256(b"OFS-ENC-KEK-ID" + kek).hexdigest()[:16])
PY
}

if [ ! -f "$WORKDIR/keys/server-key.pem" ]; then
    genkey "$WORKDIR/keys/server-key.pem"
    genkey "$WORKDIR/keys/server-pki.pem"
    genkey "$WORKDIR/keys/linux-client.pem"
    genkey "$WORKDIR/client-secrets/key/alg/ed25519.pem"
    openssl rand 32 > "$WORKDIR/client-secrets/enc/kek.bin"
    openssl rand 32 > "$WORKDIR/client-secrets/enc/kek2.bin"
    ID1=$(kek_id "$WORKDIR/client-secrets/enc/kek.bin")
    ID2=$(kek_id "$WORKDIR/client-secrets/enc/kek2.bin")
    HEX1=$(od -An -tx1 "$WORKDIR/client-secrets/enc/kek.bin" | tr -d ' \n')
    HEX2=$(od -An -tx1 "$WORKDIR/client-secrets/enc/kek2.bin" | tr -d ' \n')
    printf '%s %s\n%s %s\n' "$ID1" "$HEX1" "$ID2" "$HEX2" \
        > "$WORKDIR/client-secrets/enc/kek.ring"
    printf '%s\n' "$ID1" > "$WORKDIR/client-secrets/enc/kek.id"
    printf '%s\n' "$ID2" > "$WORKDIR/client-secrets/enc/kek2.id"

    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 \
        -subj "/O=OrangeFS-WinFsp/CN=ofs-ca" -keyout "$WORKDIR/pki/ca.key" \
        -out "$WORKDIR/client-secrets/pki/ca.pem" >/dev/null 2>&1
    for user in "$WIN_USER" SYSTEM; do
        openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
            -subj "/O=OrangeFS-WinFsp/CN=$user" \
            -keyout "$WORKDIR/client-secrets/pki/$user.key" \
            -out "$WORKDIR/pki/$user.csr" >/dev/null 2>&1
        openssl x509 -req -in "$WORKDIR/pki/$user.csr" \
            -CA "$WORKDIR/client-secrets/pki/ca.pem" -CAkey "$WORKDIR/pki/ca.key" \
            -CAcreateserial -days 30 \
            -out "$WORKDIR/client-secrets/pki/$user.pem" >/dev/null 2>&1
        chmod 600 "$WORKDIR/client-secrets/pki/$user.key"
    done
fi

LINUX_ISSUER="C:$(hostname)"
{
    echo "S:$SERVER_ADDR"
    pub "$WORKDIR/keys/server-key.pem"
    echo "$ISSUER"
    pub "$WORKDIR/client-secrets/key/alg/ed25519.pem"
    echo "$LINUX_ISSUER"
    pub "$WORKDIR/keys/linux-client.pem"
} > "$WORKDIR/keys/truststore"

start_one() {
    name=$1
    port=$2
    mode=$3
    dir=$WORKDIR/$name
    mkdir -p "$dir/data" "$dir/meta"
    conf=$dir/fs.conf
    if [ "$mode" = key ]; then
        perl "$BIN/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$port" \
            --ioservers "$SERVER_ADDR" --metaservers "$SERVER_ADDR" \
            --storage "$dir/data" --metadata "$dir/meta" \
            --logfile "$dir/server.log" --fsname orangefs \
            --keystore "$WORKDIR/keys/truststore" \
            --serverkey "$WORKDIR/keys/server-key.pem" "$conf" < /dev/null
        sed -i -E 's/^(\s*)Keystore /\1TrustStore /' "$conf"
        sed -i "/<Security>/a\\        CryptoProfile modern" "$conf"
    elif [ "$mode" = pki ]; then
        perl "$BIN/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$port" \
            --ioservers "$SERVER_ADDR" --metaservers "$SERVER_ADDR" \
            --storage "$dir/data" --metadata "$dir/meta" \
            --logfile "$dir/server.log" --fsname orangefs \
            --cafile "$WORKDIR/client-secrets/pki/ca.pem" \
            --serverkey "$WORKDIR/keys/server-pki.pem" "$conf" < /dev/null
        sed -i -E 's/^(\s*)CAFile /\1TrustStore /' "$conf"
        { echo "S:$SERVER_ADDR"; pub "$WORKDIR/keys/server-pki.pem"; } > "$dir/keystore"
        sed -i "/<Security>/a\\        KeyStore $dir/keystore" "$conf"
        sed -i "/<Security>/a\\        CryptoProfile modern" "$conf"
    else
        perl "$BIN/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$port" \
            --ioservers "$SERVER_ADDR" --metaservers "$SERVER_ADDR" \
            --storage "$dir/data" --metadata "$dir/meta" \
            --logfile "$dir/server.log" --fsname orangefs "$conf" < /dev/null
    fi
    if [ ! -f "$dir/formatted" ]; then
        "$SBIN/pvfs2-server" "$conf" -f -a "$SERVER_ADDR" > "$dir/mkfs.log" 2>&1 \
            || { echo "format failed for $name" >&2; cat "$dir/mkfs.log" >&2; exit 1; }
        touch "$dir/formatted"
    fi
    "$SBIN/pvfs2-server" "$conf" -a "$SERVER_ADDR" -p "$dir/server.pid"
    for i in 1 2 3 4 5 6 7 8 9 10; do
        if [ -s "$dir/server.pid" ] && kill -0 "$(cat "$dir/server.pid")" 2>/dev/null; then
            break
        fi
        sleep 0.3
    done
    if [ ! -s "$dir/server.pid" ] || ! kill -0 "$(cat "$dir/server.pid")" 2>/dev/null; then
        echo "server $name did not start" >&2
        tail -20 "$dir/server.log" >&2 || true
        exit 1
    fi
    echo "tcp://$SERVER_ADDR:$port/orangefs /mnt/ofs-$name pvfs2 defaults 0 0" > "$dir/tab"
}

start_one none 3335 none
start_one key 3336 key
start_one pki 3337 pki

seed_none() {
    export PVFS2TAB_FILE=$WORKDIR/none/tab
    MK=$BIN/pvfs2-mkdir
    test -x "$MK" || { echo "pvfs2-mkdir missing; create /mixed before the Windows checks" >&2; exit 1; }
    for d in /mixed /mixed/plain /mixed/enc-a /mixed/enc-b /mixed/enc-a/open /mixed/bad-policy; do
        "$MK" "$d" || { echo "mkdir $d failed" >&2; exit 1; }
    done
    test -x "$BIN/pvfs2-enc" || { echo "pvfs2-enc missing" >&2; exit 1; }
    "$BIN/pvfs2-enc" policy set --kek-id "$(cat "$WORKDIR/client-secrets/enc/kek.id")" \
        /mixed/enc-a || { echo "policy set enc-a failed" >&2; exit 1; }
    "$BIN/pvfs2-enc" policy set --kek-id "$(cat "$WORKDIR/client-secrets/enc/kek2.id")" \
        /mixed/enc-b || { echo "policy set enc-b failed" >&2; exit 1; }
    "$BIN/pvfs2-enc" policy clear /mixed/enc-a/open \
        || { echo "policy clear open failed" >&2; exit 1; }
}

seed_none

cat > "$WORKDIR/README.txt" <<EOF
none  tcp://$SERVER_ADDR:3335/orangefs
key   tcp://$SERVER_ADDR:3336/orangefs
pki   tcp://$SERVER_ADDR:3337/orangefs
Windows issuer in the key-mode trust store: $ISSUER
Linux issuer trusted for local admin tools: $LINUX_ISSUER
Copy $WORKDIR/client-secrets to the Windows machine.
EOF
echo "servers started; client secrets are in $WORKDIR/client-secrets"
