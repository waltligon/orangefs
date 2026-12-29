#!/bin/bash
# mac-security-live.sh - none, key, and pki through a real mount_nfs mount.
# Rebuilds OrangeFS for each mode, starts a local server, mounts with
# mount_nfs, and runs positive, negative, and mixed-encryption checks.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
SRC="$(cd "$HERE/../.." && pwd)"
# shellcheck source=compat.sh
. "$HERE/compat.sh"

PASS=0
FAIL=0
pass() { echo "PASS $*"; PASS=$((PASS+1)); }
fail() { echo "FAIL $*"; FAIL=$((FAIL+1)); }

BASE_PREFIX="${OFS_PREFIX:-$SRC/opt-orangefs}"
WORK="${OFS_MAC_SEC_ROOT:-/tmp/ofs-mac-sec}"
MNT="${OFS_MAC_SEC_MOUNT:-/tmp/ofs-mac-sec-mnt-$$}"
PORT_NFS="${OFS_MAC_SEC_PORT:-20491}"
LDAP_PREFIX="${OFS_LDAP_PREFIX:-}"
if [ -z "$LDAP_PREFIX" ] && command -v brew >/dev/null 2>&1; then
    LDAP_PREFIX="$(brew --prefix openldap 2>/dev/null || true)"
fi
SSL=""
DB=""
if command -v brew >/dev/null 2>&1; then
    SSL="$(brew --prefix openssl@3 2>/dev/null || true)"
    DB="$(brew --prefix berkeley-db 2>/dev/null || true)"
fi

UIDN="$(id -u)"
GIDN="$(id -g)"
DAEMON_PID=""
SERVER_PID=""
SLAPD_PID=""

cleanup() {
    ofs_unmount "$MNT"
    if [ -n "$DAEMON_PID" ]; then
        kill "$DAEMON_PID" 2>/dev/null || true
        wait "$DAEMON_PID" 2>/dev/null || true
        DAEMON_PID=""
    fi
    if [ -n "$SERVER_PID" ]; then
        kill "$SERVER_PID" 2>/dev/null || true
        SERVER_PID=""
    fi
    if [ -n "$SLAPD_PID" ]; then
        kill "$SLAPD_PID" 2>/dev/null || true
        SLAPD_PID=""
    fi
}
trap cleanup EXIT

kid() {
    openssl pkey -in "$1" -pubout -outform DER 2>/dev/null \
        | openssl dgst -sha256 -binary | head -c16 | od -An -tx1 | tr -d ' \n'
}

stop_daemon() {
    ofs_unmount "$MNT"
    if [ -n "$DAEMON_PID" ]; then
        kill "$DAEMON_PID" 2>/dev/null || true
        wait "$DAEMON_PID" 2>/dev/null || true
        DAEMON_PID=""
    fi
}

stop_server() {
    if [ -n "$SERVER_PID" ]; then
        kill "$SERVER_PID" 2>/dev/null || true
        sleep 0.3
        SERVER_PID=""
    fi
    pkill -x pvfs2-server >/dev/null 2>&1 || true
    sleep 0.2
}

