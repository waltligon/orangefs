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
#include "ncache.h"

#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#include <unistd.h>
#endif

#define IO_CHUNK (1024u * 1024u)
#define HDR_CMP_MAX OFS_ENC_HDR_MAX
#define LOCK_XATTR "user.ofs.enc.lck"
#define KEK_CACHE_MAX 8
#define LOCK_OBS_MAX 32
#define ORPHAN_AGE_SEC 3600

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
    int dead;
    int conflicted;
    int refs;
    int blocked_known;
    int blocked;
    PVFS_uid owner_uid;
    unsigned char *owner_cert;
    int owner_cert_len;
    uint64_t plain_size;
    uint32_t chunk_size;
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    char hdr[HDR_CMP_MAX];
    size_t hdr_len;
    unsigned char *cache;
    uint64_t cache_cap;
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
    int write_checked;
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
static unsigned g_publish_count;

struct lock_obs
{
    char path[PVFS_PATH_MAX];
    char raw[256];
    uint64_t first_ms;
    int used;
};
static struct lock_obs g_obs[LOCK_OBS_MAX];
#ifdef _WIN32
static CRITICAL_SECTION g_obs_mu;
#else
static pthread_mutex_t g_obs_mu = PTHREAD_MUTEX_INITIALIZER;
#endif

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
    InitializeCriticalSection(&g_obs_mu);
    return TRUE;
}
#endif

/* Initialize every static lock.  Safe from init and from each locker,
   including when the caller passed custom ops and never uses def_lock. */
static void locks_ensure(void)
{
#ifdef _WIN32
    InitOnceExecuteOnce(&g_once, once_init, NULL, NULL);
#endif
}

