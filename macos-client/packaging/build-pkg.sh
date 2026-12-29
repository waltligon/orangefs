#!/bin/bash
# build-pkg.sh - build the OrangeFS macOS client installer package (.pkg).
#
#   ./build-pkg.sh [--universal] [--sign "Developer ID Installer: Org (TEAMID)"]
#
# Environment:
#   OFS_PREFIX          OrangeFS install prefix with libpvfs2 (required for --features orangefs)
#   OFS_MAC_FEATURES    cargo features (default: orangefs)
#   OFS_MAC_SIGN_PKG    optional installer identity (same as --sign)
#   OPENSSL_LIB_DIR     directory containing libcrypto
#
# Produces dist/OrangeFS-Client-<version>[-<arch>].pkg
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
CRATE="$HERE/../ofs-mac-nfs"
DIST="$HERE/dist"
VERSION="${OFS_MAC_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$CRATE/Cargo.toml" | head -n 1)}"
IDENT="com.omnibond.orangefs-client"
UNIVERSAL=0
SIGN="${OFS_MAC_SIGN_PKG:-}"
FEATURES="${OFS_MAC_FEATURES:-orangefs}"
ARCH="$(uname -m)"

while [ $# -gt 0 ]; do
    case "$1" in
        --universal) UNIVERSAL=1 ;;
        --sign) SIGN="$2"; shift ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

[ "$(uname -s)" = "Darwin" ] || echo "warning: not building on macOS" >&2

bundle_dylibs() {
    local dest="$1"
    mkdir -p "$dest"
    local candidates=()
    if [ -n "${OFS_PREFIX:-}" ]; then
        candidates+=("$OFS_PREFIX/lib/libpvfs2.dylib" "$OFS_PREFIX/lib/libpvfs2.so")
    fi
    local f
    for f in "${candidates[@]}"; do
        if [ -f "$f" ]; then
            cp "$f" "$dest/libpvfs2.dylib"
            install_name_tool -id @rpath/libpvfs2.dylib "$dest/libpvfs2.dylib" 2>/dev/null || true
            break
        fi
    done
    # Bundle OpenSSL if the binary is not using the system one.
    local crypto=""
    if [ -n "${OPENSSL_LIB_DIR:-}" ] && [ -f "$OPENSSL_LIB_DIR/libcrypto.3.dylib" ]; then
        crypto="$OPENSSL_LIB_DIR/libcrypto.3.dylib"
    elif [ -f /opt/homebrew/opt/openssl@3/lib/libcrypto.3.dylib ]; then
        crypto="/opt/homebrew/opt/openssl@3/lib/libcrypto.3.dylib"
    elif [ -f /usr/local/opt/openssl@3/lib/libcrypto.3.dylib ]; then
        crypto="/usr/local/opt/openssl@3/lib/libcrypto.3.dylib"
    fi
    if [ -n "$crypto" ]; then
        cp "$crypto" "$dest/libcrypto.3.dylib"
        install_name_tool -id @rpath/libcrypto.3.dylib "$dest/libcrypto.3.dylib" 2>/dev/null || true
    fi
}

retarget_binary() {
    local bin="$1" libdir="$2"
    if command -v otool >/dev/null 2>&1; then
        otool -L "$bin" | awk 'NR>1 {print $1}' | while read -r dep; do
            case "$dep" in
                *libpvfs2*) install_name_tool -change "$dep" @rpath/libpvfs2.dylib "$bin" ;;
                *libcrypto*) install_name_tool -change "$dep" @rpath/libcrypto.3.dylib "$bin" ;;
            esac
        done
        install_name_tool -add_rpath @executable_path/../lib "$bin" 2>/dev/null || true
        if [ -f "$libdir/libpvfs2.dylib" ]; then
            otool -L "$libdir/libpvfs2.dylib" | awk 'NR>1 {print $1}' | while read -r dep; do
                case "$dep" in
                    *libcrypto*) install_name_tool -change "$dep" @rpath/libcrypto.3.dylib "$libdir/libpvfs2.dylib" ;;
                esac
            done
        fi
    fi
}

cd "$CRATE"
if [ "$UNIVERSAL" = 1 ]; then
    rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
    cargo build --release --features "$FEATURES" --target aarch64-apple-darwin
    cargo build --release --features "$FEATURES" --target x86_64-apple-darwin
    mkdir -p target/universal
    lipo -create -output target/universal/ofs-mac-nfs \
        target/aarch64-apple-darwin/release/ofs-mac-nfs \
        target/x86_64-apple-darwin/release/ofs-mac-nfs
    BIN=target/universal/ofs-mac-nfs
    ARCH=universal
else
    cargo build --release --features "$FEATURES"
    BIN=target/release/ofs-mac-nfs
fi

ROOT="$DIST/pkgroot"
SCRIPTS="$DIST/pkgscripts"
rm -rf "$ROOT" "$SCRIPTS"
mkdir -p "$ROOT/usr/local/orangefs/bin" "$ROOT/usr/local/orangefs/lib" \
         "$ROOT/usr/local/orangefs/share" "$SCRIPTS"
