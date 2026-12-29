/*
 * Portable OFSENC1 storage and rewrite over libpvfs2.
 *
 * Time, sleep and the table mutex are callbacks.  Each open file has its
 * own mutex so one file's network I/O does not block another.  Fault
 * injection is compiled only when OFS_ENC_STORE_FAULTS is defined.
 */
#ifndef OFS_ENC_STORE_H
#define OFS_ENC_STORE_H

#include "pvfs2.h"
#include "pint-crypto-enc.h"

#ifdef __cplusplus
extern "C" {
#endif

#define OFS_ENC_STORE_CACHE_MAX (256ull * 1024ull * 1024ull)
#define OFS_ENC_STORE_LEASE_MS_DEFAULT 60000u

/* Version conflict after a rebase was not possible. */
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
typedef void (*ofs_enc_log_fn)(void *ctx, const char *msg);

typedef struct ofs_enc_handle ofs_enc_handle;

void ofs_enc_store_default_ops(ofs_enc_store_ops *ops);

int ofs_enc_store_init(const ofs_enc_store_ops *ops,
                       ofs_enc_kek_load_fn load_kek, void *kek_ctx);
void ofs_enc_store_fini(void);
void ofs_enc_store_set_log(ofs_enc_log_fn logfn, void *ctx);
/* Tests may shorten the lease.  Production default is 60 seconds. */
void ofs_enc_store_set_lease_ms(unsigned ms);

#ifdef OFS_ENC_STORE_FAULTS
void ofs_enc_store_set_fault(const char *step);
#endif

int ofs_enc_store_hidden_name(const char *name);

int ofs_enc_store_dir_policy(PVFS_fs_id fs_id, const char *dir_path,
                             PVFS_credential *cred, char *kek_id,
                             size_t kek_id_len, uint32_t *chunk_size);
int ofs_enc_store_inherit_dir(PVFS_fs_id fs_id, const char *fs_path,
                              PVFS_credential *cred);
int ofs_enc_store_stat(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_credential *cred, int *encrypted,
                       uint64_t *plain_size);
int ofs_enc_store_plaintext_blocked(PVFS_fs_id fs_id, const char *fs_path,
                                    PVFS_credential *cred);
int ofs_enc_store_prepare_create(PVFS_fs_id fs_id, const char *fs_path,
                                 PVFS_credential *cred, int *encrypted,
                                 uint32_t *chunk_size, char *kek_id,
                                 size_t kek_id_len);
int ofs_enc_store_seal_created(PVFS_fs_id fs_id, const char *fs_path,
                               PVFS_object_ref ref, PVFS_credential *cred,
                               uint32_t chunk_size, const char *kek_id);

int ofs_enc_store_open(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_object_ref ref, PVFS_credential *cred,
                       ofs_enc_handle **out);
void ofs_enc_store_close(ofs_enc_handle *h);

int ofs_enc_store_encrypted(ofs_enc_handle *h);
int ofs_enc_store_dirty(ofs_enc_handle *h);
uint64_t ofs_enc_store_plain_size(ofs_enc_handle *h);
PVFS_object_ref ofs_enc_store_ref(ofs_enc_handle *h);
const char *ofs_enc_store_kek_id(ofs_enc_handle *h);
int ofs_enc_store_handle_blocked(ofs_enc_handle *h, PVFS_credential *cred);

int ofs_enc_store_read(ofs_enc_handle *h, PVFS_credential *cred,
                       void *buf, uint64_t off, uint32_t len, uint32_t *done);
int ofs_enc_store_write(ofs_enc_handle *h, PVFS_credential *cred,
                        const void *buf, uint64_t off, uint32_t len);
int ofs_enc_store_truncate(ofs_enc_handle *h, PVFS_credential *cred,
                           uint64_t new_size);
int ofs_enc_store_flush(ofs_enc_handle *h, PVFS_credential *cred);
/* Reload a clean handle from the current object. */
int ofs_enc_store_refresh(ofs_enc_handle *h, PVFS_credential *cred);

int ofs_enc_store_set_path(ofs_enc_handle *h, const char *fs_path);
/* Drop cached state for a path, or for every path under a directory. */
void ofs_enc_store_invalidate(PVFS_fs_id fs_id, const char *fs_path);
void ofs_enc_store_rename_prefix(PVFS_fs_id fs_id, const char *old_path,
                                 const char *new_path);

#ifdef __cplusplus
}
#endif

#endif /* OFS_ENC_STORE_H */
