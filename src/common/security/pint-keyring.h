/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * kid-indexed public key ring.  Each entry binds a public key (identified
 * by its key id, see PINT_sig_key_id) to one alias and a set of roles
 * derived from the issuer names it was listed under:
 *
 *   "S:<alias>"  PINT_KEY_ROLE_SERVER  may issue capabilities and
 *                                      server (re-signed) credentials
 *   "C:<alias>"  PINT_KEY_ROLE_CLIENT  may sign client credentials only
 *   other name   PINT_KEY_ROLE_OTHER   neither of the above
 *
 * A converged host that is both a server and a client may list the same
 * key as "S:host" and "C:host"; the entry then carries both roles.  A key
 * listed only as "C:..." never has the server role, so it can never mint a
 * capability.  One key cannot be bound to two different aliases.
 *
 * Several keys may share one issuer, which is how keys are rotated without
 * downtime: add the new key everywhere, switch signers to it, then retire
 * or revoke the old kid.  Revoked kids are rejected even if the key is also
 * presented in some other way (e.g. a legacy lookup).
 *
 * Lookups return a new reference (EVP_PKEY_up_ref) that the caller must
 * release with EVP_PKEY_free, so a key stays valid even if the ring is
 * reloaded or freed while a verification is in flight.
 *
 * Depends only on OpenSSL, libc and pthreads (Win32 critical
 * sections on Windows).
 */
#ifndef PINT_KEYRING_H
#define PINT_KEYRING_H

#include <openssl/evp.h>
#include "pint-crypto-agile.h"

#define PINT_KEY_ROLE_SERVER 0x1u
#define PINT_KEY_ROLE_CLIENT 0x2u
#define PINT_KEY_ROLE_OTHER  0x4u

typedef struct PINT_keyring PINT_keyring;

/* A ring is reference counted.  PINT_keyring_new returns a ring holding
 * one reference; PINT_keyring_ref takes another and PINT_keyring_free
 * drops one, freeing the ring when the last reference goes.  This lets a
 * trust store reload build a new ring and swap it in while verifications
 * that took a reference on the old ring finish against it. */
PINT_keyring *PINT_keyring_new(void);
PINT_keyring *PINT_keyring_ref(PINT_keyring *ring);
void PINT_keyring_free(PINT_keyring *ring);

/* role implied by an issuer name ("S:x" server, "C:x" client, other
 * non-empty name other); 0 for NULL, "" or a prefix with an empty alias */
unsigned PINT_keyring_issuer_role(const char *issuer);

/* add a public key bound to issuer, which must be a non-empty name
 * (PINT_SIG_EINVAL otherwise).  The ring takes a reference on key (caller
 * keeps its own).  Adding a kid again under the same alias adds the role
 * of the new issuer prefix; under a different alias it fails with
 * PINT_SIG_EISSUER. */
int PINT_keyring_add(PINT_keyring *ring, const char *issuer, EVP_PKEY *key);

/* revoke a kid (may be done before the key is added) */
int PINT_keyring_revoke(PINT_keyring *ring,
                        const unsigned char kid[PINT_SIG_KID_LEN]);
/* parse a comma/space separated list of hex kids and revoke them */
int PINT_keyring_revoke_list(PINT_keyring *ring, const char *list);
/* parse RevokedKeyIDsFile text and revoke the kids: hex kids separated by
 * commas, white space or new lines; '#' starts a comment that runs to the
 * end of the line; blank lines are ignored.  Text with no kids (empty or
 * comments only) is valid.  *count (optional) gets the number of kids.
 * PINT_SIG_EINVAL on a malformed kid or a NUL byte; the ring may then hold
 * some of the kids, so callers discard it. */
int PINT_keyring_revoke_text(PINT_keyring *ring, const char *text,
                             size_t len, int *count);
/* read path (at most PINT_KEYRING_REVOKE_FILE_MAX bytes) and apply it with
 * PINT_keyring_revoke_text.  PINT_SIG_EIO (errno set) if it cannot be
 * opened or read, PINT_SIG_ETOOBIG if it is too large. */
#define PINT_KEYRING_REVOKE_FILE_MAX (4 * 1024 * 1024)
int PINT_keyring_revoke_file(PINT_keyring *ring, const char *path,
                             int *count);
int PINT_keyring_is_revoked(PINT_keyring *ring,
                            const unsigned char kid[PINT_SIG_KID_LEN]);

/* look up by kid.  If issuer is non-NULL the entry must be bound to its
 * alias and carry the role its prefix implies.  On success returns a new
 * reference (caller must EVP_PKEY_free) and sets *err to PINT_SIG_OK;
 * otherwise returns NULL with *err = PINT_SIG_EUNKNOWNKID, EREVOKED,
 * EISSUER or EINVAL.  roles_out (optional) receives the entry's roles. */
EVP_PKEY *PINT_keyring_lookup(PINT_keyring *ring,
                              const unsigned char kid[PINT_SIG_KID_LEN],
                              const char *issuer, unsigned *roles_out,
                              int *err);

/* iterate keys bound to issuer (legacy, kid-less signatures): returns a
 * new reference to the idx-th non-revoked key bound to issuer (alias and
 * role), or NULL when exhausted.  Caller must EVP_PKEY_free. */
EVP_PKEY *PINT_keyring_by_issuer(PINT_keyring *ring, const char *issuer,
                                 int idx);

/* 1 if at least one non-revoked key is bound to issuer, else 0 */
int PINT_keyring_has_issuer(PINT_keyring *ring, const char *issuer);

/* roles of a kid (0 if unknown or revocation-only) */
unsigned PINT_keyring_roles(PINT_keyring *ring,
                            const unsigned char kid[PINT_SIG_KID_LEN]);

int PINT_keyring_count(PINT_keyring *ring);

/* call fn once per entry (keys and revocation-only entries) with the
 * entry's kid, whether it holds a key, and whether it is revoked.  The
 * entries are copied first, so fn runs without the ring lock held and may
 * use this or other rings.  A nonzero return from fn stops the walk.
 * Returns the number of entries visited or PINT_SIG_ENOMEM. */
typedef int (*PINT_keyring_foreach_fn)(const unsigned char *kid,
                                       int has_key, int revoked, void *arg);
int PINT_keyring_foreach(PINT_keyring *ring, PINT_keyring_foreach_fn fn,
                         void *arg);

#endif /* PINT_KEYRING_H */
