#ifndef __WINFSP_ENC_H
#define __WINFSP_ENC_H

#include "pvfs2.h"
#include "pint-crypto-enc.h"

struct ofs_enc_file {
    int encrypted;
    int dirty;
    uint64_t plain_size;
    uint32_t chunk_size;
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    unsigned char *cache;
    uint64_t cache_cap;
    PINT_enc_ctx ctx;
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
/* Plaintext held in memory for one open encrypted file. */
#define OFS_ENC_CACHE_MAX (256ull * 1024ull * 1024ull)

/* kek_id is empty when the directory has no encryption policy. */
int ofs_enc_dir_policy(PVFS_fs_id fs_id, const char *dir_path,
                       PVFS_credential *cred, char *kek_id, size_t kek_id_len);
int ofs_enc_truncate(PVFS_fs_id fs_id, const char *fs_path,
                     PVFS_object_ref *ref, PVFS_credential *cred,
                     struct ofs_enc_file *ef, uint64_t new_size);
/* Persist an empty encrypted object and its header on a newly created file. */
int ofs_enc_seal_created(PVFS_fs_id fs_id, const char *fs_path,
                         PVFS_object_ref ref, PVFS_credential *cred,
                         struct ofs_enc_file *ef);
/* 1 when a write must not store plaintext: the parent has a policy and
   the object has no encryption header. */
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
void ofs_enc_close(struct ofs_enc_file *ef);
int ofs_enc_hidden_name(const char *name);

#endif
