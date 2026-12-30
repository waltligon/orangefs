#!/bin/bash
# Live pki-mode smoke test: certificate credentials verified against the CA
# bundle (TrustStore/CAFile) and mapped to ids through a throwaway local
# OpenLDAP (slapd); AdminIssuers and root squash by certificate subject;
# SIGHUP live reload of the CA bundle with immediate cache purge; and
# fail-safe refusal of a bad CA bundle.
# usage: pki-smoke.sh <install-prefix> <tcp-port> [ldap-port]
# Set CRED_TTL_CHECK to a cred-ttl-check binary built against the pki
# build to also check the server-side credential lifetime ceiling.
# Needs a pki-mode build (--enable-security=pki) installed at
# <install-prefix>, openssl, ldap-utils and slapd.  slapd runs
# unprivileged on 127.0.0.1:<ldap-port> with its config and database under
# /tmp; the system LDAP configuration is never used.  If slapd is not
# installed system-wide, point SLAPD_ROOT at an unpacked slapd package
# (e.g. "apt-get download slapd && dpkg -x slapd_*.deb <dir>").
set -u
INST=$1; PORT=$2; LPORT=${3:-$((PORT+10))}
ADM=$INST/bin
export LD_LIBRARY_PATH=$INST/lib
W=/tmp/ofs-pki-$PORT; rm -rf $W; mkdir -p $W
T=$W/pki; L=$W/ldap; mkdir -p $T $L/db
MNT=/mnt/ofs-pki-$PORT
PASS=0; FAIL=0
SR=${SLAPD_ROOT:-}
SLAPD=$SR/usr/sbin/slapd; SLAPADD=$SR/usr/sbin/slapadd
[ -x $SLAPD ] || { echo "SKIP pki-smoke: slapd not found ($SLAPD); set SLAPD_ROOT"; exit 77; }
SCHEMA=$SR/etc/ldap/schema; MODS=$SR/usr/lib/ldap
slapenv() { env LD_LIBRARY_PATH=$SR/usr/lib/x86_64-linux-gnu:$SR/usr/lib "$@"; }
BASE="dc=ofs,dc=test"; PEOPLE="ou=people,$BASE"

res() { # label want got
  if [ "$3" = "$2" ]; then PASS=$((PASS+1)); r=PASS; else FAIL=$((FAIL+1)); r=FAIL; fi
  printf "%-4s %-66s expect=%-5s got=%s\n" $r "$1" "$2" "$3"
}
cleanup() {
  [ -n "${PID:-}" ] && kill $PID 2>/dev/null
  [ -f $L/slapd.pid ] && kill $(cat $L/slapd.pid) 2>/dev/null
  sleep 2
  pkill -f "$W/fs.conf" 2>/dev/null; pkill -f "$L/slapd.conf" 2>/dev/null
  true
}
trap cleanup EXIT

# --- 1: throwaway slapd with users mapped by certificate CN
cat > $L/slapd.conf <<EOF
include $SCHEMA/core.schema
include $SCHEMA/cosine.schema
include $SCHEMA/inetorgperson.schema
include $SCHEMA/nis.schema
modulepath $MODS
moduleload back_mdb
pidfile $L/slapd.pid
database mdb
maxsize 10485760
suffix "$BASE"
directory $L/db
access to * by * read
EOF
user() { # cn uid gid
  printf 'dn: cn=%s,%s\nobjectClass: inetOrgPerson\nobjectClass: posixAccount\ncn: %s\nsn: %s\nuid: %s\nuidNumber: %s\ngidNumber: %s\nhomeDirectory: /nonexistent\n\n' \
    $1 "$PEOPLE" $1 $1 $1 $2 $3
}
{ printf 'dn: %s\nobjectClass: dcObject\nobjectClass: organization\no: ofs-test\ndc: ofs\n\n' "$BASE"
  printf 'dn: %s\nobjectClass: organizationalUnit\nou: people\n\n' "$PEOPLE"
  user ofs-user 5001 5001; user ofs-userb 5002 5002
  user ofs-admin 0 0; user ofs-root 0 0; } > $L/users.ldif
