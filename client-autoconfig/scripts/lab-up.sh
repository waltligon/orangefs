#!/bin/bash
# Start a self-contained Linux lab: test IdP, slapd, pki pvfs2-server,
# and ofs-enroll. Later Windows and Mac clients can join the printed URL.
# usage: lab-up.sh [state-dir]
set -euo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
ROOT=${1:-/tmp/ofs-lab}
INST=${OFS_PREFIX:-/opt/ofs-pki}
mkdir -p "$ROOT"
if [ ! -x "$HERE/target/debug/ofs-enroll" ]; then
  (cd "$HERE" && cargo build --workspace --exclude ofs-panel)
fi
if [ ! -x "$INST/sbin/pvfs2-server" ]; then
  echo "pki OrangeFS install missing at $INST" >&2
  exit 2
fi

IDP_PORT=${IDP_PORT:-9300}
ENROLL_PORT=${ENROLL_PORT:-9301}
LDAP_PORT=${LDAP_PORT:-3636}
OFS_PORT=${OFS_PORT:-3637}

"$HERE/scripts/lab-down.sh" "$ROOT" >/dev/null 2>&1 || true
mkdir -p "$ROOT/ldap/db" "$ROOT/mnt" "$ROOT/agent"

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
suffix "dc=ofs,dc=lab"
directory $ROOT/ldap/db
rootdn "cn=admin,dc=ofs,dc=lab"
rootpw lab-admin
access to * by * read
EOF
cat > "$ROOT/ldap/base.ldif" <<EOF
dn: dc=ofs,dc=lab
objectClass: dcObject
objectClass: organization
o: lab
dc: ofs

dn: ou=people,dc=ofs,dc=lab
objectClass: organizationalUnit
ou: people

dn: ou=groups,dc=ofs,dc=lab
objectClass: organizationalUnit
ou: groups
EOF
slapadd -f "$ROOT/ldap/slapd.conf" -l "$ROOT/ldap/base.ldif" >"$ROOT/ldap/slapadd.log" 2>&1
slapd -f "$ROOT/ldap/slapd.conf" -h "ldap://127.0.0.1:$LDAP_PORT/"

"$HERE/target/debug/ofs-test-idp" --listen "127.0.0.1:$IDP_PORT" \
  --issuer "http://127.0.0.1:$IDP_PORT" --subject user-1 \
  --jwk-out "$ROOT/idp.jwk" >"$ROOT/idp.log" 2>&1 &
echo $! > "$ROOT/idp.pid"

cat > "$ROOT/enroll.toml" <<EOF
listen = "127.0.0.1:$ENROLL_PORT"
data_dir = "$ROOT/enroll"
entity_id = "http://127.0.0.1:$ENROLL_PORT"
organization_name = "Lab Organization Storage"
enrollment_audience = "http://127.0.0.1:$ENROLL_PORT/v1"
profile_id = "lab/main"
kid_map_path = "$ROOT/subject-kids.json"
profile_ttl_secs = 86400

[[allowed_issuers]]
issuer = "http://127.0.0.1:$IDP_PORT"
jwks_uri = "http://127.0.0.1:$IDP_PORT/jwks"

[ldap]
url = "ldap://127.0.0.1:$LDAP_PORT"
bind_dn = "cn=admin,dc=ofs,dc=lab"
bind_password = "lab-admin"
people_dn = "ou=people,dc=ofs,dc=lab"
groups_dn = "ou=groups,dc=ofs,dc=lab"
EOF

