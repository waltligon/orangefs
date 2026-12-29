/*
 * WinFsp adapter for the portable OFSENC1 store.
 * Storage, rewrite, locking and recovery live in ofs-enc-store.c.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/crypto.h>

#include "pvfs2.h"
#include "pint-crypto-enc.h"
#include "client-service.h"
#include "ofs-enc-store.h"
#include "winfsp-enc.h"

#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#endif

extern PORANGEFS_OPTIONS goptions;

static int g_store_ready;
#ifdef _WIN32
static INIT_ONCE g_store_once = INIT_ONCE_STATIC_INIT;
#endif

static int kek_loader(void *ctx, const char *kek_id,
                      unsigned char kek[OFS_ENC_KEK_LEN])
{
    (void) ctx;
    return ofs_enc_load_kek(kek_id, kek);
}

static void store_log(void *ctx, const char *msg)
{
    (void) ctx;
    /* Visible in production: the service stderr and the client debug log. */
    fprintf(stderr, "%s\n", msg);
    client_debug("%s\n", msg);
}

static int store_init_once(void)
{
    ofs_enc_store_ops ops;

    ofs_enc_store_default_ops(&ops);
    if (ofs_enc_store_init(&ops, kek_loader, NULL) != 0)
        return -1;
    ofs_enc_store_set_log(store_log, NULL);
    /* Leave the process-wide name cache alone.  Encrypted reads retry
       with a fresh lookup when the cached handle is gone. */
    g_store_ready = 1;
    return 0;
}

#ifdef _WIN32
static BOOL CALLBACK store_once_cb(PINIT_ONCE once, PVOID param, PVOID *ctx)
{
    (void) once;
    (void) param;
    (void) ctx;
    return store_init_once() == 0;
}
#else
static pthread_once_t g_store_once_posix = PTHREAD_ONCE_INIT;
static void store_once_posix(void)
{
    (void) store_init_once();
}
#endif

static int ensure_store(void)
{
#ifdef _WIN32
    if (!InitOnceExecuteOnce(&g_store_once, store_once_cb, NULL, NULL))
        return -1;
#else
    pthread_once(&g_store_once_posix, store_once_posix);
#endif
    return g_store_ready ? 0 : -1;
}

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

static void sync_view(struct ofs_enc_file *ef)
{
    if (ef == NULL || ef->handle == NULL)
        return;
    /* Classification is fixed at open.  Later syncs update size only. */
    if (!ef->encrypted)
        ef->encrypted = ofs_enc_store_encrypted(ef->handle);
    ef->dirty = ofs_enc_store_dirty(ef->handle);
    ef->plain_size = ofs_enc_store_plain_size(ef->handle);
    strncpy(ef->kek_id, ofs_enc_store_kek_id(ef->handle), sizeof(ef->kek_id) - 1);
}

int ofs_enc_detect(PVFS_fs_id fs_id, const char *fs_path,
                   PVFS_credential *cred, PVFS_object_ref ref,
                   struct ofs_enc_file *ef)
{
    int ret;

    if (ensure_store() != 0)
        return -PVFS_EIO;
    if (ef->handle != NULL)
    {
        ofs_enc_store_close(ef->handle);
        ef->handle = NULL;
    }
    memset(ef, 0, sizeof(*ef));
    ret = ofs_enc_store_open(fs_id, fs_path, ref, cred, &ef->handle);
    if (ret != 0)
        return ret;
    sync_view(ef);
    return 0;
}

int ofs_enc_prepare_create(PVFS_fs_id fs_id, const char *fs_path,
                           PVFS_credential *cred, struct ofs_enc_file *ef)
{
    int encrypted = 0;
    uint32_t cs = 0;
    int ret;

    if (ensure_store() != 0)
        return -PVFS_EIO;
    memset(ef, 0, sizeof(*ef));
    ret = ofs_enc_store_prepare_create(fs_id, fs_path, cred, &encrypted, &cs,
                                       ef->kek_id, sizeof(ef->kek_id));
    if (ret != 0)
        return ret;
    ef->encrypted = encrypted;
    ef->chunk_size = cs;
    ef->plain_size = 0;
    return 0;
}

int ofs_enc_dir_policy(PVFS_fs_id fs_id, const char *dir_path,
                       PVFS_credential *cred, char *kek_id, size_t kek_id_len)
{
    if (ensure_store() != 0)
        return -PVFS_EIO;
    return ofs_enc_store_dir_policy(fs_id, dir_path, cred, kek_id, kek_id_len,
                                    NULL);
}

int ofs_enc_plain_size(PVFS_fs_id fs_id, const char *fs_path,
                       PVFS_credential *cred, uint64_t *plain_size)
{
    int enc = 0;
    int ret;

    if (ensure_store() != 0)
        return -PVFS_EIO;
    ret = ofs_enc_store_stat(fs_id, fs_path, cred, &enc, plain_size);
    if (ret != 0)
        return ret;
    return enc ? 0 : 1;
}

int ofs_enc_inherit_dir(PVFS_fs_id fs_id, const char *fs_path,
                        PVFS_credential *cred)
{
    if (ensure_store() != 0)
        return -PVFS_EIO;
    return ofs_enc_store_inherit_dir(fs_id, fs_path, cred);
}

