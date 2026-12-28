/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * pvfs2-enc: opt-in client-side encrypted objects (format OFS-ENC-v1, see
 * src/common/security/pint-crypto-enc.h).  Data is encrypted on the client
 * before it is written, so OrangeFS servers only ever store ciphertext;
 * reads decrypt only the 64 KiB chunks that cover the requested range.
 *
 *   pvfs2-enc put  [--kek-file K [--kek-id ID]] [--kek-ring R] <local> <ofs>
 *   pvfs2-enc get  [--kek-file K] [--kek-ring R] [--offset N] [--length N]
 *                  <ofs path> <local|->
 *   pvfs2-enc info <ofs path>
 *   pvfs2-enc policy set (--kek-id ID | --kek-file K) <ofs dir>
 *   pvfs2-enc policy get|clear <ofs dir>
 *   pvfs2-enc mkdir <ofs dir>
 *
 * Directory policy: when the target directory of "put" carries
 * user.ofs.enc.policy, the file is encrypted with the KEK that policy
 * names, taken from the KEK ring (--kek-ring / $PVFS2_ENC_KEK_RING) or from
 * --kek-file when its key id matches; without that KEK nothing is written
 * (fail closed).  Without a policy, "put" encrypts only when a KEK file is
 * given (--kek-file / $PVFS2_ENC_KEK_FILE) and otherwise stores plaintext.
 * "mkdir" creates a directory that inherits its parent's policy.
 *
 * A KEK file holds 32 raw bytes or 64 hex digits; a KEK ring holds
 * "<kek_id> <64 hex digits>" lines.  KEKs never leave the client.
 */
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <limits.h>
#include <string.h>
#include <errno.h>
#include <sys/types.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <getopt.h>

#include "pvfs2.h"
#include "str-utils.h"
#include "pint-sysint-utils.h"
#include "pvfs2-internal.h"
#include "pint-crypto-enc.h"

#include <openssl/crypto.h>

/* chunks per PVFS I/O call (64 x 64 KiB = 4 MiB of plaintext) */
#define BATCH 64

static PVFS_credential cred;

static void usage(void)
{
    fprintf(stderr,
      "usage: pvfs2-enc put  [--kek-file F [--kek-id ID]] [--kek-ring R] "
      "<local> <ofs-path>\n"
      "       pvfs2-enc get  [--kek-file F] [--kek-ring R] [--offset N] "
      "[--length N] <ofs-path> <local|->\n"
      "       pvfs2-enc info <ofs-path>\n"
      "       pvfs2-enc policy set (--kek-id ID | --kek-file F) <ofs-dir>\n"
      "       pvfs2-enc policy get|clear <ofs-dir>\n"
      "       pvfs2-enc mkdir <ofs-dir>   (inherits the parent's policy)\n"
      "KEK file: 32 raw bytes or 64 hex digits (default $PVFS2_ENC_KEK_FILE)\n"
      "KEK ring: '<kek_id> <64 hex>' lines (default $PVFS2_ENC_KEK_RING)\n");
}

static int perm_warn(const char *path, const char *what)
{
    struct stat st;

    if (stat(path, &st) == 0 && (st.st_mode & (S_IRWXG | S_IRWXO)))
    {
        fprintf(stderr, "pvfs2-enc: warning: %s %s is accessible by "
                "group/other; use mode 0600\n", what, path);
    }
    return 0;
}

/* KEK for kek_id: ring first, then a KEK file whose id matches */
static int kek_for_id(const char *ring, const char *kekfile,
                      const char *kekfile_id, const char *kek_id,
                      unsigned char kek[OFS_ENC_KEK_LEN])
{
    char id[OFS_ENC_KEK_ID_MAX + 1];
    int r;

    if (ring == NULL) ring = getenv("PVFS2_ENC_KEK_RING");
    if (kekfile == NULL) kekfile = getenv("PVFS2_ENC_KEK_FILE");
    if (ring != NULL)
    {
        perm_warn(ring, "KEK ring");
        r = PINT_enc_kek_ring_lookup(ring, kek_id, kek);
        if (r == OFS_ENC_OK)
        {
            return 0;
        }
        if (r != OFS_ENC_ERR_KEK)
        {
            fprintf(stderr, "pvfs2-enc: %s: %s\n", ring,
                    PINT_enc_strerror(r));
            return -1;
        }
    }
    if (kekfile != NULL && PINT_enc_kek_load(kekfile, kek) == OFS_ENC_OK)
    {
        if (kekfile_id)
            snprintf(id, sizeof(id), "%s", kekfile_id);
        else
            PINT_enc_kek_default_id(kek, id);
        if (strcmp(id, kek_id) == 0)
        {
            return 0;
        }
        OPENSSL_cleanse(kek, OFS_ENC_KEK_LEN);
    }
    fprintf(stderr, "pvfs2-enc: KEK '%s' is not in the KEK ring or KEK "
            "file\n", kek_id);
    return -1;
}

