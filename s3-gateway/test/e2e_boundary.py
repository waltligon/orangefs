#!/usr/bin/env python3
"""Encryption-boundary regression checks for ofs-s3-gw.

Env: GW_URL, OFS_BIN, OFS_MNT, WORK, BOUNDARY=on|off.
OFS_BIN must contain encryption-aware pvfs2-xattr and pvfs2-cp when the
server enforces boundaries.  Run by a local live script; not wired into CI.
"""
import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_s3 as t
import e2e_hardening as hz

BIN = os.environ["OFS_BIN"]
MNT = os.environ["OFS_MNT"]
WORK = os.environ["WORK"]
ON = os.environ.get("BOUNDARY", "on") == "on"
B = "bnd-bucket"
POL = "OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=kek-a"
NONE = "OFSENCPOL1;v=1;alg=NONE"


def ofs(*args, check_rc=True):
    p = subprocess.run([os.path.join(BIN, args[0])] + list(args[1:]), capture_output=True, text=True)
    if check_rc and p.returncode != 0:
        raise RuntimeError(f"{args}: rc={p.returncode} {p.stderr}")
    return p


def raw(path):
    out = os.path.join(WORK, "bnd-raw.bin")
    if os.path.exists(out):
        os.remove(out)
    ofs("pvfs2-cp", MNT + path, out)
    with open(out, "rb") as f:
        return f.read()


def xget(key, path):
    r = ofs("pvfs2-xattr", "-t", "-k", key, MNT + path, check_rc=False)
    return r.stdout + r.stderr


def names(path):
    return ofs("pvfs2-ls", MNT + path, check_rc=False).stdout.split()


def hidden_left(path):
    return [n for n in names(path) if n.startswith(".ofs-s3-")]