slapenv $SLAPADD -f $L/slapd.conf -l $L/users.ldif >$L/slapadd.log 2>&1 || { echo "FAIL slapadd"; cat $L/slapadd.log; exit 2; }
slapenv $SLAPD -f $L/slapd.conf -h ldap://127.0.0.1:$LPORT/ >$L/slapd.log 2>&1
for i in $(seq 1 25); do [ -f $L/slapd.pid ] && break; sleep 0.2; done
N=$(ldapsearch -x -LLL -H ldap://127.0.0.1:$LPORT -b "$PEOPLE" "(objectClass=posixAccount)" uidNumber 2>/dev/null | grep -c '^uidNumber:')
res "1  throwaway slapd on 127.0.0.1:$LPORT serves the 4 test users" 4 $N

# --- 2: CA A, CA B, server key, user certificates
ca() { # name
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
    -subj "/O=ofs-test/CN=ofs-ca-$1" -addext basicConstraints=critical,CA:TRUE \
    -addext keyUsage=critical,keyCertSign,cRLSign \
    -keyout $T/ca-$1.key -out $T/ca-$1.pem >/dev/null 2>&1
}
ucert() { # cn ca
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/O=ofs-test/CN=$1" \
    -keyout $T/$1.key -out $T/$1.csr >/dev/null 2>&1
  openssl x509 -req -in $T/$1.csr -CA $T/ca-$2.pem -CAkey $T/ca-$2.key -CAcreateserial \
    -days 1 -out $T/$1.pem >/dev/null 2>&1
  chmod 600 $T/$1.key
}
ca a; ca b
ucert ofs-user a; ucert ofs-admin a; ucert ofs-root a; ucert ofs-userb b
openssl genpkey -algorithm ED25519 -out $T/server.key 2>/dev/null; chmod 600 $T/server.key
{ echo "S:localhost"; openssl pkey -in $T/server.key -pubout 2>/dev/null; } > $T/keystore
TS=$W/truststore.pem; cp $T/ca-a.pem $TS
N=0; for c in ca-a ca-b ofs-user ofs-admin ofs-root ofs-userb; do [ -s $T/$c.pem ] && N=$((N+1)); done
res "2  generated CA A, CA B and 4 user certificates" 6 $N

# --- 3: pki-mode server: TrustStore (CA A), KeyStore, AdminIssuers, LDAP
echo "tcp://localhost:$PORT/orangefs $MNT pvfs2 defaults 0 0" > $W/tab
export PVFS2TAB_FILE=$W/tab
perl $ADM/pvfs2-genconfig --quiet --protocol tcp --tcpport $PORT \
  --ioservers localhost --metaservers localhost --storage $W/data --metadata $W/meta \
  --logfile $W/server.log --cafile $TS --serverkey $T/server.key \
  --ldaphosts ldap://127.0.0.1:$LPORT --ldapsearchroot "$PEOPLE" \
  $W/fs.conf < /dev/null || exit 2
sed -i -E 's/^(\s*)CAFile /\1TrustStore /' $W/fs.conf
sed -i "/<Security>/a\\        KeyStore $T/keystore" $W/fs.conf
sed -i "/<Security>/a\\        AdminIssuers /O=ofs-test/CN=ofs-admin" $W/fs.conf
sed -i "/<Security>/a\\        CryptoProfile modern" $W/fs.conf
grep -E 'TrustStore|KeyStore|AdminIssuers|Hosts|SearchRoot' $W/fs.conf | sed 's/^\s*/     conf: /'
$INST/sbin/pvfs2-server $W/fs.conf -f -a localhost >$W/mkfs.log 2>&1
$INST/sbin/pvfs2-server $W/fs.conf -a localhost -p $W/server.pid >/dev/null 2>&1
for i in $(seq 1 25); do [ -s $W/server.pid ] && break; sleep 0.2; done; sleep 1
PID=$(cat $W/server.pid 2>/dev/null)
alive() { [ -n "${PID:-}" ] && kill -0 $PID 2>/dev/null && echo ok || echo dead; }
res "3  pki-mode server started (TrustStore = CA A)" ok $(alive)
[ "$(alive)" = ok ] || { tail -20 $W/server.log; exit 1; }
echo "     server pid $PID"

as() { # cn cmd...  (run an admin tool with that user's certificate)
  local cn=$1; shift
  PVFS2CERT_FILE=$T/$cn.pem PVFS2KEY_FILE=$T/$cn.key "$@"
}
rc() { "$@" >/dev/null 2>&1 && echo 0 || echo nonzero; }
ttl() { # cn timeout [sleep] -> ok|deny (cred-ttl-check with cn's certificate)
  local cn=$1 r; shift
  as $cn $CRED_TTL_CHECK "$@" >$W/ctc.out 2>&1; r=$?
  case $r in 0) echo ok;; 1) echo deny;; *) echo "error$r";; esac
}
owner() { as ofs-admin $ADM/pvfs2-stat $MNT/$1 2>/dev/null | awk '/Owner/ {print $3; exit}'; }
head -c 20000000 /dev/urandom > $W/in.bin
io() { # cn label want: 20 MB write + read back + ls
  local f=$MNT/d/f$RANDOM got=deny
  if as $1 $ADM/pvfs2-cp $W/in.bin $f >/dev/null 2>&1 &&
     as $1 $ADM/pvfs2-cp $f $W/out.bin >/dev/null 2>&1 &&
     cmp -s $W/in.bin $W/out.bin && as $1 $ADM/pvfs2-ls $MNT/d >/dev/null 2>&1
  then got=ok; fi
  rm -f $W/out.bin
  res "$2" $3 $got
}
admin_op() { # cn -> ok|deny
  as $1 $ADM/pvfs2-set-debugmask -m $MNT "none" >$W/adm.out 2>&1 && echo ok || echo deny
}