#ifdef _WIN32
static void def_lock(void *ctx)
{
    (void) ctx;
    locks_ensure();
    EnterCriticalSection(&g_table);
}
static void def_unlock(void *ctx)
{
    (void) ctx;
    locks_ensure();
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
    /* The store encrypts, decrypts and stages OFSENC1 objects itself, so
       this client is encryption-aware.  Without the declaration an
       enforcing server refuses its creates, lock files, staged rewrites
       and ciphertext reads inside encrypted directories. */
    PVFS_sys_enc_set_aware(1);
    if (ops != NULL && ops->now_ms && ops->sleep_ms &&
        ops->mutex_lock && ops->mutex_unlock)
        g_ops = *ops;
    else
        ofs_enc_store_default_ops(&g_ops);
    locks_ensure();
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
    PINT_enc_ctx_cleanse(&sf->ctx);
    free(sf->owner_cert);
    sf->owner_cert = NULL;
    sf->owner_cert_len = 0;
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
    locks_ensure();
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
        locks_ensure();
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
    if (cred->userid == 0)
    {
        PVFS_util_release_sys_attr(&attr);
        return 0;
    }
    /* A certificate credential is mapped by the server.  The local uid is
       not the mapped POSIX identity, so the server enforces the check. */
    if (cred->certificate.buf != NULL && cred->certificate.buf_size > 0)
    {
        PVFS_util_release_sys_attr(&attr);
        return 0;
    }
    bit = write ? 2 : 4;
    /* POSIX class precedence: owner, else group, else other.  A matching
       class that lacks the bit is a denial; later classes are not tried. */
    if (attr.owner == cred->userid)
        ret = (attr.perms & (bit << 6)) ? 0 : -PVFS_EACCES;
    else
    {
        int in_group = 0;
        if (cred->group_array)
        {
            for (i = 0; i < (int) cred->num_groups; i++)
            {
                if (cred->group_array[i] == attr.group)
                    in_group = 1;
            }
        }
        if (in_group)
            ret = (attr.perms & (bit << 3)) ? 0 : -PVFS_EACCES;
        else
            ret = (attr.perms & bit) ? 0 : -PVFS_EACCES;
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

static int temp_name_for_file(const char *fs_path, const char *tmp)
{
    char expect[PVFS_PATH_MAX];
    size_t n;

    if (tmp == NULL || strchr(tmp, '/') != NULL)
        return 0;
    if (!ofs_enc_store_hidden_name(tmp) || strncmp(tmp, ".ofs1t.", 7) != 0)
        return 0;
    if (hidden_for(fs_path, "t", "00000000", expect, sizeof(expect)) != 0)
        return 0;
    /* Compare the hash prefix, not the nonce. */
    n = strlen(base_name(expect)) - 8;
    return strncmp(tmp, base_name(expect), n) == 0;
}

static void obs_lock(void)
{
    locks_ensure();
#ifdef _WIN32
    EnterCriticalSection(&g_obs_mu);
#else
    pthread_mutex_lock(&g_obs_mu);
#endif
}

static void obs_unlock(void)
{
    locks_ensure();
#ifdef _WIN32
    LeaveCriticalSection(&g_obs_mu);
#else
    pthread_mutex_unlock(&g_obs_mu);
#endif
}

static struct lock_obs *obs_for(const char *lpath)
{
    int i, free_slot = -1;

    for (i = 0; i < LOCK_OBS_MAX; i++)
    {
        if (g_obs[i].used && strcmp(g_obs[i].path, lpath) == 0)
            return &g_obs[i];
        if (!g_obs[i].used && free_slot < 0)
            free_slot = i;
    }
    if (free_slot < 0)
        free_slot = 0;
    memset(&g_obs[free_slot], 0, sizeof(g_obs[free_slot]));
    strncpy(g_obs[free_slot].path, lpath, sizeof(g_obs[free_slot].path) - 1);
    g_obs[free_slot].used = 1;
    return &g_obs[free_slot];
}

static int lock_mtime_stale(PVFS_fs_id fs_id, const char *lpath,
                            PVFS_credential *cred)
{
    PVFS_object_ref ref;
    PVFS_sys_attr attr;
    time_t age;

    if (lookup_path(fs_id, lpath, cred, &ref) != 0)
        return 0;
    if (getattr_all(ref, cred, &attr) != 0)
        return 0;
    age = time(NULL) - (time_t) attr.mtime;
    PVFS_util_release_sys_attr(&attr);
    return age > (time_t) (g_lease_ms / 1000u + 120u);
}

static void remove_named_orphan(PVFS_fs_id fs_id, const char *fs_path,
                                const char *lpath, PVFS_credential *cred,
                                const char *seen_raw)
{
    struct lock_view again;
    char parent[PVFS_PATH_MAX], orphan[PVFS_PATH_MAX];
    PVFS_object_ref tref, dref;

    if (read_lock(fs_id, lpath, cred, &again) != 0 ||
        strcmp(again.raw, seen_raw) != 0)
        return;
    if (!temp_name_for_file(fs_path, again.tmp))
        return;
    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return;
    if (strcmp(parent, "/") == 0)
        snprintf(orphan, sizeof(orphan), "/%s", again.tmp);
    else
        snprintf(orphan, sizeof(orphan), "%s/%s", parent, again.tmp);
    if (lookup_path(fs_id, orphan, cred, &tref) != 0)
        return;
    if (lookup_path(fs_id, fs_path, cred, &dref) == 0 &&
        dref.handle == tref.handle)
        return;
    /* Re-read immediately before removal so a new owner is left alone. */
    if (read_lock(fs_id, lpath, cred, &again) != 0 ||
        strcmp(again.raw, seen_raw) != 0)
        return;
    remove_path(fs_id, orphan, cred);
}

static void sweep_orphans(PVFS_fs_id fs_id, const char *fs_path,
                          PVFS_credential *cred)
{
    char parent[PVFS_PATH_MAX];
    PVFS_object_ref pref, dref, tref;
    PVFS_ds_position token = PVFS_READDIR_START;
    int have_dest;

    g_publish_count++;
    if ((g_publish_count % 32u) != 1u)
        return;
    if (parent_path(fs_path, parent, sizeof(parent)) != 0)
        return;
    if (lookup_path(fs_id, parent, cred, &pref) != 0)
        return;
    have_dest = lookup_path(fs_id, fs_path, cred, &dref) == 0;
    for (;;)
    {
        PVFS_sysresp_readdir resp;
        uint32_t i;
        int ret;

        memset(&resp, 0, sizeof(resp));
        ret = PVFS_sys_readdir(pref, token, 64, cred, &resp, NULL);
        if (ret != 0)
            return;
        for (i = 0; i < resp.pvfs_dirent_outcount; i++)
        {
            const char *name = resp.dirent_array[i].d_name;
            char orphan[PVFS_PATH_MAX];
            PVFS_sys_attr attr;

            if (!temp_name_for_file(fs_path, name))
                continue;
            if (strcmp(parent, "/") == 0)
                snprintf(orphan, sizeof(orphan), "/%s", name);
            else
                snprintf(orphan, sizeof(orphan), "%s/%s", parent, name);
            if (lookup_path(fs_id, orphan, cred, &tref) != 0)
                continue;
            if (have_dest && dref.handle == tref.handle)
                continue;
            if (getattr_all(tref, cred, &attr) != 0)
                continue;
            if (time(NULL) - (time_t) attr.mtime > ORPHAN_AGE_SEC)
                remove_path(fs_id, orphan, cred);
            PVFS_util_release_sys_attr(&attr);
        }
        token = resp.token;
        if (resp.pvfs_dirent_outcount > 0)
            free(resp.dirent_array);
        if (resp.pvfs_dirent_outcount < 64)
            break;
    }
}

static int take_lock(PVFS_fs_id fs_id, const char *fs_path, PVFS_credential *cred,
                     char *lpath, size_t lpath_len, char *lock_id,
                     PVFS_object_ref *lock_ref)
{
    struct lock_view now;
    struct lock_obs *obs;
    unsigned char rnd[8];
    uint64_t wait_start;
    int ret;
    int i;

    if (hidden_for(fs_path, "l", NULL, lpath, lpath_len) != 0)
        return -PVFS_EINVAL;
    wait_start = g_ops.now_ms(g_ops.ctx);
    for (;;)
    {
        if (g_ops.now_ms(g_ops.ctx) - wait_start >= (uint64_t) g_lease_ms * 2u)
            return -PVFS_EAGAIN;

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
            if (lock_mtime_stale(fs_id, lpath, cred))
            {
                PVFS_object_ref dest;
                if (lookup_path(fs_id, lpath, cred, &dest) == 0)
                    remove_path(fs_id, lpath, cred);
            }
            g_ops.sleep_ms(g_ops.ctx, 50);
            continue;
        }
        obs_lock();
        obs = obs_for(lpath);
        if (obs->first_ms == 0 || strcmp(obs->raw, now.raw) != 0)
        {
            strncpy(obs->raw, now.raw, sizeof(obs->raw) - 1);
            obs->first_ms = g_ops.now_ms(g_ops.ctx);
        }
        {
            char seen[256];
            uint64_t first_ms = obs->first_ms;
            strncpy(seen, obs->raw, sizeof(seen) - 1);
            seen[sizeof(seen) - 1] = '\0';
            obs_unlock();
            if (lock_mtime_stale(fs_id, lpath, cred) ||
                g_ops.now_ms(g_ops.ctx) - first_ms >= g_lease_ms)
            {
                struct lock_view again;
                PVFS_object_ref dest;
                /* Clearing a stale lock is destructive: the lock name must
                   still resolve before anything is removed. */
                if (lookup_path(fs_id, lpath, cred, &dest) == 0 &&
                    read_lock(fs_id, lpath, cred, &again) == 0 &&
                    strcmp(again.raw, seen) == 0)
                {
                    remove_named_orphan(fs_id, fs_path, lpath, cred, seen);
                    if (lookup_path(fs_id, lpath, cred, &dest) == 0 &&
                        read_lock(fs_id, lpath, cred, &again) == 0 &&
                        strcmp(again.raw, seen) == 0)
                        remove_path(fs_id, lpath, cred);
                }
                obs_lock();
                obs = obs_for(lpath);
                obs->first_ms = 0;
                obs->raw[0] = '\0';
                obs_unlock();
                /* Removal can fail if another waiter won.  Do not spin. */
                g_ops.sleep_ms(g_ops.ctx, 50);
                continue;
            }
        }
        g_ops.sleep_ms(g_ops.ctx, 50);
    }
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
            /* Server-owned metadata (distribution, datafile handles, ...)
               is set when the staged object is created and cannot be
               rewritten by a client.  Since the client now reports the
               server's set-xattr status, copying it would fail every
               rewrite.  POSIX ACLs (system.posix_acl_*) are copied. */
            if (strncmp(name, "system.pvfs2.", 13) == 0)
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
    PINT_enc_ctx ctx;
    char hbuf[HDR_CMP_MAX];
    size_t hlen = 0;
    int ret;

    ret = lookup_path(sf->fs_id, sf->path, cred, &cur);
    if (ret != 0)
        return ret;
    ret = read_header(cur, cred, hbuf, sizeof(hbuf), &hlen, &hdr);
    if (ret != 0)
        return ret == 1 ? -PVFS_EINVAL : ret;
    if (sf->encrypted && sf->kek_id[0] && strcmp(hdr.kek_id, sf->kek_id) != 0)
        return -PVFS_EINVAL;
    memset(&ctx, 0, sizeof(ctx));
    ret = open_ctx(cur, &hdr, &ctx);
    if (ret != 0)
        return ret;

    /* New state is complete.  Only now replace the old state. */
    sf->ref = cur;
    if (sf->cache)
    {
        OPENSSL_cleanse(sf->cache, (size_t) sf->cache_cap);
        free(sf->cache);
        sf->cache = NULL;
        sf->cache_cap = 0;
    }
    PINT_enc_ctx_cleanse(&sf->ctx);
    sf->ctx = ctx;
    sf->encrypted = 1;
    sf->plain_size = hdr.plaintext_size;
    sf->chunk_size = hdr.chunk_size;
    strncpy(sf->kek_id, hdr.kek_id, sizeof(sf->kek_id) - 1);
    sf->kek_id[sizeof(sf->kek_id) - 1] = '\0';
    memcpy(sf->hdr, hbuf, hlen);
    sf->hdr_len = hlen;
    sf->hdr[hlen] = '\0';
    return 0;
}

static int cache_grow(struct shared_file *sf, uint64_t new_size)
{
    uint64_t cap = sf->cache_cap ? sf->cache_cap : 1;
    unsigned char *grown;

    if (new_size <= sf->cache_cap)
        return 0;
    while (cap < new_size)
    {
        if (cap > OFS_ENC_STORE_CACHE_MAX / 2)
        {
            cap = new_size;
            break;
        }
        cap *= 2;
    }
    grown = (unsigned char *) realloc(sf->cache, (size_t) cap);
    if (grown == NULL)
        return -PVFS_ENOMEM;
    if (cap > sf->cache_cap)
        memset(grown + sf->cache_cap, 0, (size_t) (cap - sf->cache_cap));
    sf->cache = grown;
    sf->cache_cap = cap;
    return 0;
}

/* Caller holds the table mutex. */
static void detach_shared_locked(struct shared_file *sf)
{
    struct shared_file **pp;

    for (pp = &g_files; *pp; pp = &(*pp)->next)
    {
        if (*pp == sf)
        {
            *pp = sf->next;
            sf->next = NULL;
            break;
        }
    }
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

static int same_identity(const struct shared_file *sf, PVFS_credential *cred)
{
    int cert_len = 0;
    const unsigned char *cert = NULL;

    if (cred == NULL || sf->owner_uid != cred->userid)
        return 0;
    if (cred->certificate.buf != NULL && cred->certificate.buf_size > 0)
    {
        cert = (const unsigned char *) cred->certificate.buf;
        cert_len = cred->certificate.buf_size;
    }
    if (sf->owner_cert_len != cert_len)
        return 0;
    if (cert_len == 0)
        return 1;
    return memcmp(sf->owner_cert, cert, (size_t) cert_len) == 0;
}

static struct shared_file *find_shared(PVFS_fs_id fs_id, const char *path,
                                       PVFS_credential *cred)
{
    struct shared_file *sf;

    for (sf = g_files; sf; sf = sf->next)
    {
        if (sf->fs_id == fs_id && strcmp(sf->path, path) == 0 &&
            same_identity(sf, cred))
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

    g_ops.mutex_lock(g_ops.ctx);
    sf = find_shared(fs_id, fs_path, cred);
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
        /* First open of an encrypted file by this identity must be allowed
           to read it, including a zero-length file that reads no data. */
        if (sf->encrypted)
        {
            ret = cred_allows(sf->ref, cred, 0);
            if (ret != 0)
            {
                g_ops.mutex_unlock(g_ops.ctx);
                wipe_shared(sf);
                free(sf);
                free(h);
                return ret;
            }
        }
        sf->owner_uid = cred->userid;
        if (cred->certificate.buf != NULL && cred->certificate.buf_size > 0)
        {
            sf->owner_cert = (unsigned char *) malloc((size_t) cred->certificate.buf_size);
            if (sf->owner_cert == NULL)
            {
                g_ops.mutex_unlock(g_ops.ctx);
                wipe_shared(sf);
                free(sf);
                free(h);
                return -PVFS_ENOMEM;
            }
            memcpy(sf->owner_cert, cred->certificate.buf,
                   (size_t) cred->certificate.buf_size);
            sf->owner_cert_len = cred->certificate.buf_size;
        }
        sf->next = g_files;
        g_files = sf;
    }
    else
    {
        file_lock(sf);
        if (!sf->dirty)
        {
            ret = reload_from_path(sf, cred);
            if (ret != 0 && sf->encrypted)
            {
                file_unlock(sf);
                g_ops.mutex_unlock(g_ops.ctx);
                free(h);
                return ret;
            }
        }
        file_unlock(sf);
    }
    sf->refs++;
    h->sf = sf;
    g_ops.mutex_unlock(g_ops.ctx);
    *out = h;
    return 0;
}

void ofs_enc_store_close(ofs_enc_handle *h)
{
    struct shared_file *sf;

    if (h == NULL)
        return;
    g_ops.mutex_lock(g_ops.ctx);
    sf = h->sf;
    if (sf)
    {
        file_lock(sf);
        sf->refs--;
        if (sf->refs <= 0)
        {
            detach_shared_locked(sf);
            file_unlock(sf);
            wipe_shared(sf);
            free(sf);
        }
        else
            file_unlock(sf);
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
    if (sf->dead)
    {
        file_unlock(sf);
        return -PVFS_ENOENT;
    }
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
    int ret;

    if (h == NULL || h->sf == NULL)
        return -PVFS_EINVAL;
    sf = h->sf;
    file_lock(sf);
    if (sf->dead)
    {
        file_unlock(sf);
        return 0;
    }
    if (sf->conflicted)
    {
        file_unlock(sf);
        return OFS_ENC_STORE_ECONFLICT;
    }
    if (!sf->encrypted)
    {
        file_unlock(sf);
        return -PVFS_EINVAL;
    }
    if (len > 0 && off > UINT64_MAX - len)
    {
        file_unlock(sf);
        return -PVFS_EINVAL;
    }
    if (!h->write_checked)
    {
        ret = cred_allows(sf->ref, cred, 1);
        if (ret != 0 && !sf->dirty)
        {
            /* The object may have been replaced.  Reload and check again. */
            if (reload_from_path(sf, cred) == 0)
                ret = cred_allows(sf->ref, cred, 1);
        }
        else if (ret != 0 && sf->dirty)
        {
            PVFS_object_ref cur;
            if (lookup_path(sf->fs_id, sf->path, cred, &cur) != 0)
            {
                sf->conflicted = 1;
                file_unlock(sf);
                return OFS_ENC_STORE_ECONFLICT;
            }
        }
        if (ret != 0)
        {
            file_unlock(sf);
            return ret;
        }
        h->write_checked = 1;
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
    if (ret == 0)
        ret = cache_grow(sf, new_size ? new_size : 1);
    if (ret == 0 && len)
        memcpy(sf->cache + off, buf, len);
    if (ret == 0)
    {
        sf->plain_size = new_size;
        sf->dirty = 1;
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
        else if (lookup_path(sf->fs_id, sf->path, cred, &cur) != 0)
        {
            /* Destination lookup failed.  Leave the staged object alone. */
            return ret != 0 ? ret : -PVFS_EIO;
        }
        else if (lookup_path(sf->fs_id, tmp, cred, &staged) == 0)
            remove_path(sf->fs_id, tmp, cred);
        if (ret != 0)
            return ret;
    }
    sf->ref = tmp_ref;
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
    ret = lookup_path(sf->fs_id, sf->path, cred, &cur);
    if (ret != 0)
    {
        remove_path(sf->fs_id, tmp, cred);
        return ret;
    }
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
        /* Keep the caller's cache.  A new open must not join this entry. */
        sf->conflicted = 1;
        remove_path(sf->fs_id, tmp, cred);
        drop_lock(sf->fs_id, lpath, cred, lock_id);
        return OFS_ENC_STORE_ECONFLICT;
    }
    if (ret != 0)
        remove_path(sf->fs_id, tmp, cred);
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
    if (sf->dead)
    {
        file_unlock(sf);
        return 0;
    }
    if (sf->conflicted)
    {
        file_unlock(sf);
        return OFS_ENC_STORE_ECONFLICT;
    }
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
    sweep_orphans(sf->fs_id, sf->path, cred);
    ret = publish_rewrite(sf, cred);
    if (ret == 0)
        sf->dirty = 0;
    else
        log_msg("ofs-enc-store: flush failed");
    file_unlock(sf);
    if (ret == OFS_ENC_STORE_ECONFLICT)
    {
        g_ops.mutex_lock(g_ops.ctx);
        file_lock(sf);
        detach_shared_locked(sf);
        file_unlock(sf);
        g_ops.mutex_unlock(g_ops.ctx);
    }
    return ret;
}

int ofs_enc_store_refresh(ofs_enc_handle *h, PVFS_credential *cred)
{
    struct shared_file *sf;
    int ret;

    if (h == NULL || h->sf == NULL)
        return -PVFS_EINVAL;
    sf = h->sf;
    file_lock(sf);
    if (sf->dead || sf->dirty)
    {
        file_unlock(sf);
        return sf->dead ? -PVFS_ENOENT : 0;
    }
    ret = reload_from_path(sf, cred);
    file_unlock(sf);
    return ret;
}

int ofs_enc_store_truncate(ofs_enc_handle *h, PVFS_credential *cred,
                           uint64_t new_size)
{
    struct shared_file *sf;
    int ret = 0;

    if (h == NULL || h->sf == NULL)
        return -PVFS_EINVAL;
    sf = h->sf;
    file_lock(sf);
    if (sf->dead)
    {
        file_unlock(sf);
        return 0;
    }
    if (sf->conflicted)
    {
        file_unlock(sf);
        return OFS_ENC_STORE_ECONFLICT;
    }
    if (!sf->encrypted)
    {
        file_unlock(sf);
        return -PVFS_EINVAL;
    }
    if (!h->write_checked)
    {
        ret = cred_allows(sf->ref, cred, 1);
        if (ret != 0 && !sf->dirty && reload_from_path(sf, cred) == 0)
            ret = cred_allows(sf->ref, cred, 1);
        else if (ret != 0 && sf->dirty)
        {
            PVFS_object_ref cur;
            if (lookup_path(sf->fs_id, sf->path, cred, &cur) != 0)
            {
                sf->conflicted = 1;
                file_unlock(sf);
                return OFS_ENC_STORE_ECONFLICT;
            }
        }
        if (ret != 0)
        {
            file_unlock(sf);
            return ret;
        }
        h->write_checked = 1;
    }
    if (!sf->dirty)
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
    if (ret == 0)
        ret = cache_grow(sf, new_size ? new_size : 1);
    if (ret == 0 && new_size > sf->plain_size)
        memset(sf->cache + sf->plain_size, 0, (size_t) (new_size - sf->plain_size));
    if (ret == 0)
    {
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
    file_lock(h->sf);
    strncpy(h->sf->path, fs_path, sizeof(h->sf->path) - 1);
    h->sf->path[sizeof(h->sf->path) - 1] = '\0';
    file_unlock(h->sf);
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
            sf->next = NULL;
            file_lock(sf);
            sf->dead = 1;
            sf->dirty = 0;
            if (sf->cache)
            {
                OPENSSL_cleanse(sf->cache, (size_t) sf->cache_cap);
                free(sf->cache);
                sf->cache = NULL;
                sf->cache_cap = 0;
            }
            if (sf->refs <= 0)
            {
                file_unlock(sf);
                wipe_shared(sf);
                free(sf);
            }
            else
                file_unlock(sf);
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
        file_lock(sf);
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
        file_unlock(sf);
    }
    g_ops.mutex_unlock(g_ops.ctx);
}
