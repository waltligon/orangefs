#!/bin/bash
# build-pkg.sh - build the OrangeFS macOS client installer package (.pkg).
#
#   ./build-pkg.sh [--universal] [--sign "Developer ID Installer: Org (TEAMID)"]
#
# Produces dist/OrangeFS-Client-<version>.pkg. Without --sign the package is
# unsigned (fine for local testing; distribution needs signing and
# notarization, see README.md).
#
# The payload installs:
#   /usr/local/orangefs/bin/ofs-mac-nfs
#   /usr/local/orangefs/bin/ofs-mount.sh
#   /usr/local/orangefs/share/com.omnibond.orangefs-agent.plist
#   /usr/local/orangefs/share/mac-nfs.conf.example
# The postinstall script (run as the installing user via the package's
# per-user postinstall) registers the launchd user agent. No kernel
# extension, no macFUSE, no system daemon.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
CRATE="$HERE/../ofs-mac-nfs"
DIST="$HERE/dist"
VERSION="${OFS_MAC_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$CRATE/Cargo.toml" | head -n 1)}"
IDENT="com.omnibond.orangefs-client"
UNIVERSAL=0
SIGN=""
FEATURES="${OFS_MAC_FEATURES:-orangefs}"

while [ $# -gt 0 ]; do
    case "$1" in
        --universal) UNIVERSAL=1 ;;
        --sign) SIGN="$2"; shift ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

[ "$(uname -s)" = "Darwin" ] || echo "warning: not building on macOS; producing a package layout only if pkgbuild exists" >&2

cd "$CRATE"
if [ "$UNIVERSAL" = 1 ]; then
    cargo build --release --features "$FEATURES" --target aarch64-apple-darwin
    cargo build --release --features "$FEATURES" --target x86_64-apple-darwin
    mkdir -p target/universal
    lipo -create -output target/universal/ofs-mac-nfs \
        target/aarch64-apple-darwin/release/ofs-mac-nfs \
        target/x86_64-apple-darwin/release/ofs-mac-nfs
    BIN=target/universal/ofs-mac-nfs
else
    cargo build --release --features "$FEATURES"
    BIN=target/release/ofs-mac-nfs
fi

ROOT="$DIST/pkgroot"
SCRIPTS="$DIST/pkgscripts"
rm -rf "$ROOT" "$SCRIPTS"
mkdir -p "$ROOT/usr/local/orangefs/bin" "$ROOT/usr/local/orangefs/share" "$SCRIPTS"
install -m 0755 "$BIN" "$ROOT/usr/local/orangefs/bin/ofs-mac-nfs"
install -m 0755 "$HERE/ofs-mount.sh" "$ROOT/usr/local/orangefs/bin/ofs-mount.sh"
install -m 0644 "$HERE/com.omnibond.orangefs-agent.plist" "$ROOT/usr/local/orangefs/share/"
install -m 0644 "$HERE/mac-nfs.conf.example" "$ROOT/usr/local/orangefs/share/"

cat > "$SCRIPTS/postinstall" <<'EOF'
#!/bin/bash
# Runs after payload install. Sets up the per-user launchd agent for the
# user who is logged in at the console (the installer itself runs as root,
# but the agent and mounts are per-user and never need root afterwards).
set -u
USER_NAME="$(stat -f %Su /dev/console)"
[ "$USER_NAME" = "root" ] && exit 0
USER_HOME="$(dscl . -read "/Users/$USER_NAME" NFSHomeDirectory | awk '{print $2}')"
USER_UID="$(id -u "$USER_NAME")"
APP="$USER_HOME/Library/Application Support/OrangeFS"
mkdir -p "$APP" "$USER_HOME/Library/LaunchAgents" "$USER_HOME/Library/Logs/OrangeFS" "$USER_HOME/OrangeFS"
[ -f "$APP/mac-nfs.conf" ] || cp /usr/local/orangefs/share/mac-nfs.conf.example "$APP/mac-nfs.conf"
sed "s|__HOME__|$USER_HOME|g" /usr/local/orangefs/share/com.omnibond.orangefs-agent.plist \
    > "$USER_HOME/Library/LaunchAgents/com.omnibond.orangefs-agent.plist"
chown -R "$USER_NAME" "$APP" "$USER_HOME/Library/Logs/OrangeFS" "$USER_HOME/OrangeFS" \
    "$USER_HOME/Library/LaunchAgents/com.omnibond.orangefs-agent.plist"
launchctl bootout "gui/$USER_UID/com.omnibond.orangefs-agent" 2>/dev/null || true
launchctl bootstrap "gui/$USER_UID" "$USER_HOME/Library/LaunchAgents/com.omnibond.orangefs-agent.plist" || true
exit 0
EOF
chmod 0755 "$SCRIPTS/postinstall"

mkdir -p "$DIST"
PKG="$DIST/OrangeFS-Client-$VERSION.pkg"
if command -v pkgbuild >/dev/null 2>&1; then
    ARGS=(--root "$ROOT" --scripts "$SCRIPTS" --identifier "$IDENT" --version "$VERSION" --install-location /)
    [ -n "$SIGN" ] && ARGS+=(--sign "$SIGN")
    pkgbuild "${ARGS[@]}" "$PKG"
    echo "built $PKG"
else
    tar -C "$DIST" -czf "$DIST/OrangeFS-Client-$VERSION-pkgroot.tar.gz" pkgroot pkgscripts
    echo "pkgbuild not available; wrote $DIST/OrangeFS-Client-$VERSION-pkgroot.tar.gz"
fi
