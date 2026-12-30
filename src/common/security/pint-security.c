/* 
 * (C) 2009 Clemson University and The University of Chicago 
 *
 * See COPYING in top-level directory.
 */

#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <ctype.h>
#include <sys/types.h>
#include <unistd.h>
#include <pwd.h>
#include <grp.h>
#include <regex.h>
#include <errno.h>
#include <limits.h>
#ifndef HOST_NAME_MAX
#define HOST_NAME_MAX 255
#endif

#include <openssl/conf.h>
#include <openssl/crypto.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/pem.h>
#include <openssl/x509.h>

/* leave pvfs2-config.h first */
#include "pvfs2-config.h"

#include "pvfs2.h"
#include "pvfs2-types.h"
#include "pint-eattr.h"
#include "pvfs2-req-proto.h"
#include "pvfs2-internal.h"
#include "gossip.h"
#include "gen-locks.h"
#include "server-config.h"
#include "pint-cached-config.h"
#include "pint-util.h"

#include "pint-security.h"
#include "security-hash.h"
#include "security-util.h"
#include "server-config-mgr.h"
#include "pint-crypto-agile.h"
#include "pint-keyring.h"
#include "pint-security-policy.h"
#include "pint-issuer-policy.h"
#include "pint-openssl-compat.h"
#ifdef ENABLE_CREDCACHE
#include "credcache.h"
#endif
#ifdef ENABLE_CAPCACHE
#include "capcache.h"
#endif

#ifdef ENABLE_SECURITY_CERT
#include "pint-cert.h"
#include "cert-util.h"
#include "pint-ldap-map.h"
#ifdef ENABLE_CERTCACHE
#include "certcache.h"
#endif
#endif

static gen_mutex_t security_init_mutex = GEN_MUTEX_INITIALIZER;
#if OPENSSL_VERSION_NUMBER < 0x10100000L
static gen_mutex_t *openssl_mutexes = NULL;
#endif
static int security_init_status = 0;

#ifdef ENABLE_SECURITY_CERT
/* CA public key - used for encryption */
EVP_PKEY *security_pubkey;

/* CA cert: the first certificate of the TrustStore (CAFile) bundle */
X509 *ca_cert = NULL;

/* every certificate of the live TrustStore (CAFile) bundle; used to tell
 * whether a SIGHUP reload changed the trusted CAs */
static STACK_OF(X509) *trust_ca_certs = NULL;
#endif
/* private key used for signing */
EVP_PKEY *security_privkey = NULL;

#ifdef ENABLE_SECURITY_CERT
/* CA private key used to issue user certificates (CAKeyFile, or ServerKey
 * when it is the CA key); NULL if this server cannot issue certificates */
EVP_PKEY *security_ca_privkey = NULL;

/* 1 when capabilities are verified against per-server keys from KeyStore
 * rather than the CA public key */
static int cert_mode_server_keys = 0;
#endif


#if OPENSSL_VERSION_NUMBER < 0x10100000L
struct CRYPTO_dynlock_value
{
    gen_mutex_t mutex;
};



/* thread-safe OpenSSL helper functions */
static int setup_threading(void);
static void cleanup_threading(void);

/* OpenSSL 1.0 allows thread id to be either long or a pointer  */
/* OpenSSl 1.1 does not use threadid callback functions anymore */
#if OPENSSL_VERSION_NUMBER & 0x10000000L
#   ifndef CRYPTO_THREADID_set_callback
#          define PVFS_OPENSSL_USE_THREADID
#          define CRYPTO_SET_ID_CALLBACK    CRYPTO_THREADID_set_callback
#          define ID_FUNCTION               threadid_function
           static void threadid_function(CRYPTO_THREADID *);
#   endif
#else
#   define CRYPTO_SET_ID_CALLBACK    CRYPTO_set_id_callback
#   define ID_FUNCTION               id_function
    static unsigned long id_function(void);
#endif

#ifndef CRYPTO_set_locking_callback
static void locking_function(int, int, const char*, int);
#endif

#ifndef CRYPTO_set_dynlock_create_callback
static struct CRYPTO_dynlock_value *dyn_create_function(const char*, int);
#endif

#ifndef CRYPTO_set_dynlock_lock_callback
static void dyn_lock_function(int, struct CRYPTO_dynlock_value*, const char*,
                              int);
#endif

#ifndef CRYPTO_set_dynlock_destroy_callback
static void dyn_destroy_function(struct CRYPTO_dynlock_value*, const char*,
                                 int);
#endif

#else
/* OpenSSL >= 1.1 is thread safe without application callbacks */
static int setup_threading(void) { return 0; }
static void cleanup_threading(void) { }
#endif

#ifdef ENABLE_SECURITY_KEY
static int load_private_key(const char*);
#endif
#if defined(ENABLE_SECURITY_KEY) || defined(ENABLE_SECURITY_CERT)
static int load_public_keys(const char*, PINT_keyring*);
#endif
#ifdef ENABLE_SECURITY_CERT
static int cert_mode_init_keys(const struct server_configuration_s *config);
#endif

/*  PINT_security_initialize    
 *
 *  Initializes the security module
 *    
 *  returns PVFS_EALREADY if already initialized
 *  returns PVFS_EIO if key file is missing or invalid
 *  returns 0 on success
 */
