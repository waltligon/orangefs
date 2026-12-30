#!/bin/bash
# Drive the same JSON-RPC the panel uses against a running agent, including
# the interactive sign-in path (system browser URL + loopback callback).
set -euo pipefail
HERE=$(cd "$(dirname "$0")/.." && pwd)
ROOT=/tmp/ofs-panel-agent
"$HERE/scripts/lab-down.sh" "$ROOT" >/dev/null 2>&1 || true
PIDP=${PANEL_IDP_PORT:-9320}
IDP_PORT=$PIDP ENROLL_PORT=${PANEL_ENROLL_PORT:-9321} \
  LDAP_PORT=${PANEL_LDAP_PORT:-3656} OFS_PORT=${PANEL_OFS_PORT:-3657} \
  "$HERE/scripts/lab-up.sh" "$ROOT" >/dev/null
JOIN=$(awk '/Join URL:/{print $3}' "$ROOT/JOIN.txt")
export ORANGEFS_AGENT_STATE=$ROOT/agent
export ORANGEFS_AGENT_SOCKET=$ROOT/agent/agent.sock
export ORANGEFS_IDP=http://127.0.0.1:$PIDP
mkdir -p "$ORANGEFS_AGENT_STATE"
echo '{ "min_security_mode": "pki", "allow_user_join": true, "trust_anchors": [] }' > "$ORANGEFS_AGENT_STATE/policy.json"
"$HERE/target/debug/ofs-agent" serve --socket "$ORANGEFS_AGENT_SOCKET" >"$ROOT/agent.log" 2>&1 &
echo $! > "$ROOT/agent.pid"
for i in $(seq 1 40); do [ -S "$ORANGEFS_AGENT_SOCKET" ] && break; sleep 0.1; done

rpc() {
  python3 - "$ORANGEFS_AGENT_SOCKET" "$1" <<'PY'
import json, socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sys.argv[1])
s.sendall((sys.argv[2] + "\n").encode())
print(s.makefile().readline())
PY
}

rpc '{"jsonrpc":"2.0","id":1,"method":"join.begin","params":{"url":"'"$JOIN"'"}}' | grep -q Lab
# Interactive join: agent prints OPEN_BROWSER and waits on loopback.
python3 - "$ORANGEFS_AGENT_SOCKET" "$JOIN" "$ROOT" <<'PY'
import json, socket, sys, time, urllib.request, threading
sock, url, root = sys.argv[1], sys.argv[2], sys.argv[3]
def call():
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(sock)
    req = {"jsonrpc":"2.0","id":2,"method":"join.confirm","params":{"url": url, "headless": False}}
    s.sendall((json.dumps(req)+"\n").encode())
    open(root+"/join-rpc.json","w").write(s.makefile().readline())
t = threading.Thread(target=call)
t.start()
# The panel learns the sign-in URL through join.pending while join.confirm
# is still running, which needs the agent to serve requests concurrently.
def pending():
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(sock)
    s.sendall((json.dumps({"jsonrpc":"2.0","id":9,"method":"join.pending","params":{}})+"\n").encode())
    return json.loads(s.makefile().readline()).get("result", {}).get("url")
auth = None
for _ in range(50):
    auth = pending()
    if auth:
        break
    time.sleep(0.1)
if not auth:
    raise SystemExit("agent did not publish the browser sign-in URL")
# Follow the IdP redirect to the agent loopback callback, as a browser would.
class NoRedir(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None
opener = urllib.request.build_opener(NoRedir)
try:
    opener.open(auth)
except urllib.error.HTTPError as e:
    loc = e.headers.get("Location")
    if not loc:
        raise
    urllib.request.urlopen(loc).read()
t.join(20)
print(open(root+"/join-rpc.json").read())
PY
rpc '{"jsonrpc":"2.0","id":3,"method":"status.get","params":{}}' | grep -q cert_exp
kill "$(cat "$ROOT/agent.pid")" 2>/dev/null || true
"$HERE/scripts/lab-down.sh" "$ROOT" >/dev/null
echo "panel-agent: interactive join and status through the agent socket succeeded"
