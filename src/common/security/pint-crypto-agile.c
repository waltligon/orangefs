/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Crypto-agile signature envelope; see pint-crypto-agile.h.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <ctype.h>
#ifdef _WIN32
/* MSVC has no <strings.h>; _stricmp is the CRT equivalent */
#define strcasecmp _stricmp
#else
#include <strings.h>
#endif

#include <openssl/opensslv.h>
#include <openssl/evp.h>
#include <openssl/err.h>
#include <openssl/rsa.h>
#include <openssl/x509.h>
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
#include <openssl/core_names.h>
#endif

#include "pint-crypto-agile.h"
#include "pint-keyring.h"

#if OPENSSL_VERSION_NUMBER < 0x30000000L
#define EVP_PKEY_get_size EVP_PKEY_size
#define EVP_PKEY_get_bits EVP_PKEY_bits
#endif

static const char sig_label[] = "OrangeFS-signature-v1";

static const struct
{
    int alg;
    const char *name;
} alg_names[] = {
    { PINT_SIG_ALG_ED25519,           "ed25519" },
    { PINT_SIG_ALG_ECDSA_P256_SHA256, "ecdsa-p256-sha256" },
    { PINT_SIG_ALG_ECDSA_P384_SHA384, "ecdsa-p384-sha384" },
    { PINT_SIG_ALG_RSA_PSS_SHA256,    "rsa-pss-sha256" },
    { PINT_SIG_ALG_RSA_PSS_SHA384,    "rsa-pss-sha384" },
    { PINT_SIG_ALG_ED448,             "ed448" },
    { PINT_SIG_ALG_ML_DSA_44,         "ml-dsa-44" },
    { PINT_SIG_ALG_ML_DSA_65,         "ml-dsa-65" },
    { PINT_SIG_ALG_ML_DSA_87,         "ml-dsa-87" },
    { PINT_SIG_ALG_LEGACY_RSA_SHA1,   "legacy-rsa-sha1" },
    { 0, NULL }
};

uint32_t PINT_sig_alg_bit(int alg)
{
    switch (alg)
    {
    case PINT_SIG_ALG_ED25519:           return 1u << 0;
    case PINT_SIG_ALG_ECDSA_P256_SHA256: return 1u << 1;
    case PINT_SIG_ALG_ECDSA_P384_SHA384: return 1u << 2;
    case PINT_SIG_ALG_RSA_PSS_SHA256:    return 1u << 3;
    case PINT_SIG_ALG_RSA_PSS_SHA384:    return 1u << 4;
    case PINT_SIG_ALG_ED448:             return 1u << 5;
    case PINT_SIG_ALG_ML_DSA_44:         return 1u << 8;
    case PINT_SIG_ALG_ML_DSA_65:         return 1u << 9;
    case PINT_SIG_ALG_ML_DSA_87:         return 1u << 10;
    case PINT_SIG_ALG_LEGACY_RSA_SHA1:   return 1u << 31;
    default:                             return 0;
    }
}

const char *PINT_sig_alg_name(int alg)
{
    int i;
    for (i = 0; alg_names[i].name; i++)
    {
        if (alg_names[i].alg == alg)
        {
            return alg_names[i].name;
        }
    }
    return "unknown";
}

int PINT_sig_alg_from_name(const char *name)
{
    int i;
    if (name == NULL)
    {
        return PINT_SIG_EINVAL;
    }
    for (i = 0; alg_names[i].name; i++)
    {
        if (strcasecmp(alg_names[i].name, name) == 0)
        {
            return alg_names[i].alg;
        }
    }
    return PINT_SIG_EUNKNOWNALG;
}

static int is_ml_dsa(int alg)
{
    return alg == PINT_SIG_ALG_ML_DSA_44 || alg == PINT_SIG_ALG_ML_DSA_65 ||
           alg == PINT_SIG_ALG_ML_DSA_87;
}

int PINT_sig_alg_supported(int alg)
{
    if (PINT_sig_alg_bit(alg) == 0)
    {
        return 0;
    }
    if (is_ml_dsa(alg))
    {
#if OPENSSL_VERSION_NUMBER >= 0x30500000L
        EVP_SIGNATURE *s = EVP_SIGNATURE_fetch(NULL, "ML-DSA-44", NULL);
        if (s == NULL)
        {
            ERR_clear_error();
            return 0;
        }
        EVP_SIGNATURE_free(s);
        return 1;
#else
        return 0;
#endif
    }
    return 1;
}

