/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Milestone 3: trust store live reload (PINT_security_policy_reload) with
 * the real server security caches.  Checks the atomic key ring swap, that
 * a ring reference taken before a reload stays valid, that newly revoked
 * and no-longer-trusted kids are purged from the credential and
 * capability caches, and that every kind of bad reload leaves the
 * previous trust state active.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <openssl/evp.h>

#include "pvfs2-config.h"
#include "pvfs2-types.h"
#include "server-config.h"
#include "pint-util.h"
#include "seccache.h"
#ifdef ENABLE_CAPCACHE
#include "capcache.h"
#endif
#ifdef ENABLE_CREDCACHE
#include "credcache.h"
#endif
#include "pint-security.h"
#include "pint-crypto-agile.h"
#include "pint-keyring.h"
#include "pint-security-policy.h"

static struct server_configuration_s test_config;
struct server_configuration_s *PINT_get_server_config(void)
{
    return &test_config;
}

static int failures = 0, checks = 0;
#define CHECK(cond, msg) do { checks++; if (!(cond)) { failures++; \
    printf("FAIL: %s (%s:%d)\n", msg, __FILE__, __LINE__); } \
    else printf("ok:   %s\n", msg); } while (0)

static EVP_PKEY *srv, *ka, *kb;
static unsigned char kid_s[16], kid_a[16], kid_b[16];
static char hex_s[33], hex_a[33];

/* loaders: the trust store contents for a reload */
static int load_sab(PINT_keyring *r, void *arg)
{
    (void) arg;
    return (PINT_security_ring_add_key(r, "S:server-a", srv) ||
            PINT_security_ring_add_key(r, "C:client-a", ka) ||
            PINT_security_ring_add_key(r, "C:client-b", kb)) ? -1 : 0;
}
static int load_sa(PINT_keyring *r, void *arg)
{
    (void) arg;
    return (PINT_security_ring_add_key(r, "S:server-a", srv) ||
            PINT_security_ring_add_key(r, "C:client-a", ka)) ? -1 : 0;
}
static int load_fail(PINT_keyring *r, void *arg)
{
    (void) arg;
    PINT_security_ring_add_key(r, "S:server-a", srv);
    return -PVFS_EIO;     /* e.g. a corrupt TrustStore half way through */
}

static int purge_calls;
static int purge(const unsigned char *kid, void *arg)
{
    int n = 0, r;
    (void) arg; (void) r;
    purge_calls++;
#ifdef ENABLE_CREDCACHE
    r = PINT_credcache_purge_by_kid(kid); if (r > 0) n += r;
#endif
#ifdef ENABLE_CAPCACHE
    r = PINT_capcache_purge_by_kid(kid); if (r > 0) n += r;
#endif
    (void) kid;
    return n;
}

#ifdef ENABLE_CREDCACHE
/* a well-formed "OFS" v1 envelope carrying a given kid */
static unsigned char envs[4][88];
static unsigned char *env(int slot, const unsigned char *kid)
{
    unsigned char *e = envs[slot];
    e[0] = 'O'; e[1] = 'F'; e[2] = 'S'; e[3] = 1; e[4] = 0x01; e[5] = 16;
    memcpy(e + 6, kid, 16);
    e[22] = 0; e[23] = 64;
    memset(e + 24, 0x40 + slot, 64);
    return e;
}
static PVFS_gid gids[2] = { 1000, 27 };
static void cred(PVFS_credential *c, int uid, const char *iss,
                 unsigned char *sig)
{
    memset(c, 0, sizeof(*c));
    c->userid = uid; c->num_groups = 2; c->group_array = gids;
    c->issuer = (char *) iss;
    c->timeout = PINT_util_get_current_time() + 3600;
    c->sig_size = 88; c->signature = sig;
}
#endif