static int load_kek(const char *path, unsigned char kek[OFS_ENC_KEK_LEN])
{
    struct stat st;
    int r;

    if (path == NULL)
    {
        path = getenv("PVFS2_ENC_KEK_FILE");
    }
    if (path == NULL)
    {
        fprintf(stderr, "pvfs2-enc: no KEK file (--kek-file or "
                "$PVFS2_ENC_KEK_FILE)\n");
        return -1;
    }
    if (stat(path, &st) == 0 && (st.st_mode & (S_IRWXG | S_IRWXO)))
    {
        fprintf(stderr, "pvfs2-enc: warning: KEK file %s is accessible by "
                "group/other; use mode 0600\n", path);
    }
    r = PINT_enc_kek_load(path, kek);
    if (r)
    {
        fprintf(stderr, "pvfs2-enc: %s: %s\n", path, PINT_enc_strerror(r));
        return -1;
    }
    return 0;
}

/* resolve a path; *exists says whether the object is there */
static int resolve(const char *user_path, PVFS_fs_id *fs_id, char *ofs_path,
                   PVFS_object_ref *ref, int *exists)
{
    PVFS_sysresp_lookup lk;
    int ret;

    ret = PVFS_util_resolve(user_path, fs_id, ofs_path, PVFS_NAME_MAX);
    if (ret < 0)
    {
        fprintf(stderr, "pvfs2-enc: %s is not on an OrangeFS file system\n",
                user_path);
        return -1;
    }
    memset(&lk, 0, sizeof(lk));
    ret = PVFS_sys_lookup(*fs_id, ofs_path, &cred, &lk,
                          PVFS2_LOOKUP_LINK_FOLLOW, NULL);
    if (ret == 0)
    {
        *ref = lk.ref;
        *exists = 1;
        return 0;
    }
    if (ret == -PVFS_ENOENT)
    {
        *exists = 0;
        return 0;
    }
    PVFS_perror("PVFS_sys_lookup", ret);
    return -1;
}

static int create_file(PVFS_fs_id fs_id, char *ofs_path,
                       PVFS_object_ref *ref)
{
    char entry[PVFS_NAME_MAX];
    PVFS_object_ref parent;
    PVFS_sys_attr attr;
    PVFS_sysresp_create rc;
    int ret;

    if (PINT_remove_base_dir(ofs_path, entry, PVFS_NAME_MAX))
    {
        fprintf(stderr, "pvfs2-enc: cannot get entry name of %s\n", ofs_path);
        return -1;
    }
    parent.fs_id = fs_id;
    ret = PINT_lookup_parent(ofs_path, fs_id, &cred, &parent.handle);
    if (ret < 0)
    {
        PVFS_perror("PINT_lookup_parent", ret);
        return -1;
    }
    memset(&attr, 0, sizeof(attr));
    attr.owner = cred.userid;
    attr.group = cred.group_array[0];
    attr.perms = 0600;
    attr.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    memset(&rc, 0, sizeof(rc));
    ret = PVFS_sys_create(entry, parent, attr, &cred, NULL, &rc, NULL, NULL);
    if (ret < 0)
    {
        PVFS_perror("PVFS_sys_create", ret);
        return -1;
    }
    *ref = rc.ref;
    return 0;
}

static int ofs_io(PVFS_object_ref ref, enum PVFS_io_type type, uint64_t off,
                  void *buf, uint64_t len)
{
    PVFS_Request mreq;
    PVFS_sysresp_io resp;
    int ret;

    ret = PVFS_Request_contiguous((int32_t) len, PVFS_BYTE, &mreq);
    if (ret < 0)
    {
        return ret;
    }
    PVFS_util_refresh_credential(&cred);
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_io(ref, PVFS_BYTE, (PVFS_offset) off, buf, mreq, &cred,
                      &resp, type, NULL);
    PVFS_Request_free(&mreq);
    if (ret == 0 && (uint64_t) resp.total_completed != len)
    {
        ret = -PVFS_EIO;
    }
    return ret;
}

