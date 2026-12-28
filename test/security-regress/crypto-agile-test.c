/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Unit tests for the crypto-agile signature envelope and kid key ring
 * (src/common/security/pint-crypto-agile.c, pint-keyring.c).
 * Stand-alone: needs only OpenSSL.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <openssl/evp.h>
#include <openssl/err.h>
#include <openssl/opensslv.h>
#include <openssl/x509.h>

#include "pint-crypto-agile.h"
#include "pint-keyring.h"

#define LIMIT 512   /* PVFS_SYS_LIMIT_SIGNATURE on 2.x */

static int checks, failures;

#define CHECK(cond, ...) do { checks++; if (!(cond)) { failures++; \
    printf("FAIL %s:%d: ", __FILE__, __LINE__); printf(__VA_ARGS__); \
    printf("\n"); } } while (0)
#define EXPECT(expr, want, what) do { int _r = (expr); checks++; \
    if (_r != (want)) { failures++; printf("FAIL %s:%d: %s: got %d (%s) " \
    "want %d (%s)\n", __FILE__, __LINE__, what, _r, PINT_sig_strerror(_r), \
    (want), PINT_sig_strerror(want)); } } while (0)

static EVP_PKEY *gen(const char *type, const char *param)
{
    EVP_PKEY *k = NULL;
    if (strcmp(type, "RSA") == 0)
        k = EVP_PKEY_Q_keygen(NULL, NULL, "RSA", (size_t) atoi(param));
    else if (strcmp(type, "EC") == 0)
        k = EVP_PKEY_Q_keygen(NULL, NULL, "EC", param);
    else
        k = EVP_PKEY_Q_keygen(NULL, NULL, type);
    if (k == NULL) { ERR_print_errors_fp(stdout); }
    return k;
}

/* public-only copy, as a verifier would hold it */
static EVP_PKEY *pubonly(EVP_PKEY *k)
{
    unsigned char *der = NULL; const unsigned char *p;
    int n = i2d_PUBKEY(k, &der);
    EVP_PKEY *pub;
    p = der;
    pub = d2i_PUBKEY(NULL, &p, n);
    OPENSSL_free(der);
    return pub;
}

/* a capability-like payload */
static char issuer[] = "S:server-a";
static int fsid = 7;
static long long timeout = 1234567890LL;
static unsigned op_mask = 0x1f, nh = 3;
static unsigned long long handles[3] = { 11, 22, 33 };

static int segs(PINT_sig_seg *s)
{
    s[0].base = issuer;   s[0].len = strlen(issuer);
    s[1].base = &fsid;    s[1].len = sizeof(fsid);
    s[2].base = &timeout; s[2].len = sizeof(timeout);
    s[3].base = &op_mask; s[3].len = sizeof(op_mask);
    s[4].base = &nh;      s[4].len = sizeof(nh);
    s[5].base = handles;  s[5].len = sizeof(handles);
    return 6;
}

static void test_alg(const char *label, EVP_PKEY *k, int want_alg,
                     PINT_sig_policy *pol)
{
    PINT_sig_seg s[6]; int n = segs(s);
    unsigned char sig[LIMIT]; uint32_t len = 0;
    PINT_keyring *ring = PINT_keyring_new();
    EVP_PKEY *pub = pubonly(k);
    int alg = PINT_sig_alg_for_key(k, 0), used = -1;

    CHECK(alg == want_alg, "%s: default alg %d want %d", label, alg, want_alg);
    EXPECT(PINT_keyring_add(ring, "S:server-a", pub), PINT_SIG_OK, label);
    EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY, alg, k, s, n, sig,
                         sizeof(sig), &len), PINT_SIG_OK, label);
    CHECK(len <= LIMIT && len <= PINT_sig_max_size(k, alg),
          "%s: size %u", label, len);
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, pol, ring, "S:server-a",
                           NULL, s, n, sig, len, &used), PINT_SIG_OK, label);
    CHECK(used == alg, "%s: alg_out", label);
    /* verify through a bound key (cert-mode credential path) */
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, pol, NULL, NULL, pub,
                           s, n, sig, len, NULL), PINT_SIG_OK, label);
    /* context separation: a capability signature is not a credential one */
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CREDENTIAL, pol, ring, "S:server-a",
                           NULL, s, n, sig, len, NULL), PINT_SIG_EBADSIG,
           label);
    /* issuer binding */
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, pol, ring, "S:server-b",
                           NULL, s, n, sig, len, NULL), PINT_SIG_EISSUER,
           label);
    printf("ok   %-22s alg=%-18s envelope=%u bytes\n", label,
           PINT_sig_alg_name(alg), len);
    EVP_PKEY_free(pub);
    PINT_keyring_free(ring);
}

