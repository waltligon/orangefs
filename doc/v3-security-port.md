# Security port to OrangeFS v3 (`next0`)

This branch (`v3-security-port`) carries the OrangeFS 2.11 security work
(the 2.10.x hardening fixes, the crypto-agile signature envelope and key
ring, the pre-consolidation review fixes and Milestone 3 trust settings)
onto the v3 development line `next0` (`30f594217`).  It tracks
`2.11-staging` at `430e8f4bf` (the 31 security commits after
`f4854f7cd`).  It is a tracking branch for review, not yet a merge
candidate; see "Remaining before a next0 merge" below.

## What was ported

- `src/common/security/`: `pint-crypto-agile.{c,h}` (signature envelope,
  canonical payloads, CryptoProfile presets), `pint-keyring.{c,h}`
  (role-tagged, refcounted, kid-indexed key ring), `pint-issuer-policy.{c,h}`
  (server-role issuers, lifetime ceiling, AdminIssuers),
  `pint-security-policy.{c,h}` (reloadable trust state, RevokedKeyIDs,
  pki-mode CA bundle reload), `pint-key-transport.{c,h}`,
  `pint-openssl-compat.h`, and the 2.11 versions of `pint-security.c`,
  `pint-cert.{c,h}`, `pint-uid-map.c`, `seccache`, `credcache`,
  `capcache` and `certcache` (exact-match, kid-aware caches, purge by kid).
- Wire decoding: bounded decoders for `PVFS_certificate`,
  `PVFS_capability` and `PVFS_credential` (identical wire bytes),
  push/pop decode bounds, embedded-NUL string rejection, bounded hint
  decoding (`include/pvfs2-types.h`, `src/proto/endecode-funcs.h`,
  `src/proto/PINT-le-bytefield.c`, `src/common/misc/pint-hint.c`).
- Build: `--enable-security=none|key|pki` (`cert` is a deprecated alias
  for `pki`; `--enable-security-key` / `--enable-security-cert` still work).
- Configuration (`server-config.{c,h}`): `TrustStore`, `CryptoProfile`,
  `SigningAlgorithm`, `AllowedAlgorithms`, `LegacyCryptoCompat`,
  `RevokedKeyIDs`, `CAKeyFile`, `AdminIssuers`.
- Server: admin-capability check for state-changing `mgmt_setparam`;
  issuer-scoped root squash (`AdminIssuers`), including the uid/gid 0
  rewrite for `setattr`, `mkdir` and `create` in the v3
  `prelude_validate`; async-signal-safe SIGHUP handling with a fail-safe
  reload of the trust store, key ring, CA bundle, revocation list and
  algorithm policy (`PINT_security_reload`), and cache purges by kid.