build_mode() {
    local mode="$1" prefix="$2"
    local extra=""
    echo "--- building security=$mode into $prefix ---"
    cd "$SRC"
    make clean >/dev/null 2>&1 || true
    if [ -n "$SSL" ]; then
        extra="--with-ssl=$SSL"
    fi
    if [ "$mode" = "pki" ] && [ -n "$LDAP_PREFIX" ]; then
        extra="$extra --with-ldap=$LDAP_PREFIX"
    fi
    # Darwin keg-only headers
    local cpp="" ld=""
    if [ "$(uname -s)" = "Darwin" ]; then
        cpp="-I${SSL}/include -I${DB}/include"
        ld="-L${SSL}/lib -L${DB}/lib"
        if [ "$mode" = "pki" ] && [ -n "$LDAP_PREFIX" ]; then
            cpp="$cpp -I${LDAP_PREFIX}/include"
            ld="$ld -L${LDAP_PREFIX}/lib"
        fi
        ./configure --prefix="$prefix" --enable-shared --enable-security="$mode" \
            --disable-usrint --disable-olib --disable-karma $extra \
            CPPFLAGS="$cpp" LDFLAGS="$ld" >/tmp/ofs-conf-$mode.log
    else
        ./configure --prefix="$prefix" --enable-shared --enable-security="$mode" \
            --disable-usrint --disable-karma $extra >/tmp/ofs-conf-$mode.log
    fi
    if ! make -j"$(ofs_ncpu)" >/tmp/ofs-make-$mode.log 2>&1; then
        echo "make failed for security=$mode" >&2
        tail -40 /tmp/ofs-make-$mode.log >&2
        return 1
    fi
    if ! make install >/tmp/ofs-inst-$mode.log 2>&1; then
        echo "make install failed for security=$mode" >&2
        tail -20 /tmp/ofs-inst-$mode.log >&2
        return 1
    fi
    if [ "$(uname -s)" != "Darwin" ]; then
        sudo ldconfig >/dev/null 2>&1 || true
    fi
    cd "$HERE/../ofs-mac-nfs"
    if [ "$mode" = "none" ]; then
        OFS_NO_SECURITY=1 OFS_PREFIX="$prefix" OFS_SRC="$SRC" \
            cargo build --release --features orangefs >/tmp/ofs-mac-build-$mode.log
    else
        unset OFS_NO_SECURITY
        OFS_PREFIX="$prefix" OFS_SRC="$SRC" \
            cargo build --release --features orangefs >/tmp/ofs-mac-build-$mode.log
    fi
}

write_daemon_conf() {
    local path="$1" key="$2" cert="$3" alg="$4" ttl="$5" refresh="$6" issuer="$7" tab="$8" ring="$9"
    {
        echo "listen = 127.0.0.1:$PORT_NFS"
        echo "uid = $UIDN"
        echo "gid = $GIDN"
        [ -n "$key" ] && echo "client_key = $key"
        [ -n "$cert" ] && echo "client_cert = $cert"
        [ -n "$issuer" ] && echo "issuer_host = $issuer"
        [ -n "$alg" ] && echo "signing_alg = $alg"
        echo "cred_ttl = $ttl"
        echo "cred_refresh = $refresh"
        [ -n "$ring" ] && echo "kek_ring = $ring"
        echo "[export fs1]"
        echo "backend = orangefs"
        echo "tabfile = $tab"
        echo "fs = /mnt/orangefs"
    } > "$path"
}

start_daemon() {
    local conf="$1" log="$2" bin="$3"
    stop_daemon
    "$bin" --config "$conf" >"$log" 2>&1 &
    DAEMON_PID=$!
    if ofs_wait_listen "$log" "$PORT_NFS" "$DAEMON_PID"; then
        return 0
    fi
    echo "daemon failed to listen:"; cat "$log" || true
    return 1
}

mount_export() {
    ofs_unmount "$MNT" || true
    # A previous daemon exit can leave a stale NFS mount on this path.
    # Use a fresh directory rather than mounting over the stale handle.
    if ! mkdir -p "$MNT" 2>/dev/null; then
        MNT="${MNT}-retry"
        mkdir -p "$MNT"
    fi
    ofs_mount_nfs "$PORT_NFS" fs1 "$MNT"
}

auth_denied() {
    local log="$1" start="$2" i slice
    # Only lines written during this probe count.
    for i in 1 2 3 4 5 6 7 8 9 10; do
        slice="$(tail -n +"$((start + 1))" "$log" 2>/dev/null || true)"
        if printf '%s\n' "$slice" | grep -Eq 'NFS3ERR_PERM|NFS3ERR_ACCES|expired credential|Operation not permitted'; then
            return 0
        fi
        sleep 0.2
    done
    return 1
}

