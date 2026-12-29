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
#include <sys/time.h>
#include <unistd.h>
#include <sys/stat.h>
#include <limits.h>
#include <pthread.h>

#include <openssl/evp.h>
#include <openssl/rand.h>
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
static void remember_parent(uint64_t h, uint64_t parent);
static uint64_t parent_of(uint64_t h);
int ofs_commit(const void *cred, int32_t fs, uint64_t h);
static int dirty_size(int32_t fs, uint64_t h, uint64_t *out);
static int dirty_flush_stale(const void *cred);
static int enc_recover(const void *cred, int32_t fs, uint64_t h);
void ofs_drop_dirty(int32_t fs, uint64_t h);
void ofs_set_parent(uint64_t parent);
static pthread_mutex_t g_dirty_lock = PTHREAD_MUTEX_INITIALIZER;

#define OFS_ENC_MAX_PLAIN (256ull * 1024ull * 1024ull)
#define OFS_ENC_LOCK_XATTR "user.ofs.enc.lk"
#define OFS_ENC_STAGE_XATTR "user.ofs.enc.stg"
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
    dirty_flush_stale(cred);
    if (want_size) {
        int rr = enc_recover(cred, fs, h);
        if (rr < 0) return rr;
    }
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
        {
            uint64_t dsz = 0;
            if (dirty_size(fs, h, &dsz)) out->size = dsz;
        }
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
    remember_parent(resp.ref.handle, parent);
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
    remember_parent(resp.ref.handle, parent);
    /* A directory policy encrypts every new file, including an empty one. */
    ret = ofs_rewrite(cred, fs, parent, resp.ref.handle, NULL, 0);
    if (ret < 0) {
        PVFS_sys_remove((char *) name, mkref(fs, parent),
                        (const PVFS_credential *) cred, NULL);
        return ret;
    }
    return 0;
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
    remember_parent(resp.ref.handle, parent);
    return ofs_inherit_policy(cred, fs, parent, resp.ref.handle);
}

