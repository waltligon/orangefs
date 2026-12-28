# ofs-s3-gw — OrangeFS S3/HTTP gateway (Phase 1 prototype)

S3 access to an OrangeFS file system with federated, short-lived credentials.
Bytes written through S3 are immediately visible as normal POSIX files
(`pvfs2-cp`, the kernel client), and POSIX files are readable through S3. Nothing is copied.

Status: **prototype**. It runs end to end against a live key-mode OrangeFS 2.10
server, but it is not production ready (see *Known limits*).

## Architecture

```
 S3 clients (boto3, aws-cli, PyTorch, rclone ...)          OIDF / TrustEdge issuer
        |  SigV4 (header, presigned, aws-chunked)                 | JWT (EdDSA / RS256)
        v                                                         v
 +--------------------------------------------------------------------------+
 | hyper/tokio  --  router: Action=... form POST "/" -> gateway STS          |
 |                  everything else -> s3s (pinned =0.17.0)                  |
 |  sts.rs   AssumeRoleWithWebIdentity -> stateless SigV4 session creds     |
 |           S3Auth (secret derivation) + S3Access (fail-closed, token bind) |
 |  s3impl.rs  S3 trait -> StorageBackend (streaming, checksums, ranges)     |
 |  backend.rs StorageBackend trait  +  PosixBackend (Phase 1)               |
 |  pool.rs    bounded blocking pool (semaphore + spawn_blocking)            |
 |  ffi.rs / csrc/ofs_ffi.c  thin C shim -> libpvfs2 (PVFS_sys_*)            |
 +--------------------------------------------------------------------------+
        | BMI (tcp/ib), per-user signed OrangeFS credentials
        v
   OrangeFS servers (key-based security)
```

* **Storage boundary.** `StorageBackend` (in `backend.rs`) is protocol-neutral. Phase 1
  ships `PosixBackend` (buckets are directories under a configured root, and keys are POSIX
  paths). The v3 object layer can plug in a `V3ObjectBackend` without
  touching the S3 front end.
* **Blocking isolation.** Every libpvfs2 call runs on a semaphore-bounded
  `spawn_blocking` pool (`orangefs.blocking_threads`), so tokio workers are never
  blocked in libpvfs2.
* **Streaming I/O.** `PutObject`/`UploadPart` stream into `PVFS_sys_io` in
  `io_chunk_bytes` pieces (default 4 MiB, with the buffer reused). `GetObject` (including
  `Range`) uses a reader task with one chunk of read-ahead and back-pressure.
  Whole objects are never buffered in memory.

## Security properties

| Property | How |
|---|---|
| Fail closed | An auth provider and an access checker are always installed. Unsigned, unknown-key, or wrong-signature requests and requests without a session token are rejected for every operation. |
| Federated identity, no static keys | The gateway hosts STS `AssumeRoleWithWebIdentity`. It verifies the JWT signature, `iss`, `aud`, `exp`, `nbf`, and `sub` against a configured issuer key, and rejects `alg=none` and untrusted keys. |
| Stateless sessions, multiple gateways | AccessKeyId = `OFS1` + base64url(uid, gid, expiry, subject hash, nonce, plus a truncated HMAC under the gateway master key). The secret and session token are HMACs of the AccessKeyId. Any gateway that holds the same master key verifies any session, so active-active redundancy needs no shared store. |
| Revocation | The revoked-subjects file is re-read when its mtime changes. It is checked at STS **and on every S3 request**, so live sessions die on their next request. This is the hook for an SSF/CAEP receiver. |
| Per-user OrangeFS identity, never root | Subjects map to configured uid/gid, and uid/gid 0 are refused in config, minting, verification, and the C shim. The gateway signs a per-user OrangeFS credential in-process with the host client key (crypto-agile envelope, no `pvfs2-gencred` fork/exec per request) and caches it until shortly before expiry. POSIX permissions are enforced by the servers. |
| No symlink escape | Paths are resolved one segment at a time with `PVFS_sys_ref_lookup(..., PVFS2_LOOKUP_LINK_NO_FOLLOW)` relative to the parent handle. Any symlink in a bucket or key path is refused (AccessDenied). Symlinks are never listed, and `..`, `.`, empty segments, and reserved `.ofs-s3-*` names are rejected. |
| No partial or metadata-less objects | Every PUT and multipart Complete writes to a staging file. `user.ofs.s3.*` xattrs (ETag, Content-Type, user metadata) are set **before** the atomic `PVFS_sys_rename` into place. |
| Integrity | Content-MD5, `x-amz-checksum-{crc32,crc32c,sha1,sha256,crc64nvme}` (header or trailer), and `aws-chunked` per-chunk signatures (verified by s3s) are checked. A mismatch aborts the staging file. |
| Private staging | `<bucket>/.ofs-s3-multipart/u<uid>/` is mode 0700 and owned by the identity, because OrangeFS has no sticky bit. Upload IDs are 128-bit random hex and validated, and one identity cannot touch another's uploads. |

## Supported operations

