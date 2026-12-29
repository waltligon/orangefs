/*
 * Client-side OFSENC1 encryption for the WinFsp backend.
 * Uses the same header, policy xattr and chunk format as pvfs2-enc.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/crypto.h>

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
    ef->plain_size = new_size;
    ef->chunk_size = cs;
    ef->dirty = 1;
    ef->encrypted = 1;
    return 0;
}

static int sibling_path(const char *fs_path, const char *suffix,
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
        _snprintf(out, out_len, "/.%s%s", base, suffix);
    else
        _snprintf(out, out_len, "%s/.%s%s", parent, base, suffix);
    out[out_len - 1] = '\0';
    return 0;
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

static int copy_ref_bytes(PVFS_object_ref src, PVFS_object_ref dst,
                          uint64_t size, PVFS_credential *cred)
{
    unsigned char buf[64 * 1024];
    uint64_t off = 0;
    int ret;

    ret = PVFS_sys_truncate(dst, 0, cred, NULL);
    if (ret != 0)
        return ret;
    while (off < size)
    {
        size_t chunk = (size - off) > sizeof(buf) ? sizeof(buf)
                                                  : (size_t) (size - off);
        PVFS_size got = 0, wrote = 0;

        ret = fs_io2(PVFS_IO_READ, src, buf, chunk, off, &got, cred);
        if (ret != 0 || got != (PVFS_size) chunk)
            return ret != 0 ? ret : -PVFS_EIO;
        ret = fs_io2(PVFS_IO_WRITE, dst, buf, chunk, off, &wrote, cred);
        if (ret != 0 || wrote != (PVFS_size) chunk)
            return ret != 0 ? ret : -PVFS_EIO;
        off += chunk;
    }
    return 0;
}

static int write_staged(PVFS_fs_id fs_id, const char *path,
                        PVFS_credential *cred, const unsigned char *ct,
                        uint64_t disk, const char *hbuf)
{
    PVFS_object_ref ref;
    PVFS_handle handle = 0;
    PVFS_size wrote = 0;
    int ret;

    fs_remove_on(fs_id, (char *) path, cred);
    ret = fs_create_on(fs_id, (char *) path, cred, &handle, 0600);
    if (ret != 0)
        return ret;
    ref.fs_id = fs_id;
    ref.handle = handle;
    if (disk > 0)
    {
        ret = fs_io2(PVFS_IO_WRITE, ref, (void *) ct, (size_t) disk, 0,
                     &wrote, cred);
        if (ret != 0 || wrote != (PVFS_size) disk)
            return ret != 0 ? ret : -PVFS_EIO;
    }
    return set_header_ref(ref, cred, hbuf);
}

static int header_matches(PVFS_fs_id fs_id, const char *path,
                          PVFS_credential *cred, PVFS_object_ref ref)
{
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    PINT_enc_header hdr;
    uint64_t size = 0;
    int ret;

    ret = fs_geteattr_on(fs_id, (char *) path, cred, OFS_ENC_XATTR_NAME,
                         hbuf, sizeof(hbuf), &hlen);
    if (ret != 0)
        return 0;
    if (PINT_enc_header_decode(hbuf, hlen, &hdr) != OFS_ENC_OK)
        return 0;
    if (object_bytes(ref, cred, &size) != 0)
        return 0;
    return size == PINT_enc_disk_size(hdr.plaintext_size, hdr.chunk_size);
}

static int restore_backup(PVFS_fs_id fs_id, const char *fs_path,
                          const char *bak, PVFS_object_ref ref,
                          PVFS_credential *cred)
{
    PVFS_object_ref bak_ref;
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    uint64_t size = 0;
    int ret;

    ret = ref_of(fs_id, bak, cred, &bak_ref);
    if (ret != 0)
        return ret;
    if (!header_matches(fs_id, bak, cred, bak_ref))
    {
        /* A backup of a file that had no header yet is an empty object. */
        if (object_bytes(bak_ref, cred, &size) != 0 || size != 0)
            return -PVFS_EIO;
    }
    ret = object_bytes(bak_ref, cred, &size);
    if (ret != 0)
        return ret;
    ret = copy_ref_bytes(bak_ref, ref, size, cred);
    if (ret != 0)
        return ret;
    ret = fs_geteattr_on(fs_id, (char *) bak, cred, OFS_ENC_XATTR_NAME,
                         hbuf, sizeof(hbuf), &hlen);
    if (ret == 0)
    {
        ret = set_header_ref(ref, cred, hbuf);
        if (ret != 0)
            return ret;
        return header_matches(fs_id, fs_path, cred, ref) ? 0 : -PVFS_EIO;
    }
    return 0;
}