- Admin tools: `pvfs2-set-debugmask`, `pvfs2-set-mode`,
  `pvfs2-drop-caches` and `pvfs2-set-turn-off-timeouts` exit non-zero when
  a server denies the change (the client `mgmt-setparam-list` completion
  function now returns the server's status).
- Tests: `test/security-regress/` (see below).

Skipped: `src/server/precreate-pool-refiller.sm` (removed on `next0`) and
the Windows client-service changes (the `next0` Windows tree has no
VS2022 projects and its client service has not been brought to v3).

## OFS-CAP-v3: capabilities over 128-bit handles

On `next0` a `PVFS_handle` is a 16-byte `PVFS_OID`
(`typedef struct {uuid_t u;} PVFS_OID`), not a `uint64_t`.  The 2.11
code built the signed capability payload by casting `handle_array` to
`const uint64_t *` and emitting one little-endian u64 per handle, which on
v3 would sign only half of each handle (and read the halves as host-order
integers).  On v3 the canonical capability payload is:

    lp("OFS-CAP-v3")  lp(issuer)  u32 fsid  u64 timeout  u32 op_mask
    u32 num_handles   num_handles x 16 raw PVFS_OID bytes (array order)

    lp(x) = u32 little-endian length, then the bytes of x

- A uuid is a byte array with no host byte order, so its 16 bytes are
  signed as stored; every bit of both 64-bit halves is covered.
- The distinct label `OFS-CAP-v3` gives domain separation from the 2.x
  `OFS-CAP-v1` layout (u64 handles): no signature can verify under both.
- `PINT_sig_cap_fields.handles` is now `const unsigned char *` (raw handle
  bytes, `PINT_SIG_CAP_HANDLE_SIZE` = 16 per handle) and
  `capability_segs()` never reinterprets `handle_array` as integers; a
  compile-time check in `pint-security.c` ties
  `sizeof(PVFS_handle)` to `PINT_SIG_CAP_HANDLE_SIZE`.
- The legacy RSA/SHA-1 layout (`LegacyCryptoCompat` only) also covers the
  raw 16-byte handles; 2.x peers cannot talk to v3 servers, so there is no
  cross-version legacy capability to stay compatible with.
- The capability cache compares and hashes `num_handles *
  sizeof(PVFS_handle)` bytes, so exact matching covers the full OID; the
  bounded capability decoder checks room for `num_handles * 16` bytes.

The credential payload (`OFS-CRED-v1`) has no handles and is unchanged.

## v3 adaptations

- `defree_PVFS_certificate` / `defree_PVFS_capability` /
  `defree_PVFS_credential` added next to the hand-written decoders (v3
  generates a `defree_*` release function for every encoded type).
- `host_alias_t` / `server_configuration_t` type names; the setparam
  status helper uses `BMI_addr_rev_lookup` (v3 removed
  `PVFS_mgmt_map_addr`); `PVFS_debug_mask` setparam values kept.
- `TrustStore` is resolved on every configuration parse, not only the
  `PARSE_CONFIG_INIT` one, so the SIGHUP reload (which parses with
  `PARSE_CONFIG_SERVER` only) re-reads the trust store.
- `<RootServers>` is now checked per file system instead of with a
  process-wide static flag, which made every second parse in a process
  fail (including the SIGHUP reload).
- `maint/config/ldap.m4`: `-I` was missing from `LDAP_CPPFLAGS`, which
  broke every pki/cert build with `--with-ldap=DIR`.

## Build and test

Configured with `--disable-kernel-aio --disable-client --enable-shared
--with-db-backend=bdb` plus the security mode:

| mode | configure flags | build |
|---|---|---|
| none | (default) | rc=0 |
| key | `--enable-security=key` | rc=0 |
| pki | `--enable-security=pki --with-ldap=/usr` | rc=0 |
| nocache | `--enable-security=key --disable-credcache --disable-capcache` | rc=0 |

`--disable-client` only drops `pvfs2-client-core`, which does not
compile on `next0` in any mode (32 pre-existing `PVFS_OID` / debug-mask
errors, unrelated to security).  For reference, unmodified `next0` also
fails to build in key and cert modes (`gossip_ldebug` misuse in
`pint-security.c`, the `ldap.m4` flag above).

`test/security-regress/run-tests.sh <build-dir>`:

| test | none | key | pki | nocache |
|---|---|---|---|---|
| wire-decode-test | 35/35 | 35/35 | 35/35 | 35/35 |
| seccache-test | n/a | 30/30 | 34/34 | n/a |
| crypto-agile-test | 112/112 | 112/112 | 112/112 | 112/112 |
| panel-fixes-test | 70/70 | 70/70 | 70/70 | 70/70 |
| trust-profile-test | 28/28 | 28/28 | 28/28 | 28/28 |
| trust-config-test | 4/4 | 10/10 | 9/9 | 10/10 |
| trust-reload-test | n/a | 28/28 | 49/49 | 24/24 |

v3-specific checks include: a fixed `OFS-CAP-v3` byte layout with three
16-byte handles; every one of the 48 handle bytes flipped is rejected;
tamper in only the upper or only the lower 64 bits of an OID, an OID
truncated to 64 bits and a reordered handle list are rejected; a v3
signature does not verify as an `OFS-CAP-v1` payload; the capability
cache misses on upper-only and lower-only handle changes; decoded
capabilities keep both halves of each OID and a capability cut inside its
last OID is rejected; a SIGHUP-style re-parse maps `TrustStore`.
`wire-decode-test` and `seccache-test` are also clean under
AddressSanitizer/UBSan.

## Remaining before a next0 merge

1. Live server tests on v3 (`agile-smoke`, `sighup-smoke`, `setparam-it`,
   `pki-smoke`): they need a v3 server bring-up (ServerDefines/SIDs,
   `pvfs2-mkspace` for v3), which is still in progress on `next0`.
2. End-to-end capability signing on a running v3 server (server-to-server
   capabilities, `PINT_sign_capability` / `PINT_verify_capability` with
   real OIDs); the unit tests cover the payload builder and caches.
3. SIGHUP `reload_config` re-adds `<ServerDefines>` to the SID cache
   (Berkeley DB "duplicate data items" messages); the v3 reload path needs
   a SID-cache-aware update.
4. Decode release: v3 mixes explicit `decode_free` calls in
   `lebf_decode_rel` with the generated `defree_*` functions (for example
   the `mkdir` attribute capability); audit for double frees.
5. Root squash coverage for v3-only request types (tree and batch
   operations, dirdata creation) beyond `setattr` / `mkdir` / `create`.
6. `pvfs2-client-core` (kernel client daemon) and the Windows client
   service still have to be brought to v3; then the Windows crypto-agile
   credential signing can be ported.
