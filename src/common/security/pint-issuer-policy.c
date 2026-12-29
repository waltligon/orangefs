/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Issuer policy helpers; see pint-issuer-policy.h.
 */
#include <string.h>
#include <ctype.h>

#include "pint-issuer-policy.h"

static int entry_match(const char *e, size_t elen, const char *name)
{
    size_t nlen = strlen(name);
    if (elen > 0 && e[elen - 1] == '*')
    {
        /* prefix match (a bare "*" matches everything) */
        return nlen >= elen - 1 && strncmp(e, name, elen - 1) == 0;
    }
    return nlen == elen && strncmp(e, name, elen) == 0;
}

int PINT_issuer_list_match(const char *list, const char *name)
{
    const char *p = list;
    size_t n;

    if (list == NULL || name == NULL || name[0] == '\0')
    {
        return 0;
    }
    while (*p)
    {
        while (*p && (isspace((unsigned char) *p) || *p == ','))
        {
            p++;
        }
        if (!*p)
        {
            break;
        }
        n = 0;
        while (p[n] && !isspace((unsigned char) p[n]) && p[n] != ',')
        {
            n++;
        }
        if (entry_match(p, n, name))
        {
            return 1;
        }
        p += n;
    }
    return 0;
}

int PINT_issuer_squash_root(uint32_t *uid, uint32_t num_groups,
                            uint32_t *groups, uint32_t squash_uid,
                            uint32_t squash_gid)
{
    uint32_t i;
    int changed = 0;

    if (uid && *uid == 0)
    {
        *uid = squash_uid;
        changed = 1;
    }
    for (i = 0; groups && i < num_groups; i++)
    {
        if (groups[i] == 0)
        {
            groups[i] = squash_gid;
            changed = 1;
        }
    }
    return changed;
}

int PINT_issuer_cap_precheck(const char *issuer, uint64_t timeout,
                             uint64_t now, uint64_t max_lifetime,
                             int check_time)
{
    if (issuer == NULL || strncmp(issuer, "S:", 2) != 0 || issuer[2] == '\0')
    {
        return PINT_CAP_PRECHECK_NOT_SERVER;
    }
    if (check_time)
    {
        if (now > timeout)
        {
            return PINT_CAP_PRECHECK_EXPIRED;
        }
        if (timeout - now > max_lifetime)
        {
            return PINT_CAP_PRECHECK_TOO_LONG;
        }
    }
    return PINT_CAP_PRECHECK_OK;
}

int PINT_cred_lifetime_check(uint64_t timeout, uint64_t now,
                             uint64_t max_lifetime)
{
    if (now > timeout)
    {
        return PINT_CRED_LIFETIME_EXPIRED;
    }
    if (timeout - now > max_lifetime)
    {
        return PINT_CRED_LIFETIME_TOO_LONG;
    }
    return PINT_CRED_LIFETIME_OK;
}

/*
 * Local variables:
 *  c-indent-level: 4
 *  c-basic-offset: 4
 * End:
 *
 * vim: ts=8 sts=4 sw=4 expandtab
 */
