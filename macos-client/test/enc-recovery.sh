#!/bin/bash
# enc-recovery.sh - fault, restart, missing-key, foreign-rewrite, and two-bridge checks.
# Requires a running key-mode server and OFS_MAC_BIN built with OFS_ENC_FAULTS=1.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/compat.sh"
PASS=0
FAIL=0
pass() { echo "PASS $*"; PASS=$((PASS+1)); }
fail() { echo "FAIL $*"; FAIL=$((FAIL+1)); }

BIN="${OFS_MAC_BIN:?}"
TAB="${PVFS2TAB_FILE:?}"
KEY="${OFS_CLIENT_KEY:?}"
ISSUER="${OFS_ISSUER_HOST:?}"
PREFIX="${OFS_PREFIX:?}"
FS="${OFS_FS:-/mnt/orangefs}"
ENC="$PREFIX/bin/pvfs2-enc"
export PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY"
WORKDIR="${TMPDIR:-/tmp}/ofs-enc-rec-$$"
mkdir -p "$WORKDIR"
KEK="$WORKDIR/kek"
openssl rand -hex 32 > "$KEK"
chmod 600 "$KEK"
PORT=20561
MNT=/tmp/ofs-enc-rec-mnt
DPID=""

cleanup() {
    ofs_unmount "$MNT" || true
    [ -n "$DPID" ] && kill "$DPID" 2>/dev/null || true
}
trap cleanup EXIT

start_bridge() {
    local fault="${1:-}"
    local conf="$WORKDIR/bridge.conf"
    cat > "$conf" <<EOF
listen = 127.0.0.1:$PORT
uid = $(id -u)
gid = $(id -g)
client_key = $KEY
issuer_host = $ISSUER
kek_file = $KEK
io_threads = 1
[export fs1]
backend = orangefs
tabfile = $TAB
fs = $FS
EOF
    if [ -n "$fault" ]; then
        OFS_ENC_FAULT="$fault" "$BIN" --config "$conf" >"$WORKDIR/daemon.log" 2>&1 &
    else
        "$BIN" --config "$conf" >"$WORKDIR/daemon.log" 2>&1 &
    fi
    DPID=$!
    ofs_wait_listen "$WORKDIR/daemon.log" "$PORT" "$DPID"
}

stop_bridge() {
    ofs_unmount "$MNT" || true
    if [ -n "$DPID" ]; then
        kill "$DPID" 2>/dev/null || true
        wait "$DPID" 2>/dev/null || true
        DPID=""
    fi
}

mount_bridge() {
    mkdir -p "$MNT"
    ofs_mount_nfs "$PORT" fs1 "$MNT"
}

header_of() {
    PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$PREFIX/bin/pvfs2-xattr" -t -k user.ofs.enc.hdr "$FS/enc-rec-$$/$1"
}

# Prepare directory policy through the OrangeFS path.
mkdir -p "$FS/enc-rec-$$" 2>/dev/null || true
PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$PREFIX/bin/pvfs2-mkdir" "$FS/enc-rec-$$" >/dev/null 2>&1 || true
PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$ENC" policy set --kek-file "$KEK" "$FS/enc-rec-$$" >/dev/null

start_bridge ""
mount_bridge
rm -f "$MNT/enc-rec-$$/base.txt" "$MNT/enc-rec-$$/race.bin" "$MNT/enc-rec-$$/big.bin"
printf 'AAAAAAAAAA' > "$MNT/enc-rec-$$/base.txt"
BASE_HDR="$(header_of base.txt)"
stop_bridge

for fault in after-stage after-copy after-header; do
    start_bridge "$fault"
    mount_bridge
    python3 - "$MNT/enc-rec-$$/base.txt" <<'PY' || true
import os, sys
fd = os.open(sys.argv[1], os.O_RDWR)
try:
    os.pwrite(fd, b"BBBBBBBBBB", 0)
finally:
    os.close(fd)