int PINT_security_initialize(void)
{
    const struct server_configuration_s *config = PINT_server_config_mgr_get_config();
    int ret;
#ifdef ENABLE_SECURITY_KEY
    PINT_llist_p host_aliases;
    host_alias_s *host_alias;
    char buf[HOST_NAME_MAX+2];
#endif

    gen_mutex_lock(&security_init_mutex);
    if (security_init_status)
    {
        gen_mutex_unlock(&security_init_mutex);
        return -PVFS_EALREADY;
    }

    ret = setup_threading();
    if (ret < 0)
    {
        gen_mutex_unlock(&security_init_mutex);
        return ret;
    }

    PINT_OPENSSL_INIT();

    ret = SECURITY_hash_initialize();
    if (ret < 0)
    {
        PINT_OPENSSL_CLEANUP();
        cleanup_threading();
        gen_mutex_unlock(&security_init_mutex);
        return ret;
    }    

    /* check for ServerKey */
    PINT_SECURITY_CHECK_NULL(config->serverkey_path, init_error,
                             "ServerKey not defined in configuration file... "
                             "aborting\n");

#ifdef ENABLE_SECURITY_KEY

    PINT_SECURITY_CHECK_NULL(config->keystore_path, init_error,
                             "Keystore not defined in configuration file... "
                             "aborting\n");

    security_privkey = EVP_PKEY_new();
    ret = load_private_key(config->serverkey_path);
    if (ret < 0)
    {
        SECURITY_hash_finalize();
        PINT_OPENSSL_CLEANUP();
        cleanup_threading();
        gen_mutex_unlock(&security_init_mutex);
        return -PVFS_EIO;
    }

    ret = PINT_security_policy_init(config, security_privkey);
    if (ret < 0)
    {
        EVP_PKEY_free(security_privkey);
        security_privkey = NULL;
        SECURITY_hash_finalize();
        PINT_OPENSSL_CLEANUP();
        cleanup_threading();
        gen_mutex_unlock(&security_init_mutex);
        return -PVFS_ESECURITY;
    }

    ret = load_public_keys(config->keystore_path, NULL);
    if (ret < 0)
    {
        PINT_security_policy_finalize();
        EVP_PKEY_free(security_privkey);
        SECURITY_hash_finalize();
        PINT_OPENSSL_CLEANUP();
        cleanup_threading();
        gen_mutex_unlock(&security_init_mutex);
        return -PVFS_EIO;
    }

    host_aliases = config->host_aliases;
    while (host_aliases) {
        host_alias = PINT_llist_head(host_aliases);
        if (host_alias)
        {
            snprintf(buf, HOST_NAME_MAX+2, "S:%s", host_alias->host_alias);
            if (SECURITY_lookup_pubkey(buf) == NULL)
            {
                gossip_err("Could not find public key for alias '%s'\n", buf);
                PINT_security_policy_finalize();
                SECURITY_hash_finalize();
                PINT_OPENSSL_CLEANUP();
                cleanup_threading();
                gen_mutex_unlock(&security_init_mutex);
                return -PVFS_ENXIO;
            }
        }
        host_aliases = PINT_llist_next(host_aliases);
    }

#elif defined(ENABLE_SECURITY_CERT)

    /* load the CA certificate(s): one PEM file, one or more CA certs */
    PINT_SECURITY_CHECK_NULL(config->ca_file, init_error,
                             "CAFile not defined in configuration file... "
                             "aborting\n");

    {
        X509_STORE *store = NULL;

        ret = PINT_trust_store_load_file(config->ca_file, &store,
                                         &trust_ca_certs);
        PINT_SECURITY_CHECK(ret, init_error, "could not load CA "
                            "certificate file %s\n", config->ca_file);
        PINT_trust_store_swap(store);
        ca_cert = sk_X509_value(trust_ca_certs, 0);
        X509_up_ref(ca_cert);
    }

    /* load private key */
    ret = PINT_load_key_from_file(config->serverkey_path, &security_privkey);
    PINT_SECURITY_CHECK(ret, init_error, "could not load private key file %s\n",
                        config->serverkey_path);

    /* get public key */
    security_pubkey = X509_get_pubkey(ca_cert);
    PINT_SECURITY_CHECK_NULL(security_pubkey, init_error, "could not load "
                             "CA cert public key\n");

    ret = PINT_security_policy_init(config, security_privkey);
    PINT_SECURITY_CHECK(ret, init_error, "invalid signature policy\n");

    ret = cert_mode_init_keys(config);
    PINT_SECURITY_CHECK(ret, init_error, "could not set up server keys\n");

    /* initialize LDAP */
    ret = PINT_ldap_initialize();
    PINT_SECURITY_CHECK(ret, init_error, "could not initialize LDAP\n");

#endif /* ENABLE_SECURITY_CERT */

    goto init_exit;

init_error:

    PINT_security_policy_finalize();

#ifdef ENABLE_SECURITY_CERT
    PINT_cleanup_trust_store();
    if (trust_ca_certs)
    {
        sk_X509_pop_free(trust_ca_certs, X509_free);
        trust_ca_certs = NULL;
    }
    X509_free(ca_cert);
    ca_cert = NULL;

    PINT_ldap_finalize();

    EVP_PKEY_free(security_ca_privkey);
    security_ca_privkey = NULL;
    cert_mode_server_keys = 0;
#endif

    if (security_privkey)
    {
        EVP_PKEY_free(security_privkey);
        security_privkey = NULL;
    }

    SECURITY_hash_finalize();
    PINT_OPENSSL_CLEANUP();
    cleanup_threading();
    gen_mutex_unlock(&security_init_mutex);

    return -PVFS_ESECURITY;

init_exit:

    security_init_status = 1;
    gen_mutex_unlock(&security_init_mutex);
 
    return 0;
}

/*  PINT_security_finalize    
 *
 *  Finalizes the security module
 *    
 *  returns PVFS_EALREADY if already finalized
 *  returns 0 on sucess
 */
int PINT_security_finalize(void)
{
    gen_mutex_lock(&security_init_mutex);
    if (!security_init_status)
    {
        gen_mutex_unlock(&security_init_mutex);
        return -PVFS_EALREADY;
    }

    SECURITY_hash_finalize();
    PINT_security_policy_finalize();

    EVP_PKEY_free(security_privkey);
    security_privkey = NULL;
    PINT_OPENSSL_CLEANUP();


#ifdef ENABLE_SECURITY_CERT
    PINT_cleanup_trust_store();
    if (trust_ca_certs)
    {
        sk_X509_pop_free(trust_ca_certs, X509_free);
        trust_ca_certs = NULL;
    }
    X509_free(ca_cert);
    ca_cert = NULL;

    PINT_ldap_finalize();

    EVP_PKEY_free(security_ca_privkey);
    security_ca_privkey = NULL;
    cert_mode_server_keys = 0;
#endif

    cleanup_threading();

    security_init_status = 0;
    gen_mutex_unlock(&security_init_mutex);
    
    return 0;
}

#ifdef ENABLE_CERTCACHE
/* PINT_security_cache_ca_cert
 * 
 * Caches CA cert--corresponds to root user.
 * Primarily used when creating a new file system. 
 */
int PINT_security_cache_ca_cert(void)
{
    PVFS_certificate *pcert;
    PVFS_gid group_array[] = {0};
    int ret;

    if (ca_cert == NULL)
    {
        return -PVFS_ESECURITY;
    }

    /* convert X509 CA cert to internal format */
    if (PINT_X509_to_cert(ca_cert, &pcert) != 0)
    {        
        return -PVFS_ESECURITY;
    }

    /* insert cert into cache as root user */
    ret = PINT_certcache_insert(pcert, 0, 1, group_array);

    PINT_cleanup_cert(pcert);
    free(pcert);

    return ret;
}
#endif /* ENABLE_CERTCACHE */

/* capability_segs / credential_segs
 *
 * The signed payload of a capability / credential.  Envelope signatures
 * cover the canonical little-endian, length-prefixed encoding (see
 * pint-crypto-agile.h), which is identical on every platform; legacy
 * RSA/SHA-1 signatures (LegacyCryptoCompat) keep the historical host-order
 * layout so they stay byte-compatible with older releases.  f must stay
 * in scope while segs is used; *canon must be freed by the caller.
 * Returns the number of segments or a negative PINT_SIG_* error.
 */
static int capability_segs(const PVFS_capability *cap, int legacy,
                           PINT_sig_cap_fields *f, PINT_sig_seg *segs,
                           unsigned char **canon)
{
    memset(f, 0, sizeof(*f));
    f->issuer = cap->issuer;
    f->fsid = (int32_t) cap->fsid;
    f->timeout = (uint64_t) cap->timeout;
    f->op_mask = cap->op_mask;
    f->num_handles = cap->num_handles;
    f->handles = (const uint64_t *) cap->handle_array;
    return PINT_sig_cap_payload(f, legacy, segs, canon);
}

static int credential_segs(const PVFS_credential *cred, int legacy,
                           PINT_sig_cred_fields *f, PINT_sig_seg *segs,
                           unsigned char **canon)
{
    memset(f, 0, sizeof(*f));
    f->userid = (uint32_t) cred->userid;
    f->num_groups = cred->num_groups;
    f->groups = (const uint32_t *) cred->group_array;
    f->issuer = cred->issuer;
    f->timeout = (uint64_t) cred->timeout;
    return PINT_sig_cred_payload(f, legacy, segs, canon);
}

