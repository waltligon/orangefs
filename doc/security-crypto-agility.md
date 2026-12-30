# Crypto agility for OrangeFS credentials and capabilities

This note describes the signature envelope, key ring and algorithm policy
used by key-based and certificate-based security, how to configure them,
and how to roll them out.  Code: `src/common/security/pint-crypto-agile.c`,
`pint-keyring.c`, `pint-security-policy.c`, `pint-key-transport.c`.

## What changed

* All signing and verification uses the OpenSSL 3 `EVP_DigestSignInit_ex` /
  `EVP_DigestVerifyInit_ex` APIs.  The `RSA_*` low-level API, `EVP_sha1()`
  signing, RSA PKCS#1 v1.5 key transport and 1024-bit user keys are gone.
  Key and certificate builds compile without OpenSSL deprecation warnings,
  and the security sources also compile with `OPENSSL_NO_DEPRECATED`.
* Signatures are a self-describing envelope carried in the existing
  `signature` / `sig_size` fields of `PVFS_credential` and
  `PVFS_capability`.  The wire encoding of those structures and
  `PVFS2_PROTO_VERSION` do not change.
* Servers keep a kid-indexed key ring built from the KeyStore, so several
  keys per issuer can be trusted at once (rotation) and keys can be revoked
  by key id.
* An explicit algorithm policy decides what is accepted.  SHA-1 signatures
  are rejected unless legacy compatibility is turned on.
* Certificate mode no longer requires every server to hold the CA private
  key (see below).

## Security modes

Configure picks one of three modes:

| switch | mode | meaning |
|---|---|---|
| `--enable-security=none` (default; also `--disable-security`) | none | no signed credentials or capabilities |
| `--enable-security=key` | key | credentials signed with client keys, capabilities with server keys; public keys in the TrustStore |
| `--enable-security=pki` | pki | certificate mode: X.509 user certificates checked against the CA certificate (TrustStore) |

`--enable-security=cert` is a deprecated alias for `pki` (configure prints a
warning).  The older `--enable-security-key` and `--enable-security-cert`
switches still work and mean `key` and `pki`.  Combining a mode with an
older switch for a different mode, or `--enable-security` without a mode,
is a configure error.  The chosen mode is recorded as `PVFS2_SECURITY_MODE`
in `pvfs2-config.h`.  The mode is still fixed at build time; the
cache switches (`--disable-capcache`, `--disable-credcache`,
`--disable-certcache`) are unchanged.

## Unified trust settings

A secured server needs three settings in `<Security>`:

| setting | meaning | older names (still accepted) |
|---|---|---|
| `ServerKey` | this server's private key (PEM) | `ServerKey` |
| `TrustStore` | key mode: the file of `S:`/`C:` public keys; pki mode: the CA certificate file | `KeyStore` (key mode), `CAFile` (pki mode) |
| `CryptoProfile` | `modern` (default), `strict` or `compat` | `AllowedAlgorithms`, `LegacyCryptoCompat` |

Existing configurations keep working unchanged.  Giving `TrustStore` and
the older name with *different* paths is a configuration error; the same
path is fine.  In pki mode `KeyStore` keeps its separate meaning (the
per-server capability keys, see below), so `TrustStore` there sets only
the CA certificates.  In pki mode the file may hold one or more PEM CA
certificates (a bundle, e.g. the current and the next CA during a CA
rotation); every certificate must be a CA certificate and the whole file
must parse, otherwise the server does not start (and a reload is refused).

`CryptoProfile` presets:

| profile | accepted algorithms | legacy RSA/SHA-1 |
|---|---|---|
| `modern` | Ed25519, ECDSA P-256/P-384, RSA-PSS SHA-256/384 (RSA >= 2048 bits) | no |
| `strict` | Ed25519, ECDSA P-384 | no |
| `compat` | as modern | yes (rolling upgrades only; each use is logged) |

`AllowedAlgorithms` and `LegacyCryptoCompat`, when present, override the
profile: the profile is applied first, then `LegacyCryptoCompat`, then
`AllowedAlgorithms` (naming `legacy-rsa-sha1` there still turns legacy
acceptance on).  `strict` combined with an explicit legacy setting is
logged, and the explicit setting wins.  The server refuses to start if
its own ServerKey cannot sign under the resulting policy.

Example:

    <Security>
        ServerKey /etc/orangefs/server.pem
        TrustStore /etc/orangefs/truststore
        CryptoProfile modern
    </Security>

## Live reload (SIGHUP)

`kill -HUP <server pid>` re-reads the configuration and, in key and pki
mode, replaces the security trust state without a restart:

