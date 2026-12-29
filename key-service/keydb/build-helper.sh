#!/bin/bash
# Build pvfs2-keydb from a clean OrangeFS checkout.
# Configures the tree with LMDB if it is not already configured, then builds the helper.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
OFS="$(cd "$HERE/../.." && pwd)"
cd "$OFS"
if [ ! -f pvfs2-config.h ] && [ ! -f include/pvfs2-config.h ]; then
  if [ ! -x configure ]; then
    ./prepare
  fi
  ./configure --disable-karma --with-db-backend=lmdb
fi
make -C "$HERE" OFS="$OFS" BACKEND=lmdb
echo "built $HERE/pvfs2-keydb"
