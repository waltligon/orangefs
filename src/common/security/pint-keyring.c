/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * kid-indexed public key ring; see pint-keyring.h.
 */
#include <stdio.h>
#include <stdlib.h>
#include <errno.h>
#include <string.h>
#include <ctype.h>
#ifdef _WIN32
/* Windows client: no pthreads; use a CRITICAL_SECTION */
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
typedef CRITICAL_SECTION keyring_mutex_t;
#define keyring_mutex_init(m)    InitializeCriticalSection(m)
#define keyring_mutex_destroy(m) DeleteCriticalSection(m)
#define keyring_mutex_lock(m)    EnterCriticalSection(m)
#define keyring_mutex_unlock(m)  LeaveCriticalSection(m)
#define strdup _strdup
#else
#include <pthread.h>
typedef pthread_mutex_t keyring_mutex_t;
#define keyring_mutex_init(m)    pthread_mutex_init((m), NULL)
#define keyring_mutex_destroy(m) pthread_mutex_destroy(m)
#define keyring_mutex_lock(m)    pthread_mutex_lock(m)
#define keyring_mutex_unlock(m)  pthread_mutex_unlock(m)
#endif

#include <openssl/evp.h>

#include "pint-keyring.h"

typedef struct
{
    unsigned char kid[PINT_SIG_KID_LEN];
    char *alias;        /* issuer without its "S:" / "C:" prefix */
    unsigned roles;     /* PINT_KEY_ROLE_* */
    EVP_PKEY *key;      /* NULL for a revocation-only entry */
    int revoked;
} keyring_entry;

struct PINT_keyring
{
    keyring_mutex_t lock;
    int refs;
    keyring_entry *entries;
    int count;
    int alloc;
};

/* split an issuer into role and alias; returns 0 if not a usable name */
static unsigned split_issuer(const char *issuer, const char **alias)
{
    if (issuer == NULL || issuer[0] == '\0')
    {
        return 0;
    }
    if ((issuer[0] == 'S' || issuer[0] == 'C') && issuer[1] == ':')
    {
        if (issuer[2] == '\0')
        {
            return 0;
        }
        *alias = issuer + 2;
        return issuer[0] == 'S' ? PINT_KEY_ROLE_SERVER : PINT_KEY_ROLE_CLIENT;
    }
    *alias = issuer;
    return PINT_KEY_ROLE_OTHER;
}

unsigned PINT_keyring_issuer_role(const char *issuer)
{
    const char *alias = NULL;
    return split_issuer(issuer, &alias);
}

/* caller holds lock: is e bound to issuer (alias and role)? */
static int bound_to(const keyring_entry *e, unsigned role, const char *alias)
{
    return e->alias != NULL && (e->roles & role) != 0 &&
           strcmp(e->alias, alias) == 0;
}

PINT_keyring *PINT_keyring_new(void)
{
    PINT_keyring *ring = calloc(1, sizeof(*ring));
    if (ring)
    {
        keyring_mutex_init(&ring->lock);
        ring->refs = 1;
    }
    return ring;
}

PINT_keyring *PINT_keyring_ref(PINT_keyring *ring)
{
    if (ring)
    {
        keyring_mutex_lock(&ring->lock);
        ring->refs++;
        keyring_mutex_unlock(&ring->lock);
    }
    return ring;
}

void PINT_keyring_free(PINT_keyring *ring)
{
    int i, refs;
    if (ring == NULL)
    {
        return;
    }
    keyring_mutex_lock(&ring->lock);
    refs = --ring->refs;
    keyring_mutex_unlock(&ring->lock);
    if (refs > 0)
    {
        return;
    }
    for (i = 0; i < ring->count; i++)
    {
        free(ring->entries[i].alias);
        /* drops the ring's reference; callers' references stay valid */
        EVP_PKEY_free(ring->entries[i].key);
    }
    free(ring->entries);
    keyring_mutex_destroy(&ring->lock);
    free(ring);
}

/* caller holds lock */
static keyring_entry *find(PINT_keyring *ring,
                           const unsigned char kid[PINT_SIG_KID_LEN])
{
    int i;
    for (i = 0; i < ring->count; i++)
    {
        if (memcmp(ring->entries[i].kid, kid, PINT_SIG_KID_LEN) == 0)
        {
            return &ring->entries[i];
        }
    }
    return NULL;
}