PY
    stop_bridge
    start_bridge ""
    mount_bridge
    got="$(cat "$MNT/enc-rec-$$/base.txt")"
    dec="$("$ENC" get --kek-file "$KEK" "$FS/enc-rec-$$/base.txt" -)"
    if [ "$fault" = "after-stage" ]; then
        expect=AAAAAAAAAA
    else
        expect=BBBBBBBBBB
    fi
    if [ "$got" = "$expect" ] && [ "$dec" = "$expect" ] && header_of base.txt | grep -q OFSENC1; then
        pass "fault $fault recovers an authenticated same-length rewrite"
    else
        fail "fault $fault got '$got' decrypt '$dec'"
    fi
    printf 'AAAAAAAAAA' > "$MNT/enc-rec-$$/base.txt"
    stop_bridge
done

# Restart recovery: crash after copy, then a new bridge finishes the publish.
start_bridge after-copy
mount_bridge
python3 - "$MNT/enc-rec-$$/base.txt" <<'PY' || true
import os, sys
fd = os.open(sys.argv[1], os.O_RDWR)
try:
    os.pwrite(fd, b"CCCCCCCCCC", 0)
finally:
    os.close(fd)
PY
kill -9 "$DPID" 2>/dev/null || true
DPID=""
# Unmount needs a live daemon. Start the replacement first.
start_bridge ""
ofs_unmount "$MNT" || true
stop_bridge
start_bridge ""
mount_bridge
if [ "$(cat "$MNT/enc-rec-$$/base.txt")" = "CCCCCCCCCC" ] \
    && [ "$("$ENC" get --kek-file "$KEK" "$FS/enc-rec-$$/base.txt" -)" = "CCCCCCCCCC" ]; then
    pass "restart recovery publishes the staged rewrite"
else
    fail "restart recovery"
fi
stop_bridge

# Missing key during recovery must not destroy the file.
start_bridge after-copy
mount_bridge
python3 - "$MNT/enc-rec-$$/base.txt" <<'PY' || true
import os, sys
fd = os.open(sys.argv[1], os.O_RDWR)
try:
    os.pwrite(fd, b"DDDDDDDDDD", 0)
finally:
    os.close(fd)
PY
stop_bridge
# Start without the kek.
cat > "$WORKDIR/nokek.conf" <<EOF
listen = 127.0.0.1:$PORT
uid = $(id -u)
gid = $(id -g)
client_key = $KEY
issuer_host = $ISSUER
io_threads = 1
[export fs1]
backend = orangefs
tabfile = $TAB
fs = $FS
EOF
"$BIN" --config "$WORKDIR/nokek.conf" >"$WORKDIR/nokek.log" 2>&1 &
DPID=$!
ofs_wait_listen "$WORKDIR/nokek.log" "$PORT" "$DPID"
mount_bridge
if cat "$MNT/enc-rec-$$/base.txt" >/dev/null 2>&1; then
    fail "missing key read succeeded"
else
    pass "missing key read is denied"
fi
header_of base.txt | grep -q OFSENC1 && pass "missing key left the header in place" || fail "missing key removed the header"
stop_bridge

# Foreign rewrite after a crash must win over the stale stage.
start_bridge after-copy
mount_bridge
python3 - "$MNT/enc-rec-$$/base.txt" <<'PY' || true
import os, sys
fd = os.open(sys.argv[1], os.O_RDWR)
try:
    os.pwrite(fd, b"EEEEEEEEEE", 0)
finally:
    os.close(fd)
PY
stop_bridge
printf 'FOREIGN-REWRITE\n' > "$WORKDIR/foreign.txt"
PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$ENC" put --kek-file "$KEK" "$WORKDIR/foreign.txt" "$FS/enc-rec-$$/base.txt"
start_bridge ""
mount_bridge
if [ "$(cat "$MNT/enc-rec-$$/base.txt")" = "FOREIGN-REWRITE" ]; then
    pass "foreign rewrite after a crash is not rolled back"
else
    fail "foreign rewrite was rolled back to '$(cat "$MNT/enc-rec-$$/base.txt")'"
fi
stop_bridge

