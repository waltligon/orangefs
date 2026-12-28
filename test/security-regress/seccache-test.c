/*
 * Regression tests for the server-side security caches.
 *
 * A cache hit makes the server skip signature (or CA chain) verification,
 * so a hit must only occur for a byte-identical credential, capability, or
 * certificate.  Each test inserts a legitimately verified object, checks
 * that an identical copy still hits, and checks that copies with modified
 * signed fields (but the cached signature) miss.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "pvfs2-config.h"
#include "pvfs2-types.h"
#include "server-config.h"
#include "pint-util.h"
#include "seccache.h"
#include "capcache.h"
#include "credcache.h"
#include "pint-security.h"
#ifdef TEST_CERT
#include <openssl/x509.h>
#include <openssl/evp.h>
#include "certcache.h"
#include "cert-util.h"
#endif

static struct server_configuration_s test_config;
/* PINT_server_config_mgr_get_config() resolves to this in server builds */
struct server_configuration_s *PINT_get_server_config(void)
{
    return &test_config;
}

static int failures = 0, checks = 0;
#define CHECK(cond, msg) do { checks++; if (!(cond)) { failures++; \
    printf("FAIL: %s (%s:%d)\n", msg, __FILE__, __LINE__); } \
    else printf("ok:   %s\n", msg); } while (0)

static unsigned char sig[256];

static void make_cred(PVFS_credential *c, PVFS_gid *g)
{
    memset(c, 0, sizeof(*c));
    c->userid = 1000;
    g[0] = 1000; g[1] = 27;
    c->num_groups = 2; c->group_array = g;
    c->issuer = "C:client-a";
    c->timeout = PINT_util_get_current_time() + 3600;
    c->sig_size = sizeof(sig); c->signature = sig;
}

static void test_credcache(void)
{
    PVFS_credential good, t; PVFS_gid g1[2], g2[2];

    make_cred(&good, g1);
    CHECK(PINT_credcache_insert(&good) == 0, "insert verified credential");

    make_cred(&t, g2);
    CHECK(PINT_credcache_lookup(&t) != NULL,
          "identical credential still hits the cache");

    make_cred(&t, g2); t.userid = 0;
    CHECK(PINT_credcache_lookup(&t) == NULL,
          "cached signature + userid changed to 0 misses (must be verified)");

    make_cred(&t, g2); g2[1] = 0;
    CHECK(PINT_credcache_lookup(&t) == NULL,
          "cached signature + group list changed misses");

    make_cred(&t, g2); t.num_groups = 1;
    CHECK(PINT_credcache_lookup(&t) == NULL,
          "cached signature + group count changed misses");

    make_cred(&t, g2); t.timeout += 86400;
    CHECK(PINT_credcache_lookup(&t) == NULL,
          "cached signature + timeout extended misses");

    {   /* an entry cached before the credential expired must not hit after */
        PVFS_credential e; PVFS_gid g3[2];
        make_cred(&e, g3); e.userid = 2000; e.timeout = PINT_util_get_current_time() - 5;
        PINT_credcache_insert(&e);
        make_cred(&e, g3); e.userid = 2000; e.timeout = PINT_util_get_current_time() - 5;
        CHECK(PINT_credcache_lookup(&e) == NULL,
              "expired credential does not hit the cache");
    }
}

static void make_cap(PVFS_capability *c, PVFS_handle *h)
{
    memset(c, 0, sizeof(*c));
    c->issuer = "S:server-a"; c->fsid = 42;
    c->sig_size = sizeof(sig); c->signature = sig;
    c->timeout = PINT_util_get_current_time() + 600;
    c->op_mask = PINT_CAP_READ | PINT_CAP_EXEC;
    {   /* v3: 16-byte PVFS_OID handles */
        int i, j;
        memset(h, 0, 2 * sizeof(*h));
        for (i = 0; i < 2; i++)
            for (j = 0; j < 16; j++)
                h[i].u[j] = (unsigned char) (0x40 + 16 * i + j);
    }
    c->num_handles = 2; c->handle_array = h;
}

