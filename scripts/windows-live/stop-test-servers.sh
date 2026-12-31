#!/bin/bash
# Stop servers, and slapd if this workdir started one.
# usage: stop-test-servers.sh WORKDIR
set -eu
WORKDIR=${1:?WORKDIR}
for mode in none key pki; do
    pidf=$WORKDIR/$mode/server.pid
    if [ -s "$pidf" ]; then
        pid=$(cat "$pidf")
        if kill -0 "$pid" 2>/dev/null; then
            kill "$pid" || true
        fi
        rm -f "$pidf"
    fi
done
if [ -s "$WORKDIR/ldap/slapd.pid" ]; then
    pid=$(cat "$WORKDIR/ldap/slapd.pid")
    if kill -0 "$pid" 2>/dev/null; then
        kill "$pid" || true
    fi
    rm -f "$WORKDIR/ldap/slapd.pid"
fi
echo "stopped servers under $WORKDIR"