/* caller holds lock */
static keyring_entry *append(PINT_keyring *ring)
{
    keyring_entry *n;
    if (ring->count == ring->alloc)
    {
        int na = ring->alloc ? ring->alloc * 2 : 16;
        n = realloc(ring->entries, (size_t) na * sizeof(*n));
        if (n == NULL)
        {
            return NULL;
        }
        ring->entries = n;
        ring->alloc = na;
    }
    n = &ring->entries[ring->count++];
    memset(n, 0, sizeof(*n));
    return n;
}

int PINT_keyring_add(PINT_keyring *ring, const char *issuer, EVP_PKEY *key)
{
    unsigned char kid[PINT_SIG_KID_LEN];
    keyring_entry *e;
    const char *alias = NULL;
    char *dup = NULL;
    unsigned role;
    int ret;

    if (ring == NULL || key == NULL)
    {
        return PINT_SIG_EINVAL;
    }
    /* fail closed: every trusted key is bound to a named issuer */
    role = split_issuer(issuer, &alias);
    if (role == 0)
    {
        return PINT_SIG_EINVAL;
    }
    ret = PINT_sig_key_id(key, kid);
    if (ret != PINT_SIG_OK)
    {
        return ret;
    }
    dup = strdup(alias);
    if (dup == NULL)
    {
        return PINT_SIG_ENOMEM;
    }

    keyring_mutex_lock(&ring->lock);
    e = find(ring, kid);
    if (e && e->key)
    {
        /* same key again: fine (adding a role) if the alias agrees */
        if (e->alias && strcmp(e->alias, alias) == 0)
        {
            e->roles |= role;
            ret = PINT_SIG_OK;
        }
        else
        {
            ret = PINT_SIG_EISSUER;
        }
        keyring_mutex_unlock(&ring->lock);
        free(dup);
        return ret;
    }
    if (e == NULL)
    {
        e = append(ring);
        if (e == NULL)
        {
            keyring_mutex_unlock(&ring->lock);
            free(dup);
            return PINT_SIG_ENOMEM;
        }
        memcpy(e->kid, kid, PINT_SIG_KID_LEN);
    }
    /* e is new or a revocation-only placeholder */
    EVP_PKEY_up_ref(key);
    e->key = key;
    free(e->alias);
    e->alias = dup;
    e->roles = role;
    keyring_mutex_unlock(&ring->lock);
    return PINT_SIG_OK;
}

int PINT_keyring_revoke(PINT_keyring *ring,
                        const unsigned char kid[PINT_SIG_KID_LEN])
{
    keyring_entry *e;
    if (ring == NULL || kid == NULL)
    {
        return PINT_SIG_EINVAL;
    }
    keyring_mutex_lock(&ring->lock);
    e = find(ring, kid);
    if (e == NULL)
    {
        e = append(ring);
        if (e == NULL)
        {
            keyring_mutex_unlock(&ring->lock);
            return PINT_SIG_ENOMEM;
        }
        memcpy(e->kid, kid, PINT_SIG_KID_LEN);
    }
    e->revoked = 1;
    keyring_mutex_unlock(&ring->lock);
    return PINT_SIG_OK;
}

/* revoke the kids in list[0..len) (comma/space separated); *n counts them */
static int revoke_tokens(PINT_keyring *ring, const char *list, size_t len,
                         int *n)
{
    char tok[2 * PINT_SIG_KID_LEN + 2];
    unsigned char kid[PINT_SIG_KID_LEN];
    size_t p = 0, k;
    int ret;

    while (p < len)
    {
        while (p < len && (isspace((unsigned char) list[p]) || list[p] == ','))
        {
            p++;
        }
        if (p >= len)
        {
            break;
        }
        k = 0;
        while (p + k < len && !isspace((unsigned char) list[p + k]) &&
               list[p + k] != ',')
        {
            k++;
        }
        if (k != 2 * PINT_SIG_KID_LEN)
        {
            return PINT_SIG_EINVAL;
        }
        memcpy(tok, list + p, k);
        tok[k] = '\0';
        p += k;
        if (PINT_sig_kid_from_hex(tok, kid) != PINT_SIG_OK)
        {
            return PINT_SIG_EINVAL;
        }
        ret = PINT_keyring_revoke(ring, kid);
        if (ret != PINT_SIG_OK)
        {
            return ret;
        }
        (*n)++;
    }
    return PINT_SIG_OK;
}

