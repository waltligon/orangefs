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

## Hardening (TLS, live trust, delegation, encryption)

### Native TLS
Add `[tls] cert_file / key_file` (PEM chain + PKCS#8/PKCS#1/SEC1 key, mode 0600) and the
S3 + STS listener serves HTTPS with rustls (TLS 1.2/1.3, ALPN h2 + http/1.1, 10 s
handshake timeout). Without `[tls]` it serves plain HTTP for local/internal use.

### Live JWKS and signed revocation feed
* `[sts.jwks] url, ca_file, refresh_secs` fetches issuer keys (kid-matched, EdDSA / ES256 /
  RS256). `signed = true` + `signing_keys` accepts an OpenID Federation style signed JWKS
  (`typ jwk-set+jwt`, `iat` anti-replay). A JWKS containing private (`d`) or symmetric
  keys, malformed JSON or no usable key is rejected as a whole and the previous keys are kept.
  `jwt_public_key` (static) and `[sts.jwks]` can be combined; at least one is required.
* `[revocation] feed_url, issuer, trusted_keys, ca_file, poll_secs` polls the signed
  `/.well-known/revoked-subjects` feed (`typ trustedge-revoked-subjects+jwt`, the same
  verifier as ofs-revocation-sidecar: EdDSA / ES256 / RS256 only, no `alg=none`, `exp` +
  `iat` required, issuer pinned, older `iat` rejected as replay). Only a feed that fully
  verifies replaces the feed's revocation set; tampered, wrong-key, unsigned, expired or
  garbage responses are logged and the existing revocations stay in force.
  `require_initial = true` (default) refuses to start without a first valid feed.
  The local `revoked_subjects_file` still works and is merged with the feed.

### Delegated (agentic) sessions
A web identity token may carry RFC 8693 `act` (nested chains up to 4) and scopes in
`ofs_scope` (array) or `scope` (space-separated): `<verb>:<bucket>[/<key-or-prefix>[*]]`,
verbs `read` (GetObject/HeadObject), `write` (PutObject + multipart), `delete`
(DeleteObject), `list` (ListObjectsV2; the request prefix must fall inside the scope).
* CopyObject and UploadPartCopy read one object and write another. A restricted
  session may use them only when a `read` scope covers the source (bucket and key from
  `x-amz-copy-source`, decoded the same way the operation decodes it) and a `write`
  scope covers the destination (the request path). This includes copies across
  buckets. If either scope is missing, or the copy source is missing, malformed or an
  access point ARN, the request is denied with `AccessDenied`. A source or destination
  key with an empty, `.` or `..` segment is also denied, so `../` or encoded slashes
  (`%2F`, `%2E%2E`) cannot be used to step outside a prefix scope. Sessions without
  scopes are not restricted by these rules.
* A token with `act` but no scopes is refused. Account operations (ListBuckets,
  CreateBucket, DeleteBucket) and operations the policy layer does not know are denied
  for restricted sessions.
* The attenuated policy (sub, act chain, scopes) is sealed in the session token
  (`OFSTOK2.<policy>.<HMAC(akid, policy)>`) and a flag bit in the AccessKeyId makes the
  token mandatory, so every gateway sharing the master key enforces it statelessly.
* Every delegated request is logged with `sub` and `act` (allowed and denied). The
  subject **and every actor** are checked against the revocation set on every request:
  revoking the agent cuts off the agent without touching the human's sessions.
* Scopes only narrow access: the OrangeFS servers still enforce POSIX permissions for the
  human's mapped uid/gid.

### Encrypted objects (OFS-ENC-v1, shared with libpvfs2)
`[encryption] kek_file, kek_id, previous = [{kek_id, kek_file}], buckets,
allow_request_header, chunk_size, max_chunk_size` enables chunked AES-256-GCM objects.
`src/enc.rs` is a byte-for-byte port of libpvfs2's `src/common/security/pint-crypto-enc.{h,c}`
(the code behind `pvfs2-enc`), so an object written by either side is read by the other
with no copy or re-encryption (checked by known-answer vectors in `test/vectors/` and by
the live C <-> Rust suite H8):
* plaintext chunk size `cs`; chunk `i` is stored at `i * (cs + 16)` as
  `ciphertext || 16-byte tag` (an empty object has no chunks). Readers take `cs` from the
  object's header and accept any `cs` in 4080..16777200 (including the earlier 65536).
* **Stripe-aligned chunks.** New objects default to `cs = strip_size - 16`, so each
  on-disk chunk is exactly one OrangeFS stripe and never straddles two I/O servers: 65520
  for the 64 KiB default stripe, 262128 for 256 KiB, 1048560 for 1 MiB. The stripe comes
  from the nearest `user.pvfs2.dist_params` (`strip_size:<N>`) on the key's parent
  directories (default 65536). Stripes larger than `max_chunk_size` (on-disk cap, default
  1 MiB, allowed 4 KiB..16 MiB) are split into equal sub-chunks that divide the stripe
  (a 4 MiB stripe gives four 1 MiB chunks); the rule is `PINT_enc_stripe_to_chunk`'s.
  Raise the cap (4 or 16 MiB) for sequential HPC/AI streaming; lower it (64 KiB) for random
  I/O with small Range reads. A directory policy's `cs`, or `[encryption] chunk_size` for
  bucket/request encryption, overrides the derived value. Staged uploads and assembled
  multipart objects are created with the destination directory's strip size, and
  directories the gateway creates copy the parent's stripe hint.
* Key schedule: a fresh random 32-byte DEK per object (and per multipart part);
  `nk = HKDF-SHA256(ikm = DEK, salt = "OFS-ENC-v1", info = "nonce-key")`,
  `nonce_i = HMAC-SHA256(nk, "OFS-ENC-v1" || oid || u64le(i))[0..12]`,
  `aad_i = "OFS-ENC-v1" || oid || u64le(i) || u64le(plaintext_size) || u32le(cs) || u8(final)`,
  with `oid = u32le(fs_id) || u64le(handle) || u32le(0)` on 2.x (the real `(fs_id, handle)`
  from libpvfs2). Tamper, chunk swap/reorder, truncation, extension and ciphertext moved to
  another object all fail authentication.
* `user.ofs.enc.hdr` holds only the wrapped DEK, as canonical ASCII (NUL-terminated, as
  `pvfs2-enc` stores it; readers accept it with or without the NUL):
  `OFSENC1;alg=A256GCM;cs=<cs>;ps=<size>;kek=<kek_id>;wrap=A256GCM;wn=<b64 nonce>;wd=<b64 wrapped DEK+tag>`.
  The wrap is AES-256-GCM under the KEK with a random 12-byte nonce and
  `AAD = "OFS-ENC-HDR-v1" || oid || <header up to ";wn=">`, so every header field and the
  object id are authenticated. Only the canonical encoding is accepted. KEK ids are 1-64 of
  `A-Z a-z 0-9 - _ . : / @`; KEK files hold 32 raw bytes or 64 hex digits (mode 0600).
* Which objects are encrypted: (1) a **directory policy** — `user.ofs.enc.policy` =
  `OFSENCPOL1;v=1;alg=A256GCM;cs=<cs>;kek=<kek_id>` (canonical, as
  `pvfs2-enc policy set` writes it, with `cs` derived from the directory's stripe) on the
  bucket directory or any parent directory of the key (nearest ancestor wins; directories
  the gateway creates below it inherit the xattr); (2) buckets listed in `buckets`; (3) a
  request with `x-amz-server-side-encryption: AES256` when `allow_request_header`. Siblings
  without a policy stay plaintext. A policy naming a KEK the gateway does not hold, or a
  policy that `PINT_enc_policy_decode` would reject (for example `cs=auto` or no `cs`),
  fails closed (AccessDenied, nothing written), including on gateways without `[encryption]`.
* The plaintext size is bound into every chunk and the header, so an encrypted PutObject /
  UploadPart needs it up front (`Content-Length`, or the decoded length of an
  `aws-chunked` body); without it the request fails with `MissingContentLength`, and a body
  longer or shorter than declared is rejected. CompleteMultipartUpload opens each part and
  re-seals the assembled object under a new DEK bound to its final object id and total size.
  GetObject reads and opens only the chunks overlapping a `Range`. HeadObject/ListObjectsV2
  report plaintext sizes, ETags are plaintext MD5s, and `ServerSideEncryption: AES256` is
  returned. Plaintext objects (including files written through POSIX) are served unchanged.
  A gateway without the right KEK refuses to serve ciphertext (AccessDenied).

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

* `cargo test`: OFS-ENC-v1 known-answer vectors written by libpvfs2's `pint-crypto-enc.c`
  (`test/vectors/ofs-enc-v1-c.txt`: header parse, DEK unwrap, nonces, chunk AAD and
  re-sealing to identical bytes), canonical header/policy encodings, round trips/ranges/
  tamper/binding/rotation at cs 4080, 65520, 65536, 262128 and 1048560, the stripe-to-chunk rule (caps of 4 KiB..16 MiB, sub-chunking,
  non-power-of-two stripes), `dist_params` parsing, chunk-size resolution, directory policy
  parsing, scope parsing and the agent sandbox, sealed delegated sessions and agent
  revocation, fail-closed feed and JWKS handling, STS mint/verify/tamper, cross-gateway verification, JWT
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
* The same script then starts a **third, hardened gateway** (port+2: native TLS, live
  JWKS, signed revocation feed, encryption with two KEKs) and `test/mock-trust.py`
  (HTTPS on ofs-port+20, test CA, JWKS + signed feed with a control API), and runs
  `test/e2e_hardening.py`: boto3 over HTTPS with `verify=ca.pem` (and refusal without
  it), JWKS rotation and removal, private/garbage/empty JWKS rejected with keys kept,
  untrusted key / unknown kid / `alg=none`, the agent sandbox (allowed GET/HEAD inputs,
  PUT + multipart outputs/run-42; AccessDenied for PUT inputs, GET other, DELETE outputs,
  sibling prefix, whole-bucket LIST, account ops, other buckets), the sealed policy
  enforced by a second gateway, tampered policy tokens, nested act chains, `(sub, act)`
  logging, feed revocation of an agent while the human keeps working, tampered /
  wrong-key / unsigned / expired / garbage feeds rejected with revocations kept, encrypted
  objects of 0 B to 2 MiB (raw `pvfs2-cp` bytes are ciphertext of exactly the chunked size;
  full, mid-chunk, boundary, multi-chunk and suffix Range GETs return exact plaintext),
  encrypted multipart, per-request SSE, plaintext POSIX files beside encrypted ones, and
  `user.ofs.enc.policy` boundaries (policy prefix + inherited subdirectories encrypted
  under the directory's KEK, sibling prefix and bucket root plaintext, unknown-KEK policy
  and KEK-less gateways fail closed), and stripe-aligned chunks (default cs=65520 with
  64 KiB on-disk chunks; a `strip_size:262144` directory and a `cs=262128` policy give
  256 KiB on-disk chunks for PUT and multipart, with the file's real stripe checked by
  `pvfs2-viewdist`; `pvfs2-enc policy set` policies on 256 KiB / 1 MiB / 4 MiB stripes; a
  4 MiB stripe capped to 1 MiB chunks; per-request SSE following the stripe; legacy
  cs=65536 objects still readable), and **C <-> Rust interop** with libpvfs2's `pvfs2-enc`
  (must be in `<ofs-prefix>/bin`): `pvfs2-enc put` objects (cs 65520, 262128, 65536, under a
  C-set policy, 0 B / 1 B / exact-chunk sizes) read through the gateway (full SHA-256 and
  start, mid-chunk, cross-chunk, multi-chunk and suffix Ranges); gateway PUT and multipart
  objects (64 KiB and 256 KiB stripe policies, per-request SSE, empty) read by `pvfs2-enc
  get` (full and `--offset/--length`) and `pvfs2-enc info`; headers with and without the
  trailing NUL; and tampered ciphertext, tampered headers, wrong KEKs, swapped headers
  (wrong object id) and non-canonical policies failing closed on both sides.
  `SKIP_BASE=1` runs only the hardening suite.

## Known limits (Phase 1)

* CopyObject and UploadPartCopy are implemented. Both read the source plaintext
  (decrypting an encrypted source) and write it through the same paths as PutObject
  and UploadPart, so the destination is stored under its own encryption policy, and
  the server's encryption-boundary rules apply as they do to a read followed by a
  write. UploadPartCopy accepts `x-amz-copy-source-range` in the form
  `bytes=first-last`: a malformed or inverted range is `InvalidArgument`, a range
  outside the source is `InvalidRange`. Copied parts follow the same part rules as
  UploadPart (part numbers 1..10000; no minimum part size is enforced). CopyObject
  ignores `x-amz-copy-source-range` and copies the whole source. For scoped delegated
  sessions see "Delegated (agentic) sessions" above.
* S3 over a POSIX namespace. A key cannot be both an object and a prefix (`a` and
  `a/b`). Empty directories appear as CommonPrefixes. Directory markers are
  not listed as keys.
* CompleteMultipartUpload assembles by a chunked copy through the gateway (2x write
  amplification). The v3 object layer replaces this with a manifest/link.
* Overwrite relies on `PVFS_sys_rename` replacing the target. If a server refuses,
  the fallback is a remove-then-rename (a short window with no object).
* Each directory is read fully (readdirplus) and sorted in memory. ListObjectsV2
  does not return ETags.
* Not implemented yet: DeleteObjects, ListObjects v1, ListParts,
  ListMultipartUploads, conditional writes (If-Match/If-None-Match), versioning,
  bucket policies/ACLs, POST policy uploads, cert-mode (per-user X.509) OrangeFS
  credentials, multiple issuers, and master-key rotation (key id).
* `user.ofs.s3.*` xattrs follow OrangeFS 2.10 xattr permissions. No secrets are
  stored in them.
* Revocation is polled (file and/or signed feed, default 30 s); there is no SSF/CAEP push
  receiver in the gateway yet (ofs-revocation-sidecar has one). There is no "feed too old"
  fail-closed mode yet: if the feed stops updating, the last verified set stays in force.
* Encrypted objects: deterministic nonces are safe only because every object/part gets a
  fresh DEK and S3 objects are never rewritten in place; `pvfs2-enc put` over an existing
  file also re-keys it (the shared format's rule). Encryption/decryption runs on the async workers (AES-NI; no separate pool).
  Directory policies are honoured by the gateway (nearest ancestor) and inherited by
  directories it creates; `pvfs2-enc put` looks only at the immediate parent directory, so a
  subdirectory made by plain `mkdir` (not `pvfs2-enc mkdir` or the gateway) has no policy for
  C clients. Plain POSIX writes into a policy directory are not encrypted. KEKs are
  files (no KMS/HSM integration yet); rotation is by adding `previous` KEKs.
* The JWKS/feed fetchers do not follow redirects and use a 10 s timeout; no proxy support.
* The gateway holds the host client key and can sign credentials for any mapped uid
  (non-root only). Treat it like `pvfs2-client-core`: a trusted host component.
* libpvfs2 is entered from up to `blocking_threads` threads at once (POSIX-locking
  build). This is stress-tested (32 clients), not formally audited.
