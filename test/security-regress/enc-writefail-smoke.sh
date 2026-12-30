#!/bin/bash
# Failed/short encrypted write smoke test for pvfs2-enc.
# usage: enc-writefail-smoke.sh <build-dir> <base-tcp-port>
# Starts four default-security servers on one host (ports base..base+3),
# writes encrypted objects, stops one server, wipes its storage (the
# stale-precreated-datafile case seen when a RAM-backed server pod is
# recreated empty), restarts it, and checks every new pvfs2-enc put:
#   - success (rc 0) only if the object reads back byte-exact, or
#   - failure (rc != 0) with no user.ofs.enc.hdr and, when this put created
#     the object, the incomplete object removed.
# Also checks a rewrite of an existing object is either exact or fails
# closed without a header, and that usage/missing-source exit codes hold.
set -u
OBJ=$1; BASE=$2
A=$OBJ/src/apps/admin
W=/tmp/ofs-writefail.$BASE; rm -rf $W; mkdir -p $W/lib
ln -sf $OBJ/lib/libpvfs2.so $W/lib/libpvfs2.so.2.10.0
export LD_LIBRARY_PATH=$W/lib
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf "PASS %s\n" "$1"; }
bad() { FAIL=$((FAIL+1)); printf "FAIL %s\n" "$1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }
PORTS="$BASE $((BASE+1)) $((BASE+2)) $((BASE+3))"
cleanup() {
  for p in $PORTS; do kill $(cat $W/pid.$p 2>/dev/null) 2>/dev/null; done
  sleep 1
  for p in $PORTS; do pkill -f "$W/fs.conf -a localhost_tcp$p" 2>/dev/null; done
}
trap cleanup EXIT
SPECS=""
for p in $PORTS; do SPECS="$SPECS,tcp://localhost:$p"; done
SPECS=$(echo "$SPECS" | sed 's/^,//')
perl $A/pvfs2-genconfig --quiet --protocol tcp --iospec "$SPECS" --metaspec "$SPECS" \
  --storage $W/data --metadata $W/meta --logfile $W/server.log $W/fs.conf < /dev/null >/dev/null 2>&1 || exit 2
for p in $PORTS; do
  $OBJ/src/server/pvfs2-server $W/fs.conf -f -a localhost_tcp$p >/dev/null 2>&1
  $OBJ/src/server/pvfs2-server $W/fs.conf -a localhost_tcp$p -p $W/pid.$p >/dev/null 2>&1
done
sleep 3
echo "tcp://localhost:$BASE/orangefs /mnt/ofs-wf-$BASE pvfs2 defaults 0 0" > $W/tab
export PVFS2TAB_FILE=$W/tab
M=/mnt/ofs-wf-$BASE
head -c 32 /dev/urandom > $W/kek; chmod 600 $W/kek
export PVFS2_ENC_KEK_FILE=$W/kek
$A/pvfs2-mkdir $M/d >/dev/null 2>&1 || { echo "FAIL mkdir"; exit 1; }
head -c 2000000 /dev/urandom > $W/f2m
head -c 300000 /dev/urandom > $W/f300k

has_hdr() { $A/pvfs2-xattr -t -k user.ofs.enc.hdr "$1" 2>/dev/null | grep -q OFSENC1; }
present() { $A/pvfs2-stat "$1" >/dev/null 2>&1; }

for i in $(seq 1 24); do
  $A/pvfs2-enc put $W/f2m $M/d/pre$i >/dev/null 2>&1 || bad "pre-wipe put pre$i"
done
check "24 encrypted objects written before the wipe" "[ $($A/pvfs2-ls $M/d 2>/dev/null | grep -c '^pre') = 24 ]"

LAST=$((BASE+3))
kill $(cat $W/pid.$LAST); sleep 1
rm -rf $W/data-localhost_tcp$LAST $W/meta-localhost_tcp$LAST
$OBJ/src/server/pvfs2-server $W/fs.conf -f -a localhost_tcp$LAST >/dev/null 2>&1
$OBJ/src/server/pvfs2-server $W/fs.conf -a localhost_tcp$LAST -p $W/pid.$LAST >/dev/null 2>&1
sleep 3

exact=0; fc=0; silent=0; left=0; hdrleft=0; removed=0
for i in $(seq 1 32); do
  src=$W/f2m; [ $((i % 2)) = 0 ] && src=$W/f300k
  $A/pvfs2-enc put $src $M/d/new$i >/dev/null 2>$W/err.$i; rc=$?
  if [ $rc = 0 ]; then
    if $A/pvfs2-enc get $M/d/new$i $W/out >/dev/null 2>&1 && cmp -s $src $W/out; then exact=$((exact+1)); else silent=$((silent+1)); fi
  else
    fc=$((fc+1))
    if present $M/d/new$i; then left=$((left+1)); fi
    if has_hdr $M/d/new$i; then hdrleft=$((hdrleft+1)); fi
    grep -q "removed incomplete object" $W/err.$i && removed=$((removed+1))
  fi
done
echo "after wipe: exact=$exact failed-closed=$fc silent=$silent leftover-objects=$left leftover-headers=$hdrleft removed=$removed"
check "no put reported success unless the object reads back exact" "[ $silent = 0 ]"
check "failed puts left no incomplete object behind" "[ $left = 0 ]"
check "failed puts left no user.ofs.enc.hdr" "[ $hdrleft = 0 ]"
check "failed puts reported removal of the incomplete object ($removed of $fc)" "[ $fc = 0 ] || [ $removed = $fc ]"
check "at least one failed write was exercised after the wipe" "[ $fc -ge 1 ]"

victim=""
for i in $(seq 1 32); do
  if $A/pvfs2-enc get $M/d/new$i $W/out >/dev/null 2>&1; then victim=new$i; break; fi
done
if [ -n "$victim" ]; then
  $A/pvfs2-enc put $W/f300k $M/d/$victim >/dev/null 2>$W/rw.err; rc=$?
  if [ $rc = 0 ]; then
    check "rewrite of $victim succeeded and reads back exact" "$A/pvfs2-enc get $M/d/$victim $W/out >/dev/null 2>&1 && cmp -s $W/f300k $W/out"
  else
    check "failed rewrite of $victim exits non-zero and leaves no header" "! has_hdr $M/d/$victim"
    check "failed rewrite of $victim keeps the existing name" "present $M/d/$victim"
  fi
else
  echo "note: no readable post-wipe object available for the rewrite check"
fi

$A/pvfs2-enc put >/dev/null 2>&1; check "usage error exits 2" "[ $? = 2 ]"
$A/pvfs2-enc put $W/does-not-exist $M/d/nosrc >/dev/null 2>&1; rc=$?
check "missing source exits 1 and creates nothing (rc=$rc)" "[ $rc = 1 ] && ! present $M/d/nosrc"

echo "enc-writefail-smoke: $PASS passed, $FAIL failed"
[ $FAIL = 0 ]