int main(void)
{
    PINT_security_reload_stats st;
    PINT_keyring *before, *now;
    PINT_sig_policy pol;
    unsigned long gen0;
    EVP_PKEY *k;
    int err, ret;

    srv = EVP_PKEY_Q_keygen(NULL, NULL, "ED25519");
    ka = EVP_PKEY_Q_keygen(NULL, NULL, "ED25519");
    kb = EVP_PKEY_Q_keygen(NULL, NULL, "EC", "P-256");
    PINT_sig_key_id(srv, kid_s); PINT_sig_key_id(ka, kid_a);
    PINT_sig_key_id(kb, kid_b);
    PINT_sig_kid_to_hex(kid_s, hex_s); PINT_sig_kid_to_hex(kid_a, hex_a);

#ifdef ENABLE_CREDCACHE
    PINT_credcache_init();
#endif
#ifdef ENABLE_CAPCACHE
    PINT_capcache_init();
#endif
#if defined(ENABLE_CAPCACHE) || defined(ENABLE_CREDCACHE)
    PINT_seccache_set_kid_revoked_check(PINT_security_kid_revoked);
#endif

    memset(&test_config, 0, sizeof(test_config));
    CHECK(PINT_security_policy_init(&test_config, srv) == 0,
          "policy init (Ed25519 ServerKey, default profile)");
    CHECK(PINT_security_policy_add_key("S:server-a", srv) == 0 &&
          PINT_security_policy_add_key("C:client-a", ka) == 0,
          "start-up trust store: server key + client key A");
    before = PINT_security_keyring_get();
    CHECK(before && PINT_keyring_count(before) == 2, "start-up ring: 2 keys");
    gen0 = PINT_security_trust_generation();

#ifdef ENABLE_CREDCACHE
    {
        PVFS_credential c;
        cred(&c, 5001, "C:client-a", env(0, kid_a));
        CHECK(PINT_credcache_insert(&c) == 0, "cache a credential signed by A");
        cred(&c, 5002, "C:client-a", env(1, kid_a));
        PINT_credcache_insert(&c);
    }
#endif

    /* 1: add key B */
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret == 0 && st.keys == 3 && st.newly_revoked == 0 &&
          st.removed == 0 && st.purged_kids == 0,
          "reload 1 (add key B): 3 keys, nothing revoked or purged");
    CHECK(PINT_security_trust_generation() == gen0 + 1,
          "reload 1 bumps the trust generation");
    now = PINT_security_keyring_get();
    CHECK(now != before, "reload 1 swapped in a new ring");
    k = PINT_keyring_lookup(now, kid_b, "C:client-b", NULL, &err);
    CHECK(k != NULL, "key B trusted after reload 1");
    EVP_PKEY_free(k);
    k = PINT_keyring_lookup(before, kid_a, "C:client-a", NULL, &err);
    CHECK(k != NULL && PINT_keyring_count(before) == 2,
          "ring held across the reload (in-flight verify) is still valid");
    EVP_PKEY_free(k);
    PINT_security_keyring_put(now);
#ifdef ENABLE_CREDCACHE
    {
        PVFS_credential c;
        cred(&c, 5001, "C:client-a", envs[0]);
        CHECK(PINT_credcache_lookup(&c) != NULL,
              "cached A credential survives a reload that keeps A");
    }
#endif

    /* 2: revoke A */
    test_config.revoked_key_ids = hex_a;
    purge_calls = 0;
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret == 0 && st.newly_revoked == 1 && st.revoked == 1 &&
          st.purged_kids == 1 && purge_calls == 1,
          "reload 2 (RevokedKeyIDs A): one newly revoked kid purged");
#ifdef ENABLE_CREDCACHE
    CHECK(st.purged_entries == 2,
          "reload 2 evicted both cached credentials signed by A");
    {
        PVFS_credential c;
        cred(&c, 5001, "C:client-a", envs[0]);
        CHECK(PINT_credcache_lookup(&c) == NULL,
              "A credential no longer hits the cache");
    }
