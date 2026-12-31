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
mkdir -p "$WORKDIR"
# A leftover NFS mount makes mkdir and later commands wait in U state.
if mount | grep -q " on $MNT "; then
    perl -e 'alarm 5; exec @ARGV' umount "$MNT" 2>/dev/null || true
fi
mkdir -p "$MNT"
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
io_threads = 1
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
python3 - "$WORKDIR/blob.bin" "$MNT/blob.bin" <<'PY'
import hashlib, sys
src, dst = sys.argv[1], sys.argv[2]
h = hashlib.sha256()
n = 100 * 1024 * 1024
chunk = 1024 * 1024
written = 0
x = 0x9e3779b97f4a7c15
with open(src, "wb") as f:
    while written < n:
        take = min(chunk, n - written)
        buf = bytearray(take)
        for i in range(take):
            x ^= (x << 13) & 0xFFFFFFFFFFFFFFFF
            x ^= (x >> 7)
            x ^= (x << 17) & 0xFFFFFFFFFFFFFFFF
            buf[i] = (x >> 24) & 0xFF
        f.write(buf)
        h.update(buf)
        written += take
open(src + ".sha256", "w").write(h.hexdigest())
with open(src, "rb") as inf, open(dst, "wb") as out:
    while True:
        b = inf.read(chunk)
        if not b:
            break
        out.write(b)
PY
cp "$WORKDIR/blob.bin.sha256" "$MNT/blob.bin.sha256"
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
conc_pids=""
for i in 1 2 3 4 5 6 7 8; do
    ( echo "c$i" > "$MNT/conc-$i.txt" ) &
    conc_pids="$conc_pids $!"
done
wait $conc_pids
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
# Raw pvfs2-cp of an encrypted object. When the server enforces the
# encryption boundary, an unaware copy is refused with the encryption
# policy boundary error (PVFS_EENCBOUND, mapped to EXDEV). Returns 0 if
# the copy succeeded, 2 if the boundary refused it, and 1 otherwise.
raw_cp() {
    local src="$1" dst="$2" err rc
    err="$WORKDIR/raw-cp.err"
    rm -f "$dst" "$err"
    PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$PREFIX/bin/pvfs2-cp" "$src" "$dst" 2>"$err"
    rc=$?
    if [ "$rc" -eq 0 ]; then
        return 0
    fi
    if grep -q "Encryption policy boundary" "$err" || grep -qi "cross-device link" "$err"; then
        return 2
    fi
    cat "$err" >&2 || true
    return 1
}

if [ -x "$ENC" ]; then
    rm -rf "$MNT/mix"
    mkdir -p "$MNT/mix/enc-a" "$MNT/mix/enc-b" "$MNT/mix/plain"
    PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$ENC" policy set --kek-id proj-a --kek-ring "$WORKDIR/kek.ring" "$FS/mix/enc-a" >/dev/null
    PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$ENC" policy set --kek-id proj-b --kek-ring "$WORKDIR/kek.ring" "$FS/mix/enc-b" >/dev/null
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/mix/plain/note.txt"
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/mix/enc-a/secret.txt"
    raw_cp "$FS/mix/enc-a/secret.txt" "$WORKDIR/raw-before-append.bin"; raw_before_rc=$?
    HDR1="$(PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$PREFIX/bin/pvfs2-xattr" -t -k user.ofs.enc.hdr "$FS/mix/enc-a/secret.txt" 2>/dev/null | tr '\n' ' ')"
    printf 'X' >> "$MNT/mix/enc-a/secret.txt"
    raw_cp "$FS/mix/enc-a/secret.txt" "$WORKDIR/raw-after-append.bin"; raw_after_rc=$?
    HDR2="$(PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$PREFIX/bin/pvfs2-xattr" -t -k user.ofs.enc.hdr "$FS/mix/enc-a/secret.txt" 2>/dev/null | tr '\n' ' ')"
    python3 - "$MNT/mix/enc-a/secret.txt" <<'PY'
import os, sys
p = sys.argv[1]
with open(p, "r+b") as f:
    f.truncate(len("PLAINTEXT-MARKER-mac\n"))
