/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Server signature policy and key ring; see pint-security-policy.h.
 */
#include <stdlib.h>
#include <string.h>
#include <errno.h>

#include <openssl/evp.h>

#include "pvfs2-config.h"
#include "pvfs2-types.h"
#include "gossip.h"
#include "server-config.h"
#include "pint-util.h"
#include "gen-locks.h"

#include <time.h>

#include "pint-security-policy.h"

/* keyring and policy are replaced as a pair under trust_mutex on reload;
 * readers take a ring reference / policy copy under the same mutex */
static gen_mutex_t trust_mutex = GEN_MUTEX_INITIALIZER;
static PINT_keyring *keyring = NULL;
static PINT_sig_policy policy;
static unsigned long trust_generation = 0;
static int signing_alg = PINT_SIG_ALG_NONE;

/* security error log rate limiting (per one-minute window, so later
 * revocation or policy rejections are never silenced for good) */
static gen_mutex_t log_mutex = GEN_MUTEX_INITIALIZER;
static time_t log_window_start = 0;
static int log_window_count = 0;
static int log_suppressed = 0;

int PINT_security_log_ratelimit(void)
{
    time_t now = time(NULL);
    int ok, suppressed = 0;

    gen_mutex_lock(&log_mutex);
    if (now - log_window_start >= 60 || now < log_window_start)
    {
        suppressed = log_suppressed;
        log_window_start = now;
        log_window_count = 0;
        log_suppressed = 0;
    }
    ok = (log_window_count < PINT_SECURITY_LOG_PER_MINUTE);
    if (ok)
    {
        log_window_count++;
    }
    else
    {
        log_suppressed++;
    }
    gen_mutex_unlock(&log_mutex);

    if (suppressed > 0)
    {
        gossip_err("Security: %d similar security messages suppressed in "
                   "the last minute\n", suppressed);
    }
    return ok;
}

PINT_keyring *PINT_security_keyring(void)
{
    return keyring;
}

PINT_keyring *PINT_security_keyring_get(void)
{
    PINT_keyring *ring;
    gen_mutex_lock(&trust_mutex);
    ring = PINT_keyring_ref(keyring);
    gen_mutex_unlock(&trust_mutex);
    return ring;
}

void PINT_security_keyring_put(PINT_keyring *ring)
{
    PINT_keyring_free(ring);
}

void PINT_security_sig_policy_copy(PINT_sig_policy *out)
{
    gen_mutex_lock(&trust_mutex);
    *out = policy;
    gen_mutex_unlock(&trust_mutex);
}

unsigned long PINT_security_trust_generation(void)
{
    unsigned long g;
    gen_mutex_lock(&trust_mutex);
    g = trust_generation;
    gen_mutex_unlock(&trust_mutex);
    return g;
}

int PINT_security_kid_revoked(const unsigned char *kid)
{
    PINT_keyring *ring = PINT_security_keyring_get();
    int r = ring != NULL && PINT_keyring_is_revoked(ring, kid);
    PINT_security_keyring_put(ring);
    return r;
}

const PINT_sig_policy *PINT_security_sig_policy(void)
{
    return &policy;
}

int PINT_security_signing_alg(void)
{
    return signing_alg;
}

/* CryptoProfile preset plus the AllowedAlgorithms / LegacyCryptoCompat
 * overrides */
static int build_policy(const struct server_configuration_s *config,
                        PINT_sig_policy *out)
{
    char badname[64] = "";
    int ret = PINT_sig_policy_from_config(out, config->crypto_profile,
                                          config->allowed_algorithms,
                                          config->legacy_crypto_compat,
                                          badname, sizeof(badname));
    if (ret == PINT_SIG_EINVAL)
    {
        gossip_err("Security: CryptoProfile: unknown profile '%s' (use "
                   "modern, strict or compat)\n", badname);
        return -PVFS_EINVAL;
    }
    if (ret != PINT_SIG_OK)
    {
        gossip_err("Security: AllowedAlgorithms: unknown algorithm "
                   "'%s'\n", badname);
        return -PVFS_EINVAL;
    }
    if (out->legacy_compat && config->crypto_profile &&
        strcasecmp(config->crypto_profile, "strict") == 0)
    {
        gossip_err("Security: CryptoProfile strict with LegacyCryptoCompat "
                   "or legacy-rsa-sha1 in AllowedAlgorithms: the explicit "
                   "setting wins\n");
    }
    return 0;
}

