#!/bin/bash
# Inspect raw OrangeFS storage after a Windows write.
# Run on the server host, against the none-mode tab.
#
#   ./verify-raw-storage.sh TAB KEK_RING OFS_PATH EXPECTED_PLAINTEXT_FILE
set -eu
TAB=${1:?tab}
RING=${2:?kek ring}
OFS=${3:?ofs path}
PLAIN=${4:?expected plaintext file}
export PVFS2TAB_FILE=$TAB
PREFIX_BIN=$(dirname "$0")

hdr=$(pvfs2-getxattr "$OFS" user.ofs.enc.hdr 2>/dev/null || true)
if [ -z "$hdr" ]; then
    # Some builds ship the helper under a different name.
    hdr=$(pvfs2-viewxattr "$OFS" user.ofs.enc.hdr 2>/dev/null || true)
fi
echo "header=$hdr"
case "$hdr" in
    OFSENC1\;*) ;;
    *) echo "FAIL missing user.ofs.enc.hdr" >&2; exit 1 ;;
esac

raw=$(mktemp)
got=$(mktemp)
pvfs2-cat "$OFS" > "$raw" 2>/dev/null || pvfs2-get "$OFS" "$raw"
if cmp -s "$raw" "$PLAIN"; then
    echo "FAIL raw bytes match the plaintext" >&2
    exit 1
fi
echo "raw-differs=yes raw-bytes=$(wc -c < "$raw")"
pvfs2-enc get --kek-ring "$RING" "$OFS" "$got"
if ! cmp -s "$got" "$PLAIN"; then
    echo "FAIL pvfs2-enc get did not return the expected plaintext" >&2
    exit 1
fi
echo "pvfs2-enc-get=match"
rm -f "$raw" "$got"
