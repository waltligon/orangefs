#!/bin/bash
# uninstall.sh - remove the OrangeFS macOS client for the current user
# and, when run as root, the system payload.
set -u

PREFIX="${OFS_MAC_PREFIX:-/usr/local/orangefs}"
LABEL_AGENT="com.omnibond.orangefs-agent"
LABEL_MOUNT="com.omnibond.orangefs-mount"
IDENT="com.omnibond.orangefs-client"

unmount_user() {
    local home="$1" user="$2" uid
    uid="$(id -u "$user" 2>/dev/null || true)"
    if [ -n "$uid" ]; then
        launchctl bootout "gui/$uid/$LABEL_MOUNT" 2>/dev/null || true
        launchctl bootout "gui/$uid/$LABEL_AGENT" 2>/dev/null || true
    fi
    if [ -x "$PREFIX/bin/ofs-mount.sh" ]; then
        sudo -u "$user" HOME="$home" "$PREFIX/bin/ofs-mount.sh" unmount 2>/dev/null || true
    fi
    rm -f "$home/Library/LaunchAgents/$LABEL_AGENT.plist" \
          "$home/Library/LaunchAgents/$LABEL_MOUNT.plist"
}

if [ "$(id -u)" -eq 0 ]; then
    USER_NAME="$(stat -f %Su /dev/console 2>/dev/null || echo "")"
    if [ -n "$USER_NAME" ] && [ "$USER_NAME" != "root" ]; then
        USER_HOME="$(dscl . -read "/Users/$USER_NAME" NFSHomeDirectory | awk '{print $2}')"
        unmount_user "$USER_HOME" "$USER_NAME"
    fi
    rm -rf "$PREFIX"
    if [ -n "${USER_HOME:-}" ]; then
        rm -rf "$USER_HOME/Library/Application Support/OrangeFS" \
               "$USER_HOME/Library/Logs/OrangeFS"
        rmdir "$USER_HOME/OrangeFS" 2>/dev/null || true
    fi
    pkgutil --forget "$IDENT" >/dev/null 2>&1 || true
    echo "OrangeFS client uninstalled"
else
    unmount_user "$HOME" "$(id -un)"
    echo "OrangeFS user agent removed. Run with sudo to delete $PREFIX"
fi