* the TrustStore (key mode) or per-server KeyStore (pki mode) is loaded
  into a new key ring;
* in pki mode the CA bundle (`TrustStore` / `CAFile`) is re-read into a new
  X.509 trust store (see "pki mode: CA certificate reload" below);
* `RevokedKeyIDs`, `AdminIssuers`, `CryptoProfile`, `AllowedAlgorithms`
  and `LegacyCryptoCompat` take their new values;
* the `RevokedKeyIDsFile` is re-read (see "Revocation file" below).

The signal handler only sets a flag; the reload runs on the server main
loop.  The new key ring is built and checked completely before it is
swapped in under a lock.  Key rings are reference counted, so a
verification that started against the old ring finishes against it and the
old ring is freed when its last reference is dropped.

After the swap, cached credentials and capabilities are purged
(`PINT_credcache_purge_by_kid` / `PINT_capcache_purge_by_kid`) for every
kid that is newly revoked and for every kid that the old ring trusted and
the new one does not.  Cache hits also re-check revocation, so a revoked
key is rejected on its next request either way.

A reload is fail-safe.  It is refused, and the previous trust store,
revocation list and policy stay active, when:

* the TrustStore cannot be read or parsed, or has no keys;
* it has no usable key for this server's own `S:` alias;
* `RevokedKeyIDs` is malformed or lists this server's own key;
* `RevokedKeyIDsFile` is set and the file is missing, unreadable, not a
  regular file, larger than 4 MiB, holds a malformed key id, or lists this
  server's own key;
* `CryptoProfile` is unknown, or the new policy would reject this
  server's own signing algorithm.

A missing or revoked key for *another* server is logged but does not stop
the reload, so a compromised server key can be revoked live.  Each reload
logs one summary line, for example:

    Security: reload OK: TrustStore /etc/orangefs/truststore, CryptoProfile modern:
    3 keys, 1 revoked kids (1 new), 0 keys no longer trusted; purged 2 cached
    entries for 1 kids (generation 2)

or `Security: reload FAILED (...); keeping the previous trust store ...`.

These still need a restart: `ServerKey` and `SigningAlgorithm`,
`CAKeyFile`, `LDAP` settings, and adding or removing the per-server KeyStore
in pki mode.  SIGHUP also still reopens the log file and reloads the
settings it reloaded before (event logging, TurnOffTimeouts, root squash,
read-only and trusted-network settings).

## Envelope (version 1)

| offset | size | field |
|---|---|---|
| 0 | 3 | magic `OFS` |
| 3 | 1 | version (1) |
| 4 | 1 | alg_id |
| 5 | 1 | kid_len (16) |
| 6 | 16 | kid: first 16 bytes of SHA-256 over the DER SubjectPublicKeyInfo |
| 22 | 2 | sig_len, big endian |
| 24 | n | signature |

The signed bytes are `"OrangeFS-signature-v1\0"`, a context byte
(1 = credential, 2 = capability), the header (offset 0 to 21) and then a
canonical payload.  alg_id, kid and the object type are therefore all
covered by the signature.

The canonical payload is independent of host byte order, structure
padding and `time_t` width.  All integers are little endian, every string
is a 4-byte length followed by its bytes (no terminator), and each object
starts with its own length-prefixed label:

| object | canonical payload |
|---|---|
| credential | `lp("OFS-CRED-v1")`, u32 userid, u32 num_groups, num_groups x u32 gid, `lp(issuer)`, u64 timeout |
| capability | `lp("OFS-CAP-v1")`, `lp(issuer)`, u32 fsid, u64 timeout, u32 op_mask, u32 num_handles, num_handles x u64 handle |

`lp(x)` is u32 length then the bytes of x.  The builder is
`PINT_sig_cred_payload()` / `PINT_sig_cap_payload()` in
`pint-crypto-agile.c`; the Linux tools and the Windows client service use
the same function, so they stay wire compatible.  Only the legacy
(alg 0x7f, `LegacyCryptoCompat`) format still signs the raw in-memory
field layout of earlier releases.

| alg_id | name | signature size | fits 512-byte limit |
|---|---|---|---|
| 0x01 | ed25519 | 64 | yes |
| 0x02 | ecdsa-p256-sha256 | <= 72 | yes |
| 0x03 | ecdsa-p384-sha384 | <= 104 | yes |
| 0x04 | rsa-pss-sha256 | modulus | RSA <= 3072 bits |
| 0x05 | rsa-pss-sha384 | modulus | RSA <= 3072 bits |
| 0x06 | ed448 | 114 | yes |
| 0x10-0x12 | ml-dsa-44/65/87 | 2420-4627 | no, needs the v3 limit |
| 0x7f | legacy-rsa-sha1 | modulus | bare, no envelope |

