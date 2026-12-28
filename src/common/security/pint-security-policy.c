/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Server signature policy and key ring; see pint-security-policy.h.
 */
#include <stdlib.h>
#include <string.h>

#include <openssl/evp.h>

#include "pvfs2-config.h"
#include "pvfs2-types.h"
#include "gossip.h"
#include "server-config.h"
#include "pint-util.h"
#include "gen-locks.h"

#include <time.h>

#include "pint-security-policy.h"

static PINT_keyring *keyring = NULL;
static PINT_sig_policy policy;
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

int PINT_security_kid_revoked(const unsigned char *kid)
{
    return keyring != NULL && PINT_keyring_is_revoked(keyring, kid);
}

const PINT_sig_policy *PINT_security_sig_policy(void)
{
    return &policy;
}

int PINT_security_signing_alg(void)
{
    return signing_alg;
}

static int yes(const char *s)
{
    return s && (strcasecmp(s, "yes") == 0 || strcasecmp(s, "true") == 0 ||
                 strcmp(s, "1") == 0);
}

int PINT_security_policy_init(const struct server_configuration_s *config,
                              EVP_PKEY *signing_key)
{
    char badname[64] = "";
    char kidhex[2 * PINT_SIG_KID_LEN + 1];
    unsigned char kid[PINT_SIG_KID_LEN];
    int preferred = 0, ret;

    PINT_security_policy_finalize();

    PINT_sig_policy_default(&policy);
    policy.legacy_compat = yes(config->legacy_crypto_compat);
    if (config->allowed_algorithms)
    {
        ret = PINT_sig_policy_set_allowed(&policy, config->allowed_algorithms,
                                          badname, sizeof(badname));
        if (ret != PINT_SIG_OK)
        {
            gossip_err("Security: AllowedAlgorithms: unknown algorithm "
                       "'%s'\n", badname);
            return -PVFS_EINVAL;
        }
        if (policy.allowed & PINT_sig_alg_bit(PINT_SIG_ALG_LEGACY_RSA_SHA1))
        {
            /* naming legacy in the list is the same as enabling compat */
            policy.allowed &= ~PINT_sig_alg_bit(PINT_SIG_ALG_LEGACY_RSA_SHA1);
            policy.legacy_compat = 1;
        }
    }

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

    keyring = PINT_keyring_new();
    if (keyring == NULL)
    {
        return -PVFS_ENOMEM;
    }
    if (config->revoked_key_ids &&
        PINT_keyring_revoke_list(keyring, config->revoked_key_ids) !=
        PINT_SIG_OK)
    {
        gossip_err("Security: RevokedKeyIDs: expected comma separated "
                   "%d-digit hex key ids\n", 2 * PINT_SIG_KID_LEN);
        PINT_security_policy_finalize();
        return -PVFS_EINVAL;
    }

    if (signing_key && PINT_sig_key_id(signing_key, kid) == PINT_SIG_OK)
    {
        PINT_sig_kid_to_hex(kid, kidhex);
        if (PINT_keyring_is_revoked(keyring, kid))
        {
            gossip_err("Security: ServerKey (kid %s) is listed in "
                       "RevokedKeyIDs\n", kidhex);
            PINT_security_policy_finalize();
            return -PVFS_EINVAL;
        }
        gossip_debug(GOSSIP_SECURITY_DEBUG, "Security: signing with %s, "
                     "kid %s%s\n", PINT_sig_alg_name(signing_alg), kidhex,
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
    if (keyring)
    {
        PINT_keyring_free(keyring);
        keyring = NULL;
    }
    signing_alg = PINT_SIG_ALG_NONE;
}

int PINT_security_policy_add_key(const char *issuer, EVP_PKEY *key)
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
    int ret = PINT_sig_verify(context, &policy, keyring, issuer, bound_key,
                              segs, nsegs, sig, sig_len, &alg);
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

/*
 * Local variables:
 *  c-indent-level: 4
 *  c-basic-offset: 4
 * End:
 *
 * vim: ts=8 sts=4 sw=4 expandtab
 */
