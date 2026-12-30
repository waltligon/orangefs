/*
 * (C) 2013 Clemson University and Omnibond Systems LLC
 *
 * Credential cache functions
 *
 * See COPYING in top-level directory.
 */

#include "pvfs2-config.h"

#ifdef ENABLE_CREDCACHE

#include <stdlib.h>
#ifdef HAVE_MALLOC_H
#include <malloc.h>
#endif
#include <string.h>

#include "credcache.h"
#include "security-util.h"
#include "server-config.h"
#include "pint-util.h"
#include "murmur3.h"
#include "gossip.h"
#include "pvfs2-debug.h"
#include "server-config-mgr.h"

/* error-checking macros */
#define CHECK_RET(__err)    if ((__err)) return (__err)

#define CHECK_NULL_RET_NULL(__val)    if ((__val) == NULL) return NULL
                                           
/* global variables */
seccache_t * credcache = NULL;

/* credential cache methods */
static void PINT_credcache_set_expired(seccache_entry_t *entry,
                                       PVFS_time timeout);
static uint16_t PINT_credcache_get_index(void *data,
                                         uint64_t hash_limit);
static int PINT_credcache_compare(void *data, 
                                  void *entry);
static void PINT_credcache_cleanup(void *entry);
static void PINT_credcache_debug(const char * prefix, 
                                 void *data);

/* credential cache helper functions */

static seccache_methods_t credcache_methods = {
    PINT_seccache_expired_default,
    PINT_credcache_set_expired,
    PINT_credcache_get_index,
    PINT_credcache_compare,
    PINT_credcache_cleanup,
    PINT_credcache_debug
};
/* END of internal-only credential cache functions */

/* PINT_credcache_set_expired 
 * Set expiration of entry based on credential expiration stored in 
 * credcache data
 */
static void PINT_credcache_set_expired(seccache_entry_t *entry,
                                       PVFS_time timeout)
{    
    PVFS_credential *cred = (PVFS_credential *) entry->data;

    /* set expiration to now + supplied timeout */
    entry->expiration = time(NULL) + timeout;

    /* do not set expiration past credential timeout */
    if (cred->timeout < entry->expiration)
    {
        entry->expiration = cred->timeout;
    }
}

/*****************************************************************************/
/** PINT_credcache_get_index
 * Determine the hash table index based on credential subject.
 * Returns index of hash table.
 */
static uint16_t PINT_credcache_get_index(void *data,
                                         uint64_t hash_limit)
{    
    uint32_t seed = 42;
    uint64_t hash1[2] = { 0, 0};
    uint64_t hash2[2] = { 0, 0};
    uint16_t index = 0;
    PVFS_credential *cred = (PVFS_credential *) data;

    /*** Hash credential fields ***/
    MurmurHash3_x64_128((const void *) cred->issuer,
        strlen(cred->issuer), seed, hash2);
    hash1[0] += hash2[0];
    hash1[1] += hash2[1];

    MurmurHash3_x64_128((const void *) cred->signature,
        cred->sig_size, seed, hash2);
    hash1[0] += hash2[0];
    hash1[1] += hash2[1];

    index = (uint16_t) (hash1[0] % hash_limit);

    return index;
}

/** PINT_credcache_compare
 * Compare a presented credential with a cached (previously verified) one.
 *
 * A cache hit lets the server skip signature verification, so every field
 * covered by the signature (userid, groups, issuer, timeout) must match in
 * addition to the signature bytes themselves; in certificate mode the
 * attached certificate must match too.  Matching on the signature alone
 * would let a client pair a cached signature with a different uid/group
 * list and be accepted without verification.
 *
 * Returns 0 if the credentials are identical, nonzero otherwise.
 */
