#!/usr/bin/env python3
"""Live end-to-end suite for ofs-s3-gw (run by test/run-live.sh).

Env: GW_URL, OFS_BIN, OFS_MNT, WORK (scratch dir with the test issuer key
and revoked-subjects file).
"""
import base64
import datetime
import hashlib
import hmac
import http.client
import json
import os
import subprocess
import sys
import time
import urllib.parse

import boto3
import botocore
from botocore.config import Config
from botocore.exceptions import ClientError
from cryptography.hazmat.primitives import serialization
from boto3.s3.transfer import TransferConfig

GW = os.environ["GW_URL"]
BIN = os.environ["OFS_BIN"]
MNT = os.environ["OFS_MNT"]
WORK = os.environ["WORK"]
ISS = "https://issuer.test.example.org"
AUD = "ofs-s3-gateway"
SUB_A = "agent-a@org-one.example"
SUB_B = "agent-b@org-two.example"
SUB_REV = "agent-revoked@org-one.example"
SUB_LATE = "agent-late-revoke@org-one.example"
SUB_P = "agent-posix@org-one.example"
PBUCKET = "posix-bucket"
BUCKET = "fed-bucket"

results = []


def check(name, cond, detail=""):
    results.append((name, bool(cond)))
    print(("PASS " if cond else "FAIL ") + name + ((" -- " + detail) if detail and not cond else ""), flush=True)
    return cond


def b64u(b):
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


with open(os.path.join(WORK, "issuer-ed25519.pem"), "rb") as f:
    ISSUER_KEY = serialization.load_pem_private_key(f.read(), password=None)


def make_jwt(sub, exp_in=300, aud=AUD, iss=ISS, key=None):
    hdr = {"alg": "EdDSA", "typ": "JWT"}
    now = int(time.time())
    claims = {"sub": sub, "iss": iss, "aud": aud, "iat": now, "exp": now + exp_in}
    si = b64u(json.dumps(hdr).encode()) + "." + b64u(json.dumps(claims).encode())
    sig = (key or ISSUER_KEY).sign(si.encode())
    return si + "." + b64u(sig)


CFG = Config(signature_version="s3v4", s3={"addressing_style": "path"}, retries={"max_attempts": 1})


def sts_client():
    return boto3.client("sts", endpoint_url=GW, region_name="us-east-1", config=Config(retries={"max_attempts": 1}),
                        aws_access_key_id="unused", aws_secret_access_key="unused")


def assume(sub, **kw):
    r = sts_client().assume_role_with_web_identity(
        RoleArn="arn:aws:iam::000000000000:role/ofs-s3", RoleSessionName="e2e", WebIdentityToken=make_jwt(sub, **kw))
    return r["Credentials"]


def s3_for(creds, cfg=CFG):
    return boto3.client("s3", endpoint_url=GW, region_name="us-east-1", config=cfg,
                        aws_access_key_id=creds["AccessKeyId"], aws_secret_access_key=creds["SecretAccessKey"],
                        aws_session_token=creds["SessionToken"])


def err_code(fn):
    try:
        fn()
        return None
    except ClientError as e:
        return e.response.get("Error", {}).get("Code") or str(e.response["ResponseMetadata"]["HTTPStatusCode"])


def http_status(method, path, body=None, headers=None):
    u = urllib.parse.urlparse(GW)
    c = http.client.HTTPConnection(u.hostname, u.port, timeout=30)
    c.request(method, path, body=body, headers=headers or {})
    r = c.getresponse()
    data = r.read()
    return r.status, data


def ofs(*args, check_rc=True):
    p = subprocess.run([os.path.join(BIN, args[0])] + list(args[1:]), capture_output=True, text=True)
    if check_rc and p.returncode != 0:
        raise RuntimeError(f"{args}: rc={p.returncode} {p.stderr}")
    return p


def sha(b):
    return hashlib.sha256(b).hexdigest()


def posix_read(path):
    out = os.path.join(WORK, "posix-out.bin")
    if os.path.exists(out):
        os.remove(out)
    ofs("pvfs2-cp", MNT + path, out)
    with open(out, "rb") as f:
        return f.read()


