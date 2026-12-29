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
[ -f "$HOME_DIR/Library/LaunchAgents/com.omnibond.orangefs-agent.plist" ] && pass "launchd agent installed" || fail "launchd agent missing"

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
launchctl bootstrap "gui/$(id -u)" "$HOME_DIR/Library/LaunchAgents/com.omnibond.orangefs-agent.plist" || true
sleep 1
if /usr/local/orangefs/bin/ofs-mount.sh mount local; then
    pass "installer mount local export"
else
    fail "installer mount"
fi
echo installed > "$MNTBASE/local/from-installer.txt"
if [ "$(cat "$MNTBASE/local/from-installer.txt")" = "installed" ]; then
    pass "write through installed mount"
else
    fail "write through installed mount"
fi

sudo /usr/local/orangefs/bin/ofs-uninstall.sh
if [ ! -e /usr/local/orangefs/bin/ofs-mac-nfs ]; then
    pass "uninstaller removed payload"
else
    fail "uninstaller left payload"
fi
if mount | grep -q "OrangeFS/local"; then
    fail "uninstaller left a mount"
else
    pass "uninstaller left no mount"
fi

echo "TOTAL PASS $PASS"
echo "TOTAL FAIL $FAIL"
[ "$FAIL" -eq 0 ]
