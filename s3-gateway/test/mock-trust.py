#!/usr/bin/env python3
"""Mock trust service for the ofs-s3-gw hardening suite (test only).

Serves over HTTPS (test CA):
  GET /jwks                              issuer JWKS (public keys only, unless mode says otherwise)
  GET /.well-known/revoked-subjects      signed revoked-subjects feed (typ trustedge-revoked-subjects+jwt)
Control (POST, localhost only):
  /control/jwks?keys=k1,k2&mode=good|private|garbage|empty
  /control/feed?subjects=a,b&mode=good|tampered|wrongkey|unsigned|expired|garbage
usage: mock-trust.py <port> <workdir> <cert> <key>
"""
import base64
import json
import ssl
import sys
import time
import urllib.parse
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from cryptography.hazmat.primitives import serialization

PORT, WORK, CERT, KEY = int(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4]
FEED_ISS = "https://trust.test.example.org"


def load(name):
    with open(f"{WORK}/{name}", "rb") as f:
        return serialization.load_pem_private_key(f.read(), password=None)


ISSUER_KEYS = {"k1": load("jwks-k1.pem"), "k2": load("jwks-k2.pem")}
FEED_KEY = load("feed-signer.pem")
EVIL_KEY = load("evil.pem")
STATE = {"jwks_keys": ["k1"], "jwks_mode": "good", "subjects": [], "feed_mode": "good", "hits": {"jwks": 0, "feed": 0}}


def b64u(b):
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


def raw_pub(k):
    return k.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)


def jwk(kid):
    k = ISSUER_KEYS[kid]
    j = {"kty": "OKP", "crv": "Ed25519", "kid": kid, "use": "sig", "alg": "EdDSA", "x": b64u(raw_pub(k))}
    if STATE["jwks_mode"] == "private":
        j["d"] = b64u(k.private_bytes(serialization.Encoding.Raw, serialization.PrivateFormat.Raw, serialization.NoEncryption()))
    return j


def jwks_body():
    m = STATE["jwks_mode"]
    if m == "garbage":
        return b'{"keys": [ {"kty": "OKP", "crv": "Ed25519", "x": "!!!"'
    if m == "empty":
        return json.dumps({"keys": []}).encode()
    return json.dumps({"keys": [jwk(k) for k in STATE["jwks_keys"]]}).encode()


def compact(hdr, claims, key):
    si = b64u(json.dumps(hdr).encode()) + "." + b64u(json.dumps(claims).encode())
    return si + "." + b64u(key.sign(si.encode()))


def feed_body():
    m = STATE["feed_mode"]
    now = int(time.time())
    iat, exp = now, now + 300
    if m == "expired":
        iat, exp = now - 1200, now - 900
    # every non-good mode is an attacker document that tries to DROP revocations
    subs = STATE["subjects"] if m in ("good", "tampered") else []
    claims = {"iss": FEED_ISS, "iat": iat, "exp": exp, "jti": uuid.uuid4().hex,
              "entries": [{"subject": s, "revoked_at": now} for s in subs]}
    hdr = {"alg": "EdDSA", "typ": "trustedge-revoked-subjects+jwt", "kid": "feed-1"}
    if m == "garbage":
        return b"not a jws"
    if m == "unsigned":
        return (b64u(json.dumps({"alg": "none"}).encode()) + "." + b64u(json.dumps(claims).encode()) + ".").encode()
    tok = compact(hdr, claims, EVIL_KEY if m == "wrongkey" else FEED_KEY)
    if m == "tampered":
        p = tok.split(".")
        claims["entries"] = []
        p[1] = b64u(json.dumps(claims).encode())
        tok = ".".join(p)
    return tok.encode()


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, code, body, ctype="application/json"):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/jwks":
            STATE["hits"]["jwks"] += 1
            return self.send(200, jwks_body())
        if self.path == "/.well-known/revoked-subjects":
            STATE["hits"]["feed"] += 1
            return self.send(200, feed_body(), "application/trustedge-revoked-subjects+jwt")
        if self.path == "/control/state":
            return self.send(200, json.dumps(STATE["hits"]).encode())
        self.send(404, b"{}")

    def do_POST(self):
        u = urllib.parse.urlparse(self.path)
        q = dict(urllib.parse.parse_qsl(u.query, keep_blank_values=True))
        if u.path == "/control/jwks":
            if "keys" in q:
                STATE["jwks_keys"] = [k for k in q["keys"].split(",") if k]
            STATE["jwks_mode"] = q.get("mode", "good")
        elif u.path == "/control/feed":
            if "subjects" in q:
                STATE["subjects"] = [s for s in q["subjects"].split(",") if s]
            STATE["feed_mode"] = q.get("mode", "good")
        else:
            return self.send(404, b"{}")
        self.send(200, b"{}")


srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(CERT, KEY)
srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
print("mock trust up", flush=True)
srv.serve_forever()
