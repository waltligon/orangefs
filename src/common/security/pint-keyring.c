/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * kid-indexed public key ring; see pint-keyring.h.
 */
#include <stdlib.h>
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
    char *issuer;
    EVP_PKEY *key;      /* NULL for a revocation-only entry */
    int revoked;
} keyring_entry;

struct PINT_keyring
{
    keyring_mutex_t lock;
    keyring_entry *entries;
    int count;
    int alloc;
};

PINT_keyring *PINT_keyring_new(void)
{
    PINT_keyring *ring = calloc(1, sizeof(*ring));
    if (ring)
    {
        keyring_mutex_init(&ring->lock);
    }
    return ring;
}

void PINT_keyring_free(PINT_keyring *ring)
{
    int i;
    if (ring == NULL)
    {
        return;
    }
    for (i = 0; i < ring->count; i++)
    {
        free(ring->entries[i].issuer);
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
    char *iss = NULL;
    int ret;

    if (ring == NULL || key == NULL)
    {
        return PINT_SIG_EINVAL;
    }
    ret = PINT_sig_key_id(key, kid);
    if (ret != PINT_SIG_OK)
    {
        return ret;
    }
    if (issuer)
    {
        iss = strdup(issuer);
        if (iss == NULL)
        {
            return PINT_SIG_ENOMEM;
        }
    }

    keyring_mutex_lock(&ring->lock);
    e = find(ring, kid);
    if (e && e->key)
    {
        /* same key again: fine if the binding agrees */
        if ((e->issuer == NULL && iss == NULL) ||
            (e->issuer && iss && strcmp(e->issuer, iss) == 0))
        {
            ret = PINT_SIG_OK;
        }
        else
        {
            ret = PINT_SIG_EISSUER;
        }
        keyring_mutex_unlock(&ring->lock);
        free(iss);
        return ret;
    }
    if (e == NULL)
    {
        e = append(ring);
        if (e == NULL)
        {
            keyring_mutex_unlock(&ring->lock);
            free(iss);
            return PINT_SIG_ENOMEM;
        }
        memcpy(e->kid, kid, PINT_SIG_KID_LEN);
    }
    /* e is new or a revocation-only placeholder */
    EVP_PKEY_up_ref(key);
    e->key = key;
    e->issuer = iss;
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

int PINT_keyring_revoke_list(PINT_keyring *ring, const char *list)
{
    char tok[2 * PINT_SIG_KID_LEN + 2];
    unsigned char kid[PINT_SIG_KID_LEN];
    const char *p = list;
    size_t n;
    int ret;

    if (ring == NULL || list == NULL)
    {
        return PINT_SIG_EINVAL;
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
        if (n != 2 * PINT_SIG_KID_LEN)
        {
            return PINT_SIG_EINVAL;
        }
        memcpy(tok, p, n);
        tok[n] = '\0';
        p += n;
        if (PINT_sig_kid_from_hex(tok, kid) != PINT_SIG_OK)
        {
            return PINT_SIG_EINVAL;
        }
        ret = PINT_keyring_revoke(ring, kid);
        if (ret != PINT_SIG_OK)
        {
            return ret;
        }
    }
    return PINT_SIG_OK;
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
                              const char **issuer_out, int *revoked)
{
    keyring_entry *e;
    EVP_PKEY *key = NULL;

    if (revoked)
    {
        *revoked = 0;
    }
    if (issuer_out)
    {
        *issuer_out = NULL;
    }
    if (ring == NULL || kid == NULL)
    {
        return NULL;
    }
    keyring_mutex_lock(&ring->lock);
    e = find(ring, kid);
    if (e && e->key)
    {
        key = e->key;
        if (issuer_out)
        {
            *issuer_out = e->issuer;
        }
        if (revoked)
        {
            *revoked = e->revoked;
        }
    }
    keyring_mutex_unlock(&ring->lock);
    /* keys are only released by PINT_keyring_free */
    return key;
}

EVP_PKEY *PINT_keyring_by_issuer(PINT_keyring *ring, const char *issuer,
                                 int idx)
{
    EVP_PKEY *key = NULL;
    int i, seen = 0;

    if (ring == NULL || issuer == NULL || idx < 0)
    {
        return NULL;
    }
    keyring_mutex_lock(&ring->lock);
    for (i = 0; i < ring->count; i++)
    {
        keyring_entry *e = &ring->entries[i];
        if (e->key && !e->revoked && e->issuer &&
            strcmp(e->issuer, issuer) == 0)
        {
            if (seen++ == idx)
            {
                key = e->key;
                break;
            }
        }
    }
    keyring_mutex_unlock(&ring->lock);
    return key;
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

/*
 * Local variables:
 *  c-indent-level: 4
 *  c-basic-offset: 4
 * End:
 *
 * vim: ts=8 sts=4 sw=4 expandtab
 */
