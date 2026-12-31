#!/bin/bash
# Build OrangeFS three times, once per compile-time security mode.
# usage: build-modes.sh [SRC] [OUTROOT]
# Installs none, key and pki under $OUTROOT/inst-{none,key,pki}.
set -eu
SRC=${1:-$(CDPATH= cd -- "$(dirname "$0")/../.." && pwd)}
OUT=${2:-/var/tmp/ofs-modes}
JOBS=${JOBS:-3}

need() { command -v "$1" >/dev/null || { echo "missing $1" >&2; exit 1; }; }
need gcc; need make; need perl; need python3

if [ ! -x "$SRC/configure" ]; then
    (cd "$SRC" && ./prepare)
fi

build_one() {
    mode=$1
    bdir=$OUT/build-$mode
    prefix=$OUT/inst-$mode
    mkdir -p "$bdir" "$prefix"
    (
        cd "$bdir"
        "$SRC/configure" --prefix="$prefix" --enable-security="$mode" --with-db-backend=lmdb
        make -j"$JOBS" BUILD_CFLAGS="-I. -I$SRC/src/common/misc -I$SRC"
        make install || true
    )
    # make install can fail on optional headers; stage the tools the tests need.
    mkdir -p "$prefix/bin" "$prefix/sbin" "$prefix/lib" "$prefix/include"
    cp -a "$bdir/src/apps/admin/"pvfs2-* "$prefix/bin/" 2>/dev/null || true
    cp "$SRC/src/apps/admin/pvfs2-genconfig" "$prefix/bin/"
    cp "$bdir/src/server/pvfs2-server" "$prefix/sbin/"
    cp -a "$bdir/lib/libpvfs2.so"* "$prefix/lib/"
    ln -sf libpvfs2.so "$prefix/lib/libpvfs2.so.2.10.0"
    cp -a "$SRC/include/"*.h "$prefix/include/"
    cp "$bdir/include/pvfs2.h" "$prefix/include/" 2>/dev/null || true
    cp "$bdir/pvfs2-config.h" "$prefix/include/"
    test -x "$prefix/sbin/pvfs2-server"
    test -x "$prefix/bin/pvfs2-enc"
    echo "built $mode at $prefix"
}

mkdir -p "$OUT"
build_one none
build_one key
build_one pki
echo "BUILD_MODES_OK $OUT"
