#!/bin/bash
# ofs-mount.sh - mount/unmount OrangeFS exports through the loopback NFSv3
# daemon (ofs-mac-nfs) using the NFS client built into macOS.
#
#   ofs-mount.sh mount [fs ...]     mount exports (default: all configured)
#   ofs-mount.sh unmount [fs ...]   unmount exports (default: all mounted)
#   ofs-mount.sh status             show daemon and mount state
#   ofs-mount.sh list               list configured export names
#   ofs-mount.sh wait               wait until the daemon is listening
#
# Runs as the logged-in user. Mount points default to ~/OrangeFS/<fs>.
set -u

CONF="${OFS_MAC_CONF:-$HOME/Library/Application Support/OrangeFS/mac-nfs.conf}"
LOG="${OFS_MAC_LOG:-$HOME/Library/Logs/OrangeFS/ofs-mac-nfs.log}"
BASE="${OFS_MAC_MOUNT_BASE:-}"
LABEL="com.omnibond.orangefs-agent"
BIN="${OFS_MAC_BIN:-/usr/local/orangefs/bin/ofs-mac-nfs}"

die() { echo "ofs-mount: $*" >&2; exit 1; }

conf_value() {
    local key="$1"
    [ -f "$CONF" ] || return 1
    sed -n "s/^[[:space:]]*${key}[[:space:]]*=[[:space:]]*//p" "$CONF" | tail -n 1 | tr -d '"'
}

if [ -z "$BASE" ]; then
    BASE="$(conf_value mount_base || true)"
fi
if [ -z "$BASE" ]; then
    BASE="$HOME/OrangeFS"
fi

exports_list() {
    if [ -x "$BIN" ] && [ -f "$CONF" ]; then
        "$BIN" --config "$CONF" --print-exports
    elif [ -f "$CONF" ]; then
        sed -n 's/^[[:space:]]*\[export[[:space:]][[:space:]]*\([^]]*\)\].*/\1/p' "$CONF" | tr -d '"' | sed 's/[[:space:]]*$//'
    else
        die "configuration $CONF not found"
    fi
}

daemon_port() {
    local p=""
    if [ -f "$LOG" ]; then
        p=$(sed -n 's/.*LISTENING 127\.0\.0\.1:\([0-9][0-9]*\).*/\1/p' "$LOG" | tail -n 1)
    fi
    if [ -z "$p" ] && [ -f "$CONF" ]; then
        p=$(sed -n 's/^[[:space:]]*listen[[:space:]]*=[[:space:]]*127\.0\.0\.1:\([0-9][0-9]*\).*/\1/p' "$CONF" | tail -n 1)
    fi
    [ -n "$p" ] && [ "$p" != "0" ] || return 1
    echo "$p"
}

wait_for_daemon() {
    local i p
    for i in $(seq 1 50); do
        p=$(daemon_port || true)
        if [ -n "$p" ] && nc -z 127.0.0.1 "$p" >/dev/null 2>&1; then
            echo "$p"
            return 0
        fi
        sleep 0.2
    done
    return 1
}

is_mounted() {
    mount | grep -q " on $1 "
}

do_mount() {
    local fs="$1" port mp
    port=$(wait_for_daemon) || die "cannot determine daemon port (is ofs-mac-nfs running?)"
    mp="$BASE/$fs"
    mkdir -p "$mp" || die "cannot create $mp"
    if is_mounted "$mp"; then
        echo "$fs already mounted at $mp"
        return 0
    fi
    # nolocks: the daemon does not implement NLM. noresvport: unprivileged
    # source ports on loopback. locallocks: flock/fcntl stay on this Mac.
    local tok_file tok export_path resv_opt
    tok_file="$(conf_value mount_token_file || true)"
    export_path="/$fs"
    if [ -n "$tok_file" ] && [ -r "$tok_file" ]; then
        tok="$(head -n 1 "$tok_file" | tr -d '[:space:]')"
        [ -n "$tok" ] && export_path="/$tok/$fs"
    fi
    if [ "$(id -u)" -eq 0 ]; then
        resv_opt="resvport"
    else
        resv_opt="noresvport"
    fi
    mount_nfs -o "nolocks,locallocks,vers=3,tcp,port=$port,mountport=$port,$resv_opt,nosuid" \
        "127.0.0.1:$export_path" "$mp" || die "mount of $fs failed"
    echo "mounted $fs at $mp (127.0.0.1:$port)"
}

do_unmount() {
    local fs="$1" mp="$BASE/$1"
    if is_mounted "$mp"; then
        umount "$mp" || diskutil unmount "$mp" || die "unmount of $fs failed"
        echo "unmounted $fs"
    else
        echo "$fs is not mounted"
    fi
    rmdir "$mp" 2>/dev/null || true
}

cmd="${1:-status}"
[ $# -gt 0 ] && shift
case "$cmd" in
    wait)
        wait_for_daemon >/dev/null || die "daemon did not start"
        echo "daemon ready"
        ;;
    mount)
        mkdir -p "$BASE"
        if [ $# -eq 0 ]; then set -- $(exports_list); fi
        for fs in "$@"; do do_mount "$fs"; done
        ;;
    unmount|umount)
        if [ $# -eq 0 ]; then
            for mp in "$BASE"/*; do
                [ -d "$mp" ] && is_mounted "$mp" && do_unmount "$(basename "$mp")"
            done
        else
            for fs in "$@"; do do_unmount "$fs"; done
        fi
        ;;
    list) exports_list ;;
    status)
        if launchctl list 2>/dev/null | grep -q "$LABEL"; then
            echo "daemon: running ($LABEL)"
        else
            echo "daemon: not loaded"
        fi
        echo "port: $(daemon_port 2>/dev/null || echo unknown)"
        echo "mount base: $BASE"
        for mp in "$BASE"/*; do
            [ -d "$mp" ] || continue
            if is_mounted "$mp"; then echo "mounted: $mp"; else echo "not mounted: $mp"; fi
        done
        ;;
    *) die "usage: ofs-mount.sh {mount|unmount|status|list|wait} [fs ...]" ;;
esac
