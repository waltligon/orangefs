/*
 * Portable OFSENC1 storage and crash-safe rewrite over libpvfs2.
 *
 * Encryption of a rewrite happens before the writer lock.  The lock is
 * held only for the header compare and the publishing rename.  Lock
 * state lives in an xattr, not in a headerless body.  A waiter judges
 * staleness with its own monotonic clock: an unchanged lock record that
 * stays unchanged for the lease is abandoned.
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

/* Exported by libpvfs2.  Invalidate one name instead of disabling the
   process-wide name cache. */
void PINT_ncache_invalidate(const char *entry, const PVFS_object_ref *parent_ref);

#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#include <unistd.h>
#endif

#define IO_CHUNK (1024u * 1024u)
#define HDR_CMP_MAX OFS_ENC_HDR_MAX
#define LOCK_XATTR "user.ofs.enc.lck"
#define MAX_RANGES 32
#define KEK_CACHE_MAX 8

struct dirty_range
{
    uint64_t off;
    uint64_t len;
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
    int blocked_known;
    int blocked;
    uint64_t plain_size;
    uint32_t chunk_size;
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    char hdr[HDR_CMP_MAX];
    size_t hdr_len;
    unsigned char *cache;
    unsigned char *base;
    uint64_t cache_cap;
    uint64_t base_size;
    struct dirty_range ranges[MAX_RANGES];
    int nranges;
    int full_dirty;
    PINT_enc_ctx ctx;
#ifdef _WIN32
    CRITICAL_SECTION mu;
#else
    pthread_mutex_t mu;
#endif
};

struct ofs_enc_handle
{
    struct shared_file *sf;
};

struct kek_slot
{
    char id[OFS_ENC_KEK_ID_MAX + 1];
    unsigned char kek[OFS_ENC_KEK_LEN];
    int used;
};

static ofs_enc_store_ops g_ops;
static ofs_enc_kek_load_fn g_load_kek;
static void *g_kek_ctx;
static ofs_enc_log_fn g_log;
static void *g_log_ctx;
static struct shared_file *g_files;
static struct kek_slot g_keks[KEK_CACHE_MAX];
static unsigned g_lease_ms = OFS_ENC_STORE_LEASE_MS_DEFAULT;
static int g_inited;

#ifdef _WIN32
static INIT_ONCE g_once = INIT_ONCE_STATIC_INIT;
static CRITICAL_SECTION g_table;
static CRITICAL_SECTION g_kek_mu;
#else
static pthread_mutex_t g_table = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t g_kek_mu = PTHREAD_MUTEX_INITIALIZER;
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

