#!/bin/bash
# Mixed encrypted/unencrypted tree through ofs-mac-nfs, cross-checked
# with pvfs2-enc and a raw libpvfs2 copy.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
PREFIX="${OFS_PREFIX:-/opt/orangefs}"
ROOT="${OFS_ENC_ROOT:-/tmp/ofs-enc-matrix}"
export LD_LIBRARY_PATH="$PREFIX/lib:${LD_LIBRARY_PATH:-}"
export PVFS2TAB_FILE="${PVFS2TAB_FILE:?}"
export PVFS2KEY_FILE="${OFS_CLIENT_KEY:-}"
BIN="${OFS_MAC_BIN:-$HERE/../ofs-mac-nfs/target/release/ofs-mac-nfs}"

rm -rf "$ROOT"
mkdir -p "$ROOT"
python3 - <<PY
import os
k1 = os.urandom(32).hex()
k2 = os.urandom(32).hex()
open("$ROOT/ring", "w").write(f"proj-a {k1}\nproj-b {k2}\n")
PY
chmod 600 "$ROOT/ring"

ENC="$PREFIX/bin/pvfs2-enc"
MK="$PREFIX/bin/pvfs2-mkdir"
# Fresh tree. Policies are set with pvfs2-enc; the bridge inherits them.
TREE="mix$$"
export OFS_ENC_TREE="$TREE"
"$MK" "/mnt/orangefs/$TREE"
"$MK" "/mnt/orangefs/$TREE/enc-a"
"$MK" "/mnt/orangefs/$TREE/enc-b"
"$MK" "/mnt/orangefs/$TREE/plain"
"$MK" "/mnt/orangefs/${TREE}-copy"
"$MK" "/mnt/orangefs/${TREE}-copy/parent"
"$MK" "/mnt/orangefs/${TREE}-copy/enc-a"
"$MK" "/mnt/orangefs/${TREE}-copy/enc-b"
"$MK" "/mnt/orangefs/${TREE}-copy/plain"
"$ENC" policy set --kek-id proj-a --kek-ring "$ROOT/ring" "/mnt/orangefs/$TREE/enc-a"
"$ENC" policy set --kek-id proj-b --kek-ring "$ROOT/ring" "/mnt/orangefs/$TREE/enc-b"
"$ENC" policy set --kek-id proj-a --kek-ring "$ROOT/ring" "/mnt/orangefs/${TREE}-copy/enc-a"
"$ENC" policy set --kek-id proj-b --kek-ring "$ROOT/ring" "/mnt/orangefs/${TREE}-copy/enc-b"

UIDN=$(id -u); GIDN=$(id -g)
KEYLINE=""
if [ -n "${OFS_CLIENT_KEY:-}" ]; then
  KEYLINE="client_key = $OFS_CLIENT_KEY
issuer_host = ${OFS_ISSUER_HOST:-$(hostname -s)}"
fi
CERTLINE=""
if [ -n "${OFS_CLIENT_CERT:-}" ]; then
  CERTLINE="client_cert = $OFS_CLIENT_CERT"
fi
cat > "$ROOT/mac.conf" <<EOF
listen = 127.0.0.1:0
uid = $UIDN
gid = $GIDN
$KEYLINE
$CERTLINE
kek_ring = $ROOT/ring
[export fs1]
backend = orangefs
tabfile = $PVFS2TAB_FILE
fs = /mnt/orangefs
EOF

# The rust test creates mix/ itself; remove the dirs we pre-created so
# mkdir through the bridge can inherit. Policies must be applied after
# the bridge creates the directories, so do that in two phases.
# Simpler: leave the directories and have the test look them up.
# The test currently mkdirs mix/. Recreate by removing and letting the
# test mkdir, then set policy before file writes. The test mkdirs first,
# so set policy from this script after a short wait is racy.
# Instead the test looks up pre-created directories when OFS_ENC_PREMADE=1.
echo "premade tree ready"

cd "$HERE/../ofs-mac-nfs"
OFS_ENC_LIVE=1 OFS_ENC_CONF="$ROOT/mac.conf" OFS_ENC_PREMADE=1 \
  cargo test --release --features orangefs --test enc_live mixed_encryption_tree -- --nocapture

echo "--- cross-check pvfs2-enc get ---"
fail=0
check_get() {
  local path="$1"
  local got
  got="$("$ENC" get --kek-ring "$ROOT/ring" "$path" -)"
  if [ "$got" = "PLAINTEXT-MARKER-ofs-enc-bridge" ]; then
    echo "PASS pvfs2-enc get $path"
  else
    echo "FAIL pvfs2-enc get $path: $got"
    fail=1
  fi
}
check_get "/mnt/orangefs/$TREE/enc-a/secret.txt"
check_get "/mnt/orangefs/$TREE/enc-b/other.txt"
check_get "/mnt/orangefs/$TREE/enc-a/run-42/child.txt"
check_get "/mnt/orangefs/${TREE}-copy/enc-a/secret.txt"