static int PINT_credcache_compare(void *data,
                                  void *entry)
{
    seccache_entry_t *pentry = (seccache_entry_t *) entry;
    PVFS_credential *kcred, *ecred;

    /* ignore chain end marker */
    if (pentry->data == NULL)
    {
        return 1;
    }

    ecred = (PVFS_credential *) pentry->data;
    kcred = (PVFS_credential *) data;

    /* if both sig_sizes are 0, they're null credentials */
    if (kcred->sig_size == 0 && ecred->sig_size == 0)
    {
        return 0;
    }
    /* sizes don't match -- shouldn't happen */
    else if (kcred->sig_size != ecred->sig_size)
    {
        gossip_err("Warning: credential cache: signature size mismatch "
                   "(key: %d   entry: %d)\n", kcred->sig_size, ecred->sig_size);
        return 1;
    }

    /* compare signatures */
    if (memcmp(kcred->signature, ecred->signature, kcred->sig_size) != 0)
    {
        return 1;
    }

    /* compare every signed field */
    if (kcred->userid != ecred->userid ||
        kcred->timeout != ecred->timeout ||
        kcred->num_groups != ecred->num_groups)
    {
        return 1;
    }
    if (kcred->num_groups > 0 &&
        (kcred->group_array == NULL || ecred->group_array == NULL ||
         memcmp(kcred->group_array, ecred->group_array,
                kcred->num_groups * sizeof(PVFS_gid)) != 0))
    {
        return 1;
    }
    if ((kcred->issuer == NULL) != (ecred->issuer == NULL) ||
        (kcred->issuer != NULL && strcmp(kcred->issuer, ecred->issuer) != 0))
    {
        return 1;
    }

    /* the certificate supplies the verification key in cert mode */
    if (kcred->certificate.buf_size != ecred->certificate.buf_size)
    {
        return 1;
    }
    if (kcred->certificate.buf_size > 0 &&
        (kcred->certificate.buf == NULL || ecred->certificate.buf == NULL ||
         memcmp(kcred->certificate.buf, ecred->certificate.buf,
                kcred->certificate.buf_size) != 0))
    {
        return 1;
    }

    return 0;
}

/** PINT_credcache_cleanup()
 *  Frees credential
 */
static void PINT_credcache_cleanup(void *entry)
{
    if (entry != NULL)
    {
        if (((seccache_entry_t *)entry)->data != NULL)
        {
            PINT_cleanup_credential((PVFS_credential *) 
                                    ((seccache_entry_t *)entry)->data);
            free(((seccache_entry_t *)entry)->data);
        }
        free(entry);
        entry = NULL;
    }
}

/* PINT_credcache_debug
 *
 * Outputs the subject of a credential.
 * prefix should typically be "caching" or "removing".
 */
static void PINT_credcache_debug(const char * prefix,
                                 void *data)
{
    PVFS_credential *cred = (PVFS_credential *) data;
    int i, buf_left, count;
    char group_buf[512], temp_buf[16];

    gossip_debug(GOSSIP_SECCACHE_DEBUG, "%s credential:\n", prefix);
    gossip_debug(GOSSIP_SECCACHE_DEBUG, "\tissuer: %s\n", cred->issuer);
    gossip_debug(GOSSIP_SECCACHE_DEBUG, "\tuserid: %u\n", cred->userid);
    /* output groups */
    for (i = 0, group_buf[0] = '\0', buf_left = 512; i < cred->num_groups; i++)
    {
        count = sprintf(temp_buf, "%u ", cred->group_array[i]);
        if (count > buf_left)
        {
            break;
        }
        strcat(group_buf, temp_buf);
        buf_left -= count;
    }
    gossip_debug(GOSSIP_SECCACHE_DEBUG, "\tgroups: %s\n", group_buf);
    gossip_debug(GOSSIP_SECCACHE_DEBUG, "\tsig_size: %u\n", cred->sig_size);
    gossip_debug(GOSSIP_SECCACHE_DEBUG, "\tsignature: %s\n",
                 PINT_util_bytes2str(cred->signature, temp_buf, 4));
    gossip_debug(GOSSIP_SECCACHE_DEBUG, "\ttimeout: %d\n", 
                 (int) cred->timeout);
#ifdef ENABLE_SECURITY_CERT
    gossip_debug(GOSSIP_SECCACHE_DEBUG, "\tcertificate.buf_size: %u\n",
                 cred->certificate.buf_size);
    gossip_debug(GOSSIP_SECCACHE_DEBUG, "\tcertificate.buf: %s\n",
                 PINT_util_bytes2str(cred->certificate.buf, temp_buf, 4));
#endif
}

/** Initializes the credential cache.
 * Returns 0 on success.
 * Returns negative PVFS_error on failure.
 */
int PINT_credcache_init(void)
{
    struct server_configuration_s *config = PINT_server_config_mgr_get_config();

    gossip_debug(GOSSIP_SECURITY_DEBUG, "Initializing credential cache...\n");

    credcache = PINT_seccache_new("Credential", &credcache_methods, 0);
    if (credcache == NULL)
    {
        return -PVFS_ENOMEM;
    }

    /* Set timeout */
    PINT_seccache_set(credcache, SECCACHE_TIMEOUT, config->credcache_timeout);

    return 0;
}