/* signing with the legacy (pre-envelope) algorithm? */
static int signing_legacy(void)
{
    return PINT_security_signing_alg() == PINT_SIG_ALG_LEGACY_RSA_SHA1;
}

/* is issuer "S:<alias>" for a server of this file system configuration
 * (the local trust domain)? */
static int is_local_server_issuer(const struct server_configuration_s *config,
                                  const char *issuer)
{
    PINT_llist *l;
    host_alias_s *ha;

    if (config == NULL || issuer == NULL || strncmp(issuer, "S:", 2) != 0 ||
        issuer[2] == '\0')
    {
        return 0;
    }
    for (l = config->host_aliases; l != NULL; l = PINT_llist_next(l))
    {
        ha = PINT_llist_head(l);
        if (ha && ha->host_alias && strcmp(ha->host_alias, issuer + 2) == 0)
        {
            return 1;
        }
    }
    return 0;
}

/*  PINT_init_capability
 *
 *  Function to call after creating an initial capability
 *  structure to initialize needed memory space for the signature.
 *  Sets all fields to 0 or NULL to be safe
 *    
 *  returns -PVFS_ENOMEM on error
 *  returns -PVFS_EINVAL if passed an invalid structure
 *  returns 0 on success
 */
int PINT_init_capability(PVFS_capability *cap)
{
    int ret = 0;
    
    if (cap)
    {
        memset(cap, 0, sizeof(PVFS_capability));

        cap->signature = calloc(1, PVFS_SYS_LIMIT_SIGNATURE);
        if (cap->signature == NULL)
        {
            ret = -PVFS_ENOMEM;
        }
    }
    else
    {
        ret = -PVFS_EINVAL;
    }

    return ret;
}

/*  PINT_sign_capability
 *
 *  Digitally signs the capability with this server's private key.
 *
 *  returns 0 on success
 *  returns negative on error
 */
int PINT_sign_capability(PVFS_capability *cap, PVFS_time *force_timeout)
{
    const struct server_configuration_s *config;
    PINT_sig_seg segs[PINT_SIG_MAX_PAYLOAD_SEGS];
    PINT_sig_cap_fields fields;
    unsigned char *canon = NULL;
    int nsegs = 0, ret;

    if (cap == NULL || cap->issuer == NULL || cap->signature == NULL ||
        (cap->num_handles != 0 && cap->handle_array == NULL))
    {
        /* log parameter error */
        PINT_security_error(__func__, -1);

        return -1;
    }

    config = PINT_server_config_mgr_get_config();

    /* cap->issuer is set in get-attr.sm in the server. */

    /* if we want to set a particular timeout, send in a value for
     * force_timeout.  We do this for batch-create, the internal server
     * process that gathers handles from other servers.  Otherwise, use
     * the default timeout set in the config file.
     */ 
    if ( force_timeout )
    {
       cap->timeout = PINT_util_get_current_time() + *force_timeout;
    }
    else
    {
       cap->timeout = PINT_util_get_current_time() + config->capability_timeout;
    }

    /* signed payload (see pint-crypto-agile.h) */
    nsegs = capability_segs(cap, signing_legacy(), &fields, segs, &canon);
    if (nsegs < 0)
    {
        gossip_err("%s: cannot encode capability: %s\n", __func__,
                   PINT_sig_strerror(nsegs));
        cap->sig_size = 0;
        return -1;
    }

    /* cap->signature is PVFS_SYS_LIMIT_SIGNATURE bytes (PINT_init_capability) */
    ret = PINT_security_sign_segs(PINT_SIG_CTX_CAPABILITY, security_privkey,
                                  segs, nsegs,
                                  (unsigned char *) cap->signature,
                                  PVFS_SYS_LIMIT_SIGNATURE, &cap->sig_size,
                                  __func__);
    PINT_sig_payload_free(canon);
    if (ret != 0)
    {
        cap->sig_size = 0;
        return -1;
    }

    return 0;
}

int PINT_server_to_server_capability(PVFS_capability *capability,
                                     PVFS_fs_id fs_id,
                                     int num_handles,
                                     PVFS_handle *handle_array)
{
    int ret = -PVFS_EINVAL;
    server_configuration_s *config = PINT_server_config_mgr_get_config();

    ret = PINT_init_capability(capability);
    if (ret < 0)
    {
        return -PVFS_ENOMEM;
    }

    gossip_debug(GOSSIP_SECURITY_DEBUG, "Generating server-to-server "
                 "capability...\n");
    capability->issuer = (char *) malloc(strlen(config->server_alias) + 3);
    if (capability->issuer == NULL)
    {
        PINT_cleanup_capability(capability);
        return -PVFS_ENOMEM;
    }
    strcpy(capability->issuer, "S:");
    strcat(capability->issuer, config->server_alias);

    capability->fsid = fs_id;
    capability->timeout =
        PINT_util_get_current_time() + config->capability_timeout;
    capability->op_mask = ~((uint32_t)0);
    capability->num_handles = num_handles;
    capability->handle_array = handle_array;

    ret = PINT_sign_capability(capability,NULL);
    if (ret < 0)
    {
        PINT_cleanup_capability(capability);
        return -PVFS_EINVAL;
    }
    return 0;
}

/*  PINT_verify_capability
 *
 *  Takes in a PVFS_capability structure and checks to see if the
 *  signature matches the contents based on the data within. Verification
 *  always succeeds for the null capability.
 *
 *  returns 1 on success
 *  returns 0 on error or failure to verify
 */
int PINT_verify_capability(const PVFS_capability *cap)
{
    struct server_configuration_s *config = PINT_server_config_mgr_get_config();
    PINT_sig_seg segs[PINT_SIG_MAX_PAYLOAD_SEGS];
    PINT_sig_cap_fields fields;
    unsigned char *canon = NULL;
    EVP_PKEY *bound_key = NULL;
    int nsegs, ret, pre;

    /* the null capability (blank issuer, no rights) carries no signature;
     * accept it before the parameter checks.  With the capability cache
     * enabled the server never got here for it, so --disable-capcache
     * builds refused every request with a null capability (getconfig). */
    if (cap != NULL && cap->issuer != NULL && PINT_capability_is_null(cap))
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Verified null capability\n");
        return 1;
    }

    if (cap == NULL || cap->issuer == NULL || cap->signature == NULL ||
        (cap->num_handles != 0 && cap->handle_array == NULL))
    {
        /* log parameter error */
        PINT_security_error(__func__, -1);

        return 0;
    }

    if (PINT_capability_is_null(cap))
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Verified null capability\n");
        return 1;
    }

    PINT_debug_capability(cap, "Verifying");

    /* only servers issue capabilities: the issuer must be "S:<alias>" and
     * (below) the verifying key must carry the server role, so a client
     * key, even one in the KeyStore, can never mint a capability.  Unless
     * timeouts are turned off the capability must not be expired and must
     * not live longer than CapabilityTimeoutSecs (plus clock skew), so a
     * compromised key cannot mint a long-lived capability either. */
    pre = PINT_issuer_cap_precheck(cap->issuer, (uint64_t) cap->timeout,
                                   (uint64_t) PINT_util_get_current_time(),
                                   (uint64_t) config->capability_timeout +
                                   PINT_SECURITY_CLOCK_SKEW,
                                   !config->bypass_timeout_check);
    if (pre != PINT_CAP_PRECHECK_OK)
    {
        char buf[16];
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Capability (%s) from %s "
                     "rejected: %s (timeout %llu)\n",
                     PINT_util_bytes2str(cap->signature, buf, 4), cap->issuer,
                     pre == PINT_CAP_PRECHECK_NOT_SERVER ?
                         "issuer is not a server" :
                     pre == PINT_CAP_PRECHECK_EXPIRED ? "expired" :
                         "lifetime exceeds CapabilityTimeoutSecs",
                     llu(cap->timeout));
        return 0;
    }

