#!/bin/bash
# Live OFSENC1 directory-boundary tests.
# usage: enc-boundary-smoke.sh <install-prefix> <base-tcp-port> [none|key|pki]
# Starts two metadata servers and two I/O servers on localhost.
set -u
INST=$1; PORT=$2; MODE=${3:-none}
ADM=$INST/bin
export LD_LIBRARY_PATH=$INST/lib
W=/tmp/ofs-bound.$PORT
rm -rf "$W"; mkdir -p "$W/k" "$W/m1" "$W/m2" "$W/d1" "$W/d2"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf "PASS %s\n" "$1"; }
bad() { FAIL=$((FAIL+1)); printf "FAIL %s\n" "$1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }

P1=$PORT; P2=$((PORT+1)); P3=$((PORT+2)); P4=$((PORT+3))
SEC=""
if [ "$MODE" = key ]; then
  openssl genpkey -algorithm ED25519 -out $W/k/c.pem 2>/dev/null
  chmod 600 $W/k/c.pem
  : > $W/k/ks
  for p in $PORT $((PORT+1)) $((PORT+2)) $((PORT+3)); do
    openssl genpkey -algorithm ED25519 -out $W/k/s$p.pem 2>/dev/null
    chmod 600 $W/k/s$p.pem
    echo "S:localhost_tcp$p" >> $W/k/ks
    openssl pkey -in $W/k/s$p.pem -pubout >> $W/k/ks 2>/dev/null
  done
  echo "C:$(hostname)" >> $W/k/ks
  openssl pkey -in $W/k/c.pem -pubout >> $W/k/ks 2>/dev/null
  mkdir -p $INST/etc
  cp $W/k/c.pem $INST/etc/pvfs2-clientkey.pem
  export PVFS2KEY_FILE=$W/k/c.pem
  SEC="--keystore $W/k/ks --serverkey $W/k/s${PORT}.pem"
elif [ "$MODE" = pki ]; then
  LPORT=$((PORT+20))
  mkdir -p $W/ldap/db $W/pki
  SCHEMA=/etc/ldap/schema; MODS=/usr/lib/ldap
  [ -x /usr/sbin/slapd ] || { echo "SKIP pki: slapd not installed"; exit 77; }
  cat > $W/ldap/slapd.conf <<EOF
include $SCHEMA/core.schema
include $SCHEMA/cosine.schema
include $SCHEMA/inetorgperson.schema
include $SCHEMA/nis.schema
modulepath $MODS
moduleload back_mdb
pidfile $W/ldap/slapd.pid
database mdb
maxsize 10485760
suffix "dc=ofs,dc=test"
directory $W/ldap/db
access to * by * read
EOF
  { echo 'dn: dc=ofs,dc=test'; echo 'objectClass: dcObject'; echo 'objectClass: organization'; echo 'o: ofs-test'; echo 'dc: ofs'; echo
    echo 'dn: ou=people,dc=ofs,dc=test'; echo 'objectClass: organizationalUnit'; echo 'ou: people'; echo
    for u in "ofs-user 5001" "ofs-admin 0"; do
      set -- $u
      printf 'dn: cn=%s,ou=people,dc=ofs,dc=test\nobjectClass: inetOrgPerson\nobjectClass: posixAccount\ncn: %s\nsn: %s\nuid: %s\nuidNumber: %s\ngidNumber: %s\nhomeDirectory: /nonexistent\n\n' $1 $1 $1 $1 $2 $2
    done
  } > $W/ldap/users.ldif
  /usr/sbin/slapadd -f $W/ldap/slapd.conf -l $W/ldap/users.ldif >$W/ldap/slapadd.log 2>&1 || exit 2
  /usr/sbin/slapd -f $W/ldap/slapd.conf -h ldap://127.0.0.1:$LPORT/ >$W/ldap/slapd.log 2>&1
  sleep 1
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
    -subj "/O=ofs-test/CN=ofs-ca" -addext basicConstraints=critical,CA:TRUE \
    -keyout $W/pki/ca.key -out $W/pki/ca.pem >/dev/null 2>&1
  for cn in ofs-user ofs-admin; do
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/O=ofs-test/CN=$cn" \
      -keyout $W/pki/$cn.key -out $W/pki/$cn.csr >/dev/null 2>&1
    openssl x509 -req -in $W/pki/$cn.csr -CA $W/pki/ca.pem -CAkey $W/pki/ca.key -CAcreateserial \
      -days 1 -out $W/pki/$cn.pem >/dev/null 2>&1
    chmod 600 $W/pki/$cn.key
  done
  : > $W/k/ks
  for p in $PORT $((PORT+1)) $((PORT+2)) $((PORT+3)); do
    openssl genpkey -algorithm ED25519 -out $W/k/s$p.pem 2>/dev/null
    chmod 600 $W/k/s$p.pem
    echo "S:localhost_tcp$p" >> $W/k/ks
    openssl pkey -in $W/k/s$p.pem -pubout >> $W/k/ks 2>/dev/null
  done
  SEC="--cafile $W/pki/ca.pem --serverkey $W/k/s${PORT}.pem --ldaphosts ldap://127.0.0.1:$LPORT --ldapsearchroot ou=people,dc=ofs,dc=test"
  export PVFS2CERT_FILE=$W/pki/ofs-user.pem PVFS2KEY_FILE=$W/pki/ofs-user.key
fi

perl $ADM/pvfs2-genconfig --quiet --protocol tcp \
  --metaspec "tcp://localhost:$P1:$W/m1,tcp://localhost:$P2:$W/m2" \
  --iospec "tcp://localhost:$P3:$W/d1,tcp://localhost:$P4:$W/d2" \
  --logfile $W/server.log $SEC $W/fs.conf < /dev/null || exit 2
if [ "$MODE" = pki ]; then
  sed -i -E 's/^(\s*)CAFile /\1TrustStore /' $W/fs.conf
  sed -i "/<Security>/a\\        KeyStore $W/k/ks" $W/fs.conf
  sed -i "/<Security>/a\\        AdminIssuers /O=ofs-test/CN=ofs-admin" $W/fs.conf
fi
if [ "$MODE" = key ] || [ "$MODE" = pki ]; then
  python3 - "$W/fs.conf" "$W/k" <<'PY'
import re, sys
conf, kdir = sys.argv[1], sys.argv[2]
text = open(conf).read()
def repl(m):
    alias = m.group(1)
    port = alias.rsplit("tcp", 1)[-1]
    return m.group(0).replace(m.group(2), "%s/s%s.pem" % (kdir, port))
text = re.sub(r"Server\s+(\S+)[\s\S]*?ServerKey\s+(\S+)", repl, text)
# ServerKey inside <Security> is applied by every server; the last key
# wins.  Keep each server's key on its <ServerOptions> line instead.
def hoist(m):
    block = m.group(0)
    key = re.search(r"\n\t\tServerKey\s+(\S+)", block)
    if not key:
        return block
    block = block.replace(key.group(0), "", 1)
    return block.replace("\t<Security>", "\tServerKey %s\n\t<Security>" % key.group(1), 1)
text = re.sub(r"<ServerOptions>[\s\S]*?</ServerOptions>", hoist, text)
open(conf, "w").write(text)
PY
fi

# enforcement off first: ordinary tools still work
echo "tcp://localhost:$P1/orangefs /mnt/ofs-bound-$PORT pvfs2 defaults 0 0" > $W/tab
export PVFS2TAB_FILE=$W/tab
start_servers() {
  for p in $P1 $P2 $P3 $P4; do
    $INST/sbin/pvfs2-server $W/fs.conf -a localhost -p $W/pid.$p --bind-specific 2>/dev/null || \
    $INST/sbin/pvfs2-server $W/fs.conf -a localhost 2>/dev/null || true
  done
}
python3 - "$W/fs.conf" "$INST/sbin/pvfs2-server" <<'PY'
import re, subprocess, sys
conf, srv = sys.argv[1], sys.argv[2]
aliases = re.findall(r'Alias\s+(\S+)', open(conf).read())
for a in aliases:
    subprocess.call([srv, conf, "-f", "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
for a in aliases:
    subprocess.call([srv, conf, "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
PY
sleep 4
M=/mnt/ofs-bound-$PORT
trap 'python3 - "'$W'/fs.conf" "'$INST'/sbin/pvfs2-server" <<'"'"'PY'"'"'
import re, subprocess, sys
text=open(sys.argv[1]).read()
for a in re.findall(r"Alias\s+(\S+)", text):
    subprocess.call(["pkill","-f", sys.argv[1]])
PY
[ -f "'$W'/ldap/slapd.pid" ] && kill $(cat "'$W'/ldap/slapd.pid") 2>/dev/null
' EXIT

if [ "$MODE" = pki ]; then
  PVFS2CERT_FILE=$W/pki/ofs-admin.pem PVFS2KEY_FILE=$W/pki/ofs-admin.key \
    $ADM/pvfs2-chmod 1777 $M >/dev/null 2>&1 || true
fi
$ADM/pvfs2-mkdir $M/plain >/dev/null 2>&1
echo hello > $W/plain.txt
check "enforcement off: pvfs2-cp into plain dir" "$ADM/pvfs2-cp $W/plain.txt $M/plain/a >/dev/null 2>&1"

# turn enforcement on and restart
sed -i 's/EncBoundaryEnforce no/EncBoundaryEnforce yes/' $W/fs.conf
grep -q 'EncBoundaryEnforce yes' $W/fs.conf || echo -e "\tEncBoundaryEnforce yes" >> $W/fs.conf
pkill -f "$W/fs.conf" 2>/dev/null || true
sleep 1
python3 - "$W/fs.conf" "$INST/sbin/pvfs2-server" <<'PY'
import re, subprocess, sys
text=open(sys.argv[1]).read()
for a in re.findall(r"Alias\s+(\S+)", text):
    subprocess.call([sys.argv[2], sys.argv[1], "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
PY
sleep 2

head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > $W/k/kek; echo >> $W/k/kek; chmod 600 $W/k/kek
export PVFS2_ENC_KEK_FILE=$W/k/kek
$ADM/pvfs2-mkdir $M/enc >/dev/null 2>&1
$ADM/pvfs2-mkdir $M/other >/dev/null 2>&1
check "policy set by owner via pvfs2-enc" "$ADM/pvfs2-enc policy set --kek-file $W/k/kek $M/enc >/dev/null"
check "plain mkdir inherits parent policy" "$ADM/pvfs2-mkdir $M/enc/sub >/dev/null 2>&1 && $ADM/pvfs2-enc policy get $M/enc/sub | grep -q 'alg=A256GCM'"
check "opt-out nests plaintext under encrypted dir" "$ADM/pvfs2-mkdir $M/enc/open >/dev/null 2>&1 && $ADM/pvfs2-enc policy optout $M/enc/open >/dev/null && $ADM/pvfs2-mkdir $M/enc/open/child >/dev/null 2>&1 && $ADM/pvfs2-enc policy get $M/enc/open/child | grep -q 'alg=NONE'"

echo secret-plain > $W/p.txt
check "unaware pvfs2-cp cannot write encrypted dir" "! $ADM/pvfs2-cp $W/p.txt $M/enc/leak >/dev/null 2>&1"
check "aware put into inherited subdir" "$ADM/pvfs2-enc put $W/p.txt $M/enc/sub/f >/dev/null 2>&1"
check "unaware pvfs2-cp cannot read ciphertext" "! $ADM/pvfs2-cp $M/enc/sub/f $W/raw >/dev/null 2>&1"
check "aware get decrypts" "$ADM/pvfs2-enc get $M/enc/sub/f $W/out >/dev/null 2>&1 && cmp -s $W/p.txt $W/out"

check "prepare same-policy rename" "$ADM/pvfs2-enc put $W/p.txt $M/enc/sub/g >/dev/null 2>&1"
# pvfs2 tools have no mv. Compile a small PVFS_sys_rename helper.
cat > $W/rn.c <<'EOF'
#include <stdio.h>
#include <string.h>
#include "pvfs2.h"
static int parent_of(const char *pvfs_path, PVFS_fs_id fs, PVFS_credential *cred,
                     char *entry, PVFS_object_ref *parent)
{
    char dir[PVFS_NAME_MAX];
    PVFS_sysresp_lookup lk;
    const char *slash;
    snprintf(dir, sizeof(dir), "%s", pvfs_path);
    slash = strrchr(dir, '/');
    if (!slash || slash == dir) return -1;
    snprintf(entry, 256, "%s", slash + 1);
    dir[slash - dir] = '\0';
    if (PVFS_sys_lookup(fs, dir, cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL)) return -1;
    *parent = lk.ref;
    return 0;
}
int main(int argc, char **argv) {
    PVFS_fs_id fs; char path[PVFS_NAME_MAX]; PVFS_credential cred;
    PVFS_object_ref pa, pb; char ea[256], eb[256]; int rc;
    if (PVFS_util_init_defaults() || PVFS_util_gen_credential_defaults(&cred)) return 2;
    if (PVFS_util_resolve(argv[1], &fs, path, PVFS_NAME_MAX)) return 2;
    if (parent_of(path, fs, &cred, ea, &pa)) return 2;
    if (PVFS_util_resolve(argv[2], &fs, path, PVFS_NAME_MAX)) return 2;
    if (parent_of(path, fs, &cred, eb, &pb)) return 2;
    rc = PVFS_sys_rename(ea, pa, eb, pb, &cred, NULL);
    PVFS_sys_finalize();
    return rc == 0 ? 0 : 1;
}
EOF
gcc -o $W/rn $W/rn.c -I$INST/include -L$INST/lib -lpvfs2 -lpthread >$W/rn.build 2>&1
check "rename helper built" "[ -x $W/rn ]"
check "same-directory rename allowed" "$W/rn $M/enc/sub/g $M/enc/sub/g2"
check "cross-boundary file rename refused" "[ -x $W/rn ] && ! $W/rn $M/enc/sub/f $M/other/f"
check "source still present after refused rename" "$ADM/pvfs2-stat $M/enc/sub/f >/dev/null 2>&1 && ! $ADM/pvfs2-stat $M/other/f >/dev/null 2>&1"
check "cross-boundary directory rename refused" "[ -x $W/rn ] && ! $W/rn $M/enc/sub $M/other/sub"
check "staging rename inside encrypted dir" "$ADM/pvfs2-enc put $W/p.txt $M/enc/stage >/dev/null 2>&1 && $W/rn $M/enc/stage $M/enc/final && $ADM/pvfs2-enc get $M/enc/final $W/st >/dev/null 2>&1 && cmp -s $W/p.txt $W/st"

check "ordinary client cannot strip header" "! $ADM/pvfs2-xattr -r -k user.ofs.enc.hdr $M/enc/final >/dev/null 2>&1"
# aware rewrite: fresh DEK, header replaced, same KEK, plaintext round-trips
H1=$($ADM/pvfs2-xattr -t -k user.ofs.enc.hdr $M/enc/final | sed -n 's/.*Value : "\(.*\)"/\1/p')
echo rewritten > $W/p2.txt
check "aware rewrite replaces header" "$ADM/pvfs2-enc put $W/p2.txt $M/enc/final >/dev/null 2>&1 && $ADM/pvfs2-enc get $M/enc/final $W/p2.out >/dev/null 2>&1 && cmp -s $W/p2.txt $W/p2.out"
H2=$($ADM/pvfs2-xattr -t -k user.ofs.enc.hdr $M/enc/final | sed -n 's/.*Value : "\(.*\)"/\1/p')
check "rewrite changed the header" "[ -n \"$H1\" ] && [ \"$H1\" != \"$H2\" ]"
check "ordinary client cannot replace header" "! $ADM/pvfs2-xattr -s -k user.ofs.enc.hdr -v \"$H2\" $M/enc/final >/dev/null 2>&1"
check "ordinary client cannot clear policy" "! $ADM/pvfs2-xattr -r -k user.ofs.enc.policy $M/enc >/dev/null 2>&1"
check "owner can clear policy on empty dir" "$ADM/pvfs2-mkdir $M/tmppol >/dev/null && $ADM/pvfs2-enc policy set --kek-file $W/k/kek $M/tmppol >/dev/null && $ADM/pvfs2-enc policy clear $M/tmppol && $ADM/pvfs2-enc policy get $M/tmppol | grep -q 'no encryption policy'"

# Stage a replacement in the same directory and rename it over the live
# name.  A concurrent reader must see only the old plaintext or the new
# plaintext, and the live name must keep a header throughout.
echo old-bytes > $W/old.txt
echo new-bytes > $W/new.txt
$ADM/pvfs2-enc put $W/old.txt $M/enc/sub/live >/dev/null 2>&1
: > $W/reader.log
(
  end=$((SECONDS+8))
  while [ $SECONDS -lt $end ]; do
    # A lookup can land on the object that rename is replacing.  The name
    # stays present, so one retry must see either complete version.
    got=0
    if $ADM/pvfs2-enc get $M/enc/sub/live $W/reader.out >/dev/null 2>&1; then
      got=1
    elif $ADM/pvfs2-enc get $M/enc/sub/live $W/reader.out >/dev/null 2>&1; then
      got=1
    fi
    if [ $got = 1 ] && { cmp -s $W/old.txt $W/reader.out || cmp -s $W/new.txt $W/reader.out; }; then
      echo ok >> $W/reader.log
    elif [ $got = 1 ]; then
      echo bad >> $W/reader.log
    else
      echo miss >> $W/reader.log
    fi
    hdr=$($ADM/pvfs2-xattr -t -k user.ofs.enc.hdr $M/enc/sub/live 2>/dev/null | sed -n 's/.*Value : "\(.*\)"/\1/p')
    if [ -z "$hdr" ]; then
      hdr=$($ADM/pvfs2-xattr -t -k user.ofs.enc.hdr $M/enc/sub/live 2>/dev/null | sed -n 's/.*Value : "\(.*\)"/\1/p')
    fi
    case "$hdr" in
      OFSENC1\;*) echo hdr >> $W/reader.log ;;
      *) echo nohdr >> $W/reader.log ;;
    esac
  done
) &
RPID=$!
sleep 1
stage_ok=1
for n in 1 2 3 4; do
  if [ $((n % 2)) -eq 1 ]; then src=$W/new.txt; else src=$W/old.txt; fi
  $ADM/pvfs2-enc put $src $M/enc/sub/.live.new >/dev/null 2>&1 || stage_ok=0
  $W/rn $M/enc/sub/.live.new $M/enc/sub/live || stage_ok=0
done
wait $RPID
check "same-directory stage and rename replaces encrypted file" "[ $stage_ok = 1 ] && $ADM/pvfs2-enc get $M/enc/sub/live $W/live.out >/dev/null 2>&1 && cmp -s $W/old.txt $W/live.out"
check "concurrent reader saw only complete old or new plaintext" "grep -q '^ok$' $W/reader.log && ! grep -q '^bad$' $W/reader.log && ! grep -q '^miss$' $W/reader.log"
check "concurrent reader always saw an encryption header" "grep -q '^hdr$' $W/reader.log && ! grep -q '^nohdr$' $W/reader.log"
check "unaware read stays refused after stage and rename" "! $ADM/pvfs2-cp $M/enc/sub/live $W/raw2 >/dev/null 2>&1"

# A plaintext directory has no policy stamp.  Rename is CRDIRENT, so the
# server must not treat that missing stamp as a brand-new directory.
$ADM/pvfs2-mkdir $M/plain/emptydir >/dev/null 2>&1
$ADM/pvfs2-mkdir $M/plain/fulldir >/dev/null 2>&1
echo plain-bytes > $W/plainmove.txt
$ADM/pvfs2-cp $W/plainmove.txt $M/plain/fulldir/f >/dev/null 2>&1
check "empty plaintext dir cannot move into encrypted dir" "! $W/rn $M/plain/emptydir $M/enc/emptydir && $ADM/pvfs2-stat $M/plain/emptydir >/dev/null 2>&1"
check "non-empty plaintext dir cannot move into encrypted dir" "! $W/rn $M/plain/fulldir $M/enc/fulldir && $ADM/pvfs2-cp $M/plain/fulldir/f $W/plain.out >/dev/null 2>&1 && cmp -s $W/plainmove.txt $W/plain.out"
check "plaintext dir cannot move into inherited encrypted subdir" "! $W/rn $M/plain/emptydir $M/enc/sub/emptydir && $ADM/pvfs2-stat $M/plain/emptydir >/dev/null 2>&1"
check "plaintext dir can move into opt-out dir" "$W/rn $M/plain/emptydir $M/enc/open/emptydir && $ADM/pvfs2-stat $M/enc/open/emptydir >/dev/null 2>&1"
check "new directory still inherits parent policy" "$ADM/pvfs2-mkdir $M/enc/fresh >/dev/null 2>&1 && $ADM/pvfs2-enc policy get $M/enc/fresh | grep -q 'alg=A256GCM'"
if [ -x $ADM/pvfs2-ln ]; then
  $ADM/pvfs2-ln -s target $M/plain/lnk >/dev/null 2>&1 || true
  check "plaintext symlink cannot move into encrypted dir" "! $W/rn $M/plain/lnk $M/enc/lnk && $ADM/pvfs2-stat $M/plain/lnk >/dev/null 2>&1"
fi

# Objects created while enforcement is off have no unlinked marker and
# no bind stamp.  Turning enforcement on must not make them look new.
pkill -f "$W/fs.conf" 2>/dev/null || true
sleep 1
sed -i 's/EncBoundaryEnforce yes/EncBoundaryEnforce no/' $W/fs.conf
python3 - "$W/fs.conf" "$INST/sbin/pvfs2-server" <<'PY'
import re, subprocess, sys
conf, srv = sys.argv[1], sys.argv[2]
for a in re.findall(r'Alias\s+(\S+)', open(conf).read()):
    subprocess.call([srv, conf, "-f", "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
for a in re.findall(r'Alias\s+(\S+)', open(conf).read()):
    subprocess.call([srv, conf, "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
PY
sleep 3
$ADM/pvfs2-mkdir $M/predir >/dev/null 2>&1
echo pre-bytes > $W/pre.txt
$ADM/pvfs2-cp $W/pre.txt $M/predir/f >/dev/null 2>&1
$ADM/pvfs2-cp $W/pre.txt $M/prefile >/dev/null 2>&1
$ADM/pvfs2-ln -s pretarget $M/prelnk >/dev/null 2>&1 || true
pkill -f "$W/fs.conf" 2>/dev/null || true
sleep 1
sed -i 's/EncBoundaryEnforce no/EncBoundaryEnforce yes/' $W/fs.conf
python3 - "$W/fs.conf" "$INST/sbin/pvfs2-server" <<'PY'
import re, subprocess, sys
conf, srv = sys.argv[1], sys.argv[2]
for a in re.findall(r'Alias\s+(\S+)', open(conf).read()):
    subprocess.call([srv, conf, "-f", "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
for a in re.findall(r'Alias\s+(\S+)', open(conf).read()):
    subprocess.call([srv, conf, "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
PY
sleep 3
check "pre-existing unstamped dir cannot move into encrypted dir" "! $W/rn $M/predir $M/enc/predir && $ADM/pvfs2-cp $M/predir/f $W/pre.out >/dev/null 2>&1 && cmp -s $W/pre.txt $W/pre.out"
check "pre-existing unstamped file cannot move into encrypted dir" "! $W/rn $M/prefile $M/enc/prefile && $ADM/pvfs2-cp $M/prefile $W/pre.out >/dev/null 2>&1 && cmp -s $W/pre.txt $W/pre.out"
check "pre-existing unstamped symlink cannot move into encrypted dir" "! $W/rn $M/prelnk $M/enc/prelnk && $ADM/pvfs2-stat $M/prelnk >/dev/null 2>&1"

# Replacing rename is CHDIRENT.  Compare the incoming object with the
# destination directory, and refuse a still-unlinked object.
$ADM/pvfs2-mkdir $M/enc/repldst >/dev/null 2>&1
$ADM/pvfs2-mkdir $M/plain/replsrc >/dev/null 2>&1
check "plaintext dir cannot replace encrypted dir" "! $W/rn $M/plain/replsrc $M/enc/repldst && $ADM/pvfs2-stat $M/enc/repldst >/dev/null 2>&1"
$ADM/pvfs2-mkdir $M/enc/replsame >/dev/null 2>&1
check "same-policy dir can replace encrypted dir" "$W/rn $M/enc/replsame $M/enc/repldst && $ADM/pvfs2-stat $M/enc/repldst >/dev/null 2>&1"
echo plain-repl > $W/plainrepl.txt
$ADM/pvfs2-cp $W/plainrepl.txt $M/plain/replfile >/dev/null 2>&1
check "plaintext file cannot replace encrypted file" "! $W/rn $M/plain/replfile $M/enc/final && $ADM/pvfs2-enc get $M/enc/final $W/enc.out >/dev/null 2>&1"

# Header without a bind stamp: create the encrypted file while enforcement is off.
pkill -f "$W/fs.conf" 2>/dev/null || true
sleep 1
sed -i 's/EncBoundaryEnforce yes/EncBoundaryEnforce no/' $W/fs.conf
python3 - "$W/fs.conf" "$INST/sbin/pvfs2-server" <<'PY'
import re, subprocess, sys
conf, srv = sys.argv[1], sys.argv[2]
for a in re.findall(r'Alias\s+(\S+)', open(conf).read()):
    subprocess.call([srv, conf, "-f", "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
for a in re.findall(r'Alias\s+(\S+)', open(conf).read()):
    subprocess.call([srv, conf, "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
PY
sleep 3
echo header-only > $W/hdronly.txt
$ADM/pvfs2-enc put $W/hdronly.txt $M/enc/hdronly >/dev/null 2>&1
pkill -f "$W/fs.conf" 2>/dev/null || true
sleep 1
sed -i 's/EncBoundaryEnforce no/EncBoundaryEnforce yes/' $W/fs.conf
python3 - "$W/fs.conf" "$INST/sbin/pvfs2-server" <<'PY'
import re, subprocess, sys
conf, srv = sys.argv[1], sys.argv[2]
for a in re.findall(r'Alias\s+(\S+)', open(conf).read()):
    subprocess.call([srv, conf, "-f", "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
for a in re.findall(r'Alias\s+(\S+)', open(conf).read()):
    subprocess.call([srv, conf, "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
PY
sleep 3
$ADM/pvfs2-cp $W/plainrepl.txt $M/plain/replhdr >/dev/null 2>&1
check "plaintext file cannot replace header-only encrypted file" "! $W/rn $M/plain/replhdr $M/enc/hdronly && $ADM/pvfs2-enc get $M/enc/hdronly $W/hdr.out >/dev/null 2>&1 && cmp -s $W/hdronly.txt $W/hdr.out"
echo rewritten > $W/hdrnew.txt
$ADM/pvfs2-enc put $W/hdrnew.txt $M/enc/.hdronly.new >/dev/null 2>&1
check "staged rewrite can replace header-only encrypted file" "$W/rn $M/enc/.hdronly.new $M/enc/hdronly && $ADM/pvfs2-enc get $M/enc/hdronly $W/hdr.out >/dev/null 2>&1 && cmp -s $W/hdrnew.txt $W/hdr.out"

if true; then
  cat > $W/stamp.c <<'EOF'
#include <stdio.h>
#include <string.h>
#include "pvfs2.h"
int main(int argc, char **argv) {
    PVFS_fs_id fs; char path[PVFS_NAME_MAX]; PVFS_credential cred;
    PVFS_sysresp_lookup lk; PVFS_ds_keyval key, val; PVFS_hint hint = PVFS_HINT_NULL;
    uint32_t one = 1; int rc;
    if (PVFS_util_init_defaults() || PVFS_util_gen_credential_defaults(&cred)) return 2;
    if (PVFS_util_resolve(argv[1], &fs, path, PVFS_NAME_MAX)) return 2;
    if (PVFS_sys_lookup(fs, path, &cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL)) return 2;
    key.buffer = "user.ofs.enc.bind"; key.buffer_sz = strlen(key.buffer) + 1;
    val.buffer = "!unlinked"; val.buffer_sz = 10;
    PVFS_hint_add(&hint, "pvfs.hint.enc_stamp", sizeof(one), &one);
    rc = PVFS_sys_seteattr(lk.ref, &cred, &key, &val, 0, hint);
    PVFS_hint_free(&hint);
    PVFS_sys_finalize();
    return rc == 0 ? 0 : 1;
}
EOF
  gcc -o $W/stamp $W/stamp.c -I$INST/include -L$INST/lib -lpvfs2 -lpthread >$W/stamp.build 2>&1
  if [ "$MODE" = pki ]; then
    check "uid 0 stamp hint cannot set the unlinked marker" "! PVFS2CERT_FILE=$W/pki/ofs-admin.pem PVFS2KEY_FILE=$W/pki/ofs-admin.key $W/stamp $M/plain && $ADM/pvfs2-xattr -t -k user.ofs.enc.bind $M/plain 2>/dev/null | grep -vq '!unlinked'"
  else
    check "uid 0 stamp hint cannot set the unlinked marker" "! sudo -n env PVFS2TAB_FILE=$W/tab LD_LIBRARY_PATH=$INST/lib PVFS2KEY_FILE=${PVFS2KEY_FILE:-} $W/stamp $M/plain && $ADM/pvfs2-xattr -t -k user.ofs.enc.bind $M/plain 2>/dev/null | grep -vq '!unlinked'"
  fi
  $ADM/pvfs2-mkdir $M/plain/stampdir >/dev/null 2>&1
  check "plain dir stays outside encrypted dir after refused stamp" "! $W/rn $M/plain/stampdir $M/enc/plainmoved && $ADM/pvfs2-stat $M/plain/stampdir >/dev/null 2>&1"
fi

# Force a distributed-directory split, then replace names in that directory.
$ADM/pvfs2-mkdir -i 1 -x 2 -s 2 $M/enc/split >/dev/null 2>&1
for n in 1 2 3 4 5 6 7 8; do
  echo split > $W/split.txt
  $ADM/pvfs2-enc put $W/split.txt $M/enc/split/f$n >/dev/null 2>&1
done
$ADM/pvfs2-enc put $W/split.txt $M/enc/split/src >/dev/null 2>&1
check "same-policy replace works in a split directory" "$W/rn $M/enc/split/src $M/enc/split/f1 && $ADM/pvfs2-enc get $M/enc/split/f1 $W/split.out >/dev/null 2>&1"
echo plain-split > $W/plainsplit.txt
$ADM/pvfs2-cp $W/plainsplit.txt $M/plain/splitplain >/dev/null 2>&1
check "plaintext replace is refused in a split directory" "! $W/rn $M/plain/splitplain $M/enc/split/f2 && $ADM/pvfs2-enc get $M/enc/split/f2 $W/split.out >/dev/null 2>&1"

# Unstuffing adds datafiles.  Those datafiles must carry the metafile bind
# so an unaware read of the expanded file stays refused.
pkill -f "$W/fs.conf" 2>/dev/null || true
sleep 1
sed -i 's/FileStuffing no/FileStuffing yes/' $W/fs.conf
python3 - "$W/fs.conf" "$INST/sbin/pvfs2-server" <<'PY'
import re, subprocess, sys
conf, srv = sys.argv[1], sys.argv[2]
for a in re.findall(r'Alias\s+(\S+)', open(conf).read()):
    subprocess.call([srv, conf, "-f", "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
for a in re.findall(r'Alias\s+(\S+)', open(conf).read()):
    subprocess.call([srv, conf, "-a", a], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
PY
sleep 3
dd if=/dev/zero of=$W/big.txt bs=1024 count=64 2>/dev/null
$ADM/pvfs2-enc put $W/big.txt $M/enc/big >/dev/null 2>&1
check "unstuffed encrypted file stays unreadable to unaware client" "$ADM/pvfs2-enc get $M/enc/big $W/big.out >/dev/null 2>&1 && cmp -s $W/big.txt $W/big.out && ! $ADM/pvfs2-cp $M/enc/big $W/big.raw >/dev/null 2>&1"

echo "enc-boundary-smoke($MODE): $PASS passed, $FAIL failed"
[ $FAIL = 0 ]