const char *PINT_sig_strerror(int err)
{
    switch (err)
    {
    case PINT_SIG_OK:          return "success";
    case PINT_SIG_EINVAL:      return "invalid argument";
    case PINT_SIG_ENOMEM:      return "out of memory";
    case PINT_SIG_ETOOBIG:     return "signature exceeds size limit";
    case PINT_SIG_EMALFORMED:  return "malformed signature envelope";
    case PINT_SIG_EUNKNOWNALG: return "unknown signature algorithm";
    case PINT_SIG_EPOLICY:     return "signature algorithm not allowed by policy";
    case PINT_SIG_ELEGACY:     return "legacy RSA/SHA-1 signature rejected "
                                      "(legacy crypto compatibility disabled)";
    case PINT_SIG_EUNKNOWNKID: return "unknown key id";
    case PINT_SIG_EREVOKED:    return "key id revoked";
    case PINT_SIG_EISSUER:     return "key not bound to issuer";
    case PINT_SIG_EKEYTYPE:    return "algorithm does not match key";
    case PINT_SIG_EBADSIG:     return "signature verification failed";
    case PINT_SIG_ECRYPTO:     return "OpenSSL error";
    default:                   return "unknown error";
    }
}

void PINT_sig_policy_default(PINT_sig_policy *policy)
{
    policy->allowed = PINT_sig_alg_bit(PINT_SIG_ALG_ED25519) |
                      PINT_sig_alg_bit(PINT_SIG_ALG_ECDSA_P256_SHA256) |
                      PINT_sig_alg_bit(PINT_SIG_ALG_ECDSA_P384_SHA384) |
                      PINT_sig_alg_bit(PINT_SIG_ALG_RSA_PSS_SHA256) |
                      PINT_sig_alg_bit(PINT_SIG_ALG_RSA_PSS_SHA384);
    policy->legacy_compat = 0;
}

static int profile_is(const char *name, const char *profile)
{
    const char *a = name, *b = profile;
    for (; *a && *b; a++, b++)
    {
        char ca = *a, cb = *b;
        if (ca >= 'A' && ca <= 'Z') ca = (char) (ca - 'A' + 'a');
        if (ca != cb)
        {
            return 0;
        }
    }
    return *a == '\0' && *b == '\0';
}

int PINT_sig_profile_valid(const char *name)
{
    return name == NULL || name[0] == '\0' || profile_is(name, "modern") ||
           profile_is(name, "strict") || profile_is(name, "compat");
}

static int legacy_yes(const char *s)
{
    return profile_is(s, "yes") || profile_is(s, "true") ||
           (s[0] == '1' && s[1] == '\0');
}

int PINT_sig_policy_from_config(PINT_sig_policy *policy, const char *profile,
                                const char *allowed, const char *legacy,
                                char *badname, size_t badname_len)
{
    int ret;

    if (policy == NULL)
    {
        return PINT_SIG_EINVAL;
    }
    PINT_sig_policy_default(policy);
    if (profile && profile[0] != '\0' && !profile_is(profile, "modern"))
    {
        if (profile_is(profile, "strict"))
        {
            policy->allowed = PINT_sig_alg_bit(PINT_SIG_ALG_ED25519) |
                              PINT_sig_alg_bit(PINT_SIG_ALG_ECDSA_P384_SHA384);
        }
        else if (profile_is(profile, "compat"))
        {
            policy->legacy_compat = 1;
        }
        else
        {
            if (badname && badname_len)
            {
                snprintf(badname, badname_len, "%s", profile);
            }
            return PINT_SIG_EINVAL;
        }
    }
    if (legacy)
    {
        policy->legacy_compat = legacy_yes(legacy);
    }
    if (allowed)
    {
        ret = PINT_sig_policy_set_allowed(policy, allowed, badname,
                                          badname_len);
        if (ret != PINT_SIG_OK)
        {
            return ret;
        }
        if (policy->allowed & PINT_sig_alg_bit(PINT_SIG_ALG_LEGACY_RSA_SHA1))
        {
            policy->allowed &=
                ~PINT_sig_alg_bit(PINT_SIG_ALG_LEGACY_RSA_SHA1);
            policy->legacy_compat = 1;
        }
    }
    return PINT_SIG_OK;
}

int PINT_sig_policy_set_allowed(PINT_sig_policy *policy, const char *list,
                                char *badname, size_t badname_len)
{
    char tok[64];
    const char *p = list;
    uint32_t mask = 0;
    size_t n;
    int alg;

    if (policy == NULL || list == NULL)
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
        if (n >= sizeof(tok))
        {
            n = sizeof(tok) - 1;
        }
        memcpy(tok, p, n);
        tok[n] = '\0';
        while (*p && !isspace((unsigned char) *p) && *p != ',')
        {
            p++;
        }
        alg = PINT_sig_alg_from_name(tok);
        if (alg < 0)
        {
            if (badname && badname_len)
            {
                strncpy(badname, tok, badname_len - 1);
                badname[badname_len - 1] = '\0';
            }
            return PINT_SIG_EUNKNOWNALG;
        }
        mask |= PINT_sig_alg_bit(alg);
    }
    policy->allowed = mask;
    return PINT_SIG_OK;
}

int PINT_sig_policy_allows(const PINT_sig_policy *policy, int alg)
{
    if (policy == NULL)
    {
        return 0;
    }
    if (alg == PINT_SIG_ALG_LEGACY_RSA_SHA1)
    {
        return policy->legacy_compat != 0;
    }
    return (policy->allowed & PINT_sig_alg_bit(alg)) != 0;
}

