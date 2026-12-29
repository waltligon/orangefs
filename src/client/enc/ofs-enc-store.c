/*
 * Portable OFSENC1 storage and crash-safe rewrite over libpvfs2.
 *
 * Rewrite publishes with one PVFS_sys_rename of a fully written sibling
 * onto the existing name.  When the destination exists, OrangeFS
 * chdirent replaces that directory entry and returns the old handle;
 * the name never disappears.  A crash leaves either the old complete
 * object or the new complete object.
 */
#if defined(_MSC_VER) && !defined(_CRT_SECURE_NO_WARNINGS)
#define _CRT_SECURE_NO_WARNINGS
#endif

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <time.h>

#include <openssl/crypto.h>
#include <openssl/rand.h>

#include "pvfs2.h"
#include "pvfs2-util.h"
#include "pvfs2-internal.h"
#include "pint-crypto-enc.h"
#include "ofs-enc-store.h"

#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#include <time.h>
#include <unistd.h>
#endif

#define LOCK_STALE_MS 4000u
#define LOCK_WAIT_TRIES 80
#define HDR_CMP_MAX OFS_ENC_HDR_MAX

enum auth_result
{
    AUTH_OK = 0,
    AUTH_NO_HEADER = 1,
    AUTH_BAD = 2,
    AUTH_KEK = 3,
    AUTH_IO = 4
};

struct shared_file
{
    struct shared_file *next;
    PVFS_fs_id fs_id;
    char path[PVFS_PATH_MAX];
    PVFS_object_ref ref;
    int encrypted;
    int dirty;
    int refs;
    uint64_t plain_size;
    uint32_t chunk_size;
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    char hdr[HDR_CMP_MAX];
    size_t hdr_len;
    unsigned char *cache;
    uint64_t cache_cap;
    PINT_enc_ctx ctx;
};

struct ofs_enc_handle
{
    struct shared_file *sf;
    char loaded_hdr[HDR_CMP_MAX];
    size_t loaded_hdr_len;
};

static ofs_enc_store_ops g_ops;
static ofs_enc_kek_load_fn g_load_kek;
static void *g_kek_ctx;
static struct shared_file *g_files;
static int g_inited;

#ifdef _WIN32
static CRITICAL_SECTION g_cs;
static int g_cs_ready;
#else
static pthread_mutex_t g_mu = PTHREAD_MUTEX_INITIALIZER;
#endif

#ifdef OFS_ENC_STORE_FAULTS
static char g_fault[64];

void ofs_enc_store_set_fault(const char *step)
{
    if (step == NULL)
        g_fault[0] = '\0';
    else
    {
        strncpy(g_fault, step, sizeof(g_fault) - 1);
        g_fault[sizeof(g_fault) - 1] = '\0';
    }
}

static int fault_hit(const char *step)
{
    const char *want = g_fault[0] ? g_fault : getenv("OFS_ENC_FAULT");

    if (want == NULL || want[0] == '\0' || strcmp(want, step) != 0)
        return 0;
    if (strncmp(step, "crash-", 6) == 0)
        abort();
    return 1;
}
#else
static int fault_hit(const char *step)
{
    (void) step;
    return 0;
}
#endif

#ifdef _WIN32
static uint64_t def_now(void *ctx)
{
    (void) ctx;
    return (uint64_t) GetTickCount64();
}
static void def_sleep(void *ctx, unsigned ms)
{
    (void) ctx;
    Sleep(ms);
}
static void def_lock(void *ctx)
{
    (void) ctx;
    if (!g_cs_ready)
    {
        InitializeCriticalSection(&g_cs);
        g_cs_ready = 1;
    }
    EnterCriticalSection(&g_cs);
}
static void def_unlock(void *ctx)
{
    (void) ctx;
    LeaveCriticalSection(&g_cs);
}
#else
static uint64_t def_now(void *ctx)
{
    struct timespec ts;
    (void) ctx;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t) ts.tv_sec * 1000ull + (uint64_t) ts.tv_nsec / 1000000ull;
}
static void def_sleep(void *ctx, unsigned ms)
{
    struct timespec ts;
    (void) ctx;
    ts.tv_sec = ms / 1000u;
    ts.tv_nsec = (long) (ms % 1000u) * 1000000L;
    nanosleep(&ts, NULL);
}
static void def_lock(void *ctx)
{
    (void) ctx;
    pthread_mutex_lock(&g_mu);
}
static void def_unlock(void *ctx)
{
    (void) ctx;
    pthread_mutex_unlock(&g_mu);
}
#endif

void ofs_enc_store_default_ops(ofs_enc_store_ops *ops)
{
    memset(ops, 0, sizeof(*ops));
    ops->now_ms = def_now;
    ops->sleep_ms = def_sleep;
    ops->mutex_lock = def_lock;
    ops->mutex_unlock = def_unlock;
}

int ofs_enc_store_init(const ofs_enc_store_ops *ops,
                       ofs_enc_kek_load_fn load_kek, void *kek_ctx)
{
    if (load_kek == NULL)
        return -PVFS_EINVAL;
    if (ops != NULL && ops->now_ms && ops->sleep_ms &&
        ops->mutex_lock && ops->mutex_unlock)
        g_ops = *ops;
    else
        ofs_enc_store_default_ops(&g_ops);
    g_load_kek = load_kek;
    g_kek_ctx = kek_ctx;
    g_inited = 1;
    return 0;
}

static void wipe_shared(struct shared_file *sf)
{
    if (sf->cache != NULL)
    {
        OPENSSL_cleanse(sf->cache, (size_t) sf->cache_cap);
        free(sf->cache);
        sf->cache = NULL;
        sf->cache_cap = 0;
    }
    PINT_enc_ctx_cleanse(&sf->ctx);
}

void ofs_enc_store_fini(void)
{
    struct shared_file *sf, *next;

    if (!g_inited)
        return;
    g_ops.mutex_lock(g_ops.ctx);
    for (sf = g_files; sf != NULL; sf = next)
    {
        next = sf->next;
        wipe_shared(sf);
        free(sf);
    }
    g_files = NULL;
    g_ops.mutex_unlock(g_ops.ctx);
    g_inited = 0;
}

static void proc_lock(void)
{
    g_ops.mutex_lock(g_ops.ctx);
}

