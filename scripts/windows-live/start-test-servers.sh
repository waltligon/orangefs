#!/bin/bash
# Stand up none, key and PKI OrangeFS servers for a LAN test.
#
#   start-test-servers.sh WORKDIR SERVER_ADDR [BASE_PORT] [WINDOWS_ISSUER] [WIN_USER...]
#
# SERVER_ADDR is the address clients use.  It must not be 127.0.0.1 when
# the Windows client is on another host.  BASE_PORT defaults to 3335;
# the three servers use BASE_PORT, +1 and +2.  WIN_USER names default to
# Docker.  Certificates are also written for SYSTEM.
#
# Security is compile-time.  Set PREFIX_NONE, PREFIX_KEY and PREFIX_PKI,
# or OUTROOT from build-modes.sh (default /var/tmp/ofs-modes).
#
# PKI maps certificate CNs through LDAP.  This script starts a throwaway
# user-space slapd on 127.0.0.1:3389.  If slapd is missing it still writes
# the LDAP config and exits non-zero after the other modes are up, unless
# OFS_PKI_LDAP_FALLBACK=1, in which case it records the fallback and
# leaves PKI stopped.
set -eu

WORKDIR=${1:?WORKDIR}
SERVER_ADDR=${2:?SERVER_ADDR}
BASE_PORT=${3:-3335}
ISSUER=${4:-C:WINDOWS-HOST}
shift 4 || true
if [ "$#" -eq 0 ]; then
    WIN_USERS="Docker"
else
    WIN_USERS="$*"
fi

OUTROOT=${OUTROOT:-/var/tmp/ofs-modes}
PREFIX_NONE=${PREFIX_NONE:-$OUTROOT/inst-none}
PREFIX_KEY=${PREFIX_KEY:-$OUTROOT/inst-key}
PREFIX_PKI=${PREFIX_PKI:-$OUTROOT/inst-pki}
LDAP_PORT=${LDAP_PORT:-3389}
MNT_NONE=${MNT_NONE:-/mnt/ofs-live-none}
MNT_KEY=${MNT_KEY:-/mnt/ofs-live-key}
MNT_PKI=${MNT_PKI:-/mnt/ofs-live-pki}

case "$SERVER_ADDR" in
    127.*|localhost) echo "SERVER_ADDR must be a non-loopback address" >&2; exit 1 ;;
esac

mkdir -p "$WORKDIR/keys" "$WORKDIR/client-secrets/key/alg" \
    "$WORKDIR/client-secrets/enc" "$WORKDIR/client-secrets/pki" \
    "$WORKDIR/pki" "$WORKDIR/ldap/db" "$WORKDIR/cfg"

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
    HEX1=$(python3 -c 'import pathlib,sys; print(pathlib.Path(sys.argv[1]).read_bytes().hex())' "$WORKDIR/client-secrets/enc/kek.bin")
    HEX2=$(python3 -c 'import pathlib,sys; print(pathlib.Path(sys.argv[1]).read_bytes().hex())' "$WORKDIR/client-secrets/enc/kek2.bin")
    printf '%s %s\n%s %s\n' "$ID1" "$HEX1" "$ID2" "$HEX2" > "$WORKDIR/client-secrets/enc/kek.ring"
    printf '%s\n' "$ID1" > "$WORKDIR/client-secrets/enc/kek.id"
    printf '%s\n' "$ID2" > "$WORKDIR/client-secrets/enc/kek2.id"
    chmod 600 "$WORKDIR/client-secrets/enc/"*

    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 \
        -subj "/O=OrangeFS-WinFsp/CN=ofs-ca" \
        -addext basicConstraints=critical,CA:TRUE \
        -keyout "$WORKDIR/pki/ca.key" -out "$WORKDIR/client-secrets/pki/ca.pem" >/dev/null 2>&1
    for user in $WIN_USERS SYSTEM ofs-admin; do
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

prefix_of() {
    case "$1" in
        none) echo "$PREFIX_NONE" ;;
        key) echo "$PREFIX_KEY" ;;
        pki) echo "$PREFIX_PKI" ;;
    esac
}

