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
 * previous trust state active.  In pki mode it also checks the
 * reloadable CA bundle (TrustStore / CAFile): parsing and validation,
 * the reference-counted store swap, refusal of bad bundles, CA change
 * detection and the certificate / credential cache purge.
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
#ifdef ENABLE_SECURITY_CERT
#include <unistd.h>
#include <sys/stat.h>
#include <openssl/pem.h>
#include <openssl/x509.h>
#include <openssl/x509v3.h>
#include "pint-cert.h"
#include "cert-util.h"
#ifdef ENABLE_CERTCACHE
#include "certcache.h"
#endif
#endif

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


#ifdef ENABLE_SECURITY_CERT
/* ---- pki mode: reloadable CA bundle (TrustStore / CAFile) ---- */
void PINT_security_error(const char *prefix, int err)
{
    (void) prefix; (void) err;
}

static long serial = 1;
static X509 *mkcert(EVP_PKEY *key, const char *cn, X509 *issuer,
                    EVP_PKEY *ikey, int ca)
{
    X509 *x = X509_new();
    X509_NAME *n;
    X509V3_CTX v3;
    X509_EXTENSION *e;

    X509_set_version(x, 2);
    ASN1_INTEGER_set(X509_get_serialNumber(x), serial++);
    X509_gmtime_adj(X509_getm_notBefore(x), -60);
    X509_gmtime_adj(X509_getm_notAfter(x), 3600);
    X509_set_pubkey(x, key);
    n = X509_get_subject_name(x);
    X509_NAME_add_entry_by_txt(n, "O", MBSTRING_ASC,
                               (const unsigned char *) "ofs-test", -1, -1, 0);
    X509_NAME_add_entry_by_txt(n, "CN", MBSTRING_ASC,
                               (const unsigned char *) cn, -1, -1, 0);
    X509_set_issuer_name(x, issuer ? X509_get_subject_name(issuer) : n);
    X509V3_set_ctx_nodb(&v3);
    X509V3_set_ctx(&v3, issuer ? issuer : x, x, NULL, NULL, 0);
    e = X509V3_EXT_conf_nid(NULL, &v3, NID_basic_constraints,
                            ca ? "critical,CA:TRUE" : "critical,CA:FALSE");
    X509_add_ext(x, e, -1);
    X509_EXTENSION_free(e);
    X509_sign(x, ikey, EVP_sha256());
    return x;
}
static char tmpdir[64];
static const char *tpath(const char *name)
{
    static char p[4][128];
    static int k;
    k = (k + 1) % 4;
    snprintf(p[k], sizeof(p[k]), "%s/%s", tmpdir, name);
    return p[k];
}
static void wpem(const char *path, X509 *a, X509 *b)
{
    FILE *f = fopen(path, "w");
    if (a) PEM_write_X509(f, a);
    if (b) PEM_write_X509(f, b);
    fclose(f);
}
static void wtext(const char *path, const char *text, size_t len)
{
    FILE *f = fopen(path, "w");
    fwrite(text, 1, len, f);
    fclose(f);
}
static int verify_with(X509_STORE *s, X509 *x)
{
    X509_STORE_CTX *ctx = X509_STORE_CTX_new();
    int ok = X509_STORE_CTX_init(ctx, s, x, NULL) && X509_verify_cert(ctx) > 0;
    X509_STORE_CTX_free(ctx);
    return ok;
}
static int refused(const char *path)
{
    X509_STORE *s = (X509_STORE *) 1;
    STACK_OF(X509) *c = (STACK_OF(X509) *) 1;
    return PINT_trust_store_load_file(path, &s, &c) < 0 && s == NULL &&
           c == NULL;
}