static void proc_unlock(void)
{
    g_ops.mutex_unlock(g_ops.ctx);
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

static const char *base_name(const char *fs_path)
{
    const char *slash = strrchr(fs_path, '/');
    return slash == NULL ? fs_path : slash + 1;
}

static uint64_t fnv1a64(const char *s)
{
    uint64_t h = 14695981039346656037ull;
    while (*s)
    {
        h ^= (unsigned char) *s++;
        h *= 1099511628211ull;
    }
    return h;
}

static int hidden_for(const char *fs_path, const char *kind,
                      const char *nonce, char *out, size_t out_len)
{
    char parent[PVFS_PATH_MAX];
    const char *base = base_name(fs_path);
    unsigned long long h = (unsigned long long) fnv1a64(base);
    int n;

    if (base[0] == '\0' || parent_path(fs_path, parent, sizeof(parent)) != 0)
        return -1;
    if (nonce != NULL)
    {
        if (strcmp(parent, "/") == 0)
            n = snprintf(out, out_len, "/.ofs1%s.%016llx.%s", kind, h, nonce);
        else
            n = snprintf(out, out_len, "%s/.ofs1%s.%016llx.%s",
                         parent, kind, h, nonce);
    }
    else
    {
        if (strcmp(parent, "/") == 0)
            n = snprintf(out, out_len, "/.ofs1%s.%016llx", kind, h);
        else
            n = snprintf(out, out_len, "%s/.ofs1%s.%016llx", parent, kind, h);
    }
    if (n < 0 || (size_t) n >= out_len)
        return -1;
    return 0;
}

int ofs_enc_store_hidden_name(const char *name)
{
    size_t n;

    if (name == NULL)
        return 0;
    n = strlen(name);
    /* .ofs1l.<16 hex> or .ofs1t.<16 hex>.<8 hex> */
    if (n == 23 && strncmp(name, ".ofs1l.", 7) == 0)
        return 1;
    if (n == 32 && strncmp(name, ".ofs1t.", 7) == 0 && name[23] == '.')
        return 1;
    return 0;
}

static int lookup_path(PVFS_fs_id fs_id, const char *path,
                       PVFS_credential *cred, PVFS_object_ref *ref)
{
    PVFS_sysresp_lookup resp;
    char writable[PVFS_PATH_MAX];
    int ret;

    if (path == NULL || strlen(path) >= sizeof(writable))
        return -PVFS_EINVAL;
    strcpy(writable, path);
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_lookup(fs_id, writable, cred, &resp,
                          PVFS2_LOOKUP_LINK_FOLLOW, NULL);
    if (ret != 0)
        return ret;
    *ref = resp.ref;
    return 0;
}

static int lookup_parent_entry(PVFS_fs_id fs_id, const char *path,
                               PVFS_credential *cred, PVFS_object_ref *parent,
                               char *entry, size_t entry_len)
{
    char dir[PVFS_PATH_MAX];
    const char *base = base_name(path);

    if (parent_path(path, dir, sizeof(dir)) != 0)
        return -PVFS_EINVAL;
    if (strlen(base) + 1 > entry_len)
        return -PVFS_ENAMETOOLONG;
    strcpy(entry, base);
    parent->fs_id = fs_id;
    return lookup_path(fs_id, dir, cred, parent);
}

static int getattr_all(PVFS_object_ref ref, PVFS_credential *cred,
                       PVFS_sys_attr *attr)
{
    PVFS_sysresp_getattr resp;
    int ret;

    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_getattr(ref, PVFS_ATTR_SYS_ALL_NOHINT, cred, &resp, NULL);
    if (ret != 0)
        return ret;
    *attr = resp.attr;
    return 0;
}

static int object_size(PVFS_object_ref ref, PVFS_credential *cred,
                       uint64_t *size)
{
    PVFS_sys_attr attr;
    int ret = getattr_all(ref, cred, &attr);

    if (ret != 0)
        return ret;
    *size = (uint64_t) attr.size;
    PVFS_util_release_sys_attr(&attr);
    return 0;
}

static int io_exact(PVFS_object_ref ref, PVFS_credential *cred,
                    enum PVFS_io_type type, uint64_t off,
                    void *buf, uint64_t len)
{
    PVFS_Request mreq;
    PVFS_sysresp_io resp;
    int ret;

    if (len == 0)
        return 0;
    ret = PVFS_Request_contiguous((int32_t) len, PVFS_BYTE, &mreq);
    if (ret < 0)
        return ret;
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_io(ref, PVFS_BYTE, (PVFS_offset) off, buf, mreq, cred,
                      &resp, type, NULL);
    PVFS_Request_free(&mreq);
    if (ret != 0)
        return ret;
    if ((uint64_t) resp.total_completed != len)
        return -PVFS_EIO;
    return 0;
}

static int get_xattr(PVFS_object_ref ref, PVFS_credential *cred,
                     const char *name, char *val, size_t val_len,
                     size_t *read_len)
{
    PVFS_ds_keyval k, v;
    char key[PVFS_MAX_XATTR_NAMELEN];
    int ret;

    memset(&k, 0, sizeof(k));
    memset(&v, 0, sizeof(v));
    strncpy(key, name, sizeof(key) - 1);
    k.buffer = key;
    k.buffer_sz = (int32_t) strlen(key) + 1;
    v.buffer = val;
    v.buffer_sz = (int32_t) val_len;
    ret = PVFS_sys_geteattr(ref, cred, &k, &v, NULL);
    if (ret == -PVFS_ENOENT || ret == -PVFS_ENODATA)
        return 1;
    if (ret != 0)
        return ret;
    if (read_len)
        *read_len = (size_t) v.read_sz;
    if ((size_t) v.read_sz < val_len)
        val[v.read_sz] = '\0';
    else if (val_len > 0)
        val[val_len - 1] = '\0';
    return 0;
}

static int set_xattr(PVFS_object_ref ref, PVFS_credential *cred,
                     const char *name, const char *val, size_t val_len)
{
    PVFS_ds_keyval k, v;
    char key[PVFS_MAX_XATTR_NAMELEN];

    memset(&k, 0, sizeof(k));
    memset(&v, 0, sizeof(v));
    strncpy(key, name, sizeof(key) - 1);
    k.buffer = key;
    k.buffer_sz = (int32_t) strlen(key) + 1;
    v.buffer = (char *) val;
    v.buffer_sz = (int32_t) val_len;
    return PVFS_sys_seteattr(ref, cred, &k, &v, 0, NULL);
}

static int create_entry(PVFS_fs_id fs_id, const char *path,
                        PVFS_credential *cred, unsigned perms,
                        PVFS_object_ref *ref)
{
    PVFS_object_ref parent;
    PVFS_sys_attr attr;
    PVFS_sysresp_create resp;
    char entry[PVFS_NAME_MAX + 1];
    int ret;

    ret = lookup_parent_entry(fs_id, path, cred, &parent, entry, sizeof(entry));
    if (ret != 0)
        return ret;
    memset(&attr, 0, sizeof(attr));
    attr.owner = cred->userid;
    attr.group = cred->group_array ? cred->group_array[0] : cred->userid;
    attr.perms = perms;
    attr.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_create(entry, parent, attr, cred, NULL, &resp, NULL, NULL);
    if (ret != 0)
        return ret;
    *ref = resp.ref;
    return 0;
}

static int remove_path(PVFS_fs_id fs_id, const char *path, PVFS_credential *cred)
{
    PVFS_object_ref parent;
    char entry[PVFS_NAME_MAX + 1];
    int ret;

    ret = lookup_parent_entry(fs_id, path, cred, &parent, entry, sizeof(entry));
    if (ret != 0)
        return ret;
    return PVFS_sys_remove(entry, parent, cred, NULL);
}

static int rename_path(PVFS_fs_id fs_id, const char *old_path,
                       const char *new_path, PVFS_credential *cred)
{
    PVFS_object_ref old_parent, new_parent;
    char old_entry[PVFS_NAME_MAX + 1], new_entry[PVFS_NAME_MAX + 1];
    int ret;

    ret = lookup_parent_entry(fs_id, old_path, cred, &old_parent,
                              old_entry, sizeof(old_entry));
    if (ret != 0)
        return ret;
    ret = lookup_parent_entry(fs_id, new_path, cred, &new_parent,
                              new_entry, sizeof(new_entry));
    if (ret != 0)
        return ret;
    return PVFS_sys_rename(old_entry, old_parent, new_entry, new_parent,
                           cred, NULL);
}

static int load_kek(const char *kek_id, unsigned char kek[OFS_ENC_KEK_LEN])
{
    if (g_load_kek == NULL)
        return -1;
    return g_load_kek(g_kek_ctx, kek_id, kek);
}

static int policy_opt_out(const char *buf, size_t len)
{
    static const char pre[] = "OFSENCPOL1;v=1;alg=NONE";
    size_t n = sizeof(pre) - 1;

    while (len > 0 && buf[len - 1] == '\0')
        len--;
    return len >= n && memcmp(buf, pre, n) == 0;
}

int ofs_enc_store_dir_policy(PVFS_fs_id fs_id, const char *dir_path,
                             PVFS_credential *cred, char *kek_id,
                             size_t kek_id_len, uint32_t *chunk_size)
{
    PVFS_object_ref ref;
    char pbuf[OFS_ENC_POLICY_MAX + 1];
    size_t plen = 0;
    PINT_enc_policy pol;
    int ret;

    if (kek_id == NULL || kek_id_len == 0)
        return -PVFS_EINVAL;
    kek_id[0] = '\0';
    if (chunk_size)
        *chunk_size = 0;
    ret = lookup_path(fs_id, dir_path, cred, &ref);
    if (ret != 0)
        return ret;
    ret = get_xattr(ref, cred, OFS_ENC_POLICY_XATTR, pbuf, sizeof(pbuf), &plen);
    if (ret == 1)
        return 0;
    if (ret != 0)
        return ret;
    if (policy_opt_out(pbuf, plen))
        return 0;
    if (PINT_enc_policy_decode(pbuf, plen, &pol) != OFS_ENC_OK)
        return -PVFS_EINVAL;
    strncpy(kek_id, pol.kek_id, kek_id_len - 1);
    kek_id[kek_id_len - 1] = '\0';
    if (chunk_size)
        *chunk_size = pol.chunk_size;
    return 0;
}

int ofs_enc_store_inherit_dir(PVFS_fs_id fs_id, const char *fs_path,
                              PVFS_credential *cred)
{
    char parent[PVFS_PATH_MAX];
    PVFS_object_ref pref, dref;
    char pbuf[OFS_ENC_POLICY_MAX + 1];
    size_t plen = 0;
    PINT_enc_policy pol;
    int ret;

    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return 0;
    ret = lookup_path(fs_id, parent, cred, &pref);
    if (ret != 0)
        return ret;
    ret = get_xattr(pref, cred, OFS_ENC_POLICY_XATTR, pbuf, sizeof(pbuf), &plen);
    if (ret == 1)
        return 0;
    if (ret != 0)
        return ret;
    if (policy_opt_out(pbuf, plen))
        return 0;
    if (PINT_enc_policy_decode(pbuf, plen, &pol) != OFS_ENC_OK)
        return -PVFS_EINVAL;
    ret = lookup_path(fs_id, fs_path, cred, &dref);
    if (ret != 0)
        return ret;
    return set_xattr(dref, cred, OFS_ENC_POLICY_XATTR, pbuf, plen);
}

static int read_header(PVFS_object_ref ref, PVFS_credential *cred,
                       char *hbuf, size_t hbuf_len, size_t *hlen,
                       PINT_enc_header *hdr)
{
    int ret = get_xattr(ref, cred, OFS_ENC_XATTR_NAME, hbuf, hbuf_len, hlen);

    if (ret != 0)
        return ret;
    if (hdr != NULL && PINT_enc_header_decode(hbuf, *hlen, hdr) != OFS_ENC_OK)
        return -PVFS_EINVAL;
    return 0;
}

static int open_ctx(PVFS_object_ref ref, const PINT_enc_header *hdr,
                    PINT_enc_ctx *ctx)
{
    unsigned char kek[OFS_ENC_KEK_LEN], oid[OFS_ENC_OID_LEN];
    int rc;

    if (load_kek(hdr->kek_id, kek) != 0)
        return -PVFS_EACCES;
    PINT_enc_oid_from_handle((uint32_t) ref.fs_id, (uint64_t) ref.handle, oid);
    memset(ctx, 0, sizeof(*ctx));
    rc = PINT_enc_ctx_open(ctx, oid, kek, hdr);
    OPENSSL_cleanse(kek, sizeof(kek));
    return rc == OFS_ENC_OK ? 0 : -PVFS_EACCES;
}

static int authenticate_ref(PVFS_object_ref ref, PVFS_credential *cred)
{
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    PINT_enc_header hdr;
    PINT_enc_ctx ctx;
    unsigned char *ct = NULL, *pt = NULL;
    uint64_t disk, n, i, size = 0;
    int ret;

    ret = read_header(ref, cred, hbuf, sizeof(hbuf), &hlen, &hdr);
    if (ret == 1)
        return AUTH_NO_HEADER;
    if (ret == -PVFS_EINVAL)
        return AUTH_BAD;
    if (ret != 0)
        return AUTH_IO;
    ret = object_size(ref, cred, &size);
    if (ret != 0)
        return AUTH_IO;
    disk = PINT_enc_disk_size(hdr.plaintext_size, hdr.chunk_size);
    if (size != disk)
        return AUTH_BAD;
    ret = open_ctx(ref, &hdr, &ctx);
    if (ret == -PVFS_EACCES)
        return AUTH_KEK;
    if (ret != 0)
        return AUTH_IO;
    if (disk == 0)
    {
        PINT_enc_ctx_cleanse(&ctx);
        return AUTH_OK;
    }
    ct = (unsigned char *) malloc((size_t) disk);
    pt = (unsigned char *) malloc(hdr.chunk_size ? hdr.chunk_size : 1);
    if (ct == NULL || pt == NULL)
    {
        free(ct);
        free(pt);
        PINT_enc_ctx_cleanse(&ctx);
        return AUTH_IO;
    }
    ret = io_exact(ref, cred, PVFS_IO_READ, 0, ct, disk);
    if (ret != 0)
    {
        free(ct);
        free(pt);
        PINT_enc_ctx_cleanse(&ctx);
        return AUTH_IO;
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
            return AUTH_BAD;
        }
    }
    free(ct);
    free(pt);
    PINT_enc_ctx_cleanse(&ctx);
    return AUTH_OK;
}

