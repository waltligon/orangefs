#!/bin/bash
# Integration test for TPM 2.0 root-key unseal, TPM 2.0 NV monotonic-counter
# rollback anchor, separate-media checks, software fallback warnings, and
# backup-safe cryptographic retirement (VWK destruction).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release"
OUT="${KEYSVC_TPM_OUT:-/tmp/ofs-keysvc-tpm-retire}"
rm -rf "$OUT"; mkdir -p "$OUT/swtpm"
cd "$OUT"

pass=0; fail=0
ok(){ echo "PASS $1"; pass=$((pass+1)); }
bad(){ echo "FAIL $1"; fail=$((fail+1)); }

cleanup() {
  [ -f "$OUT/keyd.pid" ] && kill "$(cat "$OUT/keyd.pid")" 2>/dev/null || true
  [ -f "$OUT/swtpm.pid" ] && kill "$(cat "$OUT/swtpm.pid")" 2>/dev/null || true
}
trap cleanup EXIT

# 1. Start swtpm
SWTPM_PORT=$((24000 + (RANDOM % 2000) * 2))
SWTPM_CTRL=$((SWTPM_PORT + 1))
swtpm socket --tpmstate dir="$OUT/swtpm" --tpm2   --server type=tcp,port=$SWTPM_PORT --ctrl type=tcp,port=$SWTPM_CTRL   --flags not-need-init,startup-clear --daemon --pid file="$OUT/swtpm.pid"
sleep 0.5
TCTI="swtpm:host=127.0.0.1,port=$SWTPM_PORT"

# 2. Generate test PKI
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout ca.key -out ca.pem -days 2 -nodes -subj "/CN=tpm-ca" >/dev/null 2>&1
mkcert() {
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -keyout "$1.key" -out "$1.csr" -nodes -subj "/CN=$2" >/dev/null 2>&1
  openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -out "$1.pem" -days 2     -extfile <(printf "subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n") >/dev/null 2>&1
}
mkcert srv srv-0
mkcert admin admin-a
mkcert writer writer-a
APIN=$(openssl x509 -in admin.pem -outform DER | sha256sum | awk '{print $1}')
SPIN=$(openssl x509 -in srv.pem -outform DER | sha256sum | awk '{print $1}')

head -c 32 /dev/urandom > root.key; chmod 600 root.key
printf "admin-a 1 1\nwriter-a 2 2\n" > ids.map
printf "7 org/data readers=2 writers=2\n" > policy.txt

mkdir -p store
cat > keyd-tpm.toml <<EOF
listen = "127.0.0.1:19710"
raft_listen = "127.0.0.1:20710"
cert = "$OUT/srv.pem"
key = "$OUT/srv.key"
client_ca = "$OUT/ca.pem"
root_key_file = "$OUT/root.key"
unseal_backend = "tpm2"
anchor_backend = "tpm2"
tpm_tcti = "$TCTI"
tpm_seal_pub = "$OUT/seal.pub"
tpm_seal_priv = "$OUT/seal.priv"
tpm_nv_index = "0x01500001"
wrap_keys_path = "$OUT/wrapkeys.bin"
identity_map = "$OUT/ids.map"
policy_file = "$OUT/policy.txt"
audit_log = "$OUT/audit.log"
admin_pins = ["$APIN"]
replica_pins = ["$SPIN"]
cluster_id = "tpm-test"
[storage]
kind = "standalone"
path = "$OUT/store"
EOF

