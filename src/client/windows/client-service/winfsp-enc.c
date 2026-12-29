/*
 * Client-side OFSENC1 encryption for the WinFsp backend.
 * Uses the same header, policy xattr and chunk format as pvfs2-enc.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/crypto.h>
#include <windows.h>

#include "pvfs2.h"
#include "pint-crypto-enc.h"
#include "client-service.h"
#include "fs.h"
#include "winfsp-enc.h"

extern PORANGEFS_OPTIONS goptions;

static int enc_recover(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_object_ref ref, PVFS_credential *cred);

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
    if (ret != 0 && ret != 1)
        return ret;
    if (enc_recover(fs_id, fs_path, ref, cred) != 0)
        return -PVFS_EIO;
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

    if (need > OFS_ENC_CACHE_MAX)
        return -PVFS_ENOMEM;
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
    if (ef->plain_size > OFS_ENC_CACHE_MAX)
        return -PVFS_ENOMEM;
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
    (void) fs_path;
    ef->plain_size = new_size;
    ef->chunk_size = cs;
    ef->dirty = 1;
    ef->encrypted = 1;
    return 0;
}

static int fault_hit(const char *step)
{
    const char *want = getenv("OFS_ENC_FAULT");

    if (want == NULL || want[0] == '\0')
        return 0;
    if (strcmp(want, step) != 0)
        return 0;
    if (strncmp(step, "crash-", 6) == 0)
        abort();
    return 1;
}

static int sibling_name(const char *fs_path, const char *kind, unsigned seq,
                        char *out, size_t out_len)
{
    char parent[PVFS_PATH_MAX];
    const char *base;

    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return -1;
    base = strrchr(fs_path, '/');
    base = (base == NULL) ? fs_path : base + 1;
    if (base[0] == '\0')
        return -1;
    if (strcmp(parent, "/") == 0)
        _snprintf(out, out_len, "/.%s.%s.%u", base, kind, seq);
    else
        _snprintf(out, out_len, "%s/.%s.%s.%u", parent, base, kind, seq);
    out[out_len - 1] = '\0';
    return 0;
}

static int lock_path(const char *fs_path, char *out, size_t out_len)
{
    return sibling_name(fs_path, "ofs-lock", 0, out, out_len);
}

int ofs_enc_hidden_name(const char *name)
{
    return name != NULL && name[0] == '.' &&
           (strstr(name, ".ofs-tmp.") != NULL ||
            strstr(name, ".ofs-bak.") != NULL ||
            strstr(name, ".ofs-lock.") != NULL);
}

static int ref_of(PVFS_fs_id fs_id, const char *path, PVFS_credential *cred,
                  PVFS_object_ref *ref)
{
    PVFS_handle handle = 0;
    int ret = fs_lookup_on(fs_id, (char *) path, cred, &handle);

    if (ret != 0)
        return ret;
    ref->fs_id = fs_id;
    ref->handle = handle;
    return 0;
}

static int object_bytes(PVFS_object_ref ref, PVFS_credential *cred,
                        uint64_t *size)
{
    PVFS_sysresp_getattr resp;
    int ret;

    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_getattr(ref, PVFS_ATTR_SYS_SIZE, cred, &resp, NULL);
    if (ret != 0)
        return ret;
    *size = (uint64_t) resp.attr.size;
    PVFS_util_release_sys_attr(&resp.attr);
    return 0;
}

static int set_header_ref(PVFS_object_ref ref, PVFS_credential *cred,
                          const char *hbuf)
{
    PVFS_ds_keyval k, v;
    char key[64];

    memset(&k, 0, sizeof(k));
    memset(&v, 0, sizeof(v));
    strncpy(key, OFS_ENC_XATTR_NAME, sizeof(key) - 1);
    k.buffer = key;
    k.buffer_sz = (int32_t) strlen(key) + 1;
    v.buffer = (char *) hbuf;
    v.buffer_sz = (int32_t) strlen(hbuf) + 1;
    return PVFS_sys_seteattr(ref, cred, &k, &v, 0, NULL);
}

/* A stored object is usable only when the header unwraps and every chunk
   authenticates under that object's own handle. Size alone is not enough. */