static void test_capcache(void)
{
    PVFS_capability good, t; PVFS_handle h1[2], h2[2];

    make_cap(&good, h1);
    CHECK(PINT_capcache_insert(&good) == 0, "insert server-issued capability");

    make_cap(&t, h2);
    CHECK(PINT_capcache_lookup(&t) != NULL,
          "identical capability still hits the cache");

    make_cap(&t, h2); t.timeout += 86400 * 365;
    CHECK(PINT_capcache_lookup(&t) == NULL,
          "cached signature + timeout extended misses (same hash bucket)");

    make_cap(&t, h2); t.op_mask |= PINT_CAP_WRITE | PINT_CAP_ADMIN;
    CHECK(PINT_capcache_lookup(&t) == NULL,
          "cached signature + op_mask escalated misses");

    make_cap(&t, h2); h2[1].u[0] ^= 0x01;
    CHECK(PINT_capcache_lookup(&t) == NULL,
          "cached signature + handle list changed misses");

    make_cap(&t, h2); h2[1].u[3] ^= 0x80;
    CHECK(PINT_capcache_lookup(&t) == NULL,
          "v3: handle changed only in its upper 64 bits misses");

    make_cap(&t, h2); h2[0].u[15] ^= 0x01;
    CHECK(PINT_capcache_lookup(&t) == NULL,
          "v3: handle changed only in its lower 64 bits misses");

    make_cap(&t, h2);
    CHECK(PINT_capcache_lookup(&t) != NULL,
          "v3: identical 16-byte PVFS_OID handle list hits again");

    make_cap(&t, h2); t.fsid = 43;
    CHECK(PINT_capcache_lookup(&t) == NULL,
          "cached signature + fsid changed misses");
}

#if defined(ENABLE_SECURITY_KEY) || defined(ENABLE_SECURITY_CERT)
/* kid revocation on cache hits */
static unsigned char revoked_kid[SECCACHE_KID_LEN];
static int revoked_set = 0;
static int test_kid_revoked(const unsigned char *kid)
{
    return revoked_set && memcmp(kid, revoked_kid, SECCACHE_KID_LEN) == 0;
}

/* a well-formed "OFS" v1 envelope (Ed25519) whose kid bytes are all k */
static unsigned char envsig[4][88];
static unsigned char *make_env_sig(int slot, unsigned char k)
{
    unsigned char *e = envsig[slot];
    e[0] = 'O'; e[1] = 'F'; e[2] = 'S'; e[3] = 1; e[4] = 0x01; e[5] = 16;
    memset(e + 6, k, 16);
    e[22] = 0; e[23] = 64;
    memset(e + 24, 0x5a + slot, 64);
    return e;
}

static void test_kid_revocation(void)
{
    PVFS_credential c, t; PVFS_gid g1[2], g2[2];
    PVFS_capability p, q; PVFS_handle h1[2], h2[2];

    PINT_seccache_set_kid_revoked_check(test_kid_revoked);

    /* credential cache */
    make_cred(&c, g1); c.userid = 3000;
    c.signature = make_env_sig(0, 0xa1); c.sig_size = 88;
    CHECK(PINT_credcache_insert(&c) == 0, "insert credential signed by kid A");
    make_cred(&t, g2); t.userid = 3000; t.signature = envsig[0]; t.sig_size = 88;
    {
        seccache_entry_t *e = PINT_credcache_lookup(&t);
        CHECK(e != NULL && ((credcache_data_t *) e->data)->has_kid &&
              ((credcache_data_t *) e->data)->kid[0] == 0xa1,
              "credcache entry records kid A (has_kid)");
    }
    memset(revoked_kid, 0xa1, sizeof(revoked_kid)); revoked_set = 1;
    make_cred(&t, g2); t.userid = 3000; t.signature = envsig[0]; t.sig_size = 88;
    CHECK(PINT_credcache_lookup(&t) == NULL,
          "revoking kid A: cached credential is an immediate miss");
    CHECK(PINT_credcache_lookup(&t) == NULL,
          "revoked credential entry was dropped (still a miss)");
    make_cred(&t, g2);
    CHECK(PINT_credcache_lookup(&t) != NULL,
          "legacy (kid-less) cached credential unaffected");

    /* capability cache */
    make_cap(&p, h1); p.fsid = 77;
    p.signature = make_env_sig(1, 0xb2); p.sig_size = 88;
    CHECK(PINT_capcache_insert(&p) == 0, "insert capability signed by kid B");
    make_cap(&q, h2); q.fsid = 77; q.signature = envsig[1]; q.sig_size = 88;
    CHECK(PINT_capcache_lookup(&q) != NULL, "capability with kid B hits");
    memset(revoked_kid, 0xb2, sizeof(revoked_kid));
    make_cap(&q, h2); q.fsid = 77; q.signature = envsig[1]; q.sig_size = 88;
    CHECK(PINT_capcache_lookup(&q) == NULL,
          "revoking kid B: cached capability is an immediate miss");

    /* purge_by_kid */
    revoked_set = 0;
    make_cred(&c, g1); c.userid = 4000;
    c.signature = make_env_sig(2, 0xc3); c.sig_size = 88;
    PINT_credcache_insert(&c);
    make_cred(&c, g1); c.userid = 4001;
    c.signature = envsig[2]; c.sig_size = 88;
    PINT_credcache_insert(&c);
    make_cap(&p, h1); p.fsid = 78;
    p.signature = make_env_sig(3, 0xc3); p.sig_size = 88;
    PINT_capcache_insert(&p);
    {
        unsigned char k[SECCACHE_KID_LEN];
        memset(k, 0xc3, sizeof(k));
        CHECK(PINT_credcache_purge_by_kid(k) == 2,
              "credcache purge_by_kid removes both kid C entries");
        CHECK(PINT_capcache_purge_by_kid(k) == 1,
              "capcache purge_by_kid removes the kid C entry");
    }
    make_cred(&t, g2); t.userid = 4000; t.signature = envsig[2]; t.sig_size = 88;
    CHECK(PINT_credcache_lookup(&t) == NULL, "purged credential misses");
    make_cap(&q, h2); q.fsid = 78; q.signature = envsig[3]; q.sig_size = 88;
    CHECK(PINT_capcache_lookup(&q) == NULL, "purged capability misses");

    PINT_seccache_set_kid_revoked_check(NULL);
}
#endif

