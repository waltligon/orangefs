/*
 * Portable OFSENC1 storage and rewrite over libpvfs2.
 *
 * The Windows WinFsp client and the Linux test suite share this module.
 * Time, sleep and the process mutex are callbacks so the same code runs
 * on both platforms.  Fault injection is compiled only when
 * OFS_ENC_STORE_FAULTS is defined.
 */
#ifndef OFS_ENC_STORE_H
#define OFS_ENC_STORE_H

#include "pvfs2.h"
#include "pint-crypto-enc.h"

#ifdef __cplusplus
extern "C" {
#endif

#define OFS_ENC_STORE_CACHE_MAX (256ull * 1024ull * 1024ull)
#define OFS_ENC_STORE_PREFETCH_MAX (64ull * 1024ull * 1024ull)

/* Version conflict: the stored header changed since this handle loaded it. */
#define OFS_ENC_STORE_ECONFLICT (-PVFS_EBUSY)

typedef struct ofs_enc_store_ops
{
    void *ctx;
    uint64_t (*now_ms)(void *ctx);
    void (*sleep_ms)(void *ctx, unsigned ms);
    void (*mutex_lock)(void *ctx);
    void (*mutex_unlock)(void *ctx);
} ofs_enc_store_ops;

typedef int (*ofs_enc_kek_load_fn)(void *ctx, const char *kek_id,
                                   unsigned char kek[OFS_ENC_KEK_LEN]);

typedef struct ofs_enc_handle ofs_enc_handle;

/* Fill ops with platform defaults (clock, sleep, process mutex). */
void ofs_enc_store_default_ops(ofs_enc_store_ops *ops);

int ofs_enc_store_init(const ofs_enc_store_ops *ops,
                       ofs_enc_kek_load_fn load_kek, void *kek_ctx);
void ofs_enc_store_fini(void);

#ifdef OFS_ENC_STORE_FAULTS
/* step names: lock, create, body, header, meta, rename, unlock, seal.
   A name that starts with crash- stops the process at that step. */
void ofs_enc_store_set_fault(const char *step);
#endif

int ofs_enc_store_hidden_name(const char *name);

/* Parent policy.  kek_id is empty when the directory is unencrypted.
   An OFSENCPOL1;alg=NONE marker is an explicit opt-out. */
int ofs_enc_store_dir_policy(PVFS_fs_id fs_id, const char *dir_path,
                             PVFS_credential *cred, char *kek_id,
                             size_t kek_id_len, uint32_t *chunk_size);

int ofs_enc_store_inherit_dir(PVFS_fs_id fs_id, const char *fs_path,
                              PVFS_credential *cred);

/* Inspect a path without opening a handle.  *encrypted is 0 or 1.
   Missing header returns encrypted=0. */
int ofs_enc_store_stat(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_credential *cred, int *encrypted,
                       uint64_t *plain_size);

/* 1 when a write must not store plaintext. */
int ofs_enc_store_plaintext_blocked(PVFS_fs_id fs_id, const char *fs_path,
                                    PVFS_credential *cred);

/* Prepare create: fail closed on a bad policy or missing KEK.
   Does not create the object. */
int ofs_enc_store_prepare_create(PVFS_fs_id fs_id, const char *fs_path,
                                 PVFS_credential *cred, int *encrypted,
                                 uint32_t *chunk_size, char *kek_id,
                                 size_t kek_id_len);

/* After PVFS create: write the empty header.  Caller removes the object
   if this fails. */
int ofs_enc_store_seal_created(PVFS_fs_id fs_id, const char *fs_path,
                               PVFS_object_ref ref, PVFS_credential *cred,
                               uint32_t chunk_size, const char *kek_id);

int ofs_enc_store_open(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_object_ref ref, PVFS_credential *cred,
                       ofs_enc_handle **out);
void ofs_enc_store_close(ofs_enc_handle *h);

int ofs_enc_store_encrypted(const ofs_enc_handle *h);
int ofs_enc_store_dirty(const ofs_enc_handle *h);
uint64_t ofs_enc_store_plain_size(const ofs_enc_handle *h);
PVFS_object_ref ofs_enc_store_ref(const ofs_enc_handle *h);
const char *ofs_enc_store_kek_id(const ofs_enc_handle *h);

int ofs_enc_store_read(ofs_enc_handle *h, PVFS_credential *cred,
                       void *buf, uint64_t off, uint32_t len, uint32_t *done);
int ofs_enc_store_write(ofs_enc_handle *h, PVFS_credential *cred,
                        const void *buf, uint64_t off, uint32_t len);
int ofs_enc_store_truncate(ofs_enc_handle *h, PVFS_credential *cred,
                           uint64_t new_size);
int ofs_enc_store_flush(ofs_enc_handle *h, PVFS_credential *cred);

/* Update the path after a successful rename of an open file. */
int ofs_enc_store_set_path(ofs_enc_handle *h, const char *fs_path);

#ifdef __cplusplus
}
#endif

#endif /* OFS_ENC_STORE_H */
