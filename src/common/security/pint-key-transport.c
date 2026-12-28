/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * RSA-OAEP key transport; see pint-key-transport.h.
 */
#include <stdlib.h>
#include <string.h>

#include <openssl/evp.h>
#include <openssl/rsa.h>
#include <openssl/err.h>

#include "pint-key-transport.h"

#define OAEP_OVERHEAD (2 * 32 + 2)   /* SHA-256 */

static int is_rsa(EVP_PKEY *key)
{
    return key && EVP_PKEY_base_id(key) == EVP_PKEY_RSA;
}

size_t PINT_kt_block_plaintext(EVP_PKEY *key)
{
    int k;
    if (!is_rsa(key))
    {
        return 0;
    }
    k = EVP_PKEY_get_size(key);
    return k > OAEP_OVERHEAD ? (size_t) (k - OAEP_OVERHEAD) : 0;
}

static EVP_PKEY_CTX *oaep_ctx(EVP_PKEY *key, int encrypt, int pkcs1)
{
    EVP_PKEY_CTX *ctx = EVP_PKEY_CTX_new(key, NULL);
    if (ctx == NULL)
    {
        return NULL;
    }
    if ((encrypt ? EVP_PKEY_encrypt_init(ctx) : EVP_PKEY_decrypt_init(ctx))
        <= 0)
    {
        goto fail;
    }
    if (pkcs1)
    {
        if (EVP_PKEY_CTX_set_rsa_padding(ctx, RSA_PKCS1_PADDING) <= 0)
            goto fail;
        return ctx;
    }
    if (EVP_PKEY_CTX_set_rsa_padding(ctx, RSA_PKCS1_OAEP_PADDING) <= 0 ||
        EVP_PKEY_CTX_set_rsa_oaep_md(ctx, EVP_sha256()) <= 0 ||
        EVP_PKEY_CTX_set_rsa_mgf1_md(ctx, EVP_sha256()) <= 0)
    {
        goto fail;
    }
    return ctx;
fail:
    EVP_PKEY_CTX_free(ctx);
    return NULL;
}

int PINT_kt_encrypt(EVP_PKEY *pub, const unsigned char *in, size_t inlen,
                    unsigned char **out, size_t *outlen)
{
    size_t block = PINT_kt_block_plaintext(pub), k, nblocks, off, n, olen;
    EVP_PKEY_CTX *ctx;
    unsigned char *buf;

    if (block == 0 || in == NULL || inlen == 0 || out == NULL ||
        outlen == NULL)
    {
        return -1;
    }
    k = (size_t) EVP_PKEY_get_size(pub);
    nblocks = (inlen + block - 1) / block;
    buf = malloc(nblocks * k);
    if (buf == NULL)
    {
        return -1;
    }
    ctx = oaep_ctx(pub, 1, 0);
    if (ctx == NULL)
    {
        free(buf);
        return -1;
    }
    for (off = 0, n = 0; off < inlen; off += block, n++)
    {
        size_t len = inlen - off < block ? inlen - off : block;
        olen = k;
        if (EVP_PKEY_encrypt(ctx, buf + n * k, &olen, in + off, len) <= 0 ||
            olen != k)
        {
            EVP_PKEY_CTX_free(ctx);
            free(buf);
            return -1;
        }
    }
    EVP_PKEY_CTX_free(ctx);
    *out = buf;
    *outlen = nblocks * k;
    return 0;
}

static int decrypt_all(EVP_PKEY *priv, int pkcs1, const unsigned char *in,
                       size_t inlen, unsigned char *buf, size_t *total)
{
    size_t k = (size_t) EVP_PKEY_get_size(priv), off, olen;
    EVP_PKEY_CTX *ctx = oaep_ctx(priv, 0, pkcs1);
    if (ctx == NULL)
    {
        return -1;
    }
    *total = 0;
    for (off = 0; off < inlen; off += k)
    {
        olen = k;
        if (EVP_PKEY_decrypt(ctx, buf + *total, &olen, in + off, k) <= 0)
        {
            EVP_PKEY_CTX_free(ctx);
            ERR_clear_error();
            return -1;
        }
        *total += olen;
    }
    EVP_PKEY_CTX_free(ctx);
    return 0;
}

int PINT_kt_decrypt(EVP_PKEY *priv, int allow_pkcs1,
                    const unsigned char *in, size_t inlen,
                    unsigned char **out, size_t *outlen)
{
    size_t k, total = 0;
    unsigned char *buf;
    int legacy = 0;

    if (!is_rsa(priv) || in == NULL || out == NULL || outlen == NULL)
    {
        return -1;
    }
    k = (size_t) EVP_PKEY_get_size(priv);
    if (inlen == 0 || inlen % k != 0)
    {
        return -1;
    }
    buf = malloc(inlen + 1);
    if (buf == NULL)
    {
        return -1;
    }
    if (decrypt_all(priv, 0, in, inlen, buf, &total) != 0)
    {
        if (!allow_pkcs1 || decrypt_all(priv, 1, in, inlen, buf, &total) != 0)
        {
            OPENSSL_cleanse(buf, inlen + 1);
            free(buf);
            return -1;
        }
        legacy = PINT_KT_LEGACY_PKCS1;
    }
    buf[total] = '\0';
    *out = buf;
    *outlen = total;
    return legacy;
}