static int object_authenticates(PVFS_fs_id fs_id, const char *path,
                                PVFS_credential *cred)
{
    PVFS_object_ref ref;
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    PINT_enc_header hdr;
    PINT_enc_ctx ctx;
    unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
    unsigned char *ct = NULL, *pt = NULL;
    uint64_t disk, n, i, size = 0;
    PVFS_size got = 0;
    int ret;

    if (ref_of(fs_id, path, cred, &ref) != 0)
        return 0;
    ret = fs_geteattr_on(fs_id, (char *) path, cred, OFS_ENC_XATTR_NAME,
                         hbuf, sizeof(hbuf), &hlen);
    if (ret != 0 || PINT_enc_header_decode(hbuf, hlen, &hdr) != OFS_ENC_OK)
        return 0;
    if (object_bytes(ref, cred, &size) != 0)
        return 0;
    disk = PINT_enc_disk_size(hdr.plaintext_size, hdr.chunk_size);
    if (size != disk)
        return 0;
    if (ofs_enc_load_kek(hdr.kek_id, kek) != 0)
        return 0;
    PINT_enc_oid_from_handle((uint32_t) ref.fs_id, (uint64_t) ref.handle, oid);
    memset(&ctx, 0, sizeof(ctx));
    if (PINT_enc_ctx_open(&ctx, oid, kek, &hdr) != OFS_ENC_OK)
    {
        OPENSSL_cleanse(kek, sizeof(kek));
        return 0;
    }
    OPENSSL_cleanse(kek, sizeof(kek));
    if (disk == 0)
    {
        PINT_enc_ctx_cleanse(&ctx);
        return 1;
    }
    ct = (unsigned char *) malloc((size_t) disk);
    pt = (unsigned char *) malloc(hdr.chunk_size ? hdr.chunk_size : 1);
    if (ct == NULL || pt == NULL)
    {
        free(ct);
        free(pt);
        PINT_enc_ctx_cleanse(&ctx);
        return 0;
    }
    ret = fs_io2(PVFS_IO_READ, ref, ct, (size_t) disk, 0, &got, cred);
    if (ret != 0 || got != (PVFS_size) disk)
    {
        free(ct);
        free(pt);
        PINT_enc_ctx_cleanse(&ctx);
        return 0;
    }
    n = PINT_enc_chunk_count(hdr.plaintext_size, hdr.chunk_size);
    for (i = 0; i < n; i++)
    {
        uint32_t plen = PINT_enc_chunk_plain_len(hdr.plaintext_size,
                                                 hdr.chunk_size, i);
        uint32_t dlen = plen + OFS_ENC_TAG_LEN;
        if (PINT_enc_decrypt_chunk(&ctx, i,
                                   ct + i * (hdr.chunk_size + OFS_ENC_TAG_LEN),
                                   dlen, pt) != OFS_ENC_OK)
        {
            free(ct);
            free(pt);
            PINT_enc_ctx_cleanse(&ctx);
            return 0;
        }
    }
    free(ct);
    free(pt);
    PINT_enc_ctx_cleanse(&ctx);
    return 1;
}

static int take_lock(PVFS_fs_id fs_id, const char *fs_path,
                     PVFS_credential *cred)
{
    char path[PVFS_PATH_MAX];
    PVFS_handle handle = 0;
    int tries;

    if (lock_path(fs_path, path, sizeof(path)) != 0)
        return -PVFS_EINVAL;
    for (tries = 0; tries < 50; tries++)
    {
        if (fs_create_on(fs_id, path, cred, &handle, 0600) == 0)
            return 0;
        Sleep(100);
    }
    return -PVFS_EAGAIN;
}

static void drop_lock(PVFS_fs_id fs_id, const char *fs_path,
                      PVFS_credential *cred)
{
    char path[PVFS_PATH_MAX];

    if (lock_path(fs_path, path, sizeof(path)) == 0)
        fs_remove_on(fs_id, path, cred);
}

static int write_object(PVFS_object_ref ref, PVFS_credential *cred,
                        const unsigned char *ct, uint64_t disk,
                        const char *hbuf)
{
    PVFS_size wrote = 0;
    int ret;

    if (disk > 0)
    {
        ret = fs_io2(PVFS_IO_WRITE, ref, (void *) ct, (size_t) disk, 0,
                     &wrote, cred);
        if (ret != 0 || wrote != (PVFS_size) disk)
            return ret != 0 ? ret : -PVFS_EIO;
    }
    return set_header_ref(ref, cred, hbuf);
}

static unsigned g_enc_seq = 1;