int PINT_keyring_revoke_list(PINT_keyring *ring, const char *list)
{
    int n = 0;

    if (ring == NULL || list == NULL)
    {
        return PINT_SIG_EINVAL;
    }
    return revoke_tokens(ring, list, strlen(list), &n);
}

int PINT_keyring_revoke_text(PINT_keyring *ring, const char *text,
                             size_t len, int *count)
{
    size_t p = 0, eol, end;
    int n = 0, ret;

    if (count)
    {
        *count = 0;
    }
    if (ring == NULL || (text == NULL && len != 0))
    {
        return PINT_SIG_EINVAL;
    }
    if (len != 0 && memchr(text, '\0', len) != NULL)
    {
        return PINT_SIG_EINVAL;
    }
    while (p < len)
    {
        eol = p;
        while (eol < len && text[eol] != '\n')
        {
            eol++;
        }
        /* a comment runs to the end of the line */
        end = p;
        while (end < eol && text[end] != '#')
        {
            end++;
        }
        ret = revoke_tokens(ring, text + p, end - p, &n);
        if (ret != PINT_SIG_OK)
        {
            return ret;
        }
        p = eol + 1;
    }
    if (count)
    {
        *count = n;
    }
    return PINT_SIG_OK;
}

int PINT_keyring_revoke_file(PINT_keyring *ring, const char *path,
                             int *count)
{
    FILE *f;
    char *buf;
    size_t len = 0, got;
    int ret, err;

    if (count)
    {
        *count = 0;
    }
    if (ring == NULL || path == NULL || path[0] == '\0')
    {
        return PINT_SIG_EINVAL;
    }
    f = fopen(path, "rb");
    if (f == NULL)
    {
        return PINT_SIG_EIO;
    }
    buf = malloc(PINT_KEYRING_REVOKE_FILE_MAX + 1);
    if (buf == NULL)
    {
        fclose(f);
        return PINT_SIG_ENOMEM;
    }
    while (len <= PINT_KEYRING_REVOKE_FILE_MAX)
    {
        got = fread(buf + len, 1, PINT_KEYRING_REVOKE_FILE_MAX + 1 - len, f);
        if (got == 0)
        {
            break;
        }
        len += got;
    }
    if (ferror(f))
    {
        err = errno ? errno : EIO;
        fclose(f);
        free(buf);
        errno = err;
        return PINT_SIG_EIO;
    }
    fclose(f);
    if (len > PINT_KEYRING_REVOKE_FILE_MAX)
    {
        free(buf);
        return PINT_SIG_ETOOBIG;
    }
    ret = PINT_keyring_revoke_text(ring, buf, len, count);
    free(buf);
    return ret;
}

int PINT_keyring_is_revoked(PINT_keyring *ring,
                            const unsigned char kid[PINT_SIG_KID_LEN])
{
    keyring_entry *e;
    int r;
    if (ring == NULL || kid == NULL)
    {
        return 0;
    }
    keyring_mutex_lock(&ring->lock);
    e = find(ring, kid);
    r = e ? e->revoked : 0;
    keyring_mutex_unlock(&ring->lock);
    return r;
}

EVP_PKEY *PINT_keyring_lookup(PINT_keyring *ring,
                              const unsigned char kid[PINT_SIG_KID_LEN],
                              const char *issuer, unsigned *roles_out,
                              int *err)
{
    keyring_entry *e;
    EVP_PKEY *key = NULL;
    const char *alias = NULL;
    unsigned role = 0;
    int ret;

    if (roles_out)
    {
        *roles_out = 0;
    }
    if (ring == NULL || kid == NULL)
    {
        ret = PINT_SIG_EINVAL;
        goto out;
    }
    if (issuer != NULL)
    {
        role = split_issuer(issuer, &alias);
        if (role == 0)
        {
            /* an empty issuer never matches anything */
            ret = PINT_SIG_EISSUER;
            goto out;
        }
    }
    keyring_mutex_lock(&ring->lock);
    e = find(ring, kid);
    if (e == NULL || e->key == NULL)
    {
        ret = (e && e->revoked) ? PINT_SIG_EREVOKED : PINT_SIG_EUNKNOWNKID;
    }
    else if (e->revoked)
    {
        ret = PINT_SIG_EREVOKED;
    }
    else if (issuer != NULL && !bound_to(e, role, alias))
    {
        ret = PINT_SIG_EISSUER;
    }
    else
    {
        EVP_PKEY_up_ref(e->key);
        key = e->key;
        if (roles_out)
        {
            *roles_out = e->roles;
        }
        ret = PINT_SIG_OK;
    }
    keyring_mutex_unlock(&ring->lock);
out:
    if (err)
    {
        *err = ret;
    }
    return key;
}

