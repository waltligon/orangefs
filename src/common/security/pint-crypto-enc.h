/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Optional client-side object encryption (format "OFS-ENC-v1").
 *
 * Self-contained: depends only on OpenSSL (1.1.1 or 3.x EVP) and the C
 * standard library, so it builds into libpvfs2 in every security mode and
 * compiles unchanged with MSVC for the Windows client.
 *
 * On-disk layout of an encrypted object (all in the object's own byte
 * stream; the servers only ever see ciphertext):
 *
 *   plaintext is cut into chunks of cs bytes; chunk i is stored at disk
 *   offset i * (cs + 16) as
 *       [ AES-256-GCM ciphertext (<= cs bytes) | 16-byte GCM tag ]
 *   so random access is O(1): chunk = off / cs, disk = chunk * (cs + 16).
 *   cs is chosen so that cs + 16 equals the file's stripe size (or an exact
 *   divisor of it, at most 1 MiB): every encrypted chunk then lies wholly
 *   inside one stripe on one I/O server, with no 16-byte drift across
 *   servers.  The default is 65520 (64 KiB stripe); see
 *   PINT_enc_stripe_to_chunk.  On-disk chunks are capped at 1 MiB by
 *   default (configurable up to 16 MiB), bounding read amplification and
 *   buffer memory; readers accept any cs in 4080 .. 16777200.
 *
 * Per-chunk nonce (12 bytes), deterministic, never stored:
 *   nk    = HKDF-SHA256(ikm = DEK, salt = "OFS-ENC-v1", info = "nonce-key")
 *   nonce = HMAC-SHA256(nk, "OFS-ENC-v1" || object_id[16] || u64le(i))[0..11]
 * Per-chunk AAD:
 *   "OFS-ENC-v1" || object_id[16] || u64le(i) || u64le(plaintext_size)
 *   || u32le(cs) || u8(final)
 * The object id is 16 bytes: on 2.x u32le(fs_id) || u64le(handle) ||
 * u32le(0); on v3 it is the 16-byte metafile OID.  Binding chunks to the
 * object id, index, total size and the final-chunk flag rejects tamper,
 * chunk swap/reorder, truncation, and ciphertext moved to another object.
 *
 * Every write of an object generates a fresh random 32-byte DEK, so the
 * deterministic (object, chunk) nonce is never reused under one key.  The
 * DEK is wrapped (AES-256-GCM, random 12-byte nonce) with a KEK named by
 * kek_id; the wrap AAD covers the object id and every header field.  The
 * header is a short ASCII string kept in the xattr "user.ofs.enc.hdr":
 *
 *   OFSENC1;alg=A256GCM;cs=<cs>;ps=<size>;kek=<kek_id>;wrap=A256GCM;
 *   wn=<b64 wrap nonce>;wd=<b64 wrapped DEK + tag>
 *
 * It never holds a plaintext key.  v1 objects are written whole
 * (encrypt-on-write); a rewrite re-encrypts under a new DEK.
 */
#ifndef PINT_CRYPTO_ENC_H
#define PINT_CRYPTO_ENC_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define OFS_ENC_FORMAT          "OFS-ENC-v1"
#define OFS_ENC_XATTR_NAME      "user.ofs.enc.hdr"
#define OFS_ENC_TAG_LEN         16u
/* on-disk chunk = plaintext chunk + tag.  Chunk selection caps it at a
   configurable max_on_disk_chunk (default 1 MiB, never above 16 MiB);
   readers accept any cs in [4080, 16777200] from the header. */
#define OFS_ENC_MIN_ON_DISK_CHUNK       4096u
#define OFS_ENC_DEFAULT_MAX_ON_DISK_CHUNK 1048576u
#define OFS_ENC_HARD_MAX_ON_DISK_CHUNK  16777216u
#define OFS_ENC_MIN_CHUNK_SIZE  (OFS_ENC_MIN_ON_DISK_CHUNK - OFS_ENC_TAG_LEN)
#define OFS_ENC_MAX_CHUNK_SIZE  (OFS_ENC_HARD_MAX_ON_DISK_CHUNK - OFS_ENC_TAG_LEN)
/* OrangeFS default strip size and the matching plaintext chunk */
#define OFS_ENC_DEFAULT_STRIPE_SIZE 65536u
#define OFS_ENC_DEFAULT_CHUNK_SIZE  (OFS_ENC_DEFAULT_STRIPE_SIZE - OFS_ENC_TAG_LEN)
#define PINT_ENC_DEFAULT_CHUNK_SIZE OFS_ENC_DEFAULT_CHUNK_SIZE
#define OFS_ENC_NONCE_LEN       12u
#define OFS_ENC_DEK_LEN         32u
#define OFS_ENC_KEK_LEN         32u
#define OFS_ENC_OID_LEN         16u
#define OFS_ENC_KEK_ID_MAX      64u
#define OFS_ENC_WRAPPED_LEN     (OFS_ENC_DEK_LEN + OFS_ENC_TAG_LEN)
/* KS1 service wrap: 12-byte nonce || 32-byte ciphertext || 16-byte tag */
#define OFS_ENC_KS_WRAPPED_LEN  (16u + OFS_ENC_NONCE_LEN + OFS_ENC_DEK_LEN + OFS_ENC_TAG_LEN)
#define OFS_ENC_WRAP_LOCAL      0
#define OFS_ENC_WRAP_KS1        1
/* largest encoded header (well under the 8192-byte xattr limit) */
#define OFS_ENC_HDR_MAX         512u

