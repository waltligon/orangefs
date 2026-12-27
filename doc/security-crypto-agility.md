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
(1 = credential, 2 = capability), the header (offset 0 to 21) and then the
same payload fields, in the same order, that were signed before.  alg_id,
kid and the object type are therefore all covered by the signature.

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
| `LegacyCryptoCompat` | `no` | accept (and allow signing with) legacy RSA/SHA-1, and accept PKCS#1 v1.5 key transport from old clients |
| `RevokedKeyIDs` | none | comma separated hex key ids that are always rejected |
| `CAKeyFile` | none | certificate mode: CA private key used to issue user certificates |

The server refuses to start if its ServerKey cannot sign with an allowed
algorithm, if the signature would exceed the protocol limit (for example
RSA-4096), or if the ServerKey is itself revoked.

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
