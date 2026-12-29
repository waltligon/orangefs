#!/bin/bash
# installer-test.sh - install the .pkg, mount a local export, uninstall.
set -u
PASS=0
FAIL=0
pass() { echo "PASS $*"; PASS=$((PASS+1)); }
fail() { echo "FAIL $*"; FAIL=$((FAIL+1)); }

PKG="${1:-}"
[ -n "$PKG" ] && [ -f "$PKG" ] || { echo "usage: installer-test.sh <pkg>"; exit 2; }

HOME_DIR="${HOME}"
CONF="$HOME_DIR/Library/Application Support/OrangeFS/mac-nfs.conf"
LOCAL="$HOME_DIR/ofs-installer-local"
MNTBASE="$HOME_DIR/OrangeFS"
AGENT="$HOME_DIR/Library/LaunchAgents/com.omnibond.orangefs-agent.plist"
MOUNT_AGENT="$HOME_DIR/Library/LaunchAgents/com.omnibond.orangefs-mount.plist"
LOGDIR="$HOME_DIR/Library/Logs/OrangeFS"

cleanup_mounts() {
    /usr/local/orangefs/bin/ofs-mount.sh unmount >/dev/null 2>&1 || true
}
trap cleanup_mounts EXIT

sudo installer -pkg "$PKG" -target /
if [ -x /usr/local/orangefs/bin/ofs-mac-nfs ]; then
    pass "pkg installed ofs-mac-nfs"
else
    fail "pkg install"
    echo "TOTAL PASS $PASS"; echo "TOTAL FAIL $FAIL"; exit 1
fi
[ -x /usr/local/orangefs/bin/ofs-mount.sh ] && pass "pkg installed ofs-mount.sh" || fail "ofs-mount.sh missing"
[ -x /usr/local/orangefs/bin/ofs-uninstall.sh ] && pass "pkg installed uninstaller" || fail "uninstaller missing"
[ -f /usr/local/orangefs/share/mac-nfs.conf.example ] && pass "pkg installed sample config" || fail "sample config missing"
[ -f /usr/local/orangefs/lib/key/libpvfs2.dylib ] && pass "pkg bundled key libpvfs2" || fail "key libpvfs2 missing from pkg"
[ -f /usr/local/orangefs/lib/none/libpvfs2.dylib ] && pass "pkg bundled none libpvfs2" || fail "none libpvfs2 missing from pkg"
[ -f /usr/local/orangefs/lib/pki/libpvfs2.dylib ] && pass "pkg bundled pki libpvfs2" || fail "pki libpvfs2 missing from pkg"
if otool -L /usr/local/orangefs/bin/ofs-mac-nfs-key /usr/local/orangefs/lib/key/libpvfs2.dylib /usr/local/orangefs/lib/key/libssl.3.dylib /usr/local/orangefs/lib/key/libcrypto.3.dylib | awk '/^\t/ {print}' | grep -E '/opt/homebrew|/usr/local/opt|opt-orangefs'; then
    fail "bundled binary depends on a build or Homebrew path"
else
    pass "bundled binaries have no Homebrew or build-path dependencies"
fi
[ -f "$AGENT" ] && pass "launchd agent installed" || fail "launchd agent missing"
[ -f "$MOUNT_AGENT" ] && pass "launchd mount agent installed" || fail "launchd mount agent missing"
[ -f "$CONF" ] && pass "installer wrote user config" || fail "user config missing"

mkdir -p "$LOCAL"
# Point the installed config at a local directory so the installer test
# does not depend on a live OrangeFS mount path under the agent.
mkdir -p "$(dirname "$CONF")"
cat > "$CONF" <<EOF
listen = 127.0.0.1:20490
mount_base = $MNTBASE
[export local]
backend = local
path = $LOCAL
EOF

launchctl bootout "gui/$(id -u)/com.omnibond.orangefs-mount" 2>/dev/null || true
launchctl bootout "gui/$(id -u)/com.omnibond.orangefs-agent" 2>/dev/null || true
if launchctl bootstrap "gui/$(id -u)" "$AGENT"; then
    pass "launchd start of ofs-mac-nfs agent"
else
    fail "launchd start"
fi
launchctl bootstrap "gui/$(id -u)" "$MOUNT_AGENT" 2>/dev/null || true
sleep 1
if /usr/local/orangefs/bin/ofs-mount.sh wait; then
    pass "launchd daemon is listening"
else
    fail "launchd daemon did not listen"
    cat "$LOGDIR/ofs-mac-nfs.log" 2>/dev/null || true
fi
if /usr/local/orangefs/bin/ofs-mount.sh mount local; then
    pass "installer mount local export"
else
    fail "installer mount"
fi
if mount | grep -q "OrangeFS/local"; then
    pass "auto-mount path is mounted"
else
    fail "auto-mount path is not mounted"
fi
echo installed > "$MNTBASE/local/from-installer.txt"
if [ "$(cat "$MNTBASE/local/from-installer.txt")" = "installed" ]; then
    pass "write through installed mount"
else
    fail "write through installed mount"
fi

# Each bundled mode must load without DYLD_LIBRARY_PATH.
for mode in none key pki; do
    conf="/tmp/ofs-install-$mode.conf"
    cat > "$conf" <<EOF
listen = 127.0.0.1:0
security = $mode
[export local]
backend = local
path = $LOCAL
EOF
    if env -u DYLD_LIBRARY_PATH /usr/local/orangefs/bin/ofs-mac-nfs --config "$conf" --print-exports | grep -q local; then
        pass "installed package selects $mode"
    else
        fail "installed package $mode binary"
    fi
done

sudo /usr/local/orangefs/bin/ofs-uninstall.sh
if [ ! -e /usr/local/orangefs ]; then
    pass "uninstaller removed payload"
else
    fail "uninstaller left payload"
fi
if mount | grep -q "OrangeFS/local"; then
    fail "uninstaller left a mount"
else
    pass "uninstaller left no mount"
fi
if [ ! -e "$AGENT" ] && [ ! -e "$MOUNT_AGENT" ]; then
    pass "uninstaller removed launchd agents"
else
    fail "uninstaller left launchd agents"
fi
if pkgutil --pkg-info com.omnibond.orangefs-client >/dev/null 2>&1; then
    fail "uninstaller left package receipt"
else
    pass "uninstaller forgot package receipt"
fi
if pgrep -f /usr/local/orangefs/bin/ofs-mac-nfs >/dev/null 2>&1; then
    fail "uninstaller left ofs-mac-nfs running"
else
    pass "uninstaller left no daemon"
fi

echo "TOTAL PASS $PASS"
echo "TOTAL FAIL $FAIL"
[ "$FAIL" -eq 0 ]
