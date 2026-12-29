/*
 * Client-side OFSENC1 encryption for the WinFsp backend.
 * Uses the same header, policy xattr and chunk format as pvfs2-enc.
 */

#include <stdlib.h>
#include <string.h>

#include <openssl/crypto.h>

#include "pvfs2.h"
#include "pint-crypto-enc.h"
#include "client-service.h"
#include "fs.h"
#include "winfsp-enc.h"

extern PORANGEFS_OPTIONS goptions;

int ofs_enc_load_kek(const char *kek_id, unsigned char kek[OFS_ENC_KEK_LEN])
{
    char id[OFS_ENC_KEK_ID_MAX + 1];

    if (goptions->kek_ring[0] && kek_id != NULL && kek_id[0] != '\0' &&
        PINT_enc_kek_ring_lookup(goptions->kek_ring, kek_id, kek) == OFS_ENC_OK)
        return 0;

    if (goptions->kek_file[0] &&
        PINT_enc_kek_load(goptions->kek_file, kek) == OFS_ENC_OK)
    {
        if (kek_id == NULL || kek_id[0] == '\0')
            return 0;
        PINT_enc_kek_default_id(kek, id);
        if (strcmp(id, kek_id) == 0)
            return 0;
        OPENSSL_cleanse(kek, OFS_ENC_KEK_LEN);
    }
    return -1;
}

static int parent_path(const char *fs_path, char *parent, size_t parent_len)
{
    const char *slash;

    if (fs_path == NULL || parent == NULL || parent_len < 2)
        return -1;
    slash = strrchr(fs_path, '/');
    if (slash == NULL || slash == fs_path)
    {
        strncpy(parent, "/", parent_len - 1);
        parent[parent_len - 1] = '\0';
        return 0;
    }
    if ((size_t) (slash - fs_path) >= parent_len)
        return -1;
    memcpy(parent, fs_path, (size_t) (slash - fs_path));
    parent[slash - fs_path] = '\0';
    return 0;
}

/* nearest ancestor directory that carries user.ofs.enc.policy.
   0 found, 1 none, negative error.  A directory with no policy of its
   own still inherits from an ancestor when a new child is created. */
static int nearest_policy(PVFS_fs_id fs_id, const char *start_dir,
                          PVFS_credential *cred, PINT_enc_policy *pol,
                          char *pbuf, size_t pbuf_len, size_t *plen)
{
    char dir[PVFS_PATH_MAX];
    int ret;

    if (start_dir == NULL || start_dir[0] == '\0')
        return 1;
    strncpy(dir, start_dir, sizeof(dir) - 1);
    dir[sizeof(dir) - 1] = '\0';

    for (;;)
    {
        ret = fs_geteattr_on(fs_id, dir, cred, OFS_ENC_POLICY_XATTR,
                             pbuf, pbuf_len, plen);
        if (ret == 0)
        {
            if (PINT_enc_policy_decode(pbuf, *plen, pol) != OFS_ENC_OK)
                return -PVFS_EINVAL;
            return 0;
        }
        if (ret != 1)
            return ret;
        if (strcmp(dir, "/") == 0)
            return 1;
        if (parent_path(dir, dir, sizeof(dir)) != 0)
            return 1;
    }
}

int ofs_enc_detect(PVFS_fs_id fs_id, const char *fs_path,
                   PVFS_credential *cred, PVFS_object_ref ref,
                   struct ofs_enc_file *ef)
{
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    PINT_enc_header hdr;
    unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
    int ret;

    memset(ef, 0, sizeof(*ef));
    ret = fs_geteattr_on(fs_id, (char *) fs_path, cred, OFS_ENC_XATTR_NAME,
                         hbuf, sizeof(hbuf), &hlen);
    if (ret == 1)
        return 0;
    if (ret != 0)
        return ret;
    if (PINT_enc_header_decode(hbuf, hlen, &hdr) != OFS_ENC_OK)
        return -PVFS_EINVAL;
    if (ofs_enc_load_kek(hdr.kek_id, kek) != 0)
        return -PVFS_EACCES;