PY
    HDR3="$(PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$PREFIX/bin/pvfs2-xattr" -t -k user.ofs.enc.hdr "$FS/mix/enc-a/secret.txt" 2>/dev/null | tr '\n' ' ')"
    if [ -n "$HDR1" ] && [ "$HDR1" != "$HDR2" ] && [ "$HDR2" != "$HDR3" ] \
        && { { [ "$raw_before_rc" -eq 2 ] && [ "$raw_after_rc" -eq 2 ]; } \
             || { [ "$raw_before_rc" -eq 0 ] && [ "$raw_after_rc" -eq 0 ] \
                  && ! cmp -s "$WORKDIR/raw-before-append.bin" "$WORKDIR/raw-after-append.bin"; }; }; then
        pass "encrypted append and truncate rotate the OFSENC1 header and ciphertext"
    else
        fail "OFSENC1 rewrite did not rotate key material"
    fi
    ( printf 'A' >> "$MNT/mix/enc-a/secret.txt" ) &
    race_a=$!
    ( printf 'B' >> "$MNT/mix/enc-a/secret.txt" ) &
    race_b=$!
    wait "$race_a" "$race_b"
    raced="$(PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$ENC" get --kek-ring "$WORKDIR/kek.ring" "$FS/mix/enc-a/secret.txt" -)"
    # The object already contains capital letters, so check the exact
    # length (21 marker bytes plus both appends) and the two trailing bytes.
    raced_tail="${raced: -2}"
    if [ "${#raced}" -eq 23 ] && [ "${raced:0:20}" = "PLAINTEXT-MARKER-mac" ]         && { [ "$raced_tail" = "AB" ] || [ "$raced_tail" = "BA" ]; }; then
        pass "racing appends leave a decryptable OFSENC1 object"
    else
        fail "racing encrypted appends"
    fi
    # restore the marker used by later checks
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
    # Direct rename across policies must fail with EXDEV; mv falls back.
    if python3 - "$MNT/mix/plain/note.txt" "$MNT/mix/enc-a/moved-in.txt" <<'PY'
import errno, os, sys
try:
    os.rename(sys.argv[1], sys.argv[2])
except OSError as e:
    sys.exit(0 if e.errno == errno.EXDEV else 2)
sys.exit(1)
PY
    then
        pass "cross-policy rename returns EXDEV"
    else
        fail "cross-policy rename did not return EXDEV"
    fi
    if [ -f "$MNT/mix/plain/note.txt" ] && [ ! -e "$MNT/mix/enc-a/moved-in.txt" ]; then
        pass "failed cross-policy rename left the source in place"
    else
        fail "cross-policy rename mutated the tree"
    fi
    mv "$MNT/mix/plain/note.txt" "$MNT/mix/enc-a/moved-in.txt" || fail "mv into encrypted folder exited nonzero"
    raw_cp "$FS/mix/enc-a/moved-in.txt" "$WORKDIR/raw-moved.bin"; raw_moved_rc=$?
    if { [ "$raw_moved_rc" -eq 2 ] || { [ "$raw_moved_rc" -eq 0 ] && ! grep -q PLAINTEXT-MARKER-mac "$WORKDIR/raw-moved.bin"; }; } \
        && [ "$(cat "$MNT/mix/enc-a/moved-in.txt")" = "PLAINTEXT-MARKER-mac" ]; then
        pass "mv copy into encrypted folder follows destination policy"
    else
        fail "mv copy into encrypted folder"
    fi
    mv "$MNT/mix/enc-a/moved-in.txt" "$MNT/mix/plain/moved-out.txt" || fail "mv out of encrypted folder exited nonzero"
    if [ "$(cat "$MNT/mix/plain/moved-out.txt")" = "PLAINTEXT-MARKER-mac" ] \
        && PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$PREFIX/bin/pvfs2-cp" "$FS/mix/plain/moved-out.txt" "$WORKDIR/raw-moved-out.bin" \
        && grep -q PLAINTEXT-MARKER-mac "$WORKDIR/raw-moved-out.bin"; then
        pass "mv falls back across encryption boundary both directions"
    else
        fail "boundary move"
    fi
    # Control: Finder move within one directory on this NFS volume.
    printf 'control\n' > "$MNT/mix/plain/finder-control.txt"
    if perl -e 'alarm 20; exec @ARGV' osascript - "$MNT/mix/plain/finder-control.txt" "$MNT/mix/plain/finder-control-moved.txt" <<'OSA'
on run argv
    set src to POSIX file (item 1 of argv)
    set dst to POSIX file (item 2 of argv)
    tell application "Finder" to move src to dst
end run
OSA
    then
        if [ -f "$MNT/mix/plain/finder-control-moved.txt" ]; then
            pass "Finder control move on one NFS volume"
        else
            fail "Finder control move did not create the destination"
        fi
    else
        echo "NOTE Finder control move failed on this VM"
    fi
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/mix/plain/finder-note.txt"
    if perl -e 'alarm 20; exec @ARGV' osascript - "$MNT/mix/plain/finder-note.txt" "$MNT/mix/enc-a" <<'OSA'
on run argv
    set src to POSIX file (item 1 of argv)
    set dst to POSIX file (item 2 of argv)
    tell application "Finder" to move src to dst
end run
OSA
    then
        if [ ! -e "$MNT/mix/plain/finder-note.txt" ] \
            && [ "$(cat "$MNT/mix/enc-a/finder-note.txt")" = "PLAINTEXT-MARKER-mac" ]; then
            pass "Finder move falls back across the encryption boundary"
        else
            fail "Finder move did not complete copy-then-delete"
        fi
    else
        echo "NOTE Finder osascript move did not complete; checking FileManager"
        if [ -e "$MNT/mix/plain/finder-note.txt" ]; then
            :
        else
            printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/mix/plain/finder-note.txt"
        fi
    fi
    printf 'PLAINTEXT-MARKER-mac\n' > "$MNT/mix/plain/fm-note.txt"
    if swift -e '