static int publish_rewrite(PVFS_fs_id fs_id, const char *fs_path,
                           PVFS_object_ref *ref, PVFS_credential *cred,
                           const unsigned char *plain, uint64_t plain_size,
                           uint32_t cs, const unsigned char *kek,
                           const char *kek_id)
{
    char tmp[PVFS_PATH_MAX], bak[PVFS_PATH_MAX];
    PVFS_object_ref tmp_ref;
    PVFS_handle handle = 0;
    PINT_enc_header hdr;
    PINT_enc_ctx ctx;
    unsigned char oid[OFS_ENC_OID_LEN];
    unsigned char *ct = NULL;
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    uint64_t n, i, disk;
    unsigned seq = g_enc_seq++;
    int ret;

    if (sibling_name(fs_path, "ofs-tmp", seq, tmp, sizeof(tmp)) != 0 ||
        sibling_name(fs_path, "ofs-bak", seq, bak, sizeof(bak)) != 0)
        return -PVFS_EINVAL;

    ret = take_lock(fs_id, fs_path, cred);
    if (ret != 0)
        return ret;
    if (fault_hit("lock"))
    {
        drop_lock(fs_id, fs_path, cred);
        return -PVFS_EIO;
    }

    ret = fs_create_on(fs_id, tmp, cred, &handle, 0600);
    if (ret != 0)
    {
        drop_lock(fs_id, fs_path, cred);
        return ret;
    }
    tmp_ref.fs_id = fs_id;
    tmp_ref.handle = handle;
    if (fault_hit("crash-create"))
        abort();
    if (fault_hit("create"))
    {
        fs_remove_on(fs_id, tmp, cred);
        drop_lock(fs_id, fs_path, cred);
        return -PVFS_EIO;
    }

    /* Bind the new ciphertext to the staged object's own handle. */
    PINT_enc_oid_from_handle((uint32_t) tmp_ref.fs_id,
                             (uint64_t) tmp_ref.handle, oid);
    memset(&ctx, 0, sizeof(ctx));
    if (PINT_enc_ctx_create(&ctx, oid, plain_size, cs, kek, kek_id, &hdr)
        != OFS_ENC_OK)
    {
        fs_remove_on(fs_id, tmp, cred);
        drop_lock(fs_id, fs_path, cred);
        return -PVFS_EIO;
    }
    disk = PINT_enc_disk_size(plain_size, cs);
    n = PINT_enc_chunk_count(plain_size, cs);
    ct = (unsigned char *) malloc((size_t) (disk ? disk : 1));
    if (ct == NULL)
    {
        PINT_enc_ctx_cleanse(&ctx);
        fs_remove_on(fs_id, tmp, cred);
        drop_lock(fs_id, fs_path, cred);
        return -PVFS_ENOMEM;
    }
    for (i = 0; i < n; i++)
    {
        uint32_t plen = PINT_enc_chunk_plain_len(plain_size, cs, i);
        if (PINT_enc_encrypt_chunk(&ctx, i, plain + i * cs, plen,
                                   ct + i * (cs + OFS_ENC_TAG_LEN))
            != OFS_ENC_OK)
        {
            free(ct);
            PINT_enc_ctx_cleanse(&ctx);
            fs_remove_on(fs_id, tmp, cred);
            drop_lock(fs_id, fs_path, cred);
            return -PVFS_EIO;
        }
    }
    PINT_enc_ctx_cleanse(&ctx);
    if (PINT_enc_header_encode(&hdr, hbuf, sizeof(hbuf), &hlen) != OFS_ENC_OK)
    {
        free(ct);
        fs_remove_on(fs_id, tmp, cred);
        drop_lock(fs_id, fs_path, cred);
        return -PVFS_EIO;
    }
    ret = write_object(tmp_ref, cred, ct, disk, hbuf);
    free(ct);
    if (fault_hit("crash-body"))
        abort();
    if (ret != 0 || fault_hit("body") || !object_authenticates(fs_id, tmp, cred))
    {
        fs_remove_on(fs_id, tmp, cred);
        drop_lock(fs_id, fs_path, cred);
        return ret != 0 ? ret : -PVFS_EIO;
    }
    if (fault_hit("crash-header"))
        abort();

    /* The named object stays intact until the staged object authenticates.
       Rename keeps readers on one complete version. */
    ret = fs_rename_on(fs_id, (char *) fs_path, bak, cred);
    if (ret != 0 || fault_hit("rename-bak"))
    {
        if (ret == 0)
            fs_rename_on(fs_id, bak, (char *) fs_path, cred);
        fs_remove_on(fs_id, tmp, cred);
        drop_lock(fs_id, fs_path, cred);
        return ret != 0 ? ret : -PVFS_EIO;
    }
    if (fault_hit("crash-rename-bak"))
        abort();
    ret = fs_rename_on(fs_id, tmp, (char *) fs_path, cred);
    if (ret != 0 || fault_hit("rename-new"))
    {
        fs_rename_on(fs_id, bak, (char *) fs_path, cred);
        fs_remove_on(fs_id, tmp, cred);
        drop_lock(fs_id, fs_path, cred);
        return ret != 0 ? ret : -PVFS_EIO;
    }
    if (!object_authenticates(fs_id, fs_path, cred))
    {
        fs_rename_on(fs_id, (char *) fs_path, tmp, cred);
        fs_rename_on(fs_id, bak, (char *) fs_path, cred);
        drop_lock(fs_id, fs_path, cred);
        return -PVFS_EIO;
    }
    if (ref_of(fs_id, fs_path, cred, ref) != 0)
    {
        drop_lock(fs_id, fs_path, cred);
        return -PVFS_EIO;
    }
    /* Keep the previous object until this client has switched handles.
       It stays hidden. A later rewrite removes older backups. */
    drop_lock(fs_id, fs_path, cred);
    return 0;
}