cat > admin.toml <<EOF
servers = ["127.0.0.1:19710"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/admin.pem"
key = "$OUT/admin.key"
dek_ttl_ms = 0
EOF

cat > writer.toml <<EOF
servers = ["127.0.0.1:19710"]
server_name = "localhost"
ca = "$OUT/ca.pem"
cert = "$OUT/writer.pem"
key = "$OUT/writer.key"
dek_ttl_ms = 0
EOF

CLI="$BIN/ofs-key-cli"

# 3. Seal root key to TPM 2.0 and remove plaintext root.key
if "$BIN/ofs-keyd" --config "$OUT/keyd-tpm.toml" --seal-root-tpm > seal.log 2>&1; then
  ok "sealed root key into swtpm"
else
  bad "sealed root key into swtpm"; cat seal.log
fi
rm -f "$OUT/root.key"

# 4. Boot ofs-keyd with TPM 2.0 unseal + TPM 2.0 NV monotonic counter anchor (no root.key on disk!)
"$BIN/ofs-keyd" --config "$OUT/keyd-tpm.toml" --bootstrap > keyd.log 2>&1 &
echo $! > "$OUT/keyd.pid"
for i in $(seq 1 40); do
  sleep 0.2
  if $CLI --config admin.toml health >/dev/null 2>&1; then break; fi
done
if grep -q "unseal backend tpm2" keyd.log && grep -q "rollback anchor backend tpm2-nv-counter" keyd.log && ! grep -q "WARNING:" keyd.log; then
  ok "started with tpm2 unseal and tpm2-nv-counter anchor without plaintext root.key"
else
  bad "tpm2 startup logs"; cat keyd.log
fi

# 5. Rotate v1, v2, v3 and create DEKs under v1 and v3
$CLI --config admin.toml rotate --fs 7 --kek org/data >/dev/null
W1=$($CLI --config writer.toml create --fs 7 --kek org/data --handle 101)
v1=$(echo "$W1" | awk '{print $2}'); wr1=$(echo "$W1" | awk '{print $4}')
$CLI --config admin.toml rotate --fs 7 --kek org/data >/dev/null
$CLI --config admin.toml rotate --fs 7 --kek org/data >/dev/null
W3=$($CLI --config writer.toml create --fs 7 --kek org/data --handle 103)
v3=$(echo "$W3" | awk '{print $2}'); wr3=$(echo "$W3" | awk '{print $4}')
[ "$v1" = "1" ] && [ "$v3" = "3" ] && ok "rotated v1..v3 and created DEKs" || bad "rotate v1..v3 ($v1, $v3)"

# 6. Take pre-retire backups: BOTH export.bin and full store/ directory copy
$CLI --config admin.toml export --out pre-retire.bin
cp -a "$OUT/store" "$OUT/store.pre-retire"

# 7. Retire through v2 (destroys VWK_1 and VWK_2, advances TPM NV counter, scrubs Raft logs)
if $CLI --config admin.toml retire --fs 7 --kek org/data --upto 2 >/dev/null; then
  ok "retired org/data through v2"
else
  bad "retire through v2"
fi

# Verify v1 fails unwrap, v3 succeeds
if ! $CLI --config writer.toml unwrap --fs 7 --kek org/data --handle 101 --version 1 --wrapped-hex "$wr1" >/dev/null 2>&1    && $CLI --config writer.toml unwrap --fs 7 --kek org/data --handle 103 --version 3 --wrapped-hex "$wr3" >/dev/null 2>&1; then
  ok "post-retire: v1 unwrap denied, v3 unwrap succeeds"
else
  bad "post-retire unwrap check"
fi

# 8. Pre-retire export backup cannot restore v1
if $CLI --config admin.toml restore --input pre-retire.bin >/dev/null 2>&1; then
  bad "pre-retire export restore should fail"
else
  ok "pre-retire export restore rejected (VWK destroyed)"
fi

# 9. Stop node and attempt rollback to store.pre-retire: TPM 2.0 NV counter must refuse!
kill "$(cat "$OUT/keyd.pid")" 2>/dev/null || true; sleep 0.4
mv "$OUT/store" "$OUT/store.post-retire"
cp -a "$OUT/store.pre-retire" "$OUT/store"
if timeout 5 "$BIN/ofs-keyd" --config "$OUT/keyd-tpm.toml" > rollback.log 2>&1; then
  bad "TPM NV rollback detection should have refused startup"
else
  if grep -q "rollback detected (TPM2 NV" rollback.log; then
    ok "TPM 2.0 NV monotonic counter refused rollback to pre-retire store"
  else
    bad "expected TPM2 NV rollback error"; cat rollback.log
  fi
fi

# 10. Even with anchor disabled, pre-retire store CANNOT unseal v1 because VWK_1 was destroyed!
sed 's/anchor_backend = "tpm2"/anchor_backend = "disabled"/' keyd-tpm.toml > keyd-noanchor.toml
if timeout 5 "$BIN/ofs-keyd" --config "$OUT/keyd-noanchor.toml" > pre-retire-open.log 2>&1; then
  bad "pre-retire store should fail to unseal v1 with destroyed VWK"
else
  if grep -q "tampered record 7/org/data/1" pre-retire-open.log; then
    ok "pre-retire store cannot unseal retired v1 even with TPM root key and anchor disabled"
  else
    bad "expected v1 unseal failure on pre-retire store"; cat pre-retire-open.log
  fi
fi

# Restore post-retire store and verify clean restart with TPM
rm -rf "$OUT/store"; mv "$OUT/store.post-retire" "$OUT/store"
"$BIN/ofs-keyd" --config "$OUT/keyd-tpm.toml" > restart.log 2>&1 &
echo $! > "$OUT/keyd.pid"
for i in $(seq 1 40); do
  sleep 0.2
  if $CLI --config admin.toml health >/dev/null 2>&1; then break; fi
done
if $CLI --config writer.toml unwrap --fs 7 --kek org/data --handle 103 --version 3 --wrapped-hex "$wr3" >/dev/null 2>&1; then
  ok "clean restart with TPM2 unseal + TPM2 NV anchor serves v3"
else
  bad "clean restart failed"; cat restart.log
fi
kill "$(cat "$OUT/keyd.pid")" 2>/dev/null || true; sleep 0.3

# 11. Separate-media check fails closed when on same filesystem
head -c 32 /dev/urandom > root-sep.key; chmod 600 root-sep.key
sed -e 's|root_key_file = .*|root_key_file = "'"$OUT"'/root-sep.key"|'     -e 's|unseal_backend = "tpm2"|unseal_backend = "separate_media"|'     -e 's|anchor_backend = "tpm2"|anchor_backend = "file"|' keyd-tpm.toml > keyd-sep-unseal.toml
if timeout 5 "$BIN/ofs-keyd" --config "$OUT/keyd-sep-unseal.toml" > sep-unseal.log 2>&1; then
  bad "separate_media unseal should fail on same device"
else
  grep -q "same filesystem/device" sep-unseal.log && ok "separate_media unseal fails closed on same device" || { bad "separate_media unseal error"; cat sep-unseal.log; }
fi

sed -e 's|root_key_file = .*|root_key_file = "'"$OUT"'/root-sep.key"|'     -e 's|unseal_backend = "tpm2"|unseal_backend = "file"|'     -e 's|anchor_backend = "tpm2"|anchor_backend = "separate_media"|' keyd-tpm.toml > keyd-sep-anchor.toml
if timeout 5 "$BIN/ofs-keyd" --config "$OUT/keyd-sep-anchor.toml" > sep-anchor.log 2>&1; then
  bad "separate_media anchor should fail on same device"
else
  grep -q "same filesystem/device" sep-anchor.log && ok "separate_media anchor fails closed on same device" || { bad "separate_media anchor error"; cat sep-anchor.log; }
fi

# 12. tpm2_or_file falls back to file with explicit WARNING when TPM is unreachable
mkdir -p store-fb
sed -e 's|root_key_file = .*|root_key_file = "'"$OUT"'/root-sep.key"|'     -e 's|unseal_backend = "tpm2"|unseal_backend = "tpm2_or_file"|'     -e 's|anchor_backend = "tpm2"|anchor_backend = "tpm2_or_file"|'     -e 's|tpm_tcti = .*|tpm_tcti = "swtpm:host=127.0.0.1,port=1"|'     -e 's|path = "'"$OUT"'/store"|path = "'"$OUT"'/store-fb"|'     -e 's|wrap_keys_path = .*|wrap_keys_path = "'"$OUT"'/wrapkeys-fb.bin"|' keyd-tpm.toml > keyd-fb.toml
"$BIN/ofs-keyd" --config "$OUT/keyd-fb.toml" --bootstrap > fb.log 2>&1 &
echo $! > "$OUT/keyd.pid"
for i in $(seq 1 40); do
  sleep 0.2
  if $CLI --config admin.toml health >/dev/null 2>&1; then break; fi
done
kill "$(cat "$OUT/keyd.pid")" 2>/dev/null || true
if grep -q "WARNING: TPM 2.0 unseal failed; falling back" fb.log && grep -q "WARNING: TPM 2.0 not available for rollback anchor; falling back" fb.log; then
  ok "tpm2_or_file software fallback works and logs explicit WARNINGs"
else
  bad "tpm2_or_file fallback warnings"; cat fb.log
fi

echo "RESULT pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