static const char *profile_name(const struct server_configuration_s *config)
{
    return config->crypto_profile ? config->crypto_profile : "modern";
}

/* new ring with config's revocations; rejects a revoked own key */
static int new_ring(const struct server_configuration_s *config,
                    EVP_PKEY *signing_key, PINT_keyring **out)
{
    char kidhex[2 * PINT_SIG_KID_LEN + 1];
    unsigned char kid[PINT_SIG_KID_LEN];
    PINT_keyring *ring = PINT_keyring_new();

    *out = NULL;
    if (ring == NULL)
    {
        return -PVFS_ENOMEM;
    }
    if (config->revoked_key_ids &&
        PINT_keyring_revoke_list(ring, config->revoked_key_ids) !=
        PINT_SIG_OK)
    {
        gossip_err("Security: RevokedKeyIDs: expected comma separated "
                   "%d-digit hex key ids\n", 2 * PINT_SIG_KID_LEN);
        PINT_keyring_free(ring);
        return -PVFS_EINVAL;
    }
    if (config->revoked_key_ids_file)
    {
        const char *path = config->revoked_key_ids_file;
        int nfile = 0, fret;

        errno = 0;
        fret = PINT_keyring_revoke_file(ring, path, &nfile);
        if (fret == PINT_SIG_EIO)
        {
            gossip_err("Security: RevokedKeyIDsFile %s: cannot read: %s\n",
                       path, strerror(errno ? errno : EIO));
        }
        else if (fret != PINT_SIG_OK)
        {
            gossip_err("Security: RevokedKeyIDsFile %s: %s; expected "
                       "%d-digit hex key ids separated by commas, white "
                       "space or new lines ('#' comments)\n", path,
                       fret == PINT_SIG_ETOOBIG ? "file too large" :
                       "malformed key id", 2 * PINT_SIG_KID_LEN);
        }
        if (fret != PINT_SIG_OK)
        {
            PINT_keyring_free(ring);
            return -PVFS_EINVAL;
        }
        gossip_err("Security: RevokedKeyIDsFile %s: %d revoked key id%s\n",
                   path, nfile, nfile == 1 ? "" : "s");
    }
    if (signing_key && PINT_sig_key_id(signing_key, kid) == PINT_SIG_OK &&
        PINT_keyring_is_revoked(ring, kid))
    {
        gossip_err("Security: ServerKey (kid %s) is listed in "
                   "RevokedKeyIDs or RevokedKeyIDsFile\n",
                   PINT_sig_kid_to_hex(kid, kidhex));
        PINT_keyring_free(ring);
        return -PVFS_EINVAL;
    }
    *out = ring;
    return 0;
}

