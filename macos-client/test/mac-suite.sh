#!/bin/bash
# mac-suite.sh - full OrangeFS Mac client suite. Run on a real Mac.
# Does not use GitHub Actions.
#
#   bash macos-client/test/mac-suite.sh
#
# Builds libpvfs2 and ofs-mac-nfs, starts a local pvfs2-server, mounts
# with mount_nfs, runs the live POSIX suite, the mixed encryption checks,
# every security mode through mount_nfs, builds the .pkg and .dmg, then
# installs, mounts, and uninstalls.
#
# Optional:
#   OFS_MAC_SKIP_SERVER=1   use an already running server from PVFS2TAB_FILE
#   OFS_PREFIX              install prefix (default: <repo>/opt-orangefs)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
PREFIX="${OFS_PREFIX:-$ROOT/opt-orangefs}"
ARCH="$(uname -m)"
# shellcheck source=compat.sh
. "$HERE/compat.sh"

if [ "$(uname -s)" != "Darwin" ]; then
    echo "mac-suite.sh must run on macOS (mount_nfs, pkg, dmg)." >&2
    echo "On this VM run: bash macos-client/test/vm-suite.sh" >&2
    exit 2
fi

# A previous run can leave a loopback NFS mount whose daemon is gone.
# mkdir and umount then wait in U state until that daemon is back.
for mnt in /tmp/ofs-mac-mnt; do
    if mount | grep -q " on $mnt "; then
        port="$(nfsstat -m | awk -v m="$mnt" '$0 ~ m {getline; getline; getline; if (match($0, /port=[0-9]+/)) print substr($0, RSTART+5, RLENGTH-5)}')"
        if [ -n "$port" ] && [ -x "$ROOT/macos-client/ofs-mac-nfs/target/release/ofs-mac-nfs" ] && [ -f /tmp/ofs-mac-ci/pvfs2tab ]; then
            cat > /tmp/ofs-recover.conf <<EOF
listen = 127.0.0.1:$port
uid = $(id -u)
gid = $(id -g)
client_key = /tmp/ofs-mac-ci/keys/clientkey.pem
issuer_host = $(hostname)
io_threads = 1
[export fs1]
backend = orangefs
tabfile = /tmp/ofs-mac-ci/pvfs2tab
fs = /mnt/orangefs
EOF
            DYLD_LIBRARY_PATH="$ROOT/opt-orangefs/lib" "$ROOT/macos-client/ofs-mac-nfs/target/release/ofs-mac-nfs" --config /tmp/ofs-recover.conf >/tmp/ofs-recover.log 2>&1 &
            recpid=$!
            sleep 1
            umount "$mnt" 2>/dev/null || true
            kill "$recpid" 2>/dev/null || true
        fi
    fi
done

echo "== dependencies"
if ! command -v brew >/dev/null 2>&1; then
    echo "Homebrew is required" >&2
    exit 1
fi
brew list openssl@3 >/dev/null 2>&1 || brew install openssl@3
brew list berkeley-db >/dev/null 2>&1 || brew install berkeley-db
brew list autoconf >/dev/null 2>&1 || brew install autoconf automake libtool pkg-config
brew list openldap >/dev/null 2>&1 || brew install openldap
command -v rustc >/dev/null 2>&1 || { echo "Rust is required" >&2; exit 1; }
command -v rsync >/dev/null 2>&1 || brew install rsync

SSL="$(brew --prefix openssl@3)"
DB="$(brew --prefix berkeley-db)"
LDAP="$(brew --prefix openldap)"
export OPENSSL_LIB_DIR="$SSL/lib"
export OPENSSL_INCLUDE_DIR="$SSL/include"
export PATH="$HOME/.cargo/bin:/opt/homebrew/opt/libtool/libexec/gnubin:$PATH"

echo "== build OrangeFS client and server ($ARCH)"
cd "$ROOT"
./prepare
./configure --prefix="$PREFIX" --enable-shared --enable-security=key \
    --disable-usrint --disable-olib --disable-karma --with-ssl="$SSL" \
    CPPFLAGS="-I${SSL}/include -I${DB}/include" \
    LDFLAGS="-L${SSL}/lib -L${DB}/lib"
make -j"$(ofs_ncpu)"
make install

echo "== build ofs-mac-nfs"
cd "$ROOT/macos-client/ofs-mac-nfs"
OFS_PREFIX="$PREFIX" OFS_SRC="$ROOT" cargo build --release --features orangefs
OFS_PREFIX="$PREFIX" OFS_SRC="$ROOT" cargo test --release --features orangefs --test nfs_e2e -- --nocapture

if [ "${OFS_MAC_SKIP_SERVER:-}" != 1 ]; then
    echo "== start OrangeFS server"
    export OFS_PREFIX="$PREFIX"
    eval "$("$HERE/setup-orangefs.sh" | awk -F= '/^(PVFS2TAB_FILE|OFS_CLIENT_KEY|OFS_ISSUER_HOST)=/ { print "export " $0 }')"
fi

export OFS_MAC_BIN="$ROOT/macos-client/ofs-mac-nfs/target/release/ofs-mac-nfs"
export OFS_PREFIX="$PREFIX"
export DYLD_LIBRARY_PATH="$PREFIX/lib:${OPENSSL_LIB_DIR}:${DYLD_LIBRARY_PATH:-}"
export OFS_FS="${OFS_FS:-/mnt/orangefs}"
export PVFS2TAB_FILE OFS_CLIENT_KEY OFS_ISSUER_HOST

echo "== live mount_nfs, POSIX, and mixed encryption"
bash "$HERE/macos-live.sh"

echo "== encrypted fault, recovery, and two-bridge checks"
(
    cd "$ROOT/macos-client/ofs-mac-nfs"
    OFS_ENC_FAULTS=1 OFS_PREFIX="$PREFIX" OFS_SRC="$ROOT" cargo build --release --features orangefs
)
OFS_MAC_BIN="$ROOT/macos-client/ofs-mac-nfs/target/release/ofs-mac-nfs" bash "$HERE/enc-recovery.sh"

echo "== security modes, signing algorithms, and mixed encryption through mount_nfs"
export OFS_PREFIX="$PREFIX"
export OFS_LDAP_PREFIX="$LDAP"
bash "$HERE/mac-security-live.sh"

echo "== package"
export OFS_PREFIX_KEY="$PREFIX"
export OFS_PREFIX_NONE="$ROOT/opt-orangefs-none"
export OFS_PREFIX_PKI="$ROOT/opt-orangefs-pki"
export OFS_SRC="$ROOT"
bash "$ROOT/macos-client/packaging/build-pkg.sh"
bash "$ROOT/macos-client/packaging/build-dmg.sh"
PKG="$(ls "$ROOT/macos-client/packaging/dist/OrangeFS-Client-"*.pkg | head -n 1)"
DMG="$(ls "$ROOT/macos-client/packaging/dist/OrangeFS-Client-"*.dmg | head -n 1)"
echo "pkg: $PKG"
echo "dmg: $DMG"

echo "== install, mount, uninstall"
unset DYLD_LIBRARY_PATH
bash "$HERE/installer-test.sh" "$PKG"

echo "MAC SUITE DONE"