cat > "$ROOT/profile.json" <<EOF
{
  "min_client_version": "2.11.0",
  "servers": [{ "uri": "tcp://127.0.0.1:$OFS_PORT", "fs": "orangefs" }],
  "transport": { "mode": "open-lan" },
  "security": {
    "mode": "pki",
    "crypto_profile": "modern",
    "credential_ttl_secs": 300,
    "cert_ttl_secs": 28800,
    "ca_bundle_sha256": []
  },
  "ca_bundle_uri": "http://127.0.0.1:$ENROLL_PORT/orangefs/ca-bundle.pem",
  "identity": { "uid_authority": "lease", "internal_issuers": ["http://127.0.0.1:$IDP_PORT"] },
  "mounts": [{ "id": "scratch", "fs": "orangefs", "root": "/", "label": "Scratch",
               "windows": { "drive": "S:" }, "mac": { "dir": "Scratch" } }],
  "allowed_server_names": ["localhost", "127.0.0.1"]
}
EOF

"$HERE/target/debug/ofs-enroll" publish "$ROOT/enroll.toml" "$ROOT/profile.json" >"$ROOT/publish.log"
"$HERE/target/debug/ofs-enroll" serve "$ROOT/enroll.toml" >"$ROOT/enroll.log" 2>&1 &
echo $! > "$ROOT/enroll.pid"
sleep 0.4

openssl genpkey -algorithm ED25519 -out "$ROOT/server.key" 2>/dev/null
{ echo "S:localhost"; openssl pkey -in "$ROOT/server.key" -pubout; } > "$ROOT/keystore"
export PVFS2TAB_FILE=$ROOT/tab
echo "tcp://127.0.0.1:$OFS_PORT/orangefs $ROOT/mnt pvfs2 defaults 0 0" > "$ROOT/tab"
perl "$INST/bin/pvfs2-genconfig" --quiet --protocol tcp --tcpport "$OFS_PORT" \
  --ioservers localhost --metaservers localhost --storage "$ROOT/data" --metadata "$ROOT/meta" \
  --logfile "$ROOT/server.log" --cafile "$ROOT/enroll/ca.pem" --serverkey "$ROOT/server.key" \
  --ldaphosts "ldap://127.0.0.1:$LDAP_PORT" --ldapsearchroot "ou=people,dc=ofs,dc=lab" \
  "$ROOT/fs.conf" < /dev/null
sed -i -E 's/^(\s*)CAFile /\1TrustStore /' "$ROOT/fs.conf"
sed -i "/<Security>/a\\        KeyStore $ROOT/keystore" "$ROOT/fs.conf"
printf '# revoked\n' > "$ROOT/revoked-kids"
sed -i "/<Security>/a\\        RevokedKeyIDsFile $ROOT/revoked-kids" "$ROOT/fs.conf"
"$INST/sbin/pvfs2-server" "$ROOT/fs.conf" -f -a localhost >"$ROOT/mkfs.log" 2>&1
"$INST/sbin/pvfs2-server" "$ROOT/fs.conf" -a localhost -p "$ROOT/server.pid"

PIN=$(python3 - <<PY
import json,base64,hashlib,urllib.request
tok=urllib.request.urlopen("http://127.0.0.1:$ENROLL_PORT/orangefs/profile-jwks.jwt").read().decode().strip()
payload=tok.split(".")[1]
pad="="*((4-len(payload)%4)%4)
data=json.loads(base64.urlsafe_b64decode(payload+pad))
k=data["jwks"]["keys"][0]
canon='{"crv":"%s","kty":"EC","x":"%s","y":"%s"}'%(k["crv"],k["x"],k["y"])
print("sha256:"+base64.urlsafe_b64encode(hashlib.sha256(canon.encode()).digest()).rstrip(b"=").decode())
PY
)
cat > "$ROOT/JOIN.txt" <<EOF
Lab is up. Local test IdP, not TrustEdge.
Join URL: http://127.0.0.1:$ENROLL_PORT?pin=$PIN
IdP: http://127.0.0.1:$IDP_PORT
Enroll: http://127.0.0.1:$ENROLL_PORT
OrangeFS: tcp://127.0.0.1:$OFS_PORT/orangefs
State: $ROOT
Revoke a subject: curl -X POST -d subject=user-1 http://127.0.0.1:$IDP_PORT/revoke-subject
EOF
cat "$ROOT/JOIN.txt"