static void pki_checks(void)
{
    EVP_PKEY *kca = EVP_PKEY_Q_keygen(NULL, NULL, "EC", "P-256");
    EVP_PKEY *kcb = EVP_PKEY_Q_keygen(NULL, NULL, "EC", "P-256");
    EVP_PKEY *ku = EVP_PKEY_Q_keygen(NULL, NULL, "ED25519");
    EVP_PKEY *kx = EVP_PKEY_Q_keygen(NULL, NULL, "ED25519");
    X509 *ca_a = mkcert(kca, "ofs-ca-a", NULL, kca, 1);
    X509 *ca_b = mkcert(kcb, "ofs-ca-b", NULL, kcb, 1);
    X509 *ua = mkcert(ku, "user-a", ca_a, kca, 0);
    X509 *ub = mkcert(ku, "user-b", ca_b, kcb, 0);
    X509_STORE *s, *held;
    STACK_OF(X509) *ca, *cb, *cab, *cba, *ca2;
    char *pem;
    long n;
    int ret;

    snprintf(tmpdir, sizeof(tmpdir), "/tmp/ofs-trust-reload.%d", (int) getpid());
    mkdir(tmpdir, 0700);
    wpem(tpath("a.pem"), ca_a, NULL);
    wpem(tpath("b.pem"), ca_b, NULL);
    wpem(tpath("ab.pem"), ca_a, ca_b);
    wpem(tpath("ba.pem"), ca_b, ca_a);
    wpem(tpath("leaf.pem"), ua, NULL);

    ret = PINT_trust_store_load_file(tpath("a.pem"), &s, &ca);
    CHECK(ret == 0 && s && ca && sk_X509_num(ca) == 1,
          "pki: CAFile with CA A parses (1 CA certificate)");
    PINT_trust_store_swap(s);
    CHECK(PINT_verify_certificate(ua) == 0 && PINT_verify_certificate(ub) != 0,
          "pki: TrustStore A: user cert from A verifies, from B does not");

    held = PINT_trust_store_get();
    ret = PINT_trust_store_load_file(tpath("b.pem"), &s, &cb);
    CHECK(ret == 0 && sk_X509_num(cb) == 1, "pki: CAFile with CA B parses");
    PINT_trust_store_swap(s);
    CHECK(PINT_verify_certificate(ub) == 0 && PINT_verify_certificate(ua) != 0,
          "pki: after swap to B: B user verifies, A user refused at once");
    CHECK(verify_with(held, ua) && !verify_with(held, ub),
          "pki: store referenced before the swap (in-flight verify) still "
          "valid");
    PINT_trust_store_put(held);

    ret = PINT_trust_store_load_file(tpath("ab.pem"), &s, &cab);
    CHECK(ret == 0 && sk_X509_num(cab) == 2 && verify_with(s, ua) &&
          verify_with(s, ub), "pki: bundle A+B: 2 CAs, both users verify");
    X509_STORE_free(s);
    PINT_trust_store_load_file(tpath("ba.pem"), &s, &cba);
    X509_STORE_free(s);
    PINT_trust_store_load_file(tpath("a.pem"), &s, &ca2);
    X509_STORE_free(s);
    CHECK(PINT_cert_stack_equal(cab, cba) && PINT_cert_stack_equal(ca, ca2) &&
          !PINT_cert_stack_equal(ca, cab) && !PINT_cert_stack_equal(ca, cb),
          "pki: CA change detection (order-insensitive set compare)");
    CHECK(PINT_cert_stack_find_key(cab, kca) == 0 &&
          PINT_cert_stack_find_key(cab, kcb) == 1 &&
          PINT_cert_stack_find_key(cab, kx) == -1,
          "pki: CA key lookup in a bundle (CAKeyFile / no-KeyStore check)");

    /* bad bundles are refused and the live store is untouched */
    wtext(tpath("empty.pem"), "", 0);
    wtext(tpath("text.pem"), "no certificates here\n", 21);
    wtext(tpath("bad64.pem"), "-----BEGIN CERTIFICATE-----\nnot base64!\n"
          "-----END CERTIFICATE-----\n", 67);
    {
        BIO *m = BIO_new(BIO_s_mem());
        PEM_write_bio_X509(m, ca_a);
        n = BIO_get_mem_data(m, &pem);
        wtext(tpath("trunc.pem"), pem, (size_t) n / 2);
        /* good CA followed by a corrupt block */
        {
            FILE *f = fopen(tpath("goodbad.pem"), "w");
            fwrite(pem, 1, (size_t) n, f);
            fputs("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n", f);
            fclose(f);
        }
        BIO_free(m);
    }
    CHECK(refused(tpath("empty.pem")), "pki: empty CAFile refused");
    CHECK(refused(tpath("text.pem")), "pki: CAFile without PEM refused");
    CHECK(refused(tpath("bad64.pem")), "pki: corrupt PEM (bad base64) refused");
    CHECK(refused(tpath("trunc.pem")), "pki: truncated PEM refused");
    CHECK(refused(tpath("goodbad.pem")),
          "pki: good CA followed by a corrupt block refused");
    CHECK(refused(tpath("leaf.pem")), "pki: non-CA (leaf) certificate refused");
    CHECK(refused(tpath("missing.pem")) && refused(NULL),
          "pki: missing / unset CAFile refused");
    CHECK(PINT_verify_certificate(ub) == 0 && PINT_verify_certificate(ua) != 0,
          "pki: refusals left the live store (B) active");

#ifdef ENABLE_CERTCACHE
    {
        PVFS_certificate *pc = NULL;
        PVFS_gid g[1] = { 5001 };
        PINT_certcache_init();
        PINT_X509_to_cert(ua, &pc);
        CHECK(pc && PINT_certcache_insert(pc, 5001, 1, g) == 0 &&
              PINT_certcache_lookup(pc) != NULL,
              "pki: certificate mapping cached (cache hits skip verify)");
        CHECK(PINT_certcache_purge_all() == 1 &&
              PINT_certcache_lookup(pc) == NULL,
              "pki: CA change purges the certificate cache");
        CHECK(PINT_certcache_insert(pc, 5001, 1, g) == 0 &&
              PINT_certcache_lookup(pc) != NULL &&
              PINT_certcache_purge_all() == 1 && PINT_certcache_purge_all() == 0,
              "pki: certificate cache usable after purge (chain heads kept)");
        PINT_cleanup_cert(pc);
        free(pc);
        PINT_certcache_finalize();
    }
#endif
#ifdef ENABLE_CREDCACHE
    {
        PVFS_credential c;
        unsigned char kid_u[16];
        memset(kid_u, 0x5a, sizeof(kid_u));
        cred(&c, 5101, "C:client-u", env(2, kid_u));
        PINT_credcache_insert(&c);
        cred(&c, 5102, "C:client-u", env(3, kid_u));
        PINT_credcache_insert(&c);
        ret = PINT_credcache_purge_all();
        cred(&c, 5101, "C:client-u", envs[2]);
        CHECK(ret >= 2 && PINT_credcache_lookup(&c) == NULL,
              "pki: CA change purges cached credentials");
    }
#endif
    PINT_trust_store_swap(NULL);
    CHECK(PINT_trust_store_get() == NULL && PINT_verify_certificate(ub) != 0,
          "pki: no live store: verification fails closed");

    sk_X509_pop_free(ca, X509_free); sk_X509_pop_free(cb, X509_free);
    sk_X509_pop_free(cab, X509_free); sk_X509_pop_free(cba, X509_free);
    sk_X509_pop_free(ca2, X509_free);
    X509_free(ca_a); X509_free(ca_b); X509_free(ua); X509_free(ub);
    EVP_PKEY_free(kca); EVP_PKEY_free(kcb); EVP_PKEY_free(ku); EVP_PKEY_free(kx);
    {
        const char *names[] = { "a.pem", "b.pem", "ab.pem", "ba.pem", "leaf.pem",
            "empty.pem", "text.pem", "bad64.pem", "trunc.pem", "goodbad.pem" };
        size_t i;
        for (i = 0; i < sizeof(names) / sizeof(names[0]); i++)
            unlink(tpath(names[i]));
        rmdir(tmpdir);
    }
}
#endif /* ENABLE_SECURITY_CERT */