EVP_PKEY *PINT_keyring_by_issuer(PINT_keyring *ring, const char *issuer,
                                 int idx)
{
    EVP_PKEY *key = NULL;
    const char *alias = NULL;
    unsigned role;
    int i, seen = 0;

    role = split_issuer(issuer, &alias);
    if (ring == NULL || role == 0 || idx < 0)
    {
        return NULL;
    }
    keyring_mutex_lock(&ring->lock);
    for (i = 0; i < ring->count; i++)
    {
        keyring_entry *e = &ring->entries[i];
        if (e->key && !e->revoked && bound_to(e, role, alias))
        {
            if (seen++ == idx)
            {
                EVP_PKEY_up_ref(e->key);
                key = e->key;
                break;
            }
        }
    }
    keyring_mutex_unlock(&ring->lock);
    return key;
}

int PINT_keyring_has_issuer(PINT_keyring *ring, const char *issuer)
{
    EVP_PKEY *key = PINT_keyring_by_issuer(ring, issuer, 0);
    if (key == NULL)
    {
        return 0;
    }
    EVP_PKEY_free(key);
    return 1;
}

unsigned PINT_keyring_roles(PINT_keyring *ring,
                            const unsigned char kid[PINT_SIG_KID_LEN])
{
    keyring_entry *e;
    unsigned r = 0;
    if (ring == NULL || kid == NULL)
    {
        return 0;
    }
    keyring_mutex_lock(&ring->lock);
    e = find(ring, kid);
    if (e && e->key)
    {
        r = e->roles;
    }
    keyring_mutex_unlock(&ring->lock);
    return r;
}

int PINT_keyring_count(PINT_keyring *ring)
{
    int i, n = 0;
    if (ring == NULL)
    {
        return 0;
    }
    keyring_mutex_lock(&ring->lock);
    for (i = 0; i < ring->count; i++)
    {
        if (ring->entries[i].key)
        {
            n++;
        }
    }
    keyring_mutex_unlock(&ring->lock);
    return n;
}

typedef struct
{
    unsigned char kid[PINT_SIG_KID_LEN];
    int has_key;
    int revoked;
} keyring_snap;

int PINT_keyring_foreach(PINT_keyring *ring, PINT_keyring_foreach_fn fn,
                         void *arg)
{
    keyring_snap *snap = NULL;
    int i, n;
    if (ring == NULL || fn == NULL)
    {
        return 0;
    }
    keyring_mutex_lock(&ring->lock);
    n = ring->count;
    if (n > 0)
    {
        snap = malloc((size_t) n * sizeof(*snap));
        if (snap == NULL)
        {
            keyring_mutex_unlock(&ring->lock);
            return PINT_SIG_ENOMEM;
        }
        for (i = 0; i < n; i++)
        {
            memcpy(snap[i].kid, ring->entries[i].kid, PINT_SIG_KID_LEN);
            snap[i].has_key = ring->entries[i].key != NULL;
            snap[i].revoked = ring->entries[i].revoked;
        }
    }
    keyring_mutex_unlock(&ring->lock);
    for (i = 0; i < n; i++)
    {
        if (fn(snap[i].kid, snap[i].has_key, snap[i].revoked, arg) != 0)
        {
            i++;
            break;
        }
    }
    free(snap);
    return i;
}

/*
 * Local variables:
 *  c-indent-level: 4
 *  c-basic-offset: 4
 * End:
 *
 * vim: ts=8 sts=4 sw=4 expandtab
 */
