/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Milestone 3 unit tests (stand-alone, OpenSSL only):
 *  - CryptoProfile presets (modern, strict, compat) and the explicit
 *    AllowedAlgorithms / LegacyCryptoCompat overrides
 *  - reference-counted key ring (PINT_keyring_ref/free) and
 *    PINT_keyring_foreach, which a trust store reload relies on
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <openssl/evp.h>

#include "pint-crypto-agile.h"
#include "pint-keyring.h"

static int checks, failures;
#define CHECK(cond, msg) do { checks++; if (!(cond)) { failures++; \
    printf("FAIL: %s (%s:%d)\n", msg, __FILE__, __LINE__); } \
    else printf("ok:   %s\n", msg); } while (0)

static EVP_PKEY *gen(const char *type, const char *param)
{
    if (param)
        return EVP_PKEY_Q_keygen(NULL, NULL, type, param);
    return EVP_PKEY_Q_keygen(NULL, NULL, type);
}

static int allows(const PINT_sig_policy *p, int alg)
{
    return PINT_sig_policy_allows(p, alg);
}

static void test_profiles(void)
{
    PINT_sig_policy p, d;
    char bad[64];

    PINT_sig_policy_default(&d);
    CHECK(PINT_sig_policy_from_config(&p, NULL, NULL, NULL, NULL, 0) == 0 &&
          p.allowed == d.allowed && p.legacy_compat == 0,
          "no CryptoProfile = modern default policy");
    CHECK(PINT_sig_policy_from_config(&p, "modern", NULL, NULL, NULL, 0) == 0
          && p.allowed == d.allowed && !p.legacy_compat,
          "CryptoProfile modern = default policy");
    CHECK(PINT_sig_policy_from_config(&p, "MoDeRn", NULL, NULL, NULL, 0) == 0
          && p.allowed == d.allowed, "profile names are case-insensitive");
    CHECK(allows(&p, PINT_SIG_ALG_ED25519) &&
          allows(&p, PINT_SIG_ALG_ECDSA_P256_SHA256) &&
          allows(&p, PINT_SIG_ALG_ECDSA_P384_SHA384) &&
          allows(&p, PINT_SIG_ALG_RSA_PSS_SHA256) &&
          allows(&p, PINT_SIG_ALG_RSA_PSS_SHA384),
          "modern allows Ed25519, P-256, P-384, RSA-PSS-256/384");
    CHECK(!allows(&p, PINT_SIG_ALG_LEGACY_RSA_SHA1),
          "modern refuses legacy RSA/SHA-1");

    CHECK(PINT_sig_policy_from_config(&p, "strict", NULL, NULL, NULL, 0) == 0,
          "CryptoProfile strict parses");
    CHECK(allows(&p, PINT_SIG_ALG_ED25519) &&
          allows(&p, PINT_SIG_ALG_ECDSA_P384_SHA384),
          "strict allows Ed25519 and P-384");
    CHECK(!allows(&p, PINT_SIG_ALG_ECDSA_P256_SHA256) &&
          !allows(&p, PINT_SIG_ALG_RSA_PSS_SHA256) &&
          !allows(&p, PINT_SIG_ALG_RSA_PSS_SHA384) &&
          !allows(&p, PINT_SIG_ALG_LEGACY_RSA_SHA1),
          "strict refuses P-256, RSA-PSS and legacy");

    CHECK(PINT_sig_policy_from_config(&p, "compat", NULL, NULL, NULL, 0) == 0
          && p.allowed == d.allowed && p.legacy_compat == 1,
          "compat = modern + LegacyCryptoCompat");
    CHECK(allows(&p, PINT_SIG_ALG_LEGACY_RSA_SHA1),
          "compat accepts legacy RSA/SHA-1 (rolling upgrade)");

    bad[0] = '\0';
    CHECK(PINT_sig_policy_from_config(&p, "fips", NULL, NULL, bad,
                                      sizeof(bad)) == PINT_SIG_EINVAL &&
          strcmp(bad, "fips") == 0, "unknown profile rejected and named");
    CHECK(PINT_sig_profile_valid("modern") && PINT_sig_profile_valid("strict")
          && PINT_sig_profile_valid("COMPAT") && PINT_sig_profile_valid(NULL)
          && PINT_sig_profile_valid("") && !PINT_sig_profile_valid("legacy")
          && !PINT_sig_profile_valid("strictest"),
          "PINT_sig_profile_valid accepts exactly the three profiles");

    /* explicit overrides */
    CHECK(PINT_sig_policy_from_config(&p, "strict", "rsa-pss-sha256", NULL,
                                      NULL, 0) == 0 &&
          p.allowed == PINT_sig_alg_bit(PINT_SIG_ALG_RSA_PSS_SHA256),
          "AllowedAlgorithms overrides the profile's algorithm set");
    CHECK(PINT_sig_policy_from_config(&p, "compat", NULL, "no", NULL, 0) == 0
          && p.legacy_compat == 0,
          "LegacyCryptoCompat no overrides compat");
    CHECK(PINT_sig_policy_from_config(&p, "modern", NULL, "yes", NULL, 0) == 0
          && p.legacy_compat == 1 && p.allowed == d.allowed,
          "LegacyCryptoCompat yes on modern (pre-M3 behaviour)");
    CHECK(PINT_sig_policy_from_config(&p, "strict", NULL, "true", NULL, 0) == 0
          && p.legacy_compat == 1 &&
          !allows(&p, PINT_SIG_ALG_ECDSA_P256_SHA256),
          "strict + LegacyCryptoCompat: explicit setting wins, set stays strict");
    CHECK(PINT_sig_policy_from_config(&p, NULL, "ed25519,legacy-rsa-sha1",
                                      "no", NULL, 0) == 0 &&
          p.legacy_compat == 1 &&
          !(p.allowed & PINT_sig_alg_bit(PINT_SIG_ALG_LEGACY_RSA_SHA1)) &&
          allows(&p, PINT_SIG_ALG_ED25519) &&
          !allows(&p, PINT_SIG_ALG_RSA_PSS_SHA256),
          "legacy-rsa-sha1 in AllowedAlgorithms still enables compat");
    bad[0] = '\0';
    CHECK(PINT_sig_policy_from_config(&p, "modern", "ed25519,bogus", NULL, bad,
                                      sizeof(bad)) == PINT_SIG_EUNKNOWNALG &&
          strcmp(bad, "bogus") == 0, "unknown algorithm rejected and named");
    CHECK(PINT_sig_policy_from_config(NULL, NULL, NULL, NULL, NULL, 0) ==
          PINT_SIG_EINVAL, "NULL policy rejected");
}