/* RevokedKeyIDsFile: start-up and SIGHUP loading, merge, fail-closed */
static char rfdir[64], rfpath[96];
static void rfwrite(const char *text, size_t len)
{
    FILE *f = fopen(rfpath, "w");
    if (len) fwrite(text, 1, len, f);
    fclose(f);
}
static void revoked_file_checks(void)
{
    PINT_security_reload_stats st;
    PINT_keyring *ring;
    unsigned long gen0;
    char buf[512], hex_b[33];
    int ret, n;

    printf("== RevokedKeyIDsFile\n");
    PINT_sig_kid_to_hex(kid_b, hex_b);
    snprintf(rfdir, sizeof(rfdir), "/tmp/ofs-revfile.%d", (int) getpid());
    mkdir(rfdir, 0700);
    snprintf(rfpath, sizeof(rfpath), "%s/revoked-kids", rfdir);
    test_config.revoked_key_ids = NULL;
    test_config.crypto_profile = NULL;
    test_config.allowed_algorithms = NULL;

    /* parser on its own */
    ring = PINT_keyring_new();
    snprintf(buf, sizeof(buf), "# comment\n\n  %s  # trailing\n%s,%s\n",
             hex_a, hex_b, hex_a);
    ret = PINT_keyring_revoke_text(ring, buf, strlen(buf), &n);
    CHECK(ret == PINT_SIG_OK && n == 3 && PINT_keyring_is_revoked(ring, kid_a)
          && PINT_keyring_is_revoked(ring, kid_b) &&
          !PINT_keyring_is_revoked(ring, kid_s),
          "revoke_text: comments, blank lines, commas, white space");
    PINT_keyring_free(ring);
    ring = PINT_keyring_new();
    CHECK(PINT_keyring_revoke_text(ring, "", 0, &n) == PINT_SIG_OK && n == 0,
          "revoke_text: empty text is 0 kids");
    CHECK(PINT_keyring_revoke_text(ring, "# only\n\n#x\n", 11, &n) ==
          PINT_SIG_OK && n == 0, "revoke_text: comment-only text is 0 kids");
    CHECK(PINT_keyring_revoke_text(ring, "abc\n", 4, &n) == PINT_SIG_EINVAL,
          "revoke_text: short kid refused");
    snprintf(buf, sizeof(buf), "%sff\n", hex_a);
    CHECK(PINT_keyring_revoke_text(ring, buf, strlen(buf), &n) ==
          PINT_SIG_EINVAL, "revoke_text: long kid refused");
    CHECK(PINT_keyring_revoke_text(ring,
          "zz0123456789abcdef0123456789abcd\n", 33, &n) == PINT_SIG_EINVAL,
          "revoke_text: non-hex kid refused");
    snprintf(buf, sizeof(buf), "%s", hex_a);
    buf[32] = '\n'; buf[33] = '\0'; buf[34] = '\n';
    CHECK(PINT_keyring_revoke_text(ring, buf, 35, &n) == PINT_SIG_EINVAL,
          "revoke_text: NUL byte refused");
    unlink(rfpath);
    CHECK(PINT_keyring_revoke_file(ring, rfpath, &n) == PINT_SIG_EIO,
          "revoke_file: missing file is EIO");
    CHECK(PINT_keyring_revoke_file(ring, rfdir, &n) == PINT_SIG_EIO,
          "revoke_file: a directory is EIO");
    PINT_keyring_free(ring);

    /* start-up (policy init) */
    test_config.revoked_key_ids_file = rfpath;
    CHECK(PINT_security_policy_init(&test_config, srv) < 0,
          "start-up with a missing RevokedKeyIDsFile fails");
    rfwrite("not-a-kid\n", 10);
    CHECK(PINT_security_policy_init(&test_config, srv) < 0,
          "start-up with a malformed RevokedKeyIDsFile fails");
    rfwrite("", 0);
    CHECK(PINT_security_policy_init(&test_config, srv) == 0 &&
          PINT_security_policy_add_key("S:server-a", srv) == 0 &&
          PINT_security_policy_add_key("C:client-a", ka) == 0 &&
          !PINT_security_kid_revoked(kid_a),
          "start-up with an empty RevokedKeyIDsFile: 0 revoked kids");
    snprintf(buf, sizeof(buf), "# revoked at start-up\n%s\n", hex_a);
    rfwrite(buf, strlen(buf));
    CHECK(PINT_security_policy_init(&test_config, srv) == 0 &&
          PINT_security_kid_revoked(kid_a),
          "start-up applies RevokedKeyIDsFile");

    /* SIGHUP reloads */
    rfwrite("", 0);
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret == 0 && st.revoked == 0 && !PINT_security_kid_revoked(kid_a),
          "reload F1: empty file, 0 revoked kids");
    rfwrite("# none yet\n\n   \n", 16);
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret == 0 && st.revoked == 0, "reload F2: comment-only file ok");
#ifdef ENABLE_CREDCACHE
    {
        PVFS_credential c;
        cred(&c, 6001, "C:client-a", env(2, kid_a));
        CHECK(PINT_credcache_insert(&c) == 0 && PINT_credcache_lookup(&c),
              "cache a credential signed by A (file test)");
    }