static void oid_of(PVFS_object_ref ref, unsigned char oid[OFS_ENC_OID_LEN])
{
    PINT_enc_oid_from_handle((uint32_t) ref.fs_id, (uint64_t) ref.handle,
                             oid);
}

static int get_header(PVFS_object_ref ref, PINT_enc_header *hdr)
{
    char key[] = OFS_ENC_XATTR_NAME;
    char val[OFS_ENC_HDR_MAX + 1];
    PVFS_ds_keyval k, v;
    int ret;

    k.buffer = key; k.buffer_sz = (int32_t) sizeof(key); k.read_sz = 0;
    v.buffer = val; v.buffer_sz = (int32_t) sizeof(val); v.read_sz = 0;
    ret = PVFS_sys_geteattr(ref, &cred, &k, &v, NULL);
    if (ret < 0)
    {
        if (ret == -PVFS_ENOENT || ret == -PVFS_ENODATA)
        {
            fprintf(stderr, "pvfs2-enc: object is not encrypted (no %s)\n",
                    OFS_ENC_XATTR_NAME);
        }
        else
        {
            PVFS_perror("PVFS_sys_geteattr", ret);
        }
        return -1;
    }
    ret = PINT_enc_header_decode(val, (size_t) v.read_sz, hdr);
    if (ret)
    {
        fprintf(stderr, "pvfs2-enc: %s\n", PINT_enc_strerror(ret));
        return -1;
    }
    return 0;
}

static int get_size(PVFS_object_ref ref, uint64_t *size)
{
    PVFS_sysresp_getattr ga;
    int ret;

    memset(&ga, 0, sizeof(ga));
    ret = PVFS_sys_getattr(ref, PVFS_ATTR_SYS_ALL_NOHINT, &cred, &ga, NULL);
    if (ret < 0)
    {
        PVFS_perror("PVFS_sys_getattr", ret);
        return -1;
    }
    if (ga.attr.objtype != PVFS_TYPE_METAFILE)
    {
        fprintf(stderr, "pvfs2-enc: not a regular file\n");
        return -1;
    }
    *size = (uint64_t) ga.attr.size;
    return 0;
}

/* read an xattr; 0 found, 1 absent, -1 error */
static int get_xattr(PVFS_object_ref ref, const char *name, char *val,
                     size_t val_len, size_t *read_len)
{
    char key[64];
    PVFS_ds_keyval k, v;
    int ret;

    snprintf(key, sizeof(key), "%s", name);
    k.buffer = key; k.buffer_sz = (int32_t) strlen(key) + 1; k.read_sz = 0;
    v.buffer = val; v.buffer_sz = (int32_t) val_len; v.read_sz = 0;
    ret = PVFS_sys_geteattr(ref, &cred, &k, &v, NULL);
    if (ret == -PVFS_ENOENT || ret == -PVFS_ENODATA)
    {
        return 1;
    }
    if (ret < 0)
    {
        PVFS_perror("PVFS_sys_geteattr", ret);
        return -1;
    }
    *read_len = (size_t) v.read_sz;
    return 0;
}

static int set_xattr(PVFS_object_ref ref, const char *name, const char *val)
{
    char key[64];
    PVFS_ds_keyval k, v;
    int ret;

    snprintf(key, sizeof(key), "%s", name);
    k.buffer = key; k.buffer_sz = (int32_t) strlen(key) + 1; k.read_sz = 0;
    v.buffer = (void *) val; v.buffer_sz = (int32_t) strlen(val) + 1;
    v.read_sz = 0;
    ret = PVFS_sys_seteattr(ref, &cred, &k, &v, 0, NULL);
    if (ret < 0)
    {
        PVFS_perror("PVFS_sys_seteattr", ret);
        return -1;
    }
    return 0;
}

static int del_xattr(PVFS_object_ref ref, const char *name)
{
    char key[64];
    PVFS_ds_keyval k;
    int ret;

    snprintf(key, sizeof(key), "%s", name);
    k.buffer = key; k.buffer_sz = (int32_t) strlen(key) + 1; k.read_sz = 0;
    ret = PVFS_sys_deleattr(ref, &cred, &k, NULL);
    if (ret < 0 && ret != -PVFS_ENOENT && ret != -PVFS_ENODATA)
    {
        PVFS_perror("PVFS_sys_deleattr", ret);
        return -1;
    }
    return 0;
}