start_slapd() {
    SLAPD=$(command -v slapd || true)
    if [ -z "$SLAPD" ] && [ -x /usr/sbin/slapd ]; then
        SLAPD=/usr/sbin/slapd
    fi
    if [ -z "$SLAPD" ]; then
        echo "slapd not found" >&2
        return 1
    fi
    if [ -s "$WORKDIR/ldap/slapd.pid" ] && kill -0 "$(cat "$WORKDIR/ldap/slapd.pid")" 2>/dev/null; then
        return 0
    fi
    SCHEMA=/etc/ldap/schema
    MODS=/usr/lib/ldap
    L=$WORKDIR/ldap
    cat > "$L/slapd.conf" <<EOF
include $SCHEMA/core.schema
include $SCHEMA/cosine.schema
include $SCHEMA/inetorgperson.schema
include $SCHEMA/nis.schema
modulepath $MODS
moduleload back_mdb
pidfile $L/slapd.pid
database mdb
maxsize 10485760
suffix "dc=ofs,dc=test"
directory $L/db
access to * by * read
EOF
    {
        printf 'dn: dc=ofs,dc=test\nobjectClass: dcObject\nobjectClass: organization\no: OrangeFS-WinFsp\ndc: ofs\n\n'
        printf 'dn: ou=people,dc=ofs,dc=test\nobjectClass: organizationalUnit\nou: people\n\n'
        uid=1001
        for user in $WIN_USERS; do
            printf 'dn: cn=%s,ou=people,dc=ofs,dc=test\nobjectClass: inetOrgPerson\nobjectClass: posixAccount\ncn: %s\nsn: %s\nuid: %s\nuidNumber: %s\ngidNumber: %s\nhomeDirectory: /nonexistent\n\n' \
                "$user" "$user" "$user" "$user" "$uid" "$uid"
            uid=$((uid+1))
        done
        printf 'dn: cn=SYSTEM,ou=people,dc=ofs,dc=test\nobjectClass: inetOrgPerson\nobjectClass: posixAccount\ncn: SYSTEM\nsn: SYSTEM\nuid: SYSTEM\nuidNumber: 0\ngidNumber: 0\nhomeDirectory: /nonexistent\n\n'
        printf 'dn: cn=ofs-admin,ou=people,dc=ofs,dc=test\nobjectClass: inetOrgPerson\nobjectClass: posixAccount\ncn: ofs-admin\nsn: ofs-admin\nuid: ofs-admin\nuidNumber: 0\ngidNumber: 0\nhomeDirectory: /nonexistent\n\n'
    } > "$L/users.ldif"
    rm -rf "$L/db"
    mkdir -p "$L/db"
    slapadd -f "$L/slapd.conf" -l "$L/users.ldif" > "$L/slapadd.log" 2>&1
    "$SLAPD" -f "$L/slapd.conf" -h "ldap://127.0.0.1:$LDAP_PORT/" > "$L/slapd.log" 2>&1
    for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
        [ -s "$L/slapd.pid" ] && break
        sleep 0.2
    done
    ldapsearch -x -LLL -H "ldap://127.0.0.1:$LDAP_PORT" -b "ou=people,dc=ofs,dc=test" "(cn=*)" cn >/dev/null
}

start_one() {
    name=$1
    port=$2
    prefix=$(prefix_of "$name")
    dir=$WORKDIR/$name
    mkdir -p "$dir/data" "$dir/meta"
    conf=$dir/fs.conf
    BIN=$prefix/bin
    SBIN=$prefix/sbin
    test -x "$SBIN/pvfs2-server" || { echo "missing $SBIN/pvfs2-server" >&2; exit 1; }
    if [ -f "$dir/formatted" ] && [ -f "$conf" ]; then
        if [ -s "$dir/server.pid" ] && kill -0 "$(cat "$dir/server.pid")" 2>/dev/null; then
            return 0
        fi
        "$SBIN/pvfs2-server" "$conf" -a "$SERVER_ADDR" -p "$dir/server.pid"
        for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
            if [ -s "$dir/server.pid" ] && kill -0 "$(cat "$dir/server.pid")" 2>/dev/null; then
                return 0
            fi
            sleep 0.3
        done
        echo "server $name did not restart" >&2
        tail -20 "$dir/server.log" >&2 || true
        exit 1
    fi
    if [ "$name" = key ]; then
        perl "$BIN/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$port" \
            --ioservers "$SERVER_ADDR" --metaservers "$SERVER_ADDR" \
            --storage "$dir/data" --metadata "$dir/meta" \
            --logfile "$dir/server.log" --fsname orangefs \
            --keystore "$WORKDIR/keys/truststore" \
            --serverkey "$WORKDIR/keys/server-key.pem" "$conf" < /dev/null
        sed -i -E 's/^(\s*)Keystore /\1TrustStore /' "$conf"
        sed -i "/<Security>/a\\        CryptoProfile modern" "$conf"
        sed -i "/<Security>/a\\        LegacyCryptoCompat no" "$conf"
    elif [ "$name" = pki ]; then
        perl "$BIN/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$port" \
            --ioservers "$SERVER_ADDR" --metaservers "$SERVER_ADDR" \
            --storage "$dir/data" --metadata "$dir/meta" \
            --logfile "$dir/server.log" --fsname orangefs \
            --cafile "$WORKDIR/client-secrets/pki/ca.pem" \
            --serverkey "$WORKDIR/keys/server-pki.pem" \
            --ldaphosts "ldap://127.0.0.1:$LDAP_PORT" \
            --ldapsearchroot "ou=people,dc=ofs,dc=test" \
            --ldapsearchmode CN \
            --ldapsearchattr cn \
            --ldapuidattr uidNumber \
            --ldapgidattr gidNumber \
            "$conf" < /dev/null
        sed -i -E 's/^(\s*)CAFile /\1TrustStore /' "$conf"
        { echo "S:$SERVER_ADDR"; pub "$WORKDIR/keys/server-pki.pem"; } > "$dir/keystore"
        sed -i "/<Security>/a\\        KeyStore $dir/keystore" "$conf"
        sed -i "/<Security>/a\\        CryptoProfile modern" "$conf"
        sed -i "/<Security>/a\\        AdminIssuers /O=OrangeFS-WinFsp/CN=SYSTEM,/O=OrangeFS-WinFsp/CN=ofs-admin" "$conf"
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
    for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
        if [ -s "$dir/server.pid" ] && kill -0 "$(cat "$dir/server.pid")" 2>/dev/null; then
            break
        fi
        sleep 0.3
    done
    if [ ! -s "$dir/server.pid" ] || ! kill -0 "$(cat "$dir/server.pid")" 2>/dev/null; then
        echo "server $name did not start" >&2
        tail -30 "$dir/server.log" >&2 || true
        exit 1
    fi
}

