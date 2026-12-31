#!/usr/bin/env python3
"""Live hardening suite for ofs-s3-gw (run by test/run-live.sh after e2e_s3.py).

Gateway 3 (GW3_URL) serves HTTPS natively, trusts issuer keys from a live
JWKS, polls a signed revoked-subjects feed, enforces delegated (act-chain)
session policies and encrypts objects (OFS-ENC-v1).  Gateway 1 (GW_URL)
shares only the STS master key.  MOCK_URL is the test trust service.
"""
import base64
import hashlib
import json
import os
import re
import ssl
import subprocess
import sys
import time
import urllib.error
import urllib.request

import boto3
import botocore
from botocore.config import Config
from botocore.exceptions import ClientError, SSLError
from cryptography.hazmat.primitives import serialization

GW1 = os.environ["GW_URL"]
GW3 = os.environ["GW3_URL"]
MOCK = os.environ["MOCK_URL"]
BIN = os.environ["OFS_BIN"]
MNT = os.environ["OFS_MNT"]
WORK = os.environ["WORK"]
CA = os.path.join(WORK, "ca.pem")
ISS = "https://issuer.test.example.org"
AUD = "ofs-s3-gateway"
HUMAN = "human@org-one.example"
AGENT = "agent:runner-42"
OLD_BOT = "agent:old-bot"
CHUNK, TAG = 65520, 16  # default cs: exact 64 KiB (one OrangeFS stripe) on disk
# canonical user.ofs.enc.hdr, as libpvfs2's PINT_enc_header_encode writes it
HDR_RE = re.compile(r"OFSENC1;alg=A256GCM;cs=[1-9]\d*;ps=(0|[1-9]\d*);kek=[A-Za-z0-9_.:/@-]{1,64};wrap=A256GCM;wn=[A-Za-z0-9+/]{16};wd=[A-Za-z0-9+/]{64}")
RING = os.path.join(WORK, "kek-ring")
WAIT = 2.6  # > 2 poll intervals of the 1 s JWKS/feed refresh

results = []


def check(name, cond, detail=""):
    results.append((name, bool(cond)))
    print(("PASS " if cond else "FAIL ") + name + ((" -- " + str(detail)) if detail and not cond else ""), flush=True)
    return cond


def b64u(b):
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


def key(name):
    with open(os.path.join(WORK, name), "rb") as f:
        return serialization.load_pem_private_key(f.read(), password=None)


K1, K2, EVIL = key("jwks-k1.pem"), key("jwks-k2.pem"), key("evil.pem")


def make_jwt(sub=HUMAN, kid="k1", signer=None, extra=None, exp_in=300):
    hdr = {"alg": "EdDSA", "typ": "JWT", "kid": kid}
    now = int(time.time())
    claims = {"sub": sub, "iss": ISS, "aud": AUD, "iat": now, "exp": now + exp_in}
    claims.update(extra or {})
    si = b64u(json.dumps(hdr).encode()) + "." + b64u(json.dumps(claims).encode())
    k = signer or {"k1": K1, "k2": K2}[kid]
    return si + "." + b64u(k.sign(si.encode()))


SSL_CTX = ssl.create_default_context(cafile=CA)


def mock(path):
    req = urllib.request.Request(MOCK + path, method="POST", data=b"")
    urllib.request.urlopen(req, context=SSL_CTX, timeout=10).read()


CFG = Config(signature_version="s3v4", s3={"addressing_style": "path"}, retries={"max_attempts": 1})


def sts(url=GW3, verify=CA):
    return boto3.client("sts", endpoint_url=url, region_name="us-east-1", verify=verify, config=Config(retries={"max_attempts": 1}),
                        aws_access_key_id="unused", aws_secret_access_key="unused")


def assume(tok, url=GW3):
    return sts(url).assume_role_with_web_identity(RoleArn="arn:aws:iam::000000000000:role/ofs-s3", RoleSessionName="hardening", WebIdentityToken=tok)["Credentials"]


def s3(creds, url=GW3, verify=CA):
    return boto3.client("s3", endpoint_url=url, region_name="us-east-1", config=CFG, verify=verify,
                        aws_access_key_id=creds["AccessKeyId"], aws_secret_access_key=creds["SecretAccessKey"],
                        aws_session_token=creds["SessionToken"])


def code(fn):
    try:
        fn()
        return None
    except ClientError as e:
        return e.response.get("Error", {}).get("Code") or str(e.response["ResponseMetadata"]["HTTPStatusCode"])


def sts_code(tok):
    return code(lambda: assume(tok))


def ofs(*args, check_rc=True):
    p = subprocess.run([os.path.join(BIN, args[0])] + list(args[1:]), capture_output=True, text=True)
    if check_rc and p.returncode != 0:
        raise RuntimeError(f"{args}: rc={p.returncode} {p.stderr}")
    return p


def raw(path):
    out = os.path.join(WORK, "raw-out.bin")
    if os.path.exists(out):
        os.remove(out)
    ofs("pvfs2-cp", MNT + path, out)
    with open(out, "rb") as f:
        return f.read()


def xget(key, path):
    r = ofs("pvfs2-xattr", "-t", "-k", key, MNT + path, check_rc=False)
    return r.stdout + r.stderr


