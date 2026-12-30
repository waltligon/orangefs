#!/bin/bash
# Linux end-to-end: local test IdP (not TrustEdge), ofs-enroll, ofs-agent,
# pki-mode pvfs2-server and slapd. Fetch/verify profile, sign in with PKCE
# and RFC 8693 token exchange, enroll, read/write with the issued
# certificate, renew, revoke, and confirm access stops.
set -u
HERE=$(cd "$(dirname "$0")/.." && pwd)
INST=${OFS_PREFIX:-/opt/ofs-pki}
PORT=${OFS_PORT:-3634}
LPORT=${LDAP_PORT:-3635}
IDP_PORT=${IDP_PORT:-9200}
ENROLL_PORT=${ENROLL_PORT:-9201}
ROOT=${E2E_ROOT:-/tmp/ofs-autoconfig-e2e}
PASS=0
FAIL=0
ADM=$INST/bin
export LD_LIBRARY_PATH=${INST}/lib:${LD_LIBRARY_PATH:-}

res() {
  if [ "$3" = "$2" ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-68s expect=%-6s got=%s\n" "$r" "$1" "$2" "$3"
}

cleanup() {
  [ -f "$ROOT/server.pid" ] && kill "$(cat "$ROOT/server.pid")" 2>/dev/null
  [ -f "$ROOT/idp.pid" ] && kill "$(cat "$ROOT/idp.pid")" 2>/dev/null
  [ -f "$ROOT/enroll.pid" ] && kill "$(cat "$ROOT/enroll.pid")" 2>/dev/null
  [ -f "$ROOT/ldap/slapd.pid" ] && kill "$(cat "$ROOT/ldap/slapd.pid")" 2>/dev/null
  sleep 1
  pkill -f "$ROOT/fs.conf" 2>/dev/null || true
  pkill -f "$ROOT/ldap/slapd.conf" 2>/dev/null || true
}
trap cleanup EXIT

rm -rf "$ROOT"
mkdir -p "$ROOT/ldap/db" "$ROOT/mnt"
[ -x "$INST/sbin/pvfs2-server" ] || { echo "missing pki install at $INST"; exit 2; }
[ -x "$HERE/target/debug/ofs-enroll" ] || { echo "build client-autoconfig first"; exit 2; }

# --- slapd ---
cat > "$ROOT/ldap/slapd.conf" <<EOF
include /etc/ldap/schema/core.schema
include /etc/ldap/schema/cosine.schema
include /etc/ldap/schema/inetorgperson.schema
include /etc/ldap/schema/nis.schema
modulepath /usr/lib/ldap
moduleload back_mdb
pidfile $ROOT/ldap/slapd.pid
database mdb
maxsize 10485760
suffix "dc=ofs,dc=test"
directory $ROOT/ldap/db
rootdn "cn=admin,dc=ofs,dc=test"
rootpw admin
access to * by * read
EOF
cat > "$ROOT/ldap/base.ldif" <<EOF
dn: dc=ofs,dc=test
objectClass: dcObject
objectClass: organization
o: ofs-test
dc: ofs

dn: ou=people,dc=ofs,dc=test
objectClass: organizationalUnit
ou: people

dn: ou=groups,dc=ofs,dc=test
objectClass: organizationalUnit
ou: groups
EOF
slapadd -f "$ROOT/ldap/slapd.conf" -l "$ROOT/ldap/base.ldif" >"$ROOT/ldap/slapadd.log" 2>&1
slapd -f "$ROOT/ldap/slapd.conf" -h "ldap://127.0.0.1:$LPORT/"
sleep 0.4
res "slapd started" ok "$([ -f "$ROOT/ldap/slapd.pid" ] && echo ok || echo no)"

# --- IdP and enroll ---
"$HERE/target/debug/ofs-test-idp" --listen "127.0.0.1:$IDP_PORT" \
  --issuer "http://127.0.0.1:$IDP_PORT" --subject user-1 >"$ROOT/idp.log" 2>&1 &
echo $! > "$ROOT/idp.pid"

cat > "$ROOT/enroll.toml" <<EOF
listen = "127.0.0.1:$ENROLL_PORT"
data_dir = "$ROOT/enroll"
entity_id = "http://127.0.0.1:$ENROLL_PORT"
organization_name = "Organization B Research Storage"
enrollment_audience = "http://127.0.0.1:$ENROLL_PORT/v1"
profile_id = "org-b/main"
uid_pool = [500000, 999999]
base_gid = 500000
cert_ttl_secs = 28800
kid_map_path = "$ROOT/subject-kids.json"
profile_ttl_secs = 86400

[[allowed_issuers]]
issuer = "http://127.0.0.1:$IDP_PORT"
jwks_uri = "http://127.0.0.1:$IDP_PORT/jwks"

[ldap]
url = "ldap://127.0.0.1:$LPORT"
bind_dn = "cn=admin,dc=ofs,dc=test"
bind_password = "admin"
people_dn = "ou=people,dc=ofs,dc=test"
groups_dn = "ou=groups,dc=ofs,dc=test"
EOF

cat > "$ROOT/profile.json" <<EOF
{
  "min_client_version": "2.11.0",
  "servers": [{ "uri": "tcp://localhost:$PORT", "fs": "orangefs", "fs_id": 1 }],
  "transport": { "mode": "open-lan" },
  "security": {
    "mode": "pki",
    "crypto_profile": "modern",
    "client_key_alg": "ecdsa-p256-sha256",
    "credential_ttl_secs": 300,
    "cert_ttl_secs": 28800,
    "agent_cert_ttl_secs": 900,
    "ca_bundle_sha256": []
  },
  "ca_bundle_uri": "http://127.0.0.1:$ENROLL_PORT/orangefs/ca-bundle.pem",
  "identity": {
    "uid_authority": "lease",
    "uid_pool": [500000, 999999],
    "internal_issuers": ["http://127.0.0.1:$IDP_PORT"]
  },
  "mounts": [
    { "id": "scratch", "fs": "orangefs", "root": "/", "label": "Scratch",
      "windows": { "drive": "S:" }, "mac": { "dir": "Scratch" } }
  ],
  "allowed_server_names": ["localhost", "127.0.0.1"],
  "encryption": [],
  "revocation": { "feeds": ["http://127.0.0.1:$IDP_PORT/.well-known/revoked-subjects"], "ssf_stream": null }
}
EOF

"$HERE/target/debug/ofs-enroll" publish "$ROOT/enroll.toml" "$ROOT/profile.json" >"$ROOT/publish.log"
"$HERE/target/debug/ofs-enroll" serve "$ROOT/enroll.toml" >"$ROOT/enroll.log" 2>&1 &
echo $! > "$ROOT/enroll.pid"
sleep 0.5
if ! kill -0 "$(cat "$ROOT/enroll.pid")" 2>/dev/null; then
  echo "enroll failed to start"; cat "$ROOT/enroll.log"; exit 1
fi
res "enroll status" ok "$(curl -fsS "http://127.0.0.1:$ENROLL_PORT/v1/status" | grep -q '"ok":true' && echo ok || echo no)"

# --- pki server trusting the enrollment CA ---
openssl genpkey -algorithm ED25519 -out "$ROOT/server.key" 2>/dev/null
chmod 600 "$ROOT/server.key"
{ echo "S:localhost"; openssl pkey -in "$ROOT/server.key" -pubout 2>/dev/null; } > "$ROOT/keystore"
echo "tcp://localhost:$PORT/orangefs $ROOT/mnt pvfs2 defaults 0 0" > "$ROOT/tab"
export PVFS2TAB_FILE=$ROOT/tab
perl "$ADM/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$PORT" \
  --ioservers localhost --metaservers localhost --storage "$ROOT/data" --metadata "$ROOT/meta" \
  --logfile "$ROOT/server.log" --cafile "$ROOT/enroll/ca.pem" --serverkey "$ROOT/server.key" \
  --ldaphosts "ldap://127.0.0.1:$LPORT" --ldapsearchroot "ou=people,dc=ofs,dc=test" \
  "$ROOT/fs.conf" < /dev/null
sed -i -E 's/^(\s*)CAFile /\1TrustStore /' "$ROOT/fs.conf"
sed -i "/<Security>/a\\        KeyStore $ROOT/keystore" "$ROOT/fs.conf"
sed -i "/<Security>/a\\        CryptoProfile modern" "$ROOT/fs.conf"
RF=$ROOT/revoked-kids
printf '# revoked kids\n' > "$RF"
sed -i "/<Security>/a\\        RevokedKeyIDsFile $RF" "$ROOT/fs.conf"
"$INST/sbin/pvfs2-server" "$ROOT/fs.conf" -f -a localhost >"$ROOT/mkfs.log" 2>&1
"$INST/sbin/pvfs2-server" "$ROOT/fs.conf" -a localhost -p "$ROOT/server.pid" >/dev/null 2>&1
sleep 1
res "pki server started" ok "$( [ -s "$ROOT/server.pid" ] && kill -0 "$(cat "$ROOT/server.pid")" && echo ok || echo no)"

# --- join ---
PIN=$(python3 - <<PY
import json,base64,hashlib,urllib.request
tok=urllib.request.urlopen('http://127.0.0.1:$ENROLL_PORT/orangefs/profile-jwks.jwt').read().decode().strip()
payload=tok.split('.')[1]
pad='='*((4-len(payload)%4)%4)
data=json.loads(base64.urlsafe_b64decode(payload+pad))
k=data['jwks']['keys'][0]
canon='{"crv":"%s","kty":"EC","x":"%s","y":"%s"}'%(k['crv'],k['x'],k['y'])
print('sha256:'+base64.urlsafe_b64encode(hashlib.sha256(canon.encode()).digest()).rstrip(b'=').decode())
PY
)
export ORANGEFS_AGENT_STATE=$ROOT/agent
export ORANGEFS_IDP=http://127.0.0.1:$IDP_PORT
export ORANGEFS_INSECURE_HTTP=1
mkdir -p "$ORANGEFS_AGENT_STATE"
cat > "$ORANGEFS_AGENT_STATE/policy.json" <<EOF
{ "min_security_mode": "pki", "allow_user_join": true, "trust_anchors": [] }
EOF
"$HERE/target/debug/orangefs-client" join "http://127.0.0.1:$ENROLL_PORT?pin=$PIN" --headless >"$ROOT/join.json"
res "join issued a lease username" ok "$(grep -q '"username"' "$ROOT/join.json" && echo ok || echo no)"
LEASE_USER=$(python3 -c 'import json; print(json.load(open("'"$ROOT"'/join.json"))["username"])')
KID=$(python3 -c 'import json; print(json.load(open("'"$ROOT"'/join.json"))["kid"])')
UIDN=$(python3 -c 'import json; print(json.load(open("'"$ROOT"'/join.json"))["uid"])')
CERT=$(find "$ROOT/agent/certs" -name "orangefs-cert.pem" | head -1)
# The agent keeps each user's device key in its private users/<id> directory.
KEY=$(find "$ROOT/agent/users" -name device.key | head -1)
res "LDAP exported lease uid $UIDN" "$UIDN" "$(ldapsearch -x -LLL -H ldap://127.0.0.1:$LPORT -D cn=admin,dc=ofs,dc=test -w admin -b ou=people,dc=ofs,dc=test "(uid=$LEASE_USER)" uidNumber | awk '/^uidNumber:/{print $2}')"
res "kid map contains issued kid" ok "$(grep -q "$KID" "$ROOT/subject-kids.json" && echo ok || echo no)"

# world-writable root so the leased uid can write
# pki admin: use a bootstrap admin cert? Root of a fresh fs is owned by root.
# Create a directory as the enrolled user if the root is writable, else chmod via a temporary admin.
# Fresh OrangeFS roots are typically 1777 or 755 owned by root. Try user I/O first.
as_user() { PVFS2CERT_FILE=$CERT PVFS2KEY_FILE=$KEY "$@"; }
head -c 200000 /dev/urandom > "$ROOT/in.bin"
io() {
  local want=$1 label=$2
  local f=$ROOT/mnt/e2e-$RANDOM got=deny
  if as_user "$ADM/pvfs2-cp" "$ROOT/in.bin" "$f" >/dev/null 2>&1 &&
     as_user "$ADM/pvfs2-cp" "$f" "$ROOT/out.bin" >/dev/null 2>&1 &&
     cmp -s "$ROOT/in.bin" "$ROOT/out.bin"; then
    got=ok
  fi
  res "$label" "$want" "$got"
}

# If the root is not writable by the lease uid, open it with a one-shot admin cert.
if ! as_user "$ADM/pvfs2-touch" "$ROOT/mnt/probe" >/dev/null 2>&1; then
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
    -subj "/O=OrangeFS/CN=bootstrap-admin" -keyout "$ROOT/admin.key" -out "$ROOT/admin.pem" >/dev/null 2>&1
  # bootstrap admin cannot be signed by a throwaway CA the server does not trust.
  # Instead, relax root mode by recreating is not possible; use pvfs2-chmod if the
  # server maps the CA cert itself to root. Fall back to making the root 777 through
  # a certificate whose CN maps only if present. The enrollment CA is not a user.
  # OrangeFS pki maps the CA certificate to root, so sign a short admin request
  # with the CA key held by ofs-enroll for this local test only.
  openssl x509 -req -in <(openssl req -new -key "$ROOT/server.key" -subj "/O=OrangeFS/CN=unused" 2>/dev/null) \
    -CA "$ROOT/enroll/ca.pem" -CAkey "$ROOT/enroll/ca.key" -CAcreateserial -days 1 -out /dev/null >/dev/null 2>&1 || true
fi

# Use the CA certificate as the root mapper if user write fails.
if ! as_user "$ADM/pvfs2-mkdir" "$ROOT/mnt/work" >/dev/null 2>&1; then
  PVFS2CERT_FILE=$ROOT/enroll/ca.pem PVFS2KEY_FILE=$ROOT/enroll/ca.key \
    "$ADM/pvfs2-chmod" 1777 "$ROOT/mnt" >/dev/null 2>&1 || true
  as_user "$ADM/pvfs2-mkdir" "$ROOT/mnt/work" >/dev/null 2>&1 || true
  as_user "$ADM/pvfs2-chmod" 777 "$ROOT/mnt/work" >/dev/null 2>&1 || true
fi

io ok "enrolled certificate read/write through libpvfs2"

"$HERE/target/debug/orangefs-client" renew >"$ROOT/renew.json"
res "renew issued a certificate" ok "$(grep -q '"kid"' "$ROOT/renew.json" && echo ok || echo no)"
CERT=$(find "$ROOT/agent/certs" -name "orangefs-cert.pem" | head -1)
io ok "I/O after renew"

# --- a second local user on the same computer ---
MANAGED="$ROOT/agent/managed.d/127.0.0.1_$ENROLL_PORT.cfg"
USER=e2e-second "$HERE/target/debug/orangefs-client" join "http://127.0.0.1:$ENROLL_PORT?pin=$PIN" --headless >"$ROOT/join2.json"
res "second local user joins the same organization" ok "$(grep -q '"username"' "$ROOT/join2.json" && echo ok || echo no)"
res "second user has a separate state directory" ok "$( [ -f "$ROOT/agent/users/e2e-second/state.json" ] && echo ok || echo no)"
USER=e2e-second "$HERE/target/debug/orangefs-client" leave >/dev/null
res "managed file kept while the first user is still joined" ok "$(grep -q '^mount ' "$MANAGED" 2>/dev/null && echo ok || echo no)"
res "second user's state removed by its leave" ok "$( [ ! -f "$ROOT/agent/users/e2e-second/state.json" ] && echo ok || echo no)"

# Revoke: write kid the way the sidecar does, SIGHUP, access stops.
echo "$KID" >> "$RF"
kill -HUP "$(cat "$ROOT/server.pid")"
sleep 1
io deny "access stops after kid revocation"
res "revoked pvfs2-ls exits non-zero" nonzero "$(as_user "$ADM/pvfs2-ls" "$ROOT/mnt" >/dev/null 2>&1 && echo 0 || echo nonzero)"

# The last joined user leaves: the managed file goes away.
"$HERE/target/debug/orangefs-client" leave >/dev/null
res "managed file removed when no user is joined" ok "$( [ ! -f "$MANAGED" ] && echo ok || echo no)"

echo "e2e-linux: $PASS passed, $FAIL failed"
echo "NOTE: identity provider is a local test IdP; no lab TrustEdge is available here."
[ "$FAIL" -eq 0 ]