Envelope overhead is 24 bytes.  `PVFS_SYS_LIMIT_SIGNATURE` stays 512 on
2.x; the 16-bit sig_len already carries ML-DSA once the limit is raised.

A signature that does not begin with the magic is the pre-agility format
(RSA PKCS#1 v1.5 over SHA-1 of the bare payload).

## Key ids

```
openssl pkey -in key.pem -pubout -outform DER | openssl dgst -sha256 -binary | head -c16 | od -An -tx1 | tr -d ' \n'
```

## Server configuration (`<Security>` section, all optional)

| option | default | meaning |
|---|---|---|
| `SigningAlgorithm` | `auto` | algorithm this server signs with; auto picks from the ServerKey type (Ed25519, ECDSA P-256/P-384, RSA-PSS SHA-256 for RSA >= 2048) |
| `AllowedAlgorithms` | `ed25519,ecdsa-p256-sha256,ecdsa-p384-sha384,rsa-pss-sha256,rsa-pss-sha384` | algorithms accepted on verify |
| `LegacyCryptoCompat` | `no` | accept (and allow signing with) legacy RSA/SHA-1, accept PKCS#1 v1.5 key transport and non-PKCS#8 private keys from old clients (each use is logged) |
| `RevokedKeyIDs` | none | comma separated hex key ids that are always rejected |
| `RevokedKeyIDsFile` | none | file of hex key ids that are always rejected, merged with `RevokedKeyIDs` (see "Revocation file") |
| `MaxCredentialTimeoutSecs` | `3600` | longest remaining lifetime a server accepts on a presented credential, plus 300 s of clock skew; never below `CredentialTimeoutSecs`; 5 to 315360000 |
| `CAKeyFile` | none | certificate mode: CA private key used to issue user certificates |
| `AdminIssuers` | local server issuers | comma or space separated issuers allowed to act as administrator (see below) |
| `TrustStore` | none | unified name for `KeyStore` (key mode) / `CAFile` (pki mode), see above |
| `CryptoProfile` | `modern` | `modern`, `strict` or `compat` preset for `AllowedAlgorithms` / `LegacyCryptoCompat` |

All of these except `SigningAlgorithm`, `CAKeyFile` and
`MaxCredentialTimeoutSecs` are re-read on SIGHUP (see "Live reload").

The server refuses to start if its ServerKey cannot sign with an allowed
algorithm, if the signature would exceed the protocol limit (for example
RSA-4096), or if the ServerKey is itself revoked.

## Issuer roles and capability lifetime

Every key ring entry is bound to one name and a role taken from the
KeyStore prefix it was listed under: `S:` (server), `C:` (client) or no
prefix.  A converged host may list the same key as both `S:host` and
`C:host` and holds both roles.  A signature only verifies for an issuer
whose name and role match the entry, so a key listed only as `C:...`
can never sign a capability or an `S:` credential.

Servers accept a capability only if

* its issuer starts with `S:` and the signing key has the server role;
* it has not expired; and
* it expires no later than now + `CapabilityTimeoutSecs` + 300 s of clock
  skew (both time checks are skipped only when timeouts are turned off).

### Credential lifetime ceiling

Clients sign their own credentials and choose their timeout
(`pvfs2-gencred -t`, `PVFS_util_gen_credential`, the client core's
credential timeout).  Unless timeouts are turned off, a server accepts a
credential only if it has not expired and

    timeout <= now + max(MaxCredentialTimeoutSecs, CredentialTimeoutSecs) + 300

`MaxCredentialTimeoutSecs` defaults to 3600 s, the default client
credential timeout, so a client can no longer mint a credential that is
valid for days or years (for example `-t 315360000`).  Credentials that are
too long-lived are refused like expired ones (the request fails with
"Operation not permitted") and the server logs, at most once a second:

    Security: credential from C:host (uid 1000) rejected: remaining lifetime
    315360000 s exceeds MaxCredentialTimeoutSecs 3600 + 300 s clock skew

Sites that run clients with a longer credential timeout must raise
`MaxCredentialTimeoutSecs` to match (restart needed).

### Server-issued credentials

Credentials with an `S:` issuer (root squash, server-to-server work) are
accepted only from servers in the local file system configuration, and in
certificate mode they are verified against server keys, never against a
user certificate.  A NULL or empty issuer is rejected everywhere.

The server's precreate pool refiller no longer uses a long-lived
capability; it re-signs when less than half of the capability timeout is
left.

## Administrators and root squash

`AdminIssuers` limits who receives the administrator capability bit
(`setparam`, `set-mode`, `drop-caches` and other management requests).
Entries are matched exactly; a trailing `*` matches a prefix and a lone
`*` matches any issuer.

* Key mode: a user credential's issuer (`C:host`) is matched.  Without the
  option, any client issuer in the KeyStore may act as administrator
  (the previous behaviour).
* Certificate mode: the user certificate's subject DN, as printed by
  `X509_NAME_oneline` (for example `/C=US/O=Example/CN=admin`), is
  matched, because the issuer string inside a certificate-mode credential
  is not authenticated.  Without the option, root on any client is
  administrator, as before.
* `S:` credentials from local servers are administrators unless the list
  exists and does not name them.

uid 0 from an issuer that is not an administrator never gets the
administrator bit and is squashed to uid/gid 65534 when the credential is
mapped, in both key and certificate mode.  Squash events are logged
(rate limited).

### pki mode: CA certificate reload

On SIGHUP a pki-mode server parses the CA bundle named by `TrustStore` (or
`CAFile`) into a new X.509 store before anything changes.  The reload is
refused, with the previous CA store, key ring and policy kept active, when
the file is missing or unreadable, empty, holds no PEM certificate, has a
corrupt or truncated PEM block anywhere, or contains a certificate that is
not a CA.  Two more checks protect the server's own keys:

* without a per-server KeyStore, servers sign capabilities with the CA
  key, so the new bundle must still contain that CA (changing it needs a
  KeyStore or a restart);
* with `CAKeyFile`, the new bundle must contain the CA that key belongs to.

The live store is reference counted: certificate verification takes a
reference, so a verify that started against the old store finishes against
it, and the old store is freed with its last reference.  If the set of CA
certificates changed (compared order-insensitively), the certificate cache
and the credential cache are purged completely, because a cache hit skips
certificate verification; a user certificate from a removed CA is then
rejected on its very next request.  The CA certificate is re-cached as the
root mapping used at file system creation.  Each reload logs, before the
usual summary line, for example:

    Security: reload: CA TrustStore /etc/orangefs/ca.pem: 1 CA certificate, changed;
    purged 21 cached certificates/credentials

An unchanged bundle ("unchanged; purged 0") purges nothing.  Capabilities
are signed by the servers, not by users, so they are not purged on a CA
change; a capability already issued to a user of a removed CA stays valid
until it expires (at most `CapabilityTimeoutSecs` plus 300 s), but that
user cannot obtain a new one.

A zero-downtime CA rotation is therefore: add the new CA to the bundle and
SIGHUP every server, re-issue user certificates from the new CA, then drop
the old CA from the bundle and SIGHUP again.

## Revocation and the security caches

Credential and capability cache entries remember the kid of the signature
they were verified with.  Every cache hit re-checks the kid against
`RevokedKeyIDs`, so a revoked kid takes effect on the next request instead
of when the entry ages out, and all entries for a kid can be dropped at
once (`PINT_credcache_purge_by_kid` / `PINT_capcache_purge_by_kid`).
A SIGHUP reload that adds a kid to `RevokedKeyIDs` (or drops a key from the
TrustStore) calls both purges for that kid right away.  These purges are
also the hook a future push-based revocation feed would call.

### Revocation file

`RevokedKeyIDsFile <path>` keeps revocations out of fs.conf.  Servers
serve fs.conf to clients and clients check that every server serves the
same bytes, so editing `RevokedKeyIDs` on one server, or restarting one
server after its fs.conf changed, makes clients fail with "FS config file
integrity checks failed".  With a revocation file fs.conf never changes
when a key is revoked; only the file does (distribute it to every server,
for example from a ConfigMap, Secret or the revocation sidecar, and send
SIGHUP).

Format: plain text; hex key ids (32 hex digits, lowercase as printed by the
tools) separated by new lines, commas or white space; `#` starts a comment
that runs to the end of the line; blank lines and surrounding white space
are ignored.  An empty or comment-only file revokes nothing:

    # revoked client keys
    0f1e2d3c4b5a69788796a5b4c3d2e1f0   # lost laptop
    00112233445566778899aabbccddeeff, 8899aabbccddeeff0011223344556677

The file is read at start-up and on every SIGHUP and merged with
`RevokedKeyIDs`.  At start-up a missing, unreadable or malformed file
stops the server.  On SIGHUP it fails the reload and the previous trust
store and revocation set stay active, so a truncated or half-written file
never un-revokes a key (write it to a temporary name and rename it into
place).  Newly revoked kids are purged from the credential and capability
caches immediately.  The log shows one line per load:

    Security: RevokedKeyIDsFile /etc/orangefs/revoked-kids: 1 revoked key id

## Admin tool exit status

`pvfs2-ls` and `pvfs2-stat` exit 1 when any lookup, getattr or readdir
fails, including permission errors ("Operation not permitted") from an
untrusted, revoked or expired credential, and 0 only when everything listed
could be read.  `pvfs2-ls -l` also reports entries whose attributes could
not be read.

`pvfs2-set-mode`, `pvfs2-set-debugmask`, `pvfs2-set-turn-off-timeouts` and
`pvfs2-drop-caches` print the server that refused a change and exit
non-zero when any server denies it (for example, an unprivileged user or
a non-administrator issuer).

## Clients

`pvfs2-gencred` signs with the algorithm matching the client key (key
mode) or the user key (certificate mode).  `-a <alg>` or the
`PVFS2_SIGNING_ALG` environment variable selects one explicitly, e.g.
`legacy-rsa-sha1` to talk to servers that predate the envelope.

### Windows client

The Windows client service (`src/client/windows/client-service`) signs
credentials with the same envelope, through `pint-crypto-agile` built into
the `security` library project.  The algorithm comes from the
`signing-alg` configuration option, else `PVFS2_SIGNING_ALG`, else the key
type (Ed25519, ECDSA P-256/P-384, RSA-PSS for RSA keys of 2048 bits or
more).  `legacy-rsa-sha1` is used only when named explicitly.

Key and certificate security modes are currently disabled in the Windows
client configuration (the `security-mode`, `key-file`, `signing-alg` and
related keywords sit in a disabled block in `config.c`), so it runs in
default mode with unsigned credentials, which default-mode servers accept.
Re-enabling those keywords is enough to sign with the envelope.

Building needs OpenSSL 1.1.1 or later (3.x recommended).  All Visual Studio
2022 configurations of `client-service` link `libcrypto_static.lib`,
`libssl_static.lib` and `crypt32.lib`; static linking also avoids passing
C runtime `FILE` pointers across a DLL boundary.

## In-process credential signing (key mode)

Before this change every fresh client credential cost a fork() and exec()
of pvfs2-gencred (about 3.5-5 ms on a workstation).  In key mode libpvfs2
now signs the credential itself when the calling process can read the
client key:

* The key file is $PVFS2KEY_FILE or the default client key path.  The
  parsed key is cached and reloaded automatically when the file's path,
  inode, size or mtime changes, so an in-place key rotation needs no
  client restart.
* The credential is built exactly as pvfs2-gencred builds it: same
  issuer ("C:<hostname>"), same group list (getgrouplist with the primary
  group first), same timeout, same PVFS2_SIGNING_ALG choice and the same
  canonical OFS-CRED-v1 signed payload.  With a deterministic algorithm
  (Ed25519) the in-process credential is byte-for-byte identical to the
  one pvfs2-gencred returns for the same second (checked by
  test/security-regress/inproc-sign-smoke.sh, also after an in-place key
  rotation inside one process).
* It runs only when pvfs2-gencred would sign without consulting the
  service-user file: a process signing for its own uid/gid, or a
  root:root process.  Everything else executes pvfs2-gencred unchanged:
  an unreadable key (for example a root-owned key used through a setuid
  pvfs2-gencred), a setuid/setgid caller, another user's credential, an
  unknown user, an unresolvable group list, an unknown
  PVFS2_SIGNING_ALG, or PVFS2_FORCE_GENCRED_EXEC=1.
* PVFS2_DEBUGMASK=security logs which path was used.

Measured on a workstation against a live key-mode server (1000 iterations,
mean; p99 in parentheses):

| client key | gen_credential: gencred exec | in-process | fresh credential + lookup/getattr: exec | in-process |
|---|---|---|---|---|
| Ed25519 | 3.61 ms (3.98) | 0.19 ms (0.25) | 4.22 ms (5.05) | 0.36 ms (0.63) |
| ECDSA P-256 | 4.03 ms (5.42) | 0.19 ms (0.26) | 4.82 ms (5.95) | 0.46 ms (0.76) |
| RSA-PSS 2048 | 4.75 ms (5.24) | 0.63 ms (0.93) | 5.47 ms (5.93) | 0.95 ms (1.40) |

Certificate (pki) mode keeps using pvfs2-gencred.

## Client-side encrypted objects (optional, OFS-ENC-v1)

Files can be encrypted on the client before they are written, so the
servers only ever store ciphertext.  The module is
src/common/security/pint-crypto-enc.{h,c} (OpenSSL EVP only, built into
libpvfs2 in every security mode and compiled with MSVC for Windows); the
user tool is pvfs2-enc.

Format:

* Plaintext is cut into chunks of cs bytes (default 65520).  Chunk i is
  stored at offset i * (cs + 16) as [AES-256-GCM ciphertext | 16-byte
  tag], so random access is O(1) and a byte-range read decrypts only the
  chunks it touches.  cs is chosen so that cs + 16 equals the stripe unit
  (see "Chunk size and stripe alignment") and is recorded in the header,
  so readers never need to know how it was chosen.
* Each object has its own random 32-byte DEK, generated fresh on every
  write of the object.  The per-chunk 12-byte nonce is derived, never
  stored: HMAC-SHA256(HKDF(DEK), "OFS-ENC-v1" || object id || chunk index).
  Because the DEK is new on every write, a (key, nonce) pair is never
  reused.
* The per-chunk AAD binds "OFS-ENC-v1", the 16-byte object id, the chunk
  index, the plaintext size, the chunk size and a final-chunk flag, so a flipped bit, a
  swapped or reordered chunk, a truncated object, or ciphertext copied onto
  another object all fail authentication.  The 16-byte object id is
  u32 fs_id || u64 handle || u32 0 on 2.x and the 16-byte metafile OID on
  v3.
* The DEK is wrapped with a KEK (AES-256-GCM, random nonce, AAD covering
  the object id and every header field) and kept in the xattr
  user.ofs.enc.hdr, a short ASCII string well under the 8192-byte xattr
  limit:
  OFSENC1;alg=A256GCM;cs=65520;ps=<size>;kek=<kek_id>;wrap=A256GCM;wn=..;wd=..
  It never holds a plaintext key.  The header is written after the data,
  and a rewrite removes the old header first.
* v1 objects are written whole.  Changing an object rewrites it under a new
  DEK; in-place partial updates are not supported in v1.  Because the
  ciphertext is bound to the object id, a plain byte copy of an encrypted
  file to a new object is unreadable; copies must decrypt and re-encrypt.
  The macOS loopback bridge follows the same rewrite rule for write,
  append and truncate.
* The macOS bridge renames an object only when the source and destination
  directories have the same effective policy (both none, or the same KEK
  id).  Any other move, including a move between different KEK ids and a
  move of a whole directory, fails with `EXDEV` so clients can copy and
  then delete.  The copy is written under the destination policy.

Usage:

    pvfs2-enc put  [--kek-file K [--kek-id ID]] [--kek-ring R] [SIZING] <local> <ofs path>
    pvfs2-enc get  [--kek-file K] [--kek-ring R] [--offset N] [--length N] <ofs path> <local|->
    pvfs2-enc info <ofs path>
    SIZING: --chunk-size N | --stripe-size N | --max-chunk N

A KEK file holds 32 raw bytes or 64 hex digits ($PVFS2_ENC_KEK_FILE).  A
KEK ring holds "<kek_id> <64 hex digits>" lines ($PVFS2_ENC_KEK_RING).
The default key id is "k-" followed by 16 hex digits of
SHA-256("OFS-ENC-KEK-ID" || KEK).  KEKs never leave the client; in a
federated deployment they would come from the organization's key service
(for example released by a TrustEdge AuthZEN decision) rather than files.

Verified: crypto-enc-test (unit, also under ASan/UBSan/LSan and natively on
Windows in CI) and enc-smoke.sh (live server).  In enc-smoke.sh a plaintext
marker written into encrypted files never appears in the server's storage
directory, while the same marker in a plaintext control file does.  On a
loopback single-server setup, a 256 MiB encrypted put/get ran at about
1.1 GiB/s each way, against about 1.9 GiB/s write / 1.7 GiB/s read for
plain pvfs2-cp (single client process, encryption not yet parallelized).

### Chunk size and stripe alignment

Each encrypted chunk (cs plaintext bytes + 16-byte tag) is sized to fill
one stripe unit exactly, so a chunk never straddles two servers and a
stripe-aligned read touches one server per chunk:

    cs = on_disk_chunk - 16

    stripe < 4096                      -> on_disk_chunk = 65536
    stripe <= max                      -> on_disk_chunk = stripe
    stripe > max, stripe % max == 0    -> on_disk_chunk = max
    otherwise                          -> stripe / k for the smallest
                                          k >= ceil(stripe / max) that
                                          divides stripe with a quotient
                                          >= 4096 (else 65536)

max is the on-disk chunk cap: 1 MiB by default, configurable from 4096 up
to a hard ceiling of 16 MiB (PINT_enc_stripe_to_chunk(stripe, max), 0 =
default; --max-chunk on pvfs2-enc).  Examples with the default cap:

| stripe unit | cs | on-disk chunk | chunks per stripe unit |
|---|---|---|---|
| 64 KiB (default) | 65520 | 65536 | 1 |
| 256 KiB | 262128 | 262144 | 1 |
| 1 MiB | 1048560 | 1048576 | 1 |
| 4 MiB | 1048560 | 1048576 | 4 |
| 64 MiB | 1048560 | 1048576 | 64 |

The cap keeps per-chunk buffers and the cost of a small random read
bounded; raising it to 4 MiB (cs 4194288) suits large sequential reads.

pvfs2-enc picks cs for a new object (or a new policy) from, in order:
--chunk-size N (4080..16777200), --stripe-size N, else the directory's
user.pvfs2.dist_params strip_size (default 65536), each capped by
--max-chunk.  Files written under a directory policy use the policy's cs.
Valid chunk sizes are 4080..16777200 and the header and policy carry them
as canonical decimals; get and info always use the header's cs.

    pvfs2-enc mkdir --stripe-size 262144 /mnt/ofs/big   # simple_stripe hint
    pvfs2-enc set-policy --kek-id org-a/project-x /mnt/ofs/big
    # -> OFSENCPOL1;v=1;alg=A256GCM;cs=262128;kek=org-a/project-x

Note: the server returns directory hints set with pvfs2-xattr or setfattr
(no trailing NUL) with a length that excludes the terminator, and the
2.x client can then fail to match the distribution name ("Invalid
argument" on create).  pvfs2-enc mkdir --stripe-size stores the hint
NUL-terminated, which avoids this; fixing the hint decoding in the client
is a separate change.

## Directory encryption policy (user.ofs.enc.policy)

A directory can ask for every file written into it to be encrypted:

    pvfs2-enc policy set --kek-id org-a/project-x /mnt/ofs/enc-project
    # -> OFSENCPOL1;v=1;alg=A256GCM;cs=65520;kek=org-a/project-x
    pvfs2-enc policy get|clear <dir>      # or set-policy / get-policy / clear-policy
    pvfs2-enc mkdir /mnt/ofs/enc-project/run-42      # inherits the policy

* pvfs2-enc put into a directory with a policy encrypts automatically with
  the KEK the policy names, taken from the caller's KEK ring (or a KEK file
  whose key id matches).  A sibling directory without a policy gets
  plaintext unless a KEK file is given explicitly.
* Fail closed: if the policy names a KEK the caller does not hold, or the
  policy xattr is malformed, nothing is written.  A damaged policy is
  never treated as "no policy".
* The policy names a key and never holds one.  Encode, decode and
  validate helpers are PINT_enc_policy_*; only the canonical encoding is
  accepted.
* Inheritance is done by policy-aware clients (pvfs2-enc mkdir).  When
  `EncBoundaryEnforce yes` is set, the server also copies the parent
  policy onto every new directory, including directories created by
  plain mkdir, usrint, and the kernel client.  The opt-out marker
  `OFSENCPOL1;v=1;alg=NONE` (`pvfs2-enc policy optout`) lets an
  unencrypted directory sit inside an encrypted one; children of an
  opt-out directory inherit the opt-out.
* With enforcement on, a rename is allowed only when the source and
  destination directories have the same effective policy (both none, or
  the same KEK id).  The check runs before the directory entry changes,
  including renames whose metadata lives on different servers.  OrangeFS
  does not support hard links.  A conversion that stages a replacement
  inside the same directory is a same-policy rename and is allowed.
  A missing policy, header, or bind stamp does not mean the object is
  new.  `mkdir`, `create`, and symlink creation write the server-owned
  bind value `!unlinked`.  A client cannot set or clear it through a
  normal request.  The server honors the internal stamp hint only when the signed
  capability contains a stamp handle that getattr never issues.  A uid 0
  directory capability has every operation bit set, so the operation mask
  is not that marker.  An ordinary root client through libpvfs2 is
  refused in every mode.  In security mode none signatures are not
  checked, so a forged capability can still present the marker.
  No request may write the `!unlinked` value.  A remote stamp may delete
  that marker only while it is present, and may write a bind only on an
  unlinked object or a datafile.
  Only the first link of an object that still carries that marker may inherit
  the parent policy.  The first link replaces the marker.  A directory
  or file that already existed, including one created before
  enforcement was turned on, is refused when the move would cross a
  boundary.
* libpvfs2, usrint, and the tools report a cross-boundary refusal as
  `PVFS_EENCBOUND`, which POSIX callers see as `EXDEV`.  The upstream
  kernel module's fixed error table has no `EXDEV` entry (indices 1
  through 60).  `pvfs2-client-core` therefore returns `PVFS_EPERM` to
  that module, which the table maps to `EPERM`.