echo "--- raw libpvfs2 copy must not contain the marker ---"
# With EncBoundaryEnforce yes the server refuses an unaware raw read of
# ciphertext. That refusal also keeps the plaintext off the raw copy.
raw_refused=0
if ! "$PREFIX/bin/pvfs2-cp" "/mnt/orangefs/$TREE/enc-a/secret.txt" "$ROOT/raw.bin" 2>"$ROOT/raw.err"; then
  if grep -q "Encryption policy boundary" "$ROOT/raw.err"; then
    raw_refused=1
  else
    cat "$ROOT/raw.err"
    echo "FAIL raw libpvfs2 copy of encrypted file"
    exit 1
  fi
fi
if [ "$raw_refused" = 1 ]; then
  echo "PASS raw libpvfs2 copy refused by the encryption boundary"
elif grep -q PLAINTEXT-MARKER "$ROOT/raw.bin"; then
  echo "FAIL raw copy of encrypted file contains plaintext"
  fail=1
else
  echo "PASS raw libpvfs2 copy is ciphertext"
fi
"$PREFIX/bin/pvfs2-cp" "/mnt/orangefs/$TREE/parent.txt" "$ROOT/plain.bin"
if grep -q PLAINTEXT-MARKER "$ROOT/plain.bin"; then
  echo "PASS raw libpvfs2 copy of plaintext parent"
else
  echo "FAIL plaintext parent was not stored in the clear"
  fail=1
fi

echo "--- OFSENC1 rewrite rotates key material ---"
# Raw ciphertext copy. Under enforcement an unaware pvfs2-cp is refused;
# then the header comparison below is the rotation check.
raw_copy() {
  if ! "$PREFIX/bin/pvfs2-cp" "$1" "$2" 2>"$ROOT/rawcopy.err"; then
    if grep -q "Encryption policy boundary" "$ROOT/rawcopy.err"; then
      : > "$2"
      raw_reads_refused=1
    else
      cat "$ROOT/rawcopy.err"
      return 1
    fi
  fi
}
raw_reads_refused=0
RAW1="$ROOT/raw-before-rewrite.bin"
RAW2="$ROOT/raw-after-rewrite.bin"
raw_copy "/mnt/orangefs/$TREE/enc-a/secret.txt" "$RAW1"
HDR1="$("$PREFIX/bin/pvfs2-xattr" -t -k user.ofs.enc.hdr "/mnt/orangefs/$TREE/enc-a/secret.txt" 2>/dev/null | tr '\n' ' ')"
# The live test already appended and truncated; rewrite once more through pvfs2-enc
# and confirm the stored header and ciphertext both change.
echo -n "PLAINTEXT-MARKER-ofs-enc-bridge" > "$ROOT/rewrite.txt"
"$ENC" put --kek-ring "$ROOT/ring" "$ROOT/rewrite.txt" "/mnt/orangefs/$TREE/enc-a/secret.txt"
raw_copy "/mnt/orangefs/$TREE/enc-a/secret.txt" "$RAW2"
HDR2="$("$PREFIX/bin/pvfs2-xattr" -t -k user.ofs.enc.hdr "/mnt/orangefs/$TREE/enc-a/secret.txt" 2>/dev/null | tr '\n' ' ')"
if [ -n "$HDR1" ] && [ "$HDR1" != "$HDR2" ] && { [ "$raw_reads_refused" = 1 ] || ! cmp -s "$RAW1" "$RAW2"; }; then
  echo "PASS OFSENC1 rewrite rotates header and ciphertext"
else
  echo "FAIL OFSENC1 rewrite reused header or ciphertext"
  fail=1
fi

echo "--- reverse: pvfs2-enc put, bridge reads ---"
echo -n "PLAINTEXT-MARKER-ofs-enc-bridge" > "$ROOT/in.txt"
"$ENC" put --kek-ring "$ROOT/ring" "$ROOT/in.txt" "/mnt/orangefs/$TREE/enc-a/from-linux.txt"
"$ENC" info "/mnt/orangefs/$TREE/enc-a/from-linux.txt" | grep -q 'plaintext size'
echo "PASS pvfs2-enc put into policy directory"

# Nested unencrypted folder: inheritance is the default, and policy clear
# is allowed, so a child of an encrypted directory can be plaintext.
"$MK" "/mnt/orangefs/$TREE/enc-a/open"
"$ENC" policy clear "/mnt/orangefs/$TREE/enc-a/open"

OFS_ENC_LIVE= OFS_ENC_FOLLOWUP=1 OFS_ENC_CONF="$ROOT/mac.conf" OFS_ENC_TREE="$TREE" \
  cargo test --release --features orangefs --test enc_live linux_put_and_cleared_policy -- --nocapture

if "$PREFIX/bin/pvfs2-cp" "/mnt/orangefs/$TREE/enc-a/open/clear.txt" "$ROOT/clear.bin" \
    && grep -q PLAINTEXT-MARKER "$ROOT/clear.bin"; then
  echo "PASS nested cleared folder is plaintext on the server"
else
  echo "FAIL nested cleared folder was not stored as plaintext"
  fail=1
fi
if "$ENC" get --kek-ring "$ROOT/ring" "/mnt/orangefs/$TREE/enc-a/from-linux.txt" - \
    | grep -q PLAINTEXT-MARKER; then
  echo "PASS Linux pvfs2-enc still reads the object the bridge decrypted"
else
  echo "FAIL reverse pvfs2-enc get"
  fail=1
fi

exit "$fail"
