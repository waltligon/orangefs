/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Optional client-side object encryption ("OFS-ENC-v1"); see
 * pint-crypto-enc.h for the format.  OpenSSL EVP only; builds with gcc,
 * clang and MSVC.
 */
#if defined(_MSC_VER) && !defined(_CRT_SECURE_NO_WARNINGS)
#define _CRT_SECURE_NO_WARNINGS
#endif

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/crypto.h>
#include <openssl/evp.h>
#include <openssl/hmac.h>
#include <openssl/kdf.h>
#include <openssl/rand.h>
#include <openssl/sha.h>

#include "pint-crypto-enc.h"


#define ENC_LABEL       "OFS-ENC-v1"
#define ENC_LABEL_LEN   10
#define ENC_HDR_LABEL   "OFS-ENC-HDR-v1"
#define ENC_ALG_NAME    "A256GCM"
#define ENC_MAGIC       "OFSENC1"

const char *PINT_enc_strerror(int err)
{
    switch (err)
    {
        case OFS_ENC_OK:         return "success";
        case OFS_ENC_ERR_ARG:    return "invalid argument";
        case OFS_ENC_ERR_CRYPTO: return "cryptographic library failure";
        case OFS_ENC_ERR_AUTH:   return "authentication failed (ciphertext "
                                        "tampered, reordered, truncated or "
                                        "bound to another object)";
        case OFS_ENC_ERR_KEK:    return "cannot unwrap the object key (wrong "
                                        "KEK or tampered header)";
        case OFS_ENC_ERR_FORMAT: return "malformed encryption header";
        case OFS_ENC_ERR_RANGE:  return "offset or length out of range";
        case OFS_ENC_ERR_IO:     return "key file unreadable or malformed";
        case OFS_ENC_ERR_NOMEM:  return "out of memory";
        default:                 return "unknown error";
    }
}

static void put_u32le(unsigned char *p, uint32_t v)
{
    p[0] = (unsigned char) v; p[1] = (unsigned char) (v >> 8);
    p[2] = (unsigned char) (v >> 16); p[3] = (unsigned char) (v >> 24);
}

static void put_u64le(unsigned char *p, uint64_t v)
{
    put_u32le(p, (uint32_t) v);
    put_u32le(p + 4, (uint32_t) (v >> 32));
}

void PINT_enc_oid_from_handle(uint32_t fs_id, uint64_t handle,
                              unsigned char oid[OFS_ENC_OID_LEN])
{
    put_u32le(oid, fs_id);
    put_u64le(oid + 4, handle);
    put_u32le(oid + 12, 0);
}

/* ---------------------------------------------------------------- KEK */