* Policy set, change, clear, and opt-out require an encryption-aware
  client.  When the request carries a credential, the caller must also
  be the directory owner or uid 0.  Set-xattr requests carry no
  credential, so those requests are limited to an aware client that
  already has write permission on the directory.  Ordinary
  clients cannot strip or rewrite `user.ofs.enc.hdr` on an established
  object, and cannot set `user.ofs.enc.bind`.
* An aware writer modifies an encrypted file by staging a new object
  in the same directory: generate a fresh DEK, write the new
  ciphertext, set `user.ofs.enc.hdr` on the new object, and rename it
  over the old name.  The old object stays readable until the rename.
  Do not delete the header of the live object.  Without that header,
  other clients can treat the object as plaintext, and a crash in
  that window loses the file.  The new header must be well-formed
  OFSENC1 and must keep the same KEK id.  Same-directory rename stays
  inside one policy.  Reusing the previous DEK and nonce sequence is
  not allowed: nonces are derived from the DEK, object id and chunk
  index.
* Encryption-unaware clients (plain pvfs2-cp, usrint, the current kernel
  client) cannot write plaintext into an encrypted directory or read raw
  ciphertext while enforcement is on.  Aware clients declare themselves
  with `pvfs.hint.enc_aware`.  That declaration is protection against
  accidents, not proof against a malicious client.  Transparent Linux
  encryption is not implemented; `pvfs2-client-core` is the hook that
  should call `PVFS_sys_enc_set_aware(1)` once it encrypts.
