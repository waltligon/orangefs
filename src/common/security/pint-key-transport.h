/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Key transport for the certificate-mode user certificate request:
 * RSA-OAEP (SHA-256, MGF1-SHA-256) over fixed-size blocks, using only the
 * OpenSSL 3 EVP_PKEY API.  Decryption can optionally fall back to RSA
 * PKCS#1 v1.5 for clients from releases before this change (only when
 * LegacyCryptoCompat is enabled on the server).
 */
#ifndef PINT_KEY_TRANSPORT_H
#define PINT_KEY_TRANSPORT_H

#include <stddef.h>
#include <openssl/evp.h>

/* largest plaintext per block for this RSA public key (k - 66), 0 if the
 * key is not RSA */
size_t PINT_kt_block_plaintext(EVP_PKEY *key);

/* encrypt inlen bytes into ceil(inlen/block) RSA blocks; *out is malloc'd.
 * returns 0 or -1 */
int PINT_kt_encrypt(EVP_PKEY *pub, const unsigned char *in, size_t inlen,
                    unsigned char **out, size_t *outlen);

/* decrypt a sequence of RSA blocks; *out is malloc'd (and NUL terminated
 * one byte past *outlen for convenience).  allow_pkcs1: accept the
 * pre-OAEP padding (only with LegacyCryptoCompat).  returns 0 for OAEP,
 * PINT_KT_LEGACY_PKCS1 (1) if the PKCS#1 v1.5 fallback was needed (so the
 * caller can warn), or -1 */
#define PINT_KT_LEGACY_PKCS1 1
int PINT_kt_decrypt(EVP_PKEY *priv, int allow_pkcs1,
                    const unsigned char *in, size_t inlen,
                    unsigned char **out, size_t *outlen);

#endif /* PINT_KEY_TRANSPORT_H */