ListBuckets, CreateBucket, DeleteBucket, HeadBucket, PutObject (including directory
markers ending in `/` and `aws-chunked` streaming), GetObject (full, `Range`, suffix range),
HeadObject, DeleteObject (prunes empty prefix directories), ListObjectsV2
(UTF-8 byte order, `prefix`, `delimiter`, `start-after`, continuation tokens,
`EncodingType=url`), CreateMultipartUpload, UploadPart, CompleteMultipartUpload
(ETag = md5-of-part-md5s-N), AbortMultipartUpload, and STS AssumeRoleWithWebIdentity.

Listing walks directories depth-first and sorts directories as `name/`, so keys
stream out in global S3 byte order without collecting and sorting the whole bucket.

## Build

Needs Rust 1.96 or later (because of s3s 0.17) and an OrangeFS 2.10 install built with
`--enable-security-key` (the C shim uses the crypto-agile `PINT_sig_*` API).

```sh
cd s3-gateway
OFS_PREFIX=/opt/orangefs cargo build --release      # OFS_SRC defaults to ..
cargo test                                           # unit tests (no server needed)
```

`OFS_PREFIX` is the OrangeFS install prefix (`include/`, `lib/`). `OFS_SRC` is the
OrangeFS source tree (default: the parent directory). `OFS_NO_SECURITY=1` builds
against a libpvfs2 without key/cert security (unsigned credentials).

## Run

```sh
PVFS2TAB_FILE=/etc/pvfs2tab ./target/release/ofs-s3-gw --config gateway.toml
```

See `gateway.example.toml`. The master key, client key, and issuer key files are
deployment secrets. They never belong in the repository.

Client side (any AWS SDK):

```python
sts = boto3.client("sts", endpoint_url=GW, region_name="us-east-1")
c = sts.assume_role_with_web_identity(RoleArn="arn:aws:iam::000000000000:role/ofs",
        RoleSessionName="job", WebIdentityToken=jwt)["Credentials"]
s3 = boto3.client("s3", endpoint_url=GW, aws_access_key_id=c["AccessKeyId"],
        aws_secret_access_key=c["SecretAccessKey"], aws_session_token=c["SessionToken"])
```

## Tests

* `cargo test`: STS mint/verify/tamper, cross-gateway verification, JWT
  expiry/aud/iss/unmapped/root/alg=none, revocation, pool bounding, key
  validation, and listing order.
* `test/run-live.sh <ofs-prefix> [ofs-port] [gw-port]`: starts an isolated
  key-mode OrangeFS server, **two** gateways (port and port+1, sharing one master key),
  and runs `test/e2e_s3.py` (boto3 + cryptography). Everything lives under
  `/tmp/ofs-s3-<port>` and every process is stopped on exit. The suite covers fail-closed auth,
  STS (valid, expired, wrong aud/iss, untrusted key, unmapped, revoked, mid-session
  revocation, DurationSeconds), Put/Head/Get/Range/metadata, POSIX verification via
  `pvfs2-ls`/`pvfs2-cp`/`pvfs2-xattr` in both directions, a hand-signed
  `STREAMING-AWS4-HMAC-SHA256-PAYLOAD` upload plus a tampered-chunk rejection,
  checksums and Content-MD5, per-user permission enforcement, multipart (order and ETag
  validation, abort, transfer manager), ListObjectsV2 ordering and pagination, symlink
  escape attempts (directory, object, nested, bucket, multipart, delete), 32-client
  concurrency, and cross-gateway sessions, multipart, and revocation.

## Known limits (Phase 1)

* S3 over a POSIX namespace. A key cannot be both an object and a prefix (`a` and
  `a/b`). Empty directories appear as CommonPrefixes. Directory markers are
  not listed as keys.
* CompleteMultipartUpload assembles by a chunked copy through the gateway (2x write
  amplification). The v3 object layer replaces this with a manifest/link.
* Overwrite relies on `PVFS_sys_rename` replacing the target. If a server refuses,
  the fallback is a remove-then-rename (a short window with no object).
* Each directory is read fully (readdirplus) and sorted in memory. ListObjectsV2
  does not return ETags.
* Not implemented yet: CopyObject, DeleteObjects, ListObjects v1, ListParts,
  ListMultipartUploads, conditional writes (If-Match/If-None-Match), versioning,
  bucket policies/ACLs, POST policy uploads, cert-mode (per-user X.509) OrangeFS
  credentials, JWKS URL fetching and multiple issuers, master-key rotation (key id), and TLS
  (terminate TLS at a proxy or load balancer).
* `user.ofs.s3.*` xattrs follow OrangeFS 2.10 xattr permissions. No secrets are
  stored in them.
* Revocation is a polled local file, a stand-in for an SSF/CAEP push receiver.
* The gateway holds the host client key and can sign credentials for any mapped uid
  (non-root only). Treat it like `pvfs2-client-core`: a trusted host component.
* libpvfs2 is entered from up to `blocking_threads` threads at once (POSIX-locking
  build). This is stress-tested (32 clients), not formally audited.
