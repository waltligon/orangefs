/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Regression tests for the pre-consolidation security review fixes:
 *   - issuer roles in the key ring ("C:" keys cannot issue capabilities)
 *   - capability issuer / lifetime ceiling pre-checks
 *   - fail-closed issuer binding (NULL / empty issuers)
 *   - refcounted key ring lookups
 *   - AdminIssuers matching and issuer-scoped root squash
 *   - canonical little-endian, length-prefixed signed payloads
 * Stand-alone: needs only OpenSSL (pint-crypto-agile.c, pint-keyring.c,
 * pint-issuer-policy.c).
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <openssl/evp.h>
#include <openssl/err.h>

#include "pint-crypto-agile.h"
#include "pint-keyring.h"
#include "pint-issuer-policy.h"

#define LIMIT 512

static int checks, failures;

#define CHECK(cond, ...) do { checks++; if (!(cond)) { failures++; \
    printf("FAIL %s:%d: ", __FILE__, __LINE__); printf(__VA_ARGS__); \
    printf("\n"); } else { printf("ok:   "); printf(__VA_ARGS__); \
    printf("\n"); } } while (0)
#define EXPECT(expr, want, what) do { int _r = (expr); checks++; \
    if (_r != (want)) { failures++; printf("FAIL %s:%d: %s: got %d (%s) " \
    "want %d (%s)\n", __FILE__, __LINE__, what, _r, PINT_sig_strerror(_r), \
    (want), PINT_sig_strerror(want)); } else printf("ok:   %s\n", what); \
    } while (0)

static EVP_PKEY *ed25519(void)
{
    return EVP_PKEY_Q_keygen(NULL, NULL, "ED25519");
}

static PINT_sig_policy pol;

/* sign a capability with key, as issuer */
static int sign_cap(EVP_PKEY *key, const PINT_sig_cap_fields *f,
                    unsigned char *sig, uint32_t *len)
{
    PINT_sig_seg segs[PINT_SIG_MAX_PAYLOAD_SEGS];
    unsigned char *canon = NULL;
    int n = PINT_sig_cap_payload(f, 0, segs, &canon), r;
    if (n < 0)
        return n;
    r = PINT_sig_sign(PINT_SIG_CTX_CAPABILITY, PINT_SIG_ALG_ED25519, key,
                      segs, n, sig, LIMIT, len);
    free(canon);
    return r;
}

static int verify_cap(PINT_keyring *ring, const char *issuer,
                      const PINT_sig_cap_fields *f,
                      const unsigned char *sig, uint32_t len)
{
    PINT_sig_seg segs[PINT_SIG_MAX_PAYLOAD_SEGS];
    unsigned char *canon = NULL;
    int n = PINT_sig_cap_payload(f, PINT_sig_is_legacy(sig, len), segs,
                                 &canon), r;
    if (n < 0)
        return n;
    r = PINT_sig_verify(PINT_SIG_CTX_CAPABILITY, &pol, ring, issuer, NULL,
                        segs, n, sig, len, NULL);
    free(canon);
    return r;
}

static const uint64_t handles[3] = { 11, 22, 33 };

static void cap_fields(PINT_sig_cap_fields *f, const char *issuer)
{
    memset(f, 0, sizeof(*f));
    f->issuer = issuer;
    f->fsid = 7;
    f->timeout = 1800000000ULL;
    f->op_mask = 0x1f;
    f->num_handles = 3;
    f->handles = handles;
}