    PINT_enc_oid_from_handle((uint32_t) ref.fs_id, (uint64_t) ref.handle, oid);
    if (PINT_enc_ctx_open(&ef->ctx, oid, kek, &hdr) != OFS_ENC_OK)
    {
        OPENSSL_cleanse(kek, sizeof(kek));
        return -PVFS_EACCES;
    }
    OPENSSL_cleanse(kek, sizeof(kek));
    ef->encrypted = 1;
    ef->plain_size = hdr.plaintext_size;
    ef->chunk_size = hdr.chunk_size;
    strncpy(ef->kek_id, hdr.kek_id, sizeof(ef->kek_id) - 1);
    return 0;
}

int ofs_enc_prepare_create(PVFS_fs_id fs_id, const char *fs_path,
                           PVFS_credential *cred, struct ofs_enc_file *ef)
{
    char parent[PVFS_PATH_MAX], pbuf[OFS_ENC_POLICY_MAX];
    size_t plen = 0;
    PINT_enc_policy pol;
    unsigned char kek[OFS_ENC_KEK_LEN];
    int ret;

    memset(ef, 0, sizeof(*ef));
    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return 0;
    /* files honor the parent directory policy; a nested directory with
       no policy of its own stays unencrypted even if an ancestor is
       encrypted.  Directory inheritance walks to the nearest ancestor. */
    ret = fs_geteattr_on(fs_id, parent, cred, OFS_ENC_POLICY_XATTR,
                         pbuf, sizeof(pbuf), &plen);
    if (ret == 1)
        return 0;
    if (ret != 0)
        return ret;
    if (PINT_enc_policy_decode(pbuf, plen, &pol) != OFS_ENC_OK)
        return -PVFS_EINVAL;
    if (ofs_enc_load_kek(pol.kek_id, kek) != 0)
        return -PVFS_EACCES;
    OPENSSL_cleanse(kek, sizeof(kek));
    ef->encrypted = 1;
    ef->plain_size = 0;
    ef->chunk_size = pol.chunk_size;
    strncpy(ef->kek_id, pol.kek_id, sizeof(ef->kek_id) - 1);
    return 0;
}

int ofs_enc_plain_size(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_credential *cred, uint64_t *plain_size)
{
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    PINT_enc_header hdr;
    int ret;

    ret = fs_geteattr_on(fs_id, (char *) fs_path, cred, OFS_ENC_XATTR_NAME,
                         hbuf, sizeof(hbuf), &hlen);
    if (ret == 1)
        return 1;
    if (ret != 0)
        return ret;
    if (PINT_enc_header_decode(hbuf, hlen, &hdr) != OFS_ENC_OK)
        return -PVFS_EINVAL;
    *plain_size = hdr.plaintext_size;
    return 0;
}

int ofs_enc_inherit_dir(PVFS_fs_id fs_id, const char *fs_path,
                        PVFS_credential *cred)
{
    char parent[PVFS_PATH_MAX], pbuf[OFS_ENC_POLICY_MAX];
    size_t plen = 0;
    PINT_enc_policy pol;
    int ret;

    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return 0;
    ret = nearest_policy(fs_id, parent, cred, &pol, pbuf, sizeof(pbuf), &plen);
    if (ret == 1)
        return 0;
    if (ret != 0)
        return ret;
    return fs_seteattr_on(fs_id, (char *) fs_path, cred, OFS_ENC_POLICY_XATTR,
                          pbuf);
}

