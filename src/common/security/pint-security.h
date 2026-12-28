/* 
 * (C) 2009 Clemson University and The University of Chicago 
 *
 * See COPYING in top-level directory.
 */

#ifndef _PINT_SECURITY_H_
#define _PINT_SECURITY_H_

#include "pvfs2-config.h"
#include "pvfs2-types.h"


/* POSIX-style execute permission */
#define PINT_CAP_EXEC         (1 << 0)
/* POSIX-style write permission */
#define PINT_CAP_WRITE        (1 << 1)
/* POSIX-style read permission */
#define PINT_CAP_READ         (1 << 2)
/* permission to set attributes on a handle */
#define PINT_CAP_SETATTR      (1 << 3)
/* permission to create new object */
#define PINT_CAP_CREATE       (1 << 4)
/* permission to perform administrative-level functions */
#define PINT_CAP_ADMIN        (1 << 5)
/* permission to remove an object */
#define PINT_CAP_REMOVE       (1 << 6)
/* permission to create multiple new objects */
#define PINT_CAP_BATCH_CREATE (1 << 7)
/* permission to remove multiple objects */
#define PINT_CAP_BATCH_REMOVE (1 << 8)

/* Clock skew tolerated between servers (seconds).  A capability whose
 * timeout lies further in the future than CapabilityTimeoutSecs plus this
 * allowance is rejected, so even a stolen server key cannot mint a
 * long-lived capability. */
#ifndef PINT_SECURITY_CLOCK_SKEW
#define PINT_SECURITY_CLOCK_SKEW 300
#endif

#ifdef WIN32
#define PINT_SECURITY_CHECK(rc, label, format, ...) \
    do { \
        if ((rc) != 0) \
        { \
            gossip_err("%s: " format, __func__, __VA_ARGS__); \
            PINT_security_error(__func__, (rc)); \
            goto label; \
        } \
    } while (0)

#define PINT_SECURITY_CHECK_RET(rc, format, ...) \
    do { \
        if ((rc) != 0) \
        { \
            gossip_err("%s: " format, __func__, __VA_ARGS__); \
            PINT_security_error(__func__, (rc)); \
            return (rc); \
        } \
    } while (0)

#define PINT_SECURITY_CHECK_NULL(ptr, label, format, ...) \
    do { \
        if ((ptr) == NULL) \
        { \
            gossip_err("%s: " format, __func__, __VA_ARGS__); \
            PINT_security_error(__func__, -PVFS_ESECURITY); \
            goto label; \
        } \
    } while (0)

#define PINT_SECURITY_CHECK_NULL_RET(ptr, format, ...) \
    do { \
        if ((ptr) == NULL) \
        { \
            gossip_err("%s: " format, __func__, __VA_ARGS__); \
            PINT_security_error(__func__, -PVFS_ESECURITY); \
            return -PVFS_ESECURITY; \
        } \
    } while (0)
#else
#define PINT_SECURITY_CHECK(rc, label, format, f...) \
    do { \
        if ((rc) != 0) \
        { \
            gossip_err("%s: " format, __func__, ##f); \
            PINT_security_error(__func__, (rc)); \
            goto label; \
        } \
    } while (0)

#define PINT_SECURITY_CHECK_RET(rc, format, f...) \
    do { \
        if ((rc) != 0) \
        { \
            gossip_err("%s: " format, __func__, ##f); \
            PINT_security_error(__func__, (rc)); \
            return (rc); \
        } \
    } while (0)

#define PINT_SECURITY_CHECK_NULL(ptr, label, format, f...) \
    do { \
        if ((ptr) == NULL) \
        { \
            gossip_err("%s: " format, __func__, ##f); \
            PINT_security_error(__func__, -PVFS_ESECURITY); \
            goto label; \
        } \
    } while (0)

#define PINT_SECURITY_CHECK_NULL_RET(ptr, format, f...) \
    do { \
        if ((ptr) == NULL) \
        { \
            gossip_err("%s: " format, __func__, ##f); \
            PINT_security_error(__func__, -PVFS_ESECURITY); \
            return -PVFS_ESECURITY; \
        } \
    } while (0)
#endif

#ifdef WIN32
#define PINT_SECURITY_ERROR(rc, format, ...) \
    do { \
        gossip_err("%s: " format, __func__, __VA_ARGS__); \
        PINT_security_error(__func__, (rc)); \
    } while (0)
#else
#define PINT_SECURITY_ERROR(rc, format, f...) \
    do { \
        gossip_err("%s: " format, __func__, ##f); \
        PINT_security_error(__func__, (rc)); \
    } while (0)
#endif

int PINT_security_initialize(void);

int PINT_security_finalize(void);

#if defined(ENABLE_SECURITY_KEY) || defined(ENABLE_SECURITY_CERT)
struct server_configuration_s;
/* SIGHUP live reload of trust store, revocation, AdminIssuers and policy;
 * see pint-security.c.  Never call from a signal handler. */
int PINT_security_reload(struct server_configuration_s *newcfg);
#endif

#ifdef ENABLE_CERTCACHE
int PINT_security_cache_ca_cert(void);
#endif

int PINT_init_capability(PVFS_capability *cap);

int PINT_sign_capability(PVFS_capability *cap,PVFS_time *force_timeout);

int PINT_verify_capability(const PVFS_capability *cap);

int PINT_server_to_server_capability(PVFS_capability *capability,
                                     PVFS_fs_id fs_id,
                                     int num_handles,
                                     PVFS_handle *handle_array);

int PINT_init_credential(PVFS_credential *cred);

int PINT_sign_credential(PVFS_credential *cred);

int PINT_verify_credential(const PVFS_credential *cred);

/* Issuer-scoped administration (server, key and certificate modes).
 *
 * uid 0 is only root -- and so only receives PINT_CAP_ADMIN and bypasses
 * permission checks -- when the credential comes from an admin issuer:
 *   - "S:<alias>" of a server of this file system;
 *   - with AdminIssuers set: an issuer (key mode) or certificate subject
 *     DN (certificate mode) matching the list ("S:*", "C:*" and other
 *     trailing-'*' prefixes allowed);
 *   - without AdminIssuers: any issuer with a key in the local KeyStore
 *     (key mode), or any certificate that chains to the local CA
 *     (certificate mode), which keeps single-organization setups as
 *     before.
 * Any other issuer is root squashed (uid 0 and gid 0 become 65534).
 *
 * PINT_security_cred_is_admin returns 1 for an admin issuer, else 0.
 * PINT_security_squash_non_admin applies the squash to mapped ids and
 * returns 1 if it changed them. */
int PINT_security_cred_is_admin(const PVFS_credential *cred);
int PINT_security_squash_non_admin(const PVFS_credential *cred,
                                   PVFS_uid *uid, uint32_t num_groups,
                                   PVFS_gid *group_array);

void PINT_security_error(const char *prefix, 
                         int err);

#endif /* _PINT_SECURITY_H_ */

/*
 * Local variables:
 *  c-indent-level: 4
 *  c-basic-offset: 4
 * End:
 *
 * vim: ts=8 sts=4 sw=4 expandtab
 */