int PINT_security_policy_init(const struct server_configuration_s *config,
                              EVP_PKEY *signing_key)
{
    char kidhex[2 * PINT_SIG_KID_LEN + 1];
    unsigned char kid[PINT_SIG_KID_LEN];
    PINT_sig_policy newpol;
    PINT_keyring *ring = NULL;
    int preferred = 0, ret;

    PINT_security_policy_finalize();

    ret = build_policy(config, &newpol);
    if (ret < 0)
    {
        return ret;
    }
    gen_mutex_lock(&trust_mutex);
    policy = newpol;
    gen_mutex_unlock(&trust_mutex);

    if (config->signing_algorithm &&
        strcasecmp(config->signing_algorithm, "auto") != 0)
    {
        preferred = PINT_sig_alg_from_name(config->signing_algorithm);
        if (preferred < 0)
        {
            gossip_err("Security: SigningAlgorithm: unknown algorithm "
                       "'%s'\n", config->signing_algorithm);
            return -PVFS_EINVAL;
        }
    }

    if (signing_key)
    {
        signing_alg = PINT_sig_alg_for_key(signing_key, preferred);
        if (signing_alg < 0)
        {
            gossip_err("Security: ServerKey cannot be used for %s: %s "
                       "(modern signing needs Ed25519, ECDSA P-256/P-384 or "
                       "RSA >= 2048 bits)\n",
                       preferred ? PINT_sig_alg_name(preferred) :
                                   "any modern algorithm",
                       PINT_sig_strerror(signing_alg));
            return -PVFS_EINVAL;
        }
        if (!PINT_sig_policy_allows(&policy, signing_alg))
        {
            gossip_err("Security: SigningAlgorithm %s is not allowed by "
                       "policy%s\n", PINT_sig_alg_name(signing_alg),
                       signing_alg == PINT_SIG_ALG_LEGACY_RSA_SHA1 ?
                       " (set LegacyCryptoCompat yes)" :
                       " (add it to AllowedAlgorithms)");
            return -PVFS_EINVAL;
        }
        if (PINT_sig_max_size(signing_key, signing_alg) >
            PVFS_SYS_LIMIT_SIGNATURE)
        {
            gossip_err("Security: %s signatures with this ServerKey exceed "
                       "the %d byte protocol limit; use RSA <= 3072 bits, "
                       "ECDSA or Ed25519\n", PINT_sig_alg_name(signing_alg),
                       PVFS_SYS_LIMIT_SIGNATURE);
            return -PVFS_EINVAL;
        }
    }

    ret = new_ring(config, signing_key, &ring);
    if (ret < 0)
    {
        signing_alg = PINT_SIG_ALG_NONE;
        return ret;
    }
    gen_mutex_lock(&trust_mutex);
    keyring = ring;
    gen_mutex_unlock(&trust_mutex);

    if (signing_key && PINT_sig_key_id(signing_key, kid) == PINT_SIG_OK)
    {
        PINT_sig_kid_to_hex(kid, kidhex);
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Security: signing with %s, "
                     "kid %s, CryptoProfile %s%s\n",
                     PINT_sig_alg_name(signing_alg), kidhex,
                     profile_name(config),
                     policy.legacy_compat ? " (legacy compat enabled)" : "");
    }
    if (policy.legacy_compat)
    {
        gossip_err("Security: LegacyCryptoCompat is enabled; RSA/SHA-1 "
                   "signatures will be accepted. Disable it once all clients "
                   "and servers are upgraded.\n");
    }
    return 0;
}

void PINT_security_policy_finalize(void)
{
    PINT_keyring *old;
    gen_mutex_lock(&trust_mutex);
    old = keyring;
    keyring = NULL;
    gen_mutex_unlock(&trust_mutex);
    PINT_keyring_free(old);
    signing_alg = PINT_SIG_ALG_NONE;
}

int PINT_security_policy_add_key(const char *issuer, EVP_PKEY *key)
{
    PINT_keyring *ring = PINT_security_keyring_get();
    int ret = PINT_security_ring_add_key(ring, issuer, key);
    PINT_security_keyring_put(ring);
    return ret;
}

int PINT_security_ring_add_key(PINT_keyring *keyring, const char *issuer,
                               EVP_PKEY *key)
{
    char kidhex[2 * PINT_SIG_KID_LEN + 1];
    unsigned char kid[PINT_SIG_KID_LEN];
    int ret;

    if (keyring == NULL)
    {
        return -PVFS_EINVAL;
    }
    ret = PINT_keyring_add(keyring, issuer, key);
    if (ret != PINT_SIG_OK)
    {
        gossip_err("Security: cannot add key for %s: %s\n", issuer,
                   PINT_sig_strerror(ret));
        return -PVFS_EINVAL;
    }
    if (PINT_sig_key_id(key, kid) == PINT_SIG_OK)
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Security: trust %s kid %s%s\n",
                     issuer, PINT_sig_kid_to_hex(kid, kidhex),
                     PINT_keyring_is_revoked(keyring, kid) ?
                     " (revoked)" : "");
    }
    return 0;
}

