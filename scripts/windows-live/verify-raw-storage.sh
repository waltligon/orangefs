#!/bin/bash
# Verify stored objects against a manifest.
# usage: verify-raw-storage.sh PREFIX TAB KEK_RING MANIFEST
#
# Manifest lines, ignoring blanks and #:
#   <ofs-path> <sha256-of-plaintext> <kek-id|plaintext>
#
# Encrypted objects must carry user.ofs.enc.hdr naming the KEK, must not
# contain the plaintext bytes, and must decrypt to the expected hash.
# Zero-length files are valid.  Plaintext objects must match the hash and
# must not carry an encryption header.
set -u
PREFIX=${1:?prefix}
TAB=${2:?tab}
RING=${3:?kek ring}
MANIFEST=${4:?manifest}
export LD_LIBRARY_PATH=$PREFIX/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
export PVFS2TAB_FILE=$TAB
# Pick up the mode's client key or certificate when the caller has not.
WORKDIR=$(dirname "$(dirname "$TAB")")
case "$PREFIX" in
    *inst-key*)
        [ -n "${PVFS2KEY_FILE:-}" ] || export PVFS2KEY_FILE=$WORKDIR/keys/linux-client.pem
        ;;
    *inst-pki*)
        [ -n "${PVFS2CERT_FILE:-}" ] || export PVFS2CERT_FILE=$WORKDIR/client-secrets/pki/ofs-admin.pem
        [ -n "${PVFS2KEY_FILE:-}" ] || export PVFS2KEY_FILE=$WORKDIR/client-secrets/pki/ofs-admin.key
        ;;
esac
MNT=$(awk 'NR==1 {print $2}' "$TAB")
BIN=$PREFIX/bin
fail=0
pass=0
seen=0

sha_file() { sha256sum "$1" | awk '{print $1}'; }

while IFS= read -r line || [ -n "${line:-}" ]; do
    line=${line#$'\xef\xbb\xbf'}
    line=${line%$'\r'}
    path=; expect=; kek=
    read -r path expect kek <<EOF
$line
EOF
    case "$path" in
        ''|\#*) continue ;;
    esac
    seen=$((seen+1))
    case "$path" in
        /*) ;;
        *) path="$MNT/$path" ;;
    esac
    raw=$(mktemp)
    got=$(mktemp)
    hdr=$("$BIN/pvfs2-xattr" -t -k user.ofs.enc.hdr "$path" 2>/dev/null || true)
    if [ "$kek" = plaintext ]; then
        "$BIN/pvfs2-cp" "$path" "$raw" >/dev/null
        actual=$(sha_file "$raw")
        if [ "$actual" = "$expect" ] && ! printf '%s' "$hdr" | grep -q OFSENC1; then
            echo "PASS plaintext $path"
            pass=$((pass+1))
        else
            echo "FAIL plaintext $path hash=$actual expect=$expect hdr=$hdr"
            fail=$((fail+1))
        fi
    else
        if ! printf '%s' "$hdr" | grep -q "OFSENC1;" || ! printf '%s' "$hdr" | grep -q "kek=$kek"; then
            echo "FAIL header $path hdr=$hdr"
            fail=$((fail+1))
            rm -f "$raw" "$got"
            continue
        fi
        "$BIN/pvfs2-cp" "$path" "$raw" >/dev/null
        if ! "$BIN/pvfs2-enc" get --kek-ring "$RING" "$path" "$got" >/dev/null; then
            echo "FAIL decrypt $path"
            fail=$((fail+1))
            rm -f "$raw" "$got"
            continue
        fi
        actual=$(sha_file "$got")
        rawsha=$(sha_file "$raw")
        if [ "$actual" != "$expect" ]; then
            echo "FAIL hash $path got=$actual expect=$expect"
            fail=$((fail+1))
        elif [ -s "$got" ] && [ "$rawsha" = "$expect" ]; then
            echo "FAIL raw equals plaintext $path"
            fail=$((fail+1))
        else
            echo "PASS encrypted $path kek=$kek"
            pass=$((pass+1))
        fi
    fi
    rm -f "$raw" "$got"
done < "$MANIFEST"

if [ "$seen" -eq 0 ]; then
    echo "FAIL empty manifest" >&2
    exit 1
fi
echo "RESULT verify pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
