/*
 * ofs_nfs_ffi.c - thin C shim between the Rust loopback NFSv3 daemon and libpvfs2.
 *
 * Every function here is blocking and is only called from the daemon's
 * bounded blocking pool (never from a tokio async worker).  Handles and
 * file system ids are passed as plain integers; errors are returned as
 * negative errno values.
 *
 * Credentials: the daemon is a trusted client host (like pvfs2-client-core).
 * It signs per-user credentials in-process with the host client key using
 * the crypto-agile envelope (PINT_sig_*), instead of fork/exec of
 * pvfs2-gencred per request.  uid 0 / gid 0 are refused here as a last line
 * of defence (the Rust identity map also refuses them).
 */
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/stat.h>
#include <limits.h>

#include <openssl/evp.h>
#include <openssl/pem.h>
#include <openssl/x509.h>
#include <openssl/bio.h>

#include "pvfs2.h"
#include "pvfs2-util.h"
#include "pvfs2-request.h"

#ifndef OFS_FFI_NO_SECURITY
#include "pint-crypto-agile.h"
#endif
#include "pint-crypto-enc.h"

#define OFS_NAME_MAX 256

static int ofs_plain_size(const void *cred, int32_t fs, uint64_t h, uint64_t *out);
static int ofs_rewrite(const void *cred, int32_t fs, uint64_t parent, uint64_t h,
                       const unsigned char *plain, uint64_t len);
static int ofs_inherit_policy(const void *cred, int32_t fs, uint64_t parent, uint64_t child);
static int ofs_same_dir_policy(const void *cred, int32_t fs, uint64_t a, uint64_t b);
static int ofs_read_plain(const void *cred, int32_t fs, uint64_t h, uint64_t offset,
                          void *buf, uint64_t len, uint64_t *done);
static int ofs_write_plain(const void *cred, int32_t fs, uint64_t h, uint64_t offset,
                           const void *buf, uint64_t len, uint64_t *done);

/* Buffers libpvfs2 returns (readdir arrays etc.) come from its own
 * allocator (PINT_malloc, which adds a header) and must be released with
 * it, never with libc free(). */
extern void PINT_free2(void *mem);

typedef struct ofs_stat {
    int32_t  type;      /* 1 file, 2 dir, 3 symlink, 0 other */
    uint32_t uid;
    uint32_t gid;
    uint32_t perms;
    uint64_t size;
    uint64_t mtime;
    uint64_t ctime;
    uint64_t atime;
} ofs_stat_t;

typedef struct ofs_dirent {
    char     name[OFS_NAME_MAX + 1];
    int32_t  type;
    int32_t  err;
    uint64_t handle;
    uint64_t size;
    uint64_t mtime;
} ofs_dirent_t;

static int to_errno(int ret)
{
    if (ret >= 0) return ret;
    int e = PVFS_get_errno_mapping(-ret);
    if (e <= 0 || e > 4095) e = EIO;
    return -e;
}

static int map_type(PVFS_ds_type t)
{
    switch (t) {
    case PVFS_TYPE_METAFILE:  return 1;
    case PVFS_TYPE_DIRECTORY: return 2;
    case PVFS_TYPE_SYMLINK:   return 3;
    default:                  return 0;
    }
}

static PVFS_object_ref mkref(int32_t fs, uint64_t h)
{
    PVFS_object_ref r;
    memset(&r, 0, sizeof(r));
    r.fs_id = fs;
    r.handle = (PVFS_handle) h;
    return r;
}

/* only the fields the mask/type say are valid are heap-owned */
static void free_sys_attr_strings(PVFS_sys_attr *a)
{
    PVFS_util_release_sys_attr(a);
}

int ofs_init(int32_t *fs_id_out)
{
    int ret = PVFS_util_init_defaults();
    if (ret < 0) return to_errno(ret);
    ret = PVFS_util_get_default_fsid(fs_id_out);
    return to_errno(ret);
}

void ofs_finalize(void)
{
    PVFS_sys_finalize();
}

/* --------------------------------------------------------------------- */
/* credentials                                                            */
/* --------------------------------------------------------------------- */

void ofs_cred_free(void *p)
{
    PVFS_credential *c = (PVFS_credential *) p;
    if (!c) return;
    free(c->group_array);
    free(c->issuer);
    free(c->signature);
    free(c->certificate.buf);
    free(c);
}

/* Load a PEM X.509 user certificate into the credential (pki mode). */
static int load_user_cert(PVFS_credential *c, const char *certpath, char *err, size_t errlen)
{
    FILE *f;
    X509 *cert = NULL;
    unsigned char *der = NULL;
    int len;

    f = fopen(certpath, "rb");
    if (!f) {
        snprintf(err, errlen, "cannot open client certificate: %s", strerror(errno));
        return -1;
    }
    cert = PEM_read_X509(f, NULL, NULL, NULL);
    fclose(f);
    if (!cert) {
        snprintf(err, errlen, "cannot parse client certificate");
        return -1;
    }
    len = i2d_X509(cert, &der);
    X509_free(cert);
    if (len <= 0 || !der) {
        snprintf(err, errlen, "cannot encode client certificate");
        return -1;
    }
    c->certificate.buf = (PVFS_cert_data) der;
    c->certificate.buf_size = len;
    return 0;
}