int ofs_enc_read(PVFS_object_ref ref, PVFS_credential *cred,
                 struct ofs_enc_file *ef, void *buf, uint64_t off,
                 uint32_t len, uint32_t *done)
{
    uint64_t first, nchunks, disk_off, disk_len, i;
    unsigned char *ct = NULL, *pt = NULL;
    PVFS_size got = 0;
    int ret;

    *done = 0;
    if (!ef->encrypted)
        return -PVFS_EINVAL;
    if (off >= ef->plain_size)
        return 0;
    if (off + len > ef->plain_size)
        len = (uint32_t) (ef->plain_size - off);

    if (PINT_enc_range(ef->plain_size, ef->chunk_size, off, len,
                       &first, &nchunks, &disk_off, &disk_len) != OFS_ENC_OK)
        return -PVFS_EINVAL;

    ct = (unsigned char *) malloc((size_t) disk_len);
    pt = (unsigned char *) malloc((size_t) (nchunks * ef->chunk_size));
    if (ct == NULL || pt == NULL)
    {
        free(ct);
        free(pt);
        return -PVFS_ENOMEM;
    }

    ret = fs_io2(PVFS_IO_READ, ref, ct, (size_t) disk_len, disk_off, &got, cred);
    if (ret != 0 || got != (PVFS_size) disk_len)
    {
        free(ct);
        free(pt);
        return ret != 0 ? ret : -PVFS_EIO;
    }

    for (i = 0; i < nchunks; i++)
    {
        uint32_t plen = PINT_enc_chunk_plain_len(ef->plain_size, ef->chunk_size,
                                                 first + i);
        uint32_t dlen = plen + OFS_ENC_TAG_LEN;
        if (PINT_enc_decrypt_chunk(&ef->ctx, first + i,
                                   ct + i * (ef->chunk_size + OFS_ENC_TAG_LEN),
                                   dlen,
                                   pt + i * ef->chunk_size) != OFS_ENC_OK)
        {
            free(ct);
            free(pt);
            return -PVFS_EIO;
        }
    }

    memcpy(buf, pt + (off - first * ef->chunk_size), len);
    *done = len;
    free(ct);
    free(pt);
    return 0;
}

