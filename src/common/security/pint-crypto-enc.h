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
 *   plaintext is cut into OFS_ENC_CHUNK_SIZE (64 KiB) chunks; chunk i is
 *   stored at disk offset i * OFS_ENC_DISK_CHUNK as
 *       [ AES-256-GCM ciphertext (<= 64 KiB) | 16-byte GCM tag ]
 *   so random access is O(1): chunk = off / 65536, disk = chunk * 65552.
 *
 * Per-chunk nonce (12 bytes), deterministic, never stored:
 *   nk    = HKDF-SHA256(ikm = DEK, salt = "OFS-ENC-v1", info = "nonce-key")
 *   nonce = HMAC-SHA256(nk, "OFS-ENC-v1" || object_id[16] || u64le(i))[0..11]
 * Per-chunk AAD:
 *   "OFS-ENC-v1" || object_id[16] || u64le(i) || u64le(plaintext_size)
 *   || u8(final)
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
 *   OFSENC1;alg=A256GCM;cs=65536;ps=<size>;kek=<kek_id>;wrap=A256GCM;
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
#define OFS_ENC_CHUNK_SIZE      65536u
#define OFS_ENC_TAG_LEN         16u
#define OFS_ENC_DISK_CHUNK      (OFS_ENC_CHUNK_SIZE + OFS_ENC_TAG_LEN)
#define OFS_ENC_NONCE_LEN       12u
#define OFS_ENC_DEK_LEN         32u
#define OFS_ENC_KEK_LEN         32u
#define OFS_ENC_OID_LEN         16u
#define OFS_ENC_KEK_ID_MAX      64u
#define OFS_ENC_WRAPPED_LEN     (OFS_ENC_DEK_LEN + OFS_ENC_TAG_LEN)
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
    uint32_t chunk_size;                    /* always 65536 in v1 */
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    unsigned char wrap_nonce[OFS_ENC_NONCE_LEN];
    unsigned char wrapped_dek[OFS_ENC_WRAPPED_LEN];
} PINT_enc_header;

/* per-object key state; wipe with PINT_enc_ctx_cleanse */
typedef struct PINT_enc_ctx_s
{
    unsigned char dek[OFS_ENC_DEK_LEN];
    unsigned char nonce_key[32];
    unsigned char oid[OFS_ENC_OID_LEN];
    uint64_t plaintext_size;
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

/* sizes and range math */
uint64_t PINT_enc_chunk_count(uint64_t plaintext_size);
uint64_t PINT_enc_disk_size(uint64_t plaintext_size);
/* plaintext length of chunk idx */
uint32_t PINT_enc_chunk_plain_len(uint64_t plaintext_size, uint64_t idx);
/* chunks covering plaintext [off, off+len) and their disk extent */
int PINT_enc_range(uint64_t plaintext_size, uint64_t off, uint64_t len,
                   uint64_t *first_chunk, uint64_t *nchunks,
                   uint64_t *disk_off, uint64_t *disk_len);

/* writer: new random DEK for an object of plaintext_size bytes, wrapped
   under kek/kek_id into hdr */
int PINT_enc_ctx_create(PINT_enc_ctx *ctx,
                        const unsigned char oid[OFS_ENC_OID_LEN],
                        uint64_t plaintext_size,
                        const unsigned char kek[OFS_ENC_KEK_LEN],
                        const char *kek_id, PINT_enc_header *hdr);
/* reader: unwrap the DEK from hdr for object oid */
int PINT_enc_ctx_open(PINT_enc_ctx *ctx,
                      const unsigned char oid[OFS_ENC_OID_LEN],
                      const unsigned char kek[OFS_ENC_KEK_LEN],
                      const PINT_enc_header *hdr);
void PINT_enc_ctx_cleanse(PINT_enc_ctx *ctx);

/* out must hold PINT_enc_chunk_plain_len + OFS_ENC_TAG_LEN bytes */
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
 *   OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=<kek_id>
 *
 * A directory carrying a policy asks policy-aware clients to encrypt every
 * file written into it with the named KEK, and new subdirectories created
 * by those clients inherit the policy (as striping hints are inherited).
 * The policy names a key; it never holds one.  A client that finds a
 * policy but does not hold the named KEK must fail closed (write nothing)
 * rather than fall back to plaintext.
 */
#define OFS_ENC_POLICY_XATTR    "user.ofs.enc.policy"
#define OFS_ENC_POLICY_MAX      160u

typedef struct PINT_enc_policy_s
{
    uint32_t version;                       /* 1 */
    uint32_t chunk_size;                    /* 65536 */
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
} PINT_enc_policy;

/* fill a v1 policy for kek_id */
int PINT_enc_policy_init(PINT_enc_policy *pol, const char *kek_id);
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