/* Returns a heap credential for uid/gid valid for ttl seconds.
 * keypath: sign in-process with this client key (key and pki modes).
 * certpath: attach this user certificate (pki mode); userid/gid become
 *   PVFS_UID_MAX / PVFS_GID_MAX so the server maps the certificate subject.
 * issuer_host: "C:<host>" alias (NULL: hostname).
 * sigalg: algorithm name, or NULL/"auto" to pick from the key type.
 * ttl 0 means already expired (negative tests).
 * No key and no certificate: unsigned credential (security=none).
 * On error returns NULL and writes a message into err. */
void *ofs_cred_new(uint32_t uid, uint32_t gid, uint32_t ttl,
                   const char *keypath, const char *certpath,
                   const char *issuer_host, const char *sigalg,
                   char *err, size_t errlen)
{
    PVFS_credential *c;
    char host[256];
    int pki = certpath && certpath[0];

    if (!pki && (uid == 0 || gid == 0)) {
        snprintf(err, errlen, "refusing to issue a credential for uid/gid 0");
        return NULL;
    }
    c = calloc(1, sizeof(*c));
    if (!c) { snprintf(err, errlen, "out of memory"); return NULL; }
    c->userid = pki ? PVFS_UID_MAX : uid;
    c->num_groups = 1;
    c->group_array = calloc(1, sizeof(PVFS_gid));
    c->issuer = calloc(PVFS_SYS_LIMIT_ISSUER + 1, 1);
    if (!c->group_array || !c->issuer) goto oom;
    c->group_array[0] = pki ? PVFS_GID_MAX : gid;
    if (issuer_host && issuer_host[0]) {
        snprintf(c->issuer, PVFS_SYS_LIMIT_ISSUER, "C:%.120s", issuer_host);
    } else {
        gethostname(host, sizeof(host) - 1);
        host[sizeof(host) - 1] = '\0';
        snprintf(c->issuer, PVFS_SYS_LIMIT_ISSUER, "C:%.120s", host);
    }
    /* ttl 0 is the expired-credential negative test */
    c->timeout = (PVFS_time) (ttl == 0 ? (time(NULL) - 5) : (time(NULL) + ttl));

    if (pki) {
        if (load_user_cert(c, certpath, err, errlen) != 0) goto fail;
    }

#ifndef OFS_FFI_NO_SECURITY
    if (keypath && keypath[0]) {
        FILE *f;
        struct stat st;
        EVP_PKEY *key = NULL;
        PINT_sig_seg segs[PINT_SIG_MAX_PAYLOAD_SEGS];
        PINT_sig_cred_fields fields;
        unsigned char *canon = NULL;
        uint32_t sig_len = 0;
        int alg, preferred = 0, nsegs, ret;

        f = fopen(keypath, "rb");
        if (!f) { snprintf(err, errlen, "cannot open client key: %s", strerror(errno)); goto fail; }
        if (fstat(fileno(f), &st) == 0 && (st.st_mode & (S_IRWXG | S_IRWXO))) {
            fclose(f);
            snprintf(err, errlen, "client key must not be group/other accessible");
            goto fail;
        }
        key = PEM_read_PrivateKey(f, NULL, NULL, NULL);
        fclose(f);
        if (!key) { snprintf(err, errlen, "cannot parse client key"); goto fail; }
        if (sigalg && sigalg[0] && strcmp(sigalg, "auto") != 0) {
            preferred = PINT_sig_alg_from_name(sigalg);
            if (preferred <= 0) {
                EVP_PKEY_free(key);
                snprintf(err, errlen, "unknown signing algorithm '%s'", sigalg);
                goto fail;
            }
        }
        alg = PINT_sig_alg_for_key(key, preferred);
        if (alg <= 0) { EVP_PKEY_free(key); snprintf(err, errlen, "client key cannot sign: %s", PINT_sig_strerror(alg)); goto fail; }
        c->signature = malloc(PVFS_SYS_LIMIT_SIGNATURE);
        if (!c->signature) { EVP_PKEY_free(key); goto oom; }
        fields.userid = c->userid;
        fields.num_groups = c->num_groups;
        fields.groups = (const uint32_t *) c->group_array;
        fields.issuer = c->issuer;
        fields.timeout = (uint64_t) c->timeout;
        nsegs = PINT_sig_cred_payload(&fields, alg == PINT_SIG_ALG_LEGACY_RSA_SHA1, segs, &canon);
        if (nsegs <= 0) { EVP_PKEY_free(key); snprintf(err, errlen, "cannot encode credential"); goto fail; }
        ret = PINT_sig_sign(PINT_SIG_CTX_CREDENTIAL, alg, key, segs, nsegs,
                            (unsigned char *) c->signature, PVFS_SYS_LIMIT_SIGNATURE, &sig_len);
        PINT_sig_payload_free(canon);
        EVP_PKEY_free(key);
        if (ret != PINT_SIG_OK) { snprintf(err, errlen, "credential signing failed: %s", PINT_sig_strerror(ret)); goto fail; }
        c->sig_size = sig_len;
    } else if (pki) {
        snprintf(err, errlen, "pki mode requires a client key to sign the credential");
        goto fail;
    }
#else
    (void) keypath;
    (void) sigalg;
    if (pki) {
        snprintf(err, errlen, "this build cannot attach certificate credentials");
        goto fail;
    }
#endif
    return c;
oom:
    snprintf(err, errlen, "out of memory");
fail:
    ofs_cred_free(c);
    return NULL;
}

