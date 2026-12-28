#!/bin/bash
# Live mgmt_setparam authorization check against a single local server
# (default/no-security build; the admin tools refuse to change
# TurnOffTimeouts in key/cert builds, but a crafted client could still
# send the request, which is what the server-side check covers).
#
# The outcome is read from the server log (a denial logs
# "denied mgmt_setparam", an applied TurnOffTimeouts change logs
# "Modified bypass_timeout_check") and from the tool's exit status, which
# must be non-zero when a server denied the request.
#
# usage: setparam-it.sh <built-tree> <port>
set -u
OBJ=$(cd "$1" && pwd); PORT=$2
W=/tmp/ofs-setparam-it.$PORT
rm -rf $W; mkdir -p $W
ADM=$OBJ/src/apps/admin
MNT=/mnt/ofs-it-$PORT
echo "tcp://localhost:$PORT/orangefs $MNT pvfs2 defaults 0 0" > $W/tab
SONAME=$(objdump -p "$OBJ/lib/libpvfs2.so" | awk '/SONAME/{print $2}')
ln -sf "$OBJ/lib/libpvfs2.so" "$W/$SONAME"
export PVFS2TAB_FILE=$W/tab LD_LIBRARY_PATH=$W
perl $ADM/pvfs2-genconfig --quiet --protocol tcp --tcpport $PORT \
  --ioservers localhost --metaservers localhost \
  --storage $W/data --metadata $W/meta --logfile $W/server.log $W/fs.conf || exit 2
$OBJ/src/server/pvfs2-server $W/fs.conf -f -a localhost >/dev/null 2>&1
$OBJ/src/server/pvfs2-server $W/fs.conf -a localhost -p $W/server.pid >/dev/null 2>&1
sleep 2
ROOT="sudo -n env PVFS2TAB_FILE=$W/tab LD_LIBRARY_PATH=$W"
FAILED=0
# run <label> <deny|allow> <log-marker-for-allow or -> cmd...
run() {
  local label=$1 expect=$2 marker=$3; shift 3
  local before after new
  before=$(wc -l < $W/server.log)
  timeout 30 "$@" > $W/last.out 2>&1
  local rc=$?
  sleep 0.3
  new=$(tail -n +$((before + 1)) $W/server.log)
  local denied=0 applied=0
  echo "$new" | grep -q 'denied mgmt_setparam' && denied=1
  [ "$marker" != - ] && echo "$new" | grep -q "$marker" && applied=1
  if [ $expect = deny ] && [ $denied = 1 ] && [ $applied = 0 ] && [ $rc != 0 ]; then echo "ok:   $label (exit $rc)"
  elif [ $expect = allow ] && [ $denied = 0 ] && [ $rc = 0 ] && { [ "$marker" = - ] || [ $applied = 1 ]; }; then echo "ok:   $label (exit $rc)"
  else echo "FAIL: $label (denied=$denied applied=$applied exit=$rc)"; tail -2 $W/last.out; FAILED=1; fi
}
echo "client uid: $(id -u)"
if $ADM/pvfs2-ping -m $MNT > $W/ping.out 2>&1; then echo "ok:   unprivileged pvfs2-ping (FSID_CHECK/ROOT_CHECK) still works"
else echo "FAIL: unprivileged pvfs2-ping"; tail -3 $W/ping.out; FAILED=1; fi
run "unprivileged TurnOffTimeouts=yes is denied" deny "Modified bypass_timeout_check" $ADM/pvfs2-set-turn-off-timeouts -m $MNT -t yes
run "unprivileged debug mask change is denied" deny - $ADM/pvfs2-set-debugmask -m $MNT all
run "unprivileged server mode change is denied" deny - $ADM/pvfs2-set-mode -m $MNT admin
run "unprivileged drop-caches is denied" deny - $ADM/pvfs2-drop-caches -m $MNT
run "root TurnOffTimeouts=yes is applied" allow "Modified bypass_timeout_check(1)" $ROOT $ADM/pvfs2-set-turn-off-timeouts -m $MNT -t yes
run "root TurnOffTimeouts=no is applied" allow "Modified bypass_timeout_check(0)" $ROOT $ADM/pvfs2-set-turn-off-timeouts -m $MNT -t no
run "root server mode change is allowed" allow - $ROOT $ADM/pvfs2-set-mode -m $MNT normal
run "root debug mask change is allowed" allow - $ROOT $ADM/pvfs2-set-debugmask -m $MNT none
kill $(cat $W/server.pid) 2>/dev/null; sleep 1
pkill -f "$W/fs.conf" 2>/dev/null
exit $FAILED
