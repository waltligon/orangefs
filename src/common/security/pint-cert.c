/*                                                              
 * Copyright (C) 2012 Clemson University and Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 *
 * Certificate functions
 *                                                               
*/

#include <stdlib.h>
#include <string.h>

#include <openssl/err.h>
#include <openssl/pem.h>
#include <openssl/x509v3.h>

#include "pvfs2-internal.h"
#include "pvfs2-types.h"
#include "pvfs2-debug.h"
#include "gossip.h"
#include "gen-locks.h"
#include "pint-security.h"

#include "pint-cert.h"

X509_STORE *trust_store;

/* guards the trust_store pointer (not the store's contents, which are
 * never modified once the store is live) */
static gen_mutex_t trust_store_mutex = GEN_MUTEX_INITIALIZER;

static int verify_certificate_cb(int ok, X509_STORE_CTX *ctx);

static X509_STORE *new_store(void)
{
    X509_STORE *store = X509_STORE_new();

    if (store != NULL)
    {
        /* set once here rather than on every verify, so a live store is
         * never written to */
        X509_STORE_set_verify_cb(store, verify_certificate_cb);
    }
    return store;
}

/* initialize the global trust store */
int PINT_init_trust_store()
{
    X509_STORE *store = new_store();

    if (store == NULL)
    {
        return -PVFS_ESECURITY;
    }
    PINT_trust_store_swap(store);

    return 0;
}

int PINT_trust_store_load_file(const char *path, X509_STORE **store_out,
                               STACK_OF(X509) **certs_out)
{
    STACK_OF(X509) *certs = NULL;
    X509_STORE *store = NULL;
    BIO *bio = NULL;
    X509 *x;
    unsigned long e;
    char subject[256];
    int i, ret = -PVFS_EINVAL;

    if (store_out == NULL || certs_out == NULL)
    {
        return -PVFS_EINVAL;
    }
    *store_out = NULL;
    *certs_out = NULL;
    if (path == NULL || path[0] == '\0')
    {
        gossip_err("Security: no CA certificate file (TrustStore/CAFile) "
                   "set\n");
        return -PVFS_EINVAL;
    }
    ERR_clear_error();
    bio = BIO_new_file(path, "r");
    if (bio == NULL)
    {
        gossip_err("Security: cannot read CA certificate file %s\n", path);
        ERR_clear_error();
        return -PVFS_EIO;
    }
    certs = sk_X509_new_null();
    if (certs == NULL)
    {
        ret = -PVFS_ENOMEM;
        goto fail;
    }
    while ((x = PEM_read_bio_X509(bio, NULL, NULL, NULL)) != NULL)
    {
        if (!sk_X509_push(certs, x))
        {
            X509_free(x);
            ret = -PVFS_ENOMEM;
            goto fail;
        }
    }
    /* the loop ends with "no start line" at end of file; anything else
     * (bad base64, truncated block, bad DER) means a corrupt file */
    e = ERR_peek_last_error();
    if (e != 0 && !(ERR_GET_LIB(e) == ERR_LIB_PEM &&
                    ERR_GET_REASON(e) == PEM_R_NO_START_LINE))
    {
        const char *why = ERR_reason_error_string(e);
        gossip_err("Security: CA certificate file %s is corrupt (%s)\n",
                   path, why ? why : "unknown error");
        goto fail;
    }
    ERR_clear_error();
    if (sk_X509_num(certs) == 0)
    {
        gossip_err("Security: CA certificate file %s holds no PEM "
                   "certificates\n", path);
        goto fail;
    }
    store = new_store();
    if (store == NULL)
    {
        ret = -PVFS_ENOMEM;
        goto fail;
    }
    for (i = 0; i < sk_X509_num(certs); i++)
    {
        x = sk_X509_value(certs, i);
        subject[0] = '\0';
        X509_NAME_oneline(X509_get_subject_name(x), subject, sizeof(subject));
        subject[sizeof(subject) - 1] = '\0';
        if (X509_check_ca(x) == 0)
        {
            gossip_err("Security: %s: %s is not a CA certificate\n", path,
                       subject);
            goto fail;
        }
        if (X509_cmp_current_time(X509_get0_notAfter(x)) < 0)
        {
            /* kept (it may still verify nothing), but say so */
            gossip_err("Security: %s: CA certificate %s has expired\n", path,
                       subject);
        }
        if (!X509_STORE_add_cert(store, x))
        {
            gossip_err("Security: %s: could not add CA certificate %s\n",
                       path, subject);
            ret = -PVFS_ESECURITY;
            goto fail;
        }
    }
    BIO_free(bio);
    *store_out = store;
    *certs_out = certs;
    return 0;

fail:
    ERR_clear_error();
    if (store != NULL)
    {
        X509_STORE_free(store);
    }
    if (certs != NULL)
    {
        sk_X509_pop_free(certs, X509_free);
    }
    BIO_free(bio);
    return ret;
}

