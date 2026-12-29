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
    /* pvfs2-enc put reads only the immediate parent directory policy. */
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

int ofs_enc_dir_policy(PVFS_fs_id fs_id, const char *dir_path,
                       PVFS_credential *cred, char *kek_id, size_t kek_id_len)
{
    char pbuf[OFS_ENC_POLICY_MAX];
    size_t plen = 0;
    PINT_enc_policy pol;
    int ret;

    if (kek_id == NULL || kek_id_len == 0)
        return -PVFS_EINVAL;
    kek_id[0] = '\0';
    ret = fs_geteattr_on(fs_id, (char *) dir_path, cred, OFS_ENC_POLICY_XATTR,
                         pbuf, sizeof(pbuf), &plen);
    if (ret == 1)
        return 0;
    if (ret != 0)
        return ret;
    if (PINT_enc_policy_decode(pbuf, plen, &pol) != OFS_ENC_OK)
        return -PVFS_EINVAL;
    strncpy(kek_id, pol.kek_id, kek_id_len - 1);
    kek_id[kek_id_len - 1] = '\0';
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
    /* pvfs2-enc mkdir and the S3 gateway copy only the immediate parent's
       policy xattr onto a new directory. */
    ret = fs_geteattr_on(fs_id, parent, cred, OFS_ENC_POLICY_XATTR,
                         pbuf, sizeof(pbuf), &plen);
    if (ret == 1)
        return 0;
    if (ret != 0)
        return ret;
    if (PINT_enc_policy_decode(pbuf, plen, &pol) != OFS_ENC_OK)
        return -PVFS_EINVAL;
    return fs_seteattr_on(fs_id, (char *) fs_path, cred, OFS_ENC_POLICY_XATTR,
                          pbuf);
}