static int enc_recover(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_object_ref ref, PVFS_credential *cred)
{
    char parent[PVFS_PATH_MAX], bak[PVFS_PATH_MAX], tmp[PVFS_PATH_MAX];
    char *names[16];
    PVFS_sys_attr attrs[16];
    PVFS_ds_position token = PVFS_READDIR_START;
    int32_t count = 0, i;
    const char *base;
    int named;

    (void) ref;
    if (fs_path == NULL)
        return 0;
    named = fs_lookup_on(fs_id, (char *) fs_path, cred, &ref.handle) == 0;
    if (named && object_authenticates(fs_id, fs_path, cred))
        return 0;

    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return named ? -PVFS_EIO : 0;
    base = strrchr(fs_path, '/');
    base = (base == NULL) ? fs_path : base + 1;
    names[0] = (char *) calloc(16, PVFS_NAME_MAX + 1);
    if (names[0] == NULL)
        return -PVFS_ENOMEM;
    for (i = 1; i < 16; i++)
        names[i] = names[0] + i * (PVFS_NAME_MAX + 1);

    bak[0] = '\0';
    tmp[0] = '\0';
    while (fs_find_files_on(fs_id, parent, cred, &token, 16, &count,
                            names, attrs) == 0 && count > 0)
    {
        for (i = 0; i < count; i++)
        {
            char cand[PVFS_PATH_MAX];
            if (!ofs_enc_hidden_name(names[i]))
                continue;
            if (strstr(names[i], base) == NULL)
                continue;
            if (strcmp(parent, "/") == 0)
                _snprintf(cand, sizeof(cand), "/%s", names[i]);
            else
                _snprintf(cand, sizeof(cand), "%s/%s", parent, names[i]);
            cand[sizeof(cand) - 1] = '\0';
            if (!object_authenticates(fs_id, cand, cred))
                continue;
            if (strstr(names[i], ".ofs-bak.") != NULL && bak[0] == '\0')
                strncpy(bak, cand, sizeof(bak) - 1);
            if (strstr(names[i], ".ofs-tmp.") != NULL && tmp[0] == '\0')
                strncpy(tmp, cand, sizeof(tmp) - 1);
        }
        if (count < 16)
            break;
    }
    free(names[0]);

    /* Prefer the staged object: it is the version the writer finished. */
    if (tmp[0] != '\0')
    {
        if (named)
            fs_remove_on(fs_id, (char *) fs_path, cred);
        if (fs_rename_on(fs_id, tmp, (char *) fs_path, cred) == 0 &&
            object_authenticates(fs_id, fs_path, cred))
            return 0;
    }
    if (bak[0] != '\0')
    {
        if (fs_lookup_on(fs_id, (char *) fs_path, cred, &ref.handle) == 0)
            fs_remove_on(fs_id, (char *) fs_path, cred);
        if (fs_rename_on(fs_id, bak, (char *) fs_path, cred) == 0 &&
            object_authenticates(fs_id, fs_path, cred))
            return 0;
    }
    return named ? 0 : -PVFS_EIO;
}