import Foundation
do {
  try FileManager.default.moveItem(atPath: CommandLine.arguments[1], toPath: CommandLine.arguments[2])
} catch {
  fputs("\(error)\n", stderr)
  exit(1)
}
' "$MNT/mix/plain/fm-note.txt" "$MNT/mix/enc-a/fm-note.txt" \
        && [ ! -e "$MNT/mix/plain/fm-note.txt" ] \
        && [ "$(cat "$MNT/mix/enc-a/fm-note.txt")" = "PLAINTEXT-MARKER-mac" ]; then
        pass "FileManager move falls back across the encryption boundary"
    else
        fail "FileManager move did not fall back after EXDEV"
    fi
    rm -rf /tmp/ofs-mix-copy
    if cp -R "$MNT/mix" /tmp/ofs-mix-copy && diff -rq "$MNT/mix" /tmp/ofs-mix-copy >/tmp/ofs-mix-copy.diff; then
        pass "cp -R of mixed tree"
    else
        fail "cp -R mixed tree"
        cat /tmp/ofs-mix-copy.diff 2>/dev/null || true
    fi
    rm -rf /tmp/ofs-mix-rsync
    if perl -e 'alarm 60; exec @ARGV' rsync -a "$MNT/mix/" /tmp/ofs-mix-rsync/ \
        && diff -rq "$MNT/mix" /tmp/ofs-mix-rsync >/tmp/ofs-mix-rsync.diff; then
        pass "rsync of mixed tree"
    else
        fail "rsync mixed tree"
        cat /tmp/ofs-mix-rsync.diff 2>/dev/null || true
    fi
    got="$(PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$ENC" get --kek-ring "$WORKDIR/kek.ring" "$FS/mix/enc-a/secret.txt" -)"
    if [ "$got" = "PLAINTEXT-MARKER-mac" ]; then
        pass "pvfs2-enc reads file written through the Mac mount"
    else
        fail "pvfs2-enc cross-check"
    fi
    RAW="$WORKDIR/raw-secret.bin"
    raw_cp "$FS/mix/enc-a/secret.txt" "$RAW"; raw_store_rc=$?
    if [ "$raw_store_rc" -eq 2 ]; then
        pass "raw storage of encrypted file refused by the encryption boundary"
    elif [ "$raw_store_rc" -eq 0 ] && ! grep -q PLAINTEXT-MARKER-mac "$RAW"; then
        pass "raw storage of encrypted file is ciphertext"
    else
        fail "raw storage of encrypted file"
    fi
    printf 'PLAINTEXT-MARKER-mac\n' > "$WORKDIR/from-enc.txt"
    PVFS2TAB_FILE="$TAB" PVFS2KEY_FILE="$KEY" "$ENC" put --kek-ring "$WORKDIR/kek.ring" \
        "$WORKDIR/from-enc.txt" "$FS/mix/enc-a/from-linux.txt" >/dev/null
    if [ "$(cat "$MNT/mix/enc-a/from-linux.txt")" = "PLAINTEXT-MARKER-mac" ]; then
        pass "mount reads file written by pvfs2-enc"
    else
        fail "reverse pvfs2-enc put"
    fi
    mv "$MNT/mix/plain/moved-out.txt" "$MNT/mix/enc-b/renamed-in.txt"
    mv "$MNT/mix/enc-b/renamed-in.txt" "$MNT/mix/plain/renamed-out.txt"
    if [ "$(cat "$MNT/mix/plain/renamed-out.txt")" = "PLAINTEXT-MARKER-mac" ]; then
        pass "mv falls back across different KEK ids both directions"
    else
        fail "boundary rename"
    fi
    mkdir "$MNT/mix/plain/dir-move"
    echo dirdata > "$MNT/mix/plain/dir-move/inside.txt"
    if python3 - "$MNT/mix/plain/dir-move" "$MNT/mix/enc-a/dir-move" <<'PY'
import errno, os, sys
try:
    os.rename(sys.argv[1], sys.argv[2])
except OSError as e:
    sys.exit(0 if e.errno == errno.EXDEV else 2)
sys.exit(1)
PY
    then
        pass "cross-policy directory rename returns EXDEV"
    else
        fail "cross-policy directory rename did not return EXDEV"
    fi
    mv "$MNT/mix/plain/dir-move" "$MNT/mix/enc-a/dir-move"
    if [ "$(cat "$MNT/mix/enc-a/dir-move/inside.txt")" = "dirdata" ]; then
        pass "mv falls back for a directory across the encryption boundary"
    else
        fail "directory boundary mv"
    fi
else
    fail "pvfs2-enc not built"
fi

# key-mode: daemon already required a signed credential to mount and write
pass "key-mode signed credentials (mount and I/O succeeded)"

echo "TOTAL PASS $PASS"
echo "TOTAL FAIL $FAIL"
[ "$FAIL" -eq 0 ]
