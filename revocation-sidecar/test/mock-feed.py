#!/usr/bin/env python3
"""Mock TrustEdge-style peer for the OrangeFS revocation sidecar live test.

Serves GET /.well-known/revoked-subjects as a compact Ed25519-signed JWS
(typ trustedge-revoked-subjects+jwt), and offers a small control API used
only by the test harness:

  POST /control/revoke?subject=NAME   append a revocation row
  POST /control/mode?value=good|tampered|wrongkey|expired|unsigned|plain
  GET  /control/sign-set              (POST) body = SET claims JSON -> signed SET
  GET  /control/status

usage: mock-feed.py <port> <feed-private-key.pem> <wrong-private-key.pem> <issuer>
"""
import base64
import json
import subprocess
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

PORT = int(sys.argv[1])
FEED_KEY = sys.argv[2]
WRONG_KEY = sys.argv[3]
ISSUER = sys.argv[4]

lock = threading.Lock()
rows = []
mode = "good"


def b64u(b):
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


def eddsa_sign(key, signing_input):
    # Write the signing input to a temp file: piping through /dev/stdin fails
    # for Ed25519 one-shot signing on some OpenSSL builds.
    import os
    import tempfile
    fd, path = tempfile.mkstemp(prefix="ofs-rev-sign-")
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(signing_input)
        p = subprocess.run(
            ["openssl", "pkeyutl", "-sign", "-inkey", key, "-rawin", "-in", path],
            capture_output=True, check=True,
        )
    finally:
        os.unlink(path)
    return p.stdout


def compact_jws(header, payload, key):
    h = b64u(json.dumps(header, separators=(",", ":")).encode())
    p = b64u(json.dumps(payload, separators=(",", ":")).encode())
    si = f"{h}.{p}".encode()
    return f"{h}.{p}.{b64u(eddsa_sign(key, si))}"


def feed_body():
    now = int(time.time())
    with lock:
        entries = [dict(r) for r in rows]
        m = mode
    iat, exp = now, now + 300
    if m == "expired":
        iat, exp = now - 1200, now - 900
    payload = {
        "iss": ISSUER, "iat": iat, "exp": exp, "jti": uuid.uuid4().hex,
        "cursor": len(entries), "entries": entries,
    }
    header = {"alg": "EdDSA", "typ": "trustedge-revoked-subjects+jwt"}
    if m == "unsigned":
        h = b64u(json.dumps({"alg": "none"}).encode())
        p = b64u(json.dumps(payload).encode())
        return f"{h}.{p}.", "application/trustedge-revoked-subjects+jwt"
    if m == "plain":
        return json.dumps(payload), "application/json"
    key = WRONG_KEY if m == "wrongkey" else FEED_KEY
    tok = compact_jws(header, payload, key)
    if m == "tampered":
        h, p, s = tok.split(".")
        payload["entries"] = payload["entries"] + [
            {"seq": 999, "subject": "injected-subject", "revoked_at": "2026-12-27T00:00:00.000Z"}
        ]
        p2 = b64u(json.dumps(payload, separators=(",", ":")).encode())
        tok = f"{h}.{p2}.{s}"
    return tok, "application/trustedge-revoked-subjects+jwt"


class H(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        sys.stderr.write("mock-feed: " + fmt % args + "\n")

    def send(self, code, body, ctype="text/plain"):
        data = body.encode() if isinstance(body, str) else body
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        u = urlparse(self.path)
        if u.path == "/.well-known/revoked-subjects":
            body, ctype = feed_body()
            with lock:
                cursor = len(rows)
            data = body.encode()
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("ETag", f'"seq-{cursor}-{mode}"')
            self.end_headers()
            self.wfile.write(data)
            return
        if u.path == "/control/status":
            with lock:
                self.send(200, json.dumps({"mode": mode, "rows": rows}), "application/json")
            return
        self.send(404, "not found\n")

    def do_POST(self):
        global mode
        u = urlparse(self.path)
        q = parse_qs(u.query)
        n = int(self.headers.get("Content-Length", "0") or 0)
        body = self.rfile.read(n) if n else b""
        if u.path == "/control/revoke":
            sub = q.get("subject", [""])[0]
            with lock:
                rows.append({"seq": len(rows) + 1, "subject": sub,
                             "revoked_at": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())})
            self.send(200, "ok\n")
            return
        if u.path == "/control/mode":
            with lock:
                mode = q.get("value", ["good"])[0]
            self.send(200, "ok\n")
            return
        if u.path == "/control/sign-set":
            claims = json.loads(body.decode())
            key = WRONG_KEY if q.get("key", ["feed"])[0] == "wrong" else FEED_KEY
            alg = q.get("alg", ["EdDSA"])[0]
            if alg == "none":
                h = b64u(json.dumps({"alg": "none", "typ": "secevent+jwt"}).encode())
                p = b64u(json.dumps(claims).encode())
                self.send(200, f"{h}.{p}.")
                return
            tok = compact_jws({"alg": "EdDSA", "typ": "secevent+jwt"}, claims, key)
            if q.get("tamper", ["0"])[0] == "1":
                h, p, s = tok.split(".")
                claims["events"] = {}
                tok = f"{h}.{b64u(json.dumps(claims, separators=(',', ':')).encode())}.{s}"
            self.send(200, tok)
            return
        self.send(404, "not found\n")


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
