#ifndef __WINFSP_ENC_H
#define __WINFSP_ENC_H

#include "pvfs2.h"
#include "pint-crypto-enc.h"
#include "ofs-enc-store.h"

struct ofs_enc_file {
    int encrypted;
    int dirty;
    uint64_t plain_size;
    uint32_t chunk_size;
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    ofs_enc_handle *handle;
};

int ofs_enc_load_kek(const char *kek_id, unsigned char kek[OFS_ENC_KEK_LEN]);
int ofs_enc_detect(PVFS_fs_id fs_id, const char *fs_path,
                   PVFS_credential *cred, PVFS_object_ref ref,
                   struct ofs_enc_file *ef);
int ofs_enc_prepare_create(PVFS_fs_id fs_id, const char *fs_path,
                           PVFS_credential *cred, struct ofs_enc_file *ef);
int ofs_enc_plain_size(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_credential *cred, uint64_t *plain_size);
int ofs_enc_inherit_dir(PVFS_fs_id fs_id, const char *fs_path,
                        PVFS_credential *cred);
#define OFS_ENC_CACHE_MAX OFS_ENC_STORE_CACHE_MAX

int ofs_enc_dir_policy(PVFS_fs_id fs_id, const char *dir_path,
                       PVFS_credential *cred, char *kek_id, size_t kek_id_len);
int ofs_enc_truncate(PVFS_fs_id fs_id, const char *fs_path,
                     PVFS_object_ref *ref, PVFS_credential *cred,
                     struct ofs_enc_file *ef, uint64_t new_size);
int ofs_enc_seal_created(PVFS_fs_id fs_id, const char *fs_path,
                         PVFS_object_ref ref, PVFS_credential *cred,
                         struct ofs_enc_file *ef);
int ofs_enc_plaintext_blocked(PVFS_fs_id fs_id, const char *fs_path,
                              PVFS_credential *cred);
int ofs_enc_read(PVFS_object_ref ref, PVFS_credential *cred,
                 struct ofs_enc_file *ef, void *buf, uint64_t off,
                 uint32_t len, uint32_t *done);
int ofs_enc_prefetch(PVFS_object_ref ref, PVFS_credential *cred,
                     struct ofs_enc_file *ef);
int ofs_enc_write(PVFS_fs_id fs_id, const char *fs_path,
                  PVFS_object_ref ref, PVFS_credential *cred,
                  struct ofs_enc_file *ef, const void *buf, uint64_t off,
                  uint32_t len);
int ofs_enc_flush(PVFS_fs_id fs_id, const char *fs_path,
                  PVFS_object_ref *ref, PVFS_credential *cred,
                  struct ofs_enc_file *ef);
int ofs_enc_set_path(struct ofs_enc_file *ef, const char *fs_path);
void ofs_enc_close(struct ofs_enc_file *ef);
int ofs_enc_hidden_name(const char *name);
int ofs_enc_live_dirty(struct ofs_enc_file *ef);
uint64_t ofs_enc_live_size(struct ofs_enc_file *ef);
PVFS_object_ref ofs_enc_live_ref(struct ofs_enc_file *ef);
int ofs_enc_live_encrypted(struct ofs_enc_file *ef);
void ofs_enc_invalidate(PVFS_fs_id fs_id, const char *fs_path);
void ofs_enc_rename_prefix(PVFS_fs_id fs_id, const char *old_path,
                           const char *new_path);

#endif