#ifdef TEST_CERT
static X509 *self_signed(const char *cn)
{
    EVP_PKEY *k = EVP_RSA_gen(2048);
    X509 *x = X509_new();
    X509_NAME *n;
    ASN1_INTEGER_set(X509_get_serialNumber(x), 1);
    X509_gmtime_adj(X509_getm_notBefore(x), 0);
    X509_gmtime_adj(X509_getm_notAfter(x), 86400 * 30);
    X509_set_pubkey(x, k);
    n = X509_get_subject_name(x);
    X509_NAME_add_entry_by_txt(n, "O", MBSTRING_ASC,
                               (const unsigned char *) "Example Org", -1, -1, 0);
    X509_NAME_add_entry_by_txt(n, "CN", MBSTRING_ASC,
                               (const unsigned char *) cn, -1, -1, 0);
    X509_set_issuer_name(x, n);
    X509_sign(x, k, EVP_sha256());
    EVP_PKEY_free(k);
    return x;
}

static void test_certcache(void)
{
    X509 *ca = self_signed("orangefs-ca");
    X509 *forged = self_signed("orangefs-ca");   /* same subject, new key */
    PVFS_certificate *pca = NULL, *pforged = NULL, *pca2 = NULL;
    PVFS_gid root_groups[1] = { 0 };
    seccache_entry_t *e;

    PINT_X509_to_cert(ca, &pca);
    PINT_X509_to_cert(forged, &pforged);
    PINT_X509_to_cert(ca, &pca2);

    CHECK(PINT_certcache_insert(pca, 0, 1, root_groups) == 0,
          "insert CA certificate mapped to uid 0 (as the server does)");
    e = PINT_certcache_lookup(pca2);
    CHECK(e != NULL && ((certcache_data_t *) e->data)->uid == 0,
          "identical certificate still hits the cache");
    CHECK(PINT_certcache_lookup(pforged) == NULL,
          "self-signed certificate with the CA subject misses "
          "(must go through chain verification)");
}
#endif

int main(void)
{
    memset(sig, 0x7b, sizeof(sig));
    test_config.bypass_timeout_check = 0;
    test_config.capcache_timeout = 3600;
    test_config.credcache_timeout = 3600;
#ifdef TEST_CERT
    test_config.certcache_timeout = 3600;
#endif
    CHECK(PINT_capcache_init() == 0, "capcache init");
    CHECK(PINT_credcache_init() == 0, "credcache init");
    test_credcache();
    test_capcache();
#if defined(ENABLE_SECURITY_KEY) || defined(ENABLE_SECURITY_CERT)
    test_kid_revocation();
#endif
#ifdef TEST_CERT
    CHECK(PINT_certcache_init() == 0, "certcache init");
    test_certcache();
#endif
    printf("\n%d checks, %d failures\n", checks, failures);
    return failures ? 1 : 0;
}