# --- 5: AdminIssuers + root squash by certificate subject
res "5a admin DN (LDAP uid 0, in AdminIssuers): admin request" ok $(admin_op ofs-admin)
as ofs-admin $ADM/pvfs2-mkdir $MNT/d >/dev/null 2>&1
as ofs-admin $ADM/pvfs2-chmod 777 $MNT/d >/dev/null 2>&1
res "5b admin DN mkdir is owned by uid 0" 0 "$(owner d)"
res "5c non-admin root DN (LDAP uid 0): admin request denied" deny $(admin_op ofs-root)
as ofs-root $ADM/pvfs2-mkdir $MNT/d/rootdir >/dev/null 2>&1
res "5d non-admin root DN mkdir squashed to uid 65534" 65534 "$(owner d/rootdir)"
res "5e regular DN (uid 5001): admin request denied" deny $(admin_op ofs-user)

# --- 4: live pki-mode I/O for a CA A user (after the admin made d world-writable)
io ofs-user "4a CA A user certificate: 20 MB write/read/ls" ok
io ofs-user "4b CA A user again (certificate now cached)" ok
as ofs-user $ADM/pvfs2-mkdir $MNT/d/userdir >/dev/null 2>&1
res "4c CA A user mkdir owned by LDAP uid 5001" 5001 "$(owner d/userdir)"
io ofs-userb "4d CA B user before CA B is trusted: rejected" deny
res "4e untrusted-CA user: pvfs2-ls exits non-zero" nonzero $(rc as ofs-userb $ADM/pvfs2-ls $MNT/d)
res "4f untrusted-CA user: pvfs2-stat exits non-zero" nonzero $(rc as ofs-userb $ADM/pvfs2-stat $MNT/d)
res "4g trusted user: pvfs2-ls and pvfs2-stat exit 0" 0:0 \
  "$(rc as ofs-user $ADM/pvfs2-ls $MNT/d):$(rc as ofs-user $ADM/pvfs2-stat $MNT/d)"
if [ -n "${CRED_TTL_CHECK:-}" ]; then
  res "4h pki: 3600 s credential accepted" ok $(ttl ofs-user 3600)
  res "4i pki: ten-year (315360000 s) credential rejected" deny $(ttl ofs-user 315360000)
  res "4j pki: expired credential (5 s, used after 7 s) rejected" deny $(ttl ofs-user 5 7)
  res "4k pki: log: lifetime exceeds MaxCredentialTimeoutSecs" ok \
    $(grep -q 'rejected: remaining lifetime .* exceeds MaxCredentialTimeoutSecs' $W/server.log && echo ok || echo no)