probe_mount() {
    # label expect conf bin
    local label="$1" expect="$2" conf="$3" bin="$4"
    local log="/tmp/ofs-mac-sec-daemon.log"
    local marker="sec-$label-$$"
    local log_start=0
    if ! start_daemon "$conf" "$log" "$bin"; then
        if [ "$expect" = "deny" ]; then
            if auth_denied "$log" 0; then
                pass "$label (daemon refused credentials)"
            else
                fail "$label (daemon exited without an authentication error)"
                cat "$log" || true
            fi
        else
            fail "$label (daemon did not listen)"
        fi
        return
    fi
    log_start="$(wc -l < "$log" | tr -d ' ')"
    if mount_export; then
        if echo "$marker" > "$MNT/.sec-probe" 2>/dev/null && [ "$(cat "$MNT/.sec-probe" 2>/dev/null)" = "$marker" ]; then
            rm -f "$MNT/.sec-probe"
            ofs_unmount "$MNT"
            if [ "$expect" = "ok" ]; then
                pass "$label"
            else
                fail "$label (access succeeded but should be denied)"
            fi
        else
            ofs_unmount "$MNT"
            if [ "$expect" = "deny" ]; then
                if auth_denied "$log" "$log_start"; then
                    pass "$label"
                else
                    fail "$label (denied without an authentication error)"
                    cat "$log" || true
                fi
            else
                fail "$label (mounted but I/O failed)"
                cat "$log" || true
            fi
        fi
    else
        if [ "$expect" = "deny" ]; then
            if auth_denied "$log" "$log_start"; then
                pass "$label"
            else
                fail "$label (mount failed without an authentication error)"
                cat "$log" || true
            fi
        else
            fail "$label (mount_nfs failed)"
            cat "$log" || true
        fi
    fi
    stop_daemon
}