#endif
    CHECK(PINT_security_kid_revoked(kid_a) && !PINT_security_kid_revoked(kid_b),
          "A revoked, B still trusted");
    now = PINT_security_keyring_get();
    k = PINT_keyring_lookup(now, kid_a, "C:client-a", NULL, &err);
    CHECK(k == NULL && err == PINT_SIG_EREVOKED, "lookup of A: EREVOKED");
    PINT_security_keyring_put(now);

    /* 2b: same revocation again: nothing new to purge */
    purge_calls = 0;
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret == 0 && st.newly_revoked == 0 && purge_calls == 0,
          "repeat reload: revocation already applied, no purge");

    /* 3: failing loader (corrupt trust store) keeps everything */
    now = PINT_security_keyring_get();
    gen0 = PINT_security_trust_generation();
    ret = PINT_security_policy_reload(&test_config, srv, load_fail, NULL,
                                      purge, NULL, &st);
    {
        PINT_keyring *after = PINT_security_keyring_get();
        CHECK(ret < 0 && after == now &&
              PINT_security_trust_generation() == gen0,
              "failed load: previous ring stays active, generation same");
        CHECK(PINT_keyring_count(after) == 3 &&
              PINT_security_kid_revoked(kid_a),
              "failed load: keys and revocations unchanged");
        PINT_security_keyring_put(after);
    }
    PINT_security_keyring_put(now);

    /* 4: B removed from the trust store */
    test_config.revoked_key_ids = NULL;
    purge_calls = 0;
    ret = PINT_security_policy_reload(&test_config, srv, load_sa, NULL,
                                      purge, NULL, &st);
    CHECK(ret == 0 && st.keys == 2 && st.removed == 1 && purge_calls == 1,
          "reload 4 (B dropped): B counted as removed and purged");
    CHECK(!PINT_security_kid_revoked(kid_a),
          "reload 4 (A unrevoked) A trusted again");

    /* 5: CryptoProfile strict (own Ed25519 key still allowed) */
    test_config.crypto_profile = "strict";
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    PINT_security_sig_policy_copy(&pol);
    CHECK(ret == 0 && PINT_sig_policy_allows(&pol, PINT_SIG_ALG_ED25519) &&
          !PINT_sig_policy_allows(&pol, PINT_SIG_ALG_ECDSA_P256_SHA256),
          "reload 5: CryptoProfile strict live (P-256 now refused)");

    /* 6: policy that rejects this server's own signatures is refused */
    test_config.crypto_profile = NULL;
    test_config.allowed_algorithms = "ecdsa-p256-sha256";
    gen0 = PINT_security_trust_generation();
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    PINT_security_sig_policy_copy(&pol);
    CHECK(ret < 0 && PINT_security_trust_generation() == gen0 &&
          !PINT_sig_policy_allows(&pol, PINT_SIG_ALG_ECDSA_P256_SHA256),
          "reload 6: AllowedAlgorithms without own alg refused, strict kept");
    test_config.allowed_algorithms = NULL;

    /* 7: unknown CryptoProfile */
    test_config.crypto_profile = "bogus";
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret < 0 && PINT_security_trust_generation() == gen0,
          "reload 7: unknown CryptoProfile refused");
    test_config.crypto_profile = NULL;

    /* 8: own ServerKey revoked */
    test_config.revoked_key_ids = hex_s;
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret < 0 && !PINT_security_kid_revoked(kid_s),
          "reload 8: revoking this server's own key refused");

    /* 9: malformed RevokedKeyIDs */
    test_config.revoked_key_ids = "zz-not-hex";
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret < 0 && PINT_security_trust_generation() == gen0,
          "reload 9: malformed RevokedKeyIDs refused");
    test_config.revoked_key_ids = NULL;

    /* 10: compat profile turns on legacy acceptance live */
    test_config.crypto_profile = "compat";
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    PINT_security_sig_policy_copy(&pol);
    CHECK(ret == 0 && pol.legacy_compat == 1,
          "reload 10: CryptoProfile compat live (legacy accepted)");
    test_config.crypto_profile = NULL;

    /* the ring taken before the first reload is still intact */
    CHECK(PINT_keyring_count(before) == 2, "pre-reload ring still intact");
    PINT_security_keyring_put(before);

    PINT_security_policy_finalize();
    CHECK(PINT_security_keyring_get() == NULL &&
          PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st) < 0,
          "reload after finalize is refused");
#if defined(ENABLE_CAPCACHE) || defined(ENABLE_CREDCACHE)
    PINT_seccache_set_kid_revoked_check(NULL);
#endif
    EVP_PKEY_free(srv); EVP_PKEY_free(ka); EVP_PKEY_free(kb);
    printf("trust-reload-test: %d/%d checks passed\n", checks - failures,
           checks);
    return failures ? 1 : 0;
}