fi

reloads() { grep -cE 'Security: reload (OK|FAILED)' $W/server.log; }
hup() {
  local n0; n0=$(reloads)
  kill -HUP $PID
  for i in $(seq 1 50); do [ $(reloads) -gt $n0 ] && break; sleep 0.2; done
  grep -E 'Security: reload' $W/server.log | tail -2 | sed 's/^/     log: /'
}
last_ok() { grep -E 'Security: reload (OK|FAILED)' $W/server.log | tail -1 | grep -q 'reload OK' && echo ok || echo failed; }

# --- 6: SIGHUP swap of the CA bundle, same server
cp $T/ca-b.pem $TS
hup
res "6a SIGHUP with TrustStore = CA B: reload OK" ok $(last_ok)
io ofs-userb "6b CA B user accepted right after SIGHUP" ok
io ofs-user "6c CA A user (cached before) rejected right after SIGHUP" deny
res "6d CA A admin DN rejected too" deny $(admin_op ofs-admin)
res "6d2 rejected CA A user: pvfs2-ls and pvfs2-stat exit non-zero" nonzero:nonzero \
  "$(rc as ofs-user $ADM/pvfs2-ls $MNT/d):$(rc as ofs-user $ADM/pvfs2-stat $MNT/d)"
as ofs-userb $ADM/pvfs2-ls $MNT/d >/dev/null 2>&1
res "6e reload reported the CA change and a cache purge" ok \
  $(grep 'CA TrustStore' $W/server.log | tail -1 | grep -qE 'changed; purged [1-9]' && echo ok || echo no)

# --- 7: fail-safe refusal of bad bundles
cp $TS $TS.good
printf -- '-----BEGIN CERTIFICATE-----\nnot base64 at all\n-----END CERTIFICATE-----\n' > $TS
hup
res "7a corrupt TrustStore: reload FAILED, server alive" failed:ok "$(last_ok):$(alive)"
io ofs-userb "7b CA B user still accepted (previous CA kept)" ok
io ofs-user "7c CA A user still rejected" deny
: > $TS
hup
res "7d empty TrustStore: reload FAILED, server alive" failed:ok "$(last_ok):$(alive)"
cp $T/ofs-user.pem $TS
hup
res "7e leaf (non-CA) certificate as TrustStore: refused" failed $(last_ok)
rm -f $TS
hup
res "7f missing TrustStore: refused" failed $(last_ok)
io ofs-userb "7g CA B user still accepted after the refusals" ok

# --- 8: bundle of both CAs, unchanged reload, burst
cat $T/ca-a.pem $T/ca-b.pem > $TS
hup
io ofs-user "8a TrustStore = CA A + CA B bundle: CA A user accepted" ok
io ofs-userb "8b bundle: CA B user accepted" ok
hup
res "8c reload with the same bundle: CA unchanged, nothing purged" ok \
  $(grep 'CA TrustStore' $W/server.log | tail -1 | grep -q 'unchanged; purged 0' && echo ok || echo no)
for i in $(seq 1 20); do kill -HUP $PID; done
sleep 3
res "8d server alive after 20 back-to-back SIGHUPs" ok $(alive)
io ofs-user "8e CA A user I/O after the burst" ok
res "8f same server pid throughout (never restarted)" ok \
  $( [ "$(pgrep -f "$W/fs.conf" | head -1)" = "$PID" ] && echo ok || echo no)
echo "     crash lines in log: $(grep -ciE 'segfault|SIGSEGV|\[bt\]' $W/server.log)"

# --- 9: clean shutdown, no leftovers
cleanup; trap - EXIT
LEFT=$(pgrep -f "$W/fs.conf|$L/slapd.conf" | wc -l)
res "9  no pvfs2-server or slapd process left" 0 $LEFT
echo "pki-smoke: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ]
