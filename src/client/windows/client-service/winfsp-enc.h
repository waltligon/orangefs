#ifndef __WINFSP_ENC_H
#define __WINFSP_ENC_H

#include "pvfs2.h"
#include "pint-crypto-enc.h"

struct ofs_enc_file {
    int encrypted;
    uint64_t plain_size;
    uint32_t chunk_size;
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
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
int ofs_enc_truncate(PVFS_fs_id fs_id, const char *fs_path,
                     PVFS_object_ref ref, PVFS_credential *cred,
                     struct ofs_enc_file *ef, uint64_t new_size);
int ofs_enc_read(PVFS_object_ref ref, PVFS_credential *cred,
                 struct ofs_enc_file *ef, void *buf, uint64_t off,
                 uint32_t len, uint32_t *done);
int ofs_enc_write(PVFS_fs_id fs_id, const char *fs_path,
                  PVFS_object_ref ref, PVFS_credential *cred,
                  struct ofs_enc_file *ef, const void *buf, uint64_t off,
                  uint32_t len);
void ofs_enc_close(struct ofs_enc_file *ef);

#endif
