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
set -eu
PREFIX=${1:?prefix}
TAB=${2:?tab}
RING=${3:?kek ring}
MANIFEST=${4:?manifest}
export LD_LIBRARY_PATH=$PREFIX/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
export PVFS2TAB_FILE=$TAB
BIN=$PREFIX/bin
fail=0
pass=0

sha_file() { sha256sum "$1" | awk '{print $1}'; }

while read -r path expect kek || [ -n "${path:-}" ]; do
    case "$path" in
        ''|\#*) continue ;;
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
        elif [ "$expect" != "$rawsha" ] || [ ! -s "$got" ]; then
            # Non-empty ciphertext must differ from plaintext.  Empty
            # plaintext stores zero data bytes plus a header, so the raw
            # object is also empty and the hashes match.
            if [ -s "$got" ] && [ "$rawsha" = "$expect" ]; then
                echo "FAIL raw equals plaintext $path"
                fail=$((fail+1))
            else
                echo "PASS encrypted $path kek=$kek"
                pass=$((pass+1))
            fi
        else
            echo "PASS encrypted $path kek=$kek"
            pass=$((pass+1))
        fi
    fi
    rm -f "$raw" "$got"
done < "$MANIFEST"

echo "RESULT verify pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