/* Lock object: exclusive create of a sibling whose payload carries a
   timestamp.  A lock older than LOCK_STALE_MS is treated as abandoned. */
static int write_lock_payload(PVFS_object_ref ref, PVFS_credential *cred)
{
    char buf[128];
    int n;
    unsigned char rnd[8];
    char nonce[17];
    int i;

    if (RAND_bytes(rnd, sizeof(rnd)) != 1)
        return -PVFS_EIO;
    for (i = 0; i < 8; i++)
        sprintf(nonce + i * 2, "%02x", rnd[i]);
    n = snprintf(buf, sizeof(buf), "OFSLOCK1 t=%llu n=%s\n",
                 (unsigned long long) g_ops.now_ms(g_ops.ctx), nonce);
    if (n < 0)
        return -PVFS_EIO;
    return io_exact(ref, cred, PVFS_IO_WRITE, 0, buf, (uint64_t) n);
}

static int lock_is_stale(PVFS_fs_id fs_id, const char *lpath,
                         PVFS_credential *cred)
{
    PVFS_object_ref ref;
    char buf[128];
    unsigned long long t = 0;
    uint64_t now, size = 0;
    int ret;

    ret = lookup_path(fs_id, lpath, cred, &ref);
    if (ret != 0)
        return 1;
    if (object_size(ref, cred, &size) != 0)
        return 0;
    if (size == 0 || size >= sizeof(buf))
    {
        /* Empty lock from a crash during create: stale after the timeout
           using mtime when the payload is missing. */
        PVFS_sys_attr attr;
        if (getattr_all(ref, cred, &attr) != 0)
            return 0;
        now = g_ops.now_ms(g_ops.ctx);
        /* mtime is seconds; treat a lock older than 15 s as stale. */
        ret = ((uint64_t) time(NULL) > (uint64_t) attr.mtime + 15);
        PVFS_util_release_sys_attr(&attr);
        return ret;
    }
    memset(buf, 0, sizeof(buf));
    if (io_exact(ref, cred, PVFS_IO_READ, 0, buf, size) != 0)
        return 0;
    if (sscanf(buf, "OFSLOCK1 t=%llu", &t) != 1)
        return 0;
    now = g_ops.now_ms(g_ops.ctx);
    return now > t && (now - t) > LOCK_STALE_MS;
}