* `EncBoundaryEnforce` defaults to `no` so existing deployments can
  adopt it deliberately.  The recommended setting, once aware clients
  are in use, is `yes`.  With the default `no`, ordinary operations do
  no extra metadata reads.  With `yes`, create, rename, xattr changes,
  and I/O each read the encryption xattrs of the objects involved.

## Windows MSVC CI

.github/workflows/windows-msvc.yml runs on windows-latest with MSVC
cl.exe and OpenSSL 3 from vcpkg.  It compile-checks pint-crypto-agile.c,
pint-keyring.c, pint-issuer-policy.c, pint-crypto-enc.c and the Windows
client's credential signing (src/client/windows/client-service/cred.c),
and it builds and runs crypto-enc-test.exe natively.

## Key rotation

1. Generate the new key and add it to every TrustStore (KeyStore) next to
   the old one (same `C:` or `S:` issuer name) and send the servers SIGHUP.
   Both key ids verify.
2. Switch the client key file or ServerKey to the new key (a new ServerKey
   needs a server restart).
3. Remove the old key from the TrustStore, or list its key id in
   `RevokedKeyIDsFile` (or `RevokedKeyIDs`) to reject it immediately, and
   send SIGHUP again.

## Certificate mode without the CA key on every server

* Configure `KeyStore` in certificate mode with an `S:<alias>` public key
  for every server.  Capabilities are then signed by each server's own
  ServerKey and verified against that key, bound to the issuing server's
  name; ServerKey no longer has to be the CA key.
* Without a KeyStore the old layout is kept: ServerKey must be the CA key
  (the server refuses to start otherwise).
* User certificates are issued with `CAKeyFile` if set, else with ServerKey
  when it is the CA key; other servers decline user-certificate requests.
* The user-certificate request encrypts the password and the user's
  public key with RSA-OAEP (SHA-256) under the contacted server's own key.
  Clients no longer send their private key; user keys are RSA-3072 and
  certificates are signed with SHA-256.

## Rolling upgrade from releases without the envelope

Old and new components do not understand each other's default signatures.

1. Upgrade servers with `LegacyCryptoCompat yes` (and, while old servers
   remain, `SigningAlgorithm legacy-rsa-sha1` so they can verify
   server-issued capabilities).
2. Upgrade clients; they sign with the envelope by default.
3. Remove `SigningAlgorithm legacy-rsa-sha1`, then `LegacyCryptoCompat`.

Upgrading all servers and clients together needs no compatibility settings.