uint64_t ofs_cred_timeout(const void *p)
{
    return p ? (uint64_t) ((const PVFS_credential *) p)->timeout : 0;
}

/* Owner ids to stamp on new objects. PKI credentials carry UID_MAX so the
 * server maps the certificate subject; key and none credentials carry the
 * configured uid/gid. */
void ofs_cred_ids(const void *p, uint32_t *uid, uint32_t *gid)
{
    const PVFS_credential *c = (const PVFS_credential *) p;
    *uid = c ? (uint32_t) c->userid : 0;
    *gid = (c && c->group_array) ? (uint32_t) c->group_array[0] : 0;
}

/* --------------------------------------------------------------------- */
/* namespace                                                              */
/* --------------------------------------------------------------------- */

int ofs_lookup_root(const void *cred, int32_t fs, uint64_t *out)
{
    PVFS_sysresp_lookup resp;
    memset(&resp, 0, sizeof(resp));
    int ret = PVFS_sys_lookup(fs, "/", (const PVFS_credential *) cred, &resp,
                              PVFS2_LOOKUP_LINK_NO_FOLLOW, NULL);
    if (ret < 0) return to_errno(ret);
    *out = resp.ref.handle;
    return 0;
}

int ofs_stat(const void *cred, int32_t fs, uint64_t h, int want_size, ofs_stat_t *out)
{
    PVFS_sysresp_getattr resp;
    uint32_t mask = PVFS_ATTR_SYS_COMMON_ALL;
    int ret;
    if (want_size) mask |= PVFS_ATTR_SYS_SIZE;
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_getattr(mkref(fs, h), mask, (const PVFS_credential *) cred, &resp, NULL);
    if (ret < 0) return to_errno(ret);
    memset(out, 0, sizeof(*out));
    out->type = map_type(resp.attr.objtype);
    out->uid = resp.attr.owner;
    out->gid = resp.attr.group;
    out->perms = resp.attr.perms;
    out->size = (resp.attr.mask & PVFS_ATTR_SYS_SIZE) ? (uint64_t) resp.attr.size : 0;
    /* Encrypted objects report plaintext size, not the on-disk ciphertext size. */
    if (want_size && out->type == 1) {
        uint64_t psz = 0;
        if (ofs_plain_size(cred, fs, h, &psz) == 0)
            out->size = psz;
    }
    out->mtime = resp.attr.mtime;
    out->ctime = resp.attr.ctime;
    out->atime = resp.attr.atime;
    free_sys_attr_strings(&resp.attr);
    return 0;
}

/* Resolve exactly ONE path segment below parent without following a
 * symlink.  The caller walks segment by segment and rejects symlinks, so
 * no symlink anywhere in a bucket/key path is ever traversed. */
int ofs_lookup1(const void *cred, int32_t fs, uint64_t parent, const char *name,
                uint64_t *out_handle, ofs_stat_t *out_st)
{
    PVFS_sysresp_lookup resp;
    int ret;
    if (!name || !name[0] || strchr(name, '/') || !strcmp(name, ".") || !strcmp(name, ".."))
        return -EINVAL;
    if (strlen(name) > OFS_NAME_MAX) return -ENAMETOOLONG;
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_ref_lookup(fs, (char *) name, mkref(fs, parent),
                              (const PVFS_credential *) cred, &resp,
                              PVFS2_LOOKUP_LINK_NO_FOLLOW, NULL);
    if (ret < 0) return to_errno(ret);
    *out_handle = resp.ref.handle;
    return ofs_stat(cred, fs, resp.ref.handle, 0, out_st);
}

static PVFS_sys_attr mkattr(uint32_t uid, uint32_t gid, uint32_t mode)
{
    PVFS_sys_attr a;
    memset(&a, 0, sizeof(a));
    a.owner = uid;
    a.group = gid;
    a.perms = mode & 0777; /* OrangeFS rejects setuid/setgid/sticky bits */
    a.atime = a.mtime = a.ctime = (PVFS_time) time(NULL);
    a.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    return a;
}

int ofs_create(const void *cred, int32_t fs, uint64_t parent, const char *name,
               uint32_t uid, uint32_t gid, uint32_t mode, uint64_t *out)
{
    PVFS_sysresp_create resp;
    memset(&resp, 0, sizeof(resp));
    int ret = PVFS_sys_create((char *) name, mkref(fs, parent), mkattr(uid, gid, mode),
                              (const PVFS_credential *) cred, NULL, &resp, NULL, NULL);
    if (ret < 0) return to_errno(ret);
    *out = resp.ref.handle;
    /* A directory policy encrypts every new file, including an empty one. */
    return ofs_rewrite(cred, fs, parent, resp.ref.handle, NULL, 0);
}

