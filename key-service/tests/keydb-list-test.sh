#!/bin/bash
# Paginated LIST against pvfs2-keydb.  Builds nothing; expects the helper binary.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
HELPER="${KEYDB_HELPER:-$ROOT/keydb/pvfs2-keydb}"
OUT="${KEYSVC_KEYDB_OUT:-/tmp/ofs-keysvc-keydb}"
rm -rf "$OUT"; mkdir -p "$OUT"
if [ ! -x "$HELPER" ]; then
  echo "SKIP keydb list: helper not built"
  exit 0
fi
"$HELPER" --db "$OUT/keystore.db" --socket "$OUT/keydb.sock" --allow-uid "$(id -u)" --create >"$OUT/keydb.log" 2>&1 &
echo $! > "$OUT/pid"
sleep 0.2
python3 - << PY
import socket, struct, os
sock = "$OUT/keydb.sock"
s = socket.socket(socket.AF_UNIX); s.connect(sock)
def rpc(op, key, val=b""):
    s.sendall(bytes([op]) + struct.pack("<H", len(key)) + key + struct.pack("<I", len(val)) + val)
    hdr = b""
    while len(hdr) < 5:
        hdr += s.recv(5 - len(hdr))
    n = struct.unpack("<I", hdr[1:])[0]
    data = b""
    while len(data) < n:
        data += s.recv(n - len(data))
    return hdr[0], data

def decode(val):
    out = []
    i = 0
    while i + 2 <= len(val):
        klen = struct.unpack("<H", val[i:i+2])[0]; i += 2
        key = val[i:i+klen]; i += klen
        vlen = struct.unpack("<I", val[i:i+4])[0]; i += 4
        value = val[i:i+vlen]; i += vlen
        out.append((key, value))
    return out

for i in range(150):
    key = b"k%03d" % i
    st, _ = rpc(2, key, b"v%03d" % i)
    assert st == 0, st

# page through with the exclusive cursor
seen = []
cursor = b""
pages = 0
while True:
    st, val = rpc(3, b"k", cursor)
    assert st == 0
    page = decode(val)
    pages += 1
    if not page:
        break
    seen.extend(k for k, _ in page)
    if len(page) < 64:
        break
    cursor = page[-1][0]
    assert pages < 10
assert len(seen) == 150, len(seen)
assert len(set(seen)) == 150
assert pages >= 3, pages
print(f"listed {len(seen)} keys in {pages} pages")
PY
kill "$(cat "$OUT/pid")" 2>/dev/null || true
echo "PASS keydb list pagination"