/* error codes (negative) */
#define OFS_ENC_OK              0
#define OFS_ENC_ERR_ARG        -1   /* bad argument */
#define OFS_ENC_ERR_CRYPTO     -2   /* OpenSSL failure */
#define OFS_ENC_ERR_AUTH       -3   /* authentication failed (tamper, swap,
                                       wrong object, truncation) */
#define OFS_ENC_ERR_KEK        -4   /* DEK unwrap failed: wrong KEK or
                                       header tampered */
#define OFS_ENC_ERR_FORMAT     -5   /* malformed header */
#define OFS_ENC_ERR_RANGE      -6   /* offset/length out of range */
#define OFS_ENC_ERR_IO         -7   /* key file I/O */
#define OFS_ENC_ERR_NOMEM      -8

typedef struct PINT_enc_header_s
{
    uint64_t plaintext_size;
    uint32_t chunk_size;                    /* plaintext chunk (cs) */
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    unsigned char wrap_nonce[OFS_ENC_NONCE_LEN];
    unsigned char wrapped_dek[OFS_ENC_WRAPPED_LEN];
    /* 0 = local KEK (wrap=A256GCM); 1 = key-service wrap (wrap=KS1).
       Existing local-KEK headers decode with wrap_kind 0. */
    int wrap_kind;
    uint32_t kek_version;
    unsigned char ks_wrapped[OFS_ENC_KS_WRAPPED_LEN];
} PINT_enc_header;

/* per-object key state; wipe with PINT_enc_ctx_cleanse */
typedef struct PINT_enc_ctx_s
{
    unsigned char dek[OFS_ENC_DEK_LEN];
    unsigned char nonce_key[32];
    unsigned char oid[OFS_ENC_OID_LEN];
    uint64_t plaintext_size;
    uint32_t chunk_size;
    int ready;
} PINT_enc_ctx;

const char *PINT_enc_strerror(int err);

/* 16-byte object id for a 2.x object: u32le fsid | u64le handle | 0 */
void PINT_enc_oid_from_handle(uint32_t fs_id, uint64_t handle,
                              unsigned char oid[OFS_ENC_OID_LEN]);

/* KEK file: exactly 32 raw bytes, or 64 hex digits (whitespace ok) */
int PINT_enc_kek_load(const char *path, unsigned char kek[OFS_ENC_KEK_LEN]);
/* default key id: "k-" + hex of SHA-256("OFS-ENC-KEK-ID" || kek)[0..7] */
void PINT_enc_kek_default_id(const unsigned char kek[OFS_ENC_KEK_LEN],
                             char out[OFS_ENC_KEK_ID_MAX + 1]);
int PINT_enc_kek_id_valid(const char *kek_id);

/* chunk size (cs) selection */
int PINT_enc_chunk_size_valid(uint32_t cs);
/*
 * Plaintext chunk for a stripe size, with on-disk chunks capped at
 * max_on_disk (0 = 1 MiB default; clamped to [4 KiB, 16 MiB]):
 * on-disk chunk (cs + 16) = stripe when 4 KiB <= stripe <= max; a larger
 * stripe is cut into equal sub-chunks that divide it exactly (max when the
 * stripe is a multiple of max, else the largest exact divisor <= max and
 * >= 4 KiB); a stripe below 4 KiB, or with no such divisor, falls back to
 * the 64 KiB default.  With the 1 MiB default: 64 KiB -> 65520,
 * 256 KiB -> 262128, 1 MiB / 4 MiB / 64 MiB -> 1048560.
 */
uint32_t PINT_enc_stripe_to_chunk(uint64_t stripe_size,
                                  uint64_t max_on_disk);
/* parse "strip_size:<N>" out of a user.pvfs2.dist_params value
   (comma/semicolon separated name:value pairs); 0 if found, -1 if not */
int PINT_enc_stripe_from_dist_params(const char *params, size_t len,
                                     uint64_t *stripe_size);

/* sizes and range math for chunk size cs */
uint64_t PINT_enc_chunk_count(uint64_t plaintext_size, uint32_t cs);
uint64_t PINT_enc_disk_size(uint64_t plaintext_size, uint32_t cs);
/* plaintext length of chunk idx */
uint32_t PINT_enc_chunk_plain_len(uint64_t plaintext_size, uint32_t cs,
                                  uint64_t idx);
