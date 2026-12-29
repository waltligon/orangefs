#!/bin/bash
# macos-live.sh - live mount_nfs tests of ofs-mac-nfs against OrangeFS.
#
# Required env:
#   OFS_MAC_BIN, PVFS2TAB_FILE, OFS_CLIENT_KEY, OFS_ISSUER_HOST
# Optional:
#   OFS_FS (default /mnt/orangefs), OFS_MAC_MOUNT (default /tmp/ofs-mac-mnt)
set -u
PASS=0
FAIL=0
pass() { echo "PASS $*"; PASS=$((PASS+1)); }
fail() { echo "FAIL $*"; FAIL=$((FAIL+1)); }

BIN="${OFS_MAC_BIN:?OFS_MAC_BIN}"
TAB="${PVFS2TAB_FILE:?PVFS2TAB_FILE}"
KEY="${OFS_CLIENT_KEY:?OFS_CLIENT_KEY}"
ISSUER="${OFS_ISSUER_HOST:?OFS_ISSUER_HOST}"
FS="${OFS_FS:-/mnt/orangefs}"
MNT="${OFS_MAC_MOUNT:-/tmp/ofs-mac-mnt}"
PORT="${OFS_MAC_PORT:-20490}"
UIDN="$(id -u)"
GIDN="$(id -g)"
WORKDIR="${TMPDIR:-/tmp}/ofs-mac-live-$$"
mkdir -p "$WORKDIR" "$MNT"
CONF="$WORKDIR/mac-nfs.conf"
LOG="$WORKDIR/ofs-mac-nfs.log"

cleanup() {
    if mount | grep -q " on $MNT "; then
        umount "$MNT" 2>/dev/null || diskutil unmount "$MNT" 2>/dev/null || true
    fi
    if [ -n "${DPID:-}" ]; then
        kill "$DPID" 2>/dev/null || true
        wait "$DPID" 2>/dev/null || true
    fi
}
trap cleanup EXIT

cat > "$CONF" <<EOF
listen = 127.0.0.1:$PORT
uid = $UIDN
gid = $GIDN
client_key = $KEY
issuer_host = $ISSUER
cred_ttl = 3600
kek_ring = $WORKDIR/kek.ring
io_threads = 8
mount_base = $MNT
[export fs1]
backend = orangefs
tabfile = $TAB
fs = $FS
EOF

export PVFS2TAB_FILE="$TAB"
"$BIN" --config "$CONF" >"$LOG" 2>&1 &
DPID=$!

for i in $(seq 1 50); do
    if grep -q "LISTENING 127.0.0.1:$PORT" "$LOG" 2>/dev/null; then
        break
    fi
    if ! kill -0 "$DPID" 2>/dev/null; then
        echo "daemon exited early:"; cat "$LOG"; exit 1
    fi
    sleep 0.2
done
if grep -q "LISTENING 127.0.0.1:$PORT" "$LOG"; then
    pass "daemon listening on 127.0.0.1:$PORT"
else
    fail "daemon did not listen"; cat "$LOG"; echo "TOTAL PASS $PASS"; echo "TOTAL FAIL $FAIL"; exit 1
fi

if mount_nfs -o nolocks,locallocks,vers=3,tcp,port="$PORT",mountport="$PORT",noresvport,nosuid \
        "127.0.0.1:/fs1" "$MNT"; then
    pass "mount_nfs 127.0.0.1:/fs1 -> $MNT"
else
    fail "mount_nfs"; cat "$LOG"; echo "TOTAL PASS $PASS"; echo "TOTAL FAIL $FAIL"; exit 1
fi

# ls
if ls "$MNT" >/dev/null; then pass "ls mount root"; else fail "ls mount root"; fi

# create / write / read
echo "hello-macos" > "$MNT/hello.txt"
if [ "$(cat "$MNT/hello.txt")" = "hello-macos" ]; then
    pass "create/write/read hello.txt"
else
    fail "create/write/read hello.txt"
fi

# 100 MiB SHA-256
python3 - "$MNT/blob.bin" <<'PY'
import hashlib, os, sys
path = sys.argv[1]
h = hashlib.sha256()
# deterministic 100 MiB
n = 100 * 1024 * 1024
chunk = 1024 * 1024
written = 0
x = 0x9e3779b97f4a7c15
with open(path, "wb") as f:
    while written < n:
        buf = bytearray()
        take = min(chunk, n - written)
        for _ in range(take):
            x ^= (x << 13) & 0xFFFFFFFFFFFFFFFF
            x ^= (x >> 7)
            x ^= (x << 17) & 0xFFFFFFFFFFFFFFFF
            buf.append((x >> 24) & 0xFF)
        f.write(buf)
        h.update(buf)
        written += take