static int take_lock(PVFS_fs_id fs_id, const char *fs_path,
                     PVFS_credential *cred, char *lpath, size_t lpath_len)
{
    PVFS_object_ref ref;
    int tries, ret;

    if (hidden_for(fs_path, "l", NULL, lpath, lpath_len) != 0)
        return -PVFS_EINVAL;
    for (tries = 0; tries < LOCK_WAIT_TRIES; tries++)
    {
        ret = create_entry(fs_id, lpath, cred, 0600, &ref);
        if (ret == 0)
        {
            if (write_lock_payload(ref, cred) != 0)
            {
                remove_path(fs_id, lpath, cred);
                return -PVFS_EIO;
            }
            if (fault_hit("crash-lock"))
                abort();
            if (fault_hit("lock"))
            {
                remove_path(fs_id, lpath, cred);
                return -PVFS_EIO;
            }
            return 0;
        }
        if (ret != -PVFS_EEXIST)
            return ret;
        if (lock_is_stale(fs_id, lpath, cred))
            remove_path(fs_id, lpath, cred);
        else
            g_ops.sleep_ms(g_ops.ctx, 50);
    }
    return -PVFS_EAGAIN;
}

static void drop_lock(PVFS_fs_id fs_id, const char *lpath, PVFS_credential *cred)
{
    if (!fault_hit("crash-unlock"))
        remove_path(fs_id, lpath, cred);
}

static int copy_meta(PVFS_object_ref src, PVFS_object_ref dst,
                     PVFS_credential *cred)
{
    PVFS_sys_attr attr, set;
    PVFS_sysresp_listeattr list;
    PVFS_ds_keyval keys[16];
    char keybufs[16][PVFS_MAX_XATTR_NAMELEN];
    PVFS_ds_position token = PVFS_ITERATE_START;
    int ret, i;

    ret = getattr_all(src, cred, &attr);
    if (ret != 0)
        return ret;
    memset(&set, 0, sizeof(set));
    set.perms = attr.perms;
    set.owner = attr.owner;
    set.group = attr.group;
    set.mask = PVFS_ATTR_SYS_PERM | PVFS_ATTR_SYS_UID | PVFS_ATTR_SYS_GID;
    ret = PVFS_sys_setattr(dst, set, cred, NULL);
    if (ret != 0)
    {
        /* Ownership may be denied for a non-root writer.  Keep the
           original mode when the server allows it. */
        set.mask = PVFS_ATTR_SYS_PERM;
        ret = PVFS_sys_setattr(dst, set, cred, NULL);
        if (ret != 0)
        {
            PVFS_util_release_sys_attr(&attr);
            return ret;
        }
    }
    PVFS_util_release_sys_attr(&attr);

    do
    {
        memset(&list, 0, sizeof(list));
        memset(keys, 0, sizeof(keys));
        for (i = 0; i < 16; i++)
        {
            keys[i].buffer = keybufs[i];
            keys[i].buffer_sz = PVFS_MAX_XATTR_NAMELEN;
        }
        list.key_array = keys;
        list.nkey = 16;
        ret = PVFS_sys_listeattr(src, token, 16, cred, &list, NULL);
        if (ret != 0)
            return ret;
        for (i = 0; i < list.nkey; i++)
        {
            char val[8192];
            size_t vlen = 0;
            const char *name = list.key_array[i].buffer;
            int gr;

            if (name == NULL || name[0] == '\0')
                continue;
            if (strcmp(name, OFS_ENC_XATTR_NAME) == 0)
                continue;
            if (strcmp(name, "user.ofs.enc.bind") == 0)
                continue;
            gr = get_xattr(src, cred, name, val, sizeof(val), &vlen);
            if (gr == 1)
                continue;
            if (gr != 0)
                return gr;
            if (set_xattr(dst, cred, name, val, vlen) != 0)
                return -PVFS_EIO;
        }
        token = list.token;
    } while (list.nkey == 16);
    return 0;
}

