#!/bin/bash
# Stand up three local OrangeFS servers for the Windows live checks.
# Run this on the Linux host that will serve the LAN test.
#
#   ./start-test-servers.sh /opt/orangefs /var/tmp/ofs-live C:WINDOWS-HOSTNAME
#
# The third argument is the Windows credential issuer, C: followed by the
# Windows computer name. Copy WORKDIR/client-secrets to the Windows machine
# before running run-remaining-checks.ps1.
set -eu

PREFIX=${1:?usage: start-test-servers.sh PREFIX WORKDIR WINDOWS_ISSUER}
WORKDIR=${2:?usage: start-test-servers.sh PREFIX WORKDIR WINDOWS_ISSUER}
ISSUER=${3:?usage: start-test-servers.sh PREFIX WORKDIR WINDOWS_ISSUER}
BIN=$PREFIX/bin
SBIN=$PREFIX/sbin
ADM=$PREFIX/bin
test -x "$SBIN/pvfs2-server" || SBIN=$PREFIX/bin
test -x "$BIN/pvfs2-genconfig" || BIN=$PREFIX/sbin

mkdir -p "$WORKDIR/keys" "$WORKDIR/client-secrets/key/alg" \
    "$WORKDIR/client-secrets/enc" "$WORKDIR/client-secrets/pki" "$WORKDIR/pki"

genkey() {
    openssl genpkey -algorithm ED25519 -out "$1"
    chmod 600 "$1"
}
pub() { openssl pkey -in "$1" -pubout; }

if [ ! -f "$WORKDIR/keys/server-key.pem" ]; then
    genkey "$WORKDIR/keys/server-key.pem"
    genkey "$WORKDIR/keys/server-pki.pem"
    genkey "$WORKDIR/client-secrets/key/alg/ed25519.pem"
    openssl rand 32 > "$WORKDIR/client-secrets/enc/kek.bin"
    KEKHEX=$(od -An -tx1 "$WORKDIR/client-secrets/enc/kek.bin" | tr -d ' \n')
    KEKID="k-$(printf '%s' "$KEKHEX" | sha256sum | cut -c1-16)"
    printf '%s %s\n' "$KEKID" "$KEKHEX" > "$WORKDIR/client-secrets/enc/kek.ring"
    printf '%s\n' "$KEKID" > "$WORKDIR/client-secrets/enc/kek.id"
    openssl rand 32 > "$WORKDIR/client-secrets/enc/kek2.bin"

    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 \
        -subj "/O=OrangeFS-WinFsp/CN=ofs-ca" -keyout "$WORKDIR/pki/ca.key" \
        -out "$WORKDIR/client-secrets/pki/ca.pem" >/dev/null 2>&1
    for user in Docker SYSTEM; do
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

{
    echo "S:localhost"
    pub "$WORKDIR/keys/server-key.pem"
    echo "$ISSUER"
    pub "$WORKDIR/client-secrets/key/alg/ed25519.pem"
} > "$WORKDIR/keys/truststore"

start_one() {
    name=$1
    port=$2
    mode=$3
    dir=$WORKDIR/$name
    mkdir -p "$dir/data" "$dir/meta"
    conf=$dir/fs.conf
    perl "$BIN/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$port" \
        --ioservers localhost --metaservers localhost \
        --storage "$dir/data" --metadata "$dir/meta" \
        --logfile "$dir/server.log" --fsname orangefs "$conf" < /dev/null
    if [ "$mode" = key ]; then
        perl "$BIN/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$port" \
            --ioservers localhost --metaservers localhost \
            --storage "$dir/data" --metadata "$dir/meta" \
            --logfile "$dir/server.log" --fsname orangefs \
            --keystore "$WORKDIR/keys/truststore" \
            --serverkey "$WORKDIR/keys/server-key.pem" "$conf" < /dev/null
        sed -i -E 's/^(\s*)Keystore /\1TrustStore /' "$conf"
        sed -i "/<Security>/a\\        CryptoProfile modern" "$conf"
    elif [ "$mode" = pki ]; then
        perl "$BIN/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$port" \
            --ioservers localhost --metaservers localhost \
            --storage "$dir/data" --metadata "$dir/meta" \
            --logfile "$dir/server.log" --fsname orangefs \
            --cafile "$WORKDIR/client-secrets/pki/ca.pem" \
            --serverkey "$WORKDIR/keys/server-pki.pem" "$conf" < /dev/null
        sed -i -E 's/^(\s*)CAFile /\1TrustStore /' "$conf"
        { echo "S:localhost"; pub "$WORKDIR/keys/server-pki.pem"; } > "$dir/keystore"
        sed -i "/<Security>/a\\        KeyStore $dir/keystore" "$conf"
        sed -i "/<Security>/a\\        CryptoProfile modern" "$conf"
    fi
    if [ ! -f "$dir/formatted" ]; then
        "$SBIN/pvfs2-server" "$conf" -f -a localhost > "$dir/mkfs.log" 2>&1
        touch "$dir/formatted"
    fi
    "$SBIN/pvfs2-server" "$conf" -a localhost -p "$dir/server.pid"
    echo "tcp://localhost:$port/orangefs /mnt/ofs-$name pvfs2 defaults 0 0" > "$dir/tab"
}

start_one none 3335 none
start_one key 3336 key
start_one pki 3337 pki
sleep 2

seed_tree() {
    tab=$1
    export PVFS2TAB_FILE=$tab
    mkdir_bin=
    for c in "$BIN/pvfs2-mkdir" "$PREFIX/bin/pvfs2-mkdir"; do
        [ -x "$c" ] && mkdir_bin=$c && break
    done
    if [ -z "$mkdir_bin" ]; then
        echo "pvfs2-mkdir not found; create /mixed on each file system before the Windows checks"
        return 0
    fi
    "$mkdir_bin" /mixed || true
    "$mkdir_bin" /mixed/plain || true
    "$mkdir_bin" /mixed/enc-a || true
    "$mkdir_bin" /mixed/enc-b || true
    "$mkdir_bin" /mixed/enc-a/open || true
    "$mkdir_bin" /mixed/bad-policy || true
    if [ -x "$BIN/pvfs2-enc" ]; then
        "$BIN/pvfs2-enc" policy set --kek-file "$WORKDIR/client-secrets/enc/kek.bin" /mixed/enc-a
        "$BIN/pvfs2-enc" policy set --kek-file "$WORKDIR/client-secrets/enc/kek.bin" /mixed/enc-b
        "$BIN/pvfs2-enc" policy clear /mixed/enc-a/open || true
    fi
}

seed_tree "$WORKDIR/none/tab"
seed_tree "$WORKDIR/key/tab"
seed_tree "$WORKDIR/pki/tab"

cat > "$WORKDIR/README.txt" <<EOF
none  tcp://SERVER:3335/orangefs
key   tcp://SERVER:3336/orangefs
pki   tcp://SERVER:3337/orangefs
Copy $WORKDIR/client-secrets to the Windows machine.
Key-mode issuer expected by the trust store: $ISSUER
Stop with: $WORKDIR/../scripts is not required; kill the pid files:
  $WORKDIR/none/server.pid $WORKDIR/key/server.pid $WORKDIR/pki/server.pid
EOF
echo "servers started; client secrets are in $WORKDIR/client-secrets"