int ofs_mkdir(const void *cred, int32_t fs, uint64_t parent, const char *name,
              uint32_t uid, uint32_t gid, uint32_t mode, uint64_t *out)
{
    PVFS_sysresp_mkdir resp;
    memset(&resp, 0, sizeof(resp));
    int ret = PVFS_sys_mkdir((char *) name, mkref(fs, parent), mkattr(uid, gid, mode),
                             (const PVFS_credential *) cred, &resp, NULL);
    if (ret < 0) return to_errno(ret);
    *out = resp.ref.handle;
    return ofs_inherit_policy(cred, fs, parent, resp.ref.handle);
}

int ofs_remove(const void *cred, int32_t fs, uint64_t parent, const char *name)
{
    return to_errno(PVFS_sys_remove((char *) name, mkref(fs, parent),
                                    (const PVFS_credential *) cred, NULL));
}

int ofs_rename(const void *cred, int32_t fs, uint64_t oldp, const char *oldname,
               uint64_t newp, const char *newname)
{
    int same = ofs_same_dir_policy(cred, fs, oldp, newp);
    int ret;
    /* A rename is allowed only when both directories have the same
     * effective policy (both none, or the same KEK id). Cross-policy
     * moves, including whole directories, fail with EXDEV so clients
     * can fall back to copy-then-delete. */
    if (same < 0) return same;
    if (same == 0) return -EXDEV;
    ret = PVFS_sys_rename((char *) oldname, mkref(fs, oldp), (char *) newname,
                          mkref(fs, newp), (const PVFS_credential *) cred, NULL);
    return to_errno(ret);
}

/* --------------------------------------------------------------------- */
/* data                                                                   */
/* --------------------------------------------------------------------- */

int ofs_io(const void *cred, int32_t fs, uint64_t h, int is_write, uint64_t offset,
           void *buf, uint64_t len, uint64_t *done)
{
    *done = 0;
    if (len == 0) return 0;
    if (is_write)
        return ofs_write_plain(cred, fs, h, offset, buf, len, done);
    return ofs_read_plain(cred, fs, h, offset, buf, len, done);
}

/* Reads up to max entries (with type/size/mtime) starting at *token.
 * *out is malloc'd (free with ofs_free); *token is updated, and set to
 * UINT64_MAX when the directory is exhausted. */
int ofs_readdir(const void *cred, int32_t fs, uint64_t dir, uint64_t *token,
                int32_t max, ofs_dirent_t **out, uint32_t *count)
{
    PVFS_sysresp_readdirplus resp;
    uint32_t i;
    int ret;
    *out = NULL;
    *count = 0;
    if (max <= 0 || max > PVFS_SYS_LIMIT_DIRENT_COUNT_READDIRPLUS)
        max = PVFS_SYS_LIMIT_DIRENT_COUNT_READDIRPLUS;
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_readdirplus(mkref(fs, dir),
                               *token == 0 ? PVFS_ITERATE_START : (PVFS_ds_position) *token,
                               max, (const PVFS_credential *) cred,
                               PVFS_ATTR_SYS_COMMON_ALL | PVFS_ATTR_SYS_SIZE, &resp, NULL);
    if (ret < 0) return to_errno(ret);
    if (resp.pvfs_dirent_outcount > 0) {
        *out = calloc(resp.pvfs_dirent_outcount, sizeof(ofs_dirent_t));
        if (!*out) ret = -ENOMEM;
    }
    for (i = 0; i < resp.pvfs_dirent_outcount; i++) {
        if (*out) {
            ofs_dirent_t *d = &(*out)[i];
            snprintf(d->name, sizeof(d->name), "%s", resp.dirent_array[i].d_name);
            d->handle = resp.dirent_array[i].handle;
            d->err = resp.stat_err_array ? resp.stat_err_array[i] : 0;
            if (resp.attr_array && d->err == 0) {
                d->type = map_type(resp.attr_array[i].objtype);
                d->size = (resp.attr_array[i].mask & PVFS_ATTR_SYS_SIZE) ? (uint64_t) resp.attr_array[i].size : 0;
                d->mtime = resp.attr_array[i].mtime;
            }
        }
        if (resp.attr_array) free_sys_attr_strings(&resp.attr_array[i]);
    }
    if (ret == 0) *count = resp.pvfs_dirent_outcount;
    if (resp.pvfs_dirent_outcount == 0 || resp.token == PVFS_ITERATE_END)
        *token = UINT64_MAX;
    else
        *token = (uint64_t) resp.token;
    if (resp.dirent_array) PINT_free2(resp.dirent_array);
    if (resp.stat_err_array) PINT_free2(resp.stat_err_array);
    if (resp.attr_array) PINT_free2(resp.attr_array);
    return ret;
}

void ofs_free(void *p) { free(p); }


/* ---------------------------------------------------------------------
 * attributes / links / space (added for the NFSv3 daemon)
 * -------------------------------------------------------------------- */

