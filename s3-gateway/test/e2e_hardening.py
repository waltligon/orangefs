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
    m = re.search(r'"chunk":(\d+)', xget("user.ofs.enc.hdr", path))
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
    check("H5i user.ofs.enc.hdr holds a wrapped DEK under kek-a (no plaintext key)", '"kek_id":"kek-a"' in hdr and '"dek":"' in hdr, hdr[:200])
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
    check("H6b encrypted under the directory's KEK (kek-b), not the default", '"kek_id":"kek-b"' in hx, hx[:200])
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
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v", "OFSENCPOL1;v=1;alg=A256GCM;kek=kek-a", MNT + "/s3/h-stripe/s256")
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v", "OFSENCPOL1;v=1;alg=A256GCM;cs=262128;kek=kek-a", MNT + "/s3/h-stripe/p256")
    set_stripe("/s3/h-stripe/pauto", 1048576)
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v", "OFSENCPOL1;v=1;alg=A256GCM;cs=auto;kek=kek-a", MNT + "/s3/h-stripe/pauto")
    set_stripe("/s3/h-stripe/s4m", 4194304)
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v", "OFSENCPOL1;v=1;alg=A256GCM;cs=0;kek=kek-a", MNT + "/s3/h-stripe/s4m")
    d256 = os.urandom(3 * 262128 + 54321)
    h.put_object(Bucket="h-stripe", Key="s256/a.bin", Body=d256)
    r256 = raw("/s3/h-stripe/s256/a.bin")
    vd = ofs("pvfs2-viewdist", "-f", MNT + "/s3/h-stripe/s256/a.bin", check_rc=False)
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
    check("H7h cs=auto with a 1 MiB stripe -> cs=1048560 (exact 1 MiB on disk) + Range",
          hdr_cs("/s3/h-stripe/pauto/a.bin") == 1048560 and len(raw("/s3/h-stripe/pauto/a.bin")) == ct_len(len(da), 1048560)
          and range_ok(h, "h-stripe", "pauto/a.bin", da, 1048560))
    d4 = os.urandom((5 << 20) + 3)
    h.put_object(Bucket="h-stripe", Key="s4m/a.bin", Body=d4)
    check("H7i 4 MiB stripe capped by max_chunk_size (1 MiB): cs=1048560, 4 chunks per stripe + Range",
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

    npass = sum(1 for _, ok in results if ok)
    print(f"\nRESULT {npass}/{len(results)} passed (hardening)")
    return 0 if npass == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