static int encrypt_into(PVFS_object_ref ref, PVFS_credential *cred,
                        const unsigned char *plain, uint64_t plain_size,
                        uint32_t cs, const unsigned char *kek,
                        const char *kek_id, char *hbuf, size_t hbuf_len,
                        size_t *hlen)
{
    PINT_enc_header hdr;
    PINT_enc_ctx ctx;
    unsigned char oid[OFS_ENC_OID_LEN];
    unsigned char *ct = NULL;
    uint64_t n, i, disk;
    int ret;

    PINT_enc_oid_from_handle((uint32_t) ref.fs_id, (uint64_t) ref.handle, oid);
    memset(&ctx, 0, sizeof(ctx));
    if (PINT_enc_ctx_create(&ctx, oid, plain_size, cs, kek, kek_id, &hdr)
        != OFS_ENC_OK)
        return -PVFS_EIO;
    disk = PINT_enc_disk_size(plain_size, cs);
    n = PINT_enc_chunk_count(plain_size, cs);
    ct = (unsigned char *) malloc((size_t) (disk ? disk : 1));
    if (ct == NULL)
    {
        PINT_enc_ctx_cleanse(&ctx);
        return -PVFS_ENOMEM;
    }
    for (i = 0; i < n; i++)
    {
        uint32_t plen = PINT_enc_chunk_plain_len(plain_size, cs, i);
        const unsigned char *src;

        src = plain ? plain + i * cs : (const unsigned char *) "";
        if (PINT_enc_encrypt_chunk(&ctx, i, src, plen,
                                   ct + i * (cs + OFS_ENC_TAG_LEN))
            != OFS_ENC_OK)
        {
            free(ct);
            PINT_enc_ctx_cleanse(&ctx);
            return -PVFS_EIO;
        }
    }
    PINT_enc_ctx_cleanse(&ctx);
    if (disk > 0)
    {
        ret = io_exact(ref, cred, PVFS_IO_WRITE, 0, ct, disk);
        free(ct);
        if (ret != 0)
            return ret;
    }
    else
        free(ct);
    if (fault_hit("crash-body"))
        abort();
    if (fault_hit("body"))
        return -PVFS_EIO;
    if (PINT_enc_header_encode(&hdr, hbuf, hbuf_len, hlen) != OFS_ENC_OK)
        return -PVFS_EIO;
    ret = set_xattr(ref, cred, OFS_ENC_XATTR_NAME, hbuf, *hlen + 1);
    if (fault_hit("crash-header"))
        abort();
    if (ret != 0 || fault_hit("header"))
        return ret != 0 ? ret : -PVFS_EIO;
    return 0;
}

static int name_matches_temp(const char *name, const char *fs_path)
{
    char expect[PVFS_NAME_MAX + 1];
    char dummy[PVFS_PATH_MAX];
    const char *base;

    if (hidden_for(fs_path, "t", "00000000", dummy, sizeof(dummy)) != 0)
        return 0;
    base = strrchr(dummy, '/');
    base = base ? base + 1 : dummy;
    /* compare prefix .ofs1t.<hash>. */
    memcpy(expect, base, 24);
    expect[24] = '\0';
    return strncmp(name, expect, 24) == 0 && ofs_enc_store_hidden_name(name);
}

static int cleanup_temps(PVFS_fs_id fs_id, const char *fs_path,
                         PVFS_credential *cred, int dest_ok,
                         PVFS_handle dest_handle)
{
    char parent[PVFS_PATH_MAX];
    PVFS_object_ref pref, cref;
    PVFS_ds_position token = PVFS_READDIR_START;
    PVFS_sysresp_readdir resp;
    int ret, i;

    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return -PVFS_EINVAL;
    ret = lookup_path(fs_id, parent, cred, &pref);
    if (ret != 0)
        return ret;
    do
    {
        memset(&resp, 0, sizeof(resp));
        ret = PVFS_sys_readdir(pref, token, 32, cred, &resp, NULL);
        if (ret != 0)
            return ret;
        for (i = 0; i < (int) resp.pvfs_dirent_outcount; i++)
        {
            char cand[PVFS_PATH_MAX];
            const char *nm = resp.dirent_array[i].d_name;

            if (!name_matches_temp(nm, fs_path))
                continue;
            if (strcmp(parent, "/") == 0)
                snprintf(cand, sizeof(cand), "/%s", nm);
            else
                snprintf(cand, sizeof(cand), "%s/%s", parent, nm);
            if (lookup_path(fs_id, cand, cred, &cref) != 0)
                continue;
            /* Same handle as the published name: leftover dirent after
               chdirent.  Removing it would delete the live object. */
            if (dest_ok && cref.handle == dest_handle)
                continue;
            if (!dest_ok)
            {
                int a = authenticate_ref(cref, cred);
                if (a == AUTH_OK)
                {
                    if (rename_path(fs_id, cand, fs_path, cred) == 0)
                        dest_ok = 1;
                    continue;
                }
                if (a == AUTH_IO || a == AUTH_KEK)
                    continue;
            }
            /* Incomplete or superseded temp whose handle is not the
               live object.  AUTH_IO and AUTH_KEK never delete. */
            {
                int a = authenticate_ref(cref, cred);
                if (a == AUTH_IO || a == AUTH_KEK)
                    continue;
                remove_path(fs_id, cand, cred);
            }
        }
        token = resp.token;
        free(resp.dirent_array);
    } while (resp.pvfs_dirent_outcount == 32);
    return dest_ok ? 0 : 0;
}

static int recover_locked(PVFS_fs_id fs_id, const char *fs_path,
                          PVFS_credential *cred)
{
    PVFS_object_ref ref;
    int named, auth;

    named = lookup_path(fs_id, fs_path, cred, &ref) == 0;
    if (named)
    {
        auth = authenticate_ref(ref, cred);
        if (auth == AUTH_IO || auth == AUTH_KEK)
            return auth == AUTH_KEK ? -PVFS_EACCES : -PVFS_EIO;
        if (auth == AUTH_OK || auth == AUTH_NO_HEADER)
            return cleanup_temps(fs_id, fs_path, cred, 1, ref.handle);
        /* Named object failed authentication with the KEK present.
           Do not delete it.  A completed temp may be published only
           when the name is missing. */
        return cleanup_temps(fs_id, fs_path, cred, 1, ref.handle);
    }
    return cleanup_temps(fs_id, fs_path, cred, 0, 0);
}

static struct shared_file *find_shared(PVFS_fs_id fs_id, const char *path)
{
    struct shared_file *sf;

    for (sf = g_files; sf != NULL; sf = sf->next)
    {
        if (sf->fs_id == fs_id && strcmp(sf->path, path) == 0)
            return sf;
    }
    return NULL;
}

static int fill_shared_from_object(struct shared_file *sf, PVFS_credential *cred)
{
    PINT_enc_header hdr;
    int ret;

    sf->hdr_len = 0;
    sf->hdr[0] = '\0';
    ret = read_header(sf->ref, cred, sf->hdr, sizeof(sf->hdr), &sf->hdr_len,
                      &hdr);
    if (ret == 1)
    {
        sf->encrypted = 0;
        PINT_enc_ctx_cleanse(&sf->ctx);
        memset(&sf->ctx, 0, sizeof(sf->ctx));
        return 0;
    }
    if (ret != 0)
        return ret;
    ret = open_ctx(sf->ref, &hdr, &sf->ctx);
    if (ret != 0)
        return ret;
    sf->encrypted = 1;
    sf->plain_size = hdr.plaintext_size;
    sf->chunk_size = hdr.chunk_size;
    strncpy(sf->kek_id, hdr.kek_id, sizeof(sf->kek_id) - 1);
    return 0;
}

