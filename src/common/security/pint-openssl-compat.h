/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * OpenSSL library initialization without the pre-1.1 APIs that are
 * deprecated (and removed with OPENSSL_NO_DEPRECATED) in OpenSSL 3.
 */
#ifndef PINT_OPENSSL_COMPAT_H
#define PINT_OPENSSL_COMPAT_H

#include <openssl/opensslv.h>
#include <openssl/crypto.h>
#include <openssl/err.h>
#include <openssl/evp.h>

#if OPENSSL_VERSION_NUMBER >= 0x10100000L
/* OpenSSL >= 1.1 loads error strings and algorithms on demand, cleans up
 * at exit and is thread safe without application locking callbacks */
#define PINT_OPENSSL_INIT() \
    OPENSSL_init_crypto(OPENSSL_INIT_LOAD_CRYPTO_STRINGS | \
                        OPENSSL_INIT_ADD_ALL_CIPHERS | \
                        OPENSSL_INIT_ADD_ALL_DIGESTS, NULL)
#define PINT_OPENSSL_CLEANUP() do { } while (0)
#else
#define PINT_OPENSSL_INIT() \
    do { ERR_load_crypto_strings(); OpenSSL_add_all_algorithms(); } while (0)
#define PINT_OPENSSL_CLEANUP() \
    do { EVP_cleanup(); ERR_free_strings(); } while (0)
#endif

#endif /* PINT_OPENSSL_COMPAT_H */