seed_mode() {
    name=$1
    mnt=$2
    prefix=$(prefix_of "$name")
    export LD_LIBRARY_PATH=$prefix/lib
    export PVFS2TAB_FILE=$WORKDIR/$name/tab
    unset PVFS2KEY_FILE PVFS2CERT_FILE || true
    if [ "$name" = key ]; then
        export PVFS2KEY_FILE=$WORKDIR/keys/linux-client.pem
    elif [ "$name" = pki ]; then
        export PVFS2CERT_FILE=$WORKDIR/client-secrets/pki/ofs-admin.pem
        export PVFS2KEY_FILE=$WORKDIR/client-secrets/pki/ofs-admin.key
    fi
    BIN=$prefix/bin
    MK=$BIN/pvfs2-mkdir
    for d in "$mnt/mixed" "$mnt/mixed/plain" "$mnt/mixed/enc-a" "$mnt/mixed/enc-b" \
             "$mnt/mixed/enc-a/open" "$mnt/mixed/bad-policy"; do
        "$MK" "$d" || "$BIN/pvfs2-stat" "$d" >/dev/null
        "$BIN/pvfs2-chmod" 0777 "$d" || true
    done
    "$BIN/pvfs2-enc" policy set --kek-id "$(cat "$WORKDIR/client-secrets/enc/kek.id")" \
        "$mnt/mixed/enc-a"
    "$BIN/pvfs2-enc" policy set --kek-id "$(cat "$WORKDIR/client-secrets/enc/kek2.id")" \
        "$mnt/mixed/enc-b"
    "$BIN/pvfs2-enc" policy clear "$mnt/mixed/enc-a/open"
    "$BIN/pvfs2-xattr" -s -k user.ofs.enc.policy -v 'OFSENCPOL1;v=1;alg=A256GCM;cs=65520' \
        "$mnt/mixed/bad-policy" || true
    printf 'linux-plain-sample\n' > "$WORKDIR/sample-plain.txt"
    printf 'linux-enc-sample\n' > "$WORKDIR/sample-enc.txt"
    if ! "$BIN/pvfs2-stat" "$mnt/mixed/plain/linux-sample.txt" >/dev/null 2>&1; then
        "$BIN/pvfs2-cp" "$WORKDIR/sample-plain.txt" "$mnt/mixed/plain/linux-sample.txt"
        "$BIN/pvfs2-chmod" 0666 "$mnt/mixed/plain/linux-sample.txt" || true
    fi
    if ! "$BIN/pvfs2-stat" "$mnt/mixed/enc-a/linux-sample.txt" >/dev/null 2>&1; then
        PVFS2_ENC_KEK_RING=$WORKDIR/client-secrets/enc/kek.ring \
            "$BIN/pvfs2-enc" put "$WORKDIR/sample-enc.txt" "$mnt/mixed/enc-a/linux-sample.txt"
        "$BIN/pvfs2-chmod" 0666 "$mnt/mixed/enc-a/linux-sample.txt" || true
    fi
    : > "$WORKDIR/sample-empty.txt"
    if ! "$BIN/pvfs2-stat" "$mnt/mixed/enc-a/linux-empty.txt" >/dev/null 2>&1; then
        PVFS2_ENC_KEK_RING=$WORKDIR/client-secrets/enc/kek.ring \
            "$BIN/pvfs2-enc" put "$WORKDIR/sample-empty.txt" "$mnt/mixed/enc-a/linux-empty.txt"
    fi
}