/* directory policy; 0 found, 1 none, -1 error (incl. malformed: a
   policy-aware client never treats a damaged policy as "no policy") */
static int get_policy(PVFS_object_ref dir, PINT_enc_policy *pol)
{
    char val[OFS_ENC_POLICY_MAX + 1];
    size_t rl = 0;
    int r = get_xattr(dir, OFS_ENC_POLICY_XATTR, val, sizeof(val), &rl);

    if (r != 0)
    {
        return r;
    }
    r = PINT_enc_policy_decode(val, rl, pol);
    if (r)
    {
        fprintf(stderr, "pvfs2-enc: %s: %s\n", OFS_ENC_POLICY_XATTR,
                PINT_enc_strerror(r));
        return -1;
    }
    return 0;
}

static int parent_of(PVFS_fs_id fs_id, char *ofs_path, PVFS_object_ref *p)
{
    int ret;

    p->fs_id = fs_id;
    ret = PINT_lookup_parent(ofs_path, fs_id, &cred, &p->handle);
    if (ret < 0)
    {
        PVFS_perror("PINT_lookup_parent", ret);
        return -1;
    }
    return 0;
}

static int do_put(const char *kekfile, const char *kek_id_arg,
                  const char *ring, const char *src, const char *dst)
{
    unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
    char kek_id[OFS_ENC_KEK_ID_MAX + 1], ofs_path[PVFS_NAME_MAX];
    char hbuf[OFS_ENC_HDR_MAX];
    unsigned char *pt = NULL, *ct = NULL;
    PINT_enc_ctx ctx;
    PINT_enc_header hdr;
    PINT_enc_policy pol;
    PVFS_fs_id fs_id;
    PVFS_object_ref ref, parent;
    struct stat st;
    uint64_t ps, n, i;
    size_t hl = 0;
    int fd = -1, exists = 0, ret, rc = 1, encrypt = 1, haspol;

    memset(&ctx, 0, sizeof(ctx));
    memset(kek, 0, sizeof(kek));
    fd = open(src, O_RDONLY);
    if (fd < 0 || fstat(fd, &st) < 0 || !S_ISREG(st.st_mode))
    {
        fprintf(stderr, "pvfs2-enc: %s: %s\n", src,
                fd < 0 ? strerror(errno) : "not a regular file");
        goto out;
    }
    ps = (uint64_t) st.st_size;
    if (resolve(dst, &fs_id, ofs_path, &ref, &exists) ||
        parent_of(fs_id, ofs_path, &parent))
    {
        goto out;
    }

    /* which key: the directory policy wins; fail closed without its KEK */
    haspol = get_policy(parent, &pol);
    if (haspol < 0)
    {
        goto out;
    }
    if (haspol == 0)
    {
        if (kek_for_id(ring, kekfile, kek_id_arg, pol.kek_id, kek))
        {
            fprintf(stderr, "pvfs2-enc: directory policy requires KEK "
                    "'%s'; nothing written\n", pol.kek_id);
            goto out;
        }
        strcpy(kek_id, pol.kek_id);
    }
    else if (kekfile != NULL || getenv("PVFS2_ENC_KEK_FILE") != NULL)
    {
        if (load_kek(kekfile, kek))
        {
            goto out;
        }
        if (kek_id_arg)
        {
            if (!PINT_enc_kek_id_valid(kek_id_arg))
            {
                fprintf(stderr, "pvfs2-enc: invalid --kek-id\n");
                goto out;
            }
            strcpy(kek_id, kek_id_arg);
        }
        else
        {
            PINT_enc_kek_default_id(kek, kek_id);
        }
    }
    else
    {
        encrypt = 0;
    }

    if (!exists && create_file(fs_id, ofs_path, &ref))
    {
        goto out;
    }
    if (exists)
    {
        /* rewrite: same object, new DEK, whole object re-encrypted; drop
           the old header first so no reader pairs it with new bytes */
        if (del_xattr(ref, OFS_ENC_XATTR_NAME))
        {
            goto out;
        }
        ret = PVFS_sys_truncate(ref, 0, &cred, NULL);
        if (ret < 0)
        {
            PVFS_perror("PVFS_sys_truncate", ret);
            goto out;
        }
    }
    oid_of(ref, oid);
    if (encrypt)
    {
        ret = PINT_enc_ctx_create(&ctx, oid, ps, kek, kek_id, &hdr);
        if (ret)
        {
            fprintf(stderr, "pvfs2-enc: %s\n", PINT_enc_strerror(ret));
            goto out;
        }
    }
    pt = malloc((size_t) BATCH * OFS_ENC_CHUNK_SIZE);
    ct = malloc((size_t) BATCH * OFS_ENC_DISK_CHUNK);
    if (!pt || !ct)
    {
        goto out;
    }
    n = PINT_enc_chunk_count(ps);
    for (i = 0; i < n; i += BATCH)
    {
        uint64_t nb = (n - i < BATCH) ? n - i : BATCH, j, want = 0, got = 0;
        uint64_t clen = 0;
        for (j = 0; j < nb; j++)
        {
            want += PINT_enc_chunk_plain_len(ps, i + j);
        }
        while (got < want)
        {
            ssize_t r = pread(fd, pt + got, (size_t) (want - got),
                              (off_t) (i * OFS_ENC_CHUNK_SIZE + got));
            if (r <= 0)
            {
                fprintf(stderr, "pvfs2-enc: read %s failed\n", src);
                goto out;
            }
            got += (uint64_t) r;
        }
        if (!encrypt)
        {
            ret = ofs_io(ref, PVFS_IO_WRITE, i * OFS_ENC_CHUNK_SIZE, pt,
                         want);
            if (ret < 0)
            {
                PVFS_perror("PVFS_sys_write", ret);
                goto out;
            }
            continue;
        }
        for (j = 0; j < nb; j++)
        {
            uint32_t l = PINT_enc_chunk_plain_len(ps, i + j);
            ret = PINT_enc_encrypt_chunk(&ctx, i + j,
                                         pt + j * OFS_ENC_CHUNK_SIZE, l,
                                         ct + clen);
            if (ret)
            {
                fprintf(stderr, "pvfs2-enc: %s\n", PINT_enc_strerror(ret));
                goto out;
            }
            clen += l + OFS_ENC_TAG_LEN;
        }
        ret = ofs_io(ref, PVFS_IO_WRITE, i * OFS_ENC_DISK_CHUNK, ct, clen);
        if (ret < 0)
        {
            PVFS_perror("PVFS_sys_write", ret);
            goto out;
        }
    }
    if (!encrypt)
    {
        printf("stored %llu bytes as plaintext (no encryption policy on the "
               "directory and no KEK file)\n", (unsigned long long) ps);
        rc = 0;
        goto out;
    }
    /* header last: a reader never sees a header for unwritten data */
    ret = PINT_enc_header_encode(&hdr, hbuf, sizeof(hbuf), &hl);
    if (ret || set_xattr(ref, OFS_ENC_XATTR_NAME, hbuf))
    {
        goto out;
    }
    printf("encrypted %llu bytes -> %llu bytes on disk (%llu chunks, "
           "kek %s%s)\n", (unsigned long long) ps,
           (unsigned long long) PINT_enc_disk_size(ps),
           (unsigned long long) n, kek_id,
           haspol == 0 ? ", from directory policy" : "");
    rc = 0;
out:
    if (fd >= 0) close(fd);
    if (pt) { OPENSSL_cleanse(pt, (size_t) BATCH * OFS_ENC_CHUNK_SIZE);
              free(pt); }
    free(ct);
    PINT_enc_ctx_cleanse(&ctx);
    OPENSSL_cleanse(kek, sizeof(kek));
    return rc;
}