static int hexval(int c)
{
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

int PINT_enc_kek_load(const char *path, unsigned char kek[OFS_ENC_KEK_LEN])
{
    unsigned char buf[256];
    char hex[2 * OFS_ENC_KEK_LEN];
    size_t n, i, nh = 0;
    FILE *f;
    int ret = OFS_ENC_ERR_IO;

    if (path == NULL || kek == NULL)
    {
        return OFS_ENC_ERR_ARG;
    }
    f = fopen(path, "rb");
    if (f == NULL)
    {
        return OFS_ENC_ERR_IO;
    }
    n = fread(buf, 1, sizeof(buf), f);
    fclose(f);

    if (n == OFS_ENC_KEK_LEN)
    {
        /* raw 32 bytes, unless it happens to be 32 hex digits (too short
           for hex anyway, so raw is unambiguous) */
        memcpy(kek, buf, OFS_ENC_KEK_LEN);
        ret = OFS_ENC_OK;
        goto out;
    }
    for (i = 0; i < n; i++)
    {
        if (buf[i] == ' ' || buf[i] == '\n' || buf[i] == '\r' ||
            buf[i] == '\t')
        {
            continue;
        }
        if (hexval(buf[i]) < 0 || nh >= sizeof(hex))
        {
            goto out;
        }
        hex[nh++] = (char) buf[i];
    }
    if (nh != sizeof(hex))
    {
        goto out;
    }
    for (i = 0; i < OFS_ENC_KEK_LEN; i++)
    {
        kek[i] = (unsigned char) ((hexval(hex[2*i]) << 4) |
                                  hexval(hex[2*i+1]));
    }
    ret = OFS_ENC_OK;
out:
    OPENSSL_cleanse(buf, sizeof(buf));
    OPENSSL_cleanse(hex, sizeof(hex));
    return ret;
}

void PINT_enc_kek_default_id(const unsigned char kek[OFS_ENC_KEK_LEN],
                             char out[OFS_ENC_KEK_ID_MAX + 1])
{
    static const char hx[] = "0123456789abcdef";
    unsigned char md[SHA256_DIGEST_LENGTH];
    unsigned int mdlen = 0;
    EVP_MD_CTX *c = EVP_MD_CTX_new();
    int i;

    out[0] = '\0';
    if (c == NULL)
    {
        return;
    }
    if (EVP_DigestInit_ex(c, EVP_sha256(), NULL) == 1 &&
        EVP_DigestUpdate(c, "OFS-ENC-KEK-ID", 14) == 1 &&
        EVP_DigestUpdate(c, kek, OFS_ENC_KEK_LEN) == 1 &&
        EVP_DigestFinal_ex(c, md, &mdlen) == 1)
    {
        out[0] = 'k'; out[1] = '-';
        for (i = 0; i < 8; i++)
        {
            out[2 + 2*i] = hx[md[i] >> 4];
            out[3 + 2*i] = hx[md[i] & 15];
        }
        out[18] = '\0';
    }
    EVP_MD_CTX_free(c);
}

int PINT_enc_kek_id_valid(const char *id)
{
    size_t n, i;

    if (id == NULL)
    {
        return 0;
    }
    n = strlen(id);
    if (n == 0 || n > OFS_ENC_KEK_ID_MAX)
    {
        return 0;
    }
    for (i = 0; i < n; i++)
    {
        char ch = id[i];
        if (!((ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') ||
              (ch >= '0' && ch <= '9') || ch == '-' || ch == '_' ||
              ch == '.' || ch == ':' || ch == '/' || ch == '@'))
        {
            return 0;
        }
    }
    return 1;
}

/* ------------------------------------------------------------- sizes */

int PINT_enc_chunk_size_valid(uint32_t cs)
{
    return cs >= OFS_ENC_MIN_CHUNK_SIZE && cs <= OFS_ENC_MAX_CHUNK_SIZE;
}

uint32_t PINT_enc_stripe_to_chunk(uint64_t stripe, uint64_t max)
{
    uint64_t k, on_disk = 0;

    if (max == 0)
    {
        max = OFS_ENC_DEFAULT_MAX_ON_DISK_CHUNK;
    }
    if (max < OFS_ENC_MIN_ON_DISK_CHUNK)
    {
        max = OFS_ENC_MIN_ON_DISK_CHUNK;
    }
    if (max > OFS_ENC_HARD_MAX_ON_DISK_CHUNK)
    {
        max = OFS_ENC_HARD_MAX_ON_DISK_CHUNK;
    }
    if (stripe < OFS_ENC_MIN_ON_DISK_CHUNK)
    {
        on_disk = OFS_ENC_DEFAULT_STRIPE_SIZE;
    }
    else if (stripe <= max)
    {
        on_disk = stripe;
    }
    else if (stripe % max == 0)
    {
        on_disk = max;
    }
    else
    {
        /* largest exact divisor <= max: smallest k >= ceil(stripe / max)
           with stripe % k == 0 */
        for (k = (stripe + max - 1) / max;
             stripe / k >= OFS_ENC_MIN_ON_DISK_CHUNK; k++)
        {
            if (stripe % k == 0)
            {
                on_disk = stripe / k;
                break;
            }
        }
        if (on_disk == 0)
        {
            on_disk = OFS_ENC_DEFAULT_STRIPE_SIZE;
        }
    }
    /* a 64 KiB fallback above a lowered cap still respects the cap */
    if (on_disk > max)
    {
        on_disk = max;
    }
    return (uint32_t) (on_disk - OFS_ENC_TAG_LEN);
}

int PINT_enc_stripe_from_dist_params(const char *params, size_t len,
                                     uint64_t *stripe)
{
    static const char key[] = "strip_size:";
    size_t i = 0, kl = sizeof(key) - 1;

    if (params == NULL || stripe == NULL)
    {
        return -1;
    }
    while (i < len && params[i] != '\0')
    {
        while (i < len && (params[i] == ',' || params[i] == ';' ||
                           params[i] == ' '))
        {
            i++;
        }
        if (i + kl < len && memcmp(params + i, key, kl) == 0)
        {
            uint64_t v = 0;
            size_t j = i + kl, nd = 0;
            while (j < len && params[j] >= '0' && params[j] <= '9' && nd < 19)
            {
                v = v * 10 + (uint64_t) (params[j] - '0');
                j++; nd++;
            }
            if (nd > 0 && v > 0 && (j == len || params[j] == '\0' ||
                params[j] == ',' || params[j] == ';' || params[j] == ' '))
            {
                *stripe = v;
                return 0;
            }
            return -1;
        }
        while (i < len && params[i] != '\0' && params[i] != ',' &&
               params[i] != ';')
        {
            i++;
        }
    }
    return -1;
}

uint64_t PINT_enc_chunk_count(uint64_t ps, uint32_t cs)
{
    if (cs == 0)
    {
        return 0;
    }
    return (ps + cs - 1) / cs;
}

uint64_t PINT_enc_disk_size(uint64_t ps, uint32_t cs)
{
    return ps + PINT_enc_chunk_count(ps, cs) * OFS_ENC_TAG_LEN;
}

uint32_t PINT_enc_chunk_plain_len(uint64_t ps, uint32_t cs, uint64_t idx)
{
    uint64_t n = PINT_enc_chunk_count(ps, cs);

    if (idx >= n)
    {
        return 0;
    }
    if (idx + 1 < n)
    {
        return cs;
    }
    return (uint32_t) (ps - idx * (uint64_t) cs);
}

int PINT_enc_range(uint64_t ps, uint32_t cs, uint64_t off, uint64_t len,
                   uint64_t *first, uint64_t *nchunks,
                   uint64_t *disk_off, uint64_t *disk_len)
{
    uint64_t last, end, dc = (uint64_t) cs + OFS_ENC_TAG_LEN;

    if (!first || !nchunks || !disk_off || !disk_len ||
        !PINT_enc_chunk_size_valid(cs))
    {
        return OFS_ENC_ERR_ARG;
    }
    if (off > ps || len > ps - off)
    {
        return OFS_ENC_ERR_RANGE;
    }
    if (len == 0)
    {
        *first = off / cs;
        *nchunks = 0; *disk_off = *first * dc; *disk_len = 0;
        return OFS_ENC_OK;
    }
    end = off + len;                      /* exclusive */
    *first = off / cs;
    last = (end - 1) / cs;
    *nchunks = last - *first + 1;
    *disk_off = *first * dc;
    *disk_len = (last - *first) * dc +
                PINT_enc_chunk_plain_len(ps, cs, last) + OFS_ENC_TAG_LEN;
    return OFS_ENC_OK;
}

/* ------------------------------------------------------ key schedule */

static int derive_nonce_key(PINT_enc_ctx *ctx)
{
    EVP_PKEY_CTX *pc = EVP_PKEY_CTX_new_id(EVP_PKEY_HKDF, NULL);
    size_t outlen = sizeof(ctx->nonce_key);
    int ok = 0;

    if (pc == NULL)
    {
        return OFS_ENC_ERR_CRYPTO;
    }
    if (EVP_PKEY_derive_init(pc) == 1 &&
        EVP_PKEY_CTX_set_hkdf_md(pc, EVP_sha256()) == 1 &&
        EVP_PKEY_CTX_set1_hkdf_salt(pc, (const unsigned char *) ENC_LABEL,
                                    ENC_LABEL_LEN) == 1 &&
        EVP_PKEY_CTX_set1_hkdf_key(pc, ctx->dek, OFS_ENC_DEK_LEN) == 1 &&
        EVP_PKEY_CTX_add1_hkdf_info(pc, (const unsigned char *) "nonce-key",
                                    9) == 1 &&
        EVP_PKEY_derive(pc, ctx->nonce_key, &outlen) == 1 &&
        outlen == sizeof(ctx->nonce_key))
    {
        ok = 1;
    }
    EVP_PKEY_CTX_free(pc);
    return ok ? OFS_ENC_OK : OFS_ENC_ERR_CRYPTO;
}

static int chunk_nonce(const PINT_enc_ctx *ctx, uint64_t idx,
                       unsigned char nonce[OFS_ENC_NONCE_LEN])
{
    unsigned char msg[ENC_LABEL_LEN + OFS_ENC_OID_LEN + 8];
    unsigned char md[EVP_MAX_MD_SIZE];
    unsigned int mdlen = 0;

    memcpy(msg, ENC_LABEL, ENC_LABEL_LEN);
    memcpy(msg + ENC_LABEL_LEN, ctx->oid, OFS_ENC_OID_LEN);
    put_u64le(msg + ENC_LABEL_LEN + OFS_ENC_OID_LEN, idx);
    if (HMAC(EVP_sha256(), ctx->nonce_key, (int) sizeof(ctx->nonce_key),
             msg, sizeof(msg), md, &mdlen) == NULL || mdlen < 12)
    {
        return OFS_ENC_ERR_CRYPTO;
    }
    memcpy(nonce, md, OFS_ENC_NONCE_LEN);
    OPENSSL_cleanse(md, sizeof(md));
    return OFS_ENC_OK;
}

#define CHUNK_AAD_LEN (ENC_LABEL_LEN + OFS_ENC_OID_LEN + 8 + 8 + 4 + 1)

static void chunk_aad(const PINT_enc_ctx *ctx, uint64_t idx,
                      unsigned char aad[CHUNK_AAD_LEN])
{
    uint64_t n = PINT_enc_chunk_count(ctx->plaintext_size, ctx->chunk_size);

    memcpy(aad, ENC_LABEL, ENC_LABEL_LEN);
    memcpy(aad + ENC_LABEL_LEN, ctx->oid, OFS_ENC_OID_LEN);
    put_u64le(aad + ENC_LABEL_LEN + OFS_ENC_OID_LEN, idx);
    put_u64le(aad + ENC_LABEL_LEN + OFS_ENC_OID_LEN + 8, ctx->plaintext_size);
    put_u32le(aad + ENC_LABEL_LEN + OFS_ENC_OID_LEN + 16, ctx->chunk_size);
    aad[CHUNK_AAD_LEN - 1] = (unsigned char) (idx + 1 == n ? 1 : 0);
}

/* AES-256-GCM one-shot; enc=1 appends tag to out, enc=0 checks it */
static int gcm(int enc, const unsigned char *key, const unsigned char *iv,
               const unsigned char *aad, size_t aad_len,
               const unsigned char *in, size_t in_len, unsigned char *out,
               unsigned char *tag)
{
    EVP_CIPHER_CTX *c = EVP_CIPHER_CTX_new();
    int len = 0, ok = 0, ret = OFS_ENC_ERR_CRYPTO;

    if (c == NULL)
    {
        return OFS_ENC_ERR_NOMEM;
    }
    if (EVP_CipherInit_ex(c, EVP_aes_256_gcm(), NULL, NULL, NULL, enc) != 1 ||
        EVP_CIPHER_CTX_ctrl(c, EVP_CTRL_GCM_SET_IVLEN, OFS_ENC_NONCE_LEN,
                            NULL) != 1 ||
        EVP_CipherInit_ex(c, NULL, NULL, key, iv, enc) != 1)
    {
        goto out;
    }
    if (aad_len && EVP_CipherUpdate(c, NULL, &len, aad, (int) aad_len) != 1)
    {
        goto out;
    }
    if (in_len && EVP_CipherUpdate(c, out, &len, in, (int) in_len) != 1)
    {
        goto out;
    }
    if (!enc && EVP_CIPHER_CTX_ctrl(c, EVP_CTRL_GCM_SET_TAG,
                                    OFS_ENC_TAG_LEN, tag) != 1)
    {
        goto out;
    }
    ok = EVP_CipherFinal_ex(c, out + in_len, &len);
    if (ok != 1)
    {
        ret = enc ? OFS_ENC_ERR_CRYPTO : OFS_ENC_ERR_AUTH;
        goto out;
    }
    if (enc && EVP_CIPHER_CTX_ctrl(c, EVP_CTRL_GCM_GET_TAG,
                                   OFS_ENC_TAG_LEN, tag) != 1)
    {
        goto out;
    }
    ret = OFS_ENC_OK;
out:
    EVP_CIPHER_CTX_free(c);
    return ret;
}

/* canonical header fields covered by the DEK wrap */
static int header_fields(const PINT_enc_header *hdr, char *buf, size_t n)
{
    int r;
    if (hdr->wrap_kind == OFS_ENC_WRAP_KS1)
    {
        r = snprintf(buf, n, ENC_MAGIC ";alg=" ENC_ALG_NAME ";cs=%lu;ps=%llu"
                     ";kek=%s;wrap=KS1;kv=%lu",
                     (unsigned long) hdr->chunk_size,
                     (unsigned long long) hdr->plaintext_size, hdr->kek_id,
                     (unsigned long) hdr->kek_version);
    }
    else
    {
        r = snprintf(buf, n, ENC_MAGIC ";alg=" ENC_ALG_NAME ";cs=%lu;ps=%llu"
                     ";kek=%s;wrap=" ENC_ALG_NAME,
                     (unsigned long) hdr->chunk_size,
                     (unsigned long long) hdr->plaintext_size, hdr->kek_id);
    }
    if (r < 0 || (size_t) r >= n)
    {
        return -1;
    }
    return r;
}

static int wrap_aad(const PINT_enc_header *hdr,
                    const unsigned char oid[OFS_ENC_OID_LEN],
                    unsigned char *aad, size_t n, size_t *aad_len)
{
    char f[OFS_ENC_HDR_MAX];
    int fl = header_fields(hdr, f, sizeof(f));
    size_t need;

    if (fl < 0)
    {
        return OFS_ENC_ERR_FORMAT;
    }
    need = 14 + OFS_ENC_OID_LEN + (size_t) fl;
    if (need > n)
    {
        return OFS_ENC_ERR_FORMAT;
    }
    memcpy(aad, ENC_HDR_LABEL, 14);
    memcpy(aad + 14, oid, OFS_ENC_OID_LEN);
    memcpy(aad + 14 + OFS_ENC_OID_LEN, f, (size_t) fl);
    *aad_len = need;
    return OFS_ENC_OK;
}

int PINT_enc_ctx_create(PINT_enc_ctx *ctx,
                        const unsigned char oid[OFS_ENC_OID_LEN],
                        uint64_t plaintext_size, uint32_t cs,
                        const unsigned char kek[OFS_ENC_KEK_LEN],
                        const char *kek_id, PINT_enc_header *hdr)
{
    unsigned char aad[OFS_ENC_HDR_MAX + 64];
    size_t aad_len = 0;
    int ret;

    if (!ctx || !oid || !kek || !hdr || !PINT_enc_kek_id_valid(kek_id) ||
        !PINT_enc_chunk_size_valid(cs))
    {
        return OFS_ENC_ERR_ARG;
    }
    memset(ctx, 0, sizeof(*ctx));
    memset(hdr, 0, sizeof(*hdr));
    hdr->plaintext_size = plaintext_size;
    hdr->chunk_size = cs;
    strcpy(hdr->kek_id, kek_id);

    if (RAND_bytes(ctx->dek, OFS_ENC_DEK_LEN) != 1 ||
        RAND_bytes(hdr->wrap_nonce, OFS_ENC_NONCE_LEN) != 1)
    {
        ret = OFS_ENC_ERR_CRYPTO;
        goto fail;
    }
    ret = wrap_aad(hdr, oid, aad, sizeof(aad), &aad_len);
    if (ret != OFS_ENC_OK)
    {
        goto fail;
    }
    ret = gcm(1, kek, hdr->wrap_nonce, aad, aad_len, ctx->dek,
              OFS_ENC_DEK_LEN, hdr->wrapped_dek,
              hdr->wrapped_dek + OFS_ENC_DEK_LEN);
    if (ret != OFS_ENC_OK)
    {
        goto fail;
    }
    memcpy(ctx->oid, oid, OFS_ENC_OID_LEN);
    ctx->plaintext_size = plaintext_size;
    ctx->chunk_size = cs;
    ret = derive_nonce_key(ctx);
    if (ret != OFS_ENC_OK)
    {
        goto fail;
    }
    ctx->ready = 1;
    return OFS_ENC_OK;
fail:
    PINT_enc_ctx_cleanse(ctx);
    return ret;
}

int PINT_enc_ctx_open(PINT_enc_ctx *ctx,
                      const unsigned char oid[OFS_ENC_OID_LEN],
                      const unsigned char kek[OFS_ENC_KEK_LEN],
                      const PINT_enc_header *hdr)
{
    unsigned char aad[OFS_ENC_HDR_MAX + 64];
    unsigned char tag[OFS_ENC_TAG_LEN];
    size_t aad_len = 0;
    int ret;

    if (!ctx || !oid || !kek || !hdr)
    {
        return OFS_ENC_ERR_ARG;
    }
    memset(ctx, 0, sizeof(*ctx));
    if (!PINT_enc_chunk_size_valid(hdr->chunk_size) ||
        !PINT_enc_kek_id_valid(hdr->kek_id))
    {
        return OFS_ENC_ERR_FORMAT;
    }
    ret = wrap_aad(hdr, oid, aad, sizeof(aad), &aad_len);
    if (ret != OFS_ENC_OK)
    {
        return ret;
    }
    memcpy(tag, hdr->wrapped_dek + OFS_ENC_DEK_LEN, OFS_ENC_TAG_LEN);
    ret = gcm(0, kek, hdr->wrap_nonce, aad, aad_len, hdr->wrapped_dek,
              OFS_ENC_DEK_LEN, ctx->dek, tag);
    if (ret != OFS_ENC_OK)
    {
        PINT_enc_ctx_cleanse(ctx);
        return ret == OFS_ENC_ERR_AUTH ? OFS_ENC_ERR_KEK : ret;
    }
    memcpy(ctx->oid, oid, OFS_ENC_OID_LEN);
    ctx->plaintext_size = hdr->plaintext_size;
    ctx->chunk_size = hdr->chunk_size;
    ret = derive_nonce_key(ctx);
    if (ret != OFS_ENC_OK)
    {
        PINT_enc_ctx_cleanse(ctx);
        return ret;
    }
    ctx->ready = 1;
    return OFS_ENC_OK;
}

int PINT_enc_ctx_install_dek(PINT_enc_ctx *ctx,
                             const unsigned char oid[OFS_ENC_OID_LEN],
                             uint64_t plaintext_size, uint32_t cs,
                             const unsigned char dek[OFS_ENC_DEK_LEN])
{
    int ret;

    if (!ctx || !oid || !dek || !PINT_enc_chunk_size_valid(cs))
    {
        return OFS_ENC_ERR_ARG;
    }
    memset(ctx, 0, sizeof(*ctx));
    memcpy(ctx->dek, dek, OFS_ENC_DEK_LEN);
    memcpy(ctx->oid, oid, OFS_ENC_OID_LEN);
    ctx->plaintext_size = plaintext_size;
    ctx->chunk_size = cs;
    ret = derive_nonce_key(ctx);
    if (ret != OFS_ENC_OK)
    {
        PINT_enc_ctx_cleanse(ctx);
        return ret;
    }
    ctx->ready = 1;
    return OFS_ENC_OK;
}

void PINT_enc_ctx_cleanse(PINT_enc_ctx *ctx)
{
    if (ctx != NULL)
    {
        OPENSSL_cleanse(ctx, sizeof(*ctx));
    }
}

/* ------------------------------------------------------------ chunks */

int PINT_enc_encrypt_chunk(const PINT_enc_ctx *ctx, uint64_t idx,
                           const unsigned char *in, uint32_t in_len,
                           unsigned char *out)
{
    unsigned char nonce[OFS_ENC_NONCE_LEN], aad[CHUNK_AAD_LEN];
    int ret;

    if (!ctx || !ctx->ready || !out || (in_len && !in))
    {
        return OFS_ENC_ERR_ARG;
    }
    if (idx >= PINT_enc_chunk_count(ctx->plaintext_size, ctx->chunk_size) ||
        in_len != PINT_enc_chunk_plain_len(ctx->plaintext_size, ctx->chunk_size, idx))
    {
        return OFS_ENC_ERR_RANGE;
    }
    ret = chunk_nonce(ctx, idx, nonce);
    if (ret != OFS_ENC_OK)
    {
        return ret;
    }
    chunk_aad(ctx, idx, aad);
    return gcm(1, ctx->dek, nonce, aad, sizeof(aad), in, in_len, out,
               out + in_len);
}

int PINT_enc_decrypt_chunk(const PINT_enc_ctx *ctx, uint64_t idx,
                           const unsigned char *in, uint32_t in_len,
                           unsigned char *out)
{
    unsigned char nonce[OFS_ENC_NONCE_LEN], aad[CHUNK_AAD_LEN];
    unsigned char tag[OFS_ENC_TAG_LEN];
    uint32_t pl;
    int ret;

    if (!ctx || !ctx->ready || !in || in_len < OFS_ENC_TAG_LEN)
    {
        return OFS_ENC_ERR_ARG;
    }
    pl = in_len - OFS_ENC_TAG_LEN;
    if (pl && !out)
    {
        return OFS_ENC_ERR_ARG;
    }
    if (idx >= PINT_enc_chunk_count(ctx->plaintext_size, ctx->chunk_size) ||
        pl != PINT_enc_chunk_plain_len(ctx->plaintext_size, ctx->chunk_size, idx))
    {
        /* a short or long chunk is a truncation/extension */
        return OFS_ENC_ERR_AUTH;
    }
    ret = chunk_nonce(ctx, idx, nonce);
    if (ret != OFS_ENC_OK)
    {
        return ret;
    }
    chunk_aad(ctx, idx, aad);
    memcpy(tag, in + pl, OFS_ENC_TAG_LEN);
    ret = gcm(0, ctx->dek, nonce, aad, sizeof(aad), in, pl, out, tag);
    if (ret != OFS_ENC_OK && pl)
    {
        /* never release unauthenticated plaintext */
        OPENSSL_cleanse(out, pl);
    }
    return ret;
}

/* ------------------------------------------------------------ header */

int PINT_enc_header_encode(const PINT_enc_header *hdr, char *buf,
                           size_t buf_len, size_t *out_len)
{
    char f[OFS_ENC_HDR_MAX];
    unsigned char wn[24], wd[128];
    int fl, r;

    if (!hdr || !buf || !PINT_enc_kek_id_valid(hdr->kek_id) ||
        !PINT_enc_chunk_size_valid(hdr->chunk_size))
    {
        return OFS_ENC_ERR_ARG;
    }
    fl = header_fields(hdr, f, sizeof(f));
    if (fl < 0)
    {
        return OFS_ENC_ERR_FORMAT;
    }
    if (hdr->wrap_kind == OFS_ENC_WRAP_KS1)
    {
        /* 76 bytes is not a multiple of 3, so the encoding carries '=' padding. */
        EVP_EncodeBlock(wd, hdr->ks_wrapped, OFS_ENC_KS_WRAPPED_LEN);
        r = snprintf(buf, buf_len, "%s;wd=%s", f, (char *) wd);
    }
    else
    {
        EVP_EncodeBlock(wn, hdr->wrap_nonce, OFS_ENC_NONCE_LEN);     /* 16 */
        EVP_EncodeBlock(wd, hdr->wrapped_dek, OFS_ENC_WRAPPED_LEN);  /* 64 */
        r = snprintf(buf, buf_len, "%s;wn=%s;wd=%s", f, (char *) wn,
                     (char *) wd);
    }
    if (r < 0 || (size_t) r >= buf_len)
    {
        return OFS_ENC_ERR_ARG;
    }
    if (out_len)
    {
        *out_len = (size_t) r;
    }
    return OFS_ENC_OK;
}

/* canonical unsigned decimal (no sign, no leading zeros) */
static int parse_dec(const char *s, uint64_t *v)
{
    size_t n = strlen(s), i;
    uint64_t x = 0;

    if (n == 0 || n > 19 || (n > 1 && s[0] == '0'))
    {
        return -1;
    }
    for (i = 0; i < n; i++)
    {
        if (s[i] < '0' || s[i] > '9')
        {
            return -1;
        }
        x = x * 10 + (uint64_t) (s[i] - '0');
    }
    *v = x;
    return 0;
}

/* split on ';' in place (portable strtok_r; empty fields are kept so a
   doubled separator is rejected) */
static char *next_field(char **pp)
{
    char *s = *pp, *e;

    if (s == NULL)
    {
        return NULL;
    }
    e = strchr(s, ';');
    if (e != NULL)
    {
        *e = '\0';
        *pp = e + 1;
    }
    else
    {
        *pp = NULL;
    }
    return s;
}

static int b64_exact(const char *s, size_t sl, unsigned char *out,
                     size_t want)
{
    unsigned char tmp[128];
    int n;
    size_t expect = ((want + 2) / 3) * 4;

    if (sl != expect || sl > 160 || want > sizeof(tmp))
    {
        return -1;
    }
    /* Local wrap fields are multiples of 3 and have no '='.  KS wraps may pad. */
    if (want % 3 == 0 && memchr(s, '=', sl) != NULL)
    {
        return -1;
    }
    n = EVP_DecodeBlock(tmp, (const unsigned char *) s, (int) sl);
    if (n < (int) want)
    {
        return -1;
    }
    /* DecodeBlock counts padding bytes in its return value. */
    if (want % 3 == 0 && n != (int) want)
    {
        return -1;
    }
    memcpy(out, tmp, want);
    return 0;
}

int PINT_enc_header_decode(const char *buf, size_t len,
                           PINT_enc_header *hdr)
{
    char s[OFS_ENC_HDR_MAX + 1], chk[OFS_ENC_HDR_MAX];
    char *p, *tok;
    int seen = 0, fl;

    if (!buf || !hdr)
    {
        return OFS_ENC_ERR_ARG;
    }
    /* xattr values may or may not carry the trailing NUL */
    while (len > 0 && buf[len - 1] == '\0')
    {
        len--;
    }
    if (len == 0 || len > OFS_ENC_HDR_MAX || memchr(buf, '\0', len))
    {
        return OFS_ENC_ERR_FORMAT;
    }
    memcpy(s, buf, len);
    s[len] = '\0';
    memset(hdr, 0, sizeof(*hdr));

    p = s;
    for (tok = next_field(&p); tok; tok = next_field(&p))
    {
        char *eq = strchr(tok, '=');
        if (seen == 0)
        {
            if (strcmp(tok, ENC_MAGIC) != 0) return OFS_ENC_ERR_FORMAT;
            seen |= 1;
            continue;
        }
        if (eq == NULL) return OFS_ENC_ERR_FORMAT;
        *eq++ = '\0';
        if (!strcmp(tok, "alg") && !(seen & 2))
        {
            if (strcmp(eq, ENC_ALG_NAME)) return OFS_ENC_ERR_FORMAT;
            seen |= 2;
        }
        else if (!strcmp(tok, "cs") && !(seen & 4))
        {
            uint64_t v;
            if (parse_dec(eq, &v) || v > OFS_ENC_MAX_CHUNK_SIZE ||
                !PINT_enc_chunk_size_valid((uint32_t) v))
                return OFS_ENC_ERR_FORMAT;
            hdr->chunk_size = (uint32_t) v;
            seen |= 4;
        }
        else if (!strcmp(tok, "ps") && !(seen & 8))
        {
            char *end = NULL;
            if (*eq < '0' || *eq > '9' || strlen(eq) > 20)
                return OFS_ENC_ERR_FORMAT;
            hdr->plaintext_size = (uint64_t) strtoull(eq, &end, 10);
            if (end == NULL || *end != '\0') return OFS_ENC_ERR_FORMAT;
            seen |= 8;
        }
        else if (!strcmp(tok, "kek") && !(seen & 16))
        {
            if (!PINT_enc_kek_id_valid(eq)) return OFS_ENC_ERR_FORMAT;
            strcpy(hdr->kek_id, eq);
            seen |= 16;
        }
        else if (!strcmp(tok, "wrap") && !(seen & 32))
        {
            if (!strcmp(eq, ENC_ALG_NAME))
            {
                hdr->wrap_kind = OFS_ENC_WRAP_LOCAL;
            }
            else if (!strcmp(eq, "KS1"))
            {
                hdr->wrap_kind = OFS_ENC_WRAP_KS1;
            }
            else
            {
                return OFS_ENC_ERR_FORMAT;
            }
            seen |= 32;
        }
        else if (!strcmp(tok, "kv") && !(seen & 256))
        {
            uint64_t v;
            if (parse_dec(eq, &v) || v == 0 || v > 0xffffffffu)
                return OFS_ENC_ERR_FORMAT;
            hdr->kek_version = (uint32_t) v;
            seen |= 256;
        }
        else if (!strcmp(tok, "wn") && !(seen & 64))
        {
            if (b64_exact(eq, strlen(eq), hdr->wrap_nonce,
                          OFS_ENC_NONCE_LEN)) return OFS_ENC_ERR_FORMAT;
            seen |= 64;
        }
        else if (!strcmp(tok, "wd") && !(seen & 128))
        {
            if (hdr->wrap_kind == OFS_ENC_WRAP_KS1)
            {
                if (b64_exact(eq, strlen(eq), hdr->ks_wrapped,
                              OFS_ENC_KS_WRAPPED_LEN))
                    return OFS_ENC_ERR_FORMAT;
            }
            else if (b64_exact(eq, strlen(eq), hdr->wrapped_dek,
                               OFS_ENC_WRAPPED_LEN))
            {
                return OFS_ENC_ERR_FORMAT;
            }
            seen |= 128;
        }
        else
        {
            return OFS_ENC_ERR_FORMAT;
        }
    }
    if (hdr->wrap_kind == OFS_ENC_WRAP_KS1)
    {
        /* magic, alg, cs, ps, kek, wrap, kv, wd.  No local wrap nonce. */
        if (seen != (1|2|4|8|16|32|128|256))
        {
            return OFS_ENC_ERR_FORMAT;
        }
    }
    else if (seen != 255)
    {
        return OFS_ENC_ERR_FORMAT;
    }
    /* accept only the canonical encoding */
    fl = PINT_enc_header_encode(hdr, chk, sizeof(chk), NULL);
    if (fl != OFS_ENC_OK || strlen(chk) != len || memcmp(chk, buf, len))
    {
        return OFS_ENC_ERR_FORMAT;
    }
    return OFS_ENC_OK;
}

/* ------------------------------------------------- directory policy */

#define ENC_POL_MAGIC   "OFSENCPOL1"

int PINT_enc_policy_init(PINT_enc_policy *pol, const char *kek_id,
                         uint32_t cs)
{
    if (pol == NULL || !PINT_enc_kek_id_valid(kek_id) ||
        !PINT_enc_chunk_size_valid(cs))
    {
        return OFS_ENC_ERR_ARG;
    }
    memset(pol, 0, sizeof(*pol));
    pol->version = 1;
    pol->chunk_size = cs;
    strcpy(pol->kek_id, kek_id);
    return OFS_ENC_OK;
}

int PINT_enc_policy_valid(const PINT_enc_policy *pol)
{
    return pol != NULL && pol->version == 1 &&
           PINT_enc_chunk_size_valid(pol->chunk_size) &&
           PINT_enc_kek_id_valid(pol->kek_id);
}

int PINT_enc_policy_encode(const PINT_enc_policy *pol, char *buf,
                           size_t buf_len, size_t *out_len)
{
    int r;

    if (!PINT_enc_policy_valid(pol) || buf == NULL)
    {
        return OFS_ENC_ERR_ARG;
    }
    r = snprintf(buf, buf_len, ENC_POL_MAGIC ";v=1;alg=" ENC_ALG_NAME
                 ";cs=%lu;kek=%s", (unsigned long) pol->chunk_size,
                 pol->kek_id);
    if (r < 0 || (size_t) r >= buf_len)
    {
        return OFS_ENC_ERR_ARG;
    }
    if (out_len)
    {
        *out_len = (size_t) r;
    }
    return OFS_ENC_OK;
}

int PINT_enc_policy_decode(const char *buf, size_t len,
                           PINT_enc_policy *pol)
{
    static const char pre[] = ENC_POL_MAGIC ";v=1;alg=" ENC_ALG_NAME ";cs=";
    char s[OFS_ENC_POLICY_MAX + 1], chk[OFS_ENC_POLICY_MAX + 1];
    char *num, *kek;
    size_t pl = sizeof(pre) - 1;
    uint64_t cs;

    if (buf == NULL || pol == NULL)
    {
        return OFS_ENC_ERR_ARG;
    }
    memset(pol, 0, sizeof(*pol));
    while (len > 0 && buf[len - 1] == '\0')
    {
        len--;
    }
    if (len <= pl || len > OFS_ENC_POLICY_MAX ||
        memchr(buf, '\0', len) || memcmp(buf, pre, pl) != 0)
    {
        return OFS_ENC_ERR_FORMAT;
    }
    memcpy(s, buf, len);
    s[len] = '\0';
    num = s + pl;
    kek = strstr(num, ";kek=");
    if (kek == NULL)
    {
        return OFS_ENC_ERR_FORMAT;
    }
    *kek = '\0';
    kek += 5;
    if (parse_dec(num, &cs) || cs > OFS_ENC_MAX_CHUNK_SIZE ||
        PINT_enc_policy_init(pol, kek, (uint32_t) cs) != OFS_ENC_OK ||
        PINT_enc_policy_encode(pol, chk, sizeof(chk), NULL) != OFS_ENC_OK ||
        strlen(chk) != len || memcmp(chk, buf, len) != 0)
    {
        memset(pol, 0, sizeof(*pol));
        return OFS_ENC_ERR_FORMAT;
    }
    return OFS_ENC_OK;
}

int PINT_enc_kek_ring_lookup(const char *path, const char *kek_id,
                             unsigned char kek[OFS_ENC_KEK_LEN])
{
    char line[512];
    FILE *f;
    int ret = OFS_ENC_ERR_KEK, i;

    if (path == NULL || kek == NULL || !PINT_enc_kek_id_valid(kek_id))
    {
        return OFS_ENC_ERR_ARG;
    }
    f = fopen(path, "r");
    if (f == NULL)
    {
        return OFS_ENC_ERR_IO;
    }
    while (fgets(line, sizeof(line), f) != NULL)
    {
        char *p = line, *id, *hex;
        size_t n = strlen(line);

        if (n == sizeof(line) - 1 && line[n - 1] != '\n')
        {
            ret = OFS_ENC_ERR_IO;           /* over-long line */
            break;
        }
        while (*p == ' ' || *p == '\t') p++;
        if (*p == '#' || *p == '\n' || *p == '\r' || *p == '\0')
        {
            continue;
        }
        id = p;
        while (*p && *p != ' ' && *p != '\t') p++;
        if (*p == '\0')
        {
            ret = OFS_ENC_ERR_IO;
            break;
        }
        *p++ = '\0';
        while (*p == ' ' || *p == '\t') p++;
        hex = p;
        while (*p && *p != '\n' && *p != '\r' && *p != ' ' && *p != '\t')
            p++;
        *p = '\0';
        if (!PINT_enc_kek_id_valid(id) ||
            strlen(hex) != 2 * OFS_ENC_KEK_LEN)
        {
            ret = OFS_ENC_ERR_IO;
            break;
        }
        for (i = 0; i < 2 * (int) OFS_ENC_KEK_LEN; i++)
        {
            if (hexval(hex[i]) < 0)
            {
                ret = OFS_ENC_ERR_IO;
                goto done;
            }
        }
        if (strcmp(id, kek_id) == 0)
        {
            for (i = 0; i < (int) OFS_ENC_KEK_LEN; i++)
            {
                kek[i] = (unsigned char) ((hexval(hex[2*i]) << 4) |
                                          hexval(hex[2*i+1]));
            }
            ret = OFS_ENC_OK;
            break;
        }
    }
done:
    OPENSSL_cleanse(line, sizeof(line));
    fclose(f);
    return ret;
}