static void log_msg(const char *msg)
{
    if (g_log)
        g_log(g_log_ctx, msg);
    else
        fprintf(stderr, "%s\n", msg);
}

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
static BOOL CALLBACK once_init(PINIT_ONCE once, PVOID param, PVOID *ctx)
{
    (void) once;
    (void) param;
    (void) ctx;
    InitializeCriticalSection(&g_table);
    InitializeCriticalSection(&g_kek_mu);
    return TRUE;
}
static void def_lock(void *ctx)
{
    (void) ctx;
    InitOnceExecuteOnce(&g_once, once_init, NULL, NULL);
    EnterCriticalSection(&g_table);
}
static void def_unlock(void *ctx)
{
    (void) ctx;
    LeaveCriticalSection(&g_table);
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
    pthread_mutex_lock(&g_table);
}
static void def_unlock(void *ctx)
{
    (void) ctx;
    pthread_mutex_unlock(&g_table);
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

void ofs_enc_store_set_log(ofs_enc_log_fn logfn, void *ctx)
{
    g_log = logfn;
    g_log_ctx = ctx;
}

void ofs_enc_store_set_lease_ms(unsigned ms)
{
    g_lease_ms = ms ? ms : OFS_ENC_STORE_LEASE_MS_DEFAULT;
}

int ofs_enc_store_init(const ofs_enc_store_ops *ops,
                       ofs_enc_kek_load_fn load_kek, void *kek_ctx)
{
    const char *lease;

    if (load_kek == NULL)
        return -PVFS_EINVAL;
    if (ops != NULL && ops->now_ms && ops->sleep_ms &&
        ops->mutex_lock && ops->mutex_unlock)
        g_ops = *ops;
    else
        ofs_enc_store_default_ops(&g_ops);
    g_load_kek = load_kek;
    g_kek_ctx = kek_ctx;
    lease = getenv("OFS_ENC_LOCK_LEASE_MS");
    if (lease && atoi(lease) > 0)
        g_lease_ms = (unsigned) atoi(lease);
    g_inited = 1;
    return 0;
}

static void file_lock(struct shared_file *sf)
{
#ifdef _WIN32
    EnterCriticalSection(&sf->mu);
#else
    pthread_mutex_lock(&sf->mu);
#endif
}

static void file_unlock(struct shared_file *sf)
{
#ifdef _WIN32
    LeaveCriticalSection(&sf->mu);
#else
    pthread_mutex_unlock(&sf->mu);
#endif
}

static void wipe_shared(struct shared_file *sf)
{
    if (sf->cache)
    {
        OPENSSL_cleanse(sf->cache, (size_t) sf->cache_cap);
        free(sf->cache);
        sf->cache = NULL;
    }
    if (sf->base)
    {
        OPENSSL_cleanse(sf->base, (size_t) (sf->base_size ? sf->base_size : 1));
        free(sf->base);
        sf->base = NULL;
    }
    PINT_enc_ctx_cleanse(&sf->ctx);
}

void ofs_enc_store_fini(void)
{
    struct shared_file *sf, *next;
    int i;

    if (!g_inited)
        return;
    g_ops.mutex_lock(g_ops.ctx);
    for (sf = g_files; sf; sf = next)
    {
        next = sf->next;
        wipe_shared(sf);
        free(sf);
    }
    g_files = NULL;
    for (i = 0; i < KEK_CACHE_MAX; i++)
    {
        if (g_keks[i].used)
            OPENSSL_cleanse(g_keks[i].kek, OFS_ENC_KEK_LEN);
        g_keks[i].used = 0;
    }
    g_ops.mutex_unlock(g_ops.ctx);
    g_inited = 0;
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
    return slash ? slash + 1 : fs_path;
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

static int hidden_for(const char *fs_path, const char *kind, const char *nonce,
                      char *out, size_t out_len)
{
    char parent[PVFS_PATH_MAX];
    unsigned long long h = (unsigned long long) fnv1a64(base_name(fs_path));
    int n;

    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return -1;
    if (nonce)
    {
        if (strcmp(parent, "/") == 0)
            n = snprintf(out, out_len, "/.ofs1%s.%016llx.%s", kind, h, nonce);
        else
            n = snprintf(out, out_len, "%s/.ofs1%s.%016llx.%s",
                         parent, kind, h, nonce);
    }
    else if (strcmp(parent, "/") == 0)
        n = snprintf(out, out_len, "/.ofs1%s.%016llx", kind, h);
    else
        n = snprintf(out, out_len, "%s/.ofs1%s.%016llx", parent, kind, h);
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
    /* Drop only this name from the cache.  A rewrite replaces the handle,
       and a stale cached handle makes the next lookup miss the object. */
    {
        char dir[PVFS_PATH_MAX];
        PVFS_object_ref parent;
        PVFS_sysresp_lookup presp;
        char pbuf[PVFS_PATH_MAX];
        if (parent_path(path, dir, sizeof(dir)) == 0)
        {
            strcpy(pbuf, dir);
            memset(&presp, 0, sizeof(presp));
            if (PVFS_sys_lookup(fs_id, pbuf, cred, &presp,
                                PVFS2_LOOKUP_LINK_NO_FOLLOW, NULL) == 0)
            {
                parent = presp.ref;
                PINT_ncache_invalidate(base_name(path), &parent);
            }
        }
    }
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_lookup(fs_id, writable, cred, &resp,
                          PVFS2_LOOKUP_LINK_NO_FOLLOW, NULL);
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

    if (parent_path(path, dir, sizeof(dir)) != 0)
        return -PVFS_EINVAL;
    if (strlen(base_name(path)) + 1 > entry_len)
        return -PVFS_ENAMETOOLONG;
    strcpy(entry, base_name(path));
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

static int io_some(PVFS_object_ref ref, PVFS_credential *cred,
                   enum PVFS_io_type type, uint64_t off, void *buf, uint64_t len)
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

static int io_stream(PVFS_object_ref ref, PVFS_credential *cred,
                     enum PVFS_io_type type, uint64_t off,
                     unsigned char *buf, uint64_t len)
{
    uint64_t done = 0;

    while (done < len)
    {
        uint64_t n = len - done;
        int ret;

        if (n > IO_CHUNK)
            n = IO_CHUNK;
        ret = io_some(ref, cred, type, off + done, buf + done, n);
        if (ret != 0)
            return ret;
        done += n;
    }
    return 0;
}

static int get_xattr(PVFS_object_ref ref, PVFS_credential *cred,
                     const char *name, char *val, size_t val_len, size_t *read_len)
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
    else if (val_len)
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

static int create_entry(PVFS_fs_id fs_id, const char *path, PVFS_credential *cred,
                        unsigned perms, PVFS_object_ref *ref)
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
    int i, slot = -1;

    if (kek_id == NULL || g_load_kek == NULL)
        return -1;
#ifdef _WIN32
    EnterCriticalSection(&g_kek_mu);
#else
    pthread_mutex_lock(&g_kek_mu);
#endif
    for (i = 0; i < KEK_CACHE_MAX; i++)
    {
        if (g_keks[i].used && strcmp(g_keks[i].id, kek_id) == 0)
        {
            memcpy(kek, g_keks[i].kek, OFS_ENC_KEK_LEN);
#ifdef _WIN32
            LeaveCriticalSection(&g_kek_mu);
#else
            pthread_mutex_unlock(&g_kek_mu);
#endif
            return 0;
        }
        if (!g_keks[i].used && slot < 0)
            slot = i;
    }
#ifdef _WIN32
    LeaveCriticalSection(&g_kek_mu);
#else
    pthread_mutex_unlock(&g_kek_mu);
#endif
    if (g_load_kek(g_kek_ctx, kek_id, kek) != 0)
        return -1;
    if (slot >= 0)
    {
#ifdef _WIN32
        EnterCriticalSection(&g_kek_mu);
#else
        pthread_mutex_lock(&g_kek_mu);
#endif
        strncpy(g_keks[slot].id, kek_id, sizeof(g_keks[slot].id) - 1);
        memcpy(g_keks[slot].kek, kek, OFS_ENC_KEK_LEN);
        g_keks[slot].used = 1;
#ifdef _WIN32
        LeaveCriticalSection(&g_kek_mu);
#else
        pthread_mutex_unlock(&g_kek_mu);
#endif
    }
    return 0;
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
    char parent[PVFS_PATH_MAX], pbuf[OFS_ENC_POLICY_MAX + 1];
    PVFS_object_ref pref, dref;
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
    if (hdr && PINT_enc_header_decode(hbuf, *hlen, hdr) != OFS_ENC_OK)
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

static int cred_allows(PVFS_object_ref ref, PVFS_credential *cred, int write)
{
    PVFS_sys_attr attr;
    int ret, bit;
    int i;

    ret = getattr_all(ref, cred, &attr);
    if (ret != 0)
        return ret;
    if (attr.objtype & PVFS_TYPE_SYMLINK)
    {
        PVFS_util_release_sys_attr(&attr);
        return -PVFS_ELOOP;
    }
    if (cred->userid == 0 || cred->userid == PVFS_UID_MAX)
    {
        PVFS_util_release_sys_attr(&attr);
        return 0;
    }
    bit = write ? 2 : 4;
    if (attr.owner == cred->userid)
        ret = (attr.perms & (bit << 6)) ? 0 : -PVFS_EACCES;
    else
    {
        ret = -PVFS_EACCES;
        if (cred->group_array)
        {
            for (i = 0; i < (int) cred->num_groups; i++)
            {
                if (cred->group_array[i] == attr.group &&
                    (attr.perms & (bit << 3)))
                    ret = 0;
            }
        }
        if (ret != 0 && (attr.perms & bit))
            ret = 0;
    }
    PVFS_util_release_sys_attr(&attr);
    return ret;
}

/* Lock record is an xattr.  The waiter remembers the record and the
   monotonic time it first saw that exact record. */
struct lock_view
{
    char id[17];
    unsigned seq;
    char tmp[PVFS_NAME_MAX + 1];
    char raw[256];
};

static int read_lock(PVFS_fs_id fs_id, const char *lpath, PVFS_credential *cred,
                     struct lock_view *view)
{
    PVFS_object_ref ref;
    size_t n = 0;
    int ret;

    memset(view, 0, sizeof(*view));
    ret = lookup_path(fs_id, lpath, cred, &ref);
    if (ret != 0)
        return ret;
    ret = get_xattr(ref, cred, LOCK_XATTR, view->raw, sizeof(view->raw), &n);
    if (ret != 0)
        return ret;
    if (sscanf(view->raw, "OFSLOCK2 id=%16s seq=%u tmp=%255s",
               view->id, &view->seq, view->tmp) < 2)
        return -PVFS_EINVAL;
    return 0;
}

static int write_lock_record(PVFS_object_ref ref, PVFS_credential *cred,
                             const char *id, unsigned seq, const char *tmp)
{
    char raw[256];

    snprintf(raw, sizeof(raw), "OFSLOCK2 id=%s seq=%u tmp=%s",
             id, seq, tmp ? tmp : "-");
    return set_xattr(ref, cred, LOCK_XATTR, raw, strlen(raw) + 1);
}

static int take_lock(PVFS_fs_id fs_id, const char *fs_path, PVFS_credential *cred,
                     char *lpath, size_t lpath_len, char *lock_id,
                     PVFS_object_ref *lock_ref)
{
    struct lock_view seen, now;
    uint64_t first = 0;
    int tries, ret;

    if (hidden_for(fs_path, "l", NULL, lpath, lpath_len) != 0)
        return -PVFS_EINVAL;
    for (tries = 0; tries < 400; tries++)
    {
        unsigned char rnd[8];
        int i;

        ret = create_entry(fs_id, lpath, cred, 0666, lock_ref);
        if (ret == 0)
        {
            if (RAND_bytes(rnd, sizeof(rnd)) != 1)
            {
                remove_path(fs_id, lpath, cred);
                return -PVFS_EIO;
            }
            for (i = 0; i < 8; i++)
                sprintf(lock_id + i * 2, "%02x", rnd[i]);
            lock_id[16] = '\0';
            if (write_lock_record(*lock_ref, cred, lock_id, 1, "-") != 0)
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
        ret = read_lock(fs_id, lpath, cred, &now);
        if (ret != 0)
        {
            /* Incomplete lock: use server mtime with generous skew. */
            PVFS_object_ref ref;
            PVFS_sys_attr attr;
            if (lookup_path(fs_id, lpath, cred, &ref) == 0 &&
                getattr_all(ref, cred, &attr) == 0)
            {
                time_t age = time(NULL) - (time_t) attr.mtime;
                PVFS_util_release_sys_attr(&attr);
                if (age > (time_t) (g_lease_ms / 1000u + 120u))
                    remove_path(fs_id, lpath, cred);
            }
            g_ops.sleep_ms(g_ops.ctx, 50);
            continue;
        }
        if (first == 0 || strcmp(seen.raw, now.raw) != 0)
        {
            seen = now;
            first = g_ops.now_ms(g_ops.ctx);
        }
        else if (g_ops.now_ms(g_ops.ctx) - first >= g_lease_ms)
        {
            struct lock_view again;
            /* Break only the record we observed.  A new owner changes it. */
            if (read_lock(fs_id, lpath, cred, &again) == 0 &&
                strcmp(again.raw, seen.raw) == 0)
            {
                if (again.tmp[0] && strcmp(again.tmp, "-") != 0)
                {
                    char parent[PVFS_PATH_MAX], orphan[PVFS_PATH_MAX];
                    PVFS_object_ref tref, dref;
                    if (parent_path(fs_path, parent, sizeof(parent)) == 0)
                    {
                        if (strcmp(parent, "/") == 0)
                            snprintf(orphan, sizeof(orphan), "/%s", again.tmp);
                        else
                            snprintf(orphan, sizeof(orphan), "%s/%s",
                                     parent, again.tmp);
                        if (lookup_path(fs_id, orphan, cred, &tref) == 0)
                        {
                            if (lookup_path(fs_id, fs_path, cred, &dref) != 0 ||
                                dref.handle != tref.handle)
                                remove_path(fs_id, orphan, cred);
                        }
                    }
                }
                remove_path(fs_id, lpath, cred);
            }
            first = 0;
            continue;
        }
        g_ops.sleep_ms(g_ops.ctx, 50);
    }
    return -PVFS_EAGAIN;
}

static void drop_lock(PVFS_fs_id fs_id, const char *lpath, PVFS_credential *cred,
                      const char *lock_id)
{
    struct lock_view view;

    if (fault_hit("crash-unlock"))
        abort();
    if (read_lock(fs_id, lpath, cred, &view) == 0 &&
        strcmp(view.id, lock_id) == 0)
        remove_path(fs_id, lpath, cred);
}

static int refresh_lock(PVFS_object_ref lock_ref, PVFS_credential *cred,
                        const char *lock_id, unsigned *seq, const char *tmp)
{
    (*seq)++;
    return write_lock_record(lock_ref, cred, lock_id, *seq, tmp);
}

static int is_acl_name(const char *name)
{
    return strstr(name, "acl") != NULL;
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
        {
            PVFS_util_release_sys_attr(&attr);
            return ret;
        }
        for (i = 0; i < list.nkey; i++)
        {
            char val[8192];
            size_t vlen = 0;
            const char *name = list.key_array[i].buffer;
            int gr;

            if (name == NULL || name[0] == '\0')
                continue;
            if (strcmp(name, OFS_ENC_XATTR_NAME) == 0 ||
                strcmp(name, "user.ofs.enc.bind") == 0)
                continue;
            gr = get_xattr(src, cred, name, val, sizeof(val), &vlen);
            if (gr == 1)
                continue;
            if (gr != 0 || set_xattr(dst, cred, name, val, vlen) != 0)
            {
                PVFS_util_release_sys_attr(&attr);
                return is_acl_name(name) ? -PVFS_EACCES : -PVFS_EIO;
            }
        }
        token = list.token;
    } while (list.nkey == 16);

    memset(&set, 0, sizeof(set));
    set.perms = attr.perms;
    set.mask = PVFS_ATTR_SYS_PERM;
    ret = PVFS_sys_setattr(dst, set, cred, NULL);
    if (ret != 0)
    {
        PVFS_util_release_sys_attr(&attr);
        return ret;
    }
    memset(&set, 0, sizeof(set));
    set.group = attr.group;
    set.mask = PVFS_ATTR_SYS_GID;
    (void) PVFS_sys_setattr(dst, set, cred, NULL);
    memset(&set, 0, sizeof(set));
    set.owner = attr.owner;
    set.mask = PVFS_ATTR_SYS_UID;
    (void) PVFS_sys_setattr(dst, set, cred, NULL);
    PVFS_util_release_sys_attr(&attr);
    return 0;
}

static int encrypt_stream(PVFS_object_ref ref, PVFS_credential *cred,
                          const unsigned char *plain, uint64_t plain_size,
                          uint32_t cs, const unsigned char *kek,
                          const char *kek_id, char *hbuf, size_t hbuf_len,
                          size_t *hlen)
{
    PINT_enc_header hdr;
    PINT_enc_ctx ctx;
    unsigned char oid[OFS_ENC_OID_LEN];
    unsigned char *ct;
    uint64_t n, i, disk, batch;
    int ret;

    PINT_enc_oid_from_handle((uint32_t) ref.fs_id, (uint64_t) ref.handle, oid);
    memset(&ctx, 0, sizeof(ctx));
    if (PINT_enc_ctx_create(&ctx, oid, plain_size, cs, kek, kek_id, &hdr) != OFS_ENC_OK)
        return -PVFS_EIO;
    disk = PINT_enc_disk_size(plain_size, cs);
    n = PINT_enc_chunk_count(plain_size, cs);
    batch = IO_CHUNK / (cs + OFS_ENC_TAG_LEN);
    if (batch < 1)
        batch = 1;
    ct = (unsigned char *) malloc((size_t) (batch * (cs + OFS_ENC_TAG_LEN)));
    if (ct == NULL)
    {
        PINT_enc_ctx_cleanse(&ctx);
        return -PVFS_ENOMEM;
    }
    for (i = 0; i < n; )
    {
        uint64_t j, count = n - i;
        uint64_t clen = 0;
        if (count > batch)
            count = batch;
        for (j = 0; j < count; j++)
        {
            uint32_t plen = PINT_enc_chunk_plain_len(plain_size, cs, i + j);
            const unsigned char *src = plain ? plain + (i + j) * cs
                                             : (const unsigned char *) "";
            if (PINT_enc_encrypt_chunk(&ctx, i + j, src, plen, ct + clen) != OFS_ENC_OK)
            {
                free(ct);
                PINT_enc_ctx_cleanse(&ctx);
                return -PVFS_EIO;
            }
            clen += plen + OFS_ENC_TAG_LEN;
        }
        ret = io_stream(ref, cred, PVFS_IO_WRITE, i * (cs + OFS_ENC_TAG_LEN),
                        ct, clen);
        if (ret != 0)
        {
            free(ct);
            PINT_enc_ctx_cleanse(&ctx);
            return ret;
        }
        i += count;
    }
    free(ct);
    PINT_enc_ctx_cleanse(&ctx);
    (void) disk;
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

static int fill_shared(struct shared_file *sf, PVFS_credential *cred)
{
    PINT_enc_header hdr;
    int ret;

    sf->hdr_len = 0;
    sf->hdr[0] = '\0';
    ret = read_header(sf->ref, cred, sf->hdr, sizeof(sf->hdr), &sf->hdr_len, &hdr);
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
    sf->kek_id[sizeof(sf->kek_id) - 1] = '\0';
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
    ret = io_stream(sf->ref, cred, PVFS_IO_READ, disk_off, ct, disk_len);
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
        if (PINT_enc_decrypt_chunk(&sf->ctx, first + i,
                                   ct + i * (sf->chunk_size + OFS_ENC_TAG_LEN),
                                   plen + OFS_ENC_TAG_LEN,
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

    if (sf->cache)
        return 0;
    if (sf->plain_size > OFS_ENC_STORE_CACHE_MAX)
        return -PVFS_ENOMEM;
    plain = (unsigned char *) calloc(1, (size_t) (sf->plain_size ? sf->plain_size : 1));
    if (plain == NULL)
        return -PVFS_ENOMEM;
    if (sf->plain_size)
    {
        ret = decrypt_range(sf, cred, plain, 0, (uint32_t) sf->plain_size, &got);
        if (ret != 0 || got != (uint32_t) sf->plain_size)
        {
            free(plain);
            return ret != 0 ? ret : -PVFS_EIO;
        }
    }
    sf->cache = plain;
    sf->cache_cap = sf->plain_size ? sf->plain_size : 1;
    return 0;
}

static int reload_from_path(struct shared_file *sf, PVFS_credential *cred)
{
    PVFS_object_ref cur;
    PINT_enc_header hdr;
    char hbuf[HDR_CMP_MAX];
    size_t hlen = 0;
    int ret;

    ret = lookup_path(sf->fs_id, sf->path, cred, &cur);
    if (ret != 0)
        return ret;
    ret = read_header(cur, cred, hbuf, sizeof(hbuf), &hlen, &hdr);
    if (ret != 0)
        return ret == 1 ? -PVFS_EINVAL : ret;
    if (sf->encrypted && strcmp(hdr.kek_id, sf->kek_id) != 0)
        return -PVFS_EINVAL;
    sf->ref = cur;
    if (sf->cache)
    {
        OPENSSL_cleanse(sf->cache, (size_t) sf->cache_cap);
        free(sf->cache);
        sf->cache = NULL;
        sf->cache_cap = 0;
    }
    return fill_shared(sf, cred);
}

static void note_range(struct shared_file *sf, uint64_t off, uint64_t len)
{
    if (sf->full_dirty || len == 0)
        return;
    if (sf->nranges >= MAX_RANGES)
    {
        sf->full_dirty = 1;
        return;
    }
    sf->ranges[sf->nranges].off = off;
    sf->ranges[sf->nranges].len = len;
    sf->nranges++;
}

static int ranges_conflict(struct shared_file *sf, const unsigned char *fresh,
                           uint64_t fresh_size)
{
    int i;

    if (sf->full_dirty || sf->base == NULL)
        return 1;
    for (i = 0; i < sf->nranges; i++)
    {
        uint64_t off = sf->ranges[i].off;
        uint64_t len = sf->ranges[i].len;
        uint64_t j;
        for (j = 0; j < len; j++)
        {
            unsigned char b = (off + j < sf->base_size) ? sf->base[off + j] : 0;
            unsigned char n = (off + j < fresh_size) ? fresh[off + j] : 0;
            if (b != n)
                return 1;
        }
    }
    return 0;
}

int ofs_enc_store_stat(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_credential *cred, int *encrypted, uint64_t *plain_size)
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
    ret = encrypt_stream(ref, cred, NULL, 0, cs, kek, kek_id,
                         hbuf, sizeof(hbuf), &hlen);
    OPENSSL_cleanse(kek, sizeof(kek));
    if (fault_hit("seal") || fault_hit("crash-seal"))
        return -PVFS_EIO;
    return ret;
}

static struct shared_file *find_shared(PVFS_fs_id fs_id, const char *path)
{
    struct shared_file *sf;

    for (sf = g_files; sf; sf = sf->next)
    {
        if (sf->fs_id == fs_id && strcmp(sf->path, path) == 0)
            return sf;
    }
    return NULL;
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
    ret = cred_allows(ref, cred, 0);
    if (ret != 0 && ret != -PVFS_ELOOP)
    {
        free(h);
        return ret;
    }

    g_ops.mutex_lock(g_ops.ctx);
    sf = find_shared(fs_id, fs_path);
    if (sf == NULL)
    {
        sf = (struct shared_file *) calloc(1, sizeof(*sf));
        if (sf == NULL)
        {
            g_ops.mutex_unlock(g_ops.ctx);
            free(h);
            return -PVFS_ENOMEM;
        }
#ifdef _WIN32
        InitializeCriticalSection(&sf->mu);
#else
        pthread_mutex_init(&sf->mu, NULL);
#endif
        sf->fs_id = fs_id;
        strncpy(sf->path, fs_path, sizeof(sf->path) - 1);
        if (lookup_path(fs_id, fs_path, cred, &sf->ref) != 0)
            sf->ref = ref;
        ret = fill_shared(sf, cred);
        if (ret != 0)
        {
            g_ops.mutex_unlock(g_ops.ctx);
            wipe_shared(sf);
            free(sf);
            free(h);
            return ret;
        }
        sf->next = g_files;
        g_files = sf;
    }
    else
    {
        /* Reopening drops a clean cache so a later reader does not keep
           a previous handle's bytes.  A dirty cache stays shared. */
        file_lock(sf);
        if (!sf->dirty && sf->cache)
        {
            OPENSSL_cleanse(sf->cache, (size_t) sf->cache_cap);
            free(sf->cache);
            sf->cache = NULL;
            sf->cache_cap = 0;
        }
        file_unlock(sf);
        ret = cred_allows(sf->ref, cred, 0);
        if (ret != 0)
        {
            g_ops.mutex_unlock(g_ops.ctx);
            free(h);
            return ret;
        }
    }
    sf->refs++;
    h->sf = sf;
    g_ops.mutex_unlock(g_ops.ctx);
    *out = h;
    return 0;
}

void ofs_enc_store_close(ofs_enc_handle *h)
{
    struct shared_file *sf, **pp;

    if (h == NULL)
        return;
    g_ops.mutex_lock(g_ops.ctx);
    sf = h->sf;
    if (sf)
    {
        sf->refs--;
        if (sf->refs <= 0)
        {
            for (pp = &g_files; *pp; pp = &(*pp)->next)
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
    g_ops.mutex_unlock(g_ops.ctx);
    free(h);
}

int ofs_enc_store_encrypted(ofs_enc_handle *h)
{
    return h && h->sf ? h->sf->encrypted : 0;
}

int ofs_enc_store_dirty(ofs_enc_handle *h)
{
    return h && h->sf ? h->sf->dirty : 0;
}

uint64_t ofs_enc_store_plain_size(ofs_enc_handle *h)
{
    return h && h->sf ? h->sf->plain_size : 0;
}

PVFS_object_ref ofs_enc_store_ref(ofs_enc_handle *h)
{
    PVFS_object_ref z;
    memset(&z, 0, sizeof(z));
    return h && h->sf ? h->sf->ref : z;
}

const char *ofs_enc_store_kek_id(ofs_enc_handle *h)
{
    return h && h->sf ? h->sf->kek_id : "";
}

int ofs_enc_store_handle_blocked(ofs_enc_handle *h, PVFS_credential *cred)
{
    struct shared_file *sf;
    int blocked;

    if (h == NULL || h->sf == NULL)
        return 0;
    sf = h->sf;
    file_lock(sf);
    if (sf->blocked_known)
    {
        blocked = sf->blocked;
        file_unlock(sf);
        return blocked;
    }
    file_unlock(sf);
    blocked = ofs_enc_store_plaintext_blocked(sf->fs_id, sf->path, cred);
    /* A stored header means the handle must not treat the object as plaintext. */
    if (!sf->encrypted)
    {
        int enc = 0;
        if (ofs_enc_store_stat(sf->fs_id, sf->path, cred, &enc, NULL) == 0 && enc)
            blocked = 1;
    }
    file_lock(sf);
    sf->blocked = blocked;
    sf->blocked_known = 1;
    file_unlock(sf);
    return blocked;
}

int ofs_enc_store_read(ofs_enc_handle *h, PVFS_credential *cred,
                       void *buf, uint64_t off, uint32_t len, uint32_t *done)
{
    struct shared_file *sf;
    int ret;

    if (h == NULL || h->sf == NULL || done == NULL)
        return -PVFS_EINVAL;
    *done = 0;
    sf = h->sf;
    file_lock(sf);
    if (!sf->encrypted)
    {
        file_unlock(sf);
        return -PVFS_EINVAL;
    }
    if (sf->cache)
    {
        if (off >= sf->plain_size)
        {
            file_unlock(sf);
            return 0;
        }
        if (off + len > sf->plain_size)
            len = (uint32_t) (sf->plain_size - off);
        memcpy(buf, sf->cache + off, len);
        *done = len;
        file_unlock(sf);
        return 0;
    }
    ret = decrypt_range(sf, cred, buf, off, len, done);
    if (ret != 0 && !sf->dirty)
    {
        if (reload_from_path(sf, cred) == 0)
            ret = decrypt_range(sf, cred, buf, off, len, done);
    }
    file_unlock(sf);
    return ret;
}

int ofs_enc_store_write(ofs_enc_handle *h, PVFS_credential *cred,
                        const void *buf, uint64_t off, uint32_t len)
{
    struct shared_file *sf;
    uint64_t new_size;
    unsigned char *grown;
    int ret;

    if (h == NULL || h->sf == NULL)
        return -PVFS_EINVAL;
    sf = h->sf;
    file_lock(sf);
    if (!sf->encrypted)
    {
        file_unlock(sf);
        return -PVFS_EINVAL;
    }
    ret = cred_allows(sf->ref, cred, 1);
    if (ret != 0)
    {
        file_unlock(sf);
        return ret;
    }
    if (!sf->dirty)
    {
        ret = reload_from_path(sf, cred);
        if (ret != 0)
        {
            file_unlock(sf);
            return ret;
        }
    }
    new_size = sf->plain_size;
    if (off + len > new_size)
        new_size = off + len;
    if (new_size > OFS_ENC_STORE_CACHE_MAX)
    {
        file_unlock(sf);
        return -PVFS_ENOMEM;
    }
    ret = cache_load(sf, cred);
    if (ret == 0 && sf->base == NULL)
    {
        sf->base_size = sf->plain_size;
        sf->base = (unsigned char *) malloc((size_t) (sf->base_size ? sf->base_size : 1));
        if (sf->base == NULL)
            ret = -PVFS_ENOMEM;
        else if (sf->base_size)
            memcpy(sf->base, sf->cache, (size_t) sf->base_size);
    }
    if (ret == 0 && new_size > sf->cache_cap)
    {
        grown = (unsigned char *) realloc(sf->cache, (size_t) new_size);
        if (grown == NULL)
            ret = -PVFS_ENOMEM;
        else
        {
            if (new_size > sf->cache_cap)
                memset(grown + sf->cache_cap, 0, (size_t) (new_size - sf->cache_cap));
            sf->cache = grown;
            sf->cache_cap = new_size;
        }
    }
    if (ret == 0 && len)
        memcpy(sf->cache + off, buf, len);
    if (ret == 0)
    {
        sf->plain_size = new_size;
        sf->dirty = 1;
        note_range(sf, off, len);
    }
    file_unlock(sf);
    return ret;
}

static int publish_locked(struct shared_file *sf, PVFS_credential *cred,
                          const char *tmp, PVFS_object_ref tmp_ref,
                          const char *hbuf, size_t hlen,
                          const char *lpath, const char *lock_id)
{
    char now_hdr[HDR_CMP_MAX];
    size_t now_len = 0;
    PVFS_object_ref cur, staged;
    struct lock_view view;
    int ret;

    if (read_lock(sf->fs_id, lpath, cred, &view) != 0 ||
        strcmp(view.id, lock_id) != 0)
        return -PVFS_EAGAIN;
    ret = lookup_path(sf->fs_id, sf->path, cred, &cur);
    if (ret != 0)
        return ret;
    if (read_header(cur, cred, now_hdr, sizeof(now_hdr), &now_len, NULL) != 0)
        return -PVFS_EIO;
    if (sf->hdr_len != now_len || memcmp(sf->hdr, now_hdr, now_len) != 0)
        return OFS_ENC_STORE_ECONFLICT;

    ret = rename_path(sf->fs_id, tmp, sf->path, cred);
    if (fault_hit("crash-rename"))
        abort();
    if (ret != 0 || fault_hit("rename"))
    {
        /* Unknown outcome: delete the staged object only if the name
           does not already point at it. */
        if (lookup_path(sf->fs_id, sf->path, cred, &cur) == 0 &&
            lookup_path(sf->fs_id, tmp, cred, &staged) == 0 &&
            cur.handle == staged.handle)
            ret = 0;
        else if (lookup_path(sf->fs_id, tmp, cred, &staged) == 0)
            remove_path(sf->fs_id, tmp, cred);
        if (ret != 0)
            return ret;
    }
    if (lookup_path(sf->fs_id, sf->path, cred, &sf->ref) != 0)
        return -PVFS_EIO;
    memcpy(sf->hdr, hbuf, hlen);
    sf->hdr_len = hlen;
    sf->hdr[hlen] = '\0';
    return fill_shared(sf, cred);
}

static int publish_rewrite(struct shared_file *sf, PVFS_credential *cred)
{
    char tmp[PVFS_PATH_MAX], lpath[PVFS_PATH_MAX], lock_id[17], nonce[9];
    PVFS_object_ref tmp_ref, lock_ref, cur;
    PVFS_sys_attr attr;
    unsigned char kek[OFS_ENC_KEK_LEN], rnd[4];
    char hbuf[OFS_ENC_HDR_MAX];
    size_t hlen = 0;
    unsigned seq = 1;
    int ret, i;

    if (getattr_all(sf->ref, cred, &attr) == 0)
    {
        if (attr.objtype & PVFS_TYPE_SYMLINK)
        {
            PVFS_util_release_sys_attr(&attr);
            return -PVFS_ELOOP;
        }
        PVFS_util_release_sys_attr(&attr);
    }

    if (RAND_bytes(rnd, sizeof(rnd)) != 1)
        return -PVFS_EIO;
    for (i = 0; i < 4; i++)
        sprintf(nonce + i * 2, "%02x", rnd[i]);
    if (hidden_for(sf->path, "t", nonce, tmp, sizeof(tmp)) != 0)
        return -PVFS_EINVAL;

    /* Stage and encrypt before taking the lock. */
    ret = create_entry(sf->fs_id, tmp, cred, 0600, &tmp_ref);
    if (fault_hit("crash-create"))
        abort();
    if (ret != 0 || fault_hit("create"))
    {
        if (ret == 0)
            remove_path(sf->fs_id, tmp, cred);
        return ret != 0 ? ret : -PVFS_EIO;
    }
    if (load_kek(sf->kek_id, kek) != 0)
    {
        remove_path(sf->fs_id, tmp, cred);
        return -PVFS_EACCES;
    }
    ret = encrypt_stream(tmp_ref, cred, sf->cache, sf->plain_size, sf->chunk_size,
                         kek, sf->kek_id, hbuf, sizeof(hbuf), &hlen);
    OPENSSL_cleanse(kek, sizeof(kek));
    if (ret != 0)
    {
        remove_path(sf->fs_id, tmp, cred);
        return ret;
    }
    if (lookup_path(sf->fs_id, sf->path, cred, &cur) == 0)
        ret = copy_meta(cur, tmp_ref, cred);
    if (fault_hit("crash-meta"))
        abort();
    if (ret != 0 || fault_hit("meta"))
    {
        remove_path(sf->fs_id, tmp, cred);
        return ret != 0 ? ret : -PVFS_EIO;
    }

    ret = take_lock(sf->fs_id, sf->path, cred, lpath, sizeof(lpath),
                    lock_id, &lock_ref);
    if (ret != 0)
    {
        remove_path(sf->fs_id, tmp, cred);
        return ret;
    }
    refresh_lock(lock_ref, cred, lock_id, &seq, base_name(tmp));
    ret = publish_locked(sf, cred, tmp, tmp_ref, hbuf, hlen, lpath, lock_id);
    if (ret == OFS_ENC_STORE_ECONFLICT)
    {
        unsigned char *saved = sf->cache;
        unsigned char *base = sf->base;
        unsigned char *fresh = NULL;
        unsigned char *merged = NULL;
        uint64_t saved_size = sf->plain_size;
        uint64_t base_size = sf->base_size;
        struct dirty_range ranges[MAX_RANGES];
        int nranges = sf->nranges;
        int full = sf->full_dirty;
        int r;

        memcpy(ranges, sf->ranges, sizeof(ranges));
        sf->cache = NULL;
        sf->base = NULL;
        remove_path(sf->fs_id, tmp, cred);
        drop_lock(sf->fs_id, lpath, cred, lock_id);
        if (full || base == NULL || reload_from_path(sf, cred) != 0 ||
            sf->plain_size > OFS_ENC_STORE_CACHE_MAX)
        {
            free(saved);
            free(base);
            return OFS_ENC_STORE_ECONFLICT;
        }
        fresh = (unsigned char *) calloc(1, (size_t) (sf->plain_size ? sf->plain_size : 1));
        if (fresh == NULL)
        {
            free(saved);
            free(base);
            return -PVFS_ENOMEM;
        }
        if (sf->plain_size)
        {
            uint32_t got = 0;
            if (decrypt_range(sf, cred, fresh, 0, (uint32_t) sf->plain_size, &got) != 0)
            {
                free(fresh);
                free(saved);
                free(base);
                return OFS_ENC_STORE_ECONFLICT;
            }
        }
        sf->base = base;
        sf->base_size = base_size;
        sf->nranges = nranges;
        memcpy(sf->ranges, ranges, sizeof(ranges));
        sf->full_dirty = 0;
        if (ranges_conflict(sf, fresh, sf->plain_size))
        {
            free(fresh);
            free(saved);
            return OFS_ENC_STORE_ECONFLICT;
        }
        {
            uint64_t nsize = sf->plain_size;
            for (r = 0; r < nranges; r++)
            {
                if (ranges[r].off + ranges[r].len > nsize)
                    nsize = ranges[r].off + ranges[r].len;
            }
            if (saved_size > nsize)
                nsize = saved_size;
            merged = (unsigned char *) calloc(1, (size_t) (nsize ? nsize : 1));
            if (merged == NULL)
            {
                free(fresh);
                free(saved);
                return -PVFS_ENOMEM;
            }
            if (sf->plain_size)
                memcpy(merged, fresh, (size_t) sf->plain_size);
            for (r = 0; r < nranges; r++)
            {
                if (ranges[r].off + ranges[r].len <= saved_size)
                    memcpy(merged + ranges[r].off, saved + ranges[r].off,
                           (size_t) ranges[r].len);
            }
            free(sf->cache);
            sf->cache = merged;
            sf->cache_cap = nsize ? nsize : 1;
            sf->plain_size = nsize;
            sf->dirty = 1;
        }
        free(fresh);
        free(saved);
        return publish_rewrite(sf, cred);
    }
    drop_lock(sf->fs_id, lpath, cred, lock_id);
    if (ret != 0)
        log_msg("ofs-enc-store: rewrite publish failed");
    return ret;
}

int ofs_enc_store_flush(ofs_enc_handle *h, PVFS_credential *cred)
{
    struct shared_file *sf;
    int ret;

    if (h == NULL || h->sf == NULL)
        return -PVFS_EINVAL;
    sf = h->sf;
    file_lock(sf);
    if (!sf->dirty)
    {
        file_unlock(sf);
        return 0;
    }
    if (sf->cache == NULL && cache_load(sf, cred) != 0)
    {
        file_unlock(sf);
        return -PVFS_EIO;
    }
    ret = publish_rewrite(sf, cred);
    if (ret == 0)
    {
        sf->dirty = 0;
        sf->nranges = 0;
        sf->full_dirty = 0;
        if (sf->base)
        {
            free(sf->base);
            sf->base = NULL;
            sf->base_size = 0;
        }
    }
    else
        log_msg("ofs-enc-store: flush failed");
    file_unlock(sf);
    return ret;
}

int ofs_enc_store_truncate(ofs_enc_handle *h, PVFS_credential *cred,
                           uint64_t new_size)
{
    struct shared_file *sf;
    unsigned char *grown;
    int ret;

    if (h == NULL || h->sf == NULL)
        return -PVFS_EINVAL;
    sf = h->sf;
    file_lock(sf);
    if (!sf->encrypted)
    {
        file_unlock(sf);
        return -PVFS_EINVAL;
    }
    ret = cred_allows(sf->ref, cred, 1);
    if (ret == 0 && !sf->dirty)
        ret = reload_from_path(sf, cred);
    if (ret != 0)
    {
        file_unlock(sf);
        return ret;
    }
    if (new_size == sf->plain_size && !sf->dirty)
    {
        file_unlock(sf);
        return 0;
    }
    if (new_size > OFS_ENC_STORE_CACHE_MAX)
    {
        file_unlock(sf);
        return -PVFS_ENOMEM;
    }
    ret = cache_load(sf, cred);
    if (ret == 0 && sf->base == NULL)
    {
        sf->base_size = sf->plain_size;
        sf->base = (unsigned char *) malloc((size_t) (sf->base_size ? sf->base_size : 1));
        if (sf->base && sf->base_size)
            memcpy(sf->base, sf->cache, (size_t) sf->base_size);
    }
    if (ret == 0 && new_size > sf->cache_cap)
    {
        grown = (unsigned char *) realloc(sf->cache, (size_t) (new_size ? new_size : 1));
        if (grown == NULL)
            ret = -PVFS_ENOMEM;
        else
        {
            sf->cache = grown;
            sf->cache_cap = new_size ? new_size : 1;
        }
    }
    if (ret == 0 && new_size > sf->plain_size)
        memset(sf->cache + sf->plain_size, 0, (size_t) (new_size - sf->plain_size));
    if (ret == 0)
    {
        note_range(sf, new_size < sf->plain_size ? new_size : sf->plain_size,
                   new_size < sf->plain_size ? sf->plain_size - new_size
                                             : new_size - sf->plain_size);
        sf->plain_size = new_size;
        sf->dirty = 1;
    }
    file_unlock(sf);
    /* Defer the rewrite so overwrite plus writes publish once. */
    return ret;
}

int ofs_enc_store_set_path(ofs_enc_handle *h, const char *fs_path)
{
    if (h == NULL || h->sf == NULL || fs_path == NULL)
        return -PVFS_EINVAL;
    g_ops.mutex_lock(g_ops.ctx);
    strncpy(h->sf->path, fs_path, sizeof(h->sf->path) - 1);
    h->sf->path[sizeof(h->sf->path) - 1] = '\0';
    g_ops.mutex_unlock(g_ops.ctx);
    return 0;
}

void ofs_enc_store_invalidate(PVFS_fs_id fs_id, const char *fs_path)
{
    struct shared_file *sf, **pp;
    size_t n;

    if (!g_inited || fs_path == NULL)
        return;
    n = strlen(fs_path);
    g_ops.mutex_lock(g_ops.ctx);
    pp = &g_files;
    while (*pp)
    {
        sf = *pp;
        if (sf->fs_id == fs_id &&
            (strcmp(sf->path, fs_path) == 0 ||
             (strncmp(sf->path, fs_path, n) == 0 && sf->path[n] == '/')))
        {
            *pp = sf->next;
            wipe_shared(sf);
            free(sf);
        }
        else
            pp = &sf->next;
    }
    g_ops.mutex_unlock(g_ops.ctx);
}

void ofs_enc_store_rename_prefix(PVFS_fs_id fs_id, const char *old_path,
                                 const char *new_path)
{
    struct shared_file *sf;
    size_t n;

    if (!g_inited || old_path == NULL || new_path == NULL)
        return;
    n = strlen(old_path);
    g_ops.mutex_lock(g_ops.ctx);
    for (sf = g_files; sf; sf = sf->next)
    {
        if (sf->fs_id != fs_id)
            continue;
        if (strcmp(sf->path, old_path) == 0)
        {
            strncpy(sf->path, new_path, sizeof(sf->path) - 1);
            sf->path[sizeof(sf->path) - 1] = '\0';
        }
        else if (strncmp(sf->path, old_path, n) == 0 && sf->path[n] == '/')
        {
            char next[PVFS_PATH_MAX];
            snprintf(next, sizeof(next), "%s%s", new_path, sf->path + n);
            strncpy(sf->path, next, sizeof(sf->path) - 1);
            sf->path[sizeof(sf->path) - 1] = '\0';
        }
    }
    g_ops.mutex_unlock(g_ops.ctx);
}