static int do_policy(const char *sub, const char *kekfile,
                     const char *kek_id_arg, const char *path)
{
    char ofs_path[PVFS_NAME_MAX], buf[OFS_ENC_POLICY_MAX + 1];
    char id[OFS_ENC_KEK_ID_MAX + 1];
    unsigned char kek[OFS_ENC_KEK_LEN];
    PINT_enc_policy pol;
    PVFS_fs_id fs_id;
    PVFS_object_ref ref;
    PVFS_sysresp_getattr ga;
    int exists = 0, r;

    if (resolve(path, &fs_id, ofs_path, &ref, &exists) || !exists)
    {
        if (!exists) fprintf(stderr, "pvfs2-enc: %s: no such directory\n",
                             path);
        return 1;
    }
    memset(&ga, 0, sizeof(ga));
    if (PVFS_sys_getattr(ref, PVFS_ATTR_SYS_ALL_NOHINT, &cred, &ga, NULL) < 0
        || ga.attr.objtype != PVFS_TYPE_DIRECTORY)
    {
        fprintf(stderr, "pvfs2-enc: %s is not a directory\n", path);
        return 1;
    }
    if (!strcmp(sub, "get"))
    {
        r = get_policy(ref, &pol);
        if (r == 1)
        {
            printf("no encryption policy\n");
            return 0;
        }
        if (r < 0 || PINT_enc_policy_encode(&pol, buf, sizeof(buf), NULL))
        {
            return 1;
        }
        printf("%s\n", buf);
        return 0;
    }
    if (!strcmp(sub, "clear"))
    {
        return del_xattr(ref, OFS_ENC_POLICY_XATTR) ? 1 : 0;
    }
    /* set: --kek-id, or the default id of --kek-file */
    if (kek_id_arg)
    {
        snprintf(id, sizeof(id), "%s", kek_id_arg);
    }
    else if (kekfile && PINT_enc_kek_load(kekfile, kek) == OFS_ENC_OK)
    {
        PINT_enc_kek_default_id(kek, id);
        OPENSSL_cleanse(kek, sizeof(kek));
    }
    else
    {
        fprintf(stderr, "pvfs2-enc: policy set needs --kek-id or a "
                "readable --kek-file\n");
        return 1;
    }
    if (PINT_enc_policy_init(&pol, id) ||
        PINT_enc_policy_encode(&pol, buf, sizeof(buf), NULL))
    {
        fprintf(stderr, "pvfs2-enc: invalid kek id '%s'\n", id);
        return 1;
    }
    if (set_xattr(ref, OFS_ENC_POLICY_XATTR, buf))
    {
        return 1;
    }
    printf("%s\n", buf);
    return 0;
}

