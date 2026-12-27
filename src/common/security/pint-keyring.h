/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * kid-indexed public key ring.  Each entry binds a public key (identified
 * by its key id, see PINT_sig_key_id) to an issuer name such as "S:host"
 * or "C:host".  Several keys may share one issuer, which is how keys are
 * rotated without downtime: add the new key everywhere, switch signers to
 * it, then retire or revoke the old kid.  Revoked kids are rejected even if
 * the key is also presented in some other way (e.g. a legacy lookup).
 *
 * Depends only on OpenSSL, libc and pthreads (Win32 critical
 * sections on Windows).
 */
#ifndef PINT_KEYRING_H
#define PINT_KEYRING_H

#include <openssl/evp.h>
#include "pint-crypto-agile.h"

typedef struct PINT_keyring PINT_keyring;

PINT_keyring *PINT_keyring_new(void);
void PINT_keyring_free(PINT_keyring *ring);

/* add a public key bound to issuer (may be NULL = unbound).  The ring takes
 * a reference on key (caller keeps its own).  Adding the same kid twice
 * with the same issuer is a no-op; with a different issuer it fails with
 * PINT_SIG_EISSUER. */
int PINT_keyring_add(PINT_keyring *ring, const char *issuer, EVP_PKEY *key);

/* revoke a kid (may be done before the key is added) */
int PINT_keyring_revoke(PINT_keyring *ring,
                        const unsigned char kid[PINT_SIG_KID_LEN]);
/* parse a comma/space separated list of hex kids and revoke them */
int PINT_keyring_revoke_list(PINT_keyring *ring, const char *list);
int PINT_keyring_is_revoked(PINT_keyring *ring,
                            const unsigned char kid[PINT_SIG_KID_LEN]);

/* look up by kid; returns borrowed key or NULL. issuer_out (optional)
 * receives the bound issuer (borrowed, may be NULL). revoked keys are
 * returned with *revoked set so callers can report the right error. */
EVP_PKEY *PINT_keyring_lookup(PINT_keyring *ring,
                              const unsigned char kid[PINT_SIG_KID_LEN],
                              const char **issuer_out, int *revoked);

/* iterate keys bound to issuer (legacy, kid-less signatures): returns the
 * idx-th non-revoked key for issuer, or NULL when exhausted */
EVP_PKEY *PINT_keyring_by_issuer(PINT_keyring *ring, const char *issuer,
                                 int idx);

int PINT_keyring_count(PINT_keyring *ring);

#endif /* PINT_KEYRING_H */