int ofs_enc_write(PVFS_fs_id fs_id, const char *fs_path,
                  PVFS_object_ref ref, PVFS_credential *cred,
                  struct ofs_enc_file *ef, const void *buf, uint64_t off,
                  uint32_t len)
{
    unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
    unsigned char *plain = NULL, *ct = NULL;
    PINT_enc_header hdr;
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    uint64_t new_size, n, i, disk;
    uint32_t cs, done = 0;
    PVFS_size wrote = 0;
    PVFS_ds_keyval k, v;
    char key[64];
    int ret;

    (void) fs_id;
    (void) fs_path;

    cs = ef->chunk_size ? ef->chunk_size : PINT_ENC_DEFAULT_CHUNK_SIZE;
    new_size = ef->plain_size;
    if (off + len > new_size)
        new_size = off + len;

    plain = (unsigned char *) calloc(1, (size_t) (new_size ? new_size : 1));
    if (plain == NULL)
        return -PVFS_ENOMEM;

    if (ef->plain_size > 0 && ef->ctx.ready)
    {
        ret = ofs_enc_read(ref, cred, ef, plain, 0, (uint32_t) ef->plain_size,
                           &done);
        if (ret != 0)
        {
            free(plain);
            return ret;
        }
    }

    memcpy(plain + off, buf, len);

    if (ef->kek_id[0] == '\0')
    {
        if (ofs_enc_load_kek(NULL, kek) != 0)
        {
            free(plain);
            return -PVFS_EACCES;
        }
        PINT_enc_kek_default_id(kek, ef->kek_id);
    }
    else if (ofs_enc_load_kek(ef->kek_id, kek) != 0)
    {
        free(plain);
        return -PVFS_EACCES;
    }

    PINT_enc_oid_from_handle((uint32_t) ref.fs_id, (uint64_t) ref.handle, oid);
    PINT_enc_ctx_cleanse(&ef->ctx);
    if (PINT_enc_ctx_create(&ef->ctx, oid, new_size, cs, kek, ef->kek_id, &hdr)
        != OFS_ENC_OK)
    {
        OPENSSL_cleanse(kek, sizeof(kek));
        free(plain);
        return -PVFS_EIO;
    }
    OPENSSL_cleanse(kek, sizeof(kek));

    n = PINT_enc_chunk_count(new_size, cs);
    disk = PINT_enc_disk_size(new_size, cs);
    ct = (unsigned char *) malloc((size_t) (disk ? disk : 1));
    if (ct == NULL)
    {
        free(plain);
        return -PVFS_ENOMEM;
    }
    for (i = 0; i < n; i++)
    {
        uint32_t plen = PINT_enc_chunk_plain_len(new_size, cs, i);
        if (PINT_enc_encrypt_chunk(&ef->ctx, i, plain + i * cs, plen,
                                   ct + i * (cs + OFS_ENC_TAG_LEN))
            != OFS_ENC_OK)
        {
            free(plain);
            free(ct);
            return -PVFS_EIO;
        }
    }

    ret = PVFS_sys_truncate(ref, 0, cred, NULL);
    if (ret == 0 && disk > 0)
        ret = fs_io2(PVFS_IO_WRITE, ref, ct, (size_t) disk, 0, &wrote, cred);
    if (ret != 0 || (disk > 0 && wrote != (PVFS_size) disk))
    {
        free(plain);
        free(ct);
        return ret != 0 ? ret : -PVFS_EIO;
    }

    if (PINT_enc_header_encode(&hdr, hbuf, sizeof(hbuf), &hlen) != OFS_ENC_OK)
    {
        free(plain);
        free(ct);
        return -PVFS_EIO;
    }

    memset(&k, 0, sizeof(k));
    memset(&v, 0, sizeof(v));
    strncpy(key, OFS_ENC_XATTR_NAME, sizeof(key) - 1);
    k.buffer = key;
    k.buffer_sz = (int32_t) strlen(key) + 1;
    v.buffer = hbuf;
    v.buffer_sz = (int32_t) strlen(hbuf) + 1;
    ret = PVFS_sys_seteattr(ref, cred, &k, &v, 0, NULL);

    ef->encrypted = 1;
    ef->plain_size = new_size;
    ef->chunk_size = cs;
    free(plain);
    free(ct);
    return ret;
}

int ofs_enc_truncate(PVFS_fs_id fs_id, const char *fs_path,
                     PVFS_object_ref ref, PVFS_credential *cred,
                     struct ofs_enc_file *ef, uint64_t new_size)
{
    unsigned char *plain = NULL;
    uint32_t done = 0;
    int ret;

    if (!ef->encrypted)
        return -PVFS_EINVAL;
    if (new_size == ef->plain_size)
        return 0;

    plain = (unsigned char *) calloc(1, (size_t) (new_size ? new_size : 1));
    if (plain == NULL)
        return -PVFS_ENOMEM;

    if (ef->plain_size > 0 && ef->ctx.ready && new_size > 0)
    {
        uint32_t keep = (uint32_t) ((new_size < ef->plain_size) ?
                                    new_size : ef->plain_size);
        ret = ofs_enc_read(ref, cred, ef, plain, 0, keep, &done);
        if (ret != 0)
        {
            free(plain);
            return ret;
        }
    }

    /* rewrite through the normal encrypted write path */
    ef->plain_size = 0;
    ef->ctx.ready = 0;
    if (new_size == 0)
        ret = ofs_enc_write(fs_id, fs_path, ref, cred, ef, "", 0, 0);
    else
        ret = ofs_enc_write(fs_id, fs_path, ref, cred, ef, plain, 0,
                            (uint32_t) new_size);
    free(plain);
    return ret;
}

void ofs_enc_close(struct ofs_enc_file *ef)
{
    if (ef != NULL)
        PINT_enc_ctx_cleanse(&ef->ctx);
}