X509_STORE *PINT_trust_store_get(void)
{
    X509_STORE *store;

    gen_mutex_lock(&trust_store_mutex);
    store = trust_store;
    if (store != NULL && !X509_STORE_up_ref(store))
    {
        store = NULL;
    }
    gen_mutex_unlock(&trust_store_mutex);
    return store;
}

void PINT_trust_store_put(X509_STORE *store)
{
    if (store != NULL)
    {
        X509_STORE_free(store);
    }
}

void PINT_trust_store_swap(X509_STORE *store)
{
    X509_STORE *old;

    gen_mutex_lock(&trust_store_mutex);
    old = trust_store;
    trust_store = store;
    gen_mutex_unlock(&trust_store_mutex);
    if (old != NULL)
    {
        X509_STORE_free(old);
    }
}

static int stack_has(STACK_OF(X509) *s, X509 *x)
{
    int i;

    for (i = 0; i < sk_X509_num(s); i++)
    {
        if (X509_cmp(sk_X509_value(s, i), x) == 0)
        {
            return 1;
        }
    }
    return 0;
}

int PINT_cert_stack_equal(STACK_OF(X509) *a, STACK_OF(X509) *b)
{
    int i;

    if (a == NULL || b == NULL)
    {
        return a == b;
    }
    for (i = 0; i < sk_X509_num(a); i++)
    {
        if (!stack_has(b, sk_X509_value(a, i)))
        {
            return 0;
        }
    }
    for (i = 0; i < sk_X509_num(b); i++)
    {
        if (!stack_has(a, sk_X509_value(b, i)))
        {
            return 0;
        }
    }
    return 1;
}

int PINT_cert_stack_find_key(STACK_OF(X509) *certs, EVP_PKEY *key)
{
    EVP_PKEY *pub;
    int i;

    if (certs == NULL || key == NULL)
    {
        return -1;
    }
    for (i = 0; i < sk_X509_num(certs); i++)
    {
        pub = X509_get0_pubkey(sk_X509_value(certs, i));
        if (pub != NULL && EVP_PKEY_eq(pub, key) == 1)
        {
            return i;
        }
    }
    return -1;
}

/* add a certificate to the trust store
   (usually the CA certificate */
int PINT_add_trusted_certificate(X509 *cert)
{
    int ret;

    if (trust_store == NULL)
    {
        return -PVFS_ESECURITY;
    }
    ret = X509_STORE_add_cert(trust_store, cert);

    if (!ret)
    {
        return -PVFS_ESECURITY;
    }

    return 0;
}

/* free the global trust store */
void PINT_cleanup_trust_store()
{
    PINT_trust_store_swap(NULL);

}

/* callback to output errors to gossip */
static int verify_certificate_cb(int ok, X509_STORE_CTX *ctx)
{
    int err;
    X509 *cert;
    X509_NAME *subject;
    char buf[256] = "(unknown)";

    if (!ok)
    {
        /* get cert subject */
        cert = X509_STORE_CTX_get_current_cert(ctx);
        if (cert != NULL)
        {
            subject = X509_get_subject_name(cert);
            if (subject != NULL) 
            {
                X509_NAME_oneline(subject, buf, sizeof(buf));
                buf[255] = '\0';
            }
        }
        gossip_err("Certificate %s has a verification error:\n", buf);
        err = X509_STORE_CTX_get_error(ctx);
        gossip_err("Error %d at depth %d: %s\n", err,
                   X509_STORE_CTX_get_error_depth(ctx), 
                   X509_verify_cert_error_string(err));
    }

    return ok;
}

/* verify the certificate and see if it is trusted */
int PINT_verify_certificate(X509 *cert)
{
    X509_STORE_CTX *ctx;
    X509_STORE *store;
    int ret;

    if (cert == NULL)
    {
        return -1;
    }

    /* a reference: a SIGHUP reload may swap the live store meanwhile */
    store = PINT_trust_store_get();
    if (store == NULL)
    {
        gossip_err("%s: no trust store\n", __func__);
        return -PVFS_ESECURITY;
    }

    /* create and set up the context (the logging callback is set on the
     * store when it is created) */
    ctx = X509_STORE_CTX_new();
    if (ctx == NULL)
    {
        PINT_security_error(__func__, -PVFS_ESECURITY);
        PINT_trust_store_put(store);

        return -PVFS_ESECURITY;
    }

    ret = X509_STORE_CTX_init(ctx, store, cert, NULL);
    if (ret == 0)
    {
        PINT_security_error(__func__, -PVFS_ESECURITY);

        X509_STORE_CTX_cleanup(ctx);
        X509_STORE_CTX_free(ctx);
        PINT_trust_store_put(store);

        return -PVFS_ESECURITY;
    }

    /* verify that the cert is trusted by the CA cert */
    ret = (X509_verify_cert(ctx) > 0) ? 0 : -PVFS_ESECURITY;

    /* wrapup */
    X509_STORE_CTX_cleanup(ctx);
    X509_STORE_CTX_free(ctx);
    PINT_trust_store_put(store);

    return ret;
}