#endif
    snprintf(buf, sizeof(buf), "# compromised laptop\n  %s   # A\n", hex_a);
    rfwrite(buf, strlen(buf));
    purge_calls = 0;
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret == 0 && st.revoked == 1 && st.newly_revoked == 1 &&
          purge_calls == 1 && PINT_security_kid_revoked(kid_a) &&
          !PINT_security_kid_revoked(kid_b),
          "reload F3: kid added to the file is revoked and purged");
#ifdef ENABLE_CREDCACHE
    {
        PVFS_credential c;
        cred(&c, 6001, "C:client-a", envs[2]);
        CHECK(st.purged_entries >= 1 && PINT_credcache_lookup(&c) == NULL,
              "reload F3: cached A credential purged");
    }
#endif
    gen0 = PINT_security_trust_generation();
    unlink(rfpath);
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret < 0 && PINT_security_trust_generation() == gen0 &&
          PINT_security_kid_revoked(kid_a),
          "reload F4: missing file refused, A stays revoked");
    rfwrite("garbage-line\n", 13);
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret < 0 && PINT_security_trust_generation() == gen0 &&
          PINT_security_kid_revoked(kid_a),
          "reload F5: malformed file refused, A stays revoked");
    snprintf(buf, sizeof(buf), "%s\n%s\n", hex_a, "0123456789abcdef");
    rfwrite(buf, strlen(buf));
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret < 0 && PINT_security_kid_revoked(kid_a),
          "reload F6: one bad kid among good ones refuses the whole file");
    chmod(rfpath, 0);
    if (access(rfpath, R_OK) != 0)
    {
        ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                          purge, NULL, &st);
        CHECK(ret < 0 && PINT_security_kid_revoked(kid_a),
              "reload F7: unreadable file refused, A stays revoked");
    }
    else
    {
        CHECK(1, "reload F7: unreadable file (skipped as root)");
    }
    chmod(rfpath, 0600);
    snprintf(buf, sizeof(buf), "%s\n", hex_a);
    rfwrite(buf, strlen(buf));
    test_config.revoked_key_ids = hex_b;
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret == 0 && st.revoked == 2 && PINT_security_kid_revoked(kid_a) &&
          PINT_security_kid_revoked(kid_b),
          "reload F8: file merged with inline RevokedKeyIDs");
    test_config.revoked_key_ids = NULL;
    snprintf(buf, sizeof(buf), "%s,%s\n", hex_a, hex_s);
    rfwrite(buf, strlen(buf));
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret < 0 && !PINT_security_kid_revoked(kid_s) &&
          PINT_security_kid_revoked(kid_b),
          "reload F9: own ServerKey in the file refused");
    rfwrite("", 0);
    ret = PINT_security_policy_reload(&test_config, srv, load_sab, NULL,
                                      purge, NULL, &st);
    CHECK(ret == 0 && st.revoked == 0 && !PINT_security_kid_revoked(kid_a) &&
          !PINT_security_kid_revoked(kid_b),
          "reload F10: emptied file lifts the revocations");
    test_config.revoked_key_ids_file = NULL;
    unlink(rfpath);
    rmdir(rfdir);
}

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

    revoked_file_checks();

#ifdef ENABLE_SECURITY_CERT
    pki_checks();
#endif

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