int PINT_security_sign_segs(int context, EVP_PKEY *key,
                            const PINT_sig_seg *segs, int nsegs,
                            unsigned char *out, uint32_t out_max,
                            uint32_t *out_len, const char *what)
{
    int ret = PINT_sig_sign(context, signing_alg, key, segs, nsegs,
                            out, out_max, out_len);
    if (ret != PINT_SIG_OK)
    {
        gossip_err("%s: signing with %s failed: %s\n", what,
                   PINT_sig_alg_name(signing_alg), PINT_sig_strerror(ret));
        return -PVFS_ESECURITY;
    }
    return 0;
}

int PINT_security_verify_segs(int context, const char *issuer,
                              EVP_PKEY *bound_key,
                              const PINT_sig_seg *segs, int nsegs,
                              const unsigned char *sig, uint32_t sig_len,
                              const char *what)
{
    int alg = PINT_SIG_ALG_NONE;
    PINT_sig_policy pol;
    PINT_keyring *ring;
    int ret;

    /* hold the ring for the whole verification so a concurrent reload
     * cannot free a key out from under it */
    gen_mutex_lock(&trust_mutex);
    pol = policy;
    ring = PINT_keyring_ref(keyring);
    gen_mutex_unlock(&trust_mutex);
    ret = PINT_sig_verify(context, &pol, ring, issuer, bound_key,
                          segs, nsegs, sig, sig_len, &alg);
    PINT_keyring_free(ring);
    if (ret != PINT_SIG_OK)
    {
        gossip_debug(GOSSIP_SECURITY_DEBUG, "%s from %s rejected (%s): %s\n",
                     what, issuer ? issuer : "(unknown)",
                     PINT_sig_alg_name(alg), PINT_sig_strerror(ret));
        /* policy failures are configuration problems worth surfacing */
        if ((ret == PINT_SIG_ELEGACY || ret == PINT_SIG_EPOLICY ||
             ret == PINT_SIG_EREVOKED) &&
            PINT_security_log_ratelimit())
        {
            gossip_err("Security: %s from %s rejected: %s\n", what,
                       issuer ? issuer : "(unknown)", PINT_sig_strerror(ret));
        }
        return 0;
    }
    return 1;
}

/* ---- live reload ---- */

typedef struct
{
    PINT_keyring *other;   /* the ring not being walked */
    unsigned char (*kids)[PINT_SIG_KID_LEN];
    int n, alloc;
    int newly_revoked, removed, revoked;
    int failed;
} reload_walk;

static int walk_add(reload_walk *w, const unsigned char *kid)
{
    int i;
    for (i = 0; i < w->n; i++)
    {
        if (memcmp(w->kids[i], kid, PINT_SIG_KID_LEN) == 0)
        {
            return 0;
        }
    }
    if (w->n == w->alloc)
    {
        int na = w->alloc ? 2 * w->alloc : 16;
        void *nk = realloc(w->kids, (size_t) na * PINT_SIG_KID_LEN);
        if (nk == NULL)
        {
            w->failed = 1;
            return 0;
        }
        w->kids = nk;
        w->alloc = na;
    }
    memcpy(w->kids[w->n++], kid, PINT_SIG_KID_LEN);
    return 0;
}

/* walking the old ring: a key that is revoked or gone in the new ring */
static int walk_old(const unsigned char *kid, int has_key, int revoked,
                    void *arg)
{
    reload_walk *w = arg;
    if (has_key && !revoked &&
        (PINT_keyring_is_revoked(w->other, kid) ||
         PINT_keyring_roles(w->other, kid) == 0))
    {
        if (!PINT_keyring_is_revoked(w->other, kid))
        {
            w->removed++;
        }
        walk_add(w, kid);
    }
    return 0;
}

