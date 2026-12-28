/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Crypto-agile signatures for OrangeFS credentials and capabilities.
 *
 * A signature produced here is a small self-describing envelope that is
 * carried, unchanged, in the existing PVFS_signature / sig_size fields, so
 * the wire format of PVFS_credential and PVFS_capability does not change:
 *
 *   offset  size  field
 *   0       3     magic "OFS"
 *   3       1     envelope version (PINT_SIG_ENVELOPE_V1)
 *   4       1     alg_id (enum PINT_sig_alg)
 *   5       1     kid_len (PINT_SIG_KID_LEN in v1)
 *   6       k     kid: first 16 bytes of SHA-256(DER SubjectPublicKeyInfo)
 *   6+k     2     sig_len, big endian
 *   8+k     n     raw signature bytes from the algorithm
 *
 * The bytes signed are a domain-separation label, a context byte
 * (credential / capability / ...), the envelope header (magic through
 * kid) and then the payload fields, so an attacker can neither move a
 * signature between object types nor change alg_id or kid without
 * invalidating it.
 *
 * Envelope overhead is 24 bytes.  With PVFS_SYS_LIMIT_SIGNATURE = 512 this
 * fits Ed25519, ECDSA P-256 / P-384 and RSA-PSS up to 3072-bit keys.  The
 * 16-bit sig_len already accommodates ML-DSA (2420 to 4627 bytes) once the
 * protocol limit is raised (v3).
 *
 * Signatures that do not start with the envelope magic are the pre-agility
 * format (RSA PKCS#1 v1.5 over SHA-1 of the bare payload).  They are only
 * produced or accepted when the policy explicitly enables legacy
 * compatibility.
 *
 * This file depends only on OpenSSL and libc so it can be linked into the
 * server, libpvfs2, pvfs2-gencred and stand-alone tests.
 */
#ifndef PINT_CRYPTO_AGILE_H
#define PINT_CRYPTO_AGILE_H

#include <stddef.h>
#include <stdint.h>
#include <openssl/evp.h>

#define PINT_SIG_MAGIC0             0x4f  /* 'O' */
#define PINT_SIG_MAGIC1             0x46  /* 'F' */
#define PINT_SIG_MAGIC2             0x53  /* 'S' */
#define PINT_SIG_ENVELOPE_V1        1
#define PINT_SIG_KID_LEN            16
#define PINT_SIG_HDR_LEN            (6 + PINT_SIG_KID_LEN)
#define PINT_SIG_OVERHEAD           (PINT_SIG_HDR_LEN + 2)

/* algorithm identifiers carried on the wire; never renumber */
enum PINT_sig_alg
{
    PINT_SIG_ALG_NONE              = 0x00,
    PINT_SIG_ALG_ED25519           = 0x01,
    PINT_SIG_ALG_ECDSA_P256_SHA256 = 0x02,
    PINT_SIG_ALG_ECDSA_P384_SHA384 = 0x03,
    PINT_SIG_ALG_RSA_PSS_SHA256    = 0x04,
    PINT_SIG_ALG_RSA_PSS_SHA384    = 0x05,
    PINT_SIG_ALG_ED448             = 0x06,
    /* post-quantum (FIPS 204); need a signature limit above 512 bytes */
    PINT_SIG_ALG_ML_DSA_44         = 0x10,
    PINT_SIG_ALG_ML_DSA_65         = 0x11,
    PINT_SIG_ALG_ML_DSA_87         = 0x12,
    /* pre-agility format: bare RSA PKCS#1 v1.5 / SHA-1, no envelope */
    PINT_SIG_ALG_LEGACY_RSA_SHA1   = 0x7f
};

/* signature contexts (domain separation) */
enum PINT_sig_context
{
    PINT_SIG_CTX_CREDENTIAL = 1,
    PINT_SIG_CTX_CAPABILITY = 2,
    PINT_SIG_CTX_GENERIC    = 3
};

/* error codes (negative); PINT_sig_strerror() describes them */
enum PINT_sig_error
{
    PINT_SIG_OK            =  0,
    PINT_SIG_EINVAL        = -1,  /* bad argument */
    PINT_SIG_ENOMEM        = -2,
    PINT_SIG_ETOOBIG       = -3,  /* signature does not fit output limit */
    PINT_SIG_EMALFORMED    = -4,  /* envelope header inconsistent */
    PINT_SIG_EUNKNOWNALG   = -5,  /* alg_id not known to this build */
    PINT_SIG_EPOLICY       = -6,  /* algorithm not allowed by policy */
    PINT_SIG_ELEGACY       = -7,  /* legacy signature, compat disabled */
    PINT_SIG_EUNKNOWNKID   = -8,  /* no key with this kid */
    PINT_SIG_EREVOKED      = -9,  /* key id revoked */
    PINT_SIG_EISSUER       = -10, /* key not bound to the claimed issuer */
    PINT_SIG_EKEYTYPE      = -11, /* alg_id does not match the key */
    PINT_SIG_EBADSIG       = -12, /* cryptographic verification failed */
    PINT_SIG_ECRYPTO       = -13  /* OpenSSL failure */
};

/* one piece of the signed payload, hashed in order */
typedef struct
{
    const void *base;
    size_t len;
} PINT_sig_seg;

/* verification / signing policy */
typedef struct
{
    uint32_t allowed;     /* bit mask, PINT_sig_alg_bit() */
    int legacy_compat;    /* accept/produce PINT_SIG_ALG_LEGACY_RSA_SHA1 */
} PINT_sig_policy;

/* parsed envelope (points into the signature buffer) */
typedef struct
{
    int version;
    int alg;
    unsigned char kid[PINT_SIG_KID_LEN];
    const unsigned char *sig;
    uint32_t sig_len;
} PINT_sig_envelope;

struct PINT_keyring;

/* modern defaults: Ed25519, ECDSA P-256/P-384, RSA-PSS SHA-256/384 */
#define PINT_SIG_DEFAULT_ALLOWED_NAMES \
    "ed25519,ecdsa-p256-sha256,ecdsa-p384-sha384,rsa-pss-sha256,rsa-pss-sha384"

uint32_t PINT_sig_alg_bit(int alg);
const char *PINT_sig_alg_name(int alg);
int PINT_sig_alg_from_name(const char *name);
int PINT_sig_alg_supported(int alg);
const char *PINT_sig_strerror(int err);

/* default policy: modern algorithms only, legacy disabled */
void PINT_sig_policy_default(PINT_sig_policy *policy);

/* CryptoProfile presets:
 *   modern  (default) Ed25519, ECDSA P-256/P-384, RSA-PSS SHA-256/384
 *           (RSA >= 2048 bits); no RSA/SHA-1
 *   strict  Ed25519 and ECDSA P-384 only
 *   compat  modern plus LegacyCryptoCompat (rolling upgrades only)
 * returns 1 if name (case-insensitive) is a known profile; NULL or "" is
 * the default profile */
int PINT_sig_profile_valid(const char *name);
/* build a policy from a profile and the explicit overrides, in this order:
 * profile preset; legacy ("yes"/"true"/"1" or anything else for no) if
 * non-NULL replaces the preset's legacy setting; allowed, if non-NULL,
 * replaces the preset's algorithm set (naming legacy-rsa-sha1 in it turns
 * legacy compat on, as AllowedAlgorithms always has).  Returns 0,
 * PINT_SIG_EINVAL for an unknown profile or PINT_SIG_EUNKNOWNALG for an
 * unknown algorithm; the offending name is copied to badname if given. */
int PINT_sig_policy_from_config(PINT_sig_policy *policy, const char *profile,
                                const char *allowed, const char *legacy,
                                char *badname, size_t badname_len);
/* parse a comma/space separated list of algorithm names into policy->allowed;
 * returns 0 or PINT_SIG_EUNKNOWNALG (bad name copied to badname if given) */
int PINT_sig_policy_set_allowed(PINT_sig_policy *policy, const char *list,
                                char *badname, size_t badname_len);
int PINT_sig_policy_allows(const PINT_sig_policy *policy, int alg);

/* algorithm to use for a private key: preferred if compatible, otherwise
 * the default for the key type; returns alg or negative error */
int PINT_sig_alg_for_key(EVP_PKEY *key, int preferred);
/* does key type / size match alg? 1 yes, 0 no */
int PINT_sig_alg_matches_key(int alg, EVP_PKEY *key);

/* key identifier of a public (or private) key */
int PINT_sig_key_id(EVP_PKEY *key, unsigned char kid[PINT_SIG_KID_LEN]);
/* hex form, buf must hold 2*PINT_SIG_KID_LEN+1 */
char *PINT_sig_kid_to_hex(const unsigned char kid[PINT_SIG_KID_LEN],
                          char *buf);
int PINT_sig_kid_from_hex(const char *hex, unsigned char kid[PINT_SIG_KID_LEN]);

/* largest signature PINT_sig_sign can produce for this key/alg */
uint32_t PINT_sig_max_size(EVP_PKEY *key, int alg);

/* sign payload segments; out receives envelope (or bare legacy sig) */
int PINT_sig_sign(int context, int alg, EVP_PKEY *key,
                  const PINT_sig_seg *segs, int nsegs,
                  unsigned char *out, uint32_t out_max, uint32_t *out_len);

/* parse without verifying; PINT_SIG_ELEGACY if not an envelope */
int PINT_sig_parse(const unsigned char *sig, uint32_t sig_len,
                   PINT_sig_envelope *env);

/* verify.
 *   keyring     - kid-indexed trust store (may be NULL)
 *   issuer      - issuer name the key must be bound to.  Required (non-NULL,
 *                 non-empty) when bound_key is NULL: the key ring entry must
 *                 be bound to its alias and carry the role its "S:" / "C:"
 *                 prefix implies (see pint-keyring.h).  An empty string is
 *                 always rejected.
 *   bound_key   - key the signature must come from (cert mode: the key in
 *                 the already-verified certificate); NULL to use keyring
 * returns PINT_SIG_OK on success, negative error otherwise; if alg_out is
 * non-NULL it receives the algorithm that was used */
int PINT_sig_verify(int context, const PINT_sig_policy *policy,
                    struct PINT_keyring *keyring, const char *issuer,
                    EVP_PKEY *bound_key,
                    const PINT_sig_seg *segs, int nsegs,
                    const unsigned char *sig, uint32_t sig_len,
                    int *alg_out);

/*
 * Signed payloads of credentials and capabilities.
 *
 * Envelope (OFS v1) signatures cover a canonical, platform independent
 * encoding of the fields: every integer is fixed width little endian,
 * strings and arrays carry an explicit 4-byte little endian length or
 * count, and the payload starts with a length-prefixed type label:
 *
 *   credential: lp("OFS-CRED-v1") u32 userid  u32 num_groups
 *               num_groups x u32 gid  lp(issuer)  u64 timeout
 *   capability: lp("OFS-CAP-v3")  lp(issuer)  u32 fsid  u64 timeout
 *               u32 op_mask  u32 num_handles  num_handles x 16-byte handle
 *
 *   OrangeFS v3 handles are 128-bit PVFS_OIDs (a uuid_t, an array of 16
 *   bytes with no host byte order), so each handle is covered as its 16
 *   raw bytes, in array order.  The "OFS-CAP-v3" label keeps a v3 payload
 *   from ever being read as a 2.x "OFS-CAP-v1" payload (64-bit handles):
 *   the same signature can never verify under both layouts.
 *
 *   lp(x) = u32 byte length of x, then the bytes of x (no terminator)
 *
 * The issuer is mandatory in the canonical form.  Legacy RSA/SHA-1
 * signatures (LegacyCryptoCompat only) keep the historical layout: the raw
 * host-order fields concatenated without lengths (on v3 the handle part
 * is num_handles x 16 raw OID bytes; 2.x peers cannot talk to v3 servers,
 * so there is no cross-version legacy capability to stay compatible with).
 */
#define PINT_SIG_TBS_CRED_LABEL     "OFS-CRED-v1"
#define PINT_SIG_TBS_CAP_LABEL      "OFS-CAP-v3"
/* bytes per capability handle in the signed payload (sizeof(PVFS_OID)) */
#define PINT_SIG_CAP_HANDLE_SIZE    16
#define PINT_SIG_MAX_PAYLOAD_SEGS   6

typedef struct
{
    uint32_t userid;
    uint32_t num_groups;
    const uint32_t *groups;
    const char *issuer;
    uint64_t timeout;
} PINT_sig_cred_fields;

typedef struct
{
    const char *issuer;
    int32_t fsid;
    uint64_t timeout;
    uint32_t op_mask;
    uint32_t num_handles;
    /* num_handles x PINT_SIG_CAP_HANDLE_SIZE raw handle bytes (an array
     * of PVFS_OID); never reinterpreted as integers */
    const unsigned char *handles;
} PINT_sig_cap_fields;

/* Build the payload segments to sign or verify.
 *   legacy != 0: historical layout for PINT_SIG_ALG_LEGACY_RSA_SHA1; the
 *                segments point into f (and its arrays), which must stay
 *                valid until they are consumed; *canon is set to NULL.
 *   legacy == 0: canonical layout in one buffer returned in *canon, which
 *                the caller must free().
 * Returns the number of segments (<= PINT_SIG_MAX_PAYLOAD_SEGS) or a
 * negative PINT_SIG_* error (PINT_SIG_EISSUER for a missing issuer in the
 * canonical form). */
int PINT_sig_cred_payload(const PINT_sig_cred_fields *f, int legacy,
                          PINT_sig_seg *segs, unsigned char **canon);
int PINT_sig_cap_payload(const PINT_sig_cap_fields *f, int legacy,
                         PINT_sig_seg *segs, unsigned char **canon);
/* Release the canonical buffer returned by the payload builders.  Always
 * use this rather than free(): callers may be built with a different
 * allocator (pint-malloc) than this file. */
void PINT_sig_payload_free(unsigned char *canon);

/* 1 if sig is a pre-envelope (legacy) signature, else 0 */
int PINT_sig_is_legacy(const unsigned char *sig, uint32_t sig_len);

#endif /* PINT_CRYPTO_AGILE_H */