def ct_len(n, cs=CHUNK):
    return (n // cs) * (cs + TAG) + ((n % cs) + TAG if n % cs else 0)


def hdr_cs(path):
    m = re.search(r'OFSENC1;alg=A256GCM;cs=(\d+);ps=\d+;kek=', xget("user.ofs.enc.hdr", path))
    return int(m.group(1)) if m else None


def set_stripe(path, strip):
    ofs("pvfs2-xattr", "-s", "-k", "user.pvfs2.dist_name", "-v", "simple_stripe", MNT + path)
    ofs("pvfs2-xattr", "-s", "-k", "user.pvfs2.dist_params", "-v", f"strip_size:{strip}", MNT + path)


def range_ok(c, bucket, key, data, cs):
    n = len(data)
    rs = [(0, n - 1), (5, 5), (cs - 1, cs), (cs, 2 * cs - 1), (cs // 2, 3 * cs + 17), (n // 3, n // 3 + 100_000), (n - 10, n - 1)]
    ok = all(c.get_object(Bucket=bucket, Key=key, Range=f"bytes={s}-{e}")["Body"].read() == data[s:e + 1] for s, e in rs if e < n)
    sfx = c.get_object(Bucket=bucket, Key=key, Range="bytes=-100")
    return ok and sfx["Body"].read() == data[-100:] and sfx["ContentRange"] == f"bytes {n - 100}-{n - 1}/{n}"


def leaks(plain, ciphertext, window=32):
    """True if any 32-byte window of the plaintext appears in the stored bytes."""
    step = max(1, len(plain) // 64)
    return any(plain[i:i + window] in ciphertext for i in range(0, max(1, len(plain) - window), step))


def gw3_log():
    with open(os.path.join(WORK, "gw3.log")) as f:
        return f.read()


# ---------------------------------------------------------------- H8 C <-> Rust interop
def sha(b):
    return hashlib.sha256(b).hexdigest()


def wlocal(name, data):
    p = os.path.join(WORK, name)
    with open(p, "wb") as f:
        f.write(data)
    return p


def cput(local, path, *opts):
    """pvfs2-enc put (libpvfs2 C encryption) -> returncode, stdout+stderr"""
    p = ofs("pvfs2-enc", "put", *opts, local, MNT + path, check_rc=False)
    return p.returncode, p.stdout + p.stderr


def cget(path, off=None, length=None, ring=None):
    """pvfs2-enc get -> plaintext bytes, or None when it fails (rc != 0)"""
    out = os.path.join(WORK, "cget.bin")
    if os.path.exists(out):
        os.remove(out)
    a = ["get", "--kek-ring", ring or RING]
    if off is not None:
        a += ["--offset", str(off)]
    if length is not None:
        a += ["--length", str(length)]
    p = ofs("pvfs2-enc", *a, MNT + path, out, check_rc=False)
    if p.returncode != 0:
        return None
    with open(out, "rb") as f:
        return f.read()


def cinfo(path):
    p = ofs("pvfs2-enc", "info", MNT + path, check_rc=False)
    t = p.stdout
    g = lambda rx: (re.search(rx, t) or [None, None])[1]
    return {"rc": p.returncode, "cs": g(r"OFS-ENC-v1 \(AES-256-GCM, (\d+)-byte chunks"), "ps": g(r"plaintext size:\s+(\d+)"),
            "consistent": "(consistent)" in t, "kek": g(r"kek id:\s+(\S+)"), "oid": g(r"object id:\s+(.+)")}


def c_ranges(cs, n):
    """start, mid-chunk, cross-chunk, multi-chunk, suffix (offset, length)"""
    rs = [(0, 100), (cs // 2, 1000), (cs - 10, 20), (cs // 2, 2 * cs + 17), (n - 100, 100), (n - 1, 1)]
    return [(o, l) for o, l in rs if o >= 0 and o + l <= n]


def c_reads_ok(path, data, cs):
    full = cget(path)
    if full is None or sha(full) != sha(data):
        return False
    return all(cget(path, o, l) == data[o:o + l] for o, l in c_ranges(cs, len(data)))


def rust_get(h, bucket, key, rng=None):
    """plaintext from the gateway, or None if the request or the body stream fails"""
    try:
        kw = {"Range": rng} if rng else {}
        return h.get_object(Bucket=bucket, Key=key, **kw)["Body"].read()
    except Exception:  # ClientError, or the body stream aborted mid-way
        return None


def rust_reads_ok(h, bucket, key, data, cs):
    full = rust_get(h, bucket, key)
    return full is not None and sha(full) == sha(data) and range_ok(h, bucket, key, data, cs)


def multipart(h, bucket, key, data, part=5 << 20):
    up = h.create_multipart_upload(Bucket=bucket, Key=key)["UploadId"]
    parts = []
    for i, off in enumerate(range(0, len(data), part), start=1):
        p = h.upload_part(Bucket=bucket, Key=key, UploadId=up, PartNumber=i, Body=data[off:off + part])
        parts.append({"PartNumber": i, "ETag": p["ETag"]})
    h.complete_multipart_upload(Bucket=bucket, Key=key, UploadId=up, MultipartUpload={"Parts": parts})


def interop(h):
    print("== H8. byte-level interop with libpvfs2 pvfs2-enc (C) in both directions")
    B = "h-interop"
    R = "/s3/" + B
    h.create_bucket(Bucket=B)
    for d in ("c64", "clegacy", "cpol", "rp64", "rp256", "tamper", "badpol"):
        h.put_object(Bucket=B, Key=d + "/", Body=b"")
    # C writers need the stripe hint as pvfs2-enc mkdir stores it (a dist_name set
    # with pvfs2-xattr lacks the trailing NUL and 2.x PVFS_sys_create rejects it)
    ofs("pvfs2-enc", "mkdir", "--stripe-size", "262144", MNT + R + "/c256")
    set_stripe(R + "/rp256", 262144)
    with open(os.path.join(WORK, "kek-a.hex")) as f:
        ka = f.read().strip()
    with open(os.path.join(WORK, "kek-b.hex")) as f:
        kb = f.read().strip()
    with open(RING, "w") as f:
        f.write(f"# test-only KEK ring shared by pvfs2-enc and the gateway config\nkek-a {ka}\nkek-b {kb}\n")
    os.chmod(RING, 0o600)
    kfa = os.path.join(WORK, "kek-a.hex")
    ofs("pvfs2-enc", "policy", "set", "--kek-id", "kek-a", MNT + R + "/rp64")
    ofs("pvfs2-enc", "policy", "set", "--kek-id", "kek-b", MNT + R + "/rp256")
    ofs("pvfs2-enc", "policy", "set", "--kek-id", "kek-b", MNT + R + "/cpol")
    check("H8a pvfs2-enc policies are canonical and the gateway accepts them (64 KiB -> 65520, 256 KiB -> 262128)",
          "OFSENCPOL1;v=1;alg=A256GCM;cs=65520;kek=kek-a" in xget("user.ofs.enc.policy", R + "/rp64")
          and "OFSENCPOL1;v=1;alg=A256GCM;cs=262128;kek=kek-b" in xget("user.ofs.enc.policy", R + "/rp256"))

    # ---- C writes, Rust reads
    cases = [("c64/a.bin", 3 * 65520 + 12345, 65520, ()), ("c256/a.bin", 3 * 262128 + 54321, 262128, ()),
             ("clegacy/a.bin", 300_007, 65536, ("--chunk-size", "65536"))]
    cdata = {}
    for k, n, cs, extra in cases:
        d = os.urandom(n)
        cdata[k] = d
        rc, out = cput(wlocal("c-in.bin", d), f"{R}/{k}", "--kek-file", kfa, "--kek-id", "kek-a", *extra)
        hx = xget("user.ofs.enc.hdr", f"{R}/{k}")
        check(f"H8b C put {k} (cs={cs}): canonical header, stored size = ciphertext size",
              rc == 0 and hdr_cs(f"{R}/{k}") == cs and ";kek=kek-a;" in hx and HDR_RE.search(hx) and len(raw(f"{R}/{k}")) == ct_len(n, cs), out[-300:])
        check(f"H8c C -> Rust {k}: full GET SHA-256 + start/mid/cross-chunk/multi-chunk/suffix Range GETs exact",
              rust_reads_ok(h, B, k, d, cs))
    dpol = os.urandom(200_001)
    rc, out = cput(wlocal("c-in.bin", dpol), f"{R}/cpol/a.bin", "--kek-ring", RING)
    check("H8d C put under a C-set directory policy (kek-b from the ring) -> Rust GET + Range exact",
          rc == 0 and ";kek=kek-b;" in xget("user.ofs.enc.hdr", f"{R}/cpol/a.bin") and rust_reads_ok(h, B, "cpol/a.bin", dpol, 65520), out[-300:])
    edge = {"c64/empty.bin": b"", "c64/one.bin": b"\x07", "c64/two-chunks.bin": os.urandom(2 * 65520)}
    for k, d in edge.items():
        cput(wlocal("c-in.bin", d), f"{R}/{k}", "--kek-file", kfa, "--kek-id", "kek-a")
    ls = {o["Key"]: o["Size"] for o in h.list_objects_v2(Bucket=B, Prefix="c64/")["Contents"]}
    check("H8e C edge sizes (0 B, 1 B, exactly 2 chunks): Rust GET, HEAD and ListObjectsV2 report the plaintext",
          all(rust_get(h, B, k) == d and h.head_object(Bucket=B, Key=k)["ContentLength"] == len(d) and ls.get(k) == len(d) for k, d in edge.items())
          and all(hdr_cs(f"{R}/{k}") == 65520 for k in edge), ls)

    # ---- Rust writes, C reads
    rcases = []
    d1 = os.urandom(3 * 65520 + 777)
    r = h.put_object(Bucket=B, Key="rp64/single.bin", Body=d1)
    rcases.append(("rp64/single.bin", d1, 65520, "kek-a", r.get("ServerSideEncryption")))
    d2 = os.urandom((5 << 20) + 333)
    multipart(h, B, "rp64/multi.bin", d2)
    rcases.append(("rp64/multi.bin", d2, 65520, "kek-a", "AES256"))
    d3 = os.urandom(3 * 262128 + 4321)
    r = h.put_object(Bucket=B, Key="rp256/single.bin", Body=d3)
    rcases.append(("rp256/single.bin", d3, 262128, "kek-b", r.get("ServerSideEncryption")))
    d4 = os.urandom((10 << 20) + 99)
    multipart(h, B, "rp256/multi.bin", d4)
    rcases.append(("rp256/multi.bin", d4, 262128, "kek-b", "AES256"))
    d5 = os.urandom(600_013)
    r = h.put_object(Bucket=B, Key="c256/sse.bin", Body=d5, ServerSideEncryption="AES256")
    rcases.append(("c256/sse.bin", d5, 262128, "kek-a", r.get("ServerSideEncryption")))
    r = h.put_object(Bucket=B, Key="rp64/empty.bin", Body=b"")
    rcases.append(("rp64/empty.bin", b"", 65520, "kek-a", r.get("ServerSideEncryption")))
    for k, d, cs, kek, sse in rcases:
        inf = cinfo(f"{R}/{k}")
        hx = xget("user.ofs.enc.hdr", f"{R}/{k}")
        check(f"H8f Rust -> C {k}: pvfs2-enc info cs={cs} ps={len(d)} kek={kek} consistent; canonical header",
              sse == "AES256" and inf["rc"] == 0 and inf["cs"] == str(cs) and inf["ps"] == str(len(d)) and inf["kek"] == kek
              and inf["consistent"] and HDR_RE.search(hx), (inf, hx[-200:]))
        check(f"H8g Rust -> C {k}: pvfs2-enc get full SHA-256 + --offset/--length ranges exact", c_reads_ok(f"{R}/{k}", d, cs))
    # a header rewritten without the trailing NUL (pvfs2-xattr) is read by both
    hv = re.search(HDR_RE, xget("user.ofs.enc.hdr", f"{R}/rp64/single.bin")).group(0)
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.hdr", "-v", hv, MNT + f"{R}/rp64/single.bin")
    check("H8h header stored with or without a trailing NUL is accepted by both sides",
          rust_get(h, B, "rp64/single.bin") == d1 and cget(f"{R}/rp64/single.bin") == d1)

    # ---- fail closed on both sides
    tk = "tamper/t.bin"
    dt = os.urandom(3 * 65520 + 5)
    cput(wlocal("c-in.bin", dt), f"{R}/{tk}", "--kek-file", kfa, "--kek-id", "kek-a")
    oid_before = cinfo(f"{R}/{tk}")["oid"]
    ct = bytearray(raw(f"{R}/{tk}"))
    ct[65536 + 100] ^= 0x01  # inside on-disk chunk 1
    subprocess.run([os.path.join(WORK, "ofs-poke"), MNT + f"{R}/{tk}", str(65536 + 100), "0x01"], check=True, capture_output=True)
    same_obj = cinfo(f"{R}/{tk}")["oid"] == oid_before and raw(f"{R}/{tk}") == bytes(ct)
    check("H8i tampered ciphertext chunk: Rust full GET + Range over it fail, untouched chunk 0 still reads",
          same_obj and rust_get(h, B, tk) is None and rust_get(h, B, tk, "bytes=65000-66000") is None
          and rust_get(h, B, tk, "bytes=0-999") == dt[:1000], oid_before)
    check("H8j tampered ciphertext chunk: pvfs2-enc get (full and ranged over it) fails, chunk 0 range still reads",
          cget(f"{R}/{tk}") is None and cget(f"{R}/{tk}", 65000, 1000) is None and cget(f"{R}/{tk}", 0, 1000) == dt[:1000])
    hk = "tamper/h.bin"
    dh = os.urandom(100_000)
    h.put_object(Bucket=B, Key=hk, Body=dh, ServerSideEncryption="AES256")
    hv = re.search(HDR_RE, xget("user.ofs.enc.hdr", f"{R}/{hk}")).group(0)
    # An enforcing server refuses to replace a header with one naming a
    # different KEK id (EPERM), so the edit cannot be planted.  That refusal
    # is checked instead: the stored header must be unchanged and the object
    # must still read back.  When the edit is stored (enforcement off), both
    # sides must refuse the tampered object, as before.
    try:
        ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.hdr", "-v", hv.replace(";kek=kek-a;", ";kek=kek-b;"), MNT + f"{R}/{hk}")
        planted = True
    except RuntimeError as e:
        if "Operation not permitted" not in str(e):
            raise
        planted = False
    if planted:
        check("H8k tampered header (kek id edited; wrap AAD covers every field): both sides refuse",
              rust_get(h, B, hk) is None and cget(f"{R}/{hk}") is None)
    else:
        hv_after = re.search(HDR_RE, xget("user.ofs.enc.hdr", f"{R}/{hk}"))
        check("H8k tampered header (kek id edited): server refused the rewrite, header unchanged, object still reads",
              hv_after is not None and hv_after.group(0) == hv
              and rust_get(h, B, hk) == dh and cget(f"{R}/{hk}") == dh)
    # wrong KEK: same id, different key bytes
    wrong = os.path.join(WORK, "kek-wrong.hex")
    with open(wrong, "w") as f:
        f.write(os.urandom(32).hex() + "\n")
    os.chmod(wrong, 0o600)
    wring = os.path.join(WORK, "kek-ring-wrong")
    with open(wring, "w") as f:
        f.write(f"kek-a {os.urandom(32).hex()}\nkek-b {os.urandom(32).hex()}\n")
    os.chmod(wring, 0o600)
    dw = os.urandom(70_000)
    rc, _ = cput(wlocal("c-in.bin", dw), f"{R}/tamper/wk.bin", "--kek-file", wrong, "--kek-id", "kek-a")
    check("H8l wrong KEK: C object sealed under another key named kek-a is refused by the gateway (AccessDenied)",
          rc == 0 and code(lambda: h.get_object(Bucket=B, Key="tamper/wk.bin")) == "AccessDenied" and cget(f"{R}/tamper/wk.bin", ring=wring) is None)
    check("H8m wrong KEK: pvfs2-enc with a ring holding other keys refuses Rust and C objects",
          cget(f"{R}/rp64/single.bin", ring=wring) is None and cget(f"{R}/rp256/multi.bin", ring=wring) is None
          and cget(f"{R}/c64/a.bin", ring=wring) is None)
    # wrong OID: a valid header moved onto another object of the same size
    do1, do2 = os.urandom(150_000), os.urandom(150_000)
    cput(wlocal("c-in.bin", do1), f"{R}/tamper/o1.bin", "--kek-file", kfa, "--kek-id", "kek-a")
    h.put_object(Bucket=B, Key="tamper/o2.bin", Body=do2, ServerSideEncryption="AES256")
    h1 = re.search(HDR_RE, xget("user.ofs.enc.hdr", f"{R}/tamper/o1.bin")).group(0)
    h2 = re.search(HDR_RE, xget("user.ofs.enc.hdr", f"{R}/tamper/o2.bin")).group(0)
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.hdr", "-v", h1, MNT + f"{R}/tamper/o2.bin")
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.hdr", "-v", h2, MNT + f"{R}/tamper/o1.bin")
    check("H8n wrong OID: headers swapped between a C object and a Rust object are refused by both sides",
          rust_get(h, B, "tamper/o1.bin") is None and rust_get(h, B, "tamper/o2.bin") is None
          and cget(f"{R}/tamper/o1.bin") is None and cget(f"{R}/tamper/o2.bin") is None)
    for bad in ("OFSENCPOL1;v=1;alg=A256GCM;cs=auto;kek=kek-a", "OFSENCPOL1;v=1;alg=A256GCM;kek=kek-a"):
        # An enforcing server refuses to store a non-canonical policy
        # (EINVAL).  Then the directory must not carry it.  When the bad
        # policy is stored (enforcement off), both sides must fail closed.
        try:
            ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v", bad, MNT + f"{R}/badpol")
            stored_bad = True
        except RuntimeError as e:
            if "Invalid argument" not in str(e):
                raise
            stored_bad = False
        if stored_bad:
            rcb, _ = cput(wlocal("c-in.bin", b"s" * 5000), f"{R}/badpol/c.bin", "--kek-ring", RING)
            check(f"H8o non-canonical policy {bad.split(';')[3]!r} fails closed on both sides (nothing written)",
                  code(lambda: h.put_object(Bucket=B, Key="badpol/r.bin", Body=b"s" * 5000)) == "AccessDenied" and rcb != 0
                  and "r.bin" not in ofs("pvfs2-ls", MNT + f"{R}/badpol", check_rc=False).stdout)
        else:
            check(f"H8o non-canonical policy {bad.split(';')[3]!r} refused by the server and not stored",
                  bad not in xget("user.ofs.enc.policy", f"{R}/badpol"))


def main():
    # ------------------------------------------------------------ H1 TLS
    print("== H1. native TLS (rustls) on the S3 + STS listener")
    human = assume(make_jwt())
    check("H1a STS AssumeRoleWithWebIdentity over HTTPS (verify=ca.pem)", human["AccessKeyId"].startswith("OFS1"))
    h = s3(human)
    h.create_bucket(Bucket="h-plain")
    h.put_object(Bucket="h-plain", Key="tls/hello.txt", Body=b"hello over rustls")
    check("H1b boto3 PUT+GET over HTTPS", h.get_object(Bucket="h-plain", Key="tls/hello.txt")["Body"].read() == b"hello over rustls")
    try:
        s3(human, verify=True).list_buckets()
        ok = False
    except (SSLError, botocore.exceptions.SSLError):
        ok = True
    except Exception as e:  # noqa: BLE001
        ok = "CERTIFICATE_VERIFY_FAILED" in str(e)
    check("H1c client without the test CA refuses the certificate", ok)
    try:
        s3(human, url=GW3.replace("https://", "http://")).list_buckets()
        ok = False
    except Exception:  # noqa: BLE001
        ok = True
    check("H1d plain HTTP to the TLS port gets no S3 service", ok)
    with ssl.create_connection(("127.0.0.1", int(GW3.rsplit(":", 1)[1]))) as sock:
        with SSL_CTX.wrap_socket(sock, server_hostname="localhost") as tls:
            ver = tls.version()
    check("H1e negotiated TLS >= 1.2", ver in ("TLSv1.2", "TLSv1.3"), ver)

    # ------------------------------------------------------------ H2 JWKS
    print("== H2. live JWKS (rotation, fail-closed on bad documents)")
    check("H2a token from JWKS key k1 accepted", sts_code(make_jwt(kid="k1")) is None)
    check("H2b token from k2 (not yet published) rejected", sts_code(make_jwt(kid="k2")) == "InvalidIdentityToken")
    mock("/control/jwks?keys=k1,k2")
    time.sleep(WAIT)
    check("H2c after rotation k2 accepted without restart", sts_code(make_jwt(kid="k2")) is None)
    check("H2d unknown kid rejected", sts_code(make_jwt(kid="k9", signer=K1)) == "InvalidIdentityToken")
    forged = make_jwt(kid="k1", signer=EVIL)
    check("H2e token signed by an untrusted key with a trusted kid rejected", sts_code(forged) == "InvalidIdentityToken")
    none = b64u(json.dumps({"alg": "none", "typ": "JWT"}).encode()) + "." + make_jwt().split(".")[1] + "."
    check("H2f alg=none token rejected", sts_code(none) == "InvalidIdentityToken")
    for mode in ("private", "garbage", "empty"):
        mock(f"/control/jwks?keys=k2&mode={mode}")
        time.sleep(WAIT)
        check(f"H2g bad JWKS ({mode}) rejected, previous keys kept (k1 still valid)", sts_code(make_jwt(kid="k1")) is None)
    check("H2h gateway logged the rejected JWKS", "JWKS refresh rejected" in gw3_log())
    mock("/control/jwks?keys=k2&mode=good")
    time.sleep(WAIT)
    check("H2i key removed from JWKS stops verifying (k1 now rejected)", sts_code(make_jwt(kid="k1")) == "InvalidIdentityToken")
    check("H2j remaining key k2 still accepted", sts_code(make_jwt(kid="k2")) is None)

    # ------------------------------------------------------------ H3 delegation
    print("== H3. agentic act-chain session policies")
    human = assume(make_jwt(kid="k2"))
    h = s3(human)
    h.create_bucket(Bucket="h-agent")
    h.put_object(Bucket="h-agent", Key="inputs/data.bin", Body=b"input bytes")
    h.put_object(Bucket="h-agent", Key="other/private.txt", Body=b"not for the agent")
    h.put_object(Bucket="h-agent", Key="outputs/run-42/seed.txt", Body=b"seed")
    scope = ["read:h-agent/inputs/*", "write:h-agent/outputs/run-42/*", "list:h-agent/inputs/*"]
    agent_tok = make_jwt(kid="k2", extra={"act": {"sub": AGENT}, "ofs_scope": scope})
    agent = assume(agent_tok)
    check("H3a delegated session token carries the sealed policy (OFSTOK2)", agent["SessionToken"].startswith("OFSTOK2."))
    a = s3(agent)
    check("H3b agent GET inputs/*", a.get_object(Bucket="h-agent", Key="inputs/data.bin")["Body"].read() == b"input bytes")
    check("H3c agent HEAD inputs/*", a.head_object(Bucket="h-agent", Key="inputs/data.bin")["ContentLength"] == 11)
    a.put_object(Bucket="h-agent", Key="outputs/run-42/result.txt", Body=b"agent result")
    check("H3d agent PUT outputs/run-42/*", h.get_object(Bucket="h-agent", Key="outputs/run-42/result.txt")["Body"].read() == b"agent result")
    up = a.create_multipart_upload(Bucket="h-agent", Key="outputs/run-42/big.bin")["UploadId"]
    p1 = a.upload_part(Bucket="h-agent", Key="outputs/run-42/big.bin", UploadId=up, PartNumber=1, Body=b"m" * (5 << 20))
    a.complete_multipart_upload(Bucket="h-agent", Key="outputs/run-42/big.bin", UploadId=up, MultipartUpload={"Parts": [{"PartNumber": 1, "ETag": p1["ETag"]}]})
    check("H3e agent multipart into outputs/run-42/*", h.head_object(Bucket="h-agent", Key="outputs/run-42/big.bin")["ContentLength"] == 5 << 20)
    check("H3f agent PUT inputs/* -> AccessDenied", code(lambda: a.put_object(Bucket="h-agent", Key="inputs/evil.bin", Body=b"x")) == "AccessDenied")
    check("H3g agent GET other/* -> AccessDenied", code(lambda: a.get_object(Bucket="h-agent", Key="other/private.txt")) == "AccessDenied")
    check("H3h agent DELETE outputs/run-42/* -> AccessDenied", code(lambda: a.delete_object(Bucket="h-agent", Key="outputs/run-42/result.txt")) == "AccessDenied")
    check("H3i result still present after denied delete", h.head_object(Bucket="h-agent", Key="outputs/run-42/result.txt")["ContentLength"] == 12)
    check("H3j agent PUT sibling prefix outputs/run-421/ -> AccessDenied", code(lambda: a.put_object(Bucket="h-agent", Key="outputs/run-421/x", Body=b"x")) == "AccessDenied")
    lst = a.list_objects_v2(Bucket="h-agent", Prefix="inputs/")
    check("H3k agent LIST inputs/ allowed", [o["Key"] for o in lst.get("Contents", [])] == ["inputs/data.bin"])
    check("H3l agent LIST whole bucket -> AccessDenied", code(lambda: a.list_objects_v2(Bucket="h-agent")) == "AccessDenied")
    check("H3m agent ListBuckets / CreateBucket -> AccessDenied",
          code(lambda: a.list_buckets()) == "AccessDenied" and code(lambda: a.create_bucket(Bucket="agent-made")) == "AccessDenied")
    check("H3n agent cannot reach another bucket", code(lambda: a.get_object(Bucket="h-plain", Key="tls/hello.txt")) == "AccessDenied")
    # stateless: gateway 1 (plain HTTP, shares only the master key) enforces the same policy
    a1 = s3(agent, url=GW1, verify=True)
    check("H3o gateway 1 enforces the sealed policy (allow)", a1.get_object(Bucket="h-agent", Key="inputs/data.bin")["Body"].read() == b"input bytes")
    check("H3p gateway 1 enforces the sealed policy (deny)", code(lambda: a1.get_object(Bucket="h-agent", Key="other/private.txt")) == "AccessDenied")
    tampered = dict(agent)
    body, mac = agent["SessionToken"][len("OFSTOK2."):].split(".")
    pol = json.loads(base64.urlsafe_b64decode(body + "=" * (-len(body) % 4)))
    pol.pop("scopes", None)
    tampered["SessionToken"] = "OFSTOK2." + b64u(json.dumps(pol).encode()) + "." + mac
    check("H3q widened (tampered) policy in the session token rejected",
          code(lambda: s3(tampered).get_object(Bucket="h-agent", Key="other/private.txt")) in ("InvalidToken", "AccessDenied"))
    check("H3r act token without scopes refused at STS", sts_code(make_jwt(kid="k2", extra={"act": {"sub": AGENT}})) == "AccessDenied")
    check("H3s malformed scope refused at STS", sts_code(make_jwt(kid="k2", extra={"ofs_scope": ["read:*/x"]})) == "InvalidIdentityToken")
    nested = assume(make_jwt(kid="k2", extra={"act": {"sub": "agent:sub-task", "act": {"sub": AGENT}}, "scope": "openid read:h-agent/inputs/*"}))
    check("H3t nested act chain + space-separated scope works", s3(nested).get_object(Bucket="h-agent", Key="inputs/data.bin")["Body"].read() == b"input bytes")
    log = gw3_log()
    check("H3u (sub, act) logged for allowed requests", re.search(r"delegated request allowed sub=human@org-one\.example act=agent:runner-42 ", log) is not None)
    check("H3v (sub, act) logged for denied requests", re.search(r"denied by session policy sub=human@org-one\.example act=agent:runner-42 ", log) is not None)

    # ------------------------------------------------------------ H4 revocation feed
    print("== H4. signed /.well-known/revoked-subjects feed")
    old_bot = s3(assume(make_jwt(kid="k2", extra={"act": {"sub": OLD_BOT}, "ofs_scope": ["read:h-agent/inputs/*"]})))
    check("H4a old-bot works before revocation", old_bot.get_object(Bucket="h-agent", Key="inputs/data.bin")["Body"].read() == b"input bytes")
    mock(f"/control/feed?subjects={OLD_BOT}")
    time.sleep(WAIT)
    check("H4b signed feed revokes old-bot's live session", code(lambda: old_bot.get_object(Bucket="h-agent", Key="inputs/data.bin")) == "AccessDenied")
    for mode in ("tampered", "wrongkey", "unsigned", "expired", "garbage"):
        # the trust service still lists old-bot; the attacker's documents drop it
        mock(f"/control/feed?subjects={OLD_BOT}&mode={mode}")
        time.sleep(WAIT)
        check(f"H4c bad feed ({mode}) rejected, existing revocation kept",
              code(lambda: old_bot.get_object(Bucket="h-agent", Key="inputs/data.bin")) == "AccessDenied")
    check("H4d gateway logged the rejected feeds", gw3_log().count("revoked-subjects feed rejected") >= 5)
    check("H4e agent still working before its revocation", a.get_object(Bucket="h-agent", Key="inputs/data.bin")["Body"].read() == b"input bytes")
    mock(f"/control/feed?subjects={OLD_BOT},{AGENT}&mode=good")
    time.sleep(WAIT)
    check("H4f revoking the agent (act) kills the agent session", code(lambda: a.get_object(Bucket="h-agent", Key="inputs/data.bin")) == "AccessDenied")
    check("H4g revoked agent refused new sessions at STS", sts_code(agent_tok) == "AccessDenied")
    check("H4h nested chain containing the revoked agent also cut off", code(lambda: s3(nested).get_object(Bucket="h-agent", Key="inputs/data.bin")) == "AccessDenied")
    check("H4i the human's own session keeps working", h.get_object(Bucket="h-agent", Key="outputs/run-42/result.txt")["Body"].read() == b"agent result")
    check("H4j the human can still get new sessions", sts_code(make_jwt(kid="k2")) is None)
    mock(f"/control/feed?subjects={HUMAN}&mode=good")
    time.sleep(WAIT)
    check("H4k revoking the human kills the human session", code(lambda: h.list_buckets()) == "AccessDenied")
    mock("/control/feed?subjects=&mode=good")
    time.sleep(WAIT)
    check("H4l a newer signed feed can lift a revocation", code(lambda: h.list_buckets()) is None)
    h = s3(assume(make_jwt(kid="k2")))

    # ------------------------------------------------------------ H5 encryption
    print("== H5. OFS-ENC-v1 encrypted objects (default cs=65520: 64 KiB on-disk chunks)")
    h.create_bucket(Bucket="enc-bucket")
    sizes = [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK + 4321, (2 << 20) + 777]
    blobs = {f"data/obj-{n}.bin": os.urandom(n) for n in sizes}
    for k, v in blobs.items():
        r = h.put_object(Bucket="enc-bucket", Key=k, Body=v)
    check("H5a PutObject in an encrypted bucket reports SSE AES256", r.get("ServerSideEncryption") == "AES256", r.get("ServerSideEncryption"))
    ok_raw = all(len(raw(f"/s3/enc-bucket/{k}")) == ct_len(len(v)) for k, v in blobs.items())
    check("H5b raw OrangeFS sizes are exactly the chunked ciphertext sizes", ok_raw)
    big_k = f"data/obj-{(2 << 20) + 777}.bin"
    big = blobs[big_k]
    rb = raw(f"/s3/enc-bucket/{big_k}")
    check("H5c raw bytes via pvfs2-cp are ciphertext (no plaintext window leaks)", rb != big and not leaks(big, rb))
    check("H5d GetObject returns exact plaintext for every size",
          all(h.get_object(Bucket="enc-bucket", Key=k)["Body"].read() == v for k, v in blobs.items()))
    ranges = [(70000, 140000), (CHUNK - 1, CHUNK), (5, 5), (CHUNK, 2 * CHUNK - 1), (1_000_003, 1_700_011), (len(big) - 10, len(big) - 1)]
    rok = all(h.get_object(Bucket="enc-bucket", Key=big_k, Range=f"bytes={s}-{e}")["Body"].read() == big[s:e + 1] for s, e in ranges)
    check("H5e mid-chunk / boundary / multi-chunk HTTP Range GETs return exact plaintext", rok)
    sfx = h.get_object(Bucket="enc-bucket", Key=big_k, Range="bytes=-100")
    check("H5f suffix range + Content-Range use plaintext size",
          sfx["Body"].read() == big[-100:] and sfx["ContentRange"] == f"bytes {len(big) - 100}-{len(big) - 1}/{len(big)}")
    hd = h.head_object(Bucket="enc-bucket", Key=big_k)
    check("H5g HeadObject: plaintext ContentLength, SSE AES256, plaintext MD5 ETag",
          hd["ContentLength"] == len(big) and hd.get("ServerSideEncryption") == "AES256" and hd["ETag"].strip('"') == hashlib.md5(big).hexdigest())
    ls = {o["Key"]: o["Size"] for o in h.list_objects_v2(Bucket="enc-bucket", Prefix="data/")["Contents"]}
    check("H5h ListObjectsV2 reports plaintext sizes", all(ls[k] == len(v) for k, v in blobs.items()))
    hdr = xget("user.ofs.enc.hdr", f"/s3/enc-bucket/{big_k}")
    check("H5o default cs=65520: each full on-disk chunk is exactly one 64 KiB stripe",
          hdr_cs(f"/s3/enc-bucket/{big_k}") == 65520 and ct_len(3 * CHUNK) == 3 * 65536 and len(rb) == ct_len(len(big), 65520))
    check("H5i user.ofs.enc.hdr holds a wrapped DEK under kek-a (no plaintext key)", ";kek=kek-a;wrap=A256GCM;wn=" in hdr and ";wd=" in hdr and HDR_RE.search(hdr), hdr[:200])
    mp = os.urandom((5 << 20) + 12345)
    up = h.create_multipart_upload(Bucket="enc-bucket", Key="mp/big.bin")["UploadId"]
    parts = []
    for i, off in enumerate(range(0, len(mp), 5 << 20), start=1):
        p = h.upload_part(Bucket="enc-bucket", Key="mp/big.bin", UploadId=up, PartNumber=i, Body=mp[off:off + (5 << 20)])
        parts.append({"PartNumber": i, "ETag": p["ETag"]})
    h.complete_multipart_upload(Bucket="enc-bucket", Key="mp/big.bin", UploadId=up, MultipartUpload={"Parts": parts})
    rmp = raw("/s3/enc-bucket/mp/big.bin")
    check("H5j encrypted multipart: ciphertext at rest, exact plaintext + Range back",
          len(rmp) == ct_len(len(mp)) and not leaks(mp, rmp)
          and h.get_object(Bucket="enc-bucket", Key="mp/big.bin")["Body"].read() == mp
          and h.get_object(Bucket="enc-bucket", Key="mp/big.bin", Range="bytes=5242000-5243000")["Body"].read() == mp[5242000:5243001])
    local = os.path.join(WORK, "posix-plain.txt")
    with open(local, "wb") as f:
        f.write(b"written through POSIX, never encrypted")
    ofs("pvfs2-mkdir", MNT + "/s3/enc-bucket/posix")
    ofs("pvfs2-cp", local, MNT + "/s3/enc-bucket/posix/plain.txt")
    check("H5k plaintext POSIX file in the same bucket still served as-is",
          h.get_object(Bucket="enc-bucket", Key="posix/plain.txt")["Body"].read() == b"written through POSIX, never encrypted")
    r = h.put_object(Bucket="h-plain", Key="sse/one.bin", Body=b"z" * 100000, ServerSideEncryption="AES256")
    rr = raw("/s3/h-plain/sse/one.bin")
    check("H5l per-request x-amz-server-side-encryption encrypts one object", r.get("ServerSideEncryption") == "AES256" and len(rr) == ct_len(100000) and b"z" * 64 not in rr)
    h.put_object(Bucket="h-plain", Key="sse/two.bin", Body=b"y" * 100000)
    check("H5m object without the header in that bucket stays plaintext", raw("/s3/h-plain/sse/two.bin") == b"y" * 100000)
    g1 = s3(human_g1 := assume(make_jwt(kid="k2")), url=GW1, verify=True)
    check("H5n a gateway without the KEK refuses to serve ciphertext", code(lambda: g1.get_object(Bucket="enc-bucket", Key=big_k)) == "AccessDenied")
    del human_g1

    # ------------------------------------------------------------ H6 directory policy
    print("== H6. directory-boundary encryption policy (user.ofs.enc.policy)")
    h.create_bucket(Bucket="h-dirpol")
    h.put_object(Bucket="h-dirpol", Key="secure/", Body=b"")
    h.put_object(Bucket="h-dirpol", Key="badpol/", Body=b"")
    pol = "OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=kek-b"
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v", pol, MNT + "/s3/h-dirpol/secure")
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v", "OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=kek-unknown", MNT + "/s3/h-dirpol/badpol")
    sec = os.urandom(300_000)
    r = h.put_object(Bucket="h-dirpol", Key="secure/a.bin", Body=sec)
    rs = raw("/s3/h-dirpol/secure/a.bin")
    check("H6a object under the policy directory auto-encrypted (ciphertext at rest)",
          r.get("ServerSideEncryption") == "AES256" and len(rs) == ct_len(len(sec), 65536) and not leaks(sec, rs))
    hx = xget("user.ofs.enc.hdr", "/s3/h-dirpol/secure/a.bin")
    check("H6b encrypted under the directory's KEK (kek-b), not the default", ";kek=kek-b;" in hx and HDR_RE.search(hx), hx[:200])
    check("H6c GET + mid-chunk Range return exact plaintext",
          h.get_object(Bucket="h-dirpol", Key="secure/a.bin")["Body"].read() == sec
          and h.get_object(Bucket="h-dirpol", Key="secure/a.bin", Range="bytes=65000-200000")["Body"].read() == sec[65000:200001])
    deep = os.urandom(70_000)
    h.put_object(Bucket="h-dirpol", Key="secure/deep/new/b.bin", Body=deep)
    rd = raw("/s3/h-dirpol/secure/deep/new/b.bin")
    inh = xget("user.ofs.enc.policy", "/s3/h-dirpol/secure/deep/new")
    check("H6d nested new subdirectories inherit the policy and encrypt", len(rd) == ct_len(len(deep), 65536) and not leaks(deep, rd) and "kek=kek-b" in inh, inh[:200])
    pub = os.urandom(300_000)
    r = h.put_object(Bucket="h-dirpol", Key="public/c.bin", Body=pub)
    check("H6e sibling prefix without a policy stays plaintext", r.get("ServerSideEncryption") is None and raw("/s3/h-dirpol/public/c.bin") == pub)
    h.put_object(Bucket="h-dirpol", Key="top.bin", Body=b"t" * 1000)
    check("H6f bucket root (no policy) stays plaintext", raw("/s3/h-dirpol/top.bin") == b"t" * 1000)
    mpd = os.urandom((5 << 20) + 99)
    up = h.create_multipart_upload(Bucket="h-dirpol", Key="secure/mp.bin")["UploadId"]
    p1 = h.upload_part(Bucket="h-dirpol", Key="secure/mp.bin", UploadId=up, PartNumber=1, Body=mpd[:5 << 20])
    p2 = h.upload_part(Bucket="h-dirpol", Key="secure/mp.bin", UploadId=up, PartNumber=2, Body=mpd[5 << 20:])
    h.complete_multipart_upload(Bucket="h-dirpol", Key="secure/mp.bin", UploadId=up,
                                MultipartUpload={"Parts": [{"PartNumber": 1, "ETag": p1["ETag"]}, {"PartNumber": 2, "ETag": p2["ETag"]}]})
    rm = raw("/s3/h-dirpol/secure/mp.bin")
    check("H6g CompleteMultipartUpload under the policy encrypts", len(rm) == ct_len(len(mpd), 65536) and not leaks(mpd, rm)
          and h.get_object(Bucket="h-dirpol", Key="secure/mp.bin")["Body"].read() == mpd)
    check("H6h policy naming an unknown KEK fails closed (no plaintext write)",
          code(lambda: h.put_object(Bucket="h-dirpol", Key="badpol/x.bin", Body=b"secret-ish")) == "AccessDenied"
          and "x.bin" not in ofs("pvfs2-ls", MNT + "/s3/h-dirpol/badpol", check_rc=False).stdout)
    g1 = s3(assume(make_jwt(kid="k2")), url=GW1, verify=True)
    check("H6i gateway without KEKs refuses to write plaintext under a policy directory",
          code(lambda: g1.put_object(Bucket="h-dirpol", Key="secure/via-gw1.bin", Body=b"x")) == "AccessDenied")
    check("H6j gateway without KEKs still writes the plaintext sibling", code(lambda: g1.put_object(Bucket="h-dirpol", Key="public/via-gw1.bin", Body=b"x")) is None)

    # ------------------------------------------------------------ H7 stripe-aligned chunks
    print("== H7. chunk size aligned to OrangeFS stripes (cs = strip_size - 16)")
    check("H7a legacy cs=65536 objects (policy cs=65536) decrypt + Range-read cleanly",
          hdr_cs("/s3/h-dirpol/secure/a.bin") == 65536 and range_ok(h, "h-dirpol", "secure/a.bin", sec, 65536))
    h.create_bucket(Bucket="h-stripe")
    for d in ("s256", "p256", "pauto", "s4m", "s4mplain"):
        h.put_object(Bucket="h-stripe", Key=d + "/", Body=b"")
    set_stripe("/s3/h-stripe/s256", 262144)
    # stripe-derived policies are written by libpvfs2's own tool (cs = strip_size - 16)
    ofs("pvfs2-enc", "policy", "set", "--kek-id", "kek-a", MNT + "/s3/h-stripe/s256")
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v", "OFSENCPOL1;v=1;alg=A256GCM;cs=262128;kek=kek-a", MNT + "/s3/h-stripe/p256")
    set_stripe("/s3/h-stripe/pauto", 1048576)
    ofs("pvfs2-enc", "policy", "set", "--kek-id", "kek-a", MNT + "/s3/h-stripe/pauto")
    set_stripe("/s3/h-stripe/s4m", 4194304)
    ofs("pvfs2-enc", "policy", "set", "--kek-id", "kek-a", MNT + "/s3/h-stripe/s4m")
    d256 = os.urandom(3 * 262128 + 54321)
    h.put_object(Bucket="h-stripe", Key="s256/a.bin", Body=d256)
    r256 = raw("/s3/h-stripe/s256/a.bin")
    vd = ofs("pvfs2-viewdist", "-f", MNT + "/s3/h-stripe/s256/a.bin", check_rc=False)
    check("H7a2 pvfs2-enc policy set derives cs from the stripe (256 KiB / 1 MiB / 4 MiB -> 262128 / 1048560 / 1048560)",
          [re.search(f"OFSENCPOL1;v=1;alg=A256GCM;cs={c};kek=kek-a(?![A-Za-z0-9_.:/@;-])", xget("user.ofs.enc.policy", f"/s3/h-stripe/{d}")) is not None for d, c in
           (("s256", 262128), ("pauto", 1048560), ("s4m", 1048560))] == [True] * 3,
          [xget("user.ofs.enc.policy", f"/s3/h-stripe/{d}")[-80:] for d in ("s256", "pauto", "s4m")])
    check("H7b dist_params strip_size:262144 -> cs=262128 (exact 256 KiB on-disk chunks)",
          hdr_cs("/s3/h-stripe/s256/a.bin") == 262128 and len(r256) == ct_len(len(d256), 262128) and not leaks(d256, r256))
    check("H7c file under that directory really has a 256 KiB stripe (pvfs2-viewdist)", "strip_size:262144" in vd.stdout, (vd.stdout + vd.stderr)[-200:])
    check("H7d cs=262128 object: full + mid/multi-chunk/suffix Range GETs exact",
          h.get_object(Bucket="h-stripe", Key="s256/a.bin")["Body"].read() == d256 and range_ok(h, "h-stripe", "s256/a.bin", d256, 262128))
    mps = os.urandom((5 << 20) + 4097)
    up = h.create_multipart_upload(Bucket="h-stripe", Key="s256/deep/mp.bin")["UploadId"]
    p1 = h.upload_part(Bucket="h-stripe", Key="s256/deep/mp.bin", UploadId=up, PartNumber=1, Body=mps[:5 << 20])
    p2 = h.upload_part(Bucket="h-stripe", Key="s256/deep/mp.bin", UploadId=up, PartNumber=2, Body=mps[5 << 20:])
    h.complete_multipart_upload(Bucket="h-stripe", Key="s256/deep/mp.bin", UploadId=up,
                                MultipartUpload={"Parts": [{"PartNumber": 1, "ETag": p1["ETag"]}, {"PartNumber": 2, "ETag": p2["ETag"]}]})
    rmp2 = raw("/s3/h-stripe/s256/deep/mp.bin")
    check("H7e multipart under the 256 KiB-stripe tree: cs=262128 at rest, exact GET + Range",
          hdr_cs("/s3/h-stripe/s256/deep/mp.bin") == 262128 and len(rmp2) == ct_len(len(mps), 262128) and not leaks(mps, rmp2)
          and h.get_object(Bucket="h-stripe", Key="s256/deep/mp.bin")["Body"].read() == mps
          and range_ok(h, "h-stripe", "s256/deep/mp.bin", mps, 262128))
    vdm = ofs("pvfs2-viewdist", "-f", MNT + "/s3/h-stripe/s256/deep/mp.bin", check_rc=False)
    check("H7e2 assembled multipart object also has the 256 KiB stripe", "strip_size:262144" in vdm.stdout, vdm.stdout[-200:])
    check("H7f new subdirectory inherited the 256 KiB stripe hint",
          "262144" in xget("user.pvfs2.dist_params", "/s3/h-stripe/s256/deep"))
    dp = os.urandom(700_001)
    h.put_object(Bucket="h-stripe", Key="p256/a.bin", Body=dp)
    check("H7g explicit policy cs=262128 honoured (default stripe dir) + Range",
          hdr_cs("/s3/h-stripe/p256/a.bin") == 262128 and len(raw("/s3/h-stripe/p256/a.bin")) == ct_len(len(dp), 262128)
          and range_ok(h, "h-stripe", "p256/a.bin", dp, 262128))
    da = os.urandom((3 << 20) + 5)
    h.put_object(Bucket="h-stripe", Key="pauto/a.bin", Body=da)
    check("H7h 1 MiB stripe policy -> cs=1048560 (exact 1 MiB on disk) + Range",
          hdr_cs("/s3/h-stripe/pauto/a.bin") == 1048560 and len(raw("/s3/h-stripe/pauto/a.bin")) == ct_len(len(da), 1048560)
          and range_ok(h, "h-stripe", "pauto/a.bin", da, 1048560))
    d4 = os.urandom((5 << 20) + 3)
    h.put_object(Bucket="h-stripe", Key="s4m/a.bin", Body=d4)
    check("H7i 4 MiB stripe capped at 1 MiB on disk: cs=1048560, 4 chunks per stripe + Range",
          hdr_cs("/s3/h-stripe/s4m/a.bin") == 1048560 and len(raw("/s3/h-stripe/s4m/a.bin")) == ct_len(len(d4), 1048560)
          and range_ok(h, "h-stripe", "s4m/a.bin", d4, 1048560))
    set_stripe("/s3/h-stripe/s4mplain", 262144)
    dq = os.urandom(600_000)
    r = h.put_object(Bucket="h-stripe", Key="s4mplain/sse.bin", Body=dq, ServerSideEncryption="AES256")
    check("H7j per-request SSE (no explicit [encryption].chunk_size) follows the 256 KiB stripe",
          r.get("ServerSideEncryption") == "AES256" and hdr_cs("/s3/h-stripe/s4mplain/sse.bin") == 262128
          and h.get_object(Bucket="h-stripe", Key="s4mplain/sse.bin")["Body"].read() == dq)
    h.put_object(Bucket="h-stripe", Key="s4mplain/plain.bin", Body=b"p" * 5000)
    check("H7k without a policy or SSE header the striped sibling stays plaintext", raw("/s3/h-stripe/s4mplain/plain.bin") == b"p" * 5000)


    # ------------------------------------------------------------ H9 delegated CopyObject
    print("== H9. CopyObject for scoped delegated sessions")
    from concurrent.futures import ThreadPoolExecutor
    human9 = assume(make_jwt(kid="k2"))
    h9 = s3(human9)
    for b in ("h-copy", "h-copy-src", "h-copy-dst", "h-copy-other"):
        h9.create_bucket(Bucket=b)
    src_data = os.urandom(150_000)
    h9.put_object(Bucket="h-copy", Key="inputs/data.bin", Body=src_data, Metadata={"origin": "inputs"})
    h9.put_object(Bucket="h-copy", Key="other/private.txt", Body=b"not for the agent")
    h9.put_object(Bucket="h-copy", Key="outputs/run-42/seed.txt", Body=b"seed")
    h9.put_object(Bucket="h-copy-src", Key="a/file.bin", Body=b"cross bucket source")
    h9.put_object(Bucket="h-copy-other", Key="a/file.bin", Body=b"other bucket")

    def delegated(scopes):
        return s3(assume(make_jwt(kid="k2", extra={"act": {"sub": AGENT}, "ofs_scope": scopes})))

    def cp(c, dst_bucket, dst_key, source, **kw):
        return code(lambda: c.copy_object(Bucket=dst_bucket, Key=dst_key, CopySource=source, **kw))

    def body(bucket, key):
        try:
            return h9.get_object(Bucket=bucket, Key=key)["Body"].read()
        except ClientError:
            return None

    ag = delegated(["read:h-copy/inputs/*", "write:h-copy/outputs/run-42/*", "read:h-copy-src/a/*",
                    "write:h-copy-dst/in/*"])
    r = cp(ag, "h-copy", "outputs/run-42/copy.bin", "h-copy/inputs/data.bin")
    check("H9a delegated copy with read on source and write on destination succeeds",
          r is None and body("h-copy", "outputs/run-42/copy.bin") == src_data, str(r))
    r = cp(ag, "h-copy", "outputs/run-42/copy-replace.bin", "h-copy/inputs/data.bin",
           MetadataDirective="REPLACE", Metadata={"origin": "replaced"}, ContentType="application/x-test")
    md = h9.head_object(Bucket="h-copy", Key="outputs/run-42/copy-replace.bin") if r is None else {}
    check("H9b delegated copy with MetadataDirective REPLACE succeeds and replaces metadata",
          r is None and md.get("Metadata") == {"origin": "replaced"} and md.get("ContentType") == "application/x-test"
          and body("h-copy", "outputs/run-42/copy-replace.bin") == src_data, f"{r} {md.get('Metadata')}")
    md = h9.head_object(Bucket="h-copy", Key="outputs/run-42/copy.bin")
    check("H9c delegated copy with MetadataDirective COPY (default) keeps source metadata",
          md.get("Metadata") == {"origin": "inputs"}, str(md.get("Metadata")))
    r = cp(ag, "h-copy-dst", "in/file.bin", "h-copy-src/a/file.bin")
    check("H9d delegated cross-bucket copy succeeds when both buckets' scopes allow",
          r is None and body("h-copy-dst", "in/file.bin") == b"cross bucket source", str(r))
    r = cp(ag, "h-copy", "outputs/run-42/enc-src.bin", {"Bucket": "h-copy", "Key": "inputs/data.bin"})
    check("H9e delegated copy with a dict CopySource succeeds", r is None and body("h-copy", "outputs/run-42/enc-src.bin") == src_data, str(r))

    r = cp(ag, "h-copy", "outputs/run-42/leak.txt", "h-copy/other/private.txt")
    check("H9f delegated copy without read on the source -> AccessDenied",
          r == "AccessDenied" and body("h-copy", "outputs/run-42/leak.txt") is None, str(r))
    r = cp(ag, "h-copy", "inputs/back.bin", "h-copy/inputs/data.bin")
    check("H9g delegated copy without write on the destination -> AccessDenied",
          r == "AccessDenied" and body("h-copy", "inputs/back.bin") is None, str(r))
    r = cp(ag, "h-copy", "outputs/run-43/x.bin", "h-copy/inputs/data.bin")
    check("H9h delegated copy to a sibling prefix outside the write scope -> AccessDenied", r == "AccessDenied", str(r))
    r = cp(ag, "h-copy-other", "in/file.bin", "h-copy-src/a/file.bin")
    check("H9i delegated cross-bucket copy into a bucket without a write scope -> AccessDenied", r == "AccessDenied", str(r))
    r = cp(ag, "h-copy-dst", "in/other.bin", "h-copy-other/a/file.bin")
    check("H9j delegated cross-bucket copy from a bucket without a read scope -> AccessDenied",
          r == "AccessDenied" and body("h-copy-dst", "in/other.bin") is None, str(r))
    r = cp(ag, "h-copy-src", "a/file.bin", "h-copy-dst/in/file.bin")
    check("H9k delegated cross-bucket copy in the reverse direction -> AccessDenied", r == "AccessDenied", str(r))
    wo = delegated(["write:h-copy/outputs/run-42/*"])
    r = cp(wo, "h-copy", "outputs/run-42/w-only.bin", "h-copy/inputs/data.bin")
    check("H9l delegated copy with only write on the destination -> AccessDenied", r == "AccessDenied", str(r))
    ro = delegated(["read:h-copy/inputs/*", "read:h-copy/outputs/run-42/*"])
    r = cp(ro, "h-copy", "outputs/run-42/r-only.bin", "h-copy/inputs/data.bin")
    check("H9m delegated copy with read but no write on the destination -> AccessDenied", r == "AccessDenied", str(r))

    # raw signed requests so the copy source can carry encodings boto3 would escape
    from botocore.auth import SigV4Auth
    from botocore.awsrequest import AWSRequest
    from botocore.credentials import Credentials as BotoCreds
    ag_creds = assume(make_jwt(kid="k2", extra={"act": {"sub": AGENT}, "ofs_scope":
                      ["read:h-copy/inputs/*", "write:h-copy/outputs/run-42/*"]}))

    def raw_copy(creds, dst_key, copy_source, dst_bucket="h-copy", extra=None):
        url = f"{GW3}/{dst_bucket}/{urllib.parse.quote(dst_key, safe='/%')}"
        req = AWSRequest(method="PUT", url=url, data=b"", headers={"x-amz-copy-source": copy_source,
                         "x-amz-security-token": creds["SessionToken"],
                         "x-amz-content-sha256": hashlib.sha256(b"").hexdigest(), **(extra or {})})
        SigV4Auth(BotoCreds(creds["AccessKeyId"], creds["SecretAccessKey"], creds["SessionToken"]), "s3", "us-east-1").add_auth(req)
        p = req.prepare()
        try:
            with urllib.request.urlopen(urllib.request.Request(p.url, data=b"", method="PUT", headers=dict(p.headers)),
                                        context=SSL_CTX, timeout=30) as resp:
                txt = resp.read().decode()
                return "Error" if "<Error" in txt else None
        except urllib.error.HTTPError as e:
            txt = e.read().decode()
            m = re.search(r"<Code>([^<]+)</Code>", txt)
            mm = re.search(r"<Message>([^<]+)</Message>", txt)
            raw_copy.last = (mm.group(1) if mm else "")
            return m.group(1) if m else str(e.code)

    import urllib.parse
    r = raw_copy(ag_creds, "outputs/run-42/raw-ok.bin", "/h-copy/inputs%2Fdata.bin")
    check("H9n raw delegated copy with an encoded slash in the source, inside the read scope, succeeds",
          r is None and body("h-copy", "outputs/run-42/raw-ok.bin") == src_data, str(r))
    escapes = {
        "H9o source ../ escape (inputs/../other/private.txt)": "/h-copy/inputs/../other/private.txt",
        "H9p source ../ escape with encoded dots (inputs/%2E%2E/other/private.txt)": "/h-copy/inputs/%2E%2E/other/private.txt",
        "H9q source ../ escape with encoded slashes (inputs%2F..%2Fother%2Fprivate.txt)": "/h-copy/inputs%2F..%2Fother%2Fprivate.txt",
        "H9r source ../ escape fully encoded": "/h-copy/inputs%2F%2E%2E%2Fother%2Fprivate.txt",
        "H9s source with an encoded leading ../": "h-copy/%2E%2E/h-copy/other/private.txt",
        "H9t source ./ segment": "/h-copy/inputs/./data.bin",
        "H9u source empty segment (encoded slash doubled)": "/h-copy/inputs%2F%2Fdata.bin",
    }
    for name, srcv in escapes.items():
        dst = "outputs/run-42/escape-" + name.split()[0].lower() + ".bin"
        r = raw_copy(ag_creds, dst, srcv)
        check(f"{name} -> AccessDenied", r == "AccessDenied" and body("h-copy", dst) is None, f"{r} src={srcv}")
    r = raw_copy(ag_creds, "outputs/run-42/no-src.bin", "")
    check("H9v delegated copy with an empty copy source -> AccessDenied", r == "AccessDenied", str(r))
    r = cp(ag, "h-copy", "outputs/run-42/../inputs/dd.bin", "h-copy/inputs/data.bin")
    check("H9w delegated copy with ../ in the destination -> AccessDenied",
          r == "AccessDenied" and body("h-copy", "inputs/dd.bin") is None, str(r))

    r = cp(ag, "h-copy", "outputs/run-42/missing.bin", "h-copy/inputs/missing.bin")
    check("H9x delegated copy of a missing source inside the scope -> NoSuchKey", r == "NoSuchKey", str(r))
    up = ag.create_multipart_upload(Bucket="h-copy", Key="outputs/run-42/upc.bin")["UploadId"]
    r = code(lambda: ag.upload_part_copy(Bucket="h-copy", Key="outputs/run-42/upc.bin", UploadId=up, PartNumber=1,
                                        CopySource="h-copy/inputs/data.bin"))
    code(lambda: ag.abort_multipart_upload(Bucket="h-copy", Key="outputs/run-42/upc.bin", UploadId=up))
    check("H9y delegated UploadPartCopy with read on source and write on destination succeeds", r is None, str(r))
    r = raw_copy(ag_creds, "outputs/run-42/range.bin", "/h-copy/inputs/data.bin", extra={"x-amz-copy-source-range": "bytes=0-99"})
    check("H9z delegated copy with x-amz-copy-source-range follows the same rule (allowed here)",
          r is None and body("h-copy", "outputs/run-42/range.bin") in (src_data, src_data[:100]), str(r))
    r = raw_copy(ag_creds, "outputs/run-42/range-deny.bin", "/h-copy/other/private.txt", extra={"x-amz-copy-source-range": "bytes=0-3"})
    check("H9z2 delegated range copy without read on the source -> AccessDenied", r == "AccessDenied", str(r))

    # full credentials: unchanged, including paths the backend rejects as invalid keys
    r = cp(h9, "h-copy", "full/copy.bin", "h-copy/other/private.txt")
    check("H9z3 full-credential copy across prefixes still succeeds", r is None and body("h-copy", "full/copy.bin") == b"not for the agent", str(r))
    full_creds = human9
    r = raw_copy(full_creds, "full/dotdot.bin", "/h-copy/inputs/../other/private.txt")
    check("H9z4 full-credential copy with ../ in the source is still rejected as an invalid key (InvalidArgument)",
          r == "InvalidArgument", str(r))

    # concurrent delegated copies while the source is deleted and re-created
    race_src = os.urandom(400_000)
    h9.put_object(Bucket="h-copy", Key="inputs/race.bin", Body=race_src)
    stop = {"v": False}
    bad = []

    def deleter():
        while not stop["v"]:
            h9.delete_object(Bucket="h-copy", Key="inputs/race.bin")
            h9.put_object(Bucket="h-copy", Key="inputs/race.bin", Body=race_src)

    def copier(i):
        out = []
        for j in range(15):
            k = f"outputs/run-42/race-{i}-{j}.bin"
            c = cp(ag, "h-copy", k, "h-copy/inputs/race.bin")
            if c is None:
                out.append((k, body("h-copy", k) == race_src))
            else:
                out.append((k, c in ("NoSuchKey", "InternalError")))
                if c not in ("NoSuchKey", "InternalError"):
                    out.append((k + ":" + str(c), False))
        return out

    with ThreadPoolExecutor(6) as ex:
        fd = ex.submit(deleter)
        res = [x for part in ex.map(copier, range(4)) for x in part]
        stop["v"] = True
        fd.result()
    bad = [k for k, ok in res if not ok]
    alive = gw3_log()
    check("H9z5 concurrent delegated copies while the source is deleted/re-created: every copy is complete or cleanly refused",
          not bad, str(bad[:5]))
    check("H9z6 gateway still serving after concurrent copy + delete",
          h9.head_object(Bucket="h-copy", Key="inputs/data.bin")["ContentLength"] == len(src_data))
    h9.put_object(Bucket="h-copy", Key="inputs/race.bin", Body=race_src)


    # ------------------------------------------------------------ H10 UploadPartCopy
    print("== H10. UploadPartCopy")

    def upc(c, bucket, key, up, n, source, rng=None):
        kw = {"CopySourceRange": rng} if rng is not None else {}
        try:
            r = c.upload_part_copy(Bucket=bucket, Key=key, UploadId=up, PartNumber=n, CopySource=source, **kw)
            return None, r["CopyPartResult"]["ETag"].strip('"')
        except ClientError as e:
            return e.response.get("Error", {}).get("Code") or str(e.response["ResponseMetadata"]["HTTPStatusCode"]), None

    def md5hex(b):
        return hashlib.md5(b).hexdigest()

    big_src = os.urandom((11 << 20) + 123)
    h9.put_object(Bucket="h-copy", Key="inputs/big.bin", Body=big_src)
    h9.put_object(Bucket="h-copy-src", Key="a/big.bin", Body=big_src)
    P = 5 << 20

    # full credentials: copied parts + a normal part, bytes and ETag verified
    up = h9.create_multipart_upload(Bucket="h-copy", Key="full/assembled.bin")["UploadId"]
    e1, t1 = upc(h9, "h-copy", "full/assembled.bin", up, 1, "h-copy/inputs/big.bin", f"bytes=0-{P - 1}")
    e2, t2 = upc(h9, "h-copy", "full/assembled.bin", up, 2, {"Bucket": "h-copy-src", "Key": "a/big.bin"}, f"bytes={P}-{2 * P - 1}")
    tail = big_src[2 * P:] + b"normal tail"
    t3 = h9.upload_part(Bucket="h-copy", Key="full/assembled.bin", UploadId=up, PartNumber=3, Body=tail)["ETag"].strip('"')
    rc = h9.complete_multipart_upload(Bucket="h-copy", Key="full/assembled.bin", UploadId=up,
                                      MultipartUpload={"Parts": [{"PartNumber": i, "ETag": t} for i, t in ((1, t1), (2, t2), (3, t3))]}) if None not in (t1, t2) else {}
    want = big_src + b"normal tail"
    etag_want = hashlib.md5(b"".join(bytes.fromhex(t) for t in (t1 or "", t2 or "", t3))).hexdigest() + "-3"
    check("H10a full-credential UploadPartCopy ranges + normal part: part ETags are MD5 of the copied bytes",
          e1 is None and e2 is None and t1 == md5hex(big_src[:P]) and t2 == md5hex(big_src[P:2 * P]), f"{e1} {e2}")
    check("H10b assembled object bytes match and ETag is md5-of-md5s-3",
          body("h-copy", "full/assembled.bin") == want and rc.get("ETag", "").strip('"') == etag_want, rc.get("ETag"))
    up = h9.create_multipart_upload(Bucket="h-copy", Key="full/whole.bin")["UploadId"]
    e1, t1 = upc(h9, "h-copy", "full/whole.bin", up, 1, "h-copy/inputs/data.bin")
    if t1:
        h9.complete_multipart_upload(Bucket="h-copy", Key="full/whole.bin", UploadId=up, MultipartUpload={"Parts": [{"PartNumber": 1, "ETag": t1}]})
    check("H10c full-credential UploadPartCopy without a range copies the whole source",
          e1 is None and t1 == md5hex(src_data) and body("h-copy", "full/whole.bin") == src_data, str(e1))
    up = h9.create_multipart_upload(Bucket="h-copy", Key="full/small-mid.bin")["UploadId"]
    e1, t1 = upc(h9, "h-copy", "full/small-mid.bin", up, 1, "h-copy/inputs/data.bin", "bytes=0-9")
    e2, t2 = upc(h9, "h-copy", "full/small-mid.bin", up, 2, "h-copy/inputs/data.bin")
    e3 = code(lambda: h9.complete_multipart_upload(Bucket="h-copy", Key="full/small-mid.bin", UploadId=up,
              MultipartUpload={"Parts": [{"PartNumber": 1, "ETag": t1}, {"PartNumber": 2, "ETag": t2}]})) if t1 and t2 else "nopart"
    check("H10d copied parts follow the same part-size rules as UploadPart (small non-final part accepted, as for UploadPart)",
          e1 is None and e2 is None and e3 is None and body("h-copy", "full/small-mid.bin") == src_data[:10] + src_data, f"{e1} {e2} {e3}")
    code(lambda: h9.abort_multipart_upload(Bucket="h-copy", Key="full/small-mid.bin", UploadId=up))

    # range edge cases
    up = h9.create_multipart_upload(Bucket="h-copy", Key="full/ranges.bin")["UploadId"]
    n = len(src_data)
    e, t = upc(h9, "h-copy", "full/ranges.bin", up, 1, "h-copy/inputs/data.bin", f"bytes={n - 1}-{n - 1}")
    check("H10e range of the last single byte is accepted", e is None and t == md5hex(src_data[-1:]), str(e))
    e, t = upc(h9, "h-copy", "full/ranges.bin", up, 2, "h-copy/inputs/data.bin", f"bytes=0-{n - 1}")
    check("H10f range covering the whole object is accepted", e is None and t == md5hex(src_data), str(e))
    for label, rng in (("malformed 'bytes=abc'", "bytes=abc"), ("missing unit '0-5'", "0-5"), ("open end 'bytes=5-'", "bytes=5-"),
                       ("suffix 'bytes=-5'", "bytes=-5"), ("inverted 'bytes=10-5'", "bytes=10-5")):
        e, _ = upc(h9, "h-copy", "full/ranges.bin", up, 3, "h-copy/inputs/data.bin", rng)
        check(f"H10g {label} -> InvalidArgument", e == "InvalidArgument", str(e))
    for label, rng in (("start past end", f"bytes={n}-{n + 5}"), ("last byte past end", f"bytes=0-{n}"), ("far past end", "bytes=999999-1000000")):
        e, _ = upc(h9, "h-copy", "full/ranges.bin", up, 4, "h-copy/inputs/data.bin", rng)
        check(f"H10h out-of-bounds range ({label}) -> InvalidRange", e == "InvalidRange", str(e))
    e, _ = upc(h9, "h-copy", "full/ranges.bin", up, 5, "h-copy/inputs/missing.bin")
    check("H10i UploadPartCopy of a missing source -> NoSuchKey", e == "NoSuchKey", str(e))
    e, _ = upc(h9, "h-copy", "full/ranges.bin", "0" * 32, 1, "h-copy/inputs/data.bin")
    check("H10j UploadPartCopy with an unknown upload id -> NoSuchUpload", e == "NoSuchUpload", str(e))
    e, _ = upc(h9, "h-copy", "full/ranges.bin", up, 10001, "h-copy/inputs/data.bin")
    check("H10k UploadPartCopy part number 10001 -> InvalidArgument (same part-number rule as UploadPart)", e in ("InvalidArgument", "InvalidPart"), str(e))
    code(lambda: h9.abort_multipart_upload(Bucket="h-copy", Key="full/ranges.bin", UploadId=up))

    # delegated sessions
    up = ag.create_multipart_upload(Bucket="h-copy", Key="outputs/run-42/upc-ok.bin")["UploadId"]
    e1, t1 = upc(ag, "h-copy", "outputs/run-42/upc-ok.bin", up, 1, "h-copy/inputs/big.bin", f"bytes=0-{P - 1}")
    e2, t2 = upc(ag, "h-copy", "outputs/run-42/upc-ok.bin", up, 2, "h-copy/inputs/big.bin", f"bytes={P}-{len(big_src) - 1}")
    if t1 and t2:
        ag.complete_multipart_upload(Bucket="h-copy", Key="outputs/run-42/upc-ok.bin", UploadId=up,
                                     MultipartUpload={"Parts": [{"PartNumber": 1, "ETag": t1}, {"PartNumber": 2, "ETag": t2}]})
    check("H10l delegated UploadPartCopy with ranges, read on source + write on destination, assembles the source",
          e1 is None and e2 is None and body("h-copy", "outputs/run-42/upc-ok.bin") == big_src, f"{e1} {e2}")
    up = ag.create_multipart_upload(Bucket="h-copy", Key="outputs/run-42/upc-deny.bin")["UploadId"]
    e, _ = upc(ag, "h-copy", "outputs/run-42/upc-deny.bin", up, 1, "h-copy/other/private.txt")
    check("H10m delegated UploadPartCopy without read on the source -> AccessDenied", e == "AccessDenied", str(e))
    e, _ = upc(ag, "h-copy", "outputs/run-42/upc-deny.bin", up, 1, "h-copy/other/private.txt", "bytes=abc")
    check("H10n delegated UploadPartCopy without read on the source is AccessDenied before range validation", e == "AccessDenied", str(e))
    code(lambda: ag.abort_multipart_upload(Bucket="h-copy", Key="outputs/run-42/upc-deny.bin", UploadId=up))
    e, _ = upc(ag, "h-copy", "inputs/upc-back.bin", up, 1, "h-copy/inputs/data.bin")
    check("H10o delegated UploadPartCopy without write on the destination -> AccessDenied", e == "AccessDenied", str(e))
    upd = ag.create_multipart_upload(Bucket="h-copy-dst", Key="in/upc.bin")["UploadId"]
    e1, t1 = upc(ag, "h-copy-dst", "in/upc.bin", upd, 1, "h-copy-src/a/big.bin", f"bytes=7-{P + 9}")
    if t1:
        ag.complete_multipart_upload(Bucket="h-copy-dst", Key="in/upc.bin", UploadId=upd, MultipartUpload={"Parts": [{"PartNumber": 1, "ETag": t1}]})
    check("H10p delegated cross-bucket UploadPartCopy with a range succeeds when both scopes allow",
          e1 is None and body("h-copy-dst", "in/upc.bin") == big_src[7:P + 10], str(e1))
    e, _ = upc(ag, "h-copy-dst", "in/upc.bin", upd, 1, "h-copy-other/a/file.bin")
    check("H10q delegated cross-bucket UploadPartCopy from a bucket without read scope -> AccessDenied", e == "AccessDenied", str(e))
    e, _ = upc(ag, "h-copy-other", "in/upc.bin", upd, 1, "h-copy-src/a/big.bin")
    check("H10r delegated cross-bucket UploadPartCopy into a bucket without write scope -> AccessDenied", e == "AccessDenied", str(e))
    code(lambda: h9.abort_multipart_upload(Bucket="h-copy-dst", Key="in/upc.bin", UploadId=upd))

    def raw_upc(creds, key, up, n, copy_source, rng=None, bucket="h-copy"):
        url = f"{GW3}/{bucket}/{urllib.parse.quote(key, safe='/%')}?partNumber={n}&uploadId={up}"
        hdrs = {"x-amz-copy-source": copy_source, "x-amz-security-token": creds["SessionToken"],
                "x-amz-content-sha256": hashlib.sha256(b"").hexdigest()}
        if rng is not None:
            hdrs["x-amz-copy-source-range"] = rng
        req = AWSRequest(method="PUT", url=url, data=b"", headers=hdrs)
        SigV4Auth(BotoCreds(creds["AccessKeyId"], creds["SecretAccessKey"], creds["SessionToken"]), "s3", "us-east-1").add_auth(req)
        p = req.prepare()
        try:
            with urllib.request.urlopen(urllib.request.Request(p.url, data=b"", method="PUT", headers=dict(p.headers)),
                                        context=SSL_CTX, timeout=30) as resp:
                txt = resp.read().decode()
                m = re.search(r"<Code>([^<]+)</Code>", txt)
                return m.group(1) if m else None
        except urllib.error.HTTPError as e:
            m = re.search(r"<Code>([^<]+)</Code>", e.read().decode())
            return m.group(1) if m else str(e.code)

    upx = ag.create_multipart_upload(Bucket="h-copy", Key="outputs/run-42/upc-esc.bin")["UploadId"]
    e = raw_upc(ag_creds, "outputs/run-42/upc-esc.bin", upx, 1, "/h-copy/inputs%2Fdata.bin")
    check("H10s raw delegated UploadPartCopy with an encoded slash in the source, inside the read scope, succeeds", e is None, str(e))
    for label, srcv in (("../", "/h-copy/inputs/../other/private.txt"), ("encoded dots", "/h-copy/inputs/%2E%2E/other/private.txt"),
                        ("encoded slashes", "/h-copy/inputs%2F..%2Fother%2Fprivate.txt"), ("./", "/h-copy/inputs/./data.bin"),
                        ("doubled slash", "/h-copy/inputs%2F%2Fdata.bin")):
        e = raw_upc(ag_creds, "outputs/run-42/upc-esc.bin", upx, 2, srcv)
        check(f"H10t delegated UploadPartCopy source escape ({label}) -> AccessDenied", e == "AccessDenied", f"{e} src={srcv}")
    e = cp(ag, "h-copy", "outputs/run-42/../inputs/upc-dd.bin", "h-copy/inputs/data.bin")
    eup = ag.create_multipart_upload(Bucket="h-copy", Key="outputs/run-42/upc-esc.bin")["UploadId"]
    e2 = code(lambda: ag.upload_part_copy(Bucket="h-copy", Key="outputs/run-42/../inputs/upc-dd.bin", UploadId=eup, PartNumber=1,
                                         CopySource="h-copy/inputs/data.bin"))
    check("H10u delegated UploadPartCopy with ../ in the destination -> AccessDenied",
          e2 == "AccessDenied" and body("h-copy", "inputs/upc-dd.bin") is None, f"{e2} (copy {e})")
    code(lambda: ag.abort_multipart_upload(Bucket="h-copy", Key="outputs/run-42/upc-esc.bin", UploadId=eup))
    code(lambda: ag.abort_multipart_upload(Bucket="h-copy", Key="outputs/run-42/upc-esc.bin", UploadId=upx))
    e, _ = upc(h9, "h-copy", "full/ranges.bin", "0" * 32, 1, "h-copy/inputs/../other/private.txt")
    check("H10v full-credential UploadPartCopy with ../ in the source is still an invalid key (InvalidArgument)", e == "InvalidArgument", str(e))

    # encrypted source and destination: parts copied from an encrypted object
    enc_src = os.urandom((6 << 20) + 77)
    h9.put_object(Bucket="h-dirpol", Key="secure/upc-src.bin", Body=enc_src)
    up = h9.create_multipart_upload(Bucket="h-dirpol", Key="secure/deep/upc-dst.bin")["UploadId"]
    e1, t1 = upc(h9, "h-dirpol", "secure/deep/upc-dst.bin", up, 1, "h-dirpol/secure/upc-src.bin", f"bytes=1000-{P + 5000}")
    e2, t2 = upc(h9, "h-dirpol", "secure/deep/upc-dst.bin", up, 2, "h-dirpol/secure/upc-src.bin", f"bytes={P + 5001}-{len(enc_src) - 1}")
    if t1 and t2:
        h9.complete_multipart_upload(Bucket="h-dirpol", Key="secure/deep/upc-dst.bin", UploadId=up,
                                     MultipartUpload={"Parts": [{"PartNumber": 1, "ETag": t1}, {"PartNumber": 2, "ETag": t2}]})
    stored = raw("/s3/h-dirpol/secure/deep/upc-dst.bin")
    check("H10w UploadPartCopy ranges of an encrypted source into an encrypted multipart destination read back exactly and are stored encrypted",
          e1 is None and e2 is None and body("h-dirpol", "secure/deep/upc-dst.bin") == enc_src[1000:] and enc_src[2000:2064] not in stored, f"{e1} {e2}")

    # copy racing a delete of the source
    race2 = os.urandom(3 << 20)
    h9.put_object(Bucket="h-copy", Key="inputs/race2.bin", Body=race2)
    upr = h9.create_multipart_upload(Bucket="h-copy", Key="full/race.bin")["UploadId"]
    stop2 = {"v": False}

    def deleter2():
        while not stop2["v"]:
            h9.delete_object(Bucket="h-copy", Key="inputs/race2.bin")
            h9.put_object(Bucket="h-copy", Key="inputs/race2.bin", Body=race2)

    def copier2(i):
        out = []
        for j in range(10):
            e, t = upc(h9, "h-copy", "full/race.bin", upr, 1 + i * 10 + j, "h-copy/inputs/race2.bin", f"bytes=10-{len(race2) - 11}")
            out.append(e is None and t == md5hex(race2[10:len(race2) - 10]) or e in ("NoSuchKey", "InternalError"))
        return out

    with ThreadPoolExecutor(6) as ex:
        fd = ex.submit(deleter2)
        res = [x for part in ex.map(copier2, range(4)) for x in part]
        stop2["v"] = True
        fd.result()
    code(lambda: h9.abort_multipart_upload(Bucket="h-copy", Key="full/race.bin", UploadId=upr))
    check("H10x concurrent UploadPartCopy while the source is deleted/re-created: every part is exact or cleanly refused",
          all(res), f"{sum(1 for x in res if not x)} bad of {len(res)}")
    check("H10y gateway still serving after UploadPartCopy racing deletes",
          h9.head_object(Bucket="h-copy", Key="inputs/data.bin")["ContentLength"] == len(src_data))

    interop(h)

    npass = sum(1 for _, ok in results if ok)
    print(f"\nRESULT {npass}/{len(results)} passed (hardening)")
    return 0 if npass == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