install -m 0755 "$BIN" "$ROOT/usr/local/orangefs/bin/ofs-mac-nfs"
install -m 0755 "$HERE/ofs-mount.sh" "$ROOT/usr/local/orangefs/bin/ofs-mount.sh"
install -m 0755 "$HERE/uninstall.sh" "$ROOT/usr/local/orangefs/bin/ofs-uninstall.sh"
install -m 0644 "$HERE/com.omnibond.orangefs-agent.plist" "$ROOT/usr/local/orangefs/share/"
install -m 0644 "$HERE/com.omnibond.orangefs-mount.plist" "$ROOT/usr/local/orangefs/share/"
install -m 0644 "$HERE/mac-nfs.conf.example" "$ROOT/usr/local/orangefs/share/"
if [ "$FEATURES" = "orangefs" ] || echo "$FEATURES" | grep -q orangefs; then
    bundle_dylibs "$ROOT/usr/local/orangefs/lib"
    retarget_binary "$ROOT/usr/local/orangefs/bin/ofs-mac-nfs" "$ROOT/usr/local/orangefs/lib"
fi
# launchd refuses a linker-signed binary (OS_REASON_CODESIGNING). An
# ad-hoc signature is enough for a local install; Developer ID signing
# stays optional and replaces this when SIGN_IDENTITY is set.
if command -v codesign >/dev/null 2>&1; then
    SIGN_ID="${SIGN_IDENTITY:--}"
    for f in "$ROOT/usr/local/orangefs/lib/"*.dylib "$ROOT/usr/local/orangefs/bin/ofs-mac-nfs"; do
        [ -f "$f" ] || continue
        codesign --force --sign "$SIGN_ID" "$f"
    done
fi

cat > "$SCRIPTS/postinstall" <<'EOF'
#!/bin/bash
set -u
USER_NAME="$(stat -f %Su /dev/console)"
[ "$USER_NAME" = "root" ] && exit 0
USER_HOME="$(dscl . -read "/Users/$USER_NAME" NFSHomeDirectory | awk '{print $2}')"
USER_UID="$(id -u "$USER_NAME")"
APP="$USER_HOME/Library/Application Support/OrangeFS"
mkdir -p "$APP" "$USER_HOME/Library/LaunchAgents" "$USER_HOME/Library/Logs/OrangeFS" "$USER_HOME/OrangeFS"
if [ ! -f "$APP/mac-nfs.conf" ]; then
    sed "s|__HOME__|$USER_HOME|g" /usr/local/orangefs/share/mac-nfs.conf.example > "$APP/mac-nfs.conf"
fi
sed "s|__HOME__|$USER_HOME|g" /usr/local/orangefs/share/com.omnibond.orangefs-agent.plist \
    > "$USER_HOME/Library/LaunchAgents/com.omnibond.orangefs-agent.plist"
sed "s|__HOME__|$USER_HOME|g" /usr/local/orangefs/share/com.omnibond.orangefs-mount.plist \
    > "$USER_HOME/Library/LaunchAgents/com.omnibond.orangefs-mount.plist"
chown -R "$USER_NAME" "$APP" "$USER_HOME/Library/Logs/OrangeFS" "$USER_HOME/OrangeFS" \
    "$USER_HOME/Library/LaunchAgents/com.omnibond.orangefs-agent.plist" \
    "$USER_HOME/Library/LaunchAgents/com.omnibond.orangefs-mount.plist"
launchctl bootout "gui/$USER_UID/com.omnibond.orangefs-mount" 2>/dev/null || true
launchctl bootout "gui/$USER_UID/com.omnibond.orangefs-agent" 2>/dev/null || true
launchctl bootstrap "gui/$USER_UID" "$USER_HOME/Library/LaunchAgents/com.omnibond.orangefs-agent.plist" || true
launchctl bootstrap "gui/$USER_UID" "$USER_HOME/Library/LaunchAgents/com.omnibond.orangefs-mount.plist" || true
# Best-effort auto-mount; the mount agent also retries.
sudo -u "$USER_NAME" HOME="$USER_HOME" /usr/local/orangefs/bin/ofs-mount.sh mount || true
exit 0
EOF
chmod 0755 "$SCRIPTS/postinstall"

cat > "$SCRIPTS/preinstall" <<'EOF'
#!/bin/bash
# Stop a previous install so the new payload can replace the binary.
USER_NAME="$(stat -f %Su /dev/console 2>/dev/null || echo "")"
if [ -n "$USER_NAME" ] && [ "$USER_NAME" != "root" ]; then
    USER_UID="$(id -u "$USER_NAME")"
    launchctl bootout "gui/$USER_UID/com.omnibond.orangefs-mount" 2>/dev/null || true
    launchctl bootout "gui/$USER_UID/com.omnibond.orangefs-agent" 2>/dev/null || true
fi
exit 0
EOF
chmod 0755 "$SCRIPTS/preinstall"

mkdir -p "$DIST"
PKG="$DIST/OrangeFS-Client-$VERSION-$ARCH.pkg"
if command -v pkgbuild >/dev/null 2>&1; then
    ARGS=(--root "$ROOT" --scripts "$SCRIPTS" --identifier "$IDENT" --version "$VERSION" --install-location /)
    [ -n "$SIGN" ] && ARGS+=(--sign "$SIGN")
    pkgbuild "${ARGS[@]}" "$PKG"
    echo "built $PKG"
else
    tar -C "$DIST" -czf "$DIST/OrangeFS-Client-$VERSION-$ARCH-pkgroot.tar.gz" pkgroot pkgscripts
    echo "pkgbuild not available; wrote $DIST/OrangeFS-Client-$VERSION-$ARCH-pkgroot.tar.gz"
fi
