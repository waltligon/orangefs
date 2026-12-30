# compat.sh - portable helpers for the Mac client suites.
# Source from bash scripts. Works with macOS /bin/bash 3.2 and Linux bash.

ofs_ncpu() {
    if command -v nproc >/dev/null 2>&1; then
        nproc
    elif command -v sysctl >/dev/null 2>&1; then
        sysctl -n hw.ncpu
    else
        echo 2
    fi
}

ofs_server_pids() {
    if command -v pidof >/dev/null 2>&1; then
        pidof pvfs2-server 2>/dev/null || true
    else
        pgrep -x pvfs2-server 2>/dev/null || true
    fi
}

ofs_sed_inplace() {
    # usage: ofs_sed_inplace 's/a/b/' file
    if sed --version >/dev/null 2>&1; then
        sed -i "$@"
    else
        sed -i '' "$@"
    fi
}

ofs_lib_path_export() {
    local prefix="$1"
    if [ "$(uname -s)" = "Darwin" ]; then
        export DYLD_LIBRARY_PATH="$prefix/lib:${DYLD_LIBRARY_PATH:-}"
    else
        export LD_LIBRARY_PATH="$prefix/lib:${LD_LIBRARY_PATH:-}"
    fi
}

ofs_sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

ofs_stat_mode() {
    stat -f %Lp "$1" 2>/dev/null || stat -c %a "$1"
}

ofs_stat_uid() {
    stat -f %u "$1" 2>/dev/null || stat -c %u "$1"
}

ofs_mounted() {
    local mnt="$1" real
    real="$(cd "$mnt" 2>/dev/null && pwd -P || printf '%s' "$mnt")"
    mount | grep -Eq " on (${mnt}|${real}) "
}

ofs_unmount() {
    local mnt="$1" real i
    real="$(cd "$mnt" 2>/dev/null && pwd -P || printf '%s' "$mnt")"
    if ofs_mounted "$mnt"; then
        umount "$mnt" 2>/dev/null || umount "$real" 2>/dev/null \
            || diskutil unmount force "$mnt" 2>/dev/null \
            || umount -f "$mnt" 2>/dev/null || true
    fi
    for i in 1 2 3 4 5 6 7 8 9 10; do
        ofs_mounted "$mnt" || return 0
        sleep 0.2
    done
}

ofs_mount_nfs() {
    local port="$1" export_name="$2" mnt="$3"
    mkdir -p "$mnt"
    mount_nfs -o nolocks,locallocks,vers=3,tcp,port="$port",mountport="$port",noresvport,nosuid \
        "127.0.0.1:/$export_name" "$mnt"
}

ofs_wait_listen() {
    local log="$1" port="$2" pid="$3" i
    for i in $(seq 1 50); do
        if grep -q "LISTENING 127.0.0.1:$port" "$log" 2>/dev/null; then
            return 0
        fi
        if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then
            return 1
        fi
        sleep 0.2
    done
    return 1
}
