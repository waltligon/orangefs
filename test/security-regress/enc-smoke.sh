#!/bin/bash
# Live client-side encrypted-object smoke test (OFS-ENC-v1, pvfs2-enc).
# usage: enc-smoke.sh <install-prefix> <tcp-port>
# Needs a key-mode build installed at <install-prefix> (make install); it
# overwrites <install-prefix>/etc/pvfs2-clientkey.pem and uses /tmp.
# Proves the server only ever stores ciphertext (a plaintext marker is
# absent from the server's storage directory), the client decrypts exact
# bytes (whole file and arbitrary byte ranges), and tamper, wrong KEK,
# header copied to another object and rewrite behave as designed.
set -u
INST=$1; PORT=$2
ADM=$INST/bin
export LD_LIBRARY_PATH=$INST/lib
CKEY=$INST/etc/pvfs2-clientkey.pem
mkdir -p $INST/etc
PASS=0; FAIL=0
ok()   { PASS=$((PASS+1)); printf "PASS %s\n" "$1"; }
bad()  { FAIL=$((FAIL+1)); printf "FAIL %s\n" "$1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }

W=/tmp/ofs-enc.$PORT; rm -rf $W; mkdir -p $W/k
openssl genpkey -algorithm ED25519 -out $W/k/s.pem 2>/dev/null
openssl genpkey -algorithm ED25519 -out $CKEY 2>/dev/null; chmod 600 $CKEY $W/k/s.pem
{ echo "S:localhost"; openssl pkey -in $W/k/s.pem -pubout; echo "C:$(hostname)"; openssl pkey -in $CKEY -pubout; } > $W/k/ks 2>/dev/null
echo "tcp://localhost:$PORT/orangefs /mnt/ofs-enc-$PORT pvfs2 defaults 0 0" > $W/tab
export PVFS2TAB_FILE=$W/tab
perl $ADM/pvfs2-genconfig --quiet --protocol tcp --tcpport $PORT \
  --ioservers localhost --metaservers localhost --storage $W/data --metadata $W/meta \
  --logfile $W/server.log --keystore $W/k/ks --serverkey $W/k/s.pem $W/fs.conf < /dev/null || exit 2
$INST/sbin/pvfs2-server $W/fs.conf -f -a localhost >/dev/null 2>&1
$INST/sbin/pvfs2-server $W/fs.conf -a localhost -p $W/server.pid >/dev/null 2>&1
sleep 2
M=/mnt/ofs-enc-$PORT
trap 'kill $(cat $W/server.pid 2>/dev/null) 2>/dev/null; sleep 1; pkill -f "$W/fs.conf" 2>/dev/null' EXIT

head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > $W/k/kek1; echo >> $W/k/kek1
head -c 32 /dev/urandom > $W/k/kek2
chmod 600 $W/k/kek1 $W/k/kek2
export PVFS2_ENC_KEK_FILE=$W/k/kek1
MARK=OFSPLAINTEXTMARKER-$RANDOM$RANDOM-DO-NOT-STORE
$ADM/pvfs2-mkdir $M/enc >/dev/null 2>&1 || { echo "FAIL mkdir"; exit 1; }

# disk size: plaintext + 16 bytes per started chunk (default chunk 65520
# plaintext bytes = one 64 KiB stripe on disk)
dsize() { local cs=${2:-65520}; echo $(( $1 + ( ($1 + cs - 1) / cs ) * 16 )); }

for sz in 0 1 65519 65520 65521 5255225 20000000; do
  f=$W/p.$sz
  head -c $sz /dev/urandom > $f
  # plant the marker at several offsets (incl. across a chunk boundary)
  if [ $sz -ge 200000 ]; then
    for o in 1000 65520 150000 $((sz - 100)); do
      printf "%s" "$MARK" | dd of=$f bs=1 seek=$o conv=notrunc status=none
    done
  fi
  $ADM/pvfs2-enc put $f $M/enc/f.$sz > $W/put.out 2>&1; rc=$?
  check "put $sz bytes (rc=$rc: $(tail -1 $W/put.out))" "[ $rc = 0 ]"
  $ADM/pvfs2-cp $M/enc/f.$sz $W/raw.$sz >/dev/null 2>&1
  rs=$(stat -c %s $W/raw.$sz 2>/dev/null || echo -1)
  check "  stored size $rs = $(dsize $sz) (65520-byte chunk + 16-byte tag = 64 KiB on disk)" "[ $rs = $(dsize $sz) ]"
  if [ $sz -gt 0 ]; then
    check "  stored bytes are not the plaintext" "! cmp -s $f $W/raw.$sz"
  fi
  if [ $sz -ge 200000 ]; then
    check "  plaintext marker absent from stored object" "! grep -qa $MARK $W/raw.$sz"
  fi
  $ADM/pvfs2-enc get $M/enc/f.$sz $W/out.$sz >/dev/null 2>&1
  check "  decrypt whole object: exact bytes" "cmp -s $f $W/out.$sz"
done

# byte-range reads on the 20 MB object (mid-chunk, boundaries, final chunk)
f=$W/p.20000000; nr=0; nok=0
for r in 0:1 65519:2 65520:65520 65530:131072 100000:7 1000000:3000000 \
         12345:4194304 19999999:1 19950000:50000 7777777:1 65536:65536; do
  o=${r%%:*}; l=${r##*:}; nr=$((nr+1))
  $ADM/pvfs2-enc get --offset $o --length $l $M/enc/f.20000000 $W/rg >/dev/null 2>&1 &&
    cmp -s $W/rg <(tail -c +$((o+1)) $f | head -c $l) && nok=$((nok+1))
done
check "byte-range reads: $nok/$nr ranges exact" "[ $nok = $nr ]"
check "range past EOF rejected" "! $ADM/pvfs2-enc get --offset 20000000 --length 1 $M/enc/f.20000000 $W/rg >/dev/null 2>&1"

# server storage holds only ciphertext: marker absent from the storage
# directory, but present for a plaintext control file written normally
sync
check "server storage: marker absent for encrypted objects" "! grep -rqa $MARK $W/data $W/meta"
$ADM/pvfs2-cp $W/p.5255225 $M/enc/control-plain >/dev/null 2>&1; sync
check "server storage: control plaintext file IS visible (test is sound)" "grep -rqa $MARK $W/data"
$ADM/pvfs2-xattr -t -k user.ofs.enc.hdr $M/enc/f.5255225 > $W/hdr.out 2>&1
check "header xattr present (user.ofs.enc.hdr)" "grep -q 'OFSENC1;alg=A256GCM;cs=65520;ps=5255225;kek=k-' $W/hdr.out"
KHEX=$(tr -d '\n' < $W/k/kek1)
check "header holds no KEK material" "! grep -qi $KHEX $W/hdr.out"
$ADM/pvfs2-enc info $M/enc/f.5255225 > $W/info.out 2>&1
check "info: consistent, 81 chunks" "grep -q consistent $W/info.out && grep -q 'chunks: *81' $W/info.out"

# wrong KEK
check "wrong KEK rejected" "! $ADM/pvfs2-enc get --kek-file $W/k/kek2 $M/enc/f.5255225 $W/wk >/dev/null 2>$W/wk.err"
check "  error names the key unwrap" "grep -q 'unwrap' $W/wk.err"
check "  no plaintext released" "[ ! -s $W/wk ]"
# a raw (32-byte) KEK works too, with an explicit kek id
check "raw 32-byte KEK + --kek-id put" "$ADM/pvfs2-enc put --kek-file $W/k/kek2 --kek-id org-a/kek-2027 $W/p.65521 $M/enc/f.k2 >/dev/null 2>&1"
check "  get with raw KEK: exact bytes" "$ADM/pvfs2-enc get --kek-file $W/k/kek2 $M/enc/f.k2 $W/k2o >/dev/null 2>&1 && cmp -s $W/p.65521 $W/k2o"
check "  kek id recorded" "$ADM/pvfs2-enc info $M/enc/f.k2 | grep -q 'org-a/kek-2027'"

# tamper as a compromised storage server would: flip one bit of chunk 1
# directly in the server's bstream file for the object
BS=$(find $W/data -name '*.bstream' -size 5256521c | head -1)
b=$(od -An -tu1 -j 70000 -N1 $BS | tr -d ' ')
printf "$(printf '\\%03o' $((b ^ 1)))" | dd of=$BS bs=1 seek=70000 conv=notrunc status=none
$ADM/pvfs2-cp $M/enc/f.5255225 $W/tam2 >/dev/null 2>&1
check "tamper: one ciphertext bit flipped on the server's storage" "[ -n '$BS' ] && [ \$(cmp -l $W/raw.5255225 $W/tam2 | wc -l) = 1 ]"
check "  whole-object read rejected" "! $ADM/pvfs2-enc get $M/enc/f.5255225 $W/t.out >/dev/null 2>$W/t.err"
check "  error is an authentication failure on chunk 1" "grep -q 'chunk 1: authentication failed' $W/t.err"
check "  no partial plaintext left behind" "[ ! -s $W/t.out ]"
check "  untouched chunk 0 range still reads exactly" "$ADM/pvfs2-enc get --offset 10 --length 60000 $M/enc/f.5255225 $W/c0 >/dev/null 2>&1 && cmp -s $W/c0 <(tail -c +11 $W/p.5255225 | head -c 60000)"
check "  range touching chunk 1 rejected" "! $ADM/pvfs2-enc get --offset 65000 --length 1000 $M/enc/f.5255225 $W/c1 >/dev/null 2>&1"

# ciphertext + header copied to another object (different object id)
$ADM/pvfs2-cp $W/raw.20000000 $M/enc/moved >/dev/null 2>&1
H20=$($ADM/pvfs2-xattr -t -k user.ofs.enc.hdr $M/enc/f.20000000 2>/dev/null | grep -o 'OFSENC1[^"]*')
$ADM/pvfs2-xattr -s -k user.ofs.enc.hdr -v "$H20" $M/enc/moved >/dev/null 2>&1
check "copied ciphertext+header on another object: header attached" "$ADM/pvfs2-enc info $M/enc/moved 2>/dev/null | grep -q 'plaintext size:  20000000'"
check "  decrypt rejected (bound to the original object id)" "! $ADM/pvfs2-enc get $M/enc/moved $W/mv >/dev/null 2>&1"

# rewrite in place: fresh DEK, same object
H1=$($ADM/pvfs2-xattr -t -k user.ofs.enc.hdr $M/enc/f.65521 2>/dev/null | grep -o 'wd=[^ "]*')
$ADM/pvfs2-cp $M/enc/f.65521 $W/rw.before >/dev/null 2>&1
$ADM/pvfs2-enc put $W/p.65521 $M/enc/f.65521 >/dev/null 2>&1
H2=$($ADM/pvfs2-xattr -t -k user.ofs.enc.hdr $M/enc/f.65521 2>/dev/null | grep -o 'wd=[^ "]*')
$ADM/pvfs2-cp $M/enc/f.65521 $W/rw.after >/dev/null 2>&1
check "rewrite: new wrapped DEK and new ciphertext for same plaintext" "[ -n '$H1' ] && [ '$H1' != '$H2' ] && ! cmp -s $W/rw.before $W/rw.after"
check "  rewrite decrypts exactly" "$ADM/pvfs2-enc get $M/enc/f.65521 $W/rw.out >/dev/null 2>&1 && cmp -s $W/p.65521 $W/rw.out"
check "plain (unencrypted) object refused by get" "! $ADM/pvfs2-enc get $M/enc/control-plain $W/cp >/dev/null 2>&1"

# directory encryption policy (user.ofs.enc.policy): /enc-project carries
# a policy, a subdirectory inherits it, files written there are encrypted
# automatically; the sibling /plain-project has no policy and stays
# plaintext.  Uses a KEK ring only (no KEK file), so encryption comes from
# the policy alone.
unset PVFS2_ENC_KEK_FILE
RING=$W/k/ring
{ echo "# organization KEK ring"; echo "org-a/project-x $(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
  echo "org-b/other $(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"; } > $RING; chmod 600 $RING
export PVFS2_ENC_KEK_RING=$RING
$ADM/pvfs2-mkdir $M/enc-project >/dev/null 2>&1; $ADM/pvfs2-mkdir $M/plain-project >/dev/null 2>&1
check "policy set on /enc-project" "$ADM/pvfs2-enc policy set --kek-id org-a/project-x $M/enc-project | grep -qx 'OFSENCPOL1;v=1;alg=A256GCM;cs=65520;kek=org-a/project-x'"
check "  policy readable as a plain xattr" "$ADM/pvfs2-xattr -t -k user.ofs.enc.policy $M/enc-project | grep -q 'OFSENCPOL1;v=1;alg=A256GCM;cs=65520;kek=org-a/project-x'"
check "  /plain-project has no policy" "$ADM/pvfs2-enc policy get $M/plain-project | grep -q 'no encryption policy'"
check "mkdir /enc-project/run-42 inherits the policy" "$ADM/pvfs2-enc mkdir $M/enc-project/run-42 | grep -q 'inherited encryption policy, kek org-a/project-x'"
check "  inherited two levels down" "$ADM/pvfs2-enc mkdir $M/enc-project/run-42/out >/dev/null && $ADM/pvfs2-enc policy get $M/enc-project/run-42/out | grep -q 'kek=org-a/project-x'"
check "mkdir /plain-project/run-42 stays without a policy" "$ADM/pvfs2-enc mkdir $M/plain-project/run-42 | grep -q 'no encryption policy'"
f=$W/p.5255225
check "put into /enc-project/run-42/out: encrypted automatically" "$ADM/pvfs2-enc put $f $M/enc-project/run-42/out/data.bin | grep -q 'kek org-a/project-x, from directory policy'"
check "  user.ofs.enc.hdr set with the policy's kek" "$ADM/pvfs2-enc info $M/enc-project/run-42/out/data.bin | grep -q 'kek id: *org-a/project-x'"
$ADM/pvfs2-cp $M/enc-project/run-42/out/data.bin $W/pol.raw >/dev/null 2>&1
check "  stored bytes are ciphertext (size $(stat -c %s $W/pol.raw), marker absent)" "[ \$(stat -c %s $W/pol.raw) = $(dsize 5255225) ] && ! grep -qa $MARK $W/pol.raw"
check "  decrypts exactly via the ring" "$ADM/pvfs2-enc get $M/enc-project/run-42/out/data.bin $W/pol.out >/dev/null 2>&1 && cmp -s $f $W/pol.out"
check "put into sibling /plain-project/run-42: stays plaintext" "$ADM/pvfs2-enc put $f $M/plain-project/run-42/data.bin | grep -q 'as plaintext'"
$ADM/pvfs2-cp $M/plain-project/run-42/data.bin $W/plain.raw >/dev/null 2>&1
check "  stored bytes are the plaintext, no header" "cmp -s $f $W/plain.raw && ! $ADM/pvfs2-xattr -t -k user.ofs.enc.hdr $M/plain-project/run-42/data.bin 2>/dev/null | grep -q OFSENC1"
# fail closed: policy names a KEK the caller does not hold
$ADM/pvfs2-enc policy set --kek-id org-c/not-held $M/enc-project/run-42/out >/dev/null 2>&1
check "policy naming an unheld KEK: put refused, nothing written" "! $ADM/pvfs2-enc put $f $M/enc-project/run-42/out/new.bin >/dev/null 2>$W/fc.err && grep -q \"requires KEK 'org-c/not-held'\" $W/fc.err && ! $ADM/pvfs2-ls $M/enc-project/run-42/out 2>/dev/null | grep -q new.bin"
# a damaged policy is never read as 'no policy'
$ADM/pvfs2-xattr -s -k user.ofs.enc.policy -v 'OFSENCPOL1;v=1;alg=NONE;cs=65536;kek=x' $M/enc-project/run-42 >/dev/null 2>&1
check "malformed policy: put refused (not downgraded to plaintext)" "! $ADM/pvfs2-enc put $f $M/enc-project/run-42/x.bin >/dev/null 2>&1 && ! $ADM/pvfs2-ls $M/enc-project/run-42 2>/dev/null | grep -q x.bin"
check "policy clear" "$ADM/pvfs2-enc policy clear $M/enc-project/run-42 && $ADM/pvfs2-enc policy get $M/enc-project/run-42 | grep -q 'no encryption policy'"

# stripe-aligned chunk sizes: chunk = stripe - 16 so each encrypted chunk
# (chunk + tag) fills exactly one stripe unit; stripes above the on-disk cap
# (default 1 MiB, --max-chunk) are split into equal sub-chunks
# stripe directories are made with pvfs2-enc mkdir --stripe-size, which
# stores the simple_stripe hint NUL-terminated (see the doc's note on hint
# values set with pvfs2-xattr/setfattr)
rangecheck() {  # <ofs-file> <local-file> <off:len ...>
  local of=$1 lf=$2 n=0 k=0 r o l; shift 2
  for r in "$@"; do o=${r%%:*}; l=${r##*:}; n=$((n+1))
    $ADM/pvfs2-enc get --offset $o --length $l $of $W/rr >/dev/null 2>&1 &&
      cmp -s $W/rr <(tail -c +$((o+1)) $lf | head -c $l) && k=$((k+1)); done
  echo "$k/$n"; }
f=$W/p.5255225
check "64 KiB stripe directory (strip_size:65536)" "$ADM/pvfs2-enc mkdir --stripe-size 65536 $M/s64k | grep -q 'strip_size:65536' && $ADM/pvfs2-xattr -t -k user.pvfs2.dist_params $M/s64k | grep -q 'strip_size:65536'"
check "256 KiB stripe directory (strip_size:262144)" "$ADM/pvfs2-enc mkdir --stripe-size 262144 $M/s256k | grep -q 'strip_size:262144' && $ADM/pvfs2-xattr -t -k user.pvfs2.dist_params $M/s256k | grep -q 'strip_size:262144'"
check "  policy set on 64 KiB dir picks cs=65520" "$ADM/pvfs2-enc set-policy --kek-id org-a/project-x $M/s64k 2>$W/sp.err | grep -qx 'OFSENCPOL1;v=1;alg=A256GCM;cs=65520;kek=org-a/project-x' && grep -q 'on-disk chunk 65536, 1 per stripe' $W/sp.err"
check "  policy set on 256 KiB dir picks cs=262128" "$ADM/pvfs2-enc set-policy --kek-id org-a/project-x $M/s256k 2>$W/sp.err | grep -qx 'OFSENCPOL1;v=1;alg=A256GCM;cs=262128;kek=org-a/project-x' && grep -q 'on-disk chunk 262144, 1 per stripe' $W/sp.err"
check "  get-policy alias" "$ADM/pvfs2-enc get-policy $M/s256k | grep -q 'cs=262128'"
for d in s64k:65520 s256k:262128; do
  dn=${d%%:*}; cs=${d##*:}; od=$((cs + 16))
  check "put into /$dn: cs=$cs, on-disk chunk $od" "$ADM/pvfs2-enc put $f $M/$dn/data.bin 2>$W/put.$dn.err | grep -q \"cs=$cs, on-disk chunk $od, kek org-a/project-x, from directory policy\" || { cat $W/put.$dn.err; false; }"
  check "  header records cs=$cs" "$ADM/pvfs2-xattr -t -k user.ofs.enc.hdr $M/$dn/data.bin | grep -q 'cs=$cs;ps=5255225;'"
  $ADM/pvfs2-cp $M/$dn/data.bin $W/$dn.raw >/dev/null 2>&1
  check "  stored size $(stat -c %s $W/$dn.raw 2>/dev/null) = $(dsize 5255225 $cs), marker absent" "[ \$(stat -c %s $W/$dn.raw) = $(dsize 5255225 $cs) ] && ! grep -qa $MARK $W/$dn.raw"
  check "  decrypt whole object exact" "$ADM/pvfs2-enc get $M/$dn/data.bin $W/$dn.out >/dev/null 2>&1 && cmp -s $f $W/$dn.out"
  rr=$(rangecheck $M/$dn/data.bin $f 0:1 $((cs-1)):2 $cs:$cs $((cs-5)):$((3*cs)) $((2*cs+7)):100 1000000:3000000 5255224:1 $((5255225-cs-3)):$((cs+3)))
  check "  multi-chunk byte-range reads $rr exact" "[ $rr = 8/8 ]"
done
cp $f $W/p.mod; printf "REWRITTEN" | dd of=$W/p.mod bs=1 seek=262120 conv=notrunc status=none
check "rewrite in /s256k (multi-chunk write) decrypts exactly" "$ADM/pvfs2-enc put $W/p.mod $M/s256k/data.bin >/dev/null 2>&1 && $ADM/pvfs2-enc get --offset 262100 --length 100 $M/s256k/data.bin $W/rw2 >/dev/null 2>&1 && cmp -s $W/rw2 <(tail -c +262101 $W/p.mod | head -c 100)"
check "  info reports the header chunk size" "$ADM/pvfs2-enc info $M/s256k/data.bin | grep -q '262128-byte chunks' && $ADM/pvfs2-enc info $M/s256k/data.bin | grep -q 'chunks: *21'"
# no policy: chunk size from the directory's stripe, --stripe-size,
# --max-chunk and --chunk-size (KEK file supplies the key)
$ADM/pvfs2-enc mkdir --stripe-size 262144 $M/s256k-nopol >/dev/null 2>&1
export PVFS2_ENC_KEK_FILE=$W/k/kek1
for c in "default:262128:" "max64k:65520:--max-chunk 65536" "stripe4m:1048560:--stripe-size 4194304" \
         "stripe4m-max4m:4194288:--stripe-size 4194304 --max-chunk 4194304" "stripe64m:1048560:--stripe-size 67108864" \
         "explicit:4080:--chunk-size 4080"; do
  nm=${c%%:*}; rest=${c#*:}; cs=${rest%%:*}; opts=${rest#*:}
  check "no-policy put ($nm) -> cs=$cs" "$ADM/pvfs2-enc put $opts $f $M/s256k-nopol/$nm.bin | grep -q 'cs=$cs,'"
  $ADM/pvfs2-cp $M/s256k-nopol/$nm.bin $W/np.raw >/dev/null 2>&1
  rr=$(rangecheck $M/s256k-nopol/$nm.bin $f 0:1 $((cs-1)):2 $cs:$(( 5255225 - cs < cs ? 5255225 - cs : cs )) 1000000:3000000 5255224:1)
  check "  stored size $(dsize 5255225 $cs), whole and $rr ranges exact (reader uses header cs)" "[ \$(stat -c %s $W/np.raw) = $(dsize 5255225 $cs) ] && $ADM/pvfs2-enc get $M/s256k-nopol/$nm.bin $W/np.out >/dev/null 2>&1 && cmp -s $f $W/np.out && [ $rr = 5/5 ]"
done
check "policy set --max-chunk 131072 on 256 KiB dir -> cs=131056 (2 per stripe)" "$ADM/pvfs2-enc policy set --max-chunk 131072 --kek-id org-a/project-x $M/s256k-nopol 2>$W/sp.err | grep -q 'cs=131056;' && grep -q '2 per stripe' $W/sp.err"
check "  put under it follows the policy (sizing flags ignored)" "$ADM/pvfs2-enc put --max-chunk 4194304 $f $M/s256k-nopol/pol.bin 2>/dev/null | grep -q 'cs=131056,' && $ADM/pvfs2-enc get $M/s256k-nopol/pol.bin $W/np.out >/dev/null 2>&1 && cmp -s $f $W/np.out"
check "--max-chunk below 4096 rejected" "! $ADM/pvfs2-enc put --max-chunk 2048 $f $M/enc/mx.bin >/dev/null 2>&1"
check "--max-chunk above 16 MiB rejected" "! $ADM/pvfs2-enc put --max-chunk 33554432 $f $M/enc/mx.bin >/dev/null 2>&1"
check "--chunk-size below 4080 rejected" "! $ADM/pvfs2-enc put --chunk-size 4000 $f $M/enc/mx.bin >/dev/null 2>&1"
unset PVFS2_ENC_KEK_FILE
check "file in /s256k is striped at 256 KiB (one encrypted chunk per stripe unit)" "$ADM/pvfs2-viewdist -f $M/s256k/data.bin 2>/dev/null | grep -qx 'strip_size:262144'"

sync
check "server storage: marker absent outside the plaintext control and /plain-project files" "[ \$(grep -rla $MARK $W/data | wc -l) = 2 ]"
export PVFS2_ENC_KEK_FILE=$W/k/kek1; unset PVFS2_ENC_KEK_RING

# throughput (client-side AES-256-GCM + OrangeFS I/O, loopback)
head -c 268435456 /dev/urandom > $W/big
t0=$(date +%s.%N); $ADM/pvfs2-enc put $W/big $M/enc/big >/dev/null 2>&1; t1=$(date +%s.%N)
$ADM/pvfs2-enc get $M/enc/big $W/big.out >/dev/null 2>&1; t2=$(date +%s.%N)
$ADM/pvfs2-cp $W/big $M/enc/big-plain >/dev/null 2>&1; t3=$(date +%s.%N)
$ADM/pvfs2-cp $M/enc/big-plain $W/big.pout >/dev/null 2>&1; t4=$(date +%s.%N)
check "256 MiB encrypted round trip exact" "cmp -s $W/big $W/big.out"
awk -v a=$t0 -v b=$t1 -v c=$t2 -v d=$t3 -v e=$t4 'BEGIN{printf "     256 MiB loopback: encrypted put %.0f MiB/s, get %.0f MiB/s; plain pvfs2-cp write %.0f MiB/s, read %.0f MiB/s\n",256/(b-a),256/(c-b),256/(d-c),256/(e-d)}'
rm -f $W/big $W/big.out $W/big.pout

echo "     server log error lines: $(grep -ciE ' error|denied' $W/server.log)"
echo "enc-smoke: $PASS passed, $FAIL failed"
[ $FAIL = 0 ]