static void test_roles(void)
{
    EVP_PKEY *srv = ed25519(), *cli = ed25519(), *conv = ed25519();
    PINT_keyring *ring = PINT_keyring_new();
    PINT_sig_cap_fields f;
    unsigned char sig[LIMIT], kid[PINT_SIG_KID_LEN];
    uint32_t len = 0;
    unsigned roles = 0;
    int err = 0;
    EVP_PKEY *k;

    printf("== issuer roles\n");
    EXPECT(PINT_keyring_add(ring, "S:server-a", srv), PINT_SIG_OK,
           "add server key S:server-a");
    EXPECT(PINT_keyring_add(ring, "C:client-a", cli), PINT_SIG_OK,
           "add client key C:client-a");
    PINT_sig_key_id(cli, kid);
    CHECK(PINT_keyring_roles(ring, kid) == PINT_KEY_ROLE_CLIENT,
          "C:-only key carries only the client role");

    /* the panel hole: a client key signing a capability */
    cap_fields(&f, "S:server-a");
    EXPECT(sign_cap(cli, &f, sig, &len), PINT_SIG_OK,
           "client key can produce a signature (attacker side)");
    EXPECT(verify_cap(ring, "S:server-a", &f, sig, len), PINT_SIG_EISSUER,
           "C: key signing a capability claiming S:server-a REJECTED");
    cap_fields(&f, "S:client-a");
    sign_cap(cli, &f, sig, &len);
    EXPECT(verify_cap(ring, "S:client-a", &f, sig, len), PINT_SIG_EISSUER,
           "C: key signing a capability claiming S:<its own alias> REJECTED");
    CHECK(PINT_issuer_cap_precheck("C:client-a", 2000, 1000, 900, 1) ==
          PINT_CAP_PRECHECK_NOT_SERVER,
          "capability with a C: issuer REJECTED before signature check");
    CHECK(PINT_issuer_cap_precheck("S:", 2000, 1000, 1200, 1) ==
          PINT_CAP_PRECHECK_NOT_SERVER, "capability issuer \"S:\" REJECTED");
    CHECK(PINT_issuer_cap_precheck(NULL, 2000, 1000, 1200, 1) ==
          PINT_CAP_PRECHECK_NOT_SERVER, "capability with NULL issuer REJECTED");

    /* a genuine server capability */
    cap_fields(&f, "S:server-a");
    EXPECT(sign_cap(srv, &f, sig, &len), PINT_SIG_OK, "server signs");
    EXPECT(verify_cap(ring, "S:server-a", &f, sig, len), PINT_SIG_OK,
           "server key capability accepted");
    EXPECT(verify_cap(ring, "C:server-a", &f, sig, len), PINT_SIG_EISSUER,
           "server key does not satisfy a C: issuer it was not listed as");

    /* converged host: same key listed as S: and C: */
    EXPECT(PINT_keyring_add(ring, "S:node-1", conv), PINT_SIG_OK,
           "converged host listed as S:node-1");
    EXPECT(PINT_keyring_add(ring, "C:node-1", conv), PINT_SIG_OK,
           "converged host also listed as C:node-1");
    PINT_sig_key_id(conv, kid);
    CHECK(PINT_keyring_roles(ring, kid) ==
          (PINT_KEY_ROLE_SERVER | PINT_KEY_ROLE_CLIENT),
          "converged key carries both roles");
    EXPECT(PINT_keyring_add(ring, "C:other", conv), PINT_SIG_EISSUER,
           "one key cannot be bound to a second alias");
    cap_fields(&f, "S:node-1");
    sign_cap(conv, &f, sig, &len);
    EXPECT(verify_cap(ring, "S:node-1", &f, sig, len), PINT_SIG_OK,
           "converged host capability accepted");

    /* refcounted lookup: the key outlives the ring */
    k = PINT_keyring_lookup(ring, kid, "S:node-1", &roles, &err);
    CHECK(k != NULL && err == PINT_SIG_OK, "lookup returns a reference");
    k = k ? k : NULL;
    {
        EVP_PKEY *byiss = PINT_keyring_by_issuer(ring, "C:client-a", 0);
        CHECK(byiss != NULL, "by_issuer returns a reference");
        CHECK(PINT_keyring_by_issuer(ring, "S:client-a", 0) == NULL,
              "by_issuer honours the role prefix");
        CHECK(PINT_keyring_has_issuer(ring, "C:client-a") &&
              !PINT_keyring_has_issuer(ring, "C:nobody"),
              "has_issuer");
        PINT_keyring_free(ring);
        ring = NULL;
        /* use both references after the ring is gone */
        CHECK(PINT_sig_alg_matches_key(PINT_SIG_ALG_ED25519, k) &&
              PINT_sig_alg_matches_key(PINT_SIG_ALG_ED25519, byiss),
              "keys returned by lookups stay valid after the ring is freed");
        EVP_PKEY_free(byiss);
    }
    EVP_PKEY_free(k);
    EVP_PKEY_free(srv); EVP_PKEY_free(cli); EVP_PKEY_free(conv);
}