static int do_mkdir(const char *path)
{
    char ofs_path[PVFS_NAME_MAX], entry[PVFS_NAME_MAX];
    char buf[OFS_ENC_POLICY_MAX + 1];
    PINT_enc_policy pol;
    PVFS_fs_id fs_id;
    PVFS_object_ref ref, parent;
    PVFS_sys_attr attr;
    PVFS_sysresp_mkdir rm;
    int exists = 0, haspol, ret;

    if (resolve(path, &fs_id, ofs_path, &ref, &exists))
    {
        return 1;
    }
    if (exists)
    {
        fprintf(stderr, "pvfs2-enc: %s exists\n", path);
        return 1;
    }
    if (PINT_remove_base_dir(ofs_path, entry, PVFS_NAME_MAX) ||
        parent_of(fs_id, ofs_path, &parent))
    {
        return 1;
    }
    haspol = get_policy(parent, &pol);
    if (haspol < 0)
    {
        return 1;
    }
    memset(&attr, 0, sizeof(attr));
    attr.owner = cred.userid;
    attr.group = cred.group_array[0];
    attr.perms = 0755;
    attr.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    memset(&rm, 0, sizeof(rm));
    ret = PVFS_sys_mkdir(entry, parent, attr, &cred, &rm, NULL);
    if (ret < 0)
    {
        PVFS_perror("PVFS_sys_mkdir", ret);
        return 1;
    }
    if (haspol == 0)
    {
        if (PINT_enc_policy_encode(&pol, buf, sizeof(buf), NULL) ||
            set_xattr(rm.ref, OFS_ENC_POLICY_XATTR, buf))
        {
            fprintf(stderr, "pvfs2-enc: created %s but could not set the "
                    "inherited policy\n", path);
            return 1;
        }
        printf("created %s (inherited encryption policy, kek %s)\n", path,
               pol.kek_id);
    }
    else
    {
        printf("created %s (no encryption policy)\n", path);
    }
    return 0;
}