/* walking the new ring: kids revoked now but not before */
static int walk_new(const unsigned char *kid, int has_key, int revoked,
                    void *arg)
{
    reload_walk *w = arg;
    if (revoked)
    {
        w->revoked++;
        if (!PINT_keyring_is_revoked(w->other, kid))
        {
            w->newly_revoked++;
            walk_add(w, kid);
        }
    }
    return 0;
}

int PINT_security_policy_reload(const struct server_configuration_s *config,
                                EVP_PKEY *signing_key,
                                PINT_security_trust_loader_fn load,
                                void *load_arg,
                                PINT_security_purge_fn purge, void *purge_arg,
                                PINT_security_reload_stats *stats)
{
    PINT_security_reload_stats st;
    PINT_sig_policy newpol;
    PINT_keyring *ring = NULL, *old;
    reload_walk w;
    int ret, i;

    memset(&st, 0, sizeof(st));
    memset(&w, 0, sizeof(w));
    if (stats)
    {
        *stats = st;
    }
    if (config == NULL)
    {
        return -PVFS_EINVAL;
    }
    old = PINT_security_keyring_get();
    if (old == NULL)
    {
        gossip_err("Security: reload: security is not initialized\n");
        return -PVFS_EINVAL;
    }

    ret = build_policy(config, &newpol);
    if (ret < 0)
    {
        goto fail;
    }
    if (signing_key && signing_alg != PINT_SIG_ALG_NONE &&
        !PINT_sig_policy_allows(&newpol, signing_alg))
    {
        gossip_err("Security: reload: CryptoProfile %s / AllowedAlgorithms "
                   "would reject this server's own %s signatures (changing "
                   "ServerKey or SigningAlgorithm needs a restart)\n",
                   profile_name(config), PINT_sig_alg_name(signing_alg));
        ret = -PVFS_EINVAL;
        goto fail;
    }
    ret = new_ring(config, signing_key, &ring);
    if (ret < 0)
    {
        goto fail;
    }
    if (load)
    {
        ret = load(ring, load_arg);
        if (ret < 0)
        {
            goto fail;
        }
    }
    st.keys = PINT_keyring_count(ring);

    /* everything checked: swap */
    gen_mutex_lock(&trust_mutex);
    PINT_keyring_free(keyring);       /* the global reference to old */
    keyring = PINT_keyring_ref(ring); /* the global reference to new */
    policy = newpol;
    trust_generation++;
    gen_mutex_unlock(&trust_mutex);

    /* which cached entries must go */
    w.other = ring;
    PINT_keyring_foreach(old, walk_old, &w);
    w.other = old;
    PINT_keyring_foreach(ring, walk_new, &w);
    st.revoked = w.revoked;
    st.newly_revoked = w.newly_revoked;
    st.removed = w.removed;
    for (i = 0; i < w.n; i++)
    {
        st.purged_kids++;
        if (purge)
        {
            int n = purge(w.kids[i], purge_arg);
            if (n > 0)
            {
                st.purged_entries += n;
            }
        }
    }
    if (w.failed)
    {
        /* out of memory while listing kids: the cache hit path still
         * re-checks revocation, so revoked kids are rejected anyway */
        gossip_err("Security: reload: could not list every kid to purge "
                   "from the security caches\n");
    }
    free(w.kids);
    PINT_keyring_free(ring);   /* our local reference */
    PINT_security_keyring_put(old);
    if (stats)
    {
        *stats = st;
    }
    return 0;

fail:
    PINT_keyring_free(ring);
    PINT_security_keyring_put(old);
    return ret < 0 ? ret : -PVFS_EINVAL;
}

/*
 * Local variables:
 *  c-indent-level: 4
 *  c-basic-offset: 4
 * End:
 *
 * vim: ts=8 sts=4 sw=4 expandtab
 */
