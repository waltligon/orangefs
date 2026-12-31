#!/bin/bash
# Run the OFSENC1 store suite against the three live modes.
# usage: run-linux-enc-suite.sh WORKDIR
set -eu
WORKDIR=${1:?WORKDIR}
ROOT=$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)
OUTROOT=${OUTROOT:-/var/tmp/ofs-modes}
RING=$WORKDIR/client-secrets/enc/kek.ring
fail=0
run_one() {
    mode=$1
    mnt=$2
    prefix=$OUTROOT/inst-$mode
    echo "===== suite $mode ====="
    unset PVFS2KEY_FILE PVFS2CERT_FILE || true
    if [ "$mode" = key ]; then
        export PVFS2KEY_FILE=$WORKDIR/keys/linux-client.pem
    elif [ "$mode" = pki ]; then
        export PVFS2CERT_FILE=$WORKDIR/client-secrets/pki/ofs-admin.pem
        export PVFS2KEY_FILE=$WORKDIR/client-secrets/pki/ofs-admin.key
        # Keep a caller-supplied second identity.  Otherwise use the first
        # issued client certificate other than ofs-admin and SYSTEM.
        if [ -z "${OFS_IO_PERM_CERT:-}" ] || [ -z "${OFS_IO_PERM_KEY:-}" ]; then
            perm_cert=""
            perm_key=""
            for pem in "$WORKDIR/client-secrets/pki"/*.pem; do
                [ -f "$pem" ] || continue
                base=$(basename "$pem" .pem)
                case "$base" in
                    ofs-admin|SYSTEM|ca) continue ;;
                esac
                key="$WORKDIR/client-secrets/pki/$base.key"
                if [ -f "$key" ]; then
                    perm_cert=$pem
                    perm_key=$key
                    break
                fi
            done
            if [ -z "$perm_cert" ]; then
                echo "no second pki client certificate in $WORKDIR/client-secrets/pki" >&2
                exit 1
            fi
            export OFS_IO_PERM_CERT=$perm_cert
            export OFS_IO_PERM_KEY=$perm_key
        fi
    fi
    if ! bash "$ROOT/test/security-regress/ofs-enc-store-smoke.sh" \
        "$prefix" "$mnt" "$WORKDIR/$mode/tab" "$RING"; then
        fail=$((fail+1))
    fi
}
run_one none /mnt/ofs-live-none
run_one key /mnt/ofs-live-key
run_one pki /mnt/ofs-live-pki
echo "SUITE_MODES fail=$fail"
[ "$fail" -eq 0 ]