static int do_get(const char *kekfile, const char *ring, uint64_t off,
                  int have_len, uint64_t len, const char *src,
                  const char *dst)
{
    unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
    char ofs_path[PVFS_NAME_MAX];
    unsigned char *ct = NULL, *pt = NULL;
    PINT_enc_ctx ctx;
    PINT_enc_header hdr;
    PVFS_fs_id fs_id;
    PVFS_object_ref ref;
    uint64_t disk, first, nch, doff, dlen, i, ps, end;
    int fd = -1, exists = 0, ret, rc = 1, to_stdout;

    memset(&ctx, 0, sizeof(ctx));
    memset(kek, 0, sizeof(kek));
    if (resolve(src, &fs_id, ofs_path, &ref, &exists))
    {
        goto out;
    }
    if (!exists)
    {
        fprintf(stderr, "pvfs2-enc: %s: no such file\n", src);
        goto out;
    }
    if (get_header(ref, &hdr) || get_size(ref, &disk))
    {
        goto out;
    }
    /* KEK named by the header from the ring, else the KEK file as given
       (a wrong key is caught by the authenticated DEK unwrap) */
    if (ring == NULL) ring = getenv("PVFS2_ENC_KEK_RING");
    if (ring == NULL ||
        PINT_enc_kek_ring_lookup(ring, hdr.kek_id, kek) != OFS_ENC_OK)
    {
        if (load_kek(kekfile, kek))
        {
            goto out;
        }
    }
    oid_of(ref, oid);
    ret = PINT_enc_ctx_open(&ctx, oid, kek, &hdr);
    if (ret)
    {
        fprintf(stderr, "pvfs2-enc: %s\n", PINT_enc_strerror(ret));
        goto out;
    }
    ps = hdr.plaintext_size;
    if (disk != PINT_enc_disk_size(ps))
    {
        fprintf(stderr, "pvfs2-enc: %s (object is %llu bytes, header "
                "expects %llu)\n", PINT_enc_strerror(OFS_ENC_ERR_AUTH),
                (unsigned long long) disk,
                (unsigned long long) PINT_enc_disk_size(ps));
        goto out;
    }
    if (!have_len)
    {
        len = off <= ps ? ps - off : 0;
    }
    ret = PINT_enc_range(ps, off, len, &first, &nch, &doff, &dlen);
    if (ret)
    {
        fprintf(stderr, "pvfs2-enc: %s\n", PINT_enc_strerror(ret));
        goto out;
    }
    to_stdout = strcmp(dst, "-") == 0;
    fd = to_stdout ? STDOUT_FILENO :
                     open(dst, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0)
    {
        fprintf(stderr, "pvfs2-enc: %s: %s\n", dst, strerror(errno));
        goto out;
    }
    ct = malloc((size_t) BATCH * OFS_ENC_DISK_CHUNK);
    pt = malloc((size_t) BATCH * OFS_ENC_CHUNK_SIZE);
    if (!ct || !pt)
    {
        goto out;
    }
    end = off + len;
    for (i = first; i < first + nch; i += BATCH)
    {
        uint64_t nb = (first + nch - i < BATCH) ? first + nch - i : BATCH;
        uint64_t clen = 0, plen = 0, j, s, e, w;
        for (j = 0; j < nb; j++)
        {
            clen += PINT_enc_chunk_plain_len(ps, i + j) + OFS_ENC_TAG_LEN;
        }
        ret = ofs_io(ref, PVFS_IO_READ, i * OFS_ENC_DISK_CHUNK, ct, clen);
        if (ret < 0)
        {
            PVFS_perror("PVFS_sys_read", ret);
            goto out;
        }
        clen = 0;
        for (j = 0; j < nb; j++)
        {
            uint32_t l = PINT_enc_chunk_plain_len(ps, i + j);
            ret = PINT_enc_decrypt_chunk(&ctx, i + j, ct + clen,
                                         l + OFS_ENC_TAG_LEN, pt + plen);
            if (ret)
            {
                fprintf(stderr, "pvfs2-enc: chunk %llu: %s\n",
                        (unsigned long long) (i + j),
                        PINT_enc_strerror(ret));
                if (!to_stdout)
                {
                    /* never leave partially released plaintext behind */
                    if (ftruncate(fd, 0)) { /* best effort */ }
                }
                goto out;
            }
            clen += l + OFS_ENC_TAG_LEN;
            plen += l;
        }
        /* slice [off, end) out of this batch's plaintext */
        s = i * OFS_ENC_CHUNK_SIZE;
        e = s + plen;
        if (s < off) s = off;
        if (e > end) e = end;
        for (w = 0; w < e - s; )
        {
            ssize_t r = write(fd, pt + (s - i * OFS_ENC_CHUNK_SIZE) + w,
                              (size_t) (e - s - w));
            if (r <= 0)
            {
                fprintf(stderr, "pvfs2-enc: write %s failed\n", dst);
                goto out;
            }
            w += (uint64_t) r;
        }
    }
    rc = 0;
out:
    if (fd >= 0 && fd != STDOUT_FILENO) close(fd);
    if (pt) { OPENSSL_cleanse(pt, (size_t) BATCH * OFS_ENC_CHUNK_SIZE);
              free(pt); }
    free(ct);
    PINT_enc_ctx_cleanse(&ctx);
    OPENSSL_cleanse(kek, sizeof(kek));
    return rc;
}

