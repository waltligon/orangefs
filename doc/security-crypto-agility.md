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
| `CAKeyFile` | none | certificate mode: CA private key used to issue user certificates |
| `AdminIssuers` | local server issuers | comma or space separated issuers allowed to act as administrator (see below) |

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

## Revocation and the security caches

Credential and capability cache entries remember the kid of the signature
they were verified with.  Every cache hit re-checks the kid against
`RevokedKeyIDs`, so a revoked kid takes effect on the next request instead
of when the entry ages out, and all entries for a kid can be dropped at
once (`PINT_credcache_purge_by_kid` / `PINT_capcache_purge_by_kid`).

## Admin tool exit status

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

## Key rotation

1. Generate the new key and add it to every KeyStore next to the old one
   (same `C:` or `S:` issuer name).  Both key ids verify.
2. Switch the client key file or ServerKey to the new key.
3. Remove the old key from the KeyStore, or list its key id in
   `RevokedKeyIDs` to reject it immediately.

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
