#!/bin/bash
# Revocation through the real sidecar from feat/revocation-sidecar.
# The sidecar sources are read from that branch into a temporary directory;
# the branch itself is not modified.
set -euo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
REPO=$(cd "$HERE/.." && pwd)
ROOT=${E2E_ROOT:-/tmp/ofs-lab-sidecar}
SIDE=$ROOT/sidecar-src
PASS=0
FAIL=0
res() {
  if [ "$3" = "$2" ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-68s expect=%-6s got=%s\n" "$r" "$1" "$2" "$3"
}

"$HERE/scripts/lab-down.sh" "$ROOT" >/dev/null 2>&1 || true
IDP_PORT=${SIDECAR_IDP_PORT:-9310} ENROLL_PORT=${SIDECAR_ENROLL_PORT:-9311} \
  LDAP_PORT=${SIDECAR_LDAP_PORT:-3646} OFS_PORT=${SIDECAR_OFS_PORT:-3647} \
  "$HERE/scripts/lab-up.sh" "$ROOT" >/dev/null

rm -rf "$SIDE"
mkdir -p "$SIDE"
git -C "$REPO" archive origin/feat/revocation-sidecar revocation-sidecar | tar -x -C "$SIDE"
(cd "$SIDE/revocation-sidecar" && cargo build --offline >/dev/null 2>&1 || cargo build >/dev/null)

JOIN=$(awk '/Join URL:/{print $3}' "$ROOT/JOIN.txt")
export ORANGEFS_AGENT_STATE=$ROOT/agent
export ORANGEFS_IDP=http://127.0.0.1:${SIDECAR_IDP_PORT:-9310}
mkdir -p "$ORANGEFS_AGENT_STATE"
echo '{ "min_security_mode": "pki", "allow_user_join": true, "trust_anchors": [] }' > "$ORANGEFS_AGENT_STATE/policy.json"
"$HERE/target/debug/orangefs-client" join "$JOIN" --headless > "$ROOT/join.json"
CERT=$(find "$ROOT/agent/certs" -name orangefs-cert.pem | head -1)
KEY=$(find "$ROOT/agent/users" -name device.key | head -1)
export PVFS2TAB_FILE=$ROOT/tab
export LD_LIBRARY_PATH=${OFS_PREFIX:-/opt/ofs-pki}/lib
# open the root for the leased uid
PVFS2CERT_FILE=$ROOT/enroll/ca.pem PVFS2KEY_FILE=$ROOT/enroll/ca.key \
  ${OFS_PREFIX:-/opt/ofs-pki}/bin/pvfs2-chmod 1777 "$ROOT/mnt" >/dev/null 2>&1 || true
as_user() { PVFS2CERT_FILE=$CERT PVFS2KEY_FILE=$KEY "$@"; }
res "I/O before sidecar revocation" ok "$(as_user ${OFS_PREFIX:-/opt/ofs-pki}/bin/pvfs2-mkdir "$ROOT/mnt/s" >/dev/null 2>&1 && echo ok || echo deny)"

cat > "$ROOT/sidecar.toml" <<EOF
revoked_key_ids_file = "$ROOT/revoked-kids"
server_pid_file = "$ROOT/server.pid"
subject_kid_map = "$ROOT/subject-kids.json"
preserve_existing_revoked = true
poll_interval_secs = 2
clock_skew_secs = 60

[[feeds]]
url = "http://127.0.0.1:${SIDECAR_IDP_PORT:-9310}/.well-known/revoked-subjects"
trusted_key_files = ["$ROOT/idp.jwk"]
issuer = "http://127.0.0.1:${SIDECAR_IDP_PORT:-9310}"
poll_interval_secs = 2
EOF

"$SIDE/revocation-sidecar/target/debug/ofs-revocation-sidecar" "$ROOT/sidecar.toml" >"$ROOT/sidecar.log" 2>&1 &
echo $! > "$ROOT/sidecar.pid"
sleep 1
curl -fsS -X POST -d subject=user-1 http://127.0.0.1:${SIDECAR_IDP_PORT:-9310}/revoke-subject >/dev/null
# sidecar polls every 2s
ok=deny
for i in $(seq 1 15); do
  if ! as_user ${OFS_PREFIX:-/opt/ofs-pki}/bin/pvfs2-ls "$ROOT/mnt" >/dev/null 2>&1; then
    ok=deny
    break
  fi
  sleep 1
done
res "sidecar feed revocation stops access" deny "$ok"
res "revoked-kids file written by sidecar" ok "$(grep -q . "$ROOT/revoked-kids" && echo ok || echo no)"
kill "$(cat "$ROOT/sidecar.pid")" 2>/dev/null || true
"$HERE/scripts/lab-down.sh" "$ROOT" >/dev/null
echo "e2e-sidecar: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