int ofs_setattr(const void *cred, int32_t fs, uint64_t h, uint32_t mask,
                uint32_t mode, uint32_t uid, uint32_t gid,
                uint64_t atime, uint64_t mtime)
{
    PVFS_sys_attr a;
    memset(&a, 0, sizeof(a));
    a.mask = mask & (PVFS_ATTR_SYS_PERM | PVFS_ATTR_SYS_UID | PVFS_ATTR_SYS_GID |
                     PVFS_ATTR_SYS_ATIME | PVFS_ATTR_SYS_ATIME_SET |
                     PVFS_ATTR_SYS_MTIME | PVFS_ATTR_SYS_MTIME_SET);
    a.perms = mode & 07777;
    a.owner = uid;
    a.group = gid;
    a.atime = (PVFS_time) atime;
    a.mtime = (PVFS_time) mtime;
    if (!a.mask) return 0;
    return to_errno(PVFS_sys_setattr(mkref(fs, h), a, (const PVFS_credential *) cred, NULL));
}

int ofs_truncate(const void *cred, int32_t fs, uint64_t h, uint64_t size)
{
    unsigned char *plain = NULL;
    uint64_t cur = 0, keep;
    int ret = ofs_plain_size(cred, fs, h, &cur);
    if (ret == -ENOENT) {
        return to_errno(PVFS_sys_truncate(mkref(fs, h), (PVFS_size) size,
                                          (const PVFS_credential *) cred, NULL));
    } else if (ret < 0) {
        return ret;
    }
    keep = size < cur ? size : cur;
    if (keep) {
        uint64_t got = 0;
        plain = malloc((size_t) size);
        if (!plain) return -ENOMEM;
        memset(plain, 0, (size_t) size);
        ret = ofs_read_plain(cred, fs, h, 0, plain, keep, &got);
        if (ret < 0) { free(plain); return ret; }
    } else if (size) {
        plain = calloc(1, (size_t) size);
        if (!plain) return -ENOMEM;
    }
    ret = ofs_rewrite(cred, fs, 0, h, plain, size);
    free(plain);
    return ret;
}

int ofs_symlink(const void *cred, int32_t fs, uint64_t parent, const char *name,
                const char *target, uint32_t uid, uint32_t gid, uint64_t *out)
{
    PVFS_sysresp_symlink resp;
    memset(&resp, 0, sizeof(resp));
    int ret = PVFS_sys_symlink((char *) name, mkref(fs, parent), (char *) target,
                               mkattr(uid, gid, 0777), (const PVFS_credential *) cred,
                               &resp, NULL);
    if (ret < 0) return to_errno(ret);
    *out = resp.ref.handle;
    return 0;
}

/* Reads a symlink target (never follows it). */
int ofs_readlink(const void *cred, int32_t fs, uint64_t h, char *buf, size_t buflen)
{
    PVFS_sysresp_getattr resp;
    int ret;
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_getattr(mkref(fs, h), PVFS_ATTR_SYS_COMMON_ALL | PVFS_ATTR_SYS_LNK_TARGET,
                           (const PVFS_credential *) cred, &resp, NULL);
    if (ret < 0) return to_errno(ret);
    if (resp.attr.objtype != PVFS_TYPE_SYMLINK || !resp.attr.link_target) {
        free_sys_attr_strings(&resp.attr);
        return -EINVAL;
    }
    snprintf(buf, buflen, "%s", resp.attr.link_target);
    free_sys_attr_strings(&resp.attr);
    return 0;
}

int ofs_statfs(const void *cred, int32_t fs, uint64_t *total, uint64_t *avail)
{
    PVFS_sysresp_statfs resp;
    memset(&resp, 0, sizeof(resp));
    int ret = PVFS_sys_statfs(fs, (const PVFS_credential *) cred, &resp, NULL);
    if (ret < 0) return to_errno(ret);
    *total = (uint64_t) resp.statfs_buf.bytes_total;
    *avail = (uint64_t) resp.statfs_buf.bytes_available;
    return 0;
}

/* Resolve the file system named by a local path in the pvfs2tab file
 * (PVFS2TAB_FILE). */
int ofs_resolve(const char *local_path, int32_t *fs_out)
{
    char fs_path[PVFS_NAME_MAX + 1];
    PVFS_fs_id fs = 0;
    int ret = PVFS_util_resolve(local_path, &fs, fs_path, sizeof(fs_path));
    if (ret < 0) return to_errno(ret);
    *fs_out = fs;
    return 0;
}

/* Mask bits exported to Rust so it does not depend on header values. */
uint32_t ofs_attr_perm_mask(void)  { return PVFS_ATTR_SYS_PERM; }
uint32_t ofs_attr_uid_mask(void)   { return PVFS_ATTR_SYS_UID; }
uint32_t ofs_attr_gid_mask(void)   { return PVFS_ATTR_SYS_GID; }
uint32_t ofs_attr_atime_mask(void) { return PVFS_ATTR_SYS_ATIME | PVFS_ATTR_SYS_ATIME_SET; }
uint32_t ofs_attr_mtime_mask(void) { return PVFS_ATTR_SYS_MTIME | PVFS_ATTR_SYS_MTIME_SET; }

/* --------------------------------------------------------------------- */
/* client-side object encryption (OFS-ENC-v1) and directory policy        */
/* --------------------------------------------------------------------- */

static char g_kek_ring[PATH_MAX];
static char g_kek_file[PATH_MAX];

