/*                                                              
 * Copyright (C) 2012 Clemson University and Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 *
 * Certificate declarations                                                                
 *
*/

#ifndef _PINT_CERT_H_
#define _PINT_CERT_H_

#include <openssl/x509.h>

int PINT_init_trust_store(void);

int PINT_add_trusted_certificate(X509 *cert);

void PINT_cleanup_trust_store(void);

int PINT_verify_certificate(X509 *cert);

/* Reloadable trust store (pki mode).  The CA bundle (TrustStore/CAFile) is
 * parsed and validated into a new X509_STORE before it replaces the live
 * one; verifiers hold a reference, so a store being verified against is
 * never freed by a concurrent swap. */

/* parse a PEM file of one or more X.509 CA certificates; fails (and logs
 * why) on a missing, unreadable, empty or corrupt file or a non-CA
 * certificate.  On success *store (one reference) and *certs (owned by
 * the caller, free with sk_X509_pop_free(certs, X509_free)) are set. */
int PINT_trust_store_load_file(const char *path, X509_STORE **store,
                               STACK_OF(X509) **certs);

/* the live store with a reference held (NULL if none); release with
 * PINT_trust_store_put */
X509_STORE *PINT_trust_store_get(void);
void PINT_trust_store_put(X509_STORE *store);

/* make store (whose reference is taken over) the live store and drop the
 * reference to the previous one */
void PINT_trust_store_swap(X509_STORE *store);

/* 1 if both stacks hold the same set of certificates */
int PINT_cert_stack_equal(STACK_OF(X509) *a, STACK_OF(X509) *b);

/* index of the first certificate whose public key matches key, or -1 */
int PINT_cert_stack_find_key(STACK_OF(X509) *certs, EVP_PKEY *key);


/* int PINT_verify_cert_trust(X509 *cert); */

#endif