int ofs_enc_plaintext_blocked(PVFS_fs_id fs_id, const char *fs_path,
                              PVFS_credential *cred)
{
    if (ensure_store() != 0)
        return 1;
    return ofs_enc_store_plaintext_blocked(fs_id, fs_path, cred);
}

int ofs_enc_seal_created(PVFS_fs_id fs_id, const char *fs_path,
                         PVFS_object_ref ref, PVFS_credential *cred,
                         struct ofs_enc_file *ef)
{
    int ret;

    if (ef == NULL || !ef->encrypted)
        return 0;
    if (ensure_store() != 0)
        return -PVFS_EIO;
    ret = ofs_enc_store_seal_created(fs_id, fs_path, ref, cred, ef->chunk_size,
                                     ef->kek_id);
    if (ret != 0)
        return ret;
    return ofs_enc_detect(fs_id, fs_path, cred, ref, ef);
}

int ofs_enc_read(PVFS_object_ref ref, PVFS_credential *cred,
                 struct ofs_enc_file *ef, void *buf, uint64_t off,
                 uint32_t len, uint32_t *done)
{
    int ret;

    (void) ref;
    if (ef == NULL || ef->handle == NULL)
        return -PVFS_EINVAL;
    ret = ofs_enc_store_read(ef->handle, cred, buf, off, len, done);
    sync_view(ef);
    return ret;
}

int ofs_enc_prefetch(PVFS_object_ref ref, PVFS_credential *cred,
                     struct ofs_enc_file *ef)
{
    /* Opening stays cheap: range reads decrypt only the chunks they need.
       A write loads the object on demand, up to the 256 MiB limit. */
    (void) ref;
    (void) cred;
    (void) ef;
    return 0;
}

int ofs_enc_write(PVFS_fs_id fs_id, const char *fs_path,
                  PVFS_object_ref ref, PVFS_credential *cred,
                  struct ofs_enc_file *ef, const void *buf, uint64_t off,
                  uint32_t len)
{
    int ret;

    (void) fs_id;
    (void) fs_path;
    (void) ref;
    if (ef == NULL || ef->handle == NULL)
        return -PVFS_EINVAL;
    ret = ofs_enc_store_write(ef->handle, cred, buf, off, len);
    sync_view(ef);
    return ret;
}

int ofs_enc_flush(PVFS_fs_id fs_id, const char *fs_path,
                  PVFS_object_ref *ref, PVFS_credential *cred,
                  struct ofs_enc_file *ef)
{
    int ret;

    (void) fs_id;
    (void) fs_path;
    if (ef == NULL || ef->handle == NULL)
        return 0;
    ret = ofs_enc_store_flush(ef->handle, cred);
    sync_view(ef);
    if (ref != NULL && ef->handle != NULL)
        *ref = ofs_enc_store_ref(ef->handle);
    return ret;
}

int ofs_enc_truncate(PVFS_fs_id fs_id, const char *fs_path,
                     PVFS_object_ref *ref, PVFS_credential *cred,
                     struct ofs_enc_file *ef, uint64_t new_size)
{
    int ret;

    (void) fs_id;
    (void) fs_path;
    if (ef == NULL || ef->handle == NULL)
        return -PVFS_EINVAL;
    ret = ofs_enc_store_truncate(ef->handle, cred, new_size);
    sync_view(ef);
    if (ref != NULL)
        *ref = ofs_enc_store_ref(ef->handle);
    return ret;
}

int ofs_enc_set_path(struct ofs_enc_file *ef, const char *fs_path)
{
    if (ef == NULL || ef->handle == NULL)
        return 0;
    return ofs_enc_store_set_path(ef->handle, fs_path);
}

void ofs_enc_close(struct ofs_enc_file *ef)
{
    if (ef == NULL)
        return;
    if (ef->handle != NULL)
    {
        ofs_enc_store_close(ef->handle);
        ef->handle = NULL;
    }
    ef->encrypted = 0;
    ef->dirty = 0;
}

int ofs_enc_hidden_name(const char *name)
{
    return ofs_enc_store_hidden_name(name);
}

int ofs_enc_live_dirty(struct ofs_enc_file *ef)
{
    return ef && ef->handle ? ofs_enc_store_dirty(ef->handle) : 0;
}

uint64_t ofs_enc_live_size(struct ofs_enc_file *ef)
{
    return ef && ef->handle ? ofs_enc_store_plain_size(ef->handle) : 0;
}

PVFS_object_ref ofs_enc_live_ref(struct ofs_enc_file *ef)
{
    if (ef && ef->handle)
        return ofs_enc_store_ref(ef->handle);
    {
        PVFS_object_ref z;
        memset(&z, 0, sizeof(z));
        return z;
    }
}

int ofs_enc_live_encrypted(struct ofs_enc_file *ef)
{
    return ef && ef->handle ? ofs_enc_store_encrypted(ef->handle) : 0;
}

void ofs_enc_invalidate(PVFS_fs_id fs_id, const char *fs_path)
{
    if (ensure_store() == 0)
        ofs_enc_store_invalidate(fs_id, fs_path);
}

void ofs_enc_rename_prefix(PVFS_fs_id fs_id, const char *old_path,
                           const char *new_path)
{
    if (ensure_store() == 0)
        ofs_enc_store_rename_prefix(fs_id, old_path, new_path);
}