#ifdef ENABLE_SECURITY_CERT
    /* Capabilities are signed by the issuing server's own key.  When a
     * KeyStore of server public keys is configured they are verified against
     * it (bound to the "S:<alias>" issuer), so servers no longer need the CA
     * private key.  Without a KeyStore the historical behaviour is kept:
     * every ServerKey is the CA key and capabilities verify against the CA
     * certificate's public key. */
    if (!cert_mode_server_keys)
    {
        bound_key = security_pubkey;
    }
#endif

    nsegs = capability_segs(cap,
                            PINT_sig_is_legacy(
                                (const unsigned char *) cap->signature,
                                cap->sig_size),
                            &fields, segs, &canon);
    if (nsegs < 0)
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Capability from %s rejected: "
                     "%s\n", cap->issuer, PINT_sig_strerror(nsegs));
        return 0;
    }
    ret = PINT_security_verify_segs(PINT_SIG_CTX_CAPABILITY, cap->issuer,
                                    bound_key, segs, nsegs,
                                    (const unsigned char *) cap->signature,
                                    cap->sig_size, "Capability");
    PINT_sig_payload_free(canon);
    return ret;
}

/* PINT_init_credential
 *
 * Initializes a credential and allocates memory for its internal members.
 *
 * returns negative on error.
 * returns zero on success.
 */
int PINT_init_credential(PVFS_credential *cred)
{
    int ret = 0;

    if (cred)
    {
        memset(cred, 0, sizeof(PVFS_credential));

        cred->signature = calloc(1, PVFS_SYS_LIMIT_SIGNATURE);
        if (!cred->signature)
        {
            ret = -PVFS_ENOMEM;
        }
    }
    else
    {
        ret = -PVFS_EINVAL;
    }

    return ret;
}

/* PINT_sign_credential
 *
 * Digitally signs a credential with the server private key.
 *
 * returns -1 on error.
 * returns 0 on success.
 */
int PINT_sign_credential(PVFS_credential *cred)
{
    const struct server_configuration_s *config;
    PINT_sig_seg segs[PINT_SIG_MAX_PAYLOAD_SEGS];
    PINT_sig_cred_fields fields;
    unsigned char *canon = NULL;
    int nsegs, ret;

    if (cred == NULL || (cred->num_groups != 0 && cred->group_array == NULL))
    {
        /* log parameter error */
        PINT_security_error(__func__, -1);

        return -1;
    }

    config = PINT_server_config_mgr_get_config();
    
    cred->issuer = (char *) malloc(strlen(config->server_alias) + 3);
    if (cred->issuer == NULL)
    {
        return -PVFS_ENOMEM;
    }
    strcpy(cred->issuer, "S:");
    strcat(cred->issuer, config->server_alias);
    
    cred->timeout = PINT_util_get_current_time() + config->credential_timeout;

    /* If squashing is enabled, server will re-sign a credential with 
       translated uid/gid. In this case the signature must be reallocated. 
       -- see prelude_validate */
    if (cred->signature == NULL)
    {
        cred->signature = calloc(1, PVFS_SYS_LIMIT_SIGNATURE);
        if (cred->signature == NULL)
        {
            free(cred->issuer);
            cred->issuer = NULL;
            return -1;
        }
    }

    nsegs = credential_segs(cred, signing_legacy(), &fields, segs, &canon);
    if (nsegs < 0)
    {
        gossip_err("%s: cannot encode credential: %s\n", __func__,
                   PINT_sig_strerror(nsegs));
        cred->sig_size = 0;
        return -1;
    }
    ret = PINT_security_sign_segs(PINT_SIG_CTX_CREDENTIAL, security_privkey,
                                  segs, nsegs,
                                  (unsigned char *) cred->signature,
                                  PVFS_SYS_LIMIT_SIGNATURE, &cred->sig_size,
                                  __func__);
    PINT_sig_payload_free(canon);
    if (ret != 0)
    {
        cred->sig_size = 0;
        return -1;
    }

    return 0;
}

/*  PINT_verify_credential
 *
 *  Takes in a PVFS_credential structure and checks to see if the
 *  signature matches the contents based on the data within
 *
 *  returns 1 on success
 *  returns 0 on error or failure to verify
 */
int PINT_verify_credential(const PVFS_credential *cred)
{
    struct server_configuration_s *config = PINT_server_config_mgr_get_config();
    PINT_sig_seg segs[PINT_SIG_MAX_PAYLOAD_SEGS];
    PINT_sig_cred_fields fields;
    unsigned char *canon = NULL;
    EVP_PKEY *bound_key = NULL;
    char sigbuf[16];
    int nsegs, ret, server_issued;
#ifdef ENABLE_SECURITY_CERT
    X509 *cert;
    int certcache_hit;
#endif

    if (cred == NULL || (cred->sig_size != 0 && cred->signature == NULL) ||
        (cred->num_groups != 0 && cred->group_array == NULL))
    {
        /* log parameter error */
        PINT_security_error(__func__, -1);

        return 0;
    }

#ifdef ENABLE_SECURITY_CERT
    /* check if this is an unsigned credential... in this case 
       it will be verified, but it does not provide any rights other 
       than basic ops like statfs */
    if (IS_UNSIGNED_CRED(cred))
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Unsigned credential from %s "
                     "received\n", cred->issuer);
        return 1;
    }
#endif

    if (cred->sig_size == 0)
    {
        return 0;
    }

    /* fail closed: a signed credential names its issuer */
    if (cred->issuer == NULL || cred->issuer[0] == '\0')
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Credential rejected: no "
                     "issuer\n");
        return 0;
    }

    /* "S:" credentials are produced by servers (e.g. the root squash
     * re-sign path); they are only accepted from servers of this file
     * system and only with a server-role key */
    server_issued = (strncmp(cred->issuer, "S:", 2) == 0);
    if (server_issued && !is_local_server_issuer(config, cred->issuer))
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Credential rejected: %s is not "
                     "a server of this file system\n", cred->issuer);
        return 0;
    }

    gossip_debug(GOSSIP_SECURITY_DEBUG, "Verifying credential: %s\n",
                 PINT_util_bytes2str(cred->signature, sigbuf, 4));

    /* Are we suppose to check for timeouts?  A credential must not be
     * expired, and its remaining lifetime must not exceed
     * MaxCredentialTimeoutSecs (never below CredentialTimeoutSecs) plus
     * clock skew: clients sign their own credentials, so without this
     * ceiling a client could mint one that is valid for years. */
    if ( !config->bypass_timeout_check )
    {
       uint64_t now = (uint64_t) PINT_util_get_current_time();
       uint64_t ceiling = (uint64_t) (config->max_credential_timeout >
                                      config->credential_timeout ?
                                      config->max_credential_timeout :
                                      config->credential_timeout);
       int life = PINT_cred_lifetime_check((uint64_t) cred->timeout, now,
                                           ceiling + PINT_SECURITY_CLOCK_SKEW);

       if (life == PINT_CRED_LIFETIME_EXPIRED)
       {
           gossip_debug(GOSSIP_SECURITY_DEBUG, "Credential (%s) expired "
                        "(timeout %llu)\n", 
                        PINT_util_bytes2str(cred->signature, sigbuf, 4),
                        llu(cred->timeout));
           return 0;
       }
       if (life == PINT_CRED_LIFETIME_TOO_LONG)
       {
           static uint64_t last_logged;

           /* at most one line per second; the check runs before the
            * signature is verified */
           if (now != last_logged)
           {
               last_logged = now;
               gossip_err("Security: credential from %.64s (uid %u) "
                          "rejected: remaining lifetime %llu s exceeds "
                          "MaxCredentialTimeoutSecs %llu + %d s clock "
                          "skew\n", cred->issuer, (unsigned) cred->userid,
                          llu((uint64_t) cred->timeout - now), llu(ceiling),
                          PINT_SECURITY_CLOCK_SKEW);
           }
           return 0;
       }
    }