static int cache_reserve(struct shared_file *sf, uint64_t need)
{
    unsigned char *grown;

    if (need > OFS_ENC_STORE_CACHE_MAX)
        return -PVFS_ENOMEM;
    if (need <= sf->cache_cap)
        return 0;
    grown = (unsigned char *) realloc(sf->cache, (size_t) (need ? need : 1));
    if (grown == NULL)
        return -PVFS_ENOMEM;
    if (need > sf->cache_cap)
        memset(grown + sf->cache_cap, 0, (size_t) (need - sf->cache_cap));
    sf->cache = grown;
    sf->cache_cap = need;
    return 0;
}

static int decrypt_range(struct shared_file *sf, PVFS_credential *cred,
                         void *buf, uint64_t off, uint32_t len, uint32_t *done)
{
    uint64_t first, nchunks, disk_off, disk_len, i;
    unsigned char *ct = NULL, *pt = NULL;
    int ret;

    *done = 0;
    if (off >= sf->plain_size)
        return 0;
    if (off + len > sf->plain_size)
        len = (uint32_t) (sf->plain_size - off);
    if (PINT_enc_range(sf->plain_size, sf->chunk_size, off, len,
                       &first, &nchunks, &disk_off, &disk_len) != OFS_ENC_OK)
        return -PVFS_EINVAL;
    ct = (unsigned char *) malloc((size_t) disk_len);
    pt = (unsigned char *) malloc((size_t) (nchunks * sf->chunk_size));
    if (ct == NULL || pt == NULL)
    {
        free(ct);
        free(pt);
        return -PVFS_ENOMEM;
    }
    ret = io_exact(sf->ref, cred, PVFS_IO_READ, disk_off, ct, disk_len);
    if (ret != 0)
    {
        free(ct);
        free(pt);
        return ret;
    }
    for (i = 0; i < nchunks; i++)
    {
        uint32_t plen = PINT_enc_chunk_plain_len(sf->plain_size, sf->chunk_size,
                                                 first + i);
        uint32_t dlen = plen + OFS_ENC_TAG_LEN;
        if (PINT_enc_decrypt_chunk(&sf->ctx, first + i,
                                   ct + i * (sf->chunk_size + OFS_ENC_TAG_LEN),
                                   dlen,
                                   pt + i * sf->chunk_size) != OFS_ENC_OK)
        {
            free(ct);
            free(pt);
            return -PVFS_EIO;
        }
    }
    memcpy(buf, pt + (off - first * sf->chunk_size), len);
    *done = len;
    free(ct);
    free(pt);
    return 0;
}

static int cache_load(struct shared_file *sf, PVFS_credential *cred)
{
    unsigned char *plain;
    uint32_t got = 0;
    int ret;

    if (sf->cache != NULL)
        return 0;
    if (sf->plain_size > OFS_ENC_STORE_CACHE_MAX)
        return -PVFS_ENOMEM;
    plain = (unsigned char *) calloc(1, (size_t) (sf->plain_size ?
                                                  sf->plain_size : 1));
    if (plain == NULL)
        return -PVFS_ENOMEM;
    if (sf->plain_size > 0)
    {
        /* Temporarily attach cache so decrypt_range is not used; read
           through decrypt_range into the new buffer. */
        ret = decrypt_range(sf, cred, plain, 0, (uint32_t) sf->plain_size,
                            &got);
        if (ret != 0 || got != (uint32_t) sf->plain_size)
        {
            OPENSSL_cleanse(plain, (size_t) sf->plain_size);
            free(plain);
            return ret != 0 ? ret : -PVFS_EIO;
        }
    }
    sf->cache = plain;
    sf->cache_cap = sf->plain_size ? sf->plain_size : 1;
    return 0;
}

static int refresh_if_replaced(struct shared_file *sf, PVFS_credential *cred)
{
    PVFS_object_ref cur;
    int ret;

    ret = lookup_path(sf->fs_id, sf->path, cred, &cur);
    if (ret != 0)
        return ret;
    if (cur.handle == sf->ref.handle && !sf->dirty)
        return 0;
    if (cur.handle == sf->ref.handle)
        return 0;
    if (sf->dirty)
        return OFS_ENC_STORE_ECONFLICT;
    sf->ref = cur;
    if (sf->cache != NULL)
    {
        OPENSSL_cleanse(sf->cache, (size_t) sf->cache_cap);
        free(sf->cache);
        sf->cache = NULL;
        sf->cache_cap = 0;
    }
    return fill_shared_from_object(sf, cred);
}

int ofs_enc_store_stat(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_credential *cred, int *encrypted,
                       uint64_t *plain_size)
{
    PVFS_object_ref ref;
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    PINT_enc_header hdr;
    int ret;

    if (encrypted)
        *encrypted = 0;
    ret = lookup_path(fs_id, fs_path, cred, &ref);
    if (ret != 0)
        return ret;
    ret = read_header(ref, cred, hbuf, sizeof(hbuf), &hlen, &hdr);
    if (ret == 1)
        return 0;
    if (ret != 0)
        return ret;
    if (encrypted)
        *encrypted = 1;
    if (plain_size)
        *plain_size = hdr.plaintext_size;
    return 0;
}

int ofs_enc_store_plaintext_blocked(PVFS_fs_id fs_id, const char *fs_path,
                                    PVFS_credential *cred)
{
    char parent[PVFS_PATH_MAX], kek[OFS_ENC_KEK_ID_MAX + 1];
    int enc = 0;
    int ret;

    ret = ofs_enc_store_stat(fs_id, fs_path, cred, &enc, NULL);
    if (ret == 0 && enc)
        return 0;
    if (ret != 0 && ret != -PVFS_ENOENT)
        return 1;
    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return 0;
    ret = ofs_enc_store_dir_policy(fs_id, parent, cred, kek, sizeof(kek), NULL);
    if (ret != 0)
        return 1;
    return kek[0] != '\0';
}

int ofs_enc_store_prepare_create(PVFS_fs_id fs_id, const char *fs_path,
                                 PVFS_credential *cred, int *encrypted,
                                 uint32_t *chunk_size, char *kek_id,
                                 size_t kek_id_len)
{
    char parent[PVFS_PATH_MAX];
    unsigned char kek[OFS_ENC_KEK_LEN];
    uint32_t cs = 0;
    int ret;

    if (encrypted)
        *encrypted = 0;
    if (chunk_size)
        *chunk_size = 0;
    if (kek_id && kek_id_len)
        kek_id[0] = '\0';
    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return 0;
    ret = ofs_enc_store_dir_policy(fs_id, parent, cred, kek_id, kek_id_len, &cs);
    if (ret != 0)
        return ret;
    if (kek_id == NULL || kek_id[0] == '\0')
        return 0;
    if (load_kek(kek_id, kek) != 0)
        return -PVFS_EACCES;
    OPENSSL_cleanse(kek, sizeof(kek));
    if (encrypted)
        *encrypted = 1;
    if (chunk_size)
        *chunk_size = cs ? cs : PINT_ENC_DEFAULT_CHUNK_SIZE;
    return 0;
}