def aws_chunked_put(creds, bucket, key, data, chunk=64 * 1024):
    """PUT with Content-Encoding aws-chunked / STREAMING-AWS4-HMAC-SHA256-PAYLOAD."""
    region, service = "us-east-1", "s3"
    t = datetime.datetime.now(datetime.timezone.utc)
    amz_date, day = t.strftime("%Y%m%dT%H%M%SZ"), t.strftime("%Y%m%d")
    scope = f"{day}/{region}/{service}/aws4_request"
    u = urllib.parse.urlparse(GW)
    host = f"{u.hostname}:{u.port}"
    path = "/" + bucket + "/" + urllib.parse.quote(key, safe="/~")
    chunks = [data[i:i + chunk] for i in range(0, len(data), chunk)] + [b""]
    sig_len = 64
    enc_len = sum(len(f"{len(c):x}") + len(";chunk-signature=") + sig_len + 2 + len(c) + 2 for c in chunks)
    headers = {
        "content-encoding": "aws-chunked",
        "content-length": str(enc_len),
        "host": host,
        "x-amz-content-sha256": "STREAMING-AWS4-HMAC-SHA256-PAYLOAD",
        "x-amz-date": amz_date,
        "x-amz-decoded-content-length": str(len(data)),
        "x-amz-security-token": creds["SessionToken"],
    }
    signed = ";".join(sorted(headers))
    canon = "\n".join(["PUT", path, "", "".join(f"{k}:{headers[k]}\n" for k in sorted(headers)), signed,
                       "STREAMING-AWS4-HMAC-SHA256-PAYLOAD"])
    sts_ = "\n".join(["AWS4-HMAC-SHA256", amz_date, scope, sha(canon.encode())])

    def h(k, m):
        return hmac.new(k, m.encode(), hashlib.sha256).digest()
    k = h(h(h(h(("AWS4" + creds["SecretAccessKey"]).encode(), day), region), service), "aws4_request")
    seed = hmac.new(k, sts_.encode(), hashlib.sha256).hexdigest()
    headers["authorization"] = (f"AWS4-HMAC-SHA256 Credential={creds['AccessKeyId']}/{scope}, "
                                f"SignedHeaders={signed}, Signature={seed}")
    body, prev = b"", seed
    empty = sha(b"")
    for c in chunks:
        s2s = "\n".join(["AWS4-HMAC-SHA256-PAYLOAD", amz_date, scope, prev, empty, sha(c)])
        cs = hmac.new(k, s2s.encode(), hashlib.sha256).hexdigest()
        body += f"{len(c):x};chunk-signature={cs}\r\n".encode() + c + b"\r\n"
        prev = cs
    assert len(body) == enc_len
    conn = http.client.HTTPConnection(u.hostname, u.port, timeout=60)
    conn.request("PUT", path, body=body, headers=headers)
    r = conn.getresponse()
    return r.status, r.read()