enc_through_mount() {
    local mode="$1" prefix="$2" tab="$3" key="$4" cert="$5" issuer="$6" bin="$7"
    local tree="mix-$mode-$$"
    local ring="$WORK/$mode/kek.ring"
    local conf="$WORK/$mode/enc.conf"
    local log="$WORK/$mode/enc-daemon.log"
    local enc="$prefix/bin/pvfs2-enc"
    mkdir -p "$WORK/$mode"
    python3 - "$ring" <<'PY'
import os, sys
k1 = os.urandom(32).hex(); k2 = os.urandom(32).hex()
open(sys.argv[1], "w").write("proj-a %s\nproj-b %s\n" % (k1, k2))
PY
    chmod 600 "$ring"
    export PVFS2TAB_FILE="$tab"
    if [ -n "$key" ]; then export PVFS2KEY_FILE="$key"; else unset PVFS2KEY_FILE; fi
    if [ -n "$cert" ]; then export PVFS2CERT_FILE="$cert"; else unset PVFS2CERT_FILE; fi
    write_daemon_conf "$conf" "$key" "$cert" "" 3600 true "$issuer" "$tab" "$ring"
    if ! start_daemon "$conf" "$log" "$bin"; then
        fail "$mode encryption daemon"
        return
    fi
    if ! mount_export; then
        fail "$mode encryption mount_nfs"
        cat "$log" || true
        stop_daemon
        return
    fi

    mkdir -p "$MNT/$tree/enc-a" "$MNT/$tree/enc-b" "$MNT/$tree/plain"
    "$enc" policy set --kek-id proj-a --kek-ring "$ring" "/mnt/orangefs/$tree/enc-a" >/dev/null
    "$enc" policy set --kek-id proj-b --kek-ring "$ring" "/mnt/orangefs/$tree/enc-b" >/dev/null
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/$tree/plain/note.txt"
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/$tree/enc-a/secret.txt"
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/$tree/enc-b/other.txt"
    mkdir "$MNT/$tree/enc-a/run-42"
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/$tree/enc-a/run-42/child.txt"
    echo Bud1 > "$MNT/$tree/enc-a/.DS_Store"
    # A file named ._secret.txt makes macOS treat secret.txt as AppleDouble.
    # cp -R then fails with "Attribute not found" because the sidecar is not
    # a valid AppleDouble stream. Keep the Finder sidecar under a name that
    # does not alias the file copied below.
    echo appledouble > "$MNT/$tree/enc-a/appledouble-sidecar"

    if [ "$(cat "$MNT/$tree/enc-a/secret.txt")" = "PLAINTEXT-MARKER-mac" ] \
        && [ "$(cat "$MNT/$tree/enc-a/run-42/child.txt")" = "PLAINTEXT-MARKER-mac" ]; then
        pass "$mode transparent encryption and inheritance"
    else
        fail "$mode transparent encryption and inheritance"
    fi

    if python3 - "$MNT/$tree/plain/note.txt" "$MNT/$tree/enc-a/moved-in.txt" <<'PY'
import errno, os, sys
try:
    os.rename(sys.argv[1], sys.argv[2])
except OSError as e:
    sys.exit(0 if e.errno == errno.EXDEV else 2)
sys.exit(1)
PY
    then
        pass "$mode cross-policy rename returns EXDEV"
    else
        fail "$mode cross-policy rename did not return EXDEV"
    fi
    mv "$MNT/$tree/plain/note.txt" "$MNT/$tree/enc-a/moved-in.txt" || fail "$mode mv into encrypted folder"
    mv "$MNT/$tree/enc-a/moved-in.txt" "$MNT/$tree/plain/moved-out.txt" || fail "$mode mv out of encrypted folder"
    if [ "$(cat "$MNT/$tree/plain/moved-out.txt")" = "PLAINTEXT-MARKER-mac" ]; then
        pass "$mode mv falls back across encryption boundary both ways"
    else
        fail "$mode boundary move"
    fi
    mv "$MNT/$tree/plain/moved-out.txt" "$MNT/$tree/enc-b/renamed-in.txt"
    mv "$MNT/$tree/enc-b/renamed-in.txt" "$MNT/$tree/plain/renamed-out.txt"
    if [ "$(cat "$MNT/$tree/plain/renamed-out.txt")" = "PLAINTEXT-MARKER-mac" ]; then
        pass "$mode mv falls back across different KEK ids both ways"
    else
        fail "$mode boundary rename"
    fi

    rm -rf "/tmp/ofs-mix-copy-$mode"
    if cp -R "$MNT/$tree" "/tmp/ofs-mix-copy-$mode" 2>"/tmp/ofs-mix-copy-$mode.err" \
        && diff -rq "$MNT/$tree" "/tmp/ofs-mix-copy-$mode" >/dev/null; then
        pass "$mode cp -R of mixed tree"
    else
        fail "$mode cp -R of mixed tree"
        cat "/tmp/ofs-mix-copy-$mode.err" || true
    fi
    rm -rf "/tmp/ofs-mix-rsync-$mode"
    if perl -e 'alarm 60; exec @ARGV' rsync -a "$MNT/$tree/" "/tmp/ofs-mix-rsync-$mode/" \
        && diff -rq "$MNT/$tree" "/tmp/ofs-mix-rsync-$mode" >/dev/null; then
        pass "$mode rsync of mixed tree"
    else
        fail "$mode rsync of mixed tree"
    fi

    got="$("$enc" get --kek-ring "$ring" "/mnt/orangefs/$tree/enc-a/secret.txt" -)"
    if [ "$got" = "PLAINTEXT-MARKER-mac" ]; then
        pass "$mode pvfs2-enc reads file written through mount_nfs"
    else
        fail "$mode pvfs2-enc get cross-check"
    fi
    printf 'PLAINTEXT-MARKER-mac\n' > "$WORK/$mode/from-enc.txt"
    "$enc" put --kek-ring "$ring" "$WORK/$mode/from-enc.txt" "/mnt/orangefs/$tree/enc-a/from-enc.txt" >/dev/null
    if [ "$(cat "$MNT/$tree/enc-a/from-enc.txt")" = "PLAINTEXT-MARKER-mac" ]; then
        pass "$mode mount_nfs reads file written by pvfs2-enc"
    else
        fail "$mode reverse pvfs2-enc put"
    fi
    raw="$WORK/$mode/raw.bin"
    if "$prefix/bin/pvfs2-cp" "/mnt/orangefs/$tree/enc-a/secret.txt" "$raw" \
        && ! grep -q PLAINTEXT-MARKER-mac "$raw"; then
        pass "$mode raw storage holds ciphertext"
    else
        fail "$mode raw storage ciphertext"
    fi
    if "$prefix/bin/pvfs2-cp" "/mnt/orangefs/$tree/plain/renamed-out.txt" "$WORK/$mode/plain.bin" \
        && grep -q PLAINTEXT-MARKER-mac "$WORK/$mode/plain.bin"; then
        pass "$mode raw storage of plaintext subtree is clear"
    else
        fail "$mode plaintext raw storage"
    fi

    ofs_unmount "$MNT"
    stop_daemon
}