static int cache_reserve(struct ofs_enc_file *ef, uint64_t need)
{
    unsigned char *grown;

    if (need <= ef->cache_cap)
        return 0;
    grown = (unsigned char *) realloc(ef->cache, (size_t) (need ? need : 1));
    if (grown == NULL)
        return -PVFS_ENOMEM;
    if (need > ef->cache_cap)
        memset(grown + ef->cache_cap, 0, (size_t) (need - ef->cache_cap));
    ef->cache = grown;
    ef->cache_cap = need;
    return 0;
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
    if (ef->cache != NULL)
    {
        memcpy(buf, ef->cache + off, len);
        *done = len;
        return 0;
    }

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

static int cache_load(PVFS_object_ref ref, PVFS_credential *cred,
                      struct ofs_enc_file *ef)
{
    unsigned char *plain;
    uint32_t got = 0;
    int ret;

    if (ef->cache != NULL)
        return 0;
    plain = (unsigned char *) calloc(1, (size_t) (ef->plain_size ? ef->plain_size : 1));
    if (plain == NULL)
        return -PVFS_ENOMEM;
    if (ef->plain_size > 0 && ef->ctx.ready)
    {
        ret = ofs_enc_read(ref, cred, ef, plain, 0, (uint32_t) ef->plain_size,
                           &got);
        if (ret != 0 || got != (uint32_t) ef->plain_size)
        {
            free(plain);
            return ret != 0 ? ret : -PVFS_EIO;
        }
    }
    ef->cache = plain;
    ef->cache_cap = ef->plain_size ? ef->plain_size : 1;
    return 0;
}

int ofs_enc_prefetch(PVFS_object_ref ref, PVFS_credential *cred,
                     struct ofs_enc_file *ef)
{
    if (ef == NULL || !ef->encrypted)
        return 0;
    if (ef->plain_size > (64u * 1024u * 1024u))
        return 0;
    return cache_load(ref, cred, ef);
}

int ofs_enc_write(PVFS_fs_id fs_id, const char *fs_path,
                  PVFS_object_ref ref, PVFS_credential *cred,
                  struct ofs_enc_file *ef, const void *buf, uint64_t off,
                  uint32_t len)
{
    uint64_t new_size;
    uint32_t cs;
    int ret;

    (void) fs_id;
    (void) fs_path;

    cs = ef->chunk_size ? ef->chunk_size : PINT_ENC_DEFAULT_CHUNK_SIZE;
    new_size = ef->plain_size;
    if (off + len > new_size)
        new_size = off + len;

    ret = cache_load(ref, cred, ef);
    if (ret != 0)
        return ret;
    if (cache_reserve(ef, new_size ? new_size : 1) != 0)
        return -PVFS_ENOMEM;
    if (len > 0)
        memcpy(ef->cache + off, buf, len);
    ef->plain_size = new_size;
    ef->chunk_size = cs;
    ef->dirty = 1;
    ef->encrypted = 1;
    return 0;
}

int ofs_enc_flush(PVFS_fs_id fs_id, const char *fs_path,
                  PVFS_object_ref ref, PVFS_credential *cred,
                  struct ofs_enc_file *ef)
{
    unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
    unsigned char *ct = NULL;
    PINT_enc_header hdr;
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    uint64_t n, i, disk, new_size;
    uint32_t cs;
    PVFS_size wrote = 0;
    PVFS_ds_keyval k, v;
    char key[64];
    int ret;

    (void) fs_id;
    (void) fs_path;

    if (ef == NULL || !ef->dirty)
        return 0;

    new_size = ef->plain_size;
    cs = ef->chunk_size ? ef->chunk_size : PINT_ENC_DEFAULT_CHUNK_SIZE;
    if (ef->cache == NULL && cache_load(ref, cred, ef) != 0)
        return -PVFS_EIO;

    if (ef->kek_id[0] == '\0')
    {
        if (ofs_enc_load_kek(NULL, kek) != 0)
            return -PVFS_EACCES;
        PINT_enc_kek_default_id(kek, ef->kek_id);
    }
    else if (ofs_enc_load_kek(ef->kek_id, kek) != 0)
        return -PVFS_EACCES;

    /* Fresh DEK on every flush so a rewritten chunk never reuses the
       previous AES-GCM nonce under the same key. */
    PINT_enc_oid_from_handle((uint32_t) ref.fs_id, (uint64_t) ref.handle, oid);
    PINT_enc_ctx_cleanse(&ef->ctx);
    if (PINT_enc_ctx_create(&ef->ctx, oid, new_size, cs, kek, ef->kek_id, &hdr)
        != OFS_ENC_OK)
    {
        OPENSSL_cleanse(kek, sizeof(kek));
        return -PVFS_EIO;
    }
    OPENSSL_cleanse(kek, sizeof(kek));

    n = PINT_enc_chunk_count(new_size, cs);
    disk = PINT_enc_disk_size(new_size, cs);
    ct = (unsigned char *) malloc((size_t) (disk ? disk : 1));
    if (ct == NULL)
        return -PVFS_ENOMEM;
    for (i = 0; i < n; i++)
    {
        uint32_t plen = PINT_enc_chunk_plain_len(new_size, cs, i);
        if (PINT_enc_encrypt_chunk(&ef->ctx, i, ef->cache + i * cs, plen,
                                   ct + i * (cs + OFS_ENC_TAG_LEN))
            != OFS_ENC_OK)
        {
            free(ct);
            return -PVFS_EIO;
        }
    }

    ret = PVFS_sys_truncate(ref, 0, cred, NULL);
    if (ret == 0 && disk > 0)
        ret = fs_io2(PVFS_IO_WRITE, ref, ct, (size_t) disk, 0, &wrote, cred);
    free(ct);
    if (ret != 0 || (disk > 0 && wrote != (PVFS_size) disk))
        return ret != 0 ? ret : -PVFS_EIO;

    if (PINT_enc_header_encode(&hdr, hbuf, sizeof(hbuf), &hlen) != OFS_ENC_OK)
        return -PVFS_EIO;

    memset(&k, 0, sizeof(k));
    memset(&v, 0, sizeof(v));
    strncpy(key, OFS_ENC_XATTR_NAME, sizeof(key) - 1);
    k.buffer = key;
    k.buffer_sz = (int32_t) strlen(key) + 1;
    v.buffer = hbuf;
    v.buffer_sz = (int32_t) strlen(hbuf) + 1;
    ret = PVFS_sys_seteattr(ref, cred, &k, &v, 0, NULL);
    if (ret == 0)
        ef->dirty = 0;
    return ret;
}

int ofs_enc_truncate(PVFS_fs_id fs_id, const char *fs_path,
                     PVFS_object_ref ref, PVFS_credential *cred,
                     struct ofs_enc_file *ef, uint64_t new_size)
{
    int ret;

    if (!ef->encrypted)
        return -PVFS_EINVAL;
    if (new_size == ef->plain_size && !ef->dirty)
        return 0;

    ret = cache_load(ref, cred, ef);
    if (ret != 0)
        return ret;
    if (cache_reserve(ef, new_size ? new_size : 1) != 0)
        return -PVFS_ENOMEM;
    if (new_size > ef->plain_size)
        memset(ef->cache + ef->plain_size, 0,
               (size_t) (new_size - ef->plain_size));
    ef->plain_size = new_size;
    ef->dirty = 1;
    return ofs_enc_flush(fs_id, fs_path, ref, cred, ef);
}

void ofs_enc_close(struct ofs_enc_file *ef)
{
    if (ef == NULL)
        return;
    if (ef->cache != NULL)
    {
        OPENSSL_cleanse(ef->cache, (size_t) ef->cache_cap);
        free(ef->cache);
        ef->cache = NULL;
        ef->cache_cap = 0;
    }
    PINT_enc_ctx_cleanse(&ef->ctx);
}