#ifdef ENABLE_SECURITY_CERT
    if (server_issued)
    {
        /* server credential: signed by a server key (KeyStore "S:" entry,
         * or the CA key when servers share it), never by a user cert */
        cert = NULL;
        bound_key = cert_mode_server_keys ? NULL : security_pubkey;
        goto verify_sig;
    }

    /* get X509 cert from certificate buffer */
    ret = PINT_cert_to_X509(&cred->certificate, &cert);
    if (ret != 0)
    {
        PINT_security_error(__func__, ret);
        return 0;
    }

#ifdef ENABLE_CERTCACHE
    /* check cert cache for cert */
    certcache_hit = 
        (PINT_certcache_lookup(
            (PVFS_certificate *) &cred->certificate) != NULL);
#else
    certcache_hit = 0;
#endif

    if (!certcache_hit)
    {
        /* verify the certificate (using the trust store)
         * note: we don't cache a verified cert at this stage 
         */
        ret = PINT_verify_certificate(cert);
        if (ret != 0)
        {
            /* Note: errors already logged */
            X509_free(cert);
            return 0;
        }
    }
    /* the credential must be signed by the key in the verified cert */
    bound_key = X509_get0_pubkey(cert);
    if (bound_key == NULL)
    {
        PINT_security_error(__func__, -PVFS_ESECURITY);
        X509_free(cert);
        return 0;
    }
verify_sig:
#endif /* ENABLE_SECURITY_CERT */

    /* key mode: the key ring entry must be bound to cred->issuer */
    nsegs = credential_segs(cred,
                            PINT_sig_is_legacy(
                                (const unsigned char *) cred->signature,
                                cred->sig_size),
                            &fields, segs, &canon);
    if (nsegs < 0)
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Credential from %s rejected: "
                     "%s\n", cred->issuer ? cred->issuer : "(none)",
                     PINT_sig_strerror(nsegs));
        ret = 0;
    }
    else
    {
        ret = PINT_security_verify_segs(PINT_SIG_CTX_CREDENTIAL,
                                        cred->issuer, bound_key, segs, nsegs,
                                        (const unsigned char *) cred->signature,
                                        cred->sig_size, "Credential");
    }
    PINT_sig_payload_free(canon);

#ifdef ENABLE_SECURITY_CERT
    if (cert)
    {
        X509_free(cert);
    }
#endif

    return ret;
}

int PINT_security_cred_is_admin(const PVFS_credential *cred)
{
    struct server_configuration_s *config =
        PINT_server_config_mgr_get_config();
    const char *list = config ? config->admin_issuers : NULL;
#ifdef ENABLE_SECURITY_CERT
    X509 *cert = NULL;
    char subject[512];
    int match;
#endif

    if (cred == NULL || cred->issuer == NULL || cred->issuer[0] == '\0' ||
        IS_UNSIGNED_CRED(cred))
    {
        return 0;
    }
    if (strncmp(cred->issuer, "S:", 2) == 0)
    {
        return is_local_server_issuer(config, cred->issuer) &&
               (list == NULL || PINT_issuer_list_match(list, cred->issuer));
    }
#ifdef ENABLE_SECURITY_CERT
    /* the issuer string of a user credential is not authenticated in
     * certificate mode; the certificate (already verified against the
     * local CA) is */
    if (list == NULL)
    {
        return 1;
    }
    if (PINT_cert_to_X509(&cred->certificate, &cert) != 0 || cert == NULL)
    {
        return 0;
    }
    subject[0] = '\0';
    X509_NAME_oneline(X509_get_subject_name(cert), subject, sizeof(subject));
    X509_free(cert);
    match = PINT_issuer_list_match(list, subject);
    return match;
#else
    if (list == NULL)
    {
        /* the credential verified against a key bound to this issuer in
         * the local KeyStore */
        PINT_keyring *ring = PINT_security_keyring_get();
        int has = PINT_keyring_has_issuer(ring, cred->issuer);
        PINT_security_keyring_put(ring);
        return has;
    }
    return PINT_issuer_list_match(list, cred->issuer);
#endif
}

int PINT_security_squash_non_admin(const PVFS_credential *cred,
                                   PVFS_uid *uid, uint32_t num_groups,
                                   PVFS_gid *group_array)
{
    uint32_t i;
    int has_root = (uid != NULL && *uid == 0);

    for (i = 0; !has_root && group_array && i < num_groups; i++)
    {
        has_root = (group_array[i] == 0);
    }
    if (!has_root || PINT_security_cred_is_admin(cred))
    {
        return 0;
    }
    if (PINT_security_log_ratelimit())
    {
        gossip_err("Security: uid/gid 0 from %s squashed (not an admin "
                   "issuer; see AdminIssuers)\n",
                   (cred && cred->issuer) ? cred->issuer : "(none)");
    }
    else
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Security: root ids from "
                     "non-admin issuer %s squashed\n",
                     (cred && cred->issuer) ? cred->issuer : "(none)");
    }
    return PINT_issuer_squash_root((uint32_t *) uid, num_groups,
                                   (uint32_t *) group_array,
                                   PINT_ISSUER_SQUASH_UID,
                                   PINT_ISSUER_SQUASH_GID);
}

#if OPENSSL_VERSION_NUMBER < 0x10100000L
/* setup_threading
 * 
 * Sets up the data structures and callbacks required by the OpenSSL library
 * for multithreaded operation.
 *
 * returns -PVFS_ENOMEM if a mutex could not be initialized
 * returns 0 on success
 */
static int setup_threading(void)
{
    int i;

    openssl_mutexes = calloc(CRYPTO_num_locks(), sizeof(gen_mutex_t));
    if (!openssl_mutexes)
    {
        return -PVFS_ENOMEM;
    }

    for (i = 0; i < CRYPTO_num_locks(); i++)
    {
        if (gen_mutex_init(&openssl_mutexes[i]) != 0)
        {
            for (i = i - 1; i >= 0; i--)
            {
                gen_mutex_destroy(&openssl_mutexes[i]);
            }
            free(openssl_mutexes);
            openssl_mutexes = NULL;
            return -PVFS_ENOMEM;
        }
    }

#ifndef CRYPTO_THREADID_set_callback
    CRYPTO_SET_ID_CALLBACK(ID_FUNCTION);
#endif
    CRYPTO_set_locking_callback(locking_function);
    CRYPTO_set_dynlock_create_callback(dyn_create_function);
    CRYPTO_set_dynlock_lock_callback(dyn_lock_function);
    CRYPTO_set_dynlock_destroy_callback(dyn_destroy_function);

    return 0;
}