# ---------- key ----------
echo "=== key mode through mount_nfs ==="
KEY_PREFIX="$BASE_PREFIX"
build_mode key "$KEY_PREFIX" || { fail "key build"; exit 1; }
ofs_lib_path_export "$KEY_PREFIX"
export OFS_PREFIX="$KEY_PREFIX"
export OFS_CI_ROOT=/tmp/ofs-mac-ci-key
eval "$("$HERE/setup-orangefs.sh" | sed -n 's/^\(PVFS2TAB_FILE\|OFS_CLIENT_KEY\|OFS_ISSUER_HOST\)=/export \1=/p')"
KEY_TAB="$PVFS2TAB_FILE"
KEY_CLIENT="$OFS_CLIENT_KEY"
KEY_ISSUER="$OFS_ISSUER_HOST"
KEY_BIN="$HERE/../ofs-mac-nfs/target/release/ofs-mac-nfs"
SERVER_PID="$(cat /tmp/ofs-mac-ci-key/server.pid 2>/dev/null || true)"

W="$WORK/key"
rm -rf "$W"
mkdir -p "$W"
openssl genpkey -algorithm ED25519 -out "$W/ed25519.key" >/dev/null 2>&1
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$W/p256.key" >/dev/null 2>&1
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-384 -out "$W/p384.key" >/dev/null 2>&1
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$W/rsa.key" >/dev/null 2>&1
chmod 600 "$W"/*.key

KS=/tmp/ofs-mac-ci-key/keys/keystore
{
    echo "S:localhost"
    openssl rsa -in /tmp/ofs-mac-ci-key/keys/serverkey.pem -pubout 2>/dev/null
    echo "C:${KEY_ISSUER}"
    openssl rsa -in "$KEY_CLIENT" -pubout 2>/dev/null
    for n in ed25519 p256 p384 rsa; do
        echo "C:$n"
        openssl pkey -in "$W/$n.key" -pubout 2>/dev/null
    done
} > "$KS"
chmod 600 "$KS"
stop_server
"$KEY_PREFIX/sbin/pvfs2-server" /tmp/ofs-mac-ci-key/fs.conf -a localhost
sleep 1
SERVER_PID="$(ofs_server_pids | awk '{print $1}')"

write_daemon_conf "$W/ed25519.conf" "$W/ed25519.key" "" ed25519 3600 true ed25519 "$KEY_TAB" ""
probe_mount "key ed25519" ok "$W/ed25519.conf" "$KEY_BIN"
write_daemon_conf "$W/p256.conf" "$W/p256.key" "" ecdsa-p256-sha256 3600 true p256 "$KEY_TAB" ""
probe_mount "key ecdsa-p256-sha256" ok "$W/p256.conf" "$KEY_BIN"
write_daemon_conf "$W/p384.conf" "$W/p384.key" "" ecdsa-p384-sha384 3600 true p384 "$KEY_TAB" ""
probe_mount "key ecdsa-p384-sha384" ok "$W/p384.conf" "$KEY_BIN"
write_daemon_conf "$W/rsa256.conf" "$W/rsa.key" "" rsa-pss-sha256 3600 true rsa "$KEY_TAB" ""
probe_mount "key rsa-pss-sha256" ok "$W/rsa256.conf" "$KEY_BIN"
write_daemon_conf "$W/rsa384.conf" "$W/rsa.key" "" rsa-pss-sha384 3600 true rsa "$KEY_TAB" ""
probe_mount "key rsa-pss-sha384" ok "$W/rsa384.conf" "$KEY_BIN"
write_daemon_conf "$W/default.conf" "$KEY_CLIENT" "" "" 3600 true "$KEY_ISSUER" "$KEY_TAB" ""
probe_mount "key default rsa client" ok "$W/default.conf" "$KEY_BIN"

openssl genpkey -algorithm ED25519 -out "$W/wrong.key" >/dev/null 2>&1
chmod 600 "$W/wrong.key"
write_daemon_conf "$W/wrong.conf" "$W/wrong.key" "" ed25519 3600 true "$KEY_ISSUER" "$KEY_TAB" ""
probe_mount "key wrong key" deny "$W/wrong.conf" "$KEY_BIN"

write_daemon_conf "$W/expired.conf" "$KEY_CLIENT" "" "" 0 false "$KEY_ISSUER" "$KEY_TAB" ""
probe_mount "key expired credential" deny "$W/expired.conf" "$KEY_BIN"

RK="$W/revoked"
: > "$RK"
if ! grep -q RevokedKeyIDsFile /tmp/ofs-mac-ci-key/fs.conf; then
    ofs_sed_inplace "/<Security>/a\\
        RevokedKeyIDsFile $RK
" /tmp/ofs-mac-ci-key/fs.conf
fi
echo "$(kid "$W/ed25519.key")" > "$RK"
stop_server
"$KEY_PREFIX/sbin/pvfs2-server" /tmp/ofs-mac-ci-key/fs.conf -a localhost
sleep 1
SERVER_PID="$(ofs_server_pids | awk '{print $1}')"
write_daemon_conf "$W/revoked.conf" "$W/ed25519.key" "" ed25519 3600 true ed25519 "$KEY_TAB" ""
probe_mount "key revoked key" deny "$W/revoked.conf" "$KEY_BIN"
write_daemon_conf "$W/still.conf" "$W/p256.key" "" ecdsa-p256-sha256 3600 true p256 "$KEY_TAB" ""
probe_mount "key unrevoked sibling key" ok "$W/still.conf" "$KEY_BIN"

enc_through_mount key "$KEY_PREFIX" "$KEY_TAB" "$KEY_CLIENT" "" "$KEY_ISSUER" "$KEY_BIN"
stop_server

# ---------- none ----------
echo "=== none mode through mount_nfs ==="
NONE_PREFIX="$SRC/opt-orangefs-none"
build_mode none "$NONE_PREFIX" || { fail "none build"; exit 1; }
ofs_lib_path_export "$NONE_PREFIX"
export OFS_PREFIX="$NONE_PREFIX"
export OFS_CI_ROOT=/tmp/ofs-mac-ci-none
eval "$("$HERE/setup-orangefs.sh" | sed -n 's/^\(PVFS2TAB_FILE\|OFS_CLIENT_KEY\|OFS_ISSUER_HOST\)=/export \1=/p')"
NONE_TAB="$PVFS2TAB_FILE"
NONE_BIN="$HERE/../ofs-mac-nfs/target/release/ofs-mac-nfs"
SERVER_PID="$(cat /tmp/ofs-mac-ci-none/server.pid 2>/dev/null || true)"
write_daemon_conf "$WORK/none.conf" "" "" "" 3600 true "" "$NONE_TAB" ""
probe_mount "none unsigned credential" ok "$WORK/none.conf" "$NONE_BIN"
# none mode ignores client keys; a random key should still work
write_daemon_conf "$WORK/none-wrong.conf" "$WORK/key/wrong.key" "" ed25519 3600 true unused "$NONE_TAB" ""
probe_mount "none ignores untrusted client key" ok "$WORK/none-wrong.conf" "$NONE_BIN"
enc_through_mount none "$NONE_PREFIX" "$NONE_TAB" "" "" "" "$NONE_BIN"
stop_server

# ---------- pki ----------
echo "=== pki mode through mount_nfs ==="
PKI_PREFIX="$SRC/opt-orangefs-pki"
build_mode pki "$PKI_PREFIX" || { fail "pki build"; exit 1; }
ofs_lib_path_export "$PKI_PREFIX"
PKI_BIN="$HERE/../ofs-mac-nfs/target/release/ofs-mac-nfs"

W="$WORK/pki"
rm -rf "$W"
mkdir -p "$W/ldap/db" "$W/pki"
LPORT=3389
SPORT=3336
SCHEMA="/opt/homebrew/etc/openldap/schema"
if [ ! -f "$SCHEMA/core.schema" ]; then
    SCHEMA="/etc/ldap/schema"
fi
MODS="/opt/homebrew/opt/openldap/libexec/openldap"
if [ ! -d "$MODS" ]; then
    MODS="/usr/libexec/openldap"
fi
SLAPD_BIN="${LDAP_PREFIX:+$LDAP_PREFIX/libexec/slapd}"
[ -x "${SLAPD_BIN:-}" ] || SLAPD_BIN="$(command -v slapd || true)"
[ -x "${SLAPD_BIN:-}" ] || SLAPD_BIN="/usr/sbin/slapd"
SLAPADD="${LDAP_PREFIX:+$LDAP_PREFIX/sbin/slapadd}"
[ -x "${SLAPADD:-}" ] || SLAPADD="$(dirname "$SLAPD_BIN")/slapadd"
[ -x "${SLAPADD:-}" ] || SLAPADD="$(command -v slapadd || true)"

{
    echo "include $SCHEMA/core.schema"
    echo "include $SCHEMA/cosine.schema"
    echo "include $SCHEMA/inetorgperson.schema"
    echo "include $SCHEMA/nis.schema"
    echo "modulepath $MODS"
    echo "moduleload back_mdb"
    echo "pidfile $W/ldap/slapd.pid"
    echo "database mdb"
    echo "maxsize 10485760"
    echo "suffix \"dc=ofs,dc=test\""
    echo "directory $W/ldap/db"
    echo "access to * by * read"
} > "$W/ldap/slapd.conf"
cat > "$W/ldap/users.ldif" <<EOF
dn: dc=ofs,dc=test
objectClass: dcObject
objectClass: organization
o: ofs-test
dc: ofs

dn: ou=people,dc=ofs,dc=test
objectClass: organizationalUnit
ou: people

dn: cn=ofs-user,ou=people,dc=ofs,dc=test
objectClass: inetOrgPerson
objectClass: posixAccount
cn: ofs-user
sn: ofs-user
uid: ofs-user
uidNumber: 5001
gidNumber: 5001
homeDirectory: /nonexistent
EOF
if ! "$SLAPADD" -f "$W/ldap/slapd.conf" -l "$W/ldap/users.ldif" >"$W/ldap/slapadd.log" 2>&1; then
    echo "slapadd failed:"; cat "$W/ldap/slapadd.log"
    fail "pki slapadd"
fi
"$SLAPD_BIN" -f "$W/ldap/slapd.conf" -h "ldap://127.0.0.1:$LPORT/"
sleep 1
SLAPD_PID="$(cat "$W/ldap/slapd.pid" 2>/dev/null || true)"

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
    -subj "/O=ofs-test/CN=ofs-ca-a" -addext basicConstraints=critical,CA:TRUE \
    -keyout "$W/pki/ca-a.key" -out "$W/pki/ca-a.pem" >/dev/null 2>&1
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
    -subj "/O=ofs-test/CN=ofs-ca-b" -addext basicConstraints=critical,CA:TRUE \
    -keyout "$W/pki/ca-b.key" -out "$W/pki/ca-b.pem" >/dev/null 2>&1
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/O=ofs-test/CN=ofs-user" \
    -keyout "$W/pki/user.key" -out "$W/pki/user.csr" >/dev/null 2>&1
openssl x509 -req -in "$W/pki/user.csr" -CA "$W/pki/ca-a.pem" -CAkey "$W/pki/ca-a.key" \
    -CAcreateserial -days 1 -out "$W/pki/user.pem" >/dev/null 2>&1
chmod 600 "$W/pki/user.key"
openssl genpkey -algorithm ED25519 -out "$W/pki/server.key" >/dev/null 2>&1
chmod 600 "$W/pki/server.key"
{ echo "S:localhost"; openssl pkey -in "$W/pki/server.key" -pubout; } > "$W/pki/keystore"
cp "$W/pki/ca-a.pem" "$W/pki/trust.pem"

"$PKI_PREFIX/bin/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$SPORT" \
    --ioservers localhost --metaservers localhost --storage "$W/storage" \
    --logfile "$W/server.log" --cafile "$W/pki/trust.pem" --serverkey "$W/pki/server.key" \
    --ldaphosts "ldap://127.0.0.1:$LPORT" --ldapsearchroot "ou=people,dc=ofs,dc=test" \
    "$W/fs.conf" </dev/null
ofs_sed_inplace -E 's/^(\s*)CAFile /\1TrustStore /' "$W/fs.conf"
ofs_sed_inplace "/<Security>/a\\
        KeyStore $W/pki/keystore
" "$W/fs.conf"
mkdir -p "$W/storage"
echo "tcp://127.0.0.1:$SPORT/orangefs /mnt/orangefs pvfs2 default 0 0" > "$W/tab"
export PVFS2TAB_FILE="$W/tab"
"$PKI_PREFIX/sbin/pvfs2-server" "$W/fs.conf" -a localhost -f
"$PKI_PREFIX/sbin/pvfs2-server" "$W/fs.conf" -a localhost
sleep 1
SERVER_PID="$(ofs_server_pids | awk '{print $1}')"

write_daemon_conf "$W/ok.conf" "$W/pki/user.key" "$W/pki/user.pem" ecdsa-p256-sha256 3600 true localhost "$W/tab" ""
probe_mount "pki trusted user certificate" ok "$W/ok.conf" "$PKI_BIN"

openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/O=ofs-test/CN=ofs-user" \
    -keyout "$W/pki/userb.key" -out "$W/pki/userb.csr" >/dev/null 2>&1
openssl x509 -req -in "$W/pki/userb.csr" -CA "$W/pki/ca-b.pem" -CAkey "$W/pki/ca-b.key" \
    -CAcreateserial -days 1 -out "$W/pki/userb.pem" >/dev/null 2>&1
chmod 600 "$W/pki/userb.key"
write_daemon_conf "$W/badca.conf" "$W/pki/userb.key" "$W/pki/userb.pem" ecdsa-p256-sha256 3600 true localhost "$W/tab" ""
probe_mount "pki certificate from untrusted CA" deny "$W/badca.conf" "$PKI_BIN"

cat "$W/pki/ca-a.pem" "$W/pki/ca-b.pem" > "$W/pki/trust.pem"
kill -HUP "$SERVER_PID"
sleep 1
probe_mount "pki CAFile reload accepts newly trusted CA" ok "$W/badca.conf" "$PKI_BIN"

write_daemon_conf "$W/expired.conf" "$W/pki/user.key" "$W/pki/user.pem" ecdsa-p256-sha256 0 false localhost "$W/tab" ""
probe_mount "pki expired credential" deny "$W/expired.conf" "$PKI_BIN"

# Wrong key: trusted cert with a different private key
write_daemon_conf "$W/wrongkey.conf" "$W/pki/userb.key" "$W/pki/user.pem" ecdsa-p256-sha256 3600 true localhost "$W/tab" ""
probe_mount "pki wrong key" deny "$W/wrongkey.conf" "$PKI_BIN"

RK="$W/revoked"
echo "$(kid "$W/pki/user.key")" > "$RK"
ofs_sed_inplace "/<Security>/a\\
        RevokedKeyIDsFile $RK
" "$W/fs.conf"
kill -HUP "$SERVER_PID" 2>/dev/null || true
sleep 1
# If HUP did not load a newly added RevokedKeyIDsFile path, restart.
write_daemon_conf "$W/revoked.conf" "$W/pki/user.key" "$W/pki/user.pem" ecdsa-p256-sha256 3600 true localhost "$W/tab" ""
probe_mount "pki revoked key" deny "$W/revoked.conf" "$PKI_BIN"

# Restore a working credential for the encryption matrix: drop revocation.
: > "$RK"
kill -HUP "$SERVER_PID" 2>/dev/null || true
sleep 1
enc_through_mount pki "$PKI_PREFIX" "$W/tab" "$W/pki/user.key" "$W/pki/user.pem" localhost "$PKI_BIN"

stop_server
if [ -n "$SLAPD_PID" ]; then
    kill "$SLAPD_PID" 2>/dev/null || true
    SLAPD_PID=""
fi

# restore key-mode install for packaging
echo "--- restoring key-mode install ---"
build_mode key "$KEY_PREFIX" || { fail "restore key build"; exit 1; }

echo "SECURITY SUMMARY pass=$PASS fail=$FAIL"
echo "TOTAL PASS $PASS"
echo "TOTAL FAIL $FAIL"
[ "$FAIL" -eq 0 ]