void ofs_enc_configure(const char *kek_ring, const char *kek_file)
{
    g_kek_ring[0] = g_kek_file[0] = '\0';
    if (kek_ring && kek_ring[0]) snprintf(g_kek_ring, sizeof(g_kek_ring), "%s", kek_ring);
    if (kek_file && kek_file[0]) snprintf(g_kek_file, sizeof(g_kek_file), "%s", kek_file);
}

static int raw_io(const void *cred, int32_t fs, uint64_t h, int is_write,
                  uint64_t offset, void *buf, uint64_t len, uint64_t *done)
{
    PVFS_Request mem_req;
    PVFS_sysresp_io resp;
    int ret;
    *done = 0;
    if (len == 0) return 0;
    if (len > (uint64_t) INT32_MAX) return -EINVAL;
    ret = PVFS_Request_contiguous((int32_t) len, PVFS_BYTE, &mem_req);
    if (ret < 0) return to_errno(ret);
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_io(mkref(fs, h), PVFS_BYTE, (PVFS_offset) offset, buf, mem_req,
                      (const PVFS_credential *) cred, &resp,
                      is_write ? PVFS_IO_WRITE : PVFS_IO_READ, NULL);
    PVFS_Request_free(&mem_req);
    if (ret < 0) return to_errno(ret);
    *done = (uint64_t) resp.total_completed;
    return 0;
}

static int get_xattr(const void *cred, int32_t fs, uint64_t h, const char *name,
                     char *val, size_t vallen, size_t *outlen)
{
    PVFS_ds_keyval k, v;
    int ret;
    k.buffer = (void *) name;
    k.buffer_sz = (int32_t) strlen(name) + 1;
    k.read_sz = 0;
    v.buffer = val;
    v.buffer_sz = (int32_t) vallen;
    v.read_sz = 0;
    ret = PVFS_sys_geteattr(mkref(fs, h), (const PVFS_credential *) cred, &k, &v, NULL);
    if (ret < 0) return ret;
    if (outlen) *outlen = (size_t) v.read_sz;
    if (v.read_sz >= 0 && (size_t) v.read_sz < vallen) val[v.read_sz] = '\0';
    return 0;
}

static int set_xattr(const void *cred, int32_t fs, uint64_t h, const char *name, const char *val)
{
    PVFS_ds_keyval k, v;
    k.buffer = (void *) name;
    k.buffer_sz = (int32_t) strlen(name) + 1;
    v.buffer = (void *) val;
    v.buffer_sz = (int32_t) strlen(val) + 1;
    return PVFS_sys_seteattr(mkref(fs, h), (const PVFS_credential *) cred, &k, &v, 0, NULL);
}

static int del_xattr(const void *cred, int32_t fs, uint64_t h, const char *name)
{
    PVFS_ds_keyval k;
    k.buffer = (void *) name;
    k.buffer_sz = (int32_t) strlen(name) + 1;
    return PVFS_sys_deleattr(mkref(fs, h), (const PVFS_credential *) cred, &k, NULL);
}

/* 1 found, 0 none, -errno error. Malformed policy is an error (fail closed). */
static int get_policy(const void *cred, int32_t fs, uint64_t dir, PINT_enc_policy *pol)
{
    char val[OFS_ENC_POLICY_MAX + 2];
    size_t n = 0;
    int ret;
    if (!dir) return 0;
    ret = get_xattr(cred, fs, dir, OFS_ENC_POLICY_XATTR, val, sizeof(val), &n);
    if (ret == -PVFS_ENOENT || ret == -PVFS_ENODATA) return 0;
    if (ret < 0) return to_errno(ret);
    if (PINT_enc_policy_decode(val, n, pol) != OFS_ENC_OK) return -EIO;
    return 1;
}

static int get_header(const void *cred, int32_t fs, uint64_t h, PINT_enc_header *hdr)
{
    char val[OFS_ENC_HDR_MAX + 2];
    size_t n = 0;
    int ret = get_xattr(cred, fs, h, OFS_ENC_XATTR_NAME, val, sizeof(val), &n);
    if (ret == -PVFS_ENOENT || ret == -PVFS_ENODATA) return 0;
    if (ret < 0) return to_errno(ret);
    if (PINT_enc_header_decode(val, n, hdr) != OFS_ENC_OK) return -EIO;
    return 1;
}

static int kek_for(const char *kek_id, unsigned char kek[OFS_ENC_KEK_LEN])
{
    char id[OFS_ENC_KEK_ID_MAX + 1];
    if (g_kek_ring[0] && PINT_enc_kek_ring_lookup(g_kek_ring, kek_id, kek) == OFS_ENC_OK)
        return 0;
    if (g_kek_file[0] && PINT_enc_kek_load(g_kek_file, kek) == OFS_ENC_OK) {
        PINT_enc_kek_default_id(kek, id);
        if (strcmp(id, kek_id) == 0) return 0;
    }
    return -EACCES;
}

static int ofs_plain_size(const void *cred, int32_t fs, uint64_t h, uint64_t *out)
{
    PINT_enc_header hdr;
    int r = get_header(cred, fs, h, &hdr);
    if (r < 0) return r;
    if (r == 1) { *out = hdr.plaintext_size; return 0; }
    return -ENOENT; /* caller keeps the getattr size */
}