/* cleanup_threading
 *
 * Frees the data structures used to provide multithreading support to
 * the OpenSSL library.
 */
static void cleanup_threading(void)
{
    int i;

#ifndef CRYPTO_THREADID_set_callback
    CRYPTO_SET_ID_CALLBACK(NULL);
#endif

    CRYPTO_set_locking_callback(NULL);
    CRYPTO_set_dynlock_create_callback(NULL);
    CRYPTO_set_dynlock_lock_callback(NULL);
    CRYPTO_set_dynlock_destroy_callback(NULL);
    
    if (openssl_mutexes)
    {
        for (i = 0; i < CRYPTO_num_locks(); i++)
        {
            gen_mutex_destroy(&openssl_mutexes[i]);
        }
    }

    free(openssl_mutexes);
    openssl_mutexes = NULL;
}

#ifdef PVFS_OPENSSL_USE_THREADID
/* threadid_function
 * 
 * The OpenSSL thread id callback for OpenSSL v1.0.0. 
 */
static void threadid_function(CRYPTO_THREADID *id)
{
/* NOTE: PVFS_OPENSSL_USE_THREAD_PTR is not currently defined in 
   the source. If you wish to use a thread pointer, you must implement 
   a gen_thread_self (etc.) that uses thread pointers. Then define 
   this macro in this file or through the configure script. 
 */
#ifdef PVFS_OPENSSL_USE_THREAD_PTR
    CRYPTO_THREADID_set_pointer(id, gen_thread_self());
#else
    CRYPTO_THREADID_set_numeric(id, (unsigned long) gen_thread_self());
#endif
}
#else
#   if !(OPENSSL_VERSION_NUMBER & 0x10000000L)
/* id_function
 *
 * The OpenSSL thread id callback for OpenSSL v0.9.8.
 */
static unsigned long id_function(void)
{
    return (unsigned long) gen_thread_self();
}
#   endif
#endif /* PVFS_OPENSSL_USE_THREADID */


#ifndef CRYPTO_set_locking_callback
/* locking_function
 *
 * The OpenSSL locking_function callback.
 */
static void locking_function(int mode, int n, const char *file, int line)
{
    if (mode & CRYPTO_LOCK)
    {
        gen_mutex_lock(&openssl_mutexes[n]);
    }
    else
    {
        gen_mutex_unlock(&openssl_mutexes[n]);
    }
}
#endif

#ifndef CRYPTO_set_dynlock_create_callback
/* dyn_create_function
 *
 * The OpenSSL dyn_create_function callback.
 */
static struct CRYPTO_dynlock_value *dyn_create_function(const char *file, 
                                                        int line)
{
    struct CRYPTO_dynlock_value *ret;

    ret = malloc(sizeof(struct CRYPTO_dynlock_value));
    if (ret)
    {
        gen_mutex_init(&ret->mutex);
    }

    return ret;
}
#endif

#ifndef CRYPTO_set_dynlock_lock_callback

/* dyn_lock_function
 *
 * The OpenSSL dyn_lock_function callback.
 */
static void dyn_lock_function(int mode, struct CRYPTO_dynlock_value *l,
                              const char *file, int line)
{
    if (mode & CRYPTO_LOCK)
    {
        gen_mutex_lock(&l->mutex);
    }
    else
    {
        gen_mutex_unlock(&l->mutex);
    }
}
#endif


#ifndef CRYPTO_set_dynlock_destroy_callback
/* dyn_destroy_function
 *
 * The OpenSSL dyn_destroy_function callback.
 */
static void dyn_destroy_function(struct CRYPTO_dynlock_value *l,
                                 const char *file, int line)
{
    gen_mutex_destroy(&l->mutex);
    free(l);
}
#endif
#endif /* OPENSSL_VERSION_NUMBER < 0x10100000L */


#ifdef ENABLE_SECURITY_KEY
/* load_private_key
 *
 * Reads the private key from a file in PEM format.
 *
 * returns -1 on error
 * returns 0 on success
 */
static int load_private_key(const char *path)
{
    FILE *keyfile;
    char buf[256];

    keyfile = fopen(path, "r");
    if (keyfile == NULL)
    {
        gossip_err("Error loading private key: %s: %s\n", path, 
                   strerror(errno));
        return -1;
    }

    EVP_PKEY_free(security_privkey);
    security_privkey = PEM_read_PrivateKey(keyfile, NULL, NULL, NULL);
    if (security_privkey == NULL)
    {
        ERR_error_string_n(ERR_get_error(), buf, 256);
        gossip_err("Error loading private key: %s: %s\n", path, buf);
        fclose(keyfile);
        return -1;
    }

    fclose(keyfile);

    return 0;
}

#endif /* ENABLE_SECURITY_KEY */

#if defined(ENABLE_SECURITY_KEY) || defined(ENABLE_SECURITY_CERT)
/*  load_public_keys
 *
 *  Internal function to load keys from a file.
 *  File path includes the filename
 *  With ring NULL (start-up) the keys go to the current key ring and the
 *  name hash; otherwise only to ring (a reload being prepared, which is
 *  swapped in only if the whole file loads).
 *
 *  Uses static storage.
 *    
 *  returns -1 on error
 *  returns 0 on success
 */
static int load_public_keys(const char *path, PINT_keyring *ring)
{
    FILE *keyfile;
    int ch, ptr;
    static char buf[4096];
    EVP_PKEY *key;
    int ret;

    keyfile = fopen(path, "r");
    if (keyfile == NULL)
    {
        gossip_err("Error loading keystore: %s: %s\n", path, 
                   strerror(errno));
        return -1;
    }

    ch = fgetc(keyfile);

    while (ch != EOF)
    {
        while (isspace(ch))
        {
            ch = fgetc(keyfile);
        }

        if (ch == EOF)
        {
            break;
        }

        for (ptr = 0; (ptr < 4095) && !isspace(ch); ptr++)
        {
            buf[ptr] = (char)ch;
            ch = fgetc(keyfile);
            if (ch == EOF)
            {
                gossip_err("Error loading keystore: %s: truncated entry\n",
                           path);
                fclose(keyfile);
                return -1;
            }
        }
        buf[ptr] = '\0';

        if (buf[1] != ':' || (buf[0] != 'C' && buf[0] != 'S')) {
            gossip_err("Error loading keystore: Issuer must start with "
                       "'C:' or 'S:' but is '%s'\n", buf);
            fclose(keyfile);
            return -1;
        }

        do
        {
            ch = fgetc(keyfile);
        } while(isspace(ch));

        ungetc(ch, keyfile);

        key = PEM_read_PUBKEY(keyfile, NULL, NULL, NULL);
        if (key == NULL)
        {
            ERR_error_string_n(ERR_get_error(), buf, 4096);
            gossip_err("Error loading public key: %s %s\n", path, buf);
            fclose(keyfile);
            return -1;
        }

        if (ring)
        {
            /* reload: the ring takes its own reference */
            ret = PINT_security_ring_add_key(ring, buf, key);
            EVP_PKEY_free(key);
            if (ret < 0)
            {
                fclose(keyfile);
                return -1;
            }
            ch = fgetc(keyfile);
            continue;
        }

        /* the kid-indexed key ring allows several keys per issuer (key
         * rotation); the name hash keeps the most recent one */
        ret = PINT_security_policy_add_key(buf, key);
        if (ret < 0)
        {
            EVP_PKEY_free(key);
            fclose(keyfile);
            return -1;
        }

        ret = SECURITY_add_pubkey(buf, key);
        if (ret < 0)
        {
            PVFS_strerror_r(ret, buf, 4096);
            gossip_err("Error inserting public key: %s\n", buf);
            fclose(keyfile);
            return -1;
        }
        gossip_debug(GOSSIP_SECURITY_DEBUG, 
                     "Added public key for '%s'\n", 
                     buf);
        
        ch = fgetc(keyfile);
    }

    fclose(keyfile);

    return 0;
}
#endif