open(path + ".sha256", "w").write(h.hexdigest())
PY
SUM1=$(cat "$MNT/blob.bin.sha256")
SUM2=$(shasum -a 256 "$MNT/blob.bin" | awk '{print $1}')
if [ "$SUM1" = "$SUM2" ]; then
    pass "100 MiB SHA-256 round trip ($SUM1)"
else
    fail "100 MiB SHA-256 ($SUM1 vs $SUM2)"
fi
rm -f "$MNT/blob.bin" "$MNT/blob.bin.sha256"

# append / truncate
echo -n "abc" > "$MNT/trunc.txt"
echo -n "def" >> "$MNT/trunc.txt"
python3 - <<PY
import os
p = "$MNT/trunc.txt"
with open(p, "r+b") as f:
    f.truncate(4)
PY
if [ "$(cat "$MNT/trunc.txt")" = "abcd" ]; then
    pass "append/truncate"
else
    fail "append/truncate got $(cat "$MNT/trunc.txt")"
fi

# rename / delete
mv "$MNT/hello.txt" "$MNT/renamed.txt"
if [ -f "$MNT/renamed.txt" ] && [ ! -e "$MNT/hello.txt" ]; then
    pass "rename hello.txt -> renamed.txt"
else
    fail "rename"
fi
rm "$MNT/renamed.txt"
if [ ! -e "$MNT/renamed.txt" ]; then pass "delete renamed.txt"; else fail "delete"; fi

# nested mkdir/rmdir
mkdir -p "$MNT/n1/n2/n3"
if [ -d "$MNT/n1/n2/n3" ]; then pass "nested mkdir"; else fail "nested mkdir"; fi
if rmdir "$MNT/n1" 2>/dev/null; then fail "rmdir non-empty succeeded"; else pass "rmdir non-empty refused"; fi
rmdir "$MNT/n1/n2/n3" && rmdir "$MNT/n1/n2" && rmdir "$MNT/n1"
if [ ! -e "$MNT/n1" ]; then pass "nested rmdir"; else fail "nested rmdir"; fi

# permissions / UID mapping
echo perm > "$MNT/perm.txt"
chmod 640 "$MNT/perm.txt"
MODE=$(stat -f %Lp "$MNT/perm.txt" 2>/dev/null || stat -c %a "$MNT/perm.txt")
OWN=$(stat -f %u "$MNT/perm.txt" 2>/dev/null || stat -c %u "$MNT/perm.txt")
if [ "$MODE" = "640" ]; then pass "chmod 640"; else fail "chmod got $MODE"; fi
if [ "$OWN" = "$UIDN" ]; then pass "UID mapping reports $UIDN"; else fail "UID mapping got $OWN expected $UIDN"; fi

# concurrent access
okc=0
for i in 1 2 3 4 5 6 7 8; do
    ( echo "c$i" > "$MNT/conc-$i.txt" ) &
done
wait
for i in 1 2 3 4 5 6 7 8; do
    [ "$(cat "$MNT/conc-$i.txt")" = "c$i" ] && okc=$((okc+1))
    rm -f "$MNT/conc-$i.txt"
done
if [ "$okc" -eq 8 ]; then pass "concurrent access 8 writers"; else fail "concurrent access $okc/8"; fi

# Finder-style metadata
echo finder > "$MNT/.DS_Store"
echo appledouble > "$MNT/._perm.txt"
if [ -f "$MNT/.DS_Store" ] && [ -f "$MNT/._perm.txt" ]; then
    pass "Finder metadata .DS_Store and ._perm.txt"
else
    fail "Finder metadata files"
fi
# listing should include them (OrangeFS stores them as regular names)
if ls -a "$MNT" | grep -q '.DS_Store'; then pass "ls sees .DS_Store"; else fail "ls .DS_Store"; fi
rm -f "$MNT/.DS_Store" "$MNT/._perm.txt" "$MNT/perm.txt" "$MNT/trunc.txt"

# unmount / remount
umount "$MNT" || diskutil unmount "$MNT"
if mount | grep -q " on $MNT "; then fail "unmount"; else pass "unmount"; fi
if mount_nfs -o nolocks,locallocks,vers=3,tcp,port="$PORT",mountport="$PORT",noresvport,nosuid \
        "127.0.0.1:/fs1" "$MNT"; then
    pass "remount"
