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
    h[0] = 1048576; h[1] = 1048577;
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

    make_cap(&t, h2); h2[1] = 4242;
    CHECK(PINT_capcache_lookup(&t) == NULL,
          "cached signature + handle list changed misses");

    make_cap(&t, h2); t.fsid = 43;
    CHECK(PINT_capcache_lookup(&t) == NULL,
          "cached signature + fsid changed misses");
}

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
#ifdef TEST_CERT
    CHECK(PINT_certcache_init() == 0, "certcache init");
    test_certcache();
#endif
    printf("\n%d checks, %d failures\n", checks, failures);
    return failures ? 1 : 0;
}