typedef struct { int n, keys, revoked; } walk_t;
static int walk(const unsigned char *kid, int has_key, int revoked, void *arg)
{
    walk_t *w = arg; (void) kid;
    w->n++; w->keys += has_key; w->revoked += revoked;
    return 0;
}
static int walk_stop(const unsigned char *kid, int has_key, int revoked,
                     void *arg)
{
    (void) kid; (void) has_key; (void) revoked;
    (*(int *) arg)++;
    return 1;
}

static void test_ring_refs(void)
{
    EVP_PKEY *a = gen("ED25519", NULL), *b = gen("EC", "P-256"), *k;
    unsigned char ka[PINT_SIG_KID_LEN], kb[PINT_SIG_KID_LEN],
                  kc[PINT_SIG_KID_LEN];
    PINT_keyring *ring = PINT_keyring_new(), *r2;
    walk_t w; int err, stop = 0;

    CHECK(a && b && ring, "keys and ring created");
    PINT_sig_key_id(a, ka); PINT_sig_key_id(b, kb);
    memset(kc, 0x7e, sizeof(kc));
    CHECK(PINT_keyring_add(ring, "C:client-a", a) == 0 &&
          PINT_keyring_add(ring, "C:client-b", b) == 0, "two keys added");
    CHECK(PINT_keyring_ref(NULL) == NULL, "ref(NULL) is NULL");
    r2 = PINT_keyring_ref(ring);
    CHECK(r2 == ring, "ref returns the same ring");
    PINT_keyring_free(ring);   /* drop the creator's reference */
    k = PINT_keyring_lookup(r2, ka, "C:client-a", NULL, &err);
    CHECK(k != NULL && err == PINT_SIG_OK,
          "ring still usable after one of two references is dropped");
    EVP_PKEY_free(k);

    PINT_keyring_revoke(r2, kb);
    PINT_keyring_revoke(r2, kc);   /* revocation-only entry */
    memset(&w, 0, sizeof(w));
    CHECK(PINT_keyring_foreach(r2, walk, &w) == 3 && w.n == 3 &&
          w.keys == 2 && w.revoked == 2,
          "foreach visits keys and revocation-only entries with flags");
    CHECK(PINT_keyring_foreach(r2, walk_stop, &stop) == 1 && stop == 1,
          "foreach stops on a nonzero callback result");
    CHECK(PINT_keyring_foreach(NULL, walk, &w) == 0, "foreach(NULL) is 0");

    /* a key reference taken from the ring outlives the ring */
    k = PINT_keyring_lookup(r2, ka, NULL, NULL, &err);
    PINT_keyring_free(r2);     /* last reference: ring freed */
    CHECK(k != NULL && EVP_PKEY_get_id(k) == EVP_PKEY_ED25519,
          "key reference outlives the freed ring");
    EVP_PKEY_free(k);
    PINT_keyring_free(NULL);
    EVP_PKEY_free(a); EVP_PKEY_free(b);
}

int main(void)
{
    test_profiles();
    test_ring_refs();
    printf("trust-profile-test: %d/%d checks passed\n", checks - failures,
           checks);
    return failures ? 1 : 0;
}