static int load_plain(const void *cred, int32_t fs, uint64_t h,
                      unsigned char **out, uint64_t *outlen)
{
    PINT_enc_header hdr;
    int r = get_header(cred, fs, h, &hdr);
    *out = NULL;
    *outlen = 0;
    if (r < 0) return r;
    if (r == 0) {
        ofs_stat_t st;
        uint64_t got = 0;
        int ret = ofs_stat(cred, fs, h, 1, &st);
        /* ofs_stat calls ofs_plain_size; for plaintext that returns ENOENT and size stays disk size */
        if (ret < 0) return ret;
        *outlen = st.size;
        if (st.size == 0) return 0;
        *out = malloc((size_t) st.size);
        if (!*out) return -ENOMEM;
        ret = raw_io(cred, fs, h, 0, 0, *out, st.size, &got);
        if (ret < 0) { free(*out); *out = NULL; return ret; }
        *outlen = got;
        return 0;
    } else {
        unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
        PINT_enc_ctx ctx;
        uint64_t n, i, disk;
        unsigned char *ct;
        memset(&ctx, 0, sizeof(ctx));
        if (kek_for(hdr.kek_id, kek) != 0) return -EACCES;
        PINT_enc_oid_from_handle((uint32_t) fs, h, oid);
        if (PINT_enc_ctx_open(&ctx, oid, kek, &hdr) != OFS_ENC_OK) return -EACCES;
        *outlen = hdr.plaintext_size;
        if (hdr.plaintext_size == 0) { PINT_enc_ctx_cleanse(&ctx); return 0; }
        *out = malloc((size_t) hdr.plaintext_size);
        disk = PINT_enc_disk_size(hdr.plaintext_size, hdr.chunk_size);
        ct = malloc((size_t) disk);
        if (!*out || !ct) { free(*out); free(ct); PINT_enc_ctx_cleanse(&ctx); return -ENOMEM; }
        {
            uint64_t got = 0;
            int ret = raw_io(cred, fs, h, 0, 0, ct, disk, &got);
            if (ret < 0 || got != disk) { free(*out); free(ct); PINT_enc_ctx_cleanse(&ctx); return ret < 0 ? ret : -EIO; }
        }
        n = PINT_enc_chunk_count(hdr.plaintext_size, hdr.chunk_size);
        for (i = 0; i < n; i++) {
            uint32_t pl = PINT_enc_chunk_plain_len(hdr.plaintext_size, hdr.chunk_size, i);
            if (PINT_enc_decrypt_chunk(&ctx, i, ct + i * (hdr.chunk_size + OFS_ENC_TAG_LEN),
                                       pl + OFS_ENC_TAG_LEN, *out + i * hdr.chunk_size) != OFS_ENC_OK) {
                free(*out); free(ct); PINT_enc_ctx_cleanse(&ctx); return -EIO;
            }
        }
        free(ct);
        PINT_enc_ctx_cleanse(&ctx);
        return 0;
    }
}

static int ofs_rewrite(const void *cred, int32_t fs, uint64_t parent, uint64_t h,
                       const unsigned char *plain, uint64_t len)
{
    PINT_enc_policy pol;
    PINT_enc_header old;
    int haspol = get_policy(cred, fs, parent, &pol);
    int hasold = get_header(cred, fs, h, &old);
    int encrypt = 0;
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    uint32_t cs = PINT_ENC_DEFAULT_CHUNK_SIZE;
    unsigned char kek[OFS_ENC_KEK_LEN];

    if (haspol < 0) return haspol;
    if (hasold < 0) return hasold;
    if (haspol == 1) {
        encrypt = 1;
        snprintf(kek_id, sizeof(kek_id), "%s", pol.kek_id);
        cs = pol.chunk_size;
    } else if (hasold == 1 && parent == 0) {
        /* rewrite in place (truncate/write) keeps the object's current key */
        encrypt = 1;
        snprintf(kek_id, sizeof(kek_id), "%s", old.kek_id);
        cs = old.chunk_size;
    }
    if (!encrypt) {
        uint64_t done = 0;
        int ret;
        if (hasold == 1) del_xattr(cred, fs, h, OFS_ENC_XATTR_NAME);
        ret = PVFS_sys_truncate(mkref(fs, h), 0, (const PVFS_credential *) cred, NULL);
        if (ret < 0) return to_errno(ret);
        if (len == 0) return 0;
        ret = raw_io(cred, fs, h, 1, 0, (void *) plain, len, &done);
        if (ret < 0) return ret;
        return done == len ? 0 : -EIO;
    }
    if (kek_for(kek_id, kek) != 0) return -EACCES;
    {
        unsigned char oid[OFS_ENC_OID_LEN];
        PINT_enc_ctx ctx;
        PINT_enc_header hdr;
        char hbuf[OFS_ENC_HDR_MAX];
        size_t hl = 0;
        uint64_t n, i, disk, done = 0;
        unsigned char *ct;
        int ret;
        memset(&ctx, 0, sizeof(ctx));
        PINT_enc_oid_from_handle((uint32_t) fs, h, oid);
        if (PINT_enc_ctx_create(&ctx, oid, len, cs, kek, kek_id, &hdr) != OFS_ENC_OK)
            return -EIO;
        disk = PINT_enc_disk_size(len, cs);
        ct = disk ? malloc((size_t) disk) : NULL;
        if (disk && !ct) { PINT_enc_ctx_cleanse(&ctx); return -ENOMEM; }
        n = PINT_enc_chunk_count(len, cs);
        for (i = 0; i < n; i++) {
            uint32_t pl = PINT_enc_chunk_plain_len(len, cs, i);
            if (PINT_enc_encrypt_chunk(&ctx, i, plain + i * cs, pl,
                                       ct + i * (cs + OFS_ENC_TAG_LEN)) != OFS_ENC_OK) {
                free(ct); PINT_enc_ctx_cleanse(&ctx); return -EIO;
            }
        }
        del_xattr(cred, fs, h, OFS_ENC_XATTR_NAME);
        ret = PVFS_sys_truncate(mkref(fs, h), 0, (const PVFS_credential *) cred, NULL);
        if (ret < 0) { free(ct); PINT_enc_ctx_cleanse(&ctx); return to_errno(ret); }
        if (disk) {
            ret = raw_io(cred, fs, h, 1, 0, ct, disk, &done);
            free(ct);
            if (ret < 0 || done != disk) { PINT_enc_ctx_cleanse(&ctx); return ret < 0 ? ret : -EIO; }
        }
        if (PINT_enc_header_encode(&hdr, hbuf, sizeof(hbuf), &hl) != OFS_ENC_OK) {
            PINT_enc_ctx_cleanse(&ctx); return -EIO;
        }
        ret = set_xattr(cred, fs, h, OFS_ENC_XATTR_NAME, hbuf);
        PINT_enc_ctx_cleanse(&ctx);
        return ret < 0 ? to_errno(ret) : 0;
    }
}