/* chunks covering plaintext [off, off+len) and their disk extent */
int PINT_enc_range(uint64_t plaintext_size, uint32_t cs, uint64_t off,
                   uint64_t len, uint64_t *first_chunk, uint64_t *nchunks,
                   uint64_t *disk_off, uint64_t *disk_len);

/* writer: new random DEK for an object of plaintext_size bytes in chunks
   of cs bytes, wrapped under kek/kek_id into hdr */
int PINT_enc_ctx_create(PINT_enc_ctx *ctx,
                        const unsigned char oid[OFS_ENC_OID_LEN],
                        uint64_t plaintext_size, uint32_t cs,
                        const unsigned char kek[OFS_ENC_KEK_LEN],
                        const char *kek_id, PINT_enc_header *hdr);
/* reader: unwrap the DEK from hdr for object oid */
int PINT_enc_ctx_open(PINT_enc_ctx *ctx,
                      const unsigned char oid[OFS_ENC_OID_LEN],
                      const unsigned char kek[OFS_ENC_KEK_LEN],
                      const PINT_enc_header *hdr);
void PINT_enc_ctx_cleanse(PINT_enc_ctx *ctx);
/* Install a DEK obtained from the key service (or any external unwrap).
   The DEK is copied; the caller should cleanse its own buffer. */
int PINT_enc_ctx_install_dek(PINT_enc_ctx *ctx,
                             const unsigned char oid[OFS_ENC_OID_LEN],
                             uint64_t plaintext_size, uint32_t cs,
                             const unsigned char dek[OFS_ENC_DEK_LEN]);

/* out must hold chunk plain length + OFS_ENC_TAG_LEN bytes */
int PINT_enc_encrypt_chunk(const PINT_enc_ctx *ctx, uint64_t idx,
                           const unsigned char *in, uint32_t in_len,
                           unsigned char *out);
/* in is [ciphertext | tag]; out receives in_len - 16 plaintext bytes */
int PINT_enc_decrypt_chunk(const PINT_enc_ctx *ctx, uint64_t idx,
                           const unsigned char *in, uint32_t in_len,
                           unsigned char *out);

/* header <-> xattr value (NUL-terminated ASCII, no key material) */
int PINT_enc_header_encode(const PINT_enc_header *hdr, char *buf,
                           size_t buf_len, size_t *out_len);
int PINT_enc_header_decode(const char *buf, size_t len,
                           PINT_enc_header *hdr);


/*
 * Directory encryption policy (xattr "user.ofs.enc.policy").
 *
 *   OFSENCPOL1;v=1;alg=A256GCM;cs=<cs>;kek=<kek_id>
 *
 * cs is normally derived from the directory's stripe size (cs + 16 =
 * stripe, see PINT_enc_stripe_to_chunk); files written under the policy
 * use that chunk size.
 *
 * A directory carrying a policy asks policy-aware clients to encrypt every
 * file written into it with the named KEK.  When EncBoundaryEnforce is on,
 * the server copies the parent policy onto every new directory.  The
 * opt-out marker OFSENCPOL1;v=1;alg=NONE nests a plaintext directory
 * inside an encrypted one.
 * The policy names a key; it never holds one.  A client that finds a
 * policy but does not hold the named KEK must fail closed (write nothing)
 * rather than fall back to plaintext.
 */
#define OFS_ENC_POLICY_XATTR    "user.ofs.enc.policy"
#define OFS_ENC_POLICY_MAX      160u

typedef struct PINT_enc_policy_s
{
    uint32_t version;                       /* 1 */
    uint32_t chunk_size;                    /* plaintext chunk (cs) */
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
} PINT_enc_policy;

/* fill a v1 policy for kek_id with chunk size cs */
int PINT_enc_policy_init(PINT_enc_policy *pol, const char *kek_id,
                         uint32_t cs);
int PINT_enc_policy_valid(const PINT_enc_policy *pol);
int PINT_enc_policy_encode(const PINT_enc_policy *pol, char *buf,
                           size_t buf_len, size_t *out_len);
/* canonical encoding only; a trailing NUL is tolerated */
int PINT_enc_policy_decode(const char *buf, size_t len,
                           PINT_enc_policy *pol);

/*
 * KEK ring file: one "<kek_id> <64 hex digits>" per line; blank lines and
 * lines starting with '#' are ignored.  Looks up kek_id; returns
 * OFS_ENC_OK, OFS_ENC_ERR_KEK when the ring has no such id, or
 * OFS_ENC_ERR_IO for an unreadable or malformed ring.
 */
int PINT_enc_kek_ring_lookup(const char *path, const char *kek_id,
                             unsigned char kek[OFS_ENC_KEK_LEN]);

#ifdef __cplusplus
}
#endif

#endif /* PINT_CRYPTO_ENC_H */