int ofs_enc_store_seal_created(PVFS_fs_id fs_id, const char *fs_path,
                               PVFS_object_ref ref, PVFS_credential *cred,
                               uint32_t chunk_size, const char *kek_id)
{
    unsigned char kek[OFS_ENC_KEK_LEN];
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    uint32_t cs = chunk_size ? chunk_size : PINT_ENC_DEFAULT_CHUNK_SIZE;
    int ret;

    (void) fs_id;
    (void) fs_path;
    if (load_kek(kek_id, kek) != 0)
        return -PVFS_EACCES;
    ret = encrypt_into(ref, cred, NULL, 0, cs, kek, kek_id,
                       hbuf, sizeof(hbuf), &hlen);
    OPENSSL_cleanse(kek, sizeof(kek));
    if (fault_hit("seal") || fault_hit("crash-seal"))
        return -PVFS_EIO;
    if (ret != 0)
        return ret;
    if (authenticate_ref(ref, cred) != AUTH_OK)
        return -PVFS_EIO;
    return 0;
}

int ofs_enc_store_open(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_object_ref ref, PVFS_credential *cred,
                       ofs_enc_handle **out)
{
    struct shared_file *sf;
    ofs_enc_handle *h;
    int ret;

    if (!g_inited || out == NULL)
        return -PVFS_EINVAL;
    h = (ofs_enc_handle *) calloc(1, sizeof(*h));
    if (h == NULL)
        return -PVFS_ENOMEM;

    proc_lock();
    sf = find_shared(fs_id, fs_path);
    if (sf == NULL)
    {
        sf = (struct shared_file *) calloc(1, sizeof(*sf));
        if (sf == NULL)
        {
            proc_unlock();
            free(h);
            return -PVFS_ENOMEM;
        }
        sf->fs_id = fs_id;
        strncpy(sf->path, fs_path, sizeof(sf->path) - 1);
        if (lookup_path(fs_id, fs_path, cred, &sf->ref) != 0)
            sf->ref = ref;
        ret = fill_shared_from_object(sf, cred);
        if (ret != 0)
        {
            proc_unlock();
            wipe_shared(sf);
            free(sf);
            free(h);
            return ret;
        }
        sf->next = g_files;
        g_files = sf;
    }
    else if (!sf->dirty)
    {
        /* Pick up a replacement published by another handle. */
        if (sf->ref.handle != ref.handle)
        {
            sf->ref = ref;
            ret = fill_shared_from_object(sf, cred);
            if (ret != 0)
            {
                proc_unlock();
                free(h);
                return ret;
            }
        }
    }
    sf->refs++;
    h->sf = sf;
    memcpy(h->loaded_hdr, sf->hdr, sf->hdr_len);
    h->loaded_hdr_len = sf->hdr_len;
    proc_unlock();
    *out = h;
    return 0;
}

void ofs_enc_store_close(ofs_enc_handle *h)
{
    struct shared_file *sf, **pp;

    if (h == NULL)
        return;
    proc_lock();
    sf = h->sf;
    if (sf != NULL)
    {
        sf->refs--;
        if (sf->refs <= 0)
        {
            for (pp = &g_files; *pp != NULL; pp = &(*pp)->next)
            {
                if (*pp == sf)
                {
                    *pp = sf->next;
                    break;
                }
            }
            wipe_shared(sf);
            free(sf);
        }
    }
    proc_unlock();
    free(h);
}

int ofs_enc_store_encrypted(const ofs_enc_handle *h)
{
    return h && h->sf ? h->sf->encrypted : 0;
}

int ofs_enc_store_dirty(const ofs_enc_handle *h)
{
    return h && h->sf ? h->sf->dirty : 0;
}

uint64_t ofs_enc_store_plain_size(const ofs_enc_handle *h)
{
    return h && h->sf ? h->sf->plain_size : 0;
}

PVFS_object_ref ofs_enc_store_ref(const ofs_enc_handle *h)
{
    PVFS_object_ref z;
    memset(&z, 0, sizeof(z));
    return h && h->sf ? h->sf->ref : z;
}

const char *ofs_enc_store_kek_id(const ofs_enc_handle *h)
{
    return h && h->sf ? h->sf->kek_id : "";
}

int ofs_enc_store_read(ofs_enc_handle *h, PVFS_credential *cred,
                       void *buf, uint64_t off, uint32_t len, uint32_t *done)
{
    struct shared_file *sf;
    int ret;

    if (h == NULL || h->sf == NULL || done == NULL)
        return -PVFS_EINVAL;
    *done = 0;
    proc_lock();
    sf = h->sf;
    if (!sf->encrypted)
    {
        proc_unlock();
        return -PVFS_EINVAL;
    }
    ret = refresh_if_replaced(sf, cred);
    if (ret != 0)
    {
        proc_unlock();
        return ret;
    }
    if (sf->cache != NULL)
    {
        if (off >= sf->plain_size)
        {
            proc_unlock();
            return 0;
        }
        if (off + len > sf->plain_size)
            len = (uint32_t) (sf->plain_size - off);
        memcpy(buf, sf->cache + off, len);
        *done = len;
        proc_unlock();
        return 0;
    }
    ret = decrypt_range(sf, cred, buf, off, len, done);
    if (ret != 0)
    {
        /* The previous object may have been replaced.  Retry once. */
        PVFS_object_ref cur;
        if (lookup_path(sf->fs_id, sf->path, cred, &cur) == 0 &&
            cur.handle != sf->ref.handle && !sf->dirty)
        {
            sf->ref = cur;
            if (fill_shared_from_object(sf, cred) == 0)
                ret = decrypt_range(sf, cred, buf, off, len, done);
        }
    }
    proc_unlock();
    return ret;
}

int ofs_enc_store_write(ofs_enc_handle *h, PVFS_credential *cred,
                        const void *buf, uint64_t off, uint32_t len)
{
    struct shared_file *sf;
    uint64_t new_size;
    int ret;

    if (h == NULL || h->sf == NULL)
        return -PVFS_EINVAL;
    proc_lock();
    sf = h->sf;
    if (!sf->encrypted)
    {
        proc_unlock();
        return -PVFS_EINVAL;
    }
    ret = refresh_if_replaced(sf, cred);
    if (ret != 0)
    {
        proc_unlock();
        return ret;
    }
    new_size = sf->plain_size;
    if (off + len > new_size)
        new_size = off + len;
    if (new_size > OFS_ENC_STORE_CACHE_MAX)
    {
        proc_unlock();
        return -PVFS_ENOMEM;
    }
    ret = cache_load(sf, cred);
    if (ret == 0)
        ret = cache_reserve(sf, new_size ? new_size : 1);
    if (ret == 0 && len > 0)
        memcpy(sf->cache + off, buf, len);
    if (ret == 0)
    {
        sf->plain_size = new_size;
        sf->dirty = 1;
    }
    proc_unlock();
    return ret;
}