static int ofs_read_plain(const void *cred, int32_t fs, uint64_t h, uint64_t offset,
                          void *buf, uint64_t len, uint64_t *done)
{
    PINT_enc_header hdr;
    int r = get_header(cred, fs, h, &hdr);
    if (r < 0) return r;
    if (r == 0) return raw_io(cred, fs, h, 0, offset, buf, len, done);
    {
        unsigned char *plain = NULL;
        uint64_t psz = 0, n;
        int ret = load_plain(cred, fs, h, &plain, &psz);
        if (ret < 0) return ret;
        if (offset >= psz) { free(plain); *done = 0; return 0; }
        n = psz - offset;
        if (n > len) n = len;
        memcpy(buf, plain + offset, (size_t) n);
        free(plain);
        *done = n;
        return 0;
    }
}

static int ofs_write_plain(const void *cred, int32_t fs, uint64_t h, uint64_t offset,
                           const void *buf, uint64_t len, uint64_t *done)
{
    PINT_enc_header hdr;
    int has = get_header(cred, fs, h, &hdr);
    if (has < 0) return has;
    if (has == 0) {
        /* Plaintext objects are written in place. Rewriting the whole
         * file on every NFS WRITE is unnecessary and overflows the
         * Darwin server flow path once the object grows. */
        return raw_io(cred, fs, h, 1, offset, (void *) buf, len, done);
    }
    {
        unsigned char *plain = NULL;
        uint64_t cur = 0, need;
        int ret = load_plain(cred, fs, h, &plain, &cur);
        if (ret < 0) return ret;
        need = offset + len;
        if (need < offset) { free(plain); return -EINVAL; }
        if (need > cur) {
            unsigned char *nbuf = realloc(plain, (size_t) need);
            if (!nbuf) { free(plain); return -ENOMEM; }
            if (need > cur) memset(nbuf + cur, 0, (size_t) (need - cur));
            plain = nbuf;
            cur = need;
        }
        memcpy(plain + offset, buf, (size_t) len);
        ret = ofs_rewrite(cred, fs, 0, h, plain, cur);
        free(plain);
        if (ret < 0) return ret;
        *done = len;
        return 0;
    }
}

static int ofs_inherit_policy(const void *cred, int32_t fs, uint64_t parent, uint64_t child)
{
    PINT_enc_policy pol;
    char buf[OFS_ENC_POLICY_MAX + 1];
    int r = get_policy(cred, fs, parent, &pol);
    if (r < 0) return r;
    if (r == 0) return 0;
    if (PINT_enc_policy_encode(&pol, buf, sizeof(buf), NULL) != OFS_ENC_OK) return -EIO;
    r = set_xattr(cred, fs, child, OFS_ENC_POLICY_XATTR, buf);
    return r < 0 ? to_errno(r) : 0;
}

/* 1 same policy, 0 different, -errno on error. Both none, or the same KEK id. */
static int ofs_same_dir_policy(const void *cred, int32_t fs, uint64_t a, uint64_t b)
{
    PINT_enc_policy pa, pb;
    int ra, rb;
    if (a == b) return 1;
    ra = get_policy(cred, fs, a, &pa);
    rb = get_policy(cred, fs, b, &pb);
    if (ra < 0) return ra;
    if (rb < 0) return rb;
    if (ra == 0 && rb == 0) return 1;
    if (ra == 1 && rb == 1 && strcmp(pa.kek_id, pb.kek_id) == 0) return 1;
    return 0;
}