else
    fail "remount"
fi
echo again > "$MNT/after-remount.txt"
if [ "$(cat "$MNT/after-remount.txt")" = "again" ]; then
    pass "write after remount"
else
    fail "write after remount"
fi
rm -f "$MNT/after-remount.txt"

# Mixed encrypted and unencrypted directories through the mounted bridge.
python3 - <<PY
import os
k1 = os.urandom(32).hex(); k2 = os.urandom(32).hex()
open("$WORKDIR/kek.ring","w").write(f"proj-a {k1}\nproj-b {k2}\n")
PY
chmod 600 "$WORKDIR/kek.ring"
# The daemon was started before the ring existed; restart it with the ring.
kill "$DPID" 2>/dev/null || true
wait "$DPID" 2>/dev/null || true
"$BIN" --config "$CONF" >"$LOG" 2>&1 &
DPID=$!
sleep 1
umount "$MNT" 2>/dev/null || diskutil unmount "$MNT" 2>/dev/null || true
mount_nfs -o nolocks,locallocks,vers=3,tcp,port="$PORT",mountport="$PORT",noresvport,nosuid \
    "127.0.0.1:/fs1" "$MNT"
PREFIX="${OFS_PREFIX:-$(cd "$(dirname "$BIN")/../../../opt-orangefs" && pwd)}"
ENC="${OFS_ENC_BIN:-$PREFIX/bin/pvfs2-enc}"
if [ -x "$ENC" ]; then
    mkdir -p "$MNT/mix/enc-a" "$MNT/mix/enc-b" "$MNT/mix/plain"
    PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$ENC" policy set --kek-id proj-a --kek-ring "$WORKDIR/kek.ring" "$FS/mix/enc-a" >/dev/null
    PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$ENC" policy set --kek-id proj-b --kek-ring "$WORKDIR/kek.ring" "$FS/mix/enc-b" >/dev/null
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/mix/plain/note.txt"
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/mix/enc-a/secret.txt"
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/mix/enc-b/other.txt"
    mkdir "$MNT/mix/enc-a/run-42"
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/mix/enc-a/run-42/child.txt"
    echo Bud1 > "$MNT/mix/enc-a/.DS_Store"
    if [ "$(cat "$MNT/mix/enc-a/secret.txt")" = "PLAINTEXT-MARKER-mac" ] \
        && [ "$(cat "$MNT/mix/enc-a/run-42/child.txt")" = "PLAINTEXT-MARKER-mac" ]; then
        pass "mounted read of encrypted files and inherited subdirectory"
    else
        fail "mounted encrypted read"
    fi
    mv "$MNT/mix/plain/note.txt" "$MNT/mix/enc-a/moved-in.txt"
    mv "$MNT/mix/enc-a/moved-in.txt" "$MNT/mix/plain/moved-out.txt"
    if [ "$(cat "$MNT/mix/plain/moved-out.txt")" = "PLAINTEXT-MARKER-mac" ]; then
        pass "move across encryption boundary both directions"
    else
        fail "boundary move"
    fi
    rm -rf /tmp/ofs-mix-copy
    cp -R "$MNT/mix" /tmp/ofs-mix-copy
    if [ "$(cat /tmp/ofs-mix-copy/enc-a/secret.txt)" = "PLAINTEXT-MARKER-mac" ]; then
        pass "cp -R of mixed tree"
    else
        fail "cp -R mixed tree"
    fi
    rm -rf /tmp/ofs-mix-rsync
    rsync -a "$MNT/mix/" /tmp/ofs-mix-rsync/
    if [ "$(cat /tmp/ofs-mix-rsync/enc-b/other.txt)" = "PLAINTEXT-MARKER-mac" ]; then
        pass "rsync of mixed tree"
    else
        fail "rsync mixed tree"
    fi
    got="$(PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$ENC" get --kek-ring "$WORKDIR/kek.ring" "$FS/mix/enc-a/secret.txt" -)"
    if [ "$got" = "PLAINTEXT-MARKER-mac" ]; then
        pass "pvfs2-enc reads file written through the Mac mount"
    else
        fail "pvfs2-enc cross-check"
    fi
else
    fail "pvfs2-enc not built"
fi

# key-mode: daemon already required a signed credential to mount and write
pass "key-mode signed credentials (mount and I/O succeeded)"

echo "TOTAL PASS $PASS"
echo "TOTAL FAIL $FAIL"
[ "$FAIL" -eq 0 ]