static int publish_rewrite(struct shared_file *sf, PVFS_credential *cred)
{
    char tmp[PVFS_PATH_MAX], lpath[PVFS_PATH_MAX];
    PVFS_object_ref tmp_ref, cur;
    unsigned char kek[OFS_ENC_KEK_LEN], rnd[4];
    char nonce[9];
    char hbuf[OFS_ENC_HDR_MAX], now_hdr[OFS_ENC_HDR_MAX];
    size_t hlen = 0, now_len = 0;
    unsigned perms = 0600;
    PVFS_sys_attr attr;
    int ret, i;

    ret = take_lock(sf->fs_id, sf->path, cred, lpath, sizeof(lpath));
    if (ret != 0)
        return ret;
    ret = recover_locked(sf->fs_id, sf->path, cred);
    if (ret != 0)
    {
        drop_lock(sf->fs_id, lpath, cred);
        return ret;
    }

    ret = lookup_path(sf->fs_id, sf->path, cred, &cur);
    if (ret != 0)
    {
        drop_lock(sf->fs_id, lpath, cred);
        return ret;
    }
    if (read_header(cur, cred, now_hdr, sizeof(now_hdr), &now_len, NULL) == 0)
    {
        if (sf->hdr_len != now_len || memcmp(sf->hdr, now_hdr, now_len) != 0)
        {
            drop_lock(sf->fs_id, lpath, cred);
            return OFS_ENC_STORE_ECONFLICT;
        }
    }
    else
    {
        drop_lock(sf->fs_id, lpath, cred);
        return -PVFS_EIO;
    }

    if (getattr_all(cur, cred, &attr) == 0)
    {
        perms = attr.perms;
        PVFS_util_release_sys_attr(&attr);
    }

    if (RAND_bytes(rnd, sizeof(rnd)) != 1)
    {
        drop_lock(sf->fs_id, lpath, cred);
        return -PVFS_EIO;
    }
    for (i = 0; i < 4; i++)
        sprintf(nonce + i * 2, "%02x", rnd[i]);
    if (hidden_for(sf->path, "t", nonce, tmp, sizeof(tmp)) != 0)
    {
        drop_lock(sf->fs_id, lpath, cred);
        return -PVFS_EINVAL;
    }
    ret = create_entry(sf->fs_id, tmp, cred, perms, &tmp_ref);
    if (fault_hit("crash-create"))
        abort();
    if (ret != 0 || fault_hit("create"))
    {
        if (ret == 0)
            remove_path(sf->fs_id, tmp, cred);
        drop_lock(sf->fs_id, lpath, cred);
        return ret != 0 ? ret : -PVFS_EIO;
    }

    if (load_kek(sf->kek_id, kek) != 0)
    {
        remove_path(sf->fs_id, tmp, cred);
        drop_lock(sf->fs_id, lpath, cred);
        return -PVFS_EACCES;
    }
    ret = encrypt_into(tmp_ref, cred, sf->cache, sf->plain_size, sf->chunk_size,
                       kek, sf->kek_id, hbuf, sizeof(hbuf), &hlen);
    OPENSSL_cleanse(kek, sizeof(kek));
    if (ret != 0 || authenticate_ref(tmp_ref, cred) != AUTH_OK)
    {
        remove_path(sf->fs_id, tmp, cred);
        drop_lock(sf->fs_id, lpath, cred);
        return ret != 0 ? ret : -PVFS_EIO;
    }
    ret = copy_meta(cur, tmp_ref, cred);
    if (fault_hit("crash-meta"))
        abort();
    if (ret != 0 || fault_hit("meta"))
    {
        remove_path(sf->fs_id, tmp, cred);
        drop_lock(sf->fs_id, lpath, cred);
        return ret != 0 ? ret : -PVFS_EIO;
    }

    /* One rename onto the existing name.  chdirent replaces the dest
       entry; readers never observe a missing name. */
    ret = rename_path(sf->fs_id, tmp, sf->path, cred);
    if (fault_hit("crash-rename"))
        abort();
    if (ret != 0 || fault_hit("rename"))
    {
        /* Dest is unchanged when rename fails. */
        remove_path(sf->fs_id, tmp, cred);
        drop_lock(sf->fs_id, lpath, cred);
        return ret != 0 ? ret : -PVFS_EIO;
    }
    if (lookup_path(sf->fs_id, sf->path, cred, &sf->ref) != 0 ||
        authenticate_ref(sf->ref, cred) != AUTH_OK)
    {
        drop_lock(sf->fs_id, lpath, cred);
        return -PVFS_EIO;
    }
    memcpy(sf->hdr, hbuf, hlen);
    sf->hdr_len = hlen;
    sf->hdr[hlen] = '\0';
    ret = fill_shared_from_object(sf, cred);
    cleanup_temps(sf->fs_id, sf->path, cred, 1, sf->ref.handle);
    drop_lock(sf->fs_id, lpath, cred);
    if (fault_hit("unlock"))
        return -PVFS_EIO;
    return ret;
}

int ofs_enc_store_flush(ofs_enc_handle *h, PVFS_credential *cred)
{
    struct shared_file *sf;
    int ret;

    if (h == NULL || h->sf == NULL)
        return -PVFS_EINVAL;
    proc_lock();
    sf = h->sf;
    if (!sf->dirty)
    {
        proc_unlock();
        return 0;
    }
    if (sf->cache == NULL && cache_load(sf, cred) != 0)
    {
        proc_unlock();
        return -PVFS_EIO;
    }
    ret = publish_rewrite(sf, cred);
    if (ret == 0)
    {
        sf->dirty = 0;
        memcpy(h->loaded_hdr, sf->hdr, sf->hdr_len);
        h->loaded_hdr_len = sf->hdr_len;
    }
    proc_unlock();
    return ret;
}

int ofs_enc_store_truncate(ofs_enc_handle *h, PVFS_credential *cred,
                           uint64_t new_size)
{
    struct shared_file *sf;
    int ret;

    if (h == NULL || h->sf == NULL)
        return -PVFS_EINVAL;
    proc_lock();
    sf = h->sf;
    if (!sf->encrypted)
    {
        proc_unlock();
        return -PVFS_EINVAL;
    }
    if (new_size == sf->plain_size && !sf->dirty)
    {
        proc_unlock();
        return 0;
    }
    if (new_size > OFS_ENC_STORE_CACHE_MAX)
    {
        proc_unlock();
        return -PVFS_ENOMEM;
    }
    ret = cache_load(sf, cred);
    if (ret == 0)
        ret = cache_reserve(sf, new_size ? new_size : 1);
    if (ret == 0 && new_size > sf->plain_size)
        memset(sf->cache + sf->plain_size, 0,
               (size_t) (new_size - sf->plain_size));
    if (ret == 0)
    {
        sf->plain_size = new_size;
        sf->dirty = 1;
    }
    proc_unlock();
    if (ret != 0)
        return ret;
    return ofs_enc_store_flush(h, cred);
}

int ofs_enc_store_set_path(ofs_enc_handle *h, const char *fs_path)
{
    if (h == NULL || h->sf == NULL || fs_path == NULL)
        return -PVFS_EINVAL;
    proc_lock();
    strncpy(h->sf->path, fs_path, sizeof(h->sf->path) - 1);
    h->sf->path[sizeof(h->sf->path) - 1] = '\0';
    proc_unlock();
    return 0;
}