int ofs_enc_plaintext_blocked(PVFS_fs_id fs_id, const char *fs_path,
                              PVFS_credential *cred)
{
    char parent[PVFS_PATH_MAX], kek[OFS_ENC_KEK_ID_MAX + 1];
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    int ret;

    ret = fs_geteattr_on(fs_id, (char *) fs_path, cred, OFS_ENC_XATTR_NAME,
                         hbuf, sizeof(hbuf), &hlen);
    if (ret == 0)
        return 0;
    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return 0;
    if (ofs_enc_dir_policy(fs_id, parent, cred, kek, sizeof(kek)) != 0)
        return 1;
    return kek[0] != '\0';
}

int ofs_enc_seal_created(PVFS_fs_id fs_id, const char *fs_path,
                         PVFS_object_ref ref, PVFS_credential *cred,
                         struct ofs_enc_file *ef)
{
    unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
    PINT_enc_header hdr;
    PINT_enc_ctx ctx;
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    uint32_t cs;

    if (ef == NULL || !ef->encrypted)
        return 0;
    cs = ef->chunk_size ? ef->chunk_size : PINT_ENC_DEFAULT_CHUNK_SIZE;
    if (ofs_enc_load_kek(ef->kek_id, kek) != 0)
        return -PVFS_EACCES;
    PINT_enc_oid_from_handle((uint32_t) ref.fs_id, (uint64_t) ref.handle, oid);
    memset(&ctx, 0, sizeof(ctx));
    if (PINT_enc_ctx_create(&ctx, oid, 0, cs, kek, ef->kek_id, &hdr)
        != OFS_ENC_OK)
    {
        OPENSSL_cleanse(kek, sizeof(kek));
        return -PVFS_EIO;
    }
    OPENSSL_cleanse(kek, sizeof(kek));
    PINT_enc_ctx_cleanse(&ctx);
    if (PINT_enc_header_encode(&hdr, hbuf, sizeof(hbuf), &hlen) != OFS_ENC_OK)
        return -PVFS_EIO;
    if (fault_hit("seal") || set_header_ref(ref, cred, hbuf) != 0)
        return -PVFS_EIO;
    if (!object_authenticates(fs_id, fs_path, cred))
        return -PVFS_EIO;
    ef->plain_size = 0;
    ef->chunk_size = cs;
    ef->dirty = 0;
    return 0;
}

int ofs_enc_flush(PVFS_fs_id fs_id, const char *fs_path,
                  PVFS_object_ref *ref, PVFS_credential *cred,
                  struct ofs_enc_file *ef)
{
    unsigned char kek[OFS_ENC_KEK_LEN];
    uint32_t cs;
    int ret;

    if (ef == NULL || !ef->dirty)
        return 0;
    if (ref == NULL)
        return -PVFS_EINVAL;
    cs = ef->chunk_size ? ef->chunk_size : PINT_ENC_DEFAULT_CHUNK_SIZE;
    if (ef->cache == NULL && cache_load(*ref, cred, ef) != 0)
        return -PVFS_EIO;
    if (ef->kek_id[0] == '\0')
    {
        if (ofs_enc_load_kek(NULL, kek) != 0)
            return -PVFS_EACCES;
        PINT_enc_kek_default_id(kek, ef->kek_id);
    }
    else if (ofs_enc_load_kek(ef->kek_id, kek) != 0)
        return -PVFS_EACCES;

    ret = publish_rewrite(fs_id, fs_path, ref, cred, ef->cache, ef->plain_size,
                          cs, kek, ef->kek_id);
    OPENSSL_cleanse(kek, sizeof(kek));
    if (ret != 0)
        return ret;
    ef->dirty = 0;
    return 0;
}

int ofs_enc_truncate(PVFS_fs_id fs_id, const char *fs_path,
                     PVFS_object_ref *ref, PVFS_credential *cred,
                     struct ofs_enc_file *ef, uint64_t new_size)
{
    int ret;

    if (!ef->encrypted)
        return -PVFS_EINVAL;
    if (new_size == ef->plain_size && !ef->dirty)
        return 0;

    ret = cache_load(*ref, cred, ef);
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