/** Releases resources used by the credential cache.
 * Returns 0 on success.
 * Returns negative PVFS_error on failure.
 */
int PINT_credcache_finalize(void)
{
    gossip_debug(GOSSIP_SECURITY_DEBUG, "Finalizing credential cache...\n");

    PINT_seccache_cleanup(credcache);

    return 0;
}


/** Lookup
 * Returns pointer to credential cache entry on success.
 * Returns NULL on failure.
 */
seccache_entry_t * PINT_credcache_lookup(PVFS_credential *cred)
{
    struct server_configuration_s *config =
        PINT_server_config_mgr_get_config();
    seccache_entry_t *entry;

    entry = PINT_seccache_lookup(credcache, cred);

    /* a hit skips verification, so the signing key must still be trusted:
     * a kid revoked since the credential was cached is an immediate miss */
    if (entry != NULL)
    {
        credcache_data_t *d = (credcache_data_t *) entry->data;
        if (d->has_kid && PINT_seccache_kid_revoked(d->kid))
        {
            gossip_debug(GOSSIP_SECCACHE_DEBUG, "%s: cached credential "
                         "signed by a revoked key\n", __func__);
            PINT_seccache_remove(credcache, entry);
            return NULL;
        }
    }

    /* a hit skips verification, so it must not outlive the credential */
    if (entry != NULL && (config == NULL || !config->bypass_timeout_check) &&
        PINT_util_get_current_time() > cred->timeout)
    {
        gossip_debug(GOSSIP_SECCACHE_DEBUG, "%s: cached credential "
                     "expired\n", __func__);
        return NULL;
    }

    return entry;
}

/** PINT_credcache_insert
 * Inserts 'cred' into the credential cache.
 * Returns 0 on success; otherwise returns -PVFS_error.
 */
int PINT_credcache_insert(const PVFS_credential *cred)
{
    PVFS_credential *cachecred;
    credcache_data_t *d = NULL;
    int ret = 0;

    cachecred = PINT_dup_credential(cred);
    if (cachecred == NULL)
    {
        ret = -PVFS_ENOMEM;
    }
    else
    {
        d = (credcache_data_t *) calloc(1, sizeof(*d));
        if (d == NULL)
        {
            PINT_cleanup_credential(cachecred);
            ret = -PVFS_ENOMEM;
        }
        else
        {
            d->cred = *cachecred;
            d->has_kid = PINT_seccache_sig_kid(cred->signature,
                                               cred->sig_size, d->kid);
        }
        free(cachecred);
    }

    if (ret == 0)
    {
        ret = PINT_seccache_insert(credcache, d, sizeof(*d));
        if (ret != 0)
        {
            PINT_cleanup_credential(&d->cred);
            free(d);
        }
    }

    if (ret != 0)
    {
        PVFS_perror_gossip("PINT_credcache_insert: insert failed", ret);
    }

    return ret;
}

static int credcache_kid_match(void *arg, void *entry)
{
    seccache_entry_t *e = (seccache_entry_t *) entry;
    credcache_data_t *d;
    if (e == NULL || e->data == NULL)
    {
        return 1;
    }
    d = (credcache_data_t *) e->data;
    return !(d->has_kid && memcmp(d->kid, arg, SECCACHE_KID_LEN) == 0);
}

/** PINT_credcache_purge_by_kid
 * Removes every credential signed with kid (e.g. after revocation).
 * Returns the number of entries removed.
 */
int PINT_credcache_purge_by_kid(const unsigned char *kid)
{
    if (kid == NULL)
    {
        return -PVFS_EINVAL;
    }
    return PINT_seccache_purge(credcache, credcache_kid_match, (void *) kid);
}

static int credcache_match_all(void *arg, void *entry)
{
    seccache_entry_t *e = (seccache_entry_t *) entry;
    (void) arg;
    /* keep each chain's placeholder entry (no data) */
    return (e == NULL || e->data == NULL);
}

/** PINT_credcache_purge_all
 * Removes every entry (e.g. after the CA trust store changed).
 * Returns the number of entries removed.
 */
int PINT_credcache_purge_all(void)
{
    if (credcache == NULL)
    {
        return 0;
    }
    return PINT_seccache_purge(credcache, credcache_match_all, NULL);
}

#endif /* ENABLE_CREDCACHE */