write_tab() {
    name=$1
    port=$2
    mnt=$3
    mkdir -p "$WORKDIR/$name"
    echo "tcp://$SERVER_ADDR:$port/orangefs $mnt pvfs2 defaults 0 0" > "$WORKDIR/$name/tab"
}

PKI_OK=1
if ! start_slapd; then
    if [ "${OFS_PKI_LDAP_FALLBACK:-0}" = 1 ]; then
        echo "PKI LDAP fallback: slapd unavailable, PKI server will not start" >&2
        PKI_OK=0
    else
        echo "slapd is required for PKI (certificate CN mapping). Install slapd or set OFS_PKI_LDAP_FALLBACK=1." >&2
        exit 1
    fi
fi

write_tab none "$BASE_PORT" "$MNT_NONE"
write_tab key $((BASE_PORT+1)) "$MNT_KEY"
write_tab pki $((BASE_PORT+2)) "$MNT_PKI"

start_one none "$BASE_PORT"
start_one key $((BASE_PORT+1))
if [ "$PKI_OK" = 1 ]; then
    start_one pki $((BASE_PORT+2))
fi

seed_mode none "$MNT_NONE"
seed_mode key "$MNT_KEY"
if [ "$PKI_OK" = 1 ]; then
    seed_mode pki "$MNT_PKI"
fi

RING_WIN='C:\ofs-live\client-secrets\enc\kek.ring'
KEY_WIN='C:\ofs-live\client-secrets\key\alg\ed25519.pem'
PKI_WIN='C:\ofs-live\client-secrets\pki'
FIRST_USER=${WIN_USERS%% *}

cat > "$WORKDIR/cfg/windows-none.cfg" <<EOF
mount O: tcp://$SERVER_ADDR:$BASE_PORT/orangefs
user-mode list
user $FIRST_USER 1000:1000
user SYSTEM 0:0
security-mode none
kek-ring $RING_WIN
EOF

cat > "$WORKDIR/cfg/windows-key.cfg" <<EOF
mount P: tcp://$SERVER_ADDR:$((BASE_PORT+1))/orangefs
user-mode list
user $FIRST_USER 1000:1000
user SYSTEM 0:0
security-mode key
key-file $KEY_WIN
signing-alg ed25519
security-timeout 3600
kek-ring $RING_WIN
EOF

cat > "$WORKDIR/cfg/windows-pki.cfg" <<EOF
mount Q: tcp://$SERVER_ADDR:$((BASE_PORT+2))/orangefs
user-mode server
security-mode pki
security-timeout 3600
ca-file $PKI_WIN\\ca.pem
cert-dir-prefix $PKI_WIN\\%USERNAME%.pem
key-file $PKI_WIN\\%USERNAME%.key
kek-ring $RING_WIN
EOF

cat > "$WORKDIR/README.txt" <<EOF
none  tcp://$SERVER_ADDR:$BASE_PORT/orangefs
key   tcp://$SERVER_ADDR:$((BASE_PORT+1))/orangefs
pki   tcp://$SERVER_ADDR:$((BASE_PORT+2))/orangefs
Windows issuer in the key-mode trust store: $ISSUER
Linux issuer trusted for local admin tools: $LINUX_ISSUER
LDAP for PKI: ldap://127.0.0.1:$LDAP_PORT base ou=people,dc=ofs,dc=test naming attr cn
Windows config templates: $WORKDIR/cfg/windows-none.cfg windows-key.cfg windows-pki.cfg
Copy $WORKDIR/client-secrets to the Windows machine.
EOF

echo "servers started; Windows config templates are in $WORKDIR/cfg"
echo "----- windows-none.cfg -----"
cat "$WORKDIR/cfg/windows-none.cfg"
echo "----- windows-key.cfg -----"
cat "$WORKDIR/cfg/windows-key.cfg"
echo "----- windows-pki.cfg -----"
cat "$WORKDIR/cfg/windows-pki.cfg"
