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
 *   CAKeyFile          certificate mode: CA private key used to issue user
 *                      certificates when ServerKey is not the CA key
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

PINT_keyring *PINT_security_keyring(void);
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

/* add a trust store entry (issuer "S:host" / "C:host") */
int PINT_security_policy_add_key(const char *issuer, EVP_PKEY *key);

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