static void test_lifetime(void)
{
    printf("== capability lifetime ceiling\n");
    /* CapabilityTimeoutSecs 600 + skew 300 */
    CHECK(PINT_issuer_cap_precheck("S:a", 1000 + 600, 1000, 900, 1) ==
          PINT_CAP_PRECHECK_OK, "normal 600 s capability accepted");
    CHECK(PINT_issuer_cap_precheck("S:a", 1000 + 900, 1000, 900, 1) ==
          PINT_CAP_PRECHECK_OK, "capability at the ceiling accepted");
    CHECK(PINT_issuer_cap_precheck("S:a", 1000 + 901, 1000, 900, 1) ==
          PINT_CAP_PRECHECK_TOO_LONG, "capability 1 s past ceiling REJECTED");
    CHECK(PINT_issuer_cap_precheck("S:a", 1000 + 315360000ULL, 1000, 900, 1)
          == PINT_CAP_PRECHECK_TOO_LONG,
          "ten-year capability (stolen key) REJECTED");
    CHECK(PINT_issuer_cap_precheck("S:a", 999, 1000, 900, 1) ==
          PINT_CAP_PRECHECK_EXPIRED, "expired capability REJECTED");
    CHECK(PINT_issuer_cap_precheck("S:a", 1000 + 315360000ULL, 1000, 900, 0)
          == PINT_CAP_PRECHECK_OK,
          "time checks skipped only when timeouts are turned off");
}

static void test_cred_lifetime(void)
{
    /* MaxCredentialTimeoutSecs 3600 + skew 300 */
    const uint64_t now = 1800000000ULL, max = 3600 + 300;

    printf("== credential lifetime ceiling\n");
    CHECK(PINT_cred_lifetime_check(now + 60, now, max) ==
          PINT_CRED_LIFETIME_OK, "60 s credential accepted");
    CHECK(PINT_cred_lifetime_check(now + 3600, now, max) ==
          PINT_CRED_LIFETIME_OK, "default 3600 s credential accepted");
    CHECK(PINT_cred_lifetime_check(now + 3900, now, max) ==
          PINT_CRED_LIFETIME_OK, "credential at the ceiling (skew) accepted");
    CHECK(PINT_cred_lifetime_check(now, now, max) == PINT_CRED_LIFETIME_OK,
          "credential expiring this second accepted");
    CHECK(PINT_cred_lifetime_check(now + 3901, now, max) ==
          PINT_CRED_LIFETIME_TOO_LONG, "1 s past the ceiling REJECTED");
    CHECK(PINT_cred_lifetime_check(now + 86400, now, max) ==
          PINT_CRED_LIFETIME_TOO_LONG, "1 day credential REJECTED");
    CHECK(PINT_cred_lifetime_check(now + 315360000ULL, now, max) ==
          PINT_CRED_LIFETIME_TOO_LONG,
          "ten-year client-minted credential REJECTED");
    CHECK(PINT_cred_lifetime_check(now - 1, now, max) ==
          PINT_CRED_LIFETIME_EXPIRED, "expired credential REJECTED");
    CHECK(PINT_cred_lifetime_check(UINT64_MAX, now, max) ==
          PINT_CRED_LIFETIME_TOO_LONG, "wrapped timeout REJECTED");
    CHECK(PINT_cred_lifetime_check(now + 315360000ULL, now,
                                   315360000ULL + 300) ==
          PINT_CRED_LIFETIME_OK,
          "an explicitly raised ceiling accepts long credentials");
}