int main(void)
{
    PINT_sig_policy pol, legacy_pol, ed_only;
    PINT_sig_seg s[6]; int n = segs(s);
    unsigned char sig[LIMIT], big[8192], t[LIMIT];
    uint32_t len = 0, blen = 0;
    char badname[32], hex[2 * PINT_SIG_KID_LEN + 1];
    unsigned char kid[PINT_SIG_KID_LEN];
    EVP_PKEY *ed, *p256, *p384, *rsa2048, *rsa3072, *rsa4096, *rsa1024;
    EVP_PKEY *ed_old, *ed_new, *ed_other;
    PINT_keyring *ring;
    int i, alg;

    printf("OpenSSL: %s\n", OpenSSL_version(OPENSSL_VERSION));
    PINT_sig_policy_default(&pol);
    legacy_pol = pol; legacy_pol.legacy_compat = 1;
    PINT_sig_policy_default(&ed_only);
    EXPECT(PINT_sig_policy_set_allowed(&ed_only, "ed25519", NULL, 0),
           PINT_SIG_OK, "policy parse");

    ed = gen("ED25519", NULL);  p256 = gen("EC", "P-256");
    p384 = gen("EC", "P-384");  rsa2048 = gen("RSA", "2048");
    rsa3072 = gen("RSA", "3072"); rsa4096 = gen("RSA", "4096");
    rsa1024 = gen("RSA", "1024");
    if (!ed || !p256 || !p384 || !rsa2048 || !rsa3072 || !rsa4096 || !rsa1024)
    {
        printf("FAIL key generation\n");
        return 1;
    }

    /* --- 1. algorithms through the envelope ------------------------- */
    test_alg("ed25519", ed, PINT_SIG_ALG_ED25519, &pol);
    test_alg("ecdsa-p256", p256, PINT_SIG_ALG_ECDSA_P256_SHA256, &pol);
    test_alg("ecdsa-p384", p384, PINT_SIG_ALG_ECDSA_P384_SHA384, &pol);
    test_alg("rsa-pss-2048", rsa2048, PINT_SIG_ALG_RSA_PSS_SHA256, &pol);
    test_alg("rsa-pss-3072", rsa3072, PINT_SIG_ALG_RSA_PSS_SHA256, &pol);

    /* RSA-PSS SHA-384 explicitly requested */
    EXPECT(PINT_sig_alg_for_key(rsa2048, PINT_SIG_ALG_RSA_PSS_SHA384),
           PINT_SIG_ALG_RSA_PSS_SHA384, "explicit rsa-pss-sha384");
    /* weak / mismatched keys refused */
    EXPECT(PINT_sig_alg_for_key(rsa1024, 0), PINT_SIG_EKEYTYPE,
           "rsa-1024 refused for modern signing");
    EXPECT(PINT_sig_alg_for_key(ed, PINT_SIG_ALG_ECDSA_P256_SHA256),
           PINT_SIG_EKEYTYPE, "ed25519 key with ecdsa alg");
    EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY,
                         PINT_SIG_ALG_ECDSA_P384_SHA384, p256, s, n, sig,
                         sizeof(sig), &len), PINT_SIG_EKEYTYPE,
           "sign p384 alg with p256 key");
    /* RSA-4096 does not fit the 2.x 512-byte wire limit */
    EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY, PINT_SIG_ALG_RSA_PSS_SHA256,
                         rsa4096, s, n, sig, LIMIT, &len), PINT_SIG_ETOOBIG,
           "rsa-4096 exceeds 512");

    /* --- 2. post-quantum readiness (ML-DSA) ------------------------- */
    if (PINT_sig_alg_supported(PINT_SIG_ALG_ML_DSA_44))
    {
        EVP_PKEY *mld = gen("ML-DSA-44", NULL);
        PINT_keyring *r2 = PINT_keyring_new();
        PINT_sig_policy pq = pol;
        pq.allowed |= PINT_sig_alg_bit(PINT_SIG_ALG_ML_DSA_44);
        alg = PINT_sig_alg_for_key(mld, 0);
        EXPECT(alg, PINT_SIG_ALG_ML_DSA_44, "ml-dsa-44 default alg");
        EXPECT(PINT_keyring_add(r2, "S:server-a", mld), PINT_SIG_OK, "pq add");
        EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY, alg, mld, s, n, sig,
                             LIMIT, &len), PINT_SIG_ETOOBIG,
               "ml-dsa-44 does not fit 512 (needs v3 limit)");
        EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY, alg, mld, s, n, big,
                             sizeof(big), &blen), PINT_SIG_OK,
               "ml-dsa-44 sign with raised limit");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pq, r2, "S:server-a",
                               NULL, s, n, big, blen, NULL), PINT_SIG_OK,
               "ml-dsa-44 verify");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, r2, "S:server-a",
                               NULL, s, n, big, blen, NULL), PINT_SIG_EPOLICY,
               "ml-dsa-44 not in default policy");
        printf("ok   %-22s alg=%-18s envelope=%u bytes (raised limit)\n",
               "ml-dsa-44", PINT_sig_alg_name(alg), blen);
        EVP_PKEY_free(mld);
        PINT_keyring_free(r2);
    }
    else
    {
        printf("skip ml-dsa (not provided by this OpenSSL)\n");
    }

    /* --- 3. key rotation and revocation ------------------------------ */
    ed_old = gen("ED25519", NULL); ed_new = gen("ED25519", NULL);
    ed_other = gen("ED25519", NULL);
    ring = PINT_keyring_new();
    EXPECT(PINT_keyring_add(ring, "S:server-a", ed_old), PINT_SIG_OK, "add old");
    EXPECT(PINT_keyring_add(ring, "S:server-a", ed_new), PINT_SIG_OK, "add new");
    EXPECT(PINT_keyring_add(ring, "S:server-a", ed_new), PINT_SIG_OK,
           "re-add same key/issuer is a no-op");
    EXPECT(PINT_keyring_add(ring, "S:server-z", ed_new), PINT_SIG_EISSUER,
           "same kid cannot be bound to a second issuer");
    CHECK(PINT_keyring_count(ring) == 2, "ring count %d",
          PINT_keyring_count(ring));
    {
        unsigned char so[LIMIT], sn[LIMIT]; uint32_t lo, ln;
        EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY, PINT_SIG_ALG_ED25519,
                             ed_old, s, n, so, sizeof(so), &lo), PINT_SIG_OK,
               "sign old");
        EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY, PINT_SIG_ALG_ED25519,
                             ed_new, s, n, sn, sizeof(sn), &ln), PINT_SIG_OK,
               "sign new");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                               "S:server-a", NULL, s, n, so, lo, NULL),
               PINT_SIG_OK, "old kid verifies during rotation");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                               "S:server-a", NULL, s, n, sn, ln, NULL),
               PINT_SIG_OK, "new kid verifies during rotation");
        EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY, PINT_SIG_ALG_ED25519,
                             ed_other, s, n, t, sizeof(t), &len), PINT_SIG_OK,
               "sign unknown");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                               "S:server-a", NULL, s, n, t, len, NULL),
               PINT_SIG_EUNKNOWNKID, "unknown kid rejected");
        /* retire the old key by kid (as RevokedKeyIDs would) */
        PINT_sig_key_id(ed_old, kid);
        PINT_sig_kid_to_hex(kid, hex);
        EXPECT(PINT_keyring_revoke_list(ring, hex), PINT_SIG_OK,
               "revoke by hex kid");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                               "S:server-a", NULL, s, n, so, lo, NULL),
               PINT_SIG_EREVOKED, "revoked kid rejected");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                               "S:server-a", NULL, s, n, sn, ln, NULL),
               PINT_SIG_OK, "new kid still verifies after revocation");
        /* revocation also applies to a bound key presented directly */
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, NULL,
                               ed_old, s, n, so, lo, NULL),
               PINT_SIG_EREVOKED, "revoked kid rejected via bound key");
        /* revoke before the key is ever added */
        PINT_sig_key_id(ed_other, kid);
        EXPECT(PINT_keyring_revoke(ring, kid), PINT_SIG_OK, "pre-revoke");
        EXPECT(PINT_keyring_add(ring, "S:server-a", ed_other), PINT_SIG_OK,
               "add pre-revoked");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                               "S:server-a", NULL, s, n, t, len, NULL),
               PINT_SIG_EREVOKED, "pre-revoked kid stays revoked");
        EXPECT(PINT_keyring_revoke_list(ring, "zz"), PINT_SIG_EINVAL,
               "bad revocation list");
        /* bound key that does not match the envelope kid */
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, NULL, NULL,
                               ed_old, s, n, sn, ln, NULL),
               PINT_SIG_EUNKNOWNKID, "bound key / kid mismatch");
        printf("ok   key rotation / revocation\n");
    }
    PINT_keyring_free(ring);

    /* --- 4. algorithm policy, legacy compatibility --------------------- */
    ring = PINT_keyring_new();
    PINT_keyring_add(ring, "S:server-a", rsa2048);
    PINT_keyring_add(ring, "S:server-a", p256);
    /* legacy signatures are byte-identical to the pre-agility format */
    {
        EVP_MD_CTX *c = EVP_MD_CTX_new();
        unsigned char old[LIMIT]; unsigned int olen = 0;
        EVP_SignInit_ex(c, EVP_sha1(), NULL);
        for (i = 0; i < n; i++) EVP_SignUpdate(c, s[i].base, s[i].len);
        EVP_SignFinal(c, old, &olen, rsa2048);
        EVP_MD_CTX_free(c);
        EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY,
                             PINT_SIG_ALG_LEGACY_RSA_SHA1, rsa2048, s, n, sig,
                             sizeof(sig), &len), PINT_SIG_OK, "legacy sign");
        CHECK(len == olen && memcmp(sig, old, len) == 0,
              "legacy signature not byte-identical to EVP_Sign/SHA-1");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                               "S:server-a", NULL, s, n, old, olen, NULL),
               PINT_SIG_ELEGACY, "legacy SHA-1 rejected by default");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &legacy_pol, ring,
                               "S:server-a", NULL, s, n, old, olen, &alg),
               PINT_SIG_OK, "legacy SHA-1 accepted with compat enabled");
        CHECK(alg == PINT_SIG_ALG_LEGACY_RSA_SHA1, "legacy alg_out");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &legacy_pol, ring,
                               "S:server-b", NULL, s, n, old, olen, NULL),
               PINT_SIG_EUNKNOWNKID, "legacy: no key for issuer");
        old[olen / 2] ^= 1;
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &legacy_pol, ring,
                               "S:server-a", NULL, s, n, old, olen, NULL),
               PINT_SIG_EBADSIG, "tampered legacy signature");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &legacy_pol, NULL,
                               NULL, rsa2048, s, n, sig, len, NULL),
               PINT_SIG_OK, "legacy via bound key");
        /* legacy compat does not let a revoked key back in */
        PINT_sig_key_id(rsa2048, kid);
        {
            PINT_keyring *r3 = PINT_keyring_new();
            PINT_keyring_add(r3, "S:server-a", rsa2048);
            PINT_keyring_revoke(r3, kid);
            EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &legacy_pol, r3,
                                   NULL, rsa2048, s, n, sig, len, NULL),
                   PINT_SIG_EREVOKED, "legacy + revoked bound key");
            EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &legacy_pol, r3,
                                   "S:server-a", NULL, s, n, sig, len, NULL),
                   PINT_SIG_EUNKNOWNKID, "legacy + revoked issuer key");
            PINT_keyring_free(r3);
        }
    }
    /* algorithm allowed list */
    EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY,
                         PINT_SIG_ALG_ECDSA_P256_SHA256, p256, s, n, sig,
                         sizeof(sig), &len), PINT_SIG_OK, "p256 sign");
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &ed_only, ring,
                           "S:server-a", NULL, s, n, sig, len, NULL),
           PINT_SIG_EPOLICY, "p256 rejected by ed25519-only policy");
    CHECK(!PINT_sig_policy_allows(&pol, PINT_SIG_ALG_LEGACY_RSA_SHA1),
          "default policy must not allow legacy");
    EXPECT(PINT_sig_policy_set_allowed(&ed_only, "ed25519,sha1-rsa", badname,
                                       sizeof(badname)), PINT_SIG_EUNKNOWNALG,
           "unknown name in AllowedAlgorithms");
    CHECK(strcmp(badname, "sha1-rsa") == 0, "badname '%s'", badname);
    {
        PINT_sig_policy tmp;
        PINT_sig_policy_default(&tmp);
        EXPECT(PINT_sig_policy_set_allowed(&tmp, PINT_SIG_DEFAULT_ALLOWED_NAMES,
                                           NULL, 0), PINT_SIG_OK,
               "default names parse");
        CHECK(tmp.allowed == pol.allowed, "default name list != default mask");
    }

    /* --- 5. tampering ---------------------------------------------------- */
    EXPECT(PINT_sig_sign(PINT_SIG_CTX_CAPABILITY,
                         PINT_SIG_ALG_ECDSA_P256_SHA256, p256, s, n, sig,
                         sizeof(sig), &len), PINT_SIG_OK, "p256 sign");
    {
        int bad = 0;
        for (i = 0; i < (int) len; i++)
        {
            int r;
            memcpy(t, sig, len);
            t[i] ^= 0x01;
            r = PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                                "S:server-a", NULL, s, n, t, len, NULL);
            if (r == PINT_SIG_OK) { bad++; printf("FAIL byte %d flip accepted\n", i); }
        }
        checks++; if (bad) failures++;
        printf("ok   every single-bit flip of a %u-byte envelope rejected\n",
               len);
    }
    /* specific header fields map to specific errors */
    memcpy(t, sig, len); t[4] = PINT_SIG_ALG_ECDSA_P384_SHA384;
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, "S:server-a",
                           NULL, s, n, t, len, NULL), PINT_SIG_EKEYTYPE,
           "alg_id swapped to p384");
    memcpy(t, sig, len); t[4] = PINT_SIG_ALG_LEGACY_RSA_SHA1;
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &legacy_pol, ring,
                           "S:server-a", NULL, s, n, t, len, NULL),
           PINT_SIG_EUNKNOWNALG, "downgrade: legacy alg inside envelope");
    memcpy(t, sig, len); t[4] = 0x5a;
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, "S:server-a",
                           NULL, s, n, t, len, NULL), PINT_SIG_EUNKNOWNALG,
           "unknown alg_id");
    memcpy(t, sig, len); t[6] ^= 0xff;
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, "S:server-a",
                           NULL, s, n, t, len, NULL), PINT_SIG_EUNKNOWNKID,
           "kid altered");
    /* swap in the kid of another trusted key of the same issuer */
    memcpy(t, sig, len); PINT_sig_key_id(rsa2048, t + 6);
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, "S:server-a",
                           NULL, s, n, t, len, NULL), PINT_SIG_EKEYTYPE,
           "kid swapped to a trusted RSA key");
    memcpy(t, sig, len); t[5] = 8;
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, "S:server-a",
                           NULL, s, n, t, len, NULL), PINT_SIG_EMALFORMED,
           "kid_len altered");
    memcpy(t, sig, len); t[PINT_SIG_HDR_LEN + 1] ^= 0x01;
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, "S:server-a",
                           NULL, s, n, t, len, NULL), PINT_SIG_EMALFORMED,
           "sig_len altered");
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, "S:server-a",
                           NULL, s, n, sig, len - 1, NULL), PINT_SIG_EMALFORMED,
           "truncated envelope");
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, "S:server-a",
                           NULL, s, n, sig, 10, NULL), PINT_SIG_EMALFORMED,
           "header-only envelope");
    memcpy(t, sig, len); t[3] = 2;
    EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, "S:server-a",
                           NULL, s, n, t, len, NULL), PINT_SIG_ELEGACY,
           "unknown envelope version is not parsed as v1");
    /* payload tampering: every field */
    {
        int fields_ok = 1;
        for (i = 0; i < n; i++)
        {
            unsigned char save = ((unsigned char *) s[i].base)[0];
            ((unsigned char *) s[i].base)[0] ^= 0x01;
            if (PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                                "S:server-a", NULL, s, n, sig, len, NULL)
                != PINT_SIG_EBADSIG)
                fields_ok = 0;
            ((unsigned char *) s[i].base)[0] = save;
        }
        CHECK(fields_ok, "payload field tamper accepted");
        /* dropping the handle array */
        CHECK(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                              "S:server-a", NULL, s, n - 1, sig, len, NULL)
              == PINT_SIG_EBADSIG, "truncated payload accepted");
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring,
                               "S:server-a", NULL, s, n, sig, len, NULL),
               PINT_SIG_OK, "original still verifies");
    }
    PINT_keyring_free(ring);

    /* kid helpers */
    PINT_sig_key_id(ed, kid);
    {
        unsigned char k2[PINT_SIG_KID_LEN];
        EVP_PKEY *pub = pubonly(ed);
        PINT_sig_key_id(pub, k2);
        CHECK(memcmp(kid, k2, sizeof(kid)) == 0, "kid private != public");
        PINT_sig_kid_to_hex(kid, hex);
        EXPECT(PINT_sig_kid_from_hex(hex, k2), PINT_SIG_OK, "hex round trip");
        CHECK(memcmp(kid, k2, sizeof(kid)) == 0, "kid hex round trip");
        EVP_PKEY_free(pub);
    }

    EVP_PKEY_free(ed); EVP_PKEY_free(p256); EVP_PKEY_free(p384);
    EVP_PKEY_free(rsa2048); EVP_PKEY_free(rsa3072); EVP_PKEY_free(rsa4096);
    EVP_PKEY_free(rsa1024); EVP_PKEY_free(ed_old); EVP_PKEY_free(ed_new);
    EVP_PKEY_free(ed_other);

    printf("crypto-agile-test: %d checks, %d failures\n", checks, failures);
    return failures ? 1 : 0;
}