def main():
    h = hz.s3(hz.assume(hz.make_jwt(kid="k2")))
    h.create_bucket(Bucket=B)
    h.put_object(Bucket=B, Key="secure/", Body=b"")
    h.put_object(Bucket=B, Key="secure/open/", Body=b"")
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v", POL, f"{MNT}/s3/{B}/secure")
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v", NONE, f"{MNT}/s3/{B}/secure/open")

    data = os.urandom(200_000)
    r = h.put_object(Bucket=B, Key="secure/a.bin", Body=data)
    got = h.get_object(Bucket=B, Key="secure/a.bin")["Body"].read()
    stored = raw(f"/s3/{B}/secure/a.bin")
    hdr = xget("user.ofs.enc.hdr", f"/s3/{B}/secure/a.bin")
    t.check("B1 PUT into an encrypted prefix from plaintext bucket staging returns the plaintext",
            got == data and r.get("ServerSideEncryption") == "AES256", str(r.get("ServerSideEncryption")))
    t.check("B2 stored bytes are ciphertext under the directory KEK",
            stored != data and data[:64] not in stored and "kek=kek-a" in hdr, hdr[:180])

    data2 = os.urandom(180_000)
    h.put_object(Bucket=B, Key="secure/a.bin", Body=data2)
    t.check("B3 overwrite of an encrypted object returns the new plaintext",
            h.get_object(Bucket=B, Key="secure/a.bin")["Body"].read() == data2)

    big = os.urandom(6 << 20)
    up = h.create_multipart_upload(Bucket=B, Key="secure/deep/new/m.bin")["UploadId"]
    parts = []
    step = 5 << 20
    for i, off in enumerate(range(0, len(big), step), start=1):
        p = h.upload_part(Bucket=B, Key="secure/deep/new/m.bin", UploadId=up, PartNumber=i, Body=big[off:off + step])
        parts.append({"PartNumber": i, "ETag": p["ETag"]})
    h.complete_multipart_upload(Bucket=B, Key="secure/deep/new/m.bin", UploadId=up, MultipartUpload={"Parts": parts})
    got = h.get_object(Bucket=B, Key="secure/deep/new/m.bin")["Body"].read()
    stored = raw(f"/s3/{B}/secure/deep/new/m.bin")
    inh = xget("user.ofs.enc.policy", f"/s3/{B}/secure/deep/new")
    t.check("B4 multipart complete into a new nested encrypted prefix returns the plaintext",
            got == big and stored != big and big[:64] not in stored, inh[:160])

    plain = os.urandom(120_000)
    r = h.put_object(Bucket=B, Key="secure/open/p.bin", Body=plain)
    stored = raw(f"/s3/{B}/secure/open/p.bin")
    t.check("B5 opt-out directory under an encrypted directory stores plaintext",
            stored == plain and r.get("ServerSideEncryption") != "AES256"
            and h.get_object(Bucket=B, Key="secure/open/p.bin")["Body"].read() == plain,
            str(r.get("ServerSideEncryption")))

    child = xget("user.ofs.enc.policy", f"/s3/{B}/secure/open")
    t.check("B6 opt-out marker is present on the nested directory", "alg=NONE" in child, child[:160])

    root = os.urandom(50_000)
    h.put_object(Bucket=B, Key="root.bin", Body=root)
    t.check("B7 plaintext bucket root object is unchanged",
            raw(f"/s3/{B}/root.bin") == root and h.get_object(Bucket=B, Key="root.bin")["Body"].read() == root)

    listed = [o["Key"] for o in h.list_objects_v2(Bucket=B).get("Contents", [])]
    t.check("B8 listings do not expose hidden staging names",
            not any(".ofs-s3-" in k for k in listed), str(listed))
    leftovers = hidden_left(f"/s3/{B}/secure") + hidden_left(f"/s3/{B}/secure/deep/new") + hidden_left(f"/s3/{B}")
    leftovers = [n for n in leftovers if n != ".ofs-s3-multipart"]
    staged_files = []
    for d in (f"/s3/{B}/secure", f"/s3/{B}/secure/deep/new"):
        for n in hidden_left(d):
            staged_files += [n + "/" + x for x in names(f"{d}/{n}")]
    t.check("B9 no staged object left behind in destination staging directories",
            staged_files == [], str(staged_files))

    # CopyObject must be supported, and the copy must be stored under the
    # destination directory's policy, never with the source's encoding.
    def copy_code(dst, src):
        try:
            h.copy_object(Bucket=B, Key=dst, CopySource=f"{B}/{src}")
            return None
        except Exception as e:  # noqa: BLE001
            return getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)

    def get(key):
        try:
            return h.get_object(Bucket=B, Key=key)["Body"].read()
        except Exception:  # noqa: BLE001
            return None

    def is_cipher(path, plain):
        try:
            b = raw(path)
        except Exception:  # noqa: BLE001
            return False
        return b != plain and plain[:64] not in b

    def is_plain(path, plain):
        try:
            return raw(path) == plain
        except Exception:  # noqa: BLE001
            return False

    code = copy_code("secure/copied.bin", "root.bin")
    stored_hdr = xget("user.ofs.enc.hdr", f"/s3/{B}/secure/copied.bin")
    t.check("B10 CopyObject of a plaintext object into the encrypted prefix is supported",
            code is None, str(code))
    t.check("B11 that copy is stored encrypted under the destination KEK and reads back as the source",
            code is None and is_cipher(f"/s3/{B}/secure/copied.bin", root) and "kek=kek-a" in stored_hdr
            and get("secure/copied.bin") == root, stored_hdr[:160])

    code = copy_code("copied-out.bin", "secure/a.bin")
    t.check("B12 CopyObject of an encrypted object into the plaintext root is stored as plaintext and reads back",
            code is None and is_plain(f"/s3/{B}/copied-out.bin", data2) and get("copied-out.bin") == data2, str(code))

    code = copy_code("secure/deep/copied.bin", "secure/a.bin")
    t.check("B13 CopyObject between encrypted prefixes is re-encrypted for the destination and reads back",
            code is None and is_cipher(f"/s3/{B}/secure/deep/copied.bin", data2) and get("secure/deep/copied.bin") == data2,
            str(code))

    code = copy_code("secure/open/copied.bin", "secure/a.bin")
    t.check("B14 CopyObject of an encrypted object into the opt-out directory is stored as plaintext and reads back",
            code is None and is_plain(f"/s3/{B}/secure/open/copied.bin", data2) and get("secure/open/copied.bin") == data2,
            str(code))

    code = copy_code("secure/missing-copy.bin", "does-not-exist.bin")
    t.check("B15 CopyObject of a missing source fails with NoSuchKey", code in ("NoSuchKey", "404"), str(code))


    # Delegated sessions: a scoped copy follows the same boundary rules as
    # the same session's read of the source plus write of the destination.
    bnd = os.environ.get("BOUNDARY", "on")

    def delegated(scopes):
        return hz.s3(hz.assume(hz.make_jwt(kid="k2", extra={"act": {"sub": "agent:copier"}, "ofs_scope": scopes})))

    def dcopy(c, dst, src):
        try:
            c.copy_object(Bucket=B, Key=dst, CopySource=f"{B}/{src}")
            return None
        except Exception as e:  # noqa: BLE001
            return getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)

    def dput(c, key, data):
        try:
            c.put_object(Bucket=B, Key=key, Body=data)
            return None
        except Exception as e:  # noqa: BLE001
            return getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)

    def dget(c, key):
        try:
            c.get_object(Bucket=B, Key=key)["Body"].read()
            return None
        except Exception as e:  # noqa: BLE001
            return getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)

    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v",
        "OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=kek-b", f"{MNT}/s3/{B}/secure-b", check_rc=False)
    h.put_object(Bucket=B, Key="secure-b/", Body=b"")
    ofs("pvfs2-xattr", "-s", "-k", "user.ofs.enc.policy", "-v",
        "OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=kek-b", f"{MNT}/s3/{B}/secure-b")
    kb = os.urandom(90_000)
    h.put_object(Bucket=B, Key="secure-b/b.bin", Body=kb)

    full = delegated(["read:bnd-bucket/*", "write:bnd-bucket/*"])
    cases = [
        ("B16 delegated copy plaintext -> encrypted prefix", "secure/d-plain-enc.bin", "root.bin", root),
        ("B17 delegated copy encrypted -> plaintext root", "d-enc-plain.bin", "secure/a.bin", data2),
        ("B18 delegated copy encrypted -> same key domain", "secure/deep/d-enc-enc.bin", "secure/a.bin", data2),
        ("B19 delegated copy encrypted -> opt-out directory", "secure/open/d-enc-open.bin", "secure/a.bin", data2),
        ("B20 delegated copy encrypted kek-a -> encrypted kek-b (other key domain)", "secure-b/d-a-b.bin", "secure/a.bin", data2),
        ("B21 delegated copy encrypted kek-b -> encrypted kek-a (other key domain)", "secure/d-b-a.bin", "secure-b/b.bin", kb),
    ]
    for i, (name, dst, src, want) in enumerate(cases):
        # reference: the same identity reading the source and writing the destination itself
        rc_get = dget(full, src)
        rc_put = dput(full, f"ref/{i}.bin" if not dst.startswith("secure") else dst.rsplit("/", 1)[0] + f"/ref-{i}.bin", want)
        c = dcopy(full, dst, src)
        same = (c is None) == (rc_get is None and rc_put is None)
        content_ok = c is not None or get(dst) == want
        t.check(f"{name} matches read+write by that session (boundary {bnd})",
                same and content_ok, f"copy={c} get={rc_get} put={rc_put} content_ok={content_ok}")

    # stored form follows the destination policy, as for full credentials
    t.check(f"B22 delegated copy into the encrypted prefix is stored encrypted (boundary {bnd})",
            is_cipher(f"/s3/{B}/secure/d-plain-enc.bin", root), "")
    t.check(f"B23 delegated copy out to the plaintext root is stored as the destination policy says (boundary {bnd})",
            get("d-enc-plain.bin") == data2 and is_plain(f"/s3/{B}/d-enc-plain.bin", data2),
            "")

    narrow = delegated(["read:bnd-bucket/secure/*", "write:bnd-bucket/secure/deep/*"])
    c = dcopy(narrow, "d-narrow-out.bin", "secure/a.bin")
    t.check(f"B24 delegated copy of an encrypted object to the plaintext root without write there -> AccessDenied (boundary {bnd})",
            c == "AccessDenied" and get("d-narrow-out.bin") is None, str(c))
    c = dcopy(narrow, "secure/deep/d-narrow.bin", "root.bin")
    t.check(f"B25 delegated copy of a plaintext object into the encrypted prefix without read on the source -> AccessDenied (boundary {bnd})",
            c == "AccessDenied" and get("secure/deep/d-narrow.bin") is None, str(c))
    c = dcopy(narrow, "secure/deep/d-narrow-ok.bin", "secure/a.bin")
    t.check(f"B26 delegated copy inside the encrypted prefix with read+write in scope succeeds (boundary {bnd})",
            c is None and get("secure/deep/d-narrow-ok.bin") == data2, str(c))
    nowrite = delegated(["read:bnd-bucket/*"])
    c = dcopy(nowrite, "secure/open/d-ro.bin", "secure/a.bin")
    t.check(f"B27 delegated copy into the opt-out directory without write scope -> AccessDenied (boundary {bnd})",
            c == "AccessDenied" and get("secure/open/d-ro.bin") is None, str(c))


    # UploadPartCopy across encryption boundaries, full credentials and a
    # delegated session with read+write on the whole bucket.
    def upc_ranges(c, dst, src, data):
        try:
            up = c.create_multipart_upload(Bucket=B, Key=dst)["UploadId"]
            half = len(data) // 2
            parts = []
            for n, rng in ((1, f"bytes=0-{half - 1}"), (2, f"bytes={half}-{len(data) - 1}")):
                r = c.upload_part_copy(Bucket=B, Key=dst, UploadId=up, PartNumber=n, CopySource=f"{B}/{src}", CopySourceRange=rng)
                parts.append({"PartNumber": n, "ETag": r["CopyPartResult"]["ETag"]})
            c.complete_multipart_upload(Bucket=B, Key=dst, UploadId=up, MultipartUpload={"Parts": parts})
            return None
        except Exception as e:  # noqa: BLE001
            return getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)

    def rw_ref(c, src, refdst, want):
        try:
            d = c.get_object(Bucket=B, Key=src)["Body"].read()
        except Exception as e:  # noqa: BLE001
            return getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)
        return dput(c, refdst, d)

    bc = [
        ("B28", "full", h, "secure/upc-plain-enc.bin", "root.bin", root),
        ("B29", "full", h, "upc-enc-plain.bin", "secure/a.bin", data2),
        ("B30", "full", h, "secure-b/upc-a-b.bin", "secure/a.bin", data2),
        ("B31", "full", h, "secure/open/upc-enc-open.bin", "secure/a.bin", data2),
        ("B32", "delegated", full, "secure/d-upc-plain-enc.bin", "root.bin", root),
        ("B33", "delegated", full, "d-upc-enc-plain.bin", "secure/a.bin", data2),
        ("B34", "delegated", full, "secure-b/d-upc-a-b.bin", "secure/a.bin", data2),
        ("B35", "delegated", full, "secure/open/d-upc-enc-open.bin", "secure/a.bin", data2),
    ]
    for i, (tag, who, c, dst, src, want) in enumerate(bc):
        ref = dst.rsplit("/", 1)[0] + f"/upc-ref-{i}.bin" if "/" in dst else f"upc-ref-{i}.bin"
        rr = rw_ref(c, src, ref, want)
        cu = upc_ranges(c, dst, src, want)
        t.check(f"{tag} {who} UploadPartCopy {src} -> {dst} matches read+write by that session (boundary {bnd})",
                (cu is None) == (rr is None) and (cu is not None or get(dst) == want), f"upc={cu} readwrite={rr}")
    t.check(f"B36 UploadPartCopy into the encrypted prefix is stored encrypted (boundary {bnd})",
            is_cipher(f"/s3/{B}/secure/upc-plain-enc.bin", root) and is_cipher(f"/s3/{B}/secure/d-upc-plain-enc.bin", root), "")
    t.check(f"B37 UploadPartCopy out to the plaintext root is stored as plaintext (boundary {bnd})",
            is_plain(f"/s3/{B}/upc-enc-plain.bin", data2) and is_plain(f"/s3/{B}/d-upc-enc-plain.bin", data2), "")
    try:
        up = narrow.create_multipart_upload(Bucket=B, Key="secure/deep/d-upc-deny.bin")["UploadId"]
        narrow.upload_part_copy(Bucket=B, Key="secure/deep/d-upc-deny.bin", UploadId=up, PartNumber=1, CopySource=f"{B}/root.bin")
        c = None
    except Exception as e:  # noqa: BLE001
        c = getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)
    t.check(f"B38 delegated UploadPartCopy without read on the source -> AccessDenied (boundary {bnd})", c == "AccessDenied", str(c))
    try:
        up = nowrite.create_multipart_upload(Bucket=B, Key="secure/d-upc-ro.bin")["UploadId"]
        c = "created"
    except Exception as e:  # noqa: BLE001
        c = getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)
    if c != "created":
        try:
            nowrite.upload_part_copy(Bucket=B, Key="secure/d-upc-ro.bin", UploadId="0" * 32, PartNumber=1, CopySource=f"{B}/secure/a.bin")
            c = None
        except Exception as e:  # noqa: BLE001
            c = getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)
    t.check(f"B39 delegated UploadPartCopy without write on the destination -> AccessDenied (boundary {bnd})", c == "AccessDenied", str(c))

    npass = sum(1 for _, ok in t.results if ok)
    print(f"RESULT {npass}/{len(t.results)} passed (boundary {os.environ.get('BOUNDARY', 'on')})")
    return 0 if npass == len(t.results) else 1


if __name__ == "__main__":
    sys.exit(main())