/* EC curve bit size, or 0 if the key is not EC */
static int ec_bits(EVP_PKEY *key)
{
    if (EVP_PKEY_base_id(key) != EVP_PKEY_EC)
    {
        return 0;
    }
    return EVP_PKEY_get_bits(key);
}

static int key_is(EVP_PKEY *key, const char *name)
{
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
    return EVP_PKEY_is_a(key, name);
#else
    (void) key; (void) name;
    return 0;
#endif
}

int PINT_sig_alg_matches_key(int alg, EVP_PKEY *key)
{
    if (key == NULL)
    {
        return 0;
    }
    switch (alg)
    {
    case PINT_SIG_ALG_ED25519:
        return EVP_PKEY_base_id(key) == EVP_PKEY_ED25519;
    case PINT_SIG_ALG_ED448:
        return EVP_PKEY_base_id(key) == EVP_PKEY_ED448;
    case PINT_SIG_ALG_ECDSA_P256_SHA256:
        return ec_bits(key) == 256;
    case PINT_SIG_ALG_ECDSA_P384_SHA384:
        return ec_bits(key) == 384;
    case PINT_SIG_ALG_RSA_PSS_SHA256:
    case PINT_SIG_ALG_RSA_PSS_SHA384:
        return (EVP_PKEY_base_id(key) == EVP_PKEY_RSA ||
                EVP_PKEY_base_id(key) == EVP_PKEY_RSA_PSS) &&
               EVP_PKEY_get_bits(key) >= 2048;
    case PINT_SIG_ALG_LEGACY_RSA_SHA1:
        return EVP_PKEY_base_id(key) == EVP_PKEY_RSA;
    case PINT_SIG_ALG_ML_DSA_44:
        return key_is(key, "ML-DSA-44");
    case PINT_SIG_ALG_ML_DSA_65:
        return key_is(key, "ML-DSA-65");
    case PINT_SIG_ALG_ML_DSA_87:
        return key_is(key, "ML-DSA-87");
    default:
        return 0;
    }
}

int PINT_sig_alg_for_key(EVP_PKEY *key, int preferred)
{
    if (key == NULL)
    {
        return PINT_SIG_EINVAL;
    }
    if (preferred > 0)
    {
        if (!PINT_sig_alg_supported(preferred))
        {
            return PINT_SIG_EUNKNOWNALG;
        }
        return PINT_sig_alg_matches_key(preferred, key) ?
               preferred : PINT_SIG_EKEYTYPE;
    }
    switch (EVP_PKEY_base_id(key))
    {
    case EVP_PKEY_ED25519:
        return PINT_SIG_ALG_ED25519;
    case EVP_PKEY_ED448:
        return PINT_SIG_ALG_ED448;
    case EVP_PKEY_EC:
        if (ec_bits(key) == 256) return PINT_SIG_ALG_ECDSA_P256_SHA256;
        if (ec_bits(key) == 384) return PINT_SIG_ALG_ECDSA_P384_SHA384;
        return PINT_SIG_EKEYTYPE;
    case EVP_PKEY_RSA:
    case EVP_PKEY_RSA_PSS:
        return EVP_PKEY_get_bits(key) >= 2048 ?
               PINT_SIG_ALG_RSA_PSS_SHA256 : PINT_SIG_EKEYTYPE;
    default:
        if (key_is(key, "ML-DSA-44")) return PINT_SIG_ALG_ML_DSA_44;
        if (key_is(key, "ML-DSA-65")) return PINT_SIG_ALG_ML_DSA_65;
        if (key_is(key, "ML-DSA-87")) return PINT_SIG_ALG_ML_DSA_87;
        return PINT_SIG_EKEYTYPE;
    }
}

int PINT_sig_key_id(EVP_PKEY *key, unsigned char kid[PINT_SIG_KID_LEN])
{
    unsigned char *der = NULL;
    unsigned char md[EVP_MAX_MD_SIZE];
    unsigned int mdlen = 0;
    int len;

    if (key == NULL || kid == NULL)
    {
        return PINT_SIG_EINVAL;
    }
    len = i2d_PUBKEY(key, &der);
    if (len <= 0)
    {
        return PINT_SIG_ECRYPTO;
    }
    if (!EVP_Digest(der, (size_t) len, md, &mdlen, EVP_sha256(), NULL))
    {
        OPENSSL_free(der);
        return PINT_SIG_ECRYPTO;
    }
    OPENSSL_free(der);
    memcpy(kid, md, PINT_SIG_KID_LEN);
    return PINT_SIG_OK;
}

char *PINT_sig_kid_to_hex(const unsigned char kid[PINT_SIG_KID_LEN],
                          char *buf)
{
    static const char hx[] = "0123456789abcdef";
    int i;
    for (i = 0; i < PINT_SIG_KID_LEN; i++)
    {
        buf[2 * i] = hx[kid[i] >> 4];
        buf[2 * i + 1] = hx[kid[i] & 0xf];
    }
    buf[2 * PINT_SIG_KID_LEN] = '\0';
    return buf;
}