#ifdef ENABLE_SECURITY_CERT
/* cert_mode_init_keys
 *
 * Certificate mode: decide how capabilities are verified and which key, if
 * any, issues user certificates.
 *  - KeyStore set: capabilities verify against the per-server public keys
 *    in it ("S:<alias>" entries); ServerKey need not be the CA key.
 *  - KeyStore not set: legacy layout, ServerKey must be the CA key.
 *  - CAKeyFile set: that key (which must match CAFile) issues user certs;
 *    otherwise ServerKey does if it is the CA key.
 */
static int cert_mode_init_keys(const struct server_configuration_s *config)
{
    EVP_PKEY *ca_pub = X509_get0_pubkey(ca_cert);
    int server_is_ca = (ca_pub && EVP_PKEY_eq(security_privkey, ca_pub) == 1);

    if (config->keystore_path)
    {
        if (load_public_keys(config->keystore_path, NULL) < 0)
        {
            return -PVFS_EIO;
        }
        cert_mode_server_keys = 1;
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Security: certificate mode with "
                     "per-server capability keys (%d keys)\n",
                     PINT_keyring_count(PINT_security_keyring()));
    }
    else
    {
        cert_mode_server_keys = 0;
        if (!server_is_ca)
        {
            gossip_err("Security: ServerKey does not match the CA "
                       "certificate and no KeyStore of server public keys is "
                       "configured; capabilities could not be verified.\n");
            return -PVFS_EINVAL;
        }
    }

    if (config->ca_key_path)
    {
        if (PINT_load_key_from_file(config->ca_key_path,
                                    &security_ca_privkey) != 0)
        {
            gossip_err("Security: could not load CAKeyFile %s\n",
                       config->ca_key_path);
            return -PVFS_EIO;
        }
        if (ca_pub == NULL || EVP_PKEY_eq(security_ca_privkey, ca_pub) != 1)
        {
            gossip_err("Security: CAKeyFile does not match CAFile\n");
            EVP_PKEY_free(security_ca_privkey);
            security_ca_privkey = NULL;
            return -PVFS_EINVAL;
        }
    }
    else if (server_is_ca)
    {
        EVP_PKEY_up_ref(security_privkey);
        security_ca_privkey = security_privkey;
    }
    else
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Security: no CA key; this "
                     "server will not issue user certificates\n");
    }
    return 0;
}
#endif /* ENABLE_SECURITY_CERT */

#if defined(ENABLE_SECURITY_KEY) || defined(ENABLE_SECURITY_CERT)
/* reload: load the new trust store into ring */
static int reload_load_keys(PINT_keyring *ring, void *arg)
{
    const struct server_configuration_s *config = arg;
#ifdef ENABLE_SECURITY_KEY
    PINT_llist_p host_aliases;
    host_alias_s *host_alias;
    char buf[HOST_NAME_MAX+2];
    int missing = 0;

    if (config->keystore_path == NULL)
    {
        gossip_err("Security: reload: no TrustStore (KeyStore) set\n");
        return -PVFS_EINVAL;
    }
    if (load_public_keys(config->keystore_path, ring) < 0)
    {
        return -PVFS_EIO;
    }
    if (PINT_keyring_count(ring) == 0)
    {
        gossip_err("Security: reload: TrustStore %s has no keys\n",
                   config->keystore_path);
        return -PVFS_EINVAL;
    }
    for (host_aliases = config->host_aliases; host_aliases;
         host_aliases = PINT_llist_next(host_aliases))
    {
        host_alias = PINT_llist_head(host_aliases);
        if (host_alias == NULL)
        {
            continue;
        }
        snprintf(buf, sizeof(buf), "S:%s", host_alias->host_alias);
        if (PINT_keyring_has_issuer(ring, buf))
        {
            continue;
        }
        if (config->server_alias &&
            strcmp(host_alias->host_alias, config->server_alias) == 0)
        {
            /* this server could no longer verify its own capabilities */
            gossip_err("Security: reload: TrustStore %s has no usable key "
                       "for this server ('%s')\n", config->keystore_path,
                       buf);
            return -PVFS_ENXIO;
        }
        /* a revoked or retired server key: its capabilities are refused
         * until the server has a new trusted key */
        gossip_err("Security: reload: no usable key for '%s'; its "
                   "capabilities will be refused\n", buf);
        missing++;
    }
    (void) missing;
    return 0;
#else
    if (!cert_mode_server_keys)
    {
        return 0;
    }
    if (load_public_keys(config->keystore_path, ring) < 0)
    {
        return -PVFS_EIO;
    }
    return 0;
#endif
}

/* reload: drop cached credentials and capabilities signed by kid */
static int reload_purge(const unsigned char *kid, void *arg)
{
    int n = 0, r;
    (void) arg;
    (void) r;
#ifdef ENABLE_CREDCACHE
    r = PINT_credcache_purge_by_kid(kid);
    if (r > 0)
    {
        n += r;
    }
#endif
#ifdef ENABLE_CAPCACHE
    r = PINT_capcache_purge_by_kid(kid);
    if (r > 0)
    {
        n += r;
    }
#endif
    (void) kid;
    return n;
}

#ifdef ENABLE_SECURITY_CERT
/* reload: the CA bundle changed; drop every cached certificate mapping
 * and credential, since cache hits skip certificate verification (a
 * certificate from a removed CA must be refused on the next request).
 * Capabilities are server-signed and keep their (short) lifetimes. */
static int reload_purge_ca(void)
{
    int n = 0, r;
    (void) r;
#ifdef ENABLE_CERTCACHE
    r = PINT_certcache_purge_all();
    if (r > 0)
    {
        n += r;
    }
    /* the CA certificate itself is cached as root (file system creation) */
    if (PINT_security_cache_ca_cert() != 0)
    {
        gossip_err("Security: reload: could not cache the new CA "
                   "certificate\n");
    }
#endif
#ifdef ENABLE_CREDCACHE
    r = PINT_credcache_purge_all();
    if (r > 0)
    {
        n += r;
    }
#endif
    return n;
}
#endif

static void swap_str(char **a, char **b)
{
    char *t = *a;
    *a = *b;
    *b = t;
}