# Two bridges writing disjoint ranges. Both ranges must survive.
start_bridge ""
mount_bridge
python3 - "$MNT/enc-rec-$$/race.bin" <<'PY'
import os, sys
fd = os.open(sys.argv[1], os.O_CREAT | os.O_RDWR, 0o644)
os.ftruncate(fd, 8)
os.pwrite(fd, b"00000000", 0)
os.close(fd)
PY
stop_bridge

start_one() {
    local port="$1" log="$2"
    sed "s/127.0.0.1:$PORT/127.0.0.1:$port/" "$WORKDIR/bridge.conf" > "$WORKDIR/bridge-$port.conf"
    # bridge.conf may not exist after stop; rewrite
    cat > "$WORKDIR/bridge-$port.conf" <<EOF
listen = 127.0.0.1:$port
uid = $(id -u)
gid = $(id -g)
client_key = $KEY
issuer_host = $ISSUER
kek_file = $KEK
io_threads = 1
[export fs1]
backend = orangefs
tabfile = $TAB
fs = $FS
EOF
    "$BIN" --config "$WORKDIR/bridge-$port.conf" >"$log" 2>&1 &
    echo $!
}
P1="$(start_one 20562 "$WORKDIR/b1.log")"
P2="$(start_one 20563 "$WORKDIR/b2.log")"
ofs_wait_listen "$WORKDIR/b1.log" 20562 "$P1"
ofs_wait_listen "$WORKDIR/b2.log" 20563 "$P2"
mkdir -p /tmp/ofs-enc-race-a /tmp/ofs-enc-race-b
ofs_unmount /tmp/ofs-enc-race-a || true
ofs_unmount /tmp/ofs-enc-race-b || true
ofs_mount_nfs 20562 fs1 /tmp/ofs-enc-race-a
ofs_mount_nfs 20563 fs1 /tmp/ofs-enc-race-b
export RACE="/tmp/ofs-enc-race-a/enc-rec-$$/race.bin"
export RACEB="/tmp/ofs-enc-race-b/enc-rec-$$/race.bin"
rm -f "$RACE"
# Recreate the race file under the current directory policy.
python3 - <<'PY'
import os
p=os.environ["RACE"]
fd=os.open(p, os.O_CREAT|os.O_RDWR, 0o644)
os.ftruncate(fd, 8)
os.pwrite(fd, b"00000000", 0)
os.fsync(fd)
os.close(fd)
PY
python3 - <<'PY'
import os
for path, off, data in (
    (os.environ["RACE"], 0, b"AAAA"),
    (os.environ["RACEB"], 4, b"BBBB"),
):
    fd = os.open(path, os.O_RDWR)
    os.pwrite(fd, data, off)
    os.fsync(fd)
    os.close(fd)
PY
got="$("$ENC" get --kek-file "$KEK" "$FS/enc-rec-$$/race.bin" - | tr -d '\n')"
if [ "$got" = "AAAABBBB" ]; then
    pass "two bridges keep both disjoint ranges"
else
    fail "two bridge race got '$got'"
fi
ofs_unmount /tmp/ofs-enc-race-a || true
ofs_unmount /tmp/ofs-enc-race-b || true
kill "$P1" "$P2" 2>/dev/null || true

# Larger round trip with an uncached read.
start_bridge ""
mount_bridge
export BIG="$MNT/enc-rec-$$/big.bin"
export SHA="$WORKDIR/big.sha"
python3 - <<'PY'
import hashlib, os
p=os.environ["BIG"]
data=os.urandom(32*1024*1024)
open(p,"wb").write(data)
open(os.environ["SHA"],"w").write(hashlib.sha256(data).hexdigest())
PY
stop_bridge
start_bridge ""
mount_bridge
python3 - <<'PY'
import hashlib, os
p=os.environ["BIG"]
got=hashlib.sha256(open(p,"rb").read()).hexdigest()
want=open(os.environ["SHA"]).read().strip()
raise SystemExit(0 if got==want else 1)
PY
if [ $? -eq 0 ]; then
    pass "32 MiB encrypted round trip with an uncached read"
else
    fail "32 MiB encrypted round trip"
fi

echo "TOTAL PASS $PASS"
echo "TOTAL FAIL $FAIL"
[ "$FAIL" -eq 0 ]
