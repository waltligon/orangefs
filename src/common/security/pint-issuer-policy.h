/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Issuer policy helpers: AdminIssuers list matching and issuer-scoped
 * root squash.  Pure libc so they can be unit tested stand-alone; the
 * server glue (which issuers are local, certificate subjects) lives in
 * pint-security.c (PINT_security_cred_is_admin).
 */
#ifndef PINT_ISSUER_POLICY_H
#define PINT_ISSUER_POLICY_H

#include <stdint.h>

/* ids a squashed root principal is mapped to */
#define PINT_ISSUER_SQUASH_UID 65534u
#define PINT_ISSUER_SQUASH_GID 65534u

/* Does name match an entry of list?  list is comma and/or white space
 * separated; an entry is an exact name, a prefix ending in '*' (e.g.
 * "S:*" or "C:lab-*"; for certificate subjects a DN prefix) or "*"
 * alone.  Returns 1 or 0; NULL or empty name never matches. */
int PINT_issuer_list_match(const char *list, const char *name);

/* Remove root from a principal that may not act as root: uid 0 becomes
 * squash_uid and every gid 0 becomes squash_gid.  Returns 1 if anything
 * changed, else 0. */
int PINT_issuer_squash_root(uint32_t *uid, uint32_t num_groups,
                            uint32_t *groups, uint32_t squash_uid,
                            uint32_t squash_gid);

/* Capability checks made before signature verification:
 *   - only servers issue capabilities: issuer must be "S:<alias>";
 *   - if check_time: not expired (timeout >= now) and not valid for longer
 *     than max_lifetime seconds from now (CapabilityTimeoutSecs plus the
 *     tolerated clock skew).
 * Returns PINT_CAP_PRECHECK_OK or the reason for rejection. */
enum
{
    PINT_CAP_PRECHECK_OK = 0,
    PINT_CAP_PRECHECK_NOT_SERVER,
    PINT_CAP_PRECHECK_EXPIRED,
    PINT_CAP_PRECHECK_TOO_LONG
};
int PINT_issuer_cap_precheck(const char *issuer, uint64_t timeout,
                             uint64_t now, uint64_t max_lifetime,
                             int check_time);

/* lifetime check for a client-presented credential: expired if now is past
 * timeout; too long if more than max_lifetime seconds remain (servers use
 * max(MaxCredentialTimeoutSecs, CredentialTimeoutSecs) + clock skew), so a
 * client cannot mint a credential that lives for years. */
enum
{
    PINT_CRED_LIFETIME_OK = 0,
    PINT_CRED_LIFETIME_EXPIRED,
    PINT_CRED_LIFETIME_TOO_LONG
};
int PINT_cred_lifetime_check(uint64_t timeout, uint64_t now,
                             uint64_t max_lifetime);

#endif /* PINT_ISSUER_POLICY_H */