/* If a previous flush died between the body write and the header write,
   the backup sibling still holds the previous matched object. */
static int enc_recover(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_object_ref ref, PVFS_credential *cred)
{
    char bak[PVFS_PATH_MAX], staged[PVFS_PATH_MAX];
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    PVFS_handle bak_handle = 0;
    int has_hdr;

    if (fs_path == NULL)
        return 0;
    has_hdr = fs_geteattr_on(fs_id, (char *) fs_path, cred, OFS_ENC_XATTR_NAME,
                             hbuf, sizeof(hbuf), &hlen) == 0;
    if (has_hdr && header_matches(fs_id, fs_path, cred, ref))
    {
        if (sibling_path(fs_path, ".ofs-new", staged, sizeof(staged)) == 0)
            fs_remove_on(fs_id, staged, cred);
        if (sibling_path(fs_path, ".ofs-bak", bak, sizeof(bak)) == 0)
            fs_remove_on(fs_id, bak, cred);
        return 0;
    }
    if (sibling_path(fs_path, ".ofs-bak", bak, sizeof(bak)) != 0)
        return has_hdr ? -PVFS_EIO : 0;
    if (fs_lookup_on(fs_id, bak, cred, &bak_handle) != 0)
        return has_hdr ? -PVFS_EIO : 0;
    return restore_backup(fs_id, fs_path, bak, ref, cred);
}

static int enc_stage_and_replace(PVFS_fs_id fs_id, const char *fs_path,
                                 PVFS_object_ref ref, PVFS_credential *cred,
                                 const unsigned char *ct, uint64_t disk,
                                 const char *hbuf)
{
    char bak[PVFS_PATH_MAX], staged[PVFS_PATH_MAX];
    PVFS_object_ref bak_ref;
    char old_hdr[OFS_ENC_HDR_MAX];
    size_t old_hlen = 0;
    uint64_t old_size = 0;
    PVFS_size wrote = 0;
    int ret, had_hdr;

    if (fs_path == NULL ||
        sibling_path(fs_path, ".ofs-bak", bak, sizeof(bak)) != 0 ||
        sibling_path(fs_path, ".ofs-new", staged, sizeof(staged)) != 0)
        return -PVFS_EINVAL;

    ret = enc_recover(fs_id, fs_path, ref, cred);
    if (ret != 0)
        return ret;

    ret = write_staged(fs_id, staged, cred, ct, disk, hbuf);
    if (ret != 0)
    {
        fs_remove_on(fs_id, staged, cred);
        return ret;
    }

    had_hdr = fs_geteattr_on(fs_id, (char *) fs_path, cred, OFS_ENC_XATTR_NAME,
                             old_hdr, sizeof(old_hdr), &old_hlen) == 0;
    ret = object_bytes(ref, cred, &old_size);
    if (ret != 0)
        return ret;

    fs_remove_on(fs_id, bak, cred);
    ret = fs_create_on(fs_id, bak, cred, &bak_ref.handle, 0600);
    if (ret != 0)
        return ret;
    bak_ref.fs_id = fs_id;
    ret = copy_ref_bytes(ref, bak_ref, old_size, cred);
    if (ret == 0 && had_hdr)
        ret = set_header_ref(bak_ref, cred, old_hdr);
    if (ret != 0)
    {
        fs_remove_on(fs_id, bak, cred);
        fs_remove_on(fs_id, staged, cred);
        return ret;
    }

    ret = PVFS_sys_truncate(ref, 0, cred, NULL);
    if (ret == 0 && disk > 0)
        ret = fs_io2(PVFS_IO_WRITE, ref, (void *) ct, (size_t) disk, 0,
                     &wrote, cred);
    if (ret == 0 && disk > 0 && wrote != (PVFS_size) disk)
        ret = -PVFS_EIO;
    if (ret == 0)
        ret = set_header_ref(ref, cred, hbuf);
    if (ret != 0 || !header_matches(fs_id, fs_path, cred, ref))
    {
        restore_backup(fs_id, fs_path, bak, ref, cred);
        return ret != 0 ? ret : -PVFS_EIO;
    }

    fs_remove_on(fs_id, staged, cred);
    fs_remove_on(fs_id, bak, cred);
    return 0;
}

