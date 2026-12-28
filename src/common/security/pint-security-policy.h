/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Server-side glue between the server configuration and the crypto-agile
 * signature layer: signing algorithm selection, algorithm policy,
 * the kid-indexed key ring and key revocation.
 *
 * Configuration (all optional, in the <Security> section):
 *   SigningAlgorithm   auto (default: derived from the ServerKey type),
 *                      ed25519, ecdsa-p256-sha256, ecdsa-p384-sha384,
 *                      rsa-pss-sha256, rsa-pss-sha384, or legacy-rsa-sha1
 *   AllowedAlgorithms  comma separated list accepted when verifying;
 *                      default PINT_SIG_DEFAULT_ALLOWED_NAMES
 *   LegacyCryptoCompat yes|no (default no). Accept, and allow producing,
 *                      pre-agility RSA PKCS#1 v1.5 / SHA-1 signatures and
 *                      PKCS#1 v1.5 key transport.  Only for rolling upgrades
 *                      from releases without the signature envelope.
 *   RevokedKeyIDs      comma separated hex key ids that are rejected
 *   RevokedKeyIDsFile  file of hex key ids that are rejected (one or more
 *                      per line, '#' comments), merged with RevokedKeyIDs
 *                      and re-read on SIGHUP; a missing, unreadable or
 *                      malformed file fails start-up or the reload (the
 *                      previous ring stays active), an empty one revokes
 *                      nothing.  fs.conf never changes when a key is
 *                      revoked, so all servers keep serving the same bytes.
 *   CAKeyFile          certificate mode: CA private key used to issue user
 *                      certificates when ServerKey is not the CA key
 *   CryptoProfile      modern (default), strict or compat; the preset that
 *                      AllowedAlgorithms / LegacyCryptoCompat override
 *
 * The key ring and the verification policy can be replaced at run time
 * (SIGHUP, see PINT_security_policy_reload).  Readers take a reference on
 * the ring and copy the policy, so a verification that started before a
 * reload finishes against the ring it started with.
 */
#ifndef PINT_SECURITY_POLICY_H
#define PINT_SECURITY_POLICY_H

#include <openssl/evp.h>
#include "pint-crypto-agile.h"
#include "pint-keyring.h"

struct server_configuration_s;

/* create the key ring and policy; signing_key is this server's ServerKey.
 * returns 0 or a negative PVFS error */
int PINT_security_policy_init(const struct server_configuration_s *config,
                              EVP_PKEY *signing_key);
void PINT_security_policy_finalize(void);

/* the current ring, borrowed: only for single-threaded start-up code.
 * Everything else uses PINT_security_keyring_get/_put. */
PINT_keyring *PINT_security_keyring(void);
/* the current ring with a reference taken (NULL if not initialized);
 * release with PINT_security_keyring_put */
PINT_keyring *PINT_security_keyring_get(void);
void PINT_security_keyring_put(PINT_keyring *ring);
/* copy of the current verification policy */
void PINT_security_sig_policy_copy(PINT_sig_policy *out);
/* incremented on every successful reload */
unsigned long PINT_security_trust_generation(void);
/* nonzero if kid is revoked in the server key ring (security cache hook) */
int PINT_security_kid_revoked(const unsigned char *kid);
const PINT_sig_policy *PINT_security_sig_policy(void);
int PINT_security_signing_alg(void);

/* rate limit for security error logs: returns 1 if a message may be
 * logged at error level now (at most PINT_SECURITY_LOG_PER_MINUTE per
 * minute; the count of suppressed messages is reported when the next
 * window opens), else 0 (log at debug level instead) */
#define PINT_SECURITY_LOG_PER_MINUTE 20
int PINT_security_log_ratelimit(void);

/* add a trust store entry (issuer "S:host" / "C:host") to the current
 * ring (start-up) or to ring (a ring being built for a reload) */
int PINT_security_policy_add_key(const char *issuer, EVP_PKEY *key);
int PINT_security_ring_add_key(PINT_keyring *ring, const char *issuer,
                               EVP_PKEY *key);

/* live reload.  Builds a new policy and ring from config (CryptoProfile,
 * AllowedAlgorithms, LegacyCryptoCompat, RevokedKeyIDs), lets load() add
 * the trust store keys to the new ring, checks it, and only then swaps it
 * in.  On any failure nothing changes (the previous ring and policy stay
 * active).  After the swap, purge(kid) is called for every kid whose
 * cached credentials/capabilities must go: kids newly revoked, and kids
 * the old ring held a key for that the new ring no longer trusts.  The
 * old ring is released; in-flight holders keep it alive until they put
 * it.  SigningAlgorithm and ServerKey are not reloaded; the new policy
 * must still allow this server's own signing algorithm. */
typedef int (*PINT_security_trust_loader_fn)(PINT_keyring *ring, void *arg);
typedef int (*PINT_security_purge_fn)(const unsigned char *kid, void *arg);
typedef struct
{
    int keys;            /* keys in the new ring */
    int revoked;         /* revoked kids in the new ring */
    int newly_revoked;   /* revoked now, not revoked before */
    int removed;         /* keys trusted before, gone (or revoked) now */
    int purged_kids;     /* kids passed to purge */
    int purged_entries;  /* sum of purge() results */
} PINT_security_reload_stats;
int PINT_security_policy_reload(const struct server_configuration_s *config,
                                EVP_PKEY *signing_key,
                                PINT_security_trust_loader_fn load,
                                void *load_arg,
                                PINT_security_purge_fn purge, void *purge_arg,
                                PINT_security_reload_stats *stats);

/* sign with the server key into out (out_max bytes) */
int PINT_security_sign_segs(int context, EVP_PKEY *key,
                            const PINT_sig_seg *segs, int nsegs,
                            unsigned char *out, uint32_t out_max,
                            uint32_t *out_len, const char *what);

/* returns 1 if valid, 0 otherwise (reason logged at security debug) */
int PINT_security_verify_segs(int context, const char *issuer,
                              EVP_PKEY *bound_key,
                              const PINT_sig_seg *segs, int nsegs,
                              const unsigned char *sig, uint32_t sig_len,
                              const char *what);

#endif /* PINT_SECURITY_POLICY_H */