int ofs_remove(const void *cred, int32_t fs, uint64_t parent, const char *name)
{
    PVFS_sysresp_lookup resp;
    memset(&resp, 0, sizeof(resp));
    if (PVFS_sys_ref_lookup(fs, (char *) name, mkref(fs, parent),
                            (const PVFS_credential *) cred, &resp,
                            PVFS2_LOOKUP_LINK_NO_FOLLOW, NULL) >= 0)
        ofs_drop_dirty(fs, resp.ref.handle);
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
            if (!strncmp(resp.dirent_array[i].d_name, ".ofs-enc-stg-", 13)) {
                d->name[0] = '\0';
                d->handle = 0;
                continue;
            }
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
    int ret;
    ret = ofs_commit(cred, fs, h);
    if (ret < 0) return ret;
    if (size > OFS_ENC_MAX_PLAIN) return -EFBIG;
    ret = enc_recover(cred, fs, h);
    if (ret < 0) return ret;
    ret = ofs_plain_size(cred, fs, h, &cur);
    if (ret == -ENOENT) {
        if (!parent_of(h)) return -EACCES;
        return to_errno(PVFS_sys_truncate(mkref(fs, h), (PVFS_size) size,
                                          (const PVFS_credential *) cred, NULL));
    } else if (ret < 0) {
        return ret;
    }
    keep = size < cur ? size : cur;
    if (keep) {
        uint64_t got = 0;
        plain = malloc(size ? (size_t) size : 1);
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
    /* Split large transfers. A single multi-megabyte sys_io previously
     * overflowed the Darwin server flow path. */
    if (len > (256u << 10)) {
        uint64_t off = 0;
        while (off < len) {
            uint64_t chunk = len - off;
            uint64_t got = 0;
            if (chunk > (256u << 10)) chunk = 256u << 10;
            ret = raw_io(cred, fs, h, is_write, offset + off,
                         (char *) buf + off, chunk, &got);
            if (ret < 0) return ret;
            *done += got;
            if (got < chunk) break;
            off += got;
        }
        return 0;
    }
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

static int set_xattr_flags(const void *cred, int32_t fs, uint64_t h, const char *name,
                          const char *val, int flags)
{
    PVFS_ds_keyval k, v;
    k.buffer = (void *) name;
    k.buffer_sz = (int32_t) strlen(name) + 1;
    v.buffer = (void *) val;
    v.buffer_sz = (int32_t) strlen(val) + 1;
    return PVFS_sys_seteattr(mkref(fs, h), (const PVFS_credential *) cred, &k, &v, flags, NULL);
}

static int set_xattr(const void *cred, int32_t fs, uint64_t h, const char *name, const char *val)
{
    return set_xattr_flags(cred, fs, h, name, val, 0);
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

static uint64_t g_req_parent;

void ofs_set_parent(uint64_t parent)
{
    g_req_parent = parent;
}

static void remember_parent(uint64_t h, uint64_t parent)
{
    (void) h;
    if (parent) g_req_parent = parent;
}

static uint64_t parent_of(uint64_t h)
{
    (void) h;
    return g_req_parent;
}

static int fault_now(const char *step)
{
#ifdef OFS_ENC_FAULTS
    const char *f = getenv("OFS_ENC_FAULT");
    return f && strcmp(f, step) == 0;
#else
    (void) step;
    return 0;
#endif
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
        if (hdr.plaintext_size > OFS_ENC_MAX_PLAIN) { PINT_enc_ctx_cleanse(&ctx); return -EFBIG; }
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

static int policy_for_handle(const void *cred, int32_t fs, uint64_t parent, uint64_t h,
                             PINT_enc_policy *pol)
{
    uint64_t p = parent ? parent : parent_of(h);
    if (!p) return 0;
    return get_policy(cred, fs, p, pol);
}

static int xattr_text(const void *cred, int32_t fs, uint64_t h, const char *name,
                      char *val, size_t vallen)
{
    size_t n = 0;
    int ret = get_xattr(cred, fs, h, name, val, vallen, &n);
    if (ret == -PVFS_ENOENT || ret == -PVFS_ENODATA) return 0;
    if (ret < 0) return to_errno(ret);
    return 1;
}

static void header_digest(const char *hdr, char out[65])
{
    unsigned char md[32];
    unsigned int n = 0;
    int i;
    if (!hdr || !hdr[0]) { strcpy(out, "-"); return; }
    EVP_Digest(hdr, strlen(hdr), md, &n, EVP_sha256(), NULL);
    for (i = 0; i < 32; i++) sprintf(out + i * 2, "%02x", md[i]);
    out[64] = 0;
}

static int live_header_text(const void *cred, int32_t fs, uint64_t h, char *buf, size_t buflen)
{
    return xattr_text(cred, fs, h, OFS_ENC_XATTR_NAME, buf, buflen);
}

static uint64_t mono_sec(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t) ts.tv_sec;
}

static char g_lock_nonce[40];
static uint64_t g_lock_handle;
static unsigned g_lock_seq;

static int enc_lock(const void *cred, int32_t fs, uint64_t h)
{
    unsigned char rnd[16];
    char token[80], cur[80], seen[80];
    uint64_t seen_at = 0;
    int i;
    if (RAND_bytes(rnd, sizeof(rnd)) != 1) return -EIO;
    for (i = 0; i < 16; i++) sprintf(g_lock_nonce + i * 2, "%02x", rnd[i]);
    g_lock_seq = 1;
    snprintf(token, sizeof(token), "%s:%u", g_lock_nonce, g_lock_seq);
    seen[0] = 0;
    for (i = 0; i < 400; i++) {
        int r = set_xattr_flags(cred, fs, h, OFS_ENC_LOCK_XATTR, token, PVFS_XATTR_CREATE);
        int n;
        if (r >= 0) {
            n = xattr_text(cred, fs, h, OFS_ENC_LOCK_XATTR, cur, sizeof(cur));
            if (n == 1 && strncmp(cur, g_lock_nonce, 32) == 0) {
                g_lock_handle = h;
                return 0;
            }
        }
        n = xattr_text(cred, fs, h, OFS_ENC_LOCK_XATTR, cur, sizeof(cur));
        if (n < 0) return n;
        if (n == 1) {
            if (strcmp(cur, seen) != 0) {
                snprintf(seen, sizeof(seen), "%s", cur);
                seen_at = mono_sec();
            } else if (seen_at && mono_sec() - seen_at >= 60) {
                char again[80];
                int m = xattr_text(cred, fs, h, OFS_ENC_LOCK_XATTR, again, sizeof(again));
                if (m == 1 && strcmp(again, seen) == 0)
                    del_xattr(cred, fs, h, OFS_ENC_LOCK_XATTR);
                seen[0] = 0;
            }
        }
        usleep(20000);
    }
    return -EBUSY;
}

static int enc_renew(const void *cred, int32_t fs, uint64_t h)
{
    char token[80], cur[80];
    int n = xattr_text(cred, fs, h, OFS_ENC_LOCK_XATTR, cur, sizeof(cur));
    if (n != 1 || strncmp(cur, g_lock_nonce, 32) != 0) return -EBUSY;
    g_lock_seq++;
    snprintf(token, sizeof(token), "%s:%u", g_lock_nonce, g_lock_seq);
    return set_xattr(cred, fs, h, OFS_ENC_LOCK_XATTR, token) < 0 ? -EIO : 0;
}

static void enc_unlock(const void *cred, int32_t fs, uint64_t h)
{
    char cur[80];
    int n = xattr_text(cred, fs, h, OFS_ENC_LOCK_XATTR, cur, sizeof(cur));
    if (n == 1 && strncmp(cur, g_lock_nonce, 32) == 0)
        del_xattr(cred, fs, h, OFS_ENC_LOCK_XATTR);
    g_lock_handle = 0;
}

static int copy_object(const void *cred, int32_t fs, uint64_t src, uint64_t dst, uint64_t len)
{
    unsigned char buf[1 << 20];
    uint64_t off = 0;
    while (off < len) {
        uint64_t chunk = len - off, got = 0, done = 0;
        int ret;
        if (chunk > sizeof(buf)) chunk = sizeof(buf);
        ret = raw_io(cred, fs, src, 0, off, buf, chunk, &got);
        if (ret < 0 || got != chunk) return ret < 0 ? ret : -EIO;
        ret = raw_io(cred, fs, dst, 1, off, buf, chunk, &done);
        if (ret < 0 || done != chunk) return ret < 0 ? ret : -EIO;
        off += chunk;
        if (g_lock_handle)
            enc_renew(cred, fs, g_lock_handle);
    }
    return 0;
}

static int enc_verify_as(const void *cred, int32_t fs, uint64_t data_h, uint64_t oid_h)
{
    PINT_enc_header hdr;
    unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
    unsigned char *ct, *plain;
    PINT_enc_ctx ctx;
    uint64_t n, i, ondisk;
    int ret = get_header(cred, fs, data_h, &hdr);
    if (ret < 0) return ret;
    if (ret == 0) return -EIO;
    if (hdr.plaintext_size > OFS_ENC_MAX_PLAIN) return -EFBIG;
    if (kek_for(hdr.kek_id, kek) != 0) return -EACCES;
    memset(&ctx, 0, sizeof(ctx));
    PINT_enc_oid_from_handle((uint32_t) fs, oid_h, oid);
    if (PINT_enc_ctx_open(&ctx, oid, kek, &hdr) != OFS_ENC_OK) return -EACCES;
    ondisk = (uint64_t) hdr.chunk_size + OFS_ENC_TAG_LEN;
    ct = malloc((size_t) ondisk);
    plain = malloc(hdr.chunk_size ? hdr.chunk_size : 1);
    if (!ct || !plain) { free(ct); free(plain); PINT_enc_ctx_cleanse(&ctx); return -ENOMEM; }
    n = PINT_enc_chunk_count(hdr.plaintext_size, hdr.chunk_size);
    for (i = 0; i < n; i++) {
        uint32_t pl = PINT_enc_chunk_plain_len(hdr.plaintext_size, hdr.chunk_size, i);
        uint64_t got = 0;
        ret = raw_io(cred, fs, data_h, 0, i * ondisk, ct, pl + OFS_ENC_TAG_LEN, &got);
        if (ret < 0 || got != pl + OFS_ENC_TAG_LEN) {
            free(ct); free(plain); PINT_enc_ctx_cleanse(&ctx);
            return ret < 0 ? ret : -EIO;
        }
        if (PINT_enc_decrypt_chunk(&ctx, i, ct, pl + OFS_ENC_TAG_LEN, plain) != OFS_ENC_OK) {
            free(ct); free(plain); PINT_enc_ctx_cleanse(&ctx); return -EIO;
        }
    }
    free(ct); free(plain); PINT_enc_ctx_cleanse(&ctx);
    return 0;
}

static int enc_publish(const void *cred, int32_t fs, uint64_t h, uint64_t stage)
{
    PINT_enc_header hdr;
    char hbuf[OFS_ENC_HDR_MAX];
    uint64_t disk;
    int ret = get_header(cred, fs, stage, &hdr);
    if (ret != 1) return ret < 0 ? ret : -EIO;
    disk = PINT_enc_disk_size(hdr.plaintext_size, hdr.chunk_size);
    if (disk) {
        ret = copy_object(cred, fs, stage, h, disk);
        if (ret < 0) return ret;
    }
    if (fault_now("after-copy")) return -EIO;
    if (PINT_enc_header_encode(&hdr, hbuf, sizeof(hbuf), NULL) != OFS_ENC_OK) return -EIO;
    ret = set_xattr(cred, fs, h, OFS_ENC_XATTR_NAME, hbuf);
    if (ret < 0) return to_errno(ret);
    if (fault_now("after-header")) return -EIO;
    ret = PVFS_sys_truncate(mkref(fs, h), (PVFS_size) disk, (const PVFS_credential *) cred, NULL);
    if (ret < 0) return to_errno(ret);
    del_xattr(cred, fs, h, OFS_ENC_STAGE_XATTR);
    return 0;
}

static void enc_drop_named(const void *cred, int32_t fs, uint64_t parent, const char *name)
{
    if (!parent || !name || !name[0]) return;
    PVFS_sys_remove((char *) name, mkref(fs, parent), (const PVFS_credential *) cred, NULL);
}

static int enc_recover_locked(const void *cred, int32_t fs, uint64_t h)
{
    char marker[256], live[OFS_ENC_HDR_MAX + 2], dig[65];
    unsigned long long stage = 0, parent = 0;
    char oldd[65], newd[65], sname[80];
    int n = xattr_text(cred, fs, h, OFS_ENC_STAGE_XATTR, marker, sizeof(marker));
    int lh, ret;
    if (n < 0) return n;
    if (n == 0) return 0;
    if (sscanf(marker, "v1 %llu %llu %64s %64s %79s", &stage, &parent, oldd, newd, sname) != 5)
        return -EIO;
    lh = live_header_text(cred, fs, h, live, sizeof(live));
    if (lh < 0) return lh;
    header_digest(lh == 1 ? live : "", dig);
    if (strcmp(dig, newd) == 0) {
        ret = enc_verify_as(cred, fs, h, h);
        if (ret == 0) {
            del_xattr(cred, fs, h, OFS_ENC_STAGE_XATTR);
            enc_drop_named(cred, fs, parent, sname);
            return 0;
        }
        if (ret == -EACCES || ret == -EAGAIN || ret == -EBUSY) return ret;
    } else if (strcmp(dig, oldd) != 0) {
        del_xattr(cred, fs, h, OFS_ENC_STAGE_XATTR);
        enc_drop_named(cred, fs, parent, sname);
        return 0;
    }
    if (!stage) return -EIO;
    ret = enc_verify_as(cred, fs, (uint64_t) stage, h);
    if (ret == -EACCES || (ret < 0 && ret != -EIO)) return ret;
    if (ret < 0) {
        int live_ok;
        if (lh != 1) return ret;
        live_ok = enc_verify_as(cred, fs, h, h);
        if (live_ok == 0) {
            del_xattr(cred, fs, h, OFS_ENC_STAGE_XATTR);
            return 0;
        }
        return live_ok < 0 ? live_ok : ret;
    }
    ret = enc_publish(cred, fs, h, (uint64_t) stage);
    if (ret == 0) enc_drop_named(cred, fs, parent, sname);
    return ret;
}

static int enc_recover(const void *cred, int32_t fs, uint64_t h)
{
    char marker[256];
    int n = xattr_text(cred, fs, h, OFS_ENC_STAGE_XATTR, marker, sizeof(marker));
    int ret;
    if (n < 0) return n;
    if (n == 0) return 0;
    ret = enc_lock(cred, fs, h);
    if (ret < 0) return ret;
    ret = enc_recover_locked(cred, fs, h);
    enc_unlock(cred, fs, h);
    return ret;
}

static int ofs_rewrite(const void *cred, int32_t fs, uint64_t parent, uint64_t h,
                       const unsigned char *plain, uint64_t len)
{
    PINT_enc_policy pol;
    PINT_enc_header old, hdr;
    int haspol, hasold, encrypt = 0;
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    uint32_t cs = PINT_ENC_DEFAULT_CHUNK_SIZE;
    unsigned char kek[OFS_ENC_KEK_LEN];

    if (len > OFS_ENC_MAX_PLAIN) return -EFBIG;
    if (!parent) parent = parent_of(h);
    haspol = policy_for_handle(cred, fs, parent, h, &pol);
    hasold = get_header(cred, fs, h, &old);
    if (haspol < 0) return haspol;
    if (hasold < 0) return hasold;
    if (haspol == 1) {
        encrypt = 1;
        snprintf(kek_id, sizeof(kek_id), "%s", pol.kek_id);
        cs = pol.chunk_size;
    } else if (hasold == 1) {
        encrypt = 1;
        snprintf(kek_id, sizeof(kek_id), "%s", old.kek_id);
        cs = old.chunk_size;
    }
    if (!encrypt) {
        uint64_t done = 0;
        int ret;
        if (!parent) return -EIO;
        ret = PVFS_sys_truncate(mkref(fs, h), 0, (const PVFS_credential *) cred, NULL);
        if (ret < 0) return to_errno(ret);
        if (len == 0) return 0;
        ret = raw_io(cred, fs, h, 1, 0, (void *) plain, len, &done);
        if (ret < 0) return ret;
        return done == len ? 0 : -EIO;
    }
    if (kek_for(kek_id, kek) != 0) return -EACCES;
    if (!parent) return -EIO;
    if (len == 0 && hasold == 0) {
        unsigned char oid[OFS_ENC_OID_LEN];
        PINT_enc_ctx ctx;
        char hbuf[OFS_ENC_HDR_MAX];
        int sr;
        memset(&ctx, 0, sizeof(ctx));
        PINT_enc_oid_from_handle((uint32_t) fs, h, oid);
        if (PINT_enc_ctx_create(&ctx, oid, 0, cs, kek, kek_id, &hdr) != OFS_ENC_OK) return -EIO;
        if (PINT_enc_header_encode(&hdr, hbuf, sizeof(hbuf), NULL) != OFS_ENC_OK) {
            PINT_enc_ctx_cleanse(&ctx);
            return -EIO;
        }
        sr = set_xattr(cred, fs, h, OFS_ENC_XATTR_NAME, hbuf);
        PINT_enc_ctx_cleanse(&ctx);
        return sr < 0 ? to_errno(sr) : 0;
    }
    {
        unsigned char oid[OFS_ENC_OID_LEN], rnd[8];
        PINT_enc_ctx ctx;
        char hbuf[OFS_ENC_HDR_MAX], oldbuf[OFS_ENC_HDR_MAX + 2];
        char stage_name[80], marker[256], oldd[65], newd[65];
        uint64_t n, i, disk, stage = 0;
        unsigned char *ct = NULL;
        uint32_t uid = 0, gid = 0;
        int ret;
        PVFS_sysresp_create resp;

        ret = enc_lock(cred, fs, h);
        if (ret < 0) return ret;
        ret = enc_recover_locked(cred, fs, h);
        if (ret < 0) { enc_unlock(cred, fs, h); return ret; }

        memset(&ctx, 0, sizeof(ctx));
        PINT_enc_oid_from_handle((uint32_t) fs, h, oid);
        if (PINT_enc_ctx_create(&ctx, oid, len, cs, kek, kek_id, &hdr) != OFS_ENC_OK) {
            enc_unlock(cred, fs, h); return -EIO;
        }
        disk = PINT_enc_disk_size(len, cs);
        if (disk) {
            ct = malloc((size_t) disk);
            if (!ct) { PINT_enc_ctx_cleanse(&ctx); enc_unlock(cred, fs, h); return -ENOMEM; }
        }
        n = PINT_enc_chunk_count(len, cs);
        for (i = 0; i < n; i++) {
            uint32_t pl = PINT_enc_chunk_plain_len(len, cs, i);
            if (PINT_enc_encrypt_chunk(&ctx, i, plain + i * cs, pl,
                                       ct + i * (cs + OFS_ENC_TAG_LEN)) != OFS_ENC_OK) {
                free(ct); PINT_enc_ctx_cleanse(&ctx); enc_unlock(cred, fs, h); return -EIO;
            }
        }
        if (RAND_bytes(rnd, sizeof(rnd)) != 1) {
            free(ct); PINT_enc_ctx_cleanse(&ctx); enc_unlock(cred, fs, h); return -EIO;
        }
        snprintf(stage_name, sizeof(stage_name), ".ofs-enc-stg-%llu-%02x%02x%02x%02x",
                 (unsigned long long) h, rnd[0], rnd[1], rnd[2], rnd[3]);
        ofs_cred_ids(cred, &uid, &gid);
        if (uid == 0 || uid == PVFS_UID_MAX) uid = 1;
        if (gid == 0 || gid == PVFS_GID_MAX) gid = 1;
        memset(&resp, 0, sizeof(resp));
        ret = PVFS_sys_create(stage_name, mkref(fs, parent), mkattr(uid, gid, 0600),
                              (const PVFS_credential *) cred, NULL, &resp, NULL, NULL);
        if (ret < 0) {
            free(ct); PINT_enc_ctx_cleanse(&ctx); enc_unlock(cred, fs, h); return to_errno(ret);
        }
        stage = resp.ref.handle;
        if (disk) {
            uint64_t done = 0;
            ret = raw_io(cred, fs, stage, 1, 0, ct, disk, &done);
            free(ct); ct = NULL;
            if (ret < 0 || done != disk) {
                PINT_enc_ctx_cleanse(&ctx);
                enc_drop_named(cred, fs, parent, stage_name);
                enc_unlock(cred, fs, h);
                return ret < 0 ? ret : -EIO;
            }
        }
        if (PINT_enc_header_encode(&hdr, hbuf, sizeof(hbuf), NULL) != OFS_ENC_OK) {
            PINT_enc_ctx_cleanse(&ctx); enc_drop_named(cred, fs, parent, stage_name);
            enc_unlock(cred, fs, h); return -EIO;
        }
        PINT_enc_ctx_cleanse(&ctx);
        ret = set_xattr(cred, fs, stage, OFS_ENC_XATTR_NAME, hbuf);
        if (ret < 0) {
            enc_drop_named(cred, fs, parent, stage_name);
            enc_unlock(cred, fs, h); return to_errno(ret);
        }
        ret = enc_verify_as(cred, fs, stage, h);
        if (ret < 0) {
            enc_drop_named(cred, fs, parent, stage_name);
            enc_unlock(cred, fs, h); return ret;
        }
        if (fault_now("after-stage")) {
            enc_drop_named(cred, fs, parent, stage_name);
            enc_unlock(cred, fs, h); return -EIO;
        }
        if (live_header_text(cred, fs, h, oldbuf, sizeof(oldbuf)) == 1)
            header_digest(oldbuf, oldd);
        else
            header_digest("", oldd);
        header_digest(hbuf, newd);
        snprintf(marker, sizeof(marker), "v1 %llu %llu %s %s %s",
                 (unsigned long long) stage, (unsigned long long) parent, oldd, newd, stage_name);
        ret = set_xattr(cred, fs, h, OFS_ENC_STAGE_XATTR, marker);
        if (ret < 0) {
            enc_drop_named(cred, fs, parent, stage_name);
            enc_unlock(cred, fs, h); return to_errno(ret);
        }
        ret = enc_publish(cred, fs, h, stage);
        if (ret == 0) enc_drop_named(cred, fs, parent, stage_name);
        enc_unlock(cred, fs, h);
        return ret;
    }
}

#define DIRTY_SLOTS 64
#define DIRTY_BUDGET (512ull * 1024ull * 1024ull)
struct dirty_range { uint64_t off, len; unsigned char *bytes; struct dirty_range *next; };
struct dirty_file {
    int used;
    int32_t fs;
    uint64_t h;
    unsigned char *plain;
    uint64_t len;
    char base[65];
    struct dirty_range *ranges;
    time_t touched;
};
static struct dirty_file g_dirty[DIRTY_SLOTS];
static uint64_t g_dirty_bytes;

static struct dirty_file *dirty_find(int32_t fs, uint64_t h)
{
    int i;
    for (i = 0; i < DIRTY_SLOTS; i++)
        if (g_dirty[i].used && g_dirty[i].fs == fs && g_dirty[i].h == h)
            return &g_dirty[i];
    return NULL;
}

static void dirty_free_ranges(struct dirty_file *d)
{
    struct dirty_range *r = d->ranges;
    while (r) {
        struct dirty_range *n = r->next;
        free(r->bytes);
        free(r);
        r = n;
    }
    d->ranges = NULL;
}

static int dirty_size(int32_t fs, uint64_t h, uint64_t *out)
{
    struct dirty_file *d;
    int found = 0;
    pthread_mutex_lock(&g_dirty_lock);
    d = dirty_find(fs, h);
    if (d) { *out = d->len; found = 1; }
    pthread_mutex_unlock(&g_dirty_lock);
    return found;
}

static int dirty_flush_locked(const void *cred, struct dirty_file *d)
{
    char live[OFS_ENC_HDR_MAX + 2], dig[65];
    int ret, lh;
    if (!d || !d->used) return 0;
    ret = enc_lock(cred, d->fs, d->h);
    if (ret < 0) return ret;
    ret = enc_recover_locked(cred, d->fs, d->h);
    if (ret < 0) { enc_unlock(cred, d->fs, d->h); return ret; }
    lh = live_header_text(cred, d->fs, d->h, live, sizeof(live));
    header_digest(lh == 1 ? live : "", dig);
    if (d->base[0] && strcmp(dig, d->base) != 0) {
        unsigned char *fresh = NULL;
        uint64_t flen = 0;
        struct dirty_range *r;
        enc_unlock(cred, d->fs, d->h);
        ret = load_plain(cred, d->fs, d->h, &fresh, &flen);
        if (ret < 0) return ret;
        for (r = d->ranges; r; r = r->next) {
            if (r->off + r->len > OFS_ENC_MAX_PLAIN) { free(fresh); return -EFBIG; }
            if (r->off + r->len > flen) {
                unsigned char *nb = realloc(fresh, (size_t) (r->off + r->len));
                if (!nb) { free(fresh); return -ENOMEM; }
                memset(nb + flen, 0, (size_t) (r->off + r->len - flen));
                fresh = nb;
                flen = r->off + r->len;
            }
            memcpy(fresh + r->off, r->bytes, (size_t) r->len);
        }
        free(d->plain);
        d->plain = fresh;
        d->len = flen;
    } else {
        enc_unlock(cred, d->fs, d->h);
    }
    ret = ofs_rewrite(cred, d->fs, parent_of(d->h), d->h, d->plain, d->len);
    if (ret == 0) {
        if (g_dirty_bytes >= d->len) g_dirty_bytes -= d->len;
        dirty_free_ranges(d);
        free(d->plain);
        memset(d, 0, sizeof(*d));
    }
    return ret;
}

static int dirty_flush_stale(const void *cred)
{
    int i, ret = 0;
    time_t now = time(NULL);
    pthread_mutex_lock(&g_dirty_lock);
    for (i = 0; i < DIRTY_SLOTS; i++) {
        if (g_dirty[i].used && now - g_dirty[i].touched >= 1) {
            int r = dirty_flush_locked(cred, &g_dirty[i]);
            if (r < 0) ret = r;
        }
    }
    pthread_mutex_unlock(&g_dirty_lock);
    return ret;
}

int ofs_commit(const void *cred, int32_t fs, uint64_t h)
{
    struct dirty_file *d;
    int ret = 0;
    pthread_mutex_lock(&g_dirty_lock);
    d = dirty_find(fs, h);
    if (d) ret = dirty_flush_locked(cred, d);
    pthread_mutex_unlock(&g_dirty_lock);
    return ret;
}

void ofs_drop_dirty(int32_t fs, uint64_t h)
{
    struct dirty_file *d;
    pthread_mutex_lock(&g_dirty_lock);
    d = dirty_find(fs, h);
    if (d) {
        if (g_dirty_bytes >= d->len) g_dirty_bytes -= d->len;
        dirty_free_ranges(d);
        free(d->plain);
        memset(d, 0, sizeof(*d));
    }
    pthread_mutex_unlock(&g_dirty_lock);
}

static int ofs_read_plain(const void *cred, int32_t fs, uint64_t h, uint64_t offset,
                          void *buf, uint64_t len, uint64_t *done)
{
    PINT_enc_header hdr;
    char before[OFS_ENC_HDR_MAX + 2], after[OFS_ENC_HDR_MAX + 2];
    int r, attempt;
    dirty_flush_stale(cred);
    pthread_mutex_lock(&g_dirty_lock);
    {
        struct dirty_file *d = dirty_find(fs, h);
        if (d) {
            uint64_t n;
            if (offset >= d->len) { pthread_mutex_unlock(&g_dirty_lock); *done = 0; return 0; }
            n = d->len - offset;
            if (n > len) n = len;
            memcpy(buf, d->plain + offset, (size_t) n);
            *done = n;
            pthread_mutex_unlock(&g_dirty_lock);
            return 0;
        }
    }
    pthread_mutex_unlock(&g_dirty_lock);

    r = enc_recover(cred, fs, h);
    if (r < 0) return r;
    for (attempt = 0; attempt < 3; attempt++) {
        int hb = live_header_text(cred, fs, h, before, sizeof(before));
        int ha;
        if (hb < 0) return hb;
        r = get_header(cred, fs, h, &hdr);
        if (r < 0) return r;
        if (r == 0) {
            PINT_enc_policy pol;
            int hp;
            if (!parent_of(h)) return -EACCES;
            hp = policy_for_handle(cred, fs, 0, h, &pol);
            if (hp < 0) return hp;
            if (hp == 1) return -EACCES;
            return raw_io(cred, fs, h, 0, offset, buf, len, done);
        }
        {
            unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
            PINT_enc_ctx ctx;
            uint64_t first, nchunks, disk_off, disk_len, got = 0, i, copied = 0;
            unsigned char *ct, *chunk;
            int ret;
            uint64_t want = len;
            if (hdr.plaintext_size > OFS_ENC_MAX_PLAIN) return -EFBIG;
            if (offset >= hdr.plaintext_size) { *done = 0; return 0; }
            if (offset + want > hdr.plaintext_size) want = hdr.plaintext_size - offset;
            if (PINT_enc_range(hdr.plaintext_size, hdr.chunk_size, offset, want,
                               &first, &nchunks, &disk_off, &disk_len) != OFS_ENC_OK)
                return -EIO;
            if (kek_for(hdr.kek_id, kek) != 0) return -EACCES;
            memset(&ctx, 0, sizeof(ctx));
            PINT_enc_oid_from_handle((uint32_t) fs, h, oid);
            if (PINT_enc_ctx_open(&ctx, oid, kek, &hdr) != OFS_ENC_OK) return -EACCES;
            ct = malloc((size_t) disk_len);
            chunk = malloc(hdr.chunk_size);
            if (!ct || !chunk) { free(ct); free(chunk); PINT_enc_ctx_cleanse(&ctx); return -ENOMEM; }
            ret = raw_io(cred, fs, h, 0, disk_off, ct, disk_len, &got);
            if (ret < 0 || got != disk_len) {
                free(ct); free(chunk); PINT_enc_ctx_cleanse(&ctx);
                return ret < 0 ? ret : -EIO;
            }
            for (i = 0; i < nchunks; i++) {
                uint64_t idx = first + i;
                uint32_t pl = PINT_enc_chunk_plain_len(hdr.plaintext_size, hdr.chunk_size, idx);
                uint64_t chunk_off = idx * hdr.chunk_size;
                uint64_t start, end, take;
                if (PINT_enc_decrypt_chunk(&ctx, idx, ct + i * (hdr.chunk_size + OFS_ENC_TAG_LEN),
                                           pl + OFS_ENC_TAG_LEN, chunk) != OFS_ENC_OK) {
                    free(ct); free(chunk); PINT_enc_ctx_cleanse(&ctx); return -EIO;
                }
                start = offset > chunk_off ? offset - chunk_off : 0;
                end = (offset + want) < (chunk_off + pl) ? (offset + want - chunk_off) : pl;
                take = end - start;
                memcpy((char *) buf + copied, chunk + start, (size_t) take);
                copied += take;
            }
            free(ct); free(chunk); PINT_enc_ctx_cleanse(&ctx);
            ha = live_header_text(cred, fs, h, after, sizeof(after));
            if (ha == 1 && hb == 1 && strcmp(before, after) == 0) {
                *done = copied;
                return 0;
            }
        }
    }
    return -EAGAIN;
}

static int ofs_write_plain(const void *cred, int32_t fs, uint64_t h, uint64_t offset,
                           const void *buf, uint64_t len, uint64_t *done)
{
    PINT_enc_header hdr;
    char live[OFS_ENC_HDR_MAX + 2];
    int has;
    int rec = enc_recover(cred, fs, h);
    if (rec < 0) return rec;
    has = get_header(cred, fs, h, &hdr);
    if (has < 0) return has;
    if (has == 0) {
        PINT_enc_policy pol;
        int hp;
        if (!parent_of(h)) return -EACCES;
        hp = policy_for_handle(cred, fs, 0, h, &pol);
        if (hp < 0) return hp;
        if (hp == 1) return -EACCES;
        return raw_io(cred, fs, h, 1, offset, (void *) buf, len, done);
    }
    if (hdr.plaintext_size > OFS_ENC_MAX_PLAIN) return -EFBIG;
    if (offset + len < offset || offset + len > OFS_ENC_MAX_PLAIN) return -EFBIG;
    {
        unsigned char *plain = NULL;
        uint64_t cur = 0, need;
        int ret, i;
        struct dirty_file *d;
        struct dirty_range *rg;
        pthread_mutex_lock(&g_dirty_lock);
        d = dirty_find(fs, h);
        if (d) {
            plain = d->plain;
            cur = d->len;
            d->plain = NULL;
            d->used = 0;
            if (g_dirty_bytes >= cur) g_dirty_bytes -= cur;
        }
        pthread_mutex_unlock(&g_dirty_lock);
        if (!plain) {
            ret = load_plain(cred, fs, h, &plain, &cur);
            if (ret < 0) return ret;
        }
        need = offset + len;
        if (need > cur) {
            unsigned char *nbuf = realloc(plain ? plain : malloc(1), (size_t) need);
            if (!nbuf) { free(plain); return -ENOMEM; }
            memset(nbuf + cur, 0, (size_t) (need - cur));
            plain = nbuf;
            cur = need;
        }
        memcpy(plain + offset, buf, (size_t) len);
        rg = calloc(1, sizeof(*rg));
        if (!rg) { free(plain); return -ENOMEM; }
        rg->off = offset;
        rg->len = len;
        rg->bytes = malloc(len ? (size_t) len : 1);
        if (!rg->bytes) { free(rg); free(plain); return -ENOMEM; }
        memcpy(rg->bytes, buf, (size_t) len);

        pthread_mutex_lock(&g_dirty_lock);
        while (g_dirty_bytes + cur > DIRTY_BUDGET) {
            int flushed = 0;
            for (i = 0; i < DIRTY_SLOTS; i++) {
                if (g_dirty[i].used) {
                    ret = dirty_flush_locked(cred, &g_dirty[i]);
                    flushed = 1;
                    if (ret < 0) {
                        pthread_mutex_unlock(&g_dirty_lock);
                        free(rg->bytes); free(rg); free(plain);
                        return ret;
                    }
                    break;
                }
            }
            if (!flushed) break;
        }
        d = NULL;
        for (i = 0; i < DIRTY_SLOTS; i++) if (!g_dirty[i].used) { d = &g_dirty[i]; break; }
        if (!d) {
            pthread_mutex_unlock(&g_dirty_lock);
            ret = ofs_rewrite(cred, fs, parent_of(h), h, plain, cur);
            free(rg->bytes); free(rg); free(plain);
            if (ret < 0) return ret;
            *done = len;
            return 0;
        }
        d->used = 1;
        d->fs = fs;
        d->h = h;
        d->plain = plain;
        d->len = cur;
        d->touched = time(NULL);
        rg->next = d->ranges;
        d->ranges = rg;
        if (live_header_text(cred, fs, h, live, sizeof(live)) == 1)
            header_digest(live, d->base);
        else
            header_digest("", d->base);
        g_dirty_bytes += cur;
        pthread_mutex_unlock(&g_dirty_lock);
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