int ofs_enc_flush(PVFS_fs_id fs_id, const char *fs_path,
                  PVFS_object_ref ref, PVFS_credential *cred,
                  struct ofs_enc_file *ef)
{
    unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
    unsigned char *ct = NULL;
    PINT_enc_header hdr;
    PINT_enc_ctx newctx;
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    uint64_t n, i, disk, new_size;
    uint32_t cs;
    int ret;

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
       previous AES-GCM nonce under the same key. Writes only dirty the
       in-memory cache; the object is rewritten once per flush or close. */
    PINT_enc_oid_from_handle((uint32_t) ref.fs_id, (uint64_t) ref.handle, oid);
    memset(&newctx, 0, sizeof(newctx));
    if (PINT_enc_ctx_create(&newctx, oid, new_size, cs, kek, ef->kek_id, &hdr)
        != OFS_ENC_OK)
    {
        OPENSSL_cleanse(kek, sizeof(kek));
        return -PVFS_EIO;
    }

    n = PINT_enc_chunk_count(new_size, cs);
    disk = PINT_enc_disk_size(new_size, cs);
    ct = (unsigned char *) malloc((size_t) (disk ? disk : 1));
    if (ct == NULL)
    {
        PINT_enc_ctx_cleanse(&newctx);
        OPENSSL_cleanse(kek, sizeof(kek));
        return -PVFS_ENOMEM;
    }
    for (i = 0; i < n; i++)
    {
        uint32_t plen = PINT_enc_chunk_plain_len(new_size, cs, i);
        if (PINT_enc_encrypt_chunk(&newctx, i, ef->cache + i * cs, plen,
                                   ct + i * (cs + OFS_ENC_TAG_LEN))
            != OFS_ENC_OK)
        {
            free(ct);
            PINT_enc_ctx_cleanse(&newctx);
            OPENSSL_cleanse(kek, sizeof(kek));
            return -PVFS_EIO;
        }
    }

    if (PINT_enc_header_encode(&hdr, hbuf, sizeof(hbuf), &hlen) != OFS_ENC_OK)
    {
        free(ct);
        PINT_enc_ctx_cleanse(&newctx);
        OPENSSL_cleanse(kek, sizeof(kek));
        return -PVFS_EIO;
    }

    ret = enc_stage_and_replace(fs_id, fs_path, ref, cred, ct, disk, hbuf);
    free(ct);
    if (ret != 0)
    {
        PINT_enc_ctx_cleanse(&newctx);
        OPENSSL_cleanse(kek, sizeof(kek));
        return ret;
    }

    PINT_enc_ctx_cleanse(&ef->ctx);
    ef->ctx = newctx;
    OPENSSL_cleanse(kek, sizeof(kek));
    ef->dirty = 0;
    return 0;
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