static void test_null_issuer(void)
{
    EVP_PKEY *k = ed25519();
    PINT_keyring *ring = PINT_keyring_new();
    PINT_sig_cap_fields f;
    PINT_sig_cred_fields c;
    PINT_sig_seg segs[PINT_SIG_MAX_PAYLOAD_SEGS];
    unsigned char sig[LIMIT], *canon = NULL;
    uint32_t len = 0, groups[1] = { 100 };

    printf("== fail-closed issuer binding\n");
    EXPECT(PINT_keyring_add(ring, NULL, k), PINT_SIG_EINVAL,
           "keyring add with NULL issuer REJECTED");
    EXPECT(PINT_keyring_add(ring, "", k), PINT_SIG_EINVAL,
           "keyring add with empty issuer REJECTED");
    EXPECT(PINT_keyring_add(ring, "C:", k), PINT_SIG_EINVAL,
           "keyring add with empty alias REJECTED");
    EXPECT(PINT_keyring_add(ring, "S:server-a", k), PINT_SIG_OK, "add");
    cap_fields(&f, "S:server-a");
    sign_cap(k, &f, sig, &len);
    EXPECT(verify_cap(ring, NULL, &f, sig, len), PINT_SIG_EISSUER,
           "verify with NULL issuer (no bound key) REJECTED");
    EXPECT(verify_cap(ring, "", &f, sig, len), PINT_SIG_EISSUER,
           "verify with empty issuer REJECTED");
    cap_fields(&f, NULL);
    EXPECT(PINT_sig_cap_payload(&f, 0, segs, &canon), PINT_SIG_EISSUER,
           "canonical capability payload without issuer REJECTED");
    memset(&c, 0, sizeof(c));
    c.userid = 100; c.num_groups = 1; c.groups = groups; c.timeout = 5;
    EXPECT(PINT_sig_cred_payload(&c, 0, segs, &canon), PINT_SIG_EISSUER,
           "canonical credential payload without issuer REJECTED");
    c.issuer = "";
    EXPECT(PINT_sig_cred_payload(&c, 0, segs, &canon), PINT_SIG_EISSUER,
           "canonical credential payload with empty issuer REJECTED");
    PINT_keyring_free(ring);
    EVP_PKEY_free(k);
}

static void test_admin(void)
{
    uint32_t uid, groups[3];

    printf("== AdminIssuers / issuer-scoped root squash\n");
    CHECK(PINT_issuer_list_match("C:admin-node, S:*", "S:server-a"),
          "S:* matches a server issuer");
    CHECK(PINT_issuer_list_match("C:admin-node, S:*", "C:admin-node"),
          "exact entry matches");
    CHECK(!PINT_issuer_list_match("C:admin-node, S:*", "C:partner-node"),
          "unlisted partner issuer does not match");
    CHECK(!PINT_issuer_list_match("C:admin-node", "C:admin-node-2"),
          "exact entry is not a prefix match");
    CHECK(PINT_issuer_list_match("C:lab-*", "C:lab-42"), "prefix entry");
    CHECK(PINT_issuer_list_match("/O=Example/OU=Ops/CN=admin",
                                 "/O=Example/OU=Ops/CN=admin"),
          "certificate subject DN entry");
    CHECK(!PINT_issuer_list_match("S:*", NULL) &&
          !PINT_issuer_list_match("*", ""),
          "NULL / empty issuer never matches");

    /* non-admin issuer claiming uid 0: squashed, so PINT_get_capabilities
     * (which grants PINT_CAP_ADMIN only to uid 0) denies admin */
    uid = 0; groups[0] = 0; groups[1] = 27; groups[2] = 0;
    CHECK(PINT_issuer_squash_root(&uid, 3, groups, PINT_ISSUER_SQUASH_UID,
                                  PINT_ISSUER_SQUASH_GID) == 1 &&
          uid == PINT_ISSUER_SQUASH_UID &&
          groups[0] == PINT_ISSUER_SQUASH_GID && groups[1] == 27 &&
          groups[2] == PINT_ISSUER_SQUASH_GID,
          "non-admin uid 0 / gid 0 squashed to 65534 (no PINT_CAP_ADMIN)");
    uid = 1000; groups[0] = 1000;
    CHECK(PINT_issuer_squash_root(&uid, 1, groups, PINT_ISSUER_SQUASH_UID,
                                  PINT_ISSUER_SQUASH_GID) == 0 &&
          uid == 1000 && groups[0] == 1000,
          "ordinary ids untouched");
}