static int hexval(int c)
{
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

int PINT_sig_kid_from_hex(const char *hex, unsigned char kid[PINT_SIG_KID_LEN])
{
    int i, hi, lo;
    if (hex == NULL || strlen(hex) != 2 * PINT_SIG_KID_LEN)
    {
        return PINT_SIG_EINVAL;
    }
    for (i = 0; i < PINT_SIG_KID_LEN; i++)
    {
        hi = hexval((unsigned char) hex[2 * i]);
        lo = hexval((unsigned char) hex[2 * i + 1]);
        if (hi < 0 || lo < 0)
        {
            return PINT_SIG_EINVAL;
        }
        kid[i] = (unsigned char) ((hi << 4) | lo);
    }
    return PINT_SIG_OK;
}

uint32_t PINT_sig_max_size(EVP_PKEY *key, int alg)
{
    int raw = key ? EVP_PKEY_get_size(key) : 0;
    if (raw <= 0)
    {
        return 0;
    }
    if (alg == PINT_SIG_ALG_LEGACY_RSA_SHA1)
    {
        return (uint32_t) raw;
    }
    return (uint32_t) raw + PINT_SIG_OVERHEAD;
}

/* digest name for the algorithm; NULL for one-shot (EdDSA, ML-DSA) */
static const char *alg_md_name(int alg)
{
    switch (alg)
    {
    case PINT_SIG_ALG_ECDSA_P256_SHA256:
    case PINT_SIG_ALG_RSA_PSS_SHA256:
        return "SHA256";
    case PINT_SIG_ALG_ECDSA_P384_SHA384:
    case PINT_SIG_ALG_RSA_PSS_SHA384:
        return "SHA384";
    case PINT_SIG_ALG_LEGACY_RSA_SHA1:
        return "SHA1";
    default:
        return NULL;
    }
}

static const EVP_MD *alg_md(int alg)
{
    const char *n = alg_md_name(alg);
    if (n == NULL) return NULL;
    if (strcmp(n, "SHA256") == 0) return EVP_sha256();
    if (strcmp(n, "SHA384") == 0) return EVP_sha384();
    return EVP_sha1();
}

/* build the exact byte string that is signed */
static int build_tbs(int context, const unsigned char *hdr, size_t hdr_len,
                     const PINT_sig_seg *segs, int nsegs,
                     unsigned char **tbs, size_t *tbs_len)
{
    size_t total = 0, off = 0;
    unsigned char *buf;
    int i;

    if (hdr)
    {
        total += sizeof(sig_label) + 1 + hdr_len;
    }
    for (i = 0; i < nsegs; i++)
    {
        if (segs[i].len && segs[i].base == NULL)
        {
            return PINT_SIG_EINVAL;
        }
        total += segs[i].len;
    }
    buf = malloc(total ? total : 1);
    if (buf == NULL)
    {
        return PINT_SIG_ENOMEM;
    }
    if (hdr)
    {
        /* label including its NUL terminator, then context, then header */
        memcpy(buf, sig_label, sizeof(sig_label));
        off = sizeof(sig_label);
        buf[off++] = (unsigned char) context;
        memcpy(buf + off, hdr, hdr_len);
        off += hdr_len;
    }
    for (i = 0; i < nsegs; i++)
    {
        if (segs[i].len)
        {
            memcpy(buf + off, segs[i].base, segs[i].len);
            off += segs[i].len;
        }
    }
    *tbs = buf;
    *tbs_len = off;
    return PINT_SIG_OK;
}

static int setup_pkey_ctx(EVP_PKEY_CTX *pctx, int alg)
{
    if (alg == PINT_SIG_ALG_RSA_PSS_SHA256 ||
        alg == PINT_SIG_ALG_RSA_PSS_SHA384)
    {
        if (EVP_PKEY_CTX_set_rsa_padding(pctx, RSA_PKCS1_PSS_PADDING) <= 0 ||
            EVP_PKEY_CTX_set_rsa_pss_saltlen(pctx, RSA_PSS_SALTLEN_DIGEST) <= 0 ||
            EVP_PKEY_CTX_set_rsa_mgf1_md(pctx, alg_md(alg)) <= 0)
        {
            return 0;
        }
    }
    else if (alg == PINT_SIG_ALG_LEGACY_RSA_SHA1)
    {
        if (EVP_PKEY_CTX_set_rsa_padding(pctx, RSA_PKCS1_PADDING) <= 0)
        {
            return 0;
        }
    }
    return 1;
}

static int raw_sign(int alg, EVP_PKEY *key, const unsigned char *tbs,
                    size_t tbs_len, unsigned char **sig, size_t *sig_len)
{
    EVP_MD_CTX *ctx = EVP_MD_CTX_new();
    EVP_PKEY_CTX *pctx = NULL;
    unsigned char *buf = NULL;
    size_t len = 0;
    int ret = PINT_SIG_ECRYPTO;

    if (ctx == NULL)
    {
        return PINT_SIG_ENOMEM;
    }
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
    if (EVP_DigestSignInit_ex(ctx, &pctx, alg_md_name(alg), NULL, NULL,
                              key, NULL) != 1)
#else
    if (EVP_DigestSignInit(ctx, &pctx, alg_md(alg), NULL, key) != 1)
#endif
    {
        goto out;
    }
    if (!setup_pkey_ctx(pctx, alg))
    {
        goto out;
    }
    if (EVP_DigestSign(ctx, NULL, &len, tbs, tbs_len) != 1)
    {
        goto out;
    }
    buf = malloc(len);
    if (buf == NULL)
    {
        ret = PINT_SIG_ENOMEM;
        goto out;
    }
    if (EVP_DigestSign(ctx, buf, &len, tbs, tbs_len) != 1)
    {
        goto out;
    }
    *sig = buf;
    *sig_len = len;
    buf = NULL;
    ret = PINT_SIG_OK;
out:
    free(buf);
    EVP_MD_CTX_free(ctx);
    return ret;
}

static int raw_verify(int alg, EVP_PKEY *key, const unsigned char *tbs,
                      size_t tbs_len, const unsigned char *sig,
                      size_t sig_len)
{
    EVP_MD_CTX *ctx = EVP_MD_CTX_new();
    EVP_PKEY_CTX *pctx = NULL;
    int ret = PINT_SIG_ECRYPTO, r;

    if (ctx == NULL)
    {
        return PINT_SIG_ENOMEM;
    }
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
    if (EVP_DigestVerifyInit_ex(ctx, &pctx, alg_md_name(alg), NULL, NULL,
                                key, NULL) != 1)
#else
    if (EVP_DigestVerifyInit(ctx, &pctx, alg_md(alg), NULL, key) != 1)
#endif
    {
        goto out;
    }
    if (!setup_pkey_ctx(pctx, alg))
    {
        goto out;
    }
    r = EVP_DigestVerify(ctx, sig, sig_len, tbs, tbs_len);
    ret = (r == 1) ? PINT_SIG_OK : PINT_SIG_EBADSIG;
out:
    /* a failed verification leaves errors queued; they are not ours */
    ERR_clear_error();
    EVP_MD_CTX_free(ctx);
    return ret;
}

int PINT_sig_sign(int context, int alg, EVP_PKEY *key,
                  const PINT_sig_seg *segs, int nsegs,
                  unsigned char *out, uint32_t out_max, uint32_t *out_len)
{
    unsigned char hdr[PINT_SIG_HDR_LEN];
    unsigned char *tbs = NULL, *raw = NULL;
    size_t tbs_len = 0, raw_len = 0;
    int ret;

    if (key == NULL || out == NULL || out_len == NULL || nsegs < 0 ||
        (nsegs > 0 && segs == NULL))
    {
        return PINT_SIG_EINVAL;
    }
    if (!PINT_sig_alg_supported(alg))
    {
        return PINT_SIG_EUNKNOWNALG;
    }
    if (!PINT_sig_alg_matches_key(alg, key))
    {
        return PINT_SIG_EKEYTYPE;
    }

    if (alg == PINT_SIG_ALG_LEGACY_RSA_SHA1)
    {
        ret = build_tbs(context, NULL, 0, segs, nsegs, &tbs, &tbs_len);
    }
    else
    {
        hdr[0] = PINT_SIG_MAGIC0;
        hdr[1] = PINT_SIG_MAGIC1;
        hdr[2] = PINT_SIG_MAGIC2;
        hdr[3] = PINT_SIG_ENVELOPE_V1;
        hdr[4] = (unsigned char) alg;
        hdr[5] = PINT_SIG_KID_LEN;
        ret = PINT_sig_key_id(key, hdr + 6);
        if (ret == PINT_SIG_OK)
        {
            ret = build_tbs(context, hdr, sizeof(hdr), segs, nsegs,
                            &tbs, &tbs_len);
        }
    }
    if (ret != PINT_SIG_OK)
    {
        return ret;
    }

    ret = raw_sign(alg, key, tbs, tbs_len, &raw, &raw_len);
    free(tbs);
    if (ret != PINT_SIG_OK)
    {
        return ret;
    }

    if (alg == PINT_SIG_ALG_LEGACY_RSA_SHA1)
    {
        if (raw_len > out_max)
        {
            ret = PINT_SIG_ETOOBIG;
            goto out;
        }
        memcpy(out, raw, raw_len);
        *out_len = (uint32_t) raw_len;
    }
    else
    {
        if (raw_len > 0xffff || raw_len + PINT_SIG_OVERHEAD > out_max)
        {
            ret = PINT_SIG_ETOOBIG;
            goto out;
        }
        memcpy(out, hdr, sizeof(hdr));
        out[PINT_SIG_HDR_LEN] = (unsigned char) (raw_len >> 8);
        out[PINT_SIG_HDR_LEN + 1] = (unsigned char) (raw_len & 0xff);
        memcpy(out + PINT_SIG_OVERHEAD, raw, raw_len);
        *out_len = (uint32_t) (raw_len + PINT_SIG_OVERHEAD);
    }
    ret = PINT_SIG_OK;
out:
    OPENSSL_cleanse(raw, raw_len);
    free(raw);
    return ret;
}

int PINT_sig_parse(const unsigned char *sig, uint32_t sig_len,
                   PINT_sig_envelope *env)
{
    uint32_t n;

    if (sig == NULL || env == NULL)
    {
        return PINT_SIG_EINVAL;
    }
    if (sig_len < 4 || sig[0] != PINT_SIG_MAGIC0 ||
        sig[1] != PINT_SIG_MAGIC1 || sig[2] != PINT_SIG_MAGIC2 ||
        sig[3] != PINT_SIG_ENVELOPE_V1)
    {
        /* not an envelope: pre-agility (legacy) signature */
        return PINT_SIG_ELEGACY;
    }
    if (sig_len < PINT_SIG_OVERHEAD || sig[5] != PINT_SIG_KID_LEN)
    {
        return PINT_SIG_EMALFORMED;
    }
    n = ((uint32_t) sig[PINT_SIG_HDR_LEN] << 8) | sig[PINT_SIG_HDR_LEN + 1];
    if (n == 0 || n + PINT_SIG_OVERHEAD != sig_len)
    {
        return PINT_SIG_EMALFORMED;
    }
    env->version = sig[3];
    env->alg = sig[4];
    memcpy(env->kid, sig + 6, PINT_SIG_KID_LEN);
    env->sig = sig + PINT_SIG_OVERHEAD;
    env->sig_len = n;
    if (env->alg == PINT_SIG_ALG_LEGACY_RSA_SHA1 ||
        PINT_sig_alg_bit(env->alg) == 0)
    {
        /* legacy is never valid inside an envelope */
        return PINT_SIG_EUNKNOWNALG;
    }
    return PINT_SIG_OK;
}

static int verify_legacy(const PINT_sig_policy *policy,
                         PINT_keyring *keyring, const char *issuer,
                         EVP_PKEY *bound_key, const PINT_sig_seg *segs,
                         int nsegs, const unsigned char *sig,
                         uint32_t sig_len)
{
    unsigned char kid[PINT_SIG_KID_LEN];
    unsigned char *tbs = NULL;
    size_t tbs_len = 0;
    EVP_PKEY *key;
    int ret, idx, saw_key = 0;

    if (!PINT_sig_policy_allows(policy, PINT_SIG_ALG_LEGACY_RSA_SHA1))
    {
        return PINT_SIG_ELEGACY;
    }
    ret = build_tbs(0, NULL, 0, segs, nsegs, &tbs, &tbs_len);
    if (ret != PINT_SIG_OK)
    {
        return ret;
    }

    if (bound_key)
    {
        ret = PINT_SIG_EKEYTYPE;
        if (PINT_sig_alg_matches_key(PINT_SIG_ALG_LEGACY_RSA_SHA1, bound_key))
        {
            if (keyring && PINT_sig_key_id(bound_key, kid) == PINT_SIG_OK &&
                PINT_keyring_is_revoked(keyring, kid))
            {
                ret = PINT_SIG_EREVOKED;
            }
            else
            {
                ret = raw_verify(PINT_SIG_ALG_LEGACY_RSA_SHA1, bound_key,
                                 tbs, tbs_len, sig, sig_len);
            }
        }
        free(tbs);
        return ret;
    }

    /* no kid: try every non-revoked RSA key bound to the issuer; an
     * unnamed issuer never matches (fail closed) */
    ret = (issuer == NULL || issuer[0] == '\0') ? PINT_SIG_EISSUER :
                                                   PINT_SIG_EUNKNOWNKID;
    if (keyring && issuer && issuer[0] != '\0')
    {
        for (idx = 0;
             (key = PINT_keyring_by_issuer(keyring, issuer, idx)) != NULL;
             idx++)
        {
            if (!PINT_sig_alg_matches_key(PINT_SIG_ALG_LEGACY_RSA_SHA1, key))
            {
                EVP_PKEY_free(key);
                continue;
            }
            saw_key = 1;
            ret = raw_verify(PINT_SIG_ALG_LEGACY_RSA_SHA1, key, tbs, tbs_len,
                             sig, sig_len);
            EVP_PKEY_free(key);
            if (ret == PINT_SIG_OK)
            {
                break;
            }
        }
        if (ret != PINT_SIG_OK && saw_key)
        {
            ret = PINT_SIG_EBADSIG;
        }
    }
    free(tbs);
    return ret;
}

int PINT_sig_verify(int context, const PINT_sig_policy *policy,
                    struct PINT_keyring *keyring, const char *issuer,
                    EVP_PKEY *bound_key,
                    const PINT_sig_seg *segs, int nsegs,
                    const unsigned char *sig, uint32_t sig_len,
                    int *alg_out)
{
    PINT_sig_envelope env;
    unsigned char kid[PINT_SIG_KID_LEN];
    unsigned char *tbs = NULL;
    size_t tbs_len = 0;
    EVP_PKEY *key = NULL, *ring_key = NULL;
    int ret;

    if (policy == NULL || sig == NULL || sig_len == 0 || nsegs < 0 ||
        (nsegs > 0 && segs == NULL))
    {
        return PINT_SIG_EINVAL;
    }
    /* an issuer, when given, must be a real name; with no bound key the
     * issuer is what the key ring binding is checked against, so it is
     * mandatory (fail closed) */
    if ((issuer != NULL && issuer[0] == '\0') ||
        (issuer == NULL && bound_key == NULL))
    {
        return PINT_SIG_EISSUER;
    }

    ret = PINT_sig_parse(sig, sig_len, &env);
    if (ret == PINT_SIG_ELEGACY)
    {
        if (alg_out)
        {
            *alg_out = PINT_SIG_ALG_LEGACY_RSA_SHA1;
        }
        return verify_legacy(policy, keyring, issuer, bound_key, segs, nsegs,
                             sig, sig_len);
    }
    if (ret != PINT_SIG_OK)
    {
        return ret;
    }
    if (alg_out)
    {
        *alg_out = env.alg;
    }
    if (!PINT_sig_alg_supported(env.alg))
    {
        return PINT_SIG_EUNKNOWNALG;
    }
    if (!PINT_sig_policy_allows(policy, env.alg))
    {
        return PINT_SIG_EPOLICY;
    }

    if (keyring && PINT_keyring_is_revoked(keyring, env.kid))
    {
        return PINT_SIG_EREVOKED;
    }

    if (bound_key)
    {
        ret = PINT_sig_key_id(bound_key, kid);
        if (ret != PINT_SIG_OK)
        {
            return ret;
        }
        if (memcmp(kid, env.kid, PINT_SIG_KID_LEN) != 0)
        {
            return PINT_SIG_EUNKNOWNKID;
        }
        key = bound_key;
    }
    else
    {
        if (keyring == NULL)
        {
            return PINT_SIG_EUNKNOWNKID;
        }
        /* the entry must be bound to issuer's alias and carry the role
         * its "S:" / "C:" prefix implies; we hold our own reference */
        ring_key = PINT_keyring_lookup(keyring, env.kid, issuer, NULL, &ret);
        if (ring_key == NULL)
        {
            return ret != PINT_SIG_OK ? ret : PINT_SIG_EUNKNOWNKID;
        }
        key = ring_key;
    }

    if (!PINT_sig_alg_matches_key(env.alg, key))
    {
        ret = PINT_SIG_EKEYTYPE;
        goto out;
    }

    ret = build_tbs(context, sig, PINT_SIG_HDR_LEN, segs, nsegs,
                    &tbs, &tbs_len);
    if (ret != PINT_SIG_OK)
    {
        goto out;
    }
    ret = raw_verify(env.alg, key, tbs, tbs_len, env.sig, env.sig_len);
    free(tbs);
out:
    EVP_PKEY_free(ring_key);
    return ret;
}

/* ---- canonical payloads ---- */

typedef struct
{
    unsigned char *buf;
    size_t len;
    size_t cap;
    int err;
} tbs_buf;

static void tb_room(tbs_buf *b, size_t n)
{
    unsigned char *nb;
    size_t nc;
    if (b->err)
    {
        return;
    }
    if (n > ((size_t) -1) / 2 - b->len)
    {
        b->err = PINT_SIG_EINVAL;
        return;
    }
    if (b->len + n <= b->cap)
    {
        return;
    }
    nc = b->cap ? b->cap : 128;
    while (nc < b->len + n)
    {
        nc *= 2;
    }
    nb = realloc(b->buf, nc);
    if (nb == NULL)
    {
        b->err = PINT_SIG_ENOMEM;
        return;
    }
    b->buf = nb;
    b->cap = nc;
}

static void tb_u32(tbs_buf *b, uint32_t v)
{
    tb_room(b, 4);
    if (b->err)
    {
        return;
    }
    b->buf[b->len++] = (unsigned char) (v & 0xff);
    b->buf[b->len++] = (unsigned char) ((v >> 8) & 0xff);
    b->buf[b->len++] = (unsigned char) ((v >> 16) & 0xff);
    b->buf[b->len++] = (unsigned char) ((v >> 24) & 0xff);
}

static void tb_u64(tbs_buf *b, uint64_t v)
{
    tb_u32(b, (uint32_t) (v & 0xffffffffu));
    tb_u32(b, (uint32_t) (v >> 32));
}

static void tb_lp(tbs_buf *b, const char *str)
{
    size_t n = strlen(str);
    if (n > 0xffffffffu)
    {
        b->err = PINT_SIG_EINVAL;
        return;
    }
    tb_u32(b, (uint32_t) n);
    tb_room(b, n);
    if (b->err)
    {
        return;
    }
    memcpy(b->buf + b->len, str, n);
    b->len += n;
}

static void tb_raw(tbs_buf *b, const unsigned char *p, size_t n)
{
    tb_room(b, n);
    if (b->err)
    {
        return;
    }
    memcpy(b->buf + b->len, p, n);
    b->len += n;
}

void PINT_sig_payload_free(unsigned char *canon)
{
    free(canon);
}

static int tb_finish(tbs_buf *b, PINT_sig_seg *segs, unsigned char **canon)
{
    if (b->err)
    {
        free(b->buf);
        return b->err;
    }
    *canon = b->buf;
    segs[0].base = b->buf;
    segs[0].len = b->len;
    return 1;
}

int PINT_sig_cred_payload(const PINT_sig_cred_fields *f, int legacy,
                          PINT_sig_seg *segs, unsigned char **canon)
{
    tbs_buf b;
    uint32_t i;
    int n = 0;

    if (f == NULL || segs == NULL || canon == NULL ||
        (f->num_groups != 0 && f->groups == NULL))
    {
        return PINT_SIG_EINVAL;
    }
    *canon = NULL;
    if (legacy)
    {
        /* historical order and host byte order (pre-agility releases) */
        segs[n].base = &f->userid;     segs[n++].len = sizeof(uint32_t);
        segs[n].base = &f->num_groups; segs[n++].len = sizeof(uint32_t);
        if (f->num_groups)
        {
            segs[n].base = f->groups;
            segs[n++].len = (size_t) f->num_groups * sizeof(uint32_t);
        }
        if (f->issuer)
        {
            segs[n].base = f->issuer;
            segs[n++].len = strlen(f->issuer);
        }
        segs[n].base = &f->timeout;    segs[n++].len = sizeof(uint64_t);
        return n;
    }
    if (f->issuer == NULL || f->issuer[0] == '\0')
    {
        return PINT_SIG_EISSUER;
    }
    memset(&b, 0, sizeof(b));
    tb_lp(&b, PINT_SIG_TBS_CRED_LABEL);
    tb_u32(&b, f->userid);
    tb_u32(&b, f->num_groups);
    for (i = 0; i < f->num_groups; i++)
    {
        tb_u32(&b, f->groups[i]);
    }
    tb_lp(&b, f->issuer);
    tb_u64(&b, f->timeout);
    return tb_finish(&b, segs, canon);
}

int PINT_sig_cap_payload(const PINT_sig_cap_fields *f, int legacy,
                         PINT_sig_seg *segs, unsigned char **canon)
{
    tbs_buf b;
    uint32_t i;
    int n = 0;

    if (f == NULL || segs == NULL || canon == NULL ||
        (f->num_handles != 0 && f->handles == NULL))
    {
        return PINT_SIG_EINVAL;
    }
    *canon = NULL;
    if (legacy)
    {
        if (f->issuer == NULL)
        {
            return PINT_SIG_EISSUER;
        }
        /* historical order and host byte order (pre-agility releases) */
        segs[n].base = f->issuer;       segs[n++].len = strlen(f->issuer);
        segs[n].base = &f->fsid;        segs[n++].len = sizeof(int32_t);
        segs[n].base = &f->timeout;     segs[n++].len = sizeof(uint64_t);
        segs[n].base = &f->op_mask;     segs[n++].len = sizeof(uint32_t);
        segs[n].base = &f->num_handles; segs[n++].len = sizeof(uint32_t);
        if (f->num_handles)
        {
            segs[n].base = f->handles;
            segs[n++].len = (size_t) f->num_handles *
                            PINT_SIG_CAP_HANDLE_SIZE;
        }
        return n;
    }
    if (f->issuer == NULL || f->issuer[0] == '\0')
    {
        return PINT_SIG_EISSUER;
    }
    memset(&b, 0, sizeof(b));
    tb_lp(&b, PINT_SIG_TBS_CAP_LABEL);
    tb_lp(&b, f->issuer);
    tb_u32(&b, (uint32_t) f->fsid);
    tb_u64(&b, f->timeout);
    tb_u32(&b, f->op_mask);
    tb_u32(&b, f->num_handles);
    for (i = 0; i < f->num_handles; i++)
    {
        /* 128-bit PVFS_OID: its 16 bytes as stored (uuid byte order) */
        tb_raw(&b, f->handles + (size_t) i * PINT_SIG_CAP_HANDLE_SIZE,
               PINT_SIG_CAP_HANDLE_SIZE);
    }
    return tb_finish(&b, segs, canon);
}

int PINT_sig_is_legacy(const unsigned char *sig, uint32_t sig_len)
{
    PINT_sig_envelope env;
    return sig != NULL && sig_len > 0 &&
           PINT_sig_parse(sig, sig_len, &env) == PINT_SIG_ELEGACY;
}

/*
 * Local variables:
 *  c-indent-level: 4
 *  c-basic-offset: 4
 * End:
 *
 * vim: ts=8 sts=4 sw=4 expandtab
 */
