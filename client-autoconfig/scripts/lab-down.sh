#!/bin/bash
set -u
ROOT=${1:-/tmp/ofs-lab}
for f in server.pid idp.pid enroll.pid ldap/slapd.pid sidecar.pid; do
  if [ -f "$ROOT/$f" ]; then
    kill "$(cat "$ROOT/$f")" 2>/dev/null || true
  fi
done
sleep 0.5
echo "lab stopped: $ROOT"