/* expected canonical capability bytes for cap_fields("S:ab") */
static void test_canonical(void)
{
    static const unsigned char want_cap[] = {
        10,0,0,0, 'O','F','S','-','C','A','P','-','v','1',
        4,0,0,0, 'S',':','a','b',
        7,0,0,0,
        0x00,0xd2,0x49,0x6b,0,0,0,0,      /* 1800000000 = 0x6B49D200 */
        0x1f,0,0,0,
        3,0,0,0,
        11,0,0,0,0,0,0,0, 22,0,0,0,0,0,0,0, 33,0,0,0,0,0,0,0
    };
    static const unsigned char want_cred[] = {
        11,0,0,0, 'O','F','S','-','C','R','E','D','-','v','1',
        0xe8,0x03,0,0,                    /* uid 1000 */
        2,0,0,0, 0xe8,0x03,0,0, 27,0,0,0,
        4,0,0,0, 'C',':','h','1',
        0x10,0,0,0,0x01,0,0,0             /* 0x100000010 */
    };
    EVP_PKEY *k = ed25519();
    PINT_keyring *ring = PINT_keyring_new();
    PINT_sig_cap_fields f, t;
    PINT_sig_cred_fields c, ct;
    PINT_sig_seg segs[PINT_SIG_MAX_PAYLOAD_SEGS];
    unsigned char *canon = NULL, sig[LIMIT];
    uint32_t len = 0, groups[2] = { 1000, 27 }, g2[2];
    uint64_t h2[3];
    int n;

    printf("== canonical little-endian length-prefixed payloads\n");
    cap_fields(&f, "S:ab");
    n = PINT_sig_cap_payload(&f, 0, segs, &canon);
    CHECK(n == 1 && segs[0].len == sizeof(want_cap) &&
          memcmp(segs[0].base, want_cap, sizeof(want_cap)) == 0,
          "capability payload is the documented LE layout (%u bytes)",
          (unsigned) sizeof(want_cap));
    free(canon);

    memset(&c, 0, sizeof(c));
    c.userid = 1000; c.num_groups = 2; c.groups = groups; c.issuer = "C:h1";
    c.timeout = 0x100000010ULL;
    n = PINT_sig_cred_payload(&c, 0, segs, &canon);
    CHECK(n == 1 && segs[0].len == sizeof(want_cred) &&
          memcmp(segs[0].base, want_cred, sizeof(want_cred)) == 0,
          "credential payload is the documented LE layout (%u bytes)",
          (unsigned) sizeof(want_cred));
    free(canon);

    /* legacy layout is the historical raw host-order field sequence */
    n = PINT_sig_cred_payload(&c, 1, segs, &canon);
    CHECK(n == 5 && canon == NULL && segs[0].len == 4 && segs[1].len == 4 &&
          segs[2].len == 8 && segs[3].len == 4 && segs[4].len == 8 &&
          memcmp(segs[0].base, &c.userid, 4) == 0,
          "legacy credential layout unchanged (raw host order)");
    n = PINT_sig_cap_payload(&f, 1, segs, &canon);
    CHECK(n == 6 && segs[0].len == 4 && segs[5].len == 24,
          "legacy capability layout unchanged (raw host order)");

    /* round trip + tamper on every field */
    PINT_keyring_add(ring, "S:ab", k);
    EXPECT(sign_cap(k, &f, sig, &len), PINT_SIG_OK, "sign canonical cap");
    EXPECT(verify_cap(ring, "S:ab", &f, sig, len), PINT_SIG_OK,
           "canonical capability round trip");
    t = f; t.fsid = 8;
    EXPECT(verify_cap(ring, "S:ab", &t, sig, len), PINT_SIG_EBADSIG,
           "tampered fsid REJECTED");
    t = f; t.timeout++;
    EXPECT(verify_cap(ring, "S:ab", &t, sig, len), PINT_SIG_EBADSIG,
           "tampered timeout REJECTED");
    t = f; t.op_mask |= 0x20;
    EXPECT(verify_cap(ring, "S:ab", &t, sig, len), PINT_SIG_EBADSIG,
           "tampered op_mask (adding ADMIN) REJECTED");
    t = f; t.num_handles = 2;
    EXPECT(verify_cap(ring, "S:ab", &t, sig, len), PINT_SIG_EBADSIG,
           "dropped handle REJECTED");
    memcpy(h2, handles, sizeof(h2)); h2[2] = 34;
    t = f; t.handles = h2;
    EXPECT(verify_cap(ring, "S:ab", &t, sig, len), PINT_SIG_EBADSIG,
           "tampered handle REJECTED");
    {
        /* boundary shift: with raw concatenation "S:ab"+fsid could be
         * re-split; the length prefix makes every split distinct */
        PINT_sig_cap_fields a, b;
        PINT_sig_seg sa[PINT_SIG_MAX_PAYLOAD_SEGS], sb[PINT_SIG_MAX_PAYLOAD_SEGS];
        unsigned char *ca = NULL, *cb = NULL;
        cap_fields(&a, "S:ab"); cap_fields(&b, "S:a");
        PINT_sig_cap_payload(&a, 0, sa, &ca);
        PINT_sig_cap_payload(&b, 0, sb, &cb);
        CHECK(sa[0].len != sb[0].len ||
              memcmp(sa[0].base, sb[0].base, sa[0].len) != 0,
              "issuer length prefix prevents field boundary shifts");
        free(ca); free(cb);
    }
    {
        PINT_sig_seg cs[PINT_SIG_MAX_PAYLOAD_SEGS];
        unsigned char *cc = NULL;
        n = PINT_sig_cred_payload(&c, 0, cs, &cc);
        EXPECT(PINT_sig_sign(PINT_SIG_CTX_CREDENTIAL, PINT_SIG_ALG_ED25519, k,
                             cs, n, sig, LIMIT, &len), PINT_SIG_OK,
               "sign canonical credential");
        free(cc);
        PINT_keyring_free(ring); ring = PINT_keyring_new();
        PINT_keyring_add(ring, "C:h1", k);
        n = PINT_sig_cred_payload(&c, 0, cs, &cc);
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CREDENTIAL, &pol, ring, "C:h1",
                               NULL, cs, n, sig, len, NULL), PINT_SIG_OK,
               "canonical credential round trip");
        free(cc);
        ct = c; ct.userid = 0;
        n = PINT_sig_cred_payload(&ct, 0, cs, &cc);
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CREDENTIAL, &pol, ring, "C:h1",
                               NULL, cs, n, sig, len, NULL), PINT_SIG_EBADSIG,
               "credential uid changed to 0 REJECTED");
        free(cc);
        memcpy(g2, groups, sizeof(g2)); g2[1] = 0;
        ct = c; ct.groups = g2;
        n = PINT_sig_cred_payload(&ct, 0, cs, &cc);
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CREDENTIAL, &pol, ring, "C:h1",
                               NULL, cs, n, sig, len, NULL), PINT_SIG_EBADSIG,
               "credential group changed to 0 REJECTED");
        free(cc);
        ct = c; ct.issuer = "C:h2";
        n = PINT_sig_cred_payload(&ct, 0, cs, &cc);
        EXPECT(PINT_sig_verify(PINT_SIG_CTX_CREDENTIAL, &pol, ring, "C:h1",
                               NULL, cs, n, sig, len, NULL), PINT_SIG_EBADSIG,
               "credential issuer changed REJECTED");
        free(cc);
    }
    PINT_keyring_free(ring);
    EVP_PKEY_free(k);
}

int main(void)
{
    PINT_sig_policy_default(&pol);
    test_roles();
    test_lifetime();
    test_cred_lifetime();
    test_null_issuer();
    test_admin();
    test_canonical();
    printf("panel-fixes-test: %d checks, %d failures\n", checks, failures);
    return failures ? 1 : 0;
}