static int do_info(const char *path)
{
    char ofs_path[PVFS_NAME_MAX];
    PINT_enc_header hdr;
    PVFS_fs_id fs_id;
    PVFS_object_ref ref;
    uint64_t disk;
    int exists = 0;

    if (resolve(path, &fs_id, ofs_path, &ref, &exists) || !exists ||
        get_header(ref, &hdr) || get_size(ref, &disk))
    {
        return 1;
    }
    printf("format:          %s (AES-256-GCM, %u-byte chunks + %u-byte tag)\n"
           "plaintext size:  %llu\n"
           "stored size:     %llu (%s)\n"
           "chunks:          %llu\n"
           "kek id:          %s\n"
           "object id:       fs %d handle %llu\n",
           OFS_ENC_FORMAT, OFS_ENC_CHUNK_SIZE, OFS_ENC_TAG_LEN,
           (unsigned long long) hdr.plaintext_size,
           (unsigned long long) disk,
           disk == PINT_enc_disk_size(hdr.plaintext_size) ? "consistent" :
           "INCONSISTENT",
           (unsigned long long) PINT_enc_chunk_count(hdr.plaintext_size),
           hdr.kek_id, (int) ref.fs_id, (unsigned long long) ref.handle);
    return 0;
}

int main(int argc, char **argv)
{
    static struct option lo[] = {
        { "kek-file", required_argument, NULL, 'k' },
        { "kek-id",   required_argument, NULL, 'i' },
        { "offset",   required_argument, NULL, 'o' },
        { "length",   required_argument, NULL, 'l' },
        { "kek-ring", required_argument, NULL, 'r' },
        { "help",     no_argument,       NULL, 'h' },
        { NULL, 0, NULL, 0 } };
    const char *kekfile = NULL, *kek_id = NULL, *ring = NULL, *cmd;
    const char *sub = NULL;
    int nargs;
    uint64_t off = 0, len = 0;
    int have_len = 0, ch, ret;

    if (argc < 2)
    {
        usage();
        return 2;
    }
    cmd = argv[1];
    optind = 2;
    if (!strcmp(cmd, "policy"))
    {
        if (argc < 3 || (strcmp(argv[2], "set") && strcmp(argv[2], "get") &&
                         strcmp(argv[2], "clear")))
        {
            usage();
            return 2;
        }
        sub = argv[2];
        optind = 3;
    }
    while ((ch = getopt_long(argc, argv, "k:i:o:l:r:h", lo, NULL)) != -1)
    {
        switch (ch)
        {
            case 'k': kekfile = optarg; break;
            case 'i': kek_id = optarg; break;
            case 'o': off = strtoull(optarg, NULL, 10); break;
            case 'l': len = strtoull(optarg, NULL, 10); have_len = 1; break;
            case 'r': ring = optarg; break;
            default: usage(); return 2;
        }
    }
    nargs = (!strcmp(cmd, "put") || !strcmp(cmd, "get")) ? 2 :
            (!strcmp(cmd, "info") || !strcmp(cmd, "policy") ||
             !strcmp(cmd, "mkdir")) ? 1 : -1;
    if (nargs < 0 || argc - optind != nargs)
    {
        usage();
        return 2;
    }
    ret = PVFS_util_init_defaults();
    if (ret < 0)
    {
        PVFS_perror("PVFS_util_init_defaults", ret);
        return 1;
    }
    ret = PVFS_util_gen_credential_defaults(&cred);
    if (ret < 0)
    {
        PVFS_perror("PVFS_util_gen_credential_defaults", ret);
        PVFS_sys_finalize();
        return 1;
    }
    if (!strcmp(cmd, "put"))
        ret = do_put(kekfile, kek_id, ring, argv[optind], argv[optind + 1]);
    else if (!strcmp(cmd, "get"))
        ret = do_get(kekfile, ring, off, have_len, len, argv[optind],
                     argv[optind + 1]);
    else if (!strcmp(cmd, "policy"))
        ret = do_policy(sub, kekfile, kek_id, argv[optind]);
    else if (!strcmp(cmd, "mkdir"))
        ret = do_mkdir(argv[optind]);
    else
        ret = do_info(argv[optind]);
    PVFS_sys_finalize();
    return ret;
}