/*  PINT_security_reload
 *
 *  SIGHUP: re-read the trust store, RevokedKeyIDs, RevokedKeyIDsFile,
 *  AdminIssuers and the
 *  algorithm policy (CryptoProfile, AllowedAlgorithms, LegacyCryptoCompat)
 *  from newcfg, a freshly parsed configuration.  Called from the server
 *  main loop, never from a signal handler.  On success the security
 *  settings of the live configuration are swapped with newcfg's (so the
 *  caller's release of newcfg frees the old values); on failure nothing
 *  changes and the previous trust store stays active.
 *
 *  returns 0 or a negative PVFS error
 */
int PINT_security_reload(struct server_configuration_s *newcfg)
{
    struct server_configuration_s *live = PINT_server_config_mgr_get_config();
    PINT_security_reload_stats st;
    PINT_keyring *ring;
    const char *store;
    int ret;
#ifdef ENABLE_SECURITY_CERT
    STACK_OF(X509) *new_certs = NULL;
    X509_STORE *ca_store = NULL;
    int ca_changed = 0, ca_purged = 0, ca_count = 0;
#endif

    if (newcfg == NULL || live == NULL)
    {
        return -PVFS_EINVAL;
    }
    gen_mutex_lock(&security_init_mutex);
    if (!security_init_status)
    {
        gen_mutex_unlock(&security_init_mutex);
        return -PVFS_EINVAL;
    }
#ifdef ENABLE_SECURITY_KEY
    store = newcfg->keystore_path;
#else
    store = newcfg->keystore_path ? newcfg->keystore_path : newcfg->ca_file;
    if ((newcfg->keystore_path != NULL) != (cert_mode_server_keys != 0))
    {
        gossip_err("Security: reload: adding or removing KeyStore in pki "
                   "mode needs a restart\n");
        ret = -PVFS_EINVAL;
        goto failed;
    }
    /* the CA bundle (TrustStore/CAFile): parse and validate the new one
     * completely before anything changes */
    if (newcfg->ca_file == NULL)
    {
        gossip_err("Security: reload: no TrustStore (CAFile) set\n");
        ret = -PVFS_EINVAL;
        goto failed;
    }
    ret = PINT_trust_store_load_file(newcfg->ca_file, &ca_store, &new_certs);
    if (ret < 0)
    {
        goto failed;
    }
    ca_count = sk_X509_num(new_certs);
    if (!cert_mode_server_keys &&
        PINT_cert_stack_find_key(new_certs, security_pubkey) < 0)
    {
        /* without a KeyStore, servers sign capabilities with the CA key */
        gossip_err("Security: reload: TrustStore %s no longer holds the CA "
                   "certificate whose key the servers sign with (no "
                   "KeyStore); changing that CA needs a KeyStore or a "
                   "restart\n", newcfg->ca_file);
        ret = -PVFS_EINVAL;
        goto failed;
    }
    if (security_ca_privkey &&
        PINT_cert_stack_find_key(new_certs, security_ca_privkey) < 0)
    {
        gossip_err("Security: reload: CAKeyFile does not match any CA "
                   "certificate in TrustStore %s; change both and restart\n",
                   newcfg->ca_file);
        ret = -PVFS_EINVAL;
        goto failed;
    }
    ca_changed = !PINT_cert_stack_equal(trust_ca_certs, new_certs);
#endif

    ret = PINT_security_policy_reload(newcfg, security_privkey,
                                      reload_load_keys, newcfg,
                                      reload_purge, NULL, &st);
    if (ret < 0)
    {
        goto failed;
    }

#ifdef ENABLE_SECURITY_CERT
    if (ca_changed)
    {
        /* cannot fail from here on */
        PINT_trust_store_swap(ca_store);
        ca_store = NULL;
        sk_X509_pop_free(trust_ca_certs, X509_free);
        trust_ca_certs = new_certs;
        new_certs = NULL;
        X509_free(ca_cert);
        ca_cert = sk_X509_value(trust_ca_certs, 0);
        X509_up_ref(ca_cert);
        ca_purged = reload_purge_ca();
    }
    else
    {
        X509_STORE_free(ca_store);
        ca_store = NULL;
        sk_X509_pop_free(new_certs, X509_free);
        new_certs = NULL;
    }
    swap_str(&live->ca_file, &newcfg->ca_file);
    gossip_err("Security: reload: CA TrustStore %s: %d CA certificate%s, "
               "%s; purged %d cached certificates/credentials\n",
               live->ca_file, ca_count, ca_count == 1 ? "" : "s",
               ca_changed ? "changed" : "unchanged", ca_purged);
#endif
    swap_str(&live->keystore_path, &newcfg->keystore_path);
    swap_str(&live->trust_store, &newcfg->trust_store);
    swap_str(&live->crypto_profile, &newcfg->crypto_profile);
    swap_str(&live->allowed_algorithms, &newcfg->allowed_algorithms);
    swap_str(&live->legacy_crypto_compat, &newcfg->legacy_crypto_compat);
    swap_str(&live->revoked_key_ids, &newcfg->revoked_key_ids);
    swap_str(&live->revoked_key_ids_file, &newcfg->revoked_key_ids_file);
    swap_str(&live->admin_issuers, &newcfg->admin_issuers);

    gossip_err("Security: reload OK: TrustStore %s, CryptoProfile %s: "
               "%d keys, %d revoked kids (%d new), %d keys no longer "
               "trusted; purged %d cached entries for %d kids "
               "(generation %lu)\n", store ? store : "(none)",
               live->crypto_profile ? live->crypto_profile : "modern",
               st.keys, st.revoked, st.newly_revoked, st.removed,
               st.purged_entries, st.purged_kids,
               PINT_security_trust_generation());
    gen_mutex_unlock(&security_init_mutex);
    return 0;

failed:
#ifdef ENABLE_SECURITY_CERT
    if (ca_store)
    {
        X509_STORE_free(ca_store);
    }
    if (new_certs)
    {
        sk_X509_pop_free(new_certs, X509_free);
    }
#endif
    ring = PINT_security_keyring_get();
    {
        char ebuf[64];
        PVFS_strerror_r(ret, ebuf, sizeof(ebuf));
        gossip_err("Security: reload FAILED (%s); keeping the previous "
                   "trust store (%d keys), revocation list and policy\n",
                   ebuf, PINT_keyring_count(ring));
    }
    PINT_security_keyring_put(ring);
    gen_mutex_unlock(&security_init_mutex);
    return ret;
}
#endif /* ENABLE_SECURITY_KEY || ENABLE_SECURITY_CERT */

/* PINT_security_error 
 * Log security errors to gossip, (usually OpenSSL errors)
 */
void PINT_security_error(const char *prefix, int err)
{
    unsigned long sslerr;
    char errstr[256];

    switch (err) {    
    case 0:
        break;
    case -1:
        /* usually a parameter error */
        gossip_err("%s: parameter error\n", prefix);
        break;
    case -PVFS_ESECURITY:
        /* debug OpenSSL error queue */
        while ((sslerr = ERR_get_error()) != 0)
        {
            ERR_error_string_n(sslerr, errstr, 256);
            errstr[255] = '\0';
            gossip_err("%s: OpenSSL error: %s\n", 
                         prefix, errstr);
        }
        break;
    default:
        /* debug PVFS/errno error */
        PVFS_strerror_r(err, errstr, 256);
        errstr[255] = '\0';
        gossip_err("%s: %s\n", prefix, errstr);
    }

}

/*
 * Local variables:
 *  c-indent-level: 4
 *  c-basic-offset: 4
 * End:
 *
 * vim: ts=8 sts=4 sw=4 expandtab
 */