def main():
    # ---------------------------------------------------------------- 1
    print("== 1. fail-closed authentication")
    st, body = http_status("GET", "/")
    check("1a unsigned ListBuckets -> 403", st == 403, f"{st} {body[:200]}")
    st, body = http_status("PUT", f"/{BUCKET}")
    check("1b unsigned CreateBucket -> 403", st == 403, f"{st}")
    st, body = http_status("PUT", f"/{BUCKET}/x.txt", body=b"hello")
    check("1c unsigned PutObject -> 403", st == 403, f"{st}")
    anon = boto3.client("s3", endpoint_url=GW, region_name="us-east-1",
                        config=Config(signature_version=botocore.UNSIGNED, s3={"addressing_style": "path"}))
    check("1d boto3 UNSIGNED -> AccessDenied", err_code(lambda: anon.list_buckets()) == "AccessDenied")
    forged = {"AccessKeyId": "OFS1" + "A" * 64, "SecretAccessKey": "x" * 43, "SessionToken": "OFSTOK1.x"}
    check("1e forged AccessKeyId rejected", err_code(lambda: s3_for(forged).list_buckets()) in ("InvalidAccessKeyId", "AccessDenied", "SignatureDoesNotMatch"))
    good = assume(SUB_A)
    no_tok = dict(good, SessionToken=None)
    c_nt = boto3.client("s3", endpoint_url=GW, region_name="us-east-1", config=CFG,
                        aws_access_key_id=good["AccessKeyId"], aws_secret_access_key=good["SecretAccessKey"])
    check("1f valid key WITHOUT session token rejected", err_code(lambda: c_nt.list_buckets()) in ("InvalidToken", "AccessDenied"))
    bad_secret = dict(good, SecretAccessKey="wrong" + good["SecretAccessKey"][5:])
    check("1g wrong secret -> SignatureDoesNotMatch", err_code(lambda: s3_for(bad_secret).list_buckets()) == "SignatureDoesNotMatch")

    # ---------------------------------------------------------------- 2
    print("== 2. STS AssumeRoleWithWebIdentity")
    check("2a valid JWT -> session credentials", good["AccessKeyId"].startswith("OFS1") and good["SessionToken"])
    a = s3_for(good)
    check("2b session credentials work (ListBuckets)", "Buckets" in a.list_buckets())
    e = err_code(lambda: assume(SUB_A, exp_in=-600))
    check("2c expired JWT rejected", e == "ExpiredTokenException", str(e))
    e = err_code(lambda: assume(SUB_A, aud="someone-else"))
    check("2d wrong audience rejected", e == "InvalidIdentityToken", str(e))
    e = err_code(lambda: assume(SUB_A, iss="https://evil.example"))
    check("2e wrong issuer rejected", e == "InvalidIdentityToken", str(e))
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    e = err_code(lambda: assume(SUB_A, key=Ed25519PrivateKey.generate()))
    check("2f JWT signed by untrusted key rejected", e == "InvalidIdentityToken", str(e))
    e = err_code(lambda: assume("unmapped@org-three.example"))
    check("2g unmapped subject rejected", e == "AccessDenied", str(e))
    with open(os.path.join(WORK, "revoked-subjects"), "w") as f:
        f.write(SUB_REV + "\n")
    e = err_code(lambda: assume(SUB_REV))
    check("2h revoked subject rejected at STS", e == "AccessDenied", str(e))
    late = assume(SUB_LATE)
    lc = s3_for(late)
    ok_before = "Buckets" in lc.list_buckets()
    time.sleep(1.1)  # distinct mtime for the revocation file
    with open(os.path.join(WORK, "revoked-subjects"), "a") as f:
        f.write(SUB_LATE + "\n")
    e = err_code(lambda: lc.list_buckets())
    check("2i live session revoked mid-flight (next request denied)", ok_before and e == "AccessDenied", str(e))
    unsigned = boto3.client("sts", endpoint_url=GW, region_name="us-east-1", config=Config(signature_version=botocore.UNSIGNED))
    r = unsigned.assume_role_with_web_identity(RoleArn="arn:aws:iam::000000000000:role/x", RoleSessionName="unsigned-call",
                                               WebIdentityToken=make_jwt(SUB_B), DurationSeconds=900)
    exp = r["Credentials"]["Expiration"]
    secs = (exp - datetime.datetime.now(datetime.timezone.utc)).total_seconds()
    check("2j DurationSeconds honored (900 s)", 880 <= secs <= 905, str(secs))
    b = s3_for(r["Credentials"])

    # ---------------------------------------------------------------- 3
    print("== 3. Put/Head/Get/Range/metadata + POSIX visibility")
    a.create_bucket(Bucket=BUCKET)
    check("3a CreateBucket", any(x["Name"] == BUCKET for x in a.list_buckets()["Buckets"]))
    data = os.urandom(9 * 1024 * 1024 + 12345)  # > 2 I/O chunks, not chunk aligned
    key = "datasets/run-01/blob.bin"
    a.put_object(Bucket=BUCKET, Key=key, Body=data, ContentType="application/x-test",
                 Metadata={"project": "eureka", "owner-org": "org-one"})
    h = a.head_object(Bucket=BUCKET, Key=key)
    check("3b HeadObject size", h["ContentLength"] == len(data))
    check("3c ETag == MD5", h["ETag"].strip('"') == hashlib.md5(data).hexdigest(), h["ETag"])
    check("3d Content-Type round-trip", h["ContentType"] == "application/x-test", h.get("ContentType"))
    check("3e x-amz-meta-* round-trip", h["Metadata"] == {"project": "eureka", "owner-org": "org-one"}, str(h["Metadata"]))
    g = a.get_object(Bucket=BUCKET, Key=key)["Body"].read()
    check("3f GetObject full bytes match", sha(g) == sha(data))
    r = a.get_object(Bucket=BUCKET, Key=key, Range="bytes=4194300-4194400")
    check("3g Range read (chunk boundary)", r["Body"].read() == data[4194300:4194401] and r["ContentRange"] == f"bytes 4194300-4194400/{len(data)}", r.get("ContentRange"))
    r = a.get_object(Bucket=BUCKET, Key=key, Range="bytes=-1000")
    check("3h suffix Range read", r["Body"].read() == data[-1000:])
    check("3i unsatisfiable Range -> InvalidRange", err_code(lambda: a.get_object(Bucket=BUCKET, Key=key, Range=f"bytes={len(data) + 10}-")) == "InvalidRange")
    ls = ofs("pvfs2-ls", "-l", f"{MNT}/s3/{BUCKET}/datasets/run-01").stdout
    check("3j POSIX pvfs2-ls shows object, owned by mapped uid 2001", "blob.bin" in ls and " 2001 " in ls, ls)
    check("3k POSIX pvfs2-cp bytes identical to S3 upload", sha(posix_read(f"/s3/{BUCKET}/{key}")) == sha(data))
    xa = ofs("pvfs2-xattr", "-t", "-k", "user.ofs.s3.etag", f"{MNT}/s3/{BUCKET}/{key}", check_rc=False)
    check("3l POSIX xattr user.ofs.s3.etag readable", hashlib.md5(data).hexdigest() in (xa.stdout + xa.stderr), xa.stdout + xa.stderr)
    # POSIX -> S3 direction
    src = os.path.join(WORK, "from-posix.bin")
    pdata = os.urandom(300000)
    with open(src, "wb") as f:
        f.write(pdata)
    pc = s3_for(assume(SUB_P))
    pc.create_bucket(Bucket=PBUCKET)
    ofs("pvfs2-mkdir", f"{MNT}/s3/{PBUCKET}/posix-dir")
    ofs("pvfs2-cp", src, f"{MNT}/s3/{PBUCKET}/posix-dir/from-posix.bin")
    g2 = pc.get_object(Bucket=PBUCKET, Key="posix-dir/from-posix.bin")
    check("3m POSIX-written file (pvfs2-cp) readable via S3, synthetic ETag", sha(g2["Body"].read()) == sha(pdata) and g2["ETag"].strip('"').startswith("posix-"), g2.get("ETag"))
    check("3m2 POSIX-written file appears in ListObjectsV2", [o["Key"] for o in pc.list_objects_v2(Bucket=PBUCKET)["Contents"]] == ["posix-dir/from-posix.bin"])
    st, body = aws_chunked_put(good, BUCKET, "chunked/aws-chunked.bin", data[:1_000_003])
    got = a.get_object(Bucket=BUCKET, Key="chunked/aws-chunked.bin")["Body"].read() if st == 200 else b""
    check("3n aws-chunked STREAMING-AWS4-HMAC-SHA256-PAYLOAD PUT", st == 200 and got == data[:1_000_003], f"{st} {body[:300]}")
    tampered = bytearray(data[:200000])
    st2, _ = aws_chunked_put(good, BUCKET, "chunked/ok.bin", bytes(tampered))
    # flip a byte after signing by monkeypatching: send a body whose chunk signature does not match
    st3 = None
    try:
        orig = http.client.HTTPConnection.request

        def evil(self, method, url, body=None, headers={}, **kw):
            if isinstance(body, (bytes, bytearray)) and b"chunk-signature=" in body:
                b2 = bytearray(body)
                i = b2.index(b"\r\n") + 10
                b2[i] ^= 0xFF
                body = bytes(b2)
            return orig(self, method, url, body=body, headers=headers, **kw)
        http.client.HTTPConnection.request = evil
        st3, _ = aws_chunked_put(good, BUCKET, "chunked/tampered.bin", bytes(tampered))
    finally:
        http.client.HTTPConnection.request = orig
    e = err_code(lambda: a.head_object(Bucket=BUCKET, Key="chunked/tampered.bin"))
    check("3o tampered aws-chunked body rejected, nothing installed", st2 == 200 and st3 is not None and st3 >= 400 and e in ("404", "NoSuchKey"), f"{st2} {st3} {e}")
    # default boto3 (flexible checksums: CRC32 trailer / header) end to end
    a.put_object(Bucket=BUCKET, Key="checksummed.bin", Body=data[:777777], ChecksumAlgorithm="CRC32")
    check("3p PutObject with x-amz-checksum-crc32 verified", a.get_object(Bucket=BUCKET, Key="checksummed.bin")["Body"].read() == data[:777777])
    e = err_code(lambda: a.put_object(Bucket=BUCKET, Key="bad-md5.bin", Body=b"abc", ContentMD5=base64.b64encode(hashlib.md5(b"xyz").digest()).decode()))
    check("3q bad Content-MD5 -> BadDigest, nothing installed", e == "BadDigest" and err_code(lambda: a.head_object(Bucket=BUCKET, Key="bad-md5.bin")) in ("404", "NoSuchKey"), str(e))
    # per-user identity: org-two agent (uid 2002) cannot overwrite/delete org-one's object
    e = err_code(lambda: b.put_object(Bucket=BUCKET, Key=key, Body=b"overwrite"))
    check("3r other identity (uid 2002) cannot overwrite (POSIX perms enforced)", e == "AccessDenied", str(e))
    check("3s other identity can read 0644 object", sha(b.get_object(Bucket=BUCKET, Key=key)["Body"].read()) == sha(data))
    a.put_object(Bucket=BUCKET, Key="overwrite.txt", Body=b"version one", Metadata={"v": "1"})
    a.put_object(Bucket=BUCKET, Key="overwrite.txt", Body=b"v2")
    o = a.get_object(Bucket=BUCKET, Key="overwrite.txt")
    check("3t owner overwrite replaces bytes and metadata atomically", o["Body"].read() == b"v2" and o["Metadata"] == {}, str(o["Metadata"]))
    e = err_code(lambda: a.put_object(Bucket=BUCKET, Key="datasets", Body=b"x"))
    check("3u key that is already a POSIX directory (prefix) is refused", e == "InvalidRequest", str(e))

    # ---------------------------------------------------------------- 4
    print("== 4. multipart upload")
    big = os.urandom(5 * 1024 * 1024 * 2 + 3 * 1024 * 1024 + 17)
    mk = "mpu/model-checkpoint.bin"
    up = a.create_multipart_upload(Bucket=BUCKET, Key=mk, ContentType="application/octet-stream", Metadata={"step": "1000"})
    uid_ = up["UploadId"]
    parts, off, n = [], 0, 1
    for size in (5 * 1024 * 1024, 5 * 1024 * 1024, len(big) - 10 * 1024 * 1024):
        r = a.upload_part(Bucket=BUCKET, Key=mk, UploadId=uid_, PartNumber=n, Body=big[off:off + size])
        parts.append({"PartNumber": n, "ETag": r["ETag"]})
        off += size
        n += 1
    staged = ofs("pvfs2-ls", "-l", f"{MNT}/s3/{BUCKET}/.ofs-s3-multipart", check_rc=False).stdout
    check("4a parts staged in private .ofs-s3-multipart/u2001/ (0700, uid 2001)", "u2001" in staged and "drwx------" in staged and " 2001 " in staged, staged)
    check("4b object not visible before Complete", err_code(lambda: a.head_object(Bucket=BUCKET, Key=mk)) in ("404", "NoSuchKey"))
    e = err_code(lambda: a.complete_multipart_upload(Bucket=BUCKET, Key=mk, UploadId=uid_, MultipartUpload={"Parts": [parts[1], parts[0], parts[2]]}))
    check("4c out-of-order part list rejected", e == "InvalidPartOrder", str(e))
    bad = [dict(parts[0]), parts[1], parts[2]]
    bad[0]["ETag"] = '"' + "0" * 32 + '"'
    e = err_code(lambda: a.complete_multipart_upload(Bucket=BUCKET, Key=mk, UploadId=uid_, MultipartUpload={"Parts": bad}))
    check("4d wrong part ETag rejected", e == "InvalidPart", str(e))
    r = a.complete_multipart_upload(Bucket=BUCKET, Key=mk, UploadId=uid_, MultipartUpload={"Parts": parts})
    want = hashlib.md5(b"".join(hashlib.md5(big[i:i + s]).digest() for i, s in ((0, 5 << 20), (5 << 20, 5 << 20), (10 << 20, len(big) - (10 << 20))))).hexdigest() + "-3"
    check("4e CompleteMultipartUpload ETag = md5-of-md5s-3", r["ETag"].strip('"') == want, r["ETag"])
    got = a.get_object(Bucket=BUCKET, Key=mk)
    check("4f multipart bytes identical (sha256)", sha(got["Body"].read()) == sha(big))
    check("4g multipart metadata applied before rename", got["Metadata"] == {"step": "1000"} and got["ContentType"] == "application/octet-stream")
    check("4h multipart object identical via POSIX pvfs2-cp", sha(posix_read(f"/s3/{BUCKET}/{mk}")) == sha(big))
    e = err_code(lambda: a.upload_part(Bucket=BUCKET, Key=mk, UploadId=uid_, PartNumber=4, Body=b"late"))
    check("4i upload staging removed after Complete", e == "NoSuchUpload", str(e))
    eb = err_code(lambda: b.upload_part(Bucket=BUCKET, Key="mpu/aborted.bin", UploadId="0" * 32, PartNumber=1, Body=b"z"))
    check("4i2 other identity cannot use someone else's upload namespace", eb == "NoSuchUpload", str(eb))
    up2 = a.create_multipart_upload(Bucket=BUCKET, Key="mpu/aborted.bin")["UploadId"]
    a.upload_part(Bucket=BUCKET, Key="mpu/aborted.bin", UploadId=up2, PartNumber=1, Body=b"x" * 1000)
    a.abort_multipart_upload(Bucket=BUCKET, Key="mpu/aborted.bin", UploadId=up2)
    e = err_code(lambda: a.upload_part(Bucket=BUCKET, Key="mpu/aborted.bin", UploadId=up2, PartNumber=2, Body=b"y"))
    check("4j AbortMultipartUpload removes upload", e == "NoSuchUpload", str(e))
    e = err_code(lambda: a.upload_part(Bucket=BUCKET, Key="mpu/x.bin", UploadId="../../outside", PartNumber=1, Body=b"y"))
    check("4k path-like UploadId rejected", e == "NoSuchUpload", str(e))
    # boto3 transfer manager: concurrent parts + concurrent ranged GETs
    tf = os.path.join(WORK, "transfer.bin")
    tdata = os.urandom(40 * 1024 * 1024 + 5)
    with open(tf, "wb") as f:
        f.write(tdata)
    tc = TransferConfig(multipart_threshold=8 << 20, multipart_chunksize=8 << 20, max_concurrency=6)
    t0 = time.time()
    a.upload_file(tf, BUCKET, "mpu/transfer.bin", Config=tc)
    t_up = time.time() - t0
    dl = os.path.join(WORK, "transfer.dl")
    t0 = time.time()
    a.download_file(BUCKET, "mpu/transfer.bin", dl, Config=tc)
    t_dn = time.time() - t0
    with open(dl, "rb") as f:
        check(f"4l transfer manager 40 MiB, 6-way concurrent parts/ranges round-trip (up {40 / t_up:.0f} MiB/s, down {40 / t_dn:.0f} MiB/s)", sha(f.read()) == sha(tdata))

    # ---------------------------------------------------------------- 5
    print("== 5. ListObjectsV2")
    lb = "list-bucket"
    a.create_bucket(Bucket=lb)
    keys = ["a-b", "a/x", "a/y/z", "a.c", "a0", "b", "é", "ü/1", "日本/2", "z z+%.txt", "a/y/w", "c/d/e/f"]
    for k in keys:
        a.put_object(Bucket=lb, Key=k, Body=k.encode())
    want = sorted(keys, key=lambda s: s.encode("utf-8"))
    got = [o["Key"] for o in a.list_objects_v2(Bucket=lb)["Contents"]]
    check("5a full listing in UTF-8 byte order", got == want, f"{got} != {want}")
    got = [o["Key"] for o in a.list_objects_v2(Bucket=lb, Prefix="a/")["Contents"]]
    check("5b prefix a/", got == ["a/x", "a/y/w", "a/y/z"], str(got))
    r = a.list_objects_v2(Bucket=lb, Delimiter="/")
    cps = [c["Prefix"] for c in r.get("CommonPrefixes", [])]
    objs = [o["Key"] for o in r.get("Contents", [])]
    check("5c delimiter / -> CommonPrefixes", cps == ["a/", "c/", "ü/", "日本/"] and objs == ["a-b", "a.c", "a0", "b", "z z+%.txt", "é"], f"{cps} {objs}")
    r = a.list_objects_v2(Bucket=lb, Prefix="a/", Delimiter="/")
    check("5d prefix a/ + delimiter", [c["Prefix"] for c in r.get("CommonPrefixes", [])] == ["a/y/"] and [o["Key"] for o in r["Contents"]] == ["a/x"])
    r = a.list_objects_v2(Bucket=lb, Prefix="a")
    check("5e partial-name prefix 'a'", [o["Key"] for o in r["Contents"]] == [k for k in want if k.startswith("a")])
    pages, tok, seen = 0, None, []
    while True:
        kw = {"Bucket": lb, "MaxKeys": 2}
        if tok:
            kw["ContinuationToken"] = tok
        r = a.list_objects_v2(**kw)
        seen += [o["Key"] for o in r.get("Contents", [])]
        pages += 1
        if not r["IsTruncated"]:
            break
        tok = r["NextContinuationToken"]
    check(f"5f pagination MaxKeys=2 ({pages} pages) == full listing", seen == want and pages == 6, f"{pages} {seen}")
    pg = a.get_paginator("list_objects_v2")
    cp_all, ob_all = [], []
    for page in pg.paginate(Bucket=lb, Delimiter="/", PaginationConfig={"PageSize": 1}):
        cp_all += [c["Prefix"] for c in page.get("CommonPrefixes", [])]
        ob_all += [o["Key"] for o in page.get("Contents", [])]
    check("5g paginated delimiter listing (PageSize=1) has no duplicates", cp_all == ["a/", "c/", "ü/", "日本/"] and len(ob_all) == 6, f"{cp_all} {ob_all}")
    r = a.list_objects_v2(Bucket=lb, StartAfter="a0")
    check("5h StartAfter", [o["Key"] for o in r["Contents"]] == [k for k in want if k.encode() > b"a0"])
    check("5i staging dir never listed", all(not o["Key"].startswith(".ofs-s3") for o in a.list_objects_v2(Bucket=BUCKET)["Contents"]))

    # ---------------------------------------------------------------- 6
    print("== 6. symlink escape attempts")
    # a POSIX user with write access to the bucket plants symlinks pointing
    # outside the S3 root (/outside holds a secret file)
    ofs("pvfs2-ln", "-s", "../../outside", f"{MNT}/s3/{PBUCKET}/escape")
    ofs("pvfs2-ln", "-s", "../../outside/secret.txt", f"{MNT}/s3/{PBUCKET}/secret-link.txt")
    ofs("pvfs2-ln", "-s", "../../../outside", f"{MNT}/s3/{PBUCKET}/posix-dir/deep-escape")
    ofs("pvfs2-ln", "-s", "../outside", f"{MNT}/s3/evil-bucket")
    for who, cl in (("owner", pc), ("other org", a)):
        e = err_code(lambda: cl.get_object(Bucket=PBUCKET, Key="escape/secret.txt"))
        check(f"6a GET through symlinked directory rejected ({who})", e == "AccessDenied", str(e))
    e = err_code(lambda: pc.get_object(Bucket=PBUCKET, Key="secret-link.txt"))
    check("6b GET of symlink object rejected", e == "AccessDenied", str(e))
    e = err_code(lambda: pc.get_object(Bucket=PBUCKET, Key="posix-dir/deep-escape/secret.txt"))
    check("6b2 GET through nested symlink rejected", e == "AccessDenied", str(e))
    e = err_code(lambda: pc.put_object(Bucket=PBUCKET, Key="escape/planted.txt", Body=b"pwned"))
    check("6c PUT through symlinked directory rejected", e == "AccessDenied", str(e))
    e = err_code(lambda: pc.put_object(Bucket=PBUCKET, Key="secret-link.txt", Body=b"overwrite-target"))
    check("6c2 PUT over a symlink object rejected", e == "AccessDenied", str(e))
    up3 = pc.create_multipart_upload(Bucket=PBUCKET, Key="escape/mpu-planted.bin")["UploadId"]
    pt = pc.upload_part(Bucket=PBUCKET, Key="escape/mpu-planted.bin", UploadId=up3, PartNumber=1, Body=b"m" * 100)
    e = err_code(lambda: pc.complete_multipart_upload(Bucket=PBUCKET, Key="escape/mpu-planted.bin", UploadId=up3, MultipartUpload={"Parts": [{"PartNumber": 1, "ETag": pt["ETag"]}]}))
    check("6c3 multipart Complete through symlinked directory rejected", e == "AccessDenied", str(e))
    pc.abort_multipart_upload(Bucket=PBUCKET, Key="escape/mpu-planted.bin", UploadId=up3)
    e = err_code(lambda: a.get_object(Bucket="evil-bucket", Key="secret.txt"))
    check("6d symlinked bucket rejected", e in ("AccessDenied", "NoSuchBucket"), str(e))
    e = err_code(lambda: pc.head_object(Bucket=PBUCKET, Key="escape/secret.txt"))
    check("6e HEAD through symlink rejected", e in ("403", "AccessDenied"), str(e))
    out = ofs("pvfs2-ls", f"{MNT}/outside").stdout
    check("6f nothing planted outside the S3 root", "planted" not in out and "secret.txt" in out, out)
    names = [o["Key"] for o in pc.list_objects_v2(Bucket=PBUCKET).get("Contents", [])]
    check("6g symlinks never exposed in listings", names == ["posix-dir/from-posix.bin"], str(names))
    e = err_code(lambda: pc.delete_object(Bucket=PBUCKET, Key="escape/secret.txt"))
    check("6g2 DELETE through symlink rejected", e == "AccessDenied" and "secret.txt" in ofs("pvfs2-ls", f"{MNT}/outside").stdout, str(e))
    check("6h evil-bucket not in ListBuckets", "evil-bucket" not in [x["Name"] for x in a.list_buckets()["Buckets"]])
    e = err_code(lambda: a.get_object(Bucket=BUCKET, Key="../outside/secret.txt"))
    check("6i ../ traversal key rejected", e in ("InvalidArgument", "AccessDenied", "NoSuchKey", "400"), str(e))

    # ---------------------------------------------------------------- 7
    print("== 7. delete + cleanup")
    a.delete_object(Bucket=BUCKET, Key=key)
    check("7a DeleteObject removes object", err_code(lambda: a.head_object(Bucket=BUCKET, Key=key)) in ("404", "NoSuchKey"))
    ls = ofs("pvfs2-ls", f"{MNT}/s3/{BUCKET}", check_rc=False).stdout
    check("7b gone from POSIX and empty prefix dirs pruned", "datasets" not in ls, ls)
    check("7c deleting a missing key succeeds (S3 semantics)", err_code(lambda: a.delete_object(Bucket=BUCKET, Key="nope")) is None)
    for k in keys:
        a.delete_object(Bucket=lb, Key=k)
    check("7d bucket empty after deletes", a.list_objects_v2(Bucket=lb).get("KeyCount") == 0)
    a.delete_bucket(Bucket=lb)
    check("7e DeleteBucket", lb not in [x["Name"] for x in a.list_buckets()["Buckets"]])
    check("7f non-empty bucket refuses delete", err_code(lambda: a.delete_bucket(Bucket=BUCKET)) == "BucketNotEmpty")

    # ---------------------------------------------------------------- 8
    print("== 8. concurrency (bounded libpvfs2 pool under load)")
    from concurrent.futures import ThreadPoolExecutor
    blobs = {f"stress/obj-{i:03d}.bin": os.urandom(1_500_000 + i * 997) for i in range(64)}
    t0 = time.time()
    with ThreadPoolExecutor(32) as ex:
        list(ex.map(lambda kv: a.put_object(Bucket=BUCKET, Key=kv[0], Body=kv[1]), blobs.items()))
        got = dict(ex.map(lambda k: (k, a.get_object(Bucket=BUCKET, Key=k)["Body"].read()), blobs))
    dt = time.time() - t0
    mib = 2 * sum(len(v) for v in blobs.values()) / 1048576
    check(f"8a 32 clients x 64 objects PUT+GET all identical ({mib:.0f} MiB in {dt:.1f}s)", all(sha(got[k]) == sha(v) for k, v in blobs.items()))
    lst = [o["Key"] for o in a.list_objects_v2(Bucket=BUCKET, Prefix="stress/")["Contents"]]
    check("8b listing after concurrent writes complete and sorted", lst == sorted(blobs))
    with ThreadPoolExecutor(32) as ex:
        list(ex.map(lambda k: a.delete_object(Bucket=BUCKET, Key=k), blobs))
    check("8c concurrent deletes", a.list_objects_v2(Bucket=BUCKET, Prefix="stress/").get("KeyCount") == 0)

    # ---------------------------------------------------------------- 9
    gw2 = os.environ.get("GW2_URL")
    if gw2:
        print("== 9. two gateways, shared master key (stateless sessions)")
        creds = assume(SUB_A)  # minted by gateway 1
        c2 = boto3.client("s3", endpoint_url=gw2, region_name="us-east-1", config=CFG,
                          aws_access_key_id=creds["AccessKeyId"], aws_secret_access_key=creds["SecretAccessKey"],
                          aws_session_token=creds["SessionToken"])
        c2.put_object(Bucket=BUCKET, Key="ha/via-gw2.txt", Body=b"written through gateway 2")
        check("9a session from gateway 1 accepted by gateway 2", a.get_object(Bucket=BUCKET, Key="ha/via-gw2.txt")["Body"].read() == b"written through gateway 2")
        up = a.create_multipart_upload(Bucket=BUCKET, Key="ha/split.bin")["UploadId"]
        p1 = a.upload_part(Bucket=BUCKET, Key="ha/split.bin", UploadId=up, PartNumber=1, Body=b"1" * (5 << 20))
        p2 = c2.upload_part(Bucket=BUCKET, Key="ha/split.bin", UploadId=up, PartNumber=2, Body=b"2" * 1000)
        c2.complete_multipart_upload(Bucket=BUCKET, Key="ha/split.bin", UploadId=up, MultipartUpload={"Parts": [{"PartNumber": 1, "ETag": p1["ETag"]}, {"PartNumber": 2, "ETag": p2["ETag"]}]})
        check("9b multipart split across gateways (parts staged in OrangeFS)", c2.head_object(Bucket=BUCKET, Key="ha/split.bin")["ContentLength"] == (5 << 20) + 1000)
        with open(os.path.join(WORK, "revoked-subjects"), "a") as f:
            f.write(SUB_A + "\n")
        e1 = err_code(lambda: a.list_buckets())
        e2_ = err_code(lambda: c2.list_buckets())
        check("9c revocation enforced on both gateways", e1 == "AccessDenied" and e2_ == "AccessDenied", f"{e1} {e2_}")

    npass = sum(1 for _, ok in results if ok)
    print(f"\nRESULT {npass}/{len(results)} passed")
    return 0 if npass == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
