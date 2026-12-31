/*
 * (C) 2026 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/*
 * WinFsp file system backend (see winfsp-interface.h).
 *
 * Layering:
 *   WinFsp callback -> per-mount orangefs_mount_t (UserContext)
 *                   -> winfsp-util (path / NTSTATUS / FILETIME)
 *                   -> fs.c *_on(fs_id, ...) -> PVFS_sys_*
 *   credentials     -> user cache / cred.c / cert.c (same mapping as
 *                      the Dokan backend), keyed by the requestor's
 *                      access token on Create/Open and kept in the
 *                      per-open file context.
 *
 * Windows-level security is a permissive per-mount descriptor; the
 * OrangeFS servers enforce POSIX permissions with the requestor's
 * signed credential on every operation.
 */

#include <winfsp/winfsp.h>

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <sddl.h>

#include "pvfs2.h"
#include "pvfs2-util.h"
#include "gossip.h"

#include "client-service.h"
#include "config.h"
#include "fs.h"
#include "cred.h"
#include "cert.h"
#include "user-cache.h"
#include "mount-config.h"
#include "mount-table.h"
#include "winfsp-util.h"
#include "winfsp-fileinfo.h"
#include "winfsp-interface.h"
#include "winfsp-enc.h"

extern PORANGEFS_OPTIONS goptions;

/* client debug output (the Dokan backend defined this in its own
   interface file): routed through gossip when debug is enabled */
#define OFS_CLIENT_DEBUG_BUF 8192
void client_debug(char *format, ...)
{
    char buffer[OFS_CLIENT_DEBUG_BUF];
    va_list argp;

    if (goptions == NULL || !goptions->debug)
        return;

    va_start(argp, format);
    vsnprintf(buffer, sizeof(buffer), format, argp);
    va_end(argp);
    buffer[sizeof(buffer) - 1] = '\0';

    gossip_debug(GOSSIP_WIN_CLIENT_DEBUG, "%s", buffer);
}

/* fs.c: lookup that follows symbolic links and returns target attrs */
int sys_lookup_follow_links(PVFS_fs_id fs_id, char *fs_path,
                            PVFS_credential *credential,
                            PVFS_sysresp_lookup *resp,
                            PVFS_sys_attr *attr);

/* readdirplus rejects counts above PVFS_SYS_LIMIT_DIRENT_COUNT_READDIRPLUS
   (60). Dokan used the same cap as PVFS2_FIND_FILES_MAX. */
#define OFS_DIR_BATCH        PVFS_SYS_LIMIT_DIRENT_COUNT_READDIRPLUS
#define OFS_SECTOR_SIZE      4096
#define OFS_SECTORS_PER_AU   1
#define OFS_FILE_INFO_TIMEOUT_MS 1000

/* Everyone full control at the Windows layer; OrangeFS enforces the
   real POSIX permissions with the requestor's credential. */
#define OFS_ROOT_SDDL L"O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;WD)"

/* per-mount backend state, hung off orangefs_mount_t::backend */
typedef struct {
    PSECURITY_DESCRIPTOR sd;
    ULONG sd_size;
    SRWLOCK label_lock;
    WCHAR label[OFS_MOUNT_LABEL_MAX];
    WCHAR mount_point[OFS_MOUNT_PATH_MAX];
} ofs_backend_t;

/* per-open file context */
typedef struct {
    orangefs_mount_t *mount;
    char fs_path[PVFS_PATH_MAX];
    PVFS_object_ref ref;
    PVFS_credential credential;
    int is_dir;
    PVOID dir_buffer;
    struct ofs_enc_file enc;
    unsigned char *ra_buf;
    uint64_t ra_off;
    uint32_t ra_len;
} ofs_file_t;

static ofs_mount_table_t g_mounts;    /* process-wide table of mounts */
static HANDLE g_stop_event = NULL;
static HANDLE g_reload_event = NULL;

#define OFS_RELOAD_MOUNTS_EVENT L"Global\\OrangeFSClientReloadMounts"
/* Restrict signaling to SYSTEM (SY) and Builtin Administrators (BA) only. */
#define OFS_RELOAD_EVENT_SDDL   L"D:P(A;;GA;;;SY)(A;;GA;;;BA)"

static volatile LONG g_running = 0;

/* ---------------------------------------------------------------- */
/* helpers                                                           */

static orangefs_mount_t *mount_of(FSP_FILE_SYSTEM *fs)
{
    return (orangefs_mount_t *) fs->UserContext;
}

static ofs_backend_t *backend_of(orangefs_mount_t *m)
{
    return (ofs_backend_t *) m->backend;
}

static NTSTATUS pvfs_status(int ret)
{
    return (NTSTATUS) ofs_pvfs_error_to_ntstatus(ret);
}

static NTSTATUS to_fs_path(orangefs_mount_t *m, PWSTR file_name,
                           char *fs_path)
{
    return (NTSTATUS) ofs_win_path_to_fs((const uint16_t *) file_name,
                                         m->cfg.root, fs_path,
                                         PVFS_PATH_MAX);
}

/* write permission of credential on object (for READONLY attribute) */
static int cred_can_write(const PVFS_sys_attr *attr, PVFS_credential *cred)
{
    if (cred->userid == 0)
        return 1;
    /* certificate credentials carry PVFS_UID_MAX until the server maps
       the certificate; POSIX write checks happen on the server */
    if (cred->userid == PVFS_UID_MAX ||
        (cred->certificate.buf != NULL && cred->certificate.buf_size > 0))
        return 1;
    if (attr->owner == cred->userid)
        return (attr->perms & PVFS_U_WRITE) != 0;
    if (credential_in_group(cred, attr->group))
        return (attr->perms & PVFS_G_WRITE) != 0;
    return (attr->perms & PVFS_O_WRITE) != 0;
}

static void attr_to_file_info(orangefs_mount_t *m, const PVFS_sys_attr *attr,
                              PVFS_handle handle, const char *name,
                              PVFS_credential *cred,
                              FSP_FSCTL_FILE_INFO *info)
{
    ofs_stat_t st;
    ofs_file_info_t fi;

    memset(&st, 0, sizeof(st));
    st.is_dir = (attr->objtype & PVFS_TYPE_DIRECTORY) != 0;
    st.is_symlink = (attr->objtype & PVFS_TYPE_SYMLINK) != 0;
    st.size = st.is_dir ? 0 : (uint64_t) attr->size;
    st.atime = (int64_t) attr->atime;
    st.mtime = (int64_t) attr->mtime;
    st.ctime = (int64_t) attr->ctime;
    st.handle = (uint64_t) handle;

    ofs_fill_file_info(&fi, &st, name,
                       !m->cfg.read_only && cred_can_write(attr, cred));
    ofs_to_fsp_file_info(info, &fi);
}

/* re-sign a mapped credential with the mount's key and algorithm */
static int apply_mount_key(orangefs_mount_t *m, PVFS_credential *cred)
{
    PVFS_credential signed_cred;
    const char *key_file = NULL;
    int mode, ret;

    mode = m->cfg.security_mode;
    if (mode == OFS_MOUNT_SECURITY_INHERIT)
        mode = goptions->security_mode;

    if (m->cfg.key_file[0] != '\0')
        key_file = m->cfg.key_file;
    else if (mode == SECURITY_MODE_KEY && goptions->key_file[0] != '\0')
        key_file = goptions->key_file;

    if (key_file == NULL && m->cfg.signing_alg[0] == '\0')
        return 0;
    if (mode == SECURITY_MODE_DEFAULT && m->cfg.key_file[0] == '\0')
        return 0;

    if (m->cfg.signing_alg[0] != '\0')
        cred_set_signing_alg(m->cfg.signing_alg);

    memset(&signed_cred, 0, sizeof(signed_cred));
    ret = init_credential(cred->userid, cred->group_array, cred->num_groups,
                          key_file, NULL, &signed_cred);
    cred_set_signing_alg(NULL);
    if (ret != 0)
        return ret;

    cleanup_credential(cred);
    *cred = signed_cred;
    return 0;
}

/* credential for the user behind an access token (Create/Open), or the
   system credential when there is no requestor */
static NTSTATUS requestor_credential(orangefs_mount_t *m, HANDLE token,
                                     PVFS_credential *cred)
{
    char buffer[1024], user_name[256], domain_name[256];
    DWORD user_len = 256, domain_len = 256, return_len;
    SID_NAME_USE snu;
    ASN1_UTCTIME *expires = NULL;
    PTOKEN_USER token_user;
    int ret = 0;

    memset(cred, 0, sizeof(*cred));

    if (token == NULL || token == INVALID_HANDLE_VALUE)
    {
        if (goptions->user_mode == USER_MODE_SERVER)
            strcpy(user_name, "SYSTEM");
        else
        {
            ret = get_system_credential(cred);
            if (ret == 0)
                ret = apply_mount_key(m, cred);
            return ret == 0 ? STATUS_SUCCESS : STATUS_ACCESS_DENIED;
        }
    }
    else
    {
        if (!GetTokenInformation(token, TokenUser, buffer, sizeof(buffer),
                                 &return_len))
            return FspNtStatusFromWin32(GetLastError());
        token_user = (PTOKEN_USER) buffer;
        if (!LookupAccountSidA(NULL, token_user->User.Sid, user_name,
                               &user_len, domain_name, &domain_len, &snu))
            return FspNtStatusFromWin32(GetLastError());
    }

    if (get_cache_user(user_name, cred) == USER_CACHE_MISS)
    {
        if (goptions->user_mode == USER_MODE_LIST)
        {
            if (!_stricmp(user_name, "SYSTEM"))
                ret = get_system_credential(cred);
            else
            {
                client_debug("winfsp: user %s not in user list\n", user_name);
                ret = -PVFS_EACCES;
            }
        }
        else if (goptions->user_mode == USER_MODE_CERT)
            ret = get_proxy_cert_credential(token, user_name, cred,
                                            &expires);
        else if (goptions->user_mode == USER_MODE_SERVER)
            ret = get_user_cert_credential(token, user_name, cred, &expires);
        else
            ret = -PVFS_EACCES;

        if (ret == 0)
            add_cache_user(user_name, cred, expires);
    }

    if (ret == 0)
        ret = apply_mount_key(m, cred);

    return ret == 0 ? STATUS_SUCCESS : STATUS_ACCESS_DENIED;
}

static HANDLE operation_token(void)
{
    FSP_FILE_SYSTEM_OPERATION_CONTEXT *ctx =
        FspFileSystemGetOperationContext();

    if (ctx == NULL || ctx->Request == NULL ||
        ctx->Request->Req.Create.AccessToken == 0)
        return NULL;
    /* owned by WinFsp for the duration of the request; do not close */
    return FSP_FSCTL_TRANSACT_REQ_TOKEN_HANDLE(
        ctx->Request->Req.Create.AccessToken);
}

static ofs_file_t *new_file_context(orangefs_mount_t *m, const char *fs_path)
{
    ofs_file_t *f = (ofs_file_t *) calloc(1, sizeof(ofs_file_t));

    if (f == NULL)
        return NULL;
    f->mount = m;
    strncpy(f->fs_path, fs_path, PVFS_PATH_MAX - 1);
    return f;
}

static void free_file_context(ofs_file_t *f)
{
    if (f == NULL)
        return;
    FspFileSystemDeleteDirectoryBuffer(&f->dir_buffer);
    free(f->ra_buf);
    ofs_enc_close(&f->enc);
    cleanup_credential(&f->credential);
    free(f);
}

/* resolve path, fill ref + info for an open context */
static NTSTATUS refresh_context(ofs_file_t *f, FSP_FSCTL_FILE_INFO *info)
{
    PVFS_sysresp_lookup resp;
    PVFS_sys_attr attr;
    int ret;

    memset(&resp, 0, sizeof(resp));
    memset(&attr, 0, sizeof(attr));
    ret = sys_lookup_follow_links(f->mount->fs_id, f->fs_path,
                                  &f->credential, &resp, &attr);
    if (ret != 0)
        return pvfs_status(ret);

    f->ref = resp.ref;
    f->is_dir = (attr.objtype & PVFS_TYPE_DIRECTORY) != 0;
    if (!f->is_dir)
    {
        int eret = ofs_enc_detect(f->mount->fs_id, f->fs_path, &f->credential,
                                  f->ref, &f->enc);
        if (eret != 0)
        {
            PVFS_util_release_sys_attr(&attr);
            return pvfs_status(eret);
        }
        /* Recovery may have renamed a staged object onto this path. */
        ret = sys_lookup_follow_links(f->mount->fs_id, f->fs_path,
                                      &f->credential, &resp, &attr);
        if (ret != 0)
            return pvfs_status(ret);
        f->ref = resp.ref;
        if (f->enc.encrypted)
        {
            eret = ofs_enc_detect(f->mount->fs_id, f->fs_path, &f->credential,
                                  f->ref, &f->enc);
            if (eret != 0)
            {
                PVFS_util_release_sys_attr(&attr);
                return pvfs_status(eret);
            }
            attr.size = (PVFS_size) ofs_enc_live_size(&f->enc);
        }
    }
    if (info != NULL)
        attr_to_file_info(f->mount, &attr, resp.ref.handle,
                          ofs_fs_basename(f->fs_path), &f->credential, info);
    PVFS_util_release_sys_attr(&attr);
    return STATUS_SUCCESS;
}

static NTSTATUS context_info(ofs_file_t *f, FSP_FSCTL_FILE_INFO *info)
{
    PVFS_sysresp_getattr resp;
    int ret;

    if (f->enc.encrypted && f->enc.handle != NULL)
        f->ref = ofs_enc_live_ref(&f->enc);
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_getattr(f->ref, PVFS_ATTR_SYS_ALL_NOHINT, &f->credential,
                           &resp, NULL);
    if (ret != 0 && f->enc.encrypted && f->enc.handle != NULL)
    {
        /* The published handle may have been replaced.  Reload through the store. */
        if (f->enc.handle != NULL &&
            ofs_enc_store_refresh(f->enc.handle, &f->credential) == 0)
        {
            f->ref = ofs_enc_live_ref(&f->enc);
            ret = PVFS_sys_getattr(f->ref, PVFS_ATTR_SYS_ALL_NOHINT,
                                   &f->credential, &resp, NULL);
        }
    }
    if (ret != 0)
        return pvfs_status(ret);
    if (f->enc.encrypted)
        resp.attr.size = (PVFS_size) ofs_enc_live_size(&f->enc);
    attr_to_file_info(f->mount, &resp.attr, f->ref.handle,
                      ofs_fs_basename(f->fs_path), &f->credential, info);
    PVFS_util_release_sys_attr(&resp.attr);
    return STATUS_SUCCESS;
}

/* ---------------------------------------------------------------- */
/* FSP_FILE_SYSTEM_INTERFACE                                         */

static NTSTATUS ofs_GetVolumeInfo(FSP_FILE_SYSTEM *FileSystem,
                                  FSP_FSCTL_VOLUME_INFO *VolumeInfo)
{
    orangefs_mount_t *m = mount_of(FileSystem);
    ofs_backend_t *b = backend_of(m);
    PVFS_credential cred;
    PVFS_size free_bytes = 0, total_bytes = 0;
    int ret;

    memset(&cred, 0, sizeof(cred));
    ret = get_system_credential(&cred);
    if (ret == 0)
        ret = apply_mount_key(m, &cred);
    if (ret == 0)
        ret = fs_get_diskfreespace_on(m->fs_id, &cred, &free_bytes,
                                      &total_bytes);
    cleanup_credential(&cred);
    if (ret != 0)
        return pvfs_status(ret);

    VolumeInfo->TotalSize = (UINT64) total_bytes;
    VolumeInfo->FreeSize = (UINT64) free_bytes;
    AcquireSRWLockShared(&b->label_lock);
    VolumeInfo->VolumeLabelLength =
        (UINT16) (wcslen(b->label) * sizeof(WCHAR));
    memcpy(VolumeInfo->VolumeLabel, b->label, VolumeInfo->VolumeLabelLength);
    ReleaseSRWLockShared(&b->label_lock);

    return STATUS_SUCCESS;
}

static NTSTATUS ofs_SetVolumeLabel(FSP_FILE_SYSTEM *FileSystem,
                                   PWSTR VolumeLabel,
                                   FSP_FSCTL_VOLUME_INFO *VolumeInfo)
{
    orangefs_mount_t *m = mount_of(FileSystem);
    ofs_backend_t *b = backend_of(m);

    if (wcslen(VolumeLabel) >= OFS_MOUNT_LABEL_MAX)
        return STATUS_INVALID_PARAMETER;

    /* session-only: the configured label is restored on restart */
    AcquireSRWLockExclusive(&b->label_lock);
    wcscpy_s(b->label, OFS_MOUNT_LABEL_MAX, VolumeLabel);
    ReleaseSRWLockExclusive(&b->label_lock);

    return ofs_GetVolumeInfo(FileSystem, VolumeInfo);
}

static NTSTATUS ofs_GetSecurityByName(FSP_FILE_SYSTEM *FileSystem,
                                      PWSTR FileName, PUINT32 PFileAttributes,
                                      PSECURITY_DESCRIPTOR SecurityDescriptor,
                                      SIZE_T *PSecurityDescriptorSize)
{
    orangefs_mount_t *m = mount_of(FileSystem);
    ofs_backend_t *b = backend_of(m);
    char fs_path[PVFS_PATH_MAX];
    PVFS_sysresp_lookup resp;
    PVFS_sys_attr attr;
    PVFS_credential cred;
    NTSTATUS status;
    int ret;

    status = to_fs_path(m, FileName, fs_path);
    if (!NT_SUCCESS(status))
        return status;

    /* existence and attributes, checked with the system credential;
       the real access check happens with the requestor's credential
       on Create/Open */
    memset(&cred, 0, sizeof(cred));
    memset(&attr, 0, sizeof(attr));
    ret = get_system_credential(&cred);
    if (ret == 0)
        ret = apply_mount_key(m, &cred);
    if (ret == 0)
        ret = sys_lookup_follow_links(m->fs_id, fs_path, &cred, &resp, &attr);
    if (ret != 0)
    {
        cleanup_credential(&cred);
        return pvfs_status(ret);
    }

    if (PFileAttributes != NULL)
    {
        FSP_FSCTL_FILE_INFO info;

        attr_to_file_info(m, &attr, resp.ref.handle,
                          ofs_fs_basename(fs_path), &cred, &info);
        *PFileAttributes = info.FileAttributes;
    }
    PVFS_util_release_sys_attr(&attr);
    cleanup_credential(&cred);

    if (PSecurityDescriptorSize != NULL)
    {
        if (b->sd_size > *PSecurityDescriptorSize)
        {
            *PSecurityDescriptorSize = b->sd_size;
            return STATUS_BUFFER_OVERFLOW;
        }
        *PSecurityDescriptorSize = b->sd_size;
        if (SecurityDescriptor != NULL)
            memcpy(SecurityDescriptor, b->sd, b->sd_size);
    }

    return STATUS_SUCCESS;
}

static NTSTATUS ofs_Create(FSP_FILE_SYSTEM *FileSystem,
                           PWSTR FileName, UINT32 CreateOptions,
                           UINT32 GrantedAccess, UINT32 FileAttributes,
                           PSECURITY_DESCRIPTOR SecurityDescriptor,
                           UINT64 AllocationSize, PVOID *PFileContext,
                           FSP_FSCTL_FILE_INFO *FileInfo)
{
    orangefs_mount_t *m = mount_of(FileSystem);
    char fs_path[PVFS_PATH_MAX];
    PVFS_handle handle;
    ofs_file_t *f;
    NTSTATUS status;
    int ret;

    (void) GrantedAccess;
    (void) FileAttributes;
    (void) SecurityDescriptor;
    (void) AllocationSize;

    if (m->cfg.read_only)
        return STATUS_MEDIA_WRITE_PROTECTED;

    status = to_fs_path(m, FileName, fs_path);
    if (!NT_SUCCESS(status))
        return status;

    f = new_file_context(m, fs_path);
    if (f == NULL)
        return STATUS_INSUFFICIENT_RESOURCES;

    status = requestor_credential(m, operation_token(), &f->credential);
    if (!NT_SUCCESS(status))
    {
        free_file_context(f);
        return status;
    }

    /* Reject a malformed parent policy before the object exists. */
    if ((CreateOptions & FILE_DIRECTORY_FILE) == 0)
    {
        int eret = ofs_enc_prepare_create(m->fs_id, fs_path, &f->credential,
                                          &f->enc);
        if (eret != 0)
        {
            free_file_context(f);
            return pvfs_status(eret);
        }
    }

    if (CreateOptions & FILE_DIRECTORY_FILE)
        ret = fs_mkdir_on(m->fs_id, fs_path, &f->credential, &handle,
                          goptions->new_dir_perms);
    else
        ret = fs_create_on(m->fs_id, fs_path, &f->credential, &handle,
                           goptions->new_file_perms);
    if (ret != 0)
    {
        free_file_context(f);
        return pvfs_status(ret);
    }

    /* Persist the header before any other opener can see the new object.
       refresh_context used to clear the prepared encryption state because
       the new object had no header yet. */
    if ((CreateOptions & FILE_DIRECTORY_FILE) == 0 && f->enc.encrypted)
    {
        PVFS_object_ref created;
        int eret;

        created.fs_id = m->fs_id;
        created.handle = handle;
        eret = ofs_enc_seal_created(m->fs_id, fs_path, created, &f->credential,
                                    &f->enc);
        if (eret != 0)
        {
            fs_remove_on(m->fs_id, fs_path, &f->credential);
            free_file_context(f);
            return pvfs_status(eret);
        }
    }

    status = refresh_context(f, FileInfo);
    if (!NT_SUCCESS(status))
    {
        if ((CreateOptions & FILE_DIRECTORY_FILE) == 0)
            fs_remove_on(m->fs_id, fs_path, &f->credential);
        free_file_context(f);
        return status;
    }
    if ((CreateOptions & FILE_DIRECTORY_FILE) == 0 &&
        ofs_enc_plaintext_blocked(m->fs_id, fs_path, &f->credential))
    {
        fs_remove_on(m->fs_id, fs_path, &f->credential);
        free_file_context(f);
        return STATUS_ACCESS_DENIED;
    }

    if (CreateOptions & FILE_DIRECTORY_FILE)
    {
        int eret = ofs_enc_inherit_dir(m->fs_id, fs_path, &f->credential);
        if (eret != 0)
        {
            free_file_context(f);
            return pvfs_status(eret);
        }
    }
    else if (f->enc.encrypted && FileInfo != NULL)
        FileInfo->FileSize = 0;

    *PFileContext = f;
    return STATUS_SUCCESS;
}

static NTSTATUS ofs_Open(FSP_FILE_SYSTEM *FileSystem,
                         PWSTR FileName, UINT32 CreateOptions,
                         UINT32 GrantedAccess, PVOID *PFileContext,
                         FSP_FSCTL_FILE_INFO *FileInfo)
{
    orangefs_mount_t *m = mount_of(FileSystem);
    char fs_path[PVFS_PATH_MAX];
    ofs_file_t *f;
    NTSTATUS status;

    (void) CreateOptions;

    if (m->cfg.read_only &&
        (GrantedAccess & (FILE_WRITE_DATA | FILE_APPEND_DATA | DELETE)))
        return STATUS_MEDIA_WRITE_PROTECTED;

    status = to_fs_path(m, FileName, fs_path);
    if (!NT_SUCCESS(status))
        return status;

    f = new_file_context(m, fs_path);
    if (f == NULL)
        return STATUS_INSUFFICIENT_RESOURCES;

    status = requestor_credential(m, operation_token(), &f->credential);
    if (NT_SUCCESS(status))
        status = refresh_context(f, FileInfo);
    if (!NT_SUCCESS(status))
    {
        free_file_context(f);
        return status;
    }

    *PFileContext = f;
    return STATUS_SUCCESS;
}

static NTSTATUS ofs_Overwrite(FSP_FILE_SYSTEM *FileSystem,
                              PVOID FileContext, UINT32 FileAttributes,
                              BOOLEAN ReplaceFileAttributes,
                              UINT64 AllocationSize,
                              FSP_FSCTL_FILE_INFO *FileInfo)
{
    ofs_file_t *f = (ofs_file_t *) FileContext;
    int ret;

    (void) FileSystem;
    (void) FileAttributes;
    (void) ReplaceFileAttributes;
    (void) AllocationSize;

    if (f->mount->cfg.read_only)
        return STATUS_MEDIA_WRITE_PROTECTED;

    if (!f->enc.encrypted &&
        ofs_enc_plaintext_blocked(f->mount->fs_id, f->fs_path, &f->credential))
        return STATUS_ACCESS_DENIED;
    if (f->enc.encrypted)
        ret = ofs_enc_truncate(f->mount->fs_id, f->fs_path, &f->ref,
                               &f->credential, &f->enc, 0);
    else
        ret = fs_truncate_on(f->mount->fs_id, f->fs_path, 0, &f->credential);
    if (ret != 0)
        return pvfs_status(ret);

    return context_info(f, FileInfo);
}

static VOID ofs_Cleanup(FSP_FILE_SYSTEM *FileSystem, PVOID FileContext,
                        PWSTR FileName, ULONG Flags)
{
    ofs_file_t *f = (ofs_file_t *) FileContext;
    int ret;

    (void) FileSystem;
    (void) FileName;

    if (f == NULL)
        return;

    if (Flags & FspCleanupDelete)
    {
        ret = fs_remove_on(f->mount->fs_id, f->fs_path, &f->credential);
        if (ret != 0)
            client_debug("winfsp: delete %s failed (%d)\n", f->fs_path, ret);
        else
            ofs_enc_invalidate(f->mount->fs_id, f->fs_path);
    }
    else if (f->enc.encrypted && ofs_enc_live_dirty(&f->enc))
    {
        ret = ofs_enc_flush(f->mount->fs_id, f->fs_path, &f->ref,
                            &f->credential, &f->enc);
        if (ret != 0)
        {
            client_debug("winfsp: encrypted flush %s failed (%d)\n",
                         f->fs_path, ret);
            fprintf(stderr, "winfsp: encrypted flush %s failed (%d); dirty data kept\n",
                    f->fs_path, ret);
        }
    }
    /* timestamps are maintained by the OrangeFS servers on write */
}

static VOID ofs_Close(FSP_FILE_SYSTEM *FileSystem, PVOID FileContext)
{
    (void) FileSystem;
    free_file_context((ofs_file_t *) FileContext);
}

static NTSTATUS ofs_Read(FSP_FILE_SYSTEM *FileSystem, PVOID FileContext,
                         PVOID Buffer, UINT64 Offset, ULONG Length,
                         PULONG PBytesTransferred)
{
    ofs_file_t *f = (ofs_file_t *) FileContext;
    PVFS_size done = 0;
    int ret;

    (void) FileSystem;

    *PBytesTransferred = 0;
    if (f->is_dir)
        return STATUS_FILE_IS_A_DIRECTORY;
    if (Length == 0)
        return STATUS_SUCCESS;

    if (f->enc.encrypted)
    {
        uint32_t got = 0;
        ret = ofs_enc_prefetch(f->ref, &f->credential, &f->enc);
        if (ret != 0)
            return pvfs_status(ret);
        ret = ofs_enc_read(f->ref, &f->credential, &f->enc, Buffer, Offset,
                           Length, &got);
        if (ret != 0)
            return pvfs_status(ret);
        if (got == 0)
            return STATUS_END_OF_FILE;
        *PBytesTransferred = got;
        return STATUS_SUCCESS;
    }

    /* Small reads, including Get-FileHash, are served from a 1 MiB
       read-ahead window so each request is not a separate server I/O. */
    if (Length < (1024u * 1024u))
    {
        if (f->ra_buf == NULL || Offset < f->ra_off ||
            Offset + Length > f->ra_off + f->ra_len)
        {
            PVFS_size got = 0;
            uint32_t want = 1024u * 1024u;
            if (f->ra_buf == NULL)
            {
                f->ra_buf = (unsigned char *) malloc(want);
                if (f->ra_buf == NULL)
                    return STATUS_INSUFFICIENT_RESOURCES;
            }
            ret = fs_io2(PVFS_IO_READ, f->ref, f->ra_buf, want, Offset, &got,
                         &f->credential);
            if (ret != 0)
                return pvfs_status(ret);
            if (got <= 0)
                return STATUS_END_OF_FILE;
            f->ra_off = Offset;
            f->ra_len = (uint32_t) got;
        }
        if (Offset >= f->ra_off + f->ra_len)
            return STATUS_END_OF_FILE;
        done = f->ra_len - (uint32_t) (Offset - f->ra_off);
        if (done > Length)
            done = Length;
        memcpy(Buffer, f->ra_buf + (Offset - f->ra_off), (size_t) done);
        *PBytesTransferred = (ULONG) done;
        return STATUS_SUCCESS;
    }

    f->ra_len = 0;
    ret = fs_io2(PVFS_IO_READ, f->ref, Buffer, Length, Offset, &done,
                 &f->credential);
    if (ret != 0)
        return pvfs_status(ret);
    if (done <= 0)
        return STATUS_END_OF_FILE;

    *PBytesTransferred = (ULONG) done;
    return STATUS_SUCCESS;
}

static NTSTATUS ofs_Write(FSP_FILE_SYSTEM *FileSystem, PVOID FileContext,
                          PVOID Buffer, UINT64 Offset, ULONG Length,
                          BOOLEAN WriteToEndOfFile, BOOLEAN ConstrainedIo,
                          PULONG PBytesTransferred,
                          FSP_FSCTL_FILE_INFO *FileInfo)
{
    ofs_file_t *f = (ofs_file_t *) FileContext;
    FSP_FSCTL_FILE_INFO cur;
    PVFS_size done = 0;
    NTSTATUS status;
    int ret;

    (void) FileSystem;

    *PBytesTransferred = 0;
    if (f->mount->cfg.read_only)
        return STATUS_MEDIA_WRITE_PROTECTED;
    if (f->is_dir)
        return STATUS_FILE_IS_A_DIRECTORY;

    if (WriteToEndOfFile || ConstrainedIo)
    {
        status = context_info(f, &cur);
        if (!NT_SUCCESS(status))
            return status;
        if (WriteToEndOfFile)
            Offset = cur.FileSize;
        if (ConstrainedIo)
        {
            /* paging I/O must not extend the file */
            if (Offset >= cur.FileSize)
                return context_info(f, FileInfo);
            if (Offset + Length > cur.FileSize)
                Length = (ULONG) (cur.FileSize - Offset);
        }
    }

    if (Length > 0)
    {
        if (!f->enc.encrypted &&
            (f->enc.handle ?
             ofs_enc_store_handle_blocked(f->enc.handle, &f->credential) :
             ofs_enc_plaintext_blocked(f->mount->fs_id, f->fs_path,
                                       &f->credential)))
            return STATUS_ACCESS_DENIED;
        if (f->enc.encrypted)
        {
            ret = ofs_enc_write(f->mount->fs_id, f->fs_path, f->ref,
                                &f->credential, &f->enc, Buffer, Offset,
                                Length);
            if (ret != 0)
                return pvfs_status(ret);
        }
        else
        {
            f->ra_len = 0;
            ret = fs_io2(PVFS_IO_WRITE, f->ref, Buffer, Length, Offset, &done,
                         &f->credential);
            if (ret != 0)
                return pvfs_status(ret);
            /* a short write is an error: never report partial success */
            if (done != (PVFS_size) Length)
                return STATUS_DATA_ERROR;
        }
    }

    *PBytesTransferred = Length;
    return context_info(f, FileInfo);
}

static NTSTATUS ofs_Flush(FSP_FILE_SYSTEM *FileSystem, PVOID FileContext,
                          FSP_FSCTL_FILE_INFO *FileInfo)
{
    ofs_file_t *f = (ofs_file_t *) FileContext;
    int ret;

    (void) FileSystem;

    if (f == NULL)
        return STATUS_SUCCESS;     /* volume flush */
    if (f->is_dir)
        return context_info(f, FileInfo);

    if (ofs_enc_live_dirty(&f->enc))
    {
        ret = ofs_enc_flush(f->mount->fs_id, f->fs_path, &f->ref,
                            &f->credential, &f->enc);
        if (ret != 0)
            return pvfs_status(ret);
    }
    if (f->enc.encrypted)
        f->ref = ofs_enc_live_ref(&f->enc);

    ret = PVFS_sys_flush(f->ref, &f->credential, NULL);
    if (ret != 0)
        return pvfs_status(ret);

    return context_info(f, FileInfo);
}

static NTSTATUS ofs_GetFileInfo(FSP_FILE_SYSTEM *FileSystem,
                                PVOID FileContext,
                                FSP_FSCTL_FILE_INFO *FileInfo)
{
    (void) FileSystem;
    return context_info((ofs_file_t *) FileContext, FileInfo);
}

static NTSTATUS ofs_SetBasicInfo(FSP_FILE_SYSTEM *FileSystem,
                                 PVOID FileContext, UINT32 FileAttributes,
                                 UINT64 CreationTime, UINT64 LastAccessTime,
                                 UINT64 LastWriteTime, UINT64 ChangeTime,
                                 FSP_FSCTL_FILE_INFO *FileInfo)
{
    ofs_file_t *f = (ofs_file_t *) FileContext;
    PVFS_sys_attr attr;
    int ret;

    (void) FileSystem;
    (void) FileAttributes;   /* no DOS attribute bits in OrangeFS */
    (void) CreationTime;     /* no birth time in OrangeFS */
    (void) ChangeTime;       /* ctime is maintained by the server */

    if (f->mount->cfg.read_only)
        return STATUS_MEDIA_WRITE_PROTECTED;

    memset(&attr, 0, sizeof(attr));
    if (LastAccessTime != 0)
    {
        attr.atime = (PVFS_time) ofs_filetime_to_posix(LastAccessTime);
        attr.mask |= PVFS_ATTR_SYS_ATIME | PVFS_ATTR_SYS_ATIME_SET;
    }
    if (LastWriteTime != 0)
    {
        attr.mtime = (PVFS_time) ofs_filetime_to_posix(LastWriteTime);
        attr.mask |= PVFS_ATTR_SYS_MTIME | PVFS_ATTR_SYS_MTIME_SET;
    }
    if (attr.mask != 0)
    {
        ret = fs_setattr_on(f->mount->fs_id, f->fs_path, &attr,
                            &f->credential);
        if (ret != 0)
            return pvfs_status(ret);
    }

    return context_info(f, FileInfo);
}

static NTSTATUS ofs_SetFileSize(FSP_FILE_SYSTEM *FileSystem,
                                PVOID FileContext, UINT64 NewSize,
                                BOOLEAN SetAllocationSize,
                                FSP_FSCTL_FILE_INFO *FileInfo)
{
    ofs_file_t *f = (ofs_file_t *) FileContext;
    FSP_FSCTL_FILE_INFO cur;
    NTSTATUS status;
    int ret;

    (void) FileSystem;

    if (f->mount->cfg.read_only)
        return STATUS_MEDIA_WRITE_PROTECTED;

    if (SetAllocationSize)
    {
        /* allocation is implicit; only shrink when it cuts the file */
        status = context_info(f, &cur);
        if (!NT_SUCCESS(status))
            return status;
        if (NewSize >= cur.FileSize)
        {
            *FileInfo = cur;
            return STATUS_SUCCESS;
        }
    }

    if (!f->enc.encrypted &&
        ofs_enc_plaintext_blocked(f->mount->fs_id, f->fs_path, &f->credential))
        return STATUS_ACCESS_DENIED;
    if (f->enc.encrypted)
        ret = ofs_enc_truncate(f->mount->fs_id, f->fs_path, &f->ref,
                               &f->credential, &f->enc, NewSize);
    else
        ret = fs_truncate_on(f->mount->fs_id, f->fs_path, (PVFS_size) NewSize,
                             &f->credential);
    if (ret != 0)
        return pvfs_status(ret);

    return context_info(f, FileInfo);
}

static NTSTATUS ofs_CanDelete(FSP_FILE_SYSTEM *FileSystem, PVOID FileContext,
                              PWSTR FileName)
{
    ofs_file_t *f = (ofs_file_t *) FileContext;
    PVFS_ds_position token = PVFS_READDIR_START;
    char name_buf[PVFS_NAME_MAX + 1], *names[1];
    PVFS_sys_attr attr;
    int32_t count = 0;
    int ret;

    (void) FileSystem;
    (void) FileName;

    if (f->mount->cfg.read_only)
        return STATUS_MEDIA_WRITE_PROTECTED;
    if (!f->is_dir)
        return STATUS_SUCCESS;

    names[0] = name_buf;
    memset(&attr, 0, sizeof(attr));
    ret = fs_find_files_on(f->mount->fs_id, f->fs_path, &f->credential,
                           &token, 1, &count, names, &attr);
    if (ret != 0)
        return pvfs_status(ret);

    return count > 0 ? STATUS_DIRECTORY_NOT_EMPTY : STATUS_SUCCESS;
}

static NTSTATUS ofs_Rename(FSP_FILE_SYSTEM *FileSystem, PVOID FileContext,
                           PWSTR FileName, PWSTR NewFileName,
                           BOOLEAN ReplaceIfExists)
{
    orangefs_mount_t *m = mount_of(FileSystem);
    ofs_file_t *f = (ofs_file_t *) FileContext;
    char old_path[PVFS_PATH_MAX], new_path[PVFS_PATH_MAX];
    PVFS_sys_attr attr;
    NTSTATUS status;
    int ret;

    if (m->cfg.read_only)
        return STATUS_MEDIA_WRITE_PROTECTED;

    status = to_fs_path(m, FileName, old_path);
    if (NT_SUCCESS(status))
        status = to_fs_path(m, NewFileName, new_path);
    if (!NT_SUCCESS(status))
        return status;

    /* existing target: look it up, but do not delete it yet */
    memset(&attr, 0, sizeof(attr));
    ret = fs_getattr_on(m->fs_id, new_path, &f->credential, &attr);
    if (ret == 0)
    {
        int target_is_dir = (attr.objtype & PVFS_TYPE_DIRECTORY) != 0;
        PVFS_handle old_handle = 0, new_handle = 0;
        int same_object;

        PVFS_util_release_sys_attr(&attr);
        if (fs_lookup_on(m->fs_id, old_path, &f->credential, &old_handle) != 0 ||
            fs_lookup_on(m->fs_id, new_path, &f->credential, &new_handle) != 0)
            return STATUS_OBJECT_NAME_NOT_FOUND;
        same_object = (old_handle == new_handle);
        /* Case-only names are the same object only when the handles match. */
        if (!same_object)
        {
            if (!ReplaceIfExists)
                return STATUS_OBJECT_NAME_COLLISION;
            if (target_is_dir)
                return STATUS_ACCESS_DENIED;
        }
    }
    else if (ret != -PVFS_ENOENT)
        return pvfs_status(ret);

    /* Rename only when both directories have the same effective policy.
       A cross-boundary move returns the cross-device error so the file
       cannot keep a state that contradicts its destination. */
    {
        char old_parent[PVFS_PATH_MAX], new_parent[PVFS_PATH_MAX];
        char old_kek[OFS_ENC_KEK_ID_MAX + 1], new_kek[OFS_ENC_KEK_ID_MAX + 1];
        const char *slash;

        slash = strrchr(old_path, '/');
        if (slash == NULL || slash == old_path)
            strcpy(old_parent, "/");
        else
        {
            memcpy(old_parent, old_path, (size_t) (slash - old_path));
            old_parent[slash - old_path] = '\0';
        }
        slash = strrchr(new_path, '/');
        if (slash == NULL || slash == new_path)
            strcpy(new_parent, "/");
        else
        {
            memcpy(new_parent, new_path, (size_t) (slash - new_path));
            new_parent[slash - new_path] = '\0';
        }
        if (f->is_dir)
            ret = ofs_enc_dir_policy(m->fs_id, old_path, &f->credential,
                                     old_kek, sizeof(old_kek));
        else
            ret = ofs_enc_dir_policy(m->fs_id, old_parent, &f->credential,
                                     old_kek, sizeof(old_kek));
        if (ret == 0)
            ret = ofs_enc_dir_policy(m->fs_id, new_parent, &f->credential,
                                     new_kek, sizeof(new_kek));
        if (ret != 0)
            return pvfs_status(ret);
        if (strcmp(old_kek, new_kek) != 0)
            return STATUS_NOT_SAME_DEVICE;
    }

    if (ofs_enc_live_dirty(&f->enc))
    {
        ret = ofs_enc_flush(m->fs_id, f->fs_path, &f->ref, &f->credential,
                            &f->enc);
        if (ret != 0)
            return pvfs_status(ret);
    }

    /* PVFS_sys_rename replaces an existing file in one step. */
    ret = fs_rename_on(m->fs_id, old_path, new_path, &f->credential);
    if (ret != 0)
        return pvfs_status(ret);
    if (_stricmp(old_path, new_path) != 0)
        ofs_enc_invalidate(m->fs_id, new_path);

    /* WinFsp serializes rename against other operations on the volume */
    strncpy(f->fs_path, new_path, PVFS_PATH_MAX - 1);
    f->fs_path[PVFS_PATH_MAX - 1] = '\0';
    if (f->is_dir)
        ofs_enc_rename_prefix(m->fs_id, old_path, new_path);
    else
        ofs_enc_set_path(&f->enc, f->fs_path);
    return STATUS_SUCCESS;
}

static NTSTATUS ofs_GetSecurity(FSP_FILE_SYSTEM *FileSystem,
                                PVOID FileContext,
                                PSECURITY_DESCRIPTOR SecurityDescriptor,
                                SIZE_T *PSecurityDescriptorSize)
{
    ofs_backend_t *b = backend_of(mount_of(FileSystem));

    (void) FileContext;

    if (PSecurityDescriptorSize == NULL)
        return STATUS_INVALID_PARAMETER;
    if (b->sd_size > *PSecurityDescriptorSize)
    {
        *PSecurityDescriptorSize = b->sd_size;
        return STATUS_BUFFER_OVERFLOW;
    }
    *PSecurityDescriptorSize = b->sd_size;
    if (SecurityDescriptor != NULL)
        memcpy(SecurityDescriptor, b->sd, b->sd_size);
    return STATUS_SUCCESS;
}

static NTSTATUS ofs_SetSecurity(FSP_FILE_SYSTEM *FileSystem,
                                PVOID FileContext,
                                SECURITY_INFORMATION SecurityInformation,
                                PSECURITY_DESCRIPTOR ModificationDescriptor)
{
    (void) FileSystem;
    (void) FileContext;
    (void) SecurityInformation;
    (void) ModificationDescriptor;

    /* Windows ACLs are not stored; OrangeFS permissions are POSIX mode
       bits and ACLs managed from POSIX clients. Accept and ignore so
       copy tools that set security do not fail. */
    return STATUS_SUCCESS;
}

static BOOLEAN add_dir_entry(ofs_file_t *f, const char *name,
                             const PVFS_sys_attr *attr, PVFS_handle handle,
                             NTSTATUS *status)
{
    union {
        UINT8 bytes[sizeof(FSP_FSCTL_DIR_INFO) +
                    (PVFS_NAME_MAX + 1) * sizeof(WCHAR)];
        FSP_FSCTL_DIR_INFO d;
    } buf;
    uint16_t wname[PVFS_NAME_MAX + 1];
    int wlen;

    wlen = ofs_utf8_to_utf16(name, wname, PVFS_NAME_MAX + 1);
    if (wlen <= 0)
        return TRUE;    /* skip names that are not valid UTF-8 */

    memset(&buf.d, 0, sizeof(buf.d));
    buf.d.Size = (UINT16) (FIELD_OFFSET(FSP_FSCTL_DIR_INFO, FileNameBuf) +
                           wlen * sizeof(WCHAR));
    attr_to_file_info(f->mount, attr, handle, name, &f->credential,
                      &buf.d.FileInfo);
    memcpy(buf.d.FileNameBuf, wname, wlen * sizeof(WCHAR));

    return FspFileSystemFillDirectoryBuffer(&f->dir_buffer, &buf.d, status);
}

static NTSTATUS fill_directory(ofs_file_t *f)
{
    PVFS_ds_position token = PVFS_READDIR_START;
    char *names[OFS_DIR_BATCH];
    PVFS_sys_attr *attrs;
    PVFS_sys_attr self;
    NTSTATUS status = STATUS_SUCCESS;
    int32_t count, i;
    int ret = 0;

    attrs = (PVFS_sys_attr *) calloc(OFS_DIR_BATCH, sizeof(PVFS_sys_attr));
    names[0] = (char *) calloc(OFS_DIR_BATCH, PVFS_NAME_MAX + 1);
    if (attrs == NULL || names[0] == NULL)
    {
        free(attrs);
        free(names[0]);
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    for (i = 1; i < OFS_DIR_BATCH; i++)
        names[i] = names[0] + i * (PVFS_NAME_MAX + 1);

    /* "." and ".." for everything except the volume root */
    if (strcmp(f->fs_path, "/") != 0 && strcmp(f->fs_path, f->mount->cfg.root))
    {
        PVFS_sysresp_getattr resp;

        memset(&resp, 0, sizeof(resp));
        if (PVFS_sys_getattr(f->ref, PVFS_ATTR_SYS_ALL_NOHINT, &f->credential,
                             &resp, NULL) == 0)
        {
            self = resp.attr;
            if (!add_dir_entry(f, ".", &self, f->ref.handle, &status) ||
                !add_dir_entry(f, "..", &self, f->ref.handle, &status))
                ret = -1;
            PVFS_util_release_sys_attr(&resp.attr);
        }
    }

    while (ret == 0)
    {
        count = 0;
        memset(attrs, 0, OFS_DIR_BATCH * sizeof(PVFS_sys_attr));
        ret = fs_find_files_on(f->mount->fs_id, f->fs_path, &f->credential,
                               &token, OFS_DIR_BATCH, &count, names, attrs);
        if (ret != 0)
        {
            status = pvfs_status(ret);
            break;
        }
        if (count == 0)
            break;
        for (i = 0; i < count; i++)
        {
            size_t nlen = strlen(names[i]);

            /* Crash-recovery siblings stay out of directory listings. */
            if (ofs_enc_hidden_name(names[i]))
                continue;
            (void) nlen;
            /* handle is not returned per entry; 0 lets Windows treat the
               IndexNumber as unknown */
            if ((attrs[i].objtype & PVFS_TYPE_DIRECTORY) == 0)
            {
                char child[PVFS_PATH_MAX];
                uint64_t plain = 0;
                int eret;

                if (strcmp(f->fs_path, "/") == 0)
                    _snprintf(child, sizeof(child), "/%s", names[i]);
                else
                    _snprintf(child, sizeof(child), "%s/%s", f->fs_path,
                              names[i]);
                child[sizeof(child) - 1] = '\0';
                eret = ofs_enc_plain_size(f->mount->fs_id, child,
                                          &f->credential, &plain);
                if (eret == 0)
                    attrs[i].size = (PVFS_size) plain;
            }
            if (!add_dir_entry(f, names[i], &attrs[i], 0, &status))
            {
                ret = -1;
                break;
            }
        }
        if (count < OFS_DIR_BATCH)
            break;
    }

    free(attrs);
    free(names[0]);
    return status;
}

static NTSTATUS ofs_ReadDirectory(FSP_FILE_SYSTEM *FileSystem,
                                  PVOID FileContext, PWSTR Pattern,
                                  PWSTR Marker, PVOID Buffer, ULONG Length,
                                  PULONG PBytesTransferred)
{
    ofs_file_t *f = (ofs_file_t *) FileContext;
    NTSTATUS status = STATUS_SUCCESS;

    (void) FileSystem;
    (void) Pattern;   /* WinFsp applies the pattern */

    if (!f->is_dir)
        return STATUS_NOT_A_DIRECTORY;

    if (FspFileSystemAcquireDirectoryBuffer(&f->dir_buffer, Marker == NULL,
                                            &status))
    {
        status = fill_directory(f);
        FspFileSystemReleaseDirectoryBuffer(&f->dir_buffer);
    }
    if (!NT_SUCCESS(status))
        return status;

    FspFileSystemReadDirectoryBuffer(&f->dir_buffer, Marker, Buffer, Length,
                                     PBytesTransferred);
    return STATUS_SUCCESS;
}

static FSP_FILE_SYSTEM_INTERFACE ofs_interface =
{
    ofs_GetVolumeInfo,
    ofs_SetVolumeLabel,
    ofs_GetSecurityByName,
    ofs_Create,
    ofs_Open,
    ofs_Overwrite,
    ofs_Cleanup,
    ofs_Close,
    ofs_Read,
    ofs_Write,
    ofs_Flush,
    ofs_GetFileInfo,
    ofs_SetBasicInfo,
    ofs_SetFileSize,
    ofs_CanDelete,
    ofs_Rename,
    ofs_GetSecurity,
    ofs_SetSecurity,
    ofs_ReadDirectory,
};

/* ---------------------------------------------------------------- */
/* mount lifecycle                                                   */

static int resolve_mount(orangefs_mount_t *m, char *err, size_t err_len)
{
    PVFS_fs_id fs_id = PVFS_FS_ID_NULL;
    PVFS_credential cred;
    PVFS_handle root = 0;
    int ret = 0;

    switch (m->cfg.fs_kind)
    {
    case OFS_FS_SPEC_DEFAULT:
        fs_id = fs_get_id_by_index(0);
        if (fs_id == PVFS_FS_ID_NULL)
            ret = -PVFS_ENODEV;
        break;
    case OFS_FS_SPEC_TAB_NAME:
        ret = fs_find_by_name(m->cfg.fs_name, &fs_id);
        break;
    case OFS_FS_SPEC_URI:
        ret = fs_add_uri(m->cfg.server, m->cfg.fs_name, m->cfg.mount_point,
                         &fs_id, err, err_len);
        break;
    }
    if (ret != 0)
    {
        if (err[0] == '\0')
            _snprintf(err, err_len, "mount %s: file system not available "
                      "(%d)", m->cfg.mount_point, ret);
        return ret;
    }

    /* the mount root must exist */
    memset(&cred, 0, sizeof(cred));
    ret = get_system_credential(&cred);
    if (ret == 0)
        ret = apply_mount_key(m, &cred);
    if (ret == 0)
        ret = fs_lookup_on(fs_id, m->cfg.root, &cred, &root);
    cleanup_credential(&cred);
    if (ret != 0)
    {
        _snprintf(err, err_len, "mount %s: could not resolve root %s (%d)",
                  m->cfg.mount_point, m->cfg.root, ret);
        return ret;
    }

    ofs_mount_table_set_resolved(m, (int32_t) fs_id, (uint64_t) root);
    return 0;
}

static NTSTATUS start_mount(orangefs_mount_t *m, PORANGEFS_OPTIONS options)
{
    FSP_FSCTL_VOLUME_PARAMS vp;
    FSP_FILE_SYSTEM *fs = NULL;
    ofs_backend_t *b;
    uint16_t wbuf[OFS_MOUNT_PATH_MAX];
    NTSTATUS status;

    b = (ofs_backend_t *) calloc(1, sizeof(ofs_backend_t));
    if (b == NULL)
        return STATUS_INSUFFICIENT_RESOURCES;
    InitializeSRWLock(&b->label_lock);
    if (ofs_utf8_to_utf16(m->cfg.volume_label, wbuf, OFS_MOUNT_LABEL_MAX) < 0 ||
        ofs_utf8_to_utf16(m->cfg.mount_point, (uint16_t *) b->mount_point,
                          OFS_MOUNT_PATH_MAX) < 0)
    {
        free(b);
        return STATUS_OBJECT_NAME_INVALID;
    }
    memcpy(b->label, wbuf, sizeof(b->label));

    if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(OFS_ROOT_SDDL,
            SDDL_REVISION_1, &b->sd, &b->sd_size))
    {
        status = FspNtStatusFromWin32(GetLastError());
        free(b);
        return status;
    }

    memset(&vp, 0, sizeof(vp));
    vp.Version = sizeof(FSP_FSCTL_VOLUME_PARAMS);
    vp.SectorSize = OFS_SECTOR_SIZE;
    vp.SectorsPerAllocationUnit = OFS_SECTORS_PER_AU;
    vp.MaxComponentLength = PVFS_NAME_MAX;
    vp.VolumeCreationTime = ofs_posix_to_filetime(0);
    vp.VolumeSerialNumber = m->volume_serial;
    vp.FileInfoTimeout = OFS_FILE_INFO_TIMEOUT_MS;
    vp.CaseSensitiveSearch = 1;          /* POSIX names */
    vp.CasePreservedNames = 1;
    vp.UnicodeOnDisk = 1;
    vp.PersistentAcls = 1;
    vp.PostCleanupWhenModifiedOnly = 1;
    vp.UmFileContextIsUserContext2 = 1;
    vp.ReadOnlyVolume = m->cfg.read_only ? 1 : 0;
    wcscpy_s(vp.FileSystemName, sizeof(vp.FileSystemName) / sizeof(WCHAR),
             L"OrangeFS");

    status = FspFileSystemCreate(L"" FSP_FSCTL_DISK_DEVICE_NAME, &vp,
                                 &ofs_interface, &fs);
    if (!NT_SUCCESS(status))
    {
        LocalFree(b->sd);
        free(b);
        return status;
    }
    fs->UserContext = m;
    m->backend = b;
    m->file_system = fs;

    if (options->debug)
        FspFileSystemSetDebugLog(fs, (UINT32) -1);

    status = FspFileSystemSetMountPoint(fs, b->mount_point);
    if (NT_SUCCESS(status))
        status = FspFileSystemStartDispatcher(fs, (ULONG) options->threads);
    if (!NT_SUCCESS(status))
    {
        FspFileSystemDelete(fs);
        LocalFree(b->sd);
        free(b);
        m->backend = NULL;
        m->file_system = NULL;
        return status;
    }

    m->state = OFS_MOUNT_STATE_RUNNING;
    InterlockedIncrement(&g_running);
    return STATUS_SUCCESS;
}

static void stop_mount(orangefs_mount_t *m, void *arg)
{
    FSP_FILE_SYSTEM *fs = (FSP_FILE_SYSTEM *) m->file_system;
    ofs_backend_t *b = backend_of(m);

    (void) arg;

    if (fs != NULL)
    {
        FspFileSystemStopDispatcher(fs);
        FspFileSystemRemoveMountPoint(fs);
        FspFileSystemDelete(fs);
        if (m->state == OFS_MOUNT_STATE_RUNNING)
            InterlockedDecrement(&g_running);
    }
    if (b != NULL)
    {
        LocalFree(b->sd);
        free(b);
    }
    client_debug("winfsp: unmounted %s\n", m->cfg.mount_point);
}


static HANDLE create_reload_event(void)
{
    SECURITY_ATTRIBUTES sa;
    PSECURITY_DESCRIPTOR sd = NULL;
    HANDLE h;

    if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(
            OFS_RELOAD_EVENT_SDDL, SDDL_REVISION_1, &sd, NULL))
    {
        client_debug("winfsp: reload event SDDL failed (%lu)\n",
                     (unsigned long) GetLastError());
        return NULL;
    }

    ZeroMemory(&sa, sizeof(sa));
    sa.nLength = sizeof(sa);
    sa.lpSecurityDescriptor = sd;
    sa.bInheritHandle = FALSE;

    h = CreateEventW(&sa, FALSE, FALSE, OFS_RELOAD_MOUNTS_EVENT);
    if (h == NULL)
    {
        client_debug("winfsp: could not create %S (%lu); hot mount reload disabled\n",
                     OFS_RELOAD_MOUNTS_EVENT, (unsigned long) GetLastError());
    }
    LocalFree(sd);
    return h;
}

static void start_one_mount(orangefs_mount_t *m, PORANGEFS_OPTIONS options)
{
    char err[512];
    NTSTATUS status;

    err[0] = '\0';
    if (resolve_mount(m, err, sizeof(err)) != 0)
    {
        m->state = OFS_MOUNT_STATE_FAILED;
        report_error(err, 0);
        return;
    }
    status = start_mount(m, options);
    if (!NT_SUCCESS(status))
    {
        m->state = OFS_MOUNT_STATE_FAILED;
        m->last_error = (int) status;
        _snprintf(err, sizeof(err), "mount %s: WinFsp start failed "
                  "(0x%08lx)", m->cfg.mount_point, (unsigned long) status);
        report_error(err, 0);
        return;
    }
    client_debug("winfsp: mounted %s (fs_id %d, root %s)\n",
                 m->cfg.mount_point, m->fs_id, m->cfg.root);
}

static void reload_mounts(PORANGEFS_OPTIONS options)
{
    ofs_mount_list_t desired, current;
    ofs_mount_diff_t diff;
    char err[512];
    int i;

    err[0] = '\0';
    if (get_config_mounts(&desired, err, sizeof(err)) != 0)
    {
        report_error(err[0] ? err : "winfsp: reload_mounts config read failed", 0);
        return;
    }

    if (desired.count == 0 && options->mount_point[0] != '\0')
    {
        char *args[2];
        args[0] = options->mount_point;
        args[1] = NULL;
        if (ofs_mount_add_args(&desired, args, 1, err, sizeof(err)) != 0)
        {
            report_error(err, 0);
            return;
        }
    }

    ofs_mount_table_snapshot_active(&g_mounts, &current);
    if (ofs_mount_diff_compute(&current, &desired, &diff) != 0)
        return;

    for (i = 0; i < diff.removed.count; i++)
    {
        ofs_mount_table_remove_point(&g_mounts,
                                     diff.removed.mounts[i].mount_point,
                                     stop_mount, NULL);
    }

    for (i = 0; i < diff.modified_old.count; i++)
    {
        orangefs_mount_t *m = NULL;
        ofs_mount_table_remove_point(&g_mounts,
                                     diff.modified_old.mounts[i].mount_point,
                                     stop_mount, NULL);
        if (ofs_mount_table_add(&g_mounts, &diff.modified_new.mounts[i],
                                &m) == 0 && m != NULL)
        {
            start_one_mount(m, options);
        }
    }

    for (i = 0; i < diff.added.count; i++)
    {
        orangefs_mount_t *m = NULL;
        if (ofs_mount_table_add(&g_mounts, &diff.added.mounts[i],
                                &m) == 0 && m != NULL)
        {
            start_one_mount(m, options);
        }
    }

    client_debug("winfsp: reload complete (added=%d removed=%d modified=%d running=%d)\n",
                 diff.added.count, diff.removed.count,
                 diff.modified_new.count, (int) g_running);
}

int winfsp_run(PORANGEFS_OPTIONS options)
{
    ofs_mount_list_t single;
    const ofs_mount_list_t *list = &options->mounts;
    char err[512];
    NTSTATUS status;
    int i;

    if (!NT_SUCCESS(FspLoad(0)))
    {
        report_error("WinFsp is not installed (winfsp-x64.dll not found)", 0);
        return -1;
    }

    /* legacy single mount when no "mount" lines were configured */
    if (list->count == 0)
    {
        char *args[2];

        ofs_mount_list_init(&single);
        args[0] = options->mount_point;
        args[1] = NULL;
        if (ofs_mount_add_args(&single, args, 1, err, sizeof(err)) != 0)
        {
            report_error(err, 0);
            return -1;
        }
        list = &single;
    }

    if (ofs_mount_list_validate(list, err, sizeof(err)) != 0 ||
        ofs_mount_table_init(&g_mounts, list) != 0)
    {
        report_error(err, 0);
        return -1;
    }

    if (g_stop_event == NULL)
        g_stop_event = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (g_stop_event == NULL)
        return -1;
    ResetEvent(g_stop_event);

    if (options->threads <= 0)
        options->threads = 8;

    for (i = 0; i < g_mounts.count; i++)
    {
        orangefs_mount_t *m = &g_mounts.mounts[i];

        err[0] = '\0';
        if (resolve_mount(m, err, sizeof(err)) != 0)
        {
            m->state = OFS_MOUNT_STATE_FAILED;
            report_error(err, 0);
            continue;
        }
        status = start_mount(m, options);
        if (!NT_SUCCESS(status))
        {
            m->state = OFS_MOUNT_STATE_FAILED;
            m->last_error = (int) status;
            _snprintf(err, sizeof(err), "mount %s: WinFsp start failed "
                      "(0x%08lx)", m->cfg.mount_point, (unsigned long) status);
            report_error(err, 0);
            continue;
        }
        client_debug("winfsp: mounted %s (fs_id %d, root %s)\n",
                     m->cfg.mount_point, m->fs_id, m->cfg.root);
    }

    if (g_running == 0)
    {
        ofs_mount_table_teardown(&g_mounts, stop_mount, NULL);
        return -1;
    }

    g_reload_event = create_reload_event();

    /* dispatchers run on their own threads until stop is requested;
       reload_event hot-adds/removes only changed mounts in-place */
    for (;;)
    {
        HANDLE wait_handles[2];
        DWORD nwait = 1;
        DWORD wr;

        wait_handles[0] = g_stop_event;
        if (g_reload_event != NULL)
        {
            wait_handles[1] = g_reload_event;
            nwait = 2;
        }
        wr = WaitForMultipleObjects(nwait, wait_handles, FALSE, INFINITE);
        if (wr == WAIT_OBJECT_0 + 1 && g_reload_event != NULL)
        {
            reload_mounts(options);
            continue;
        }
        break;
    }

    if (g_reload_event != NULL)
    {
        CloseHandle(g_reload_event);
        g_reload_event = NULL;
    }

    ofs_mount_table_teardown(&g_mounts, stop_mount, NULL);
    return 0;
}

void winfsp_request_stop(void)
{
    if (g_stop_event != NULL)
        SetEvent(g_stop_event);
}

int winfsp_running_mounts(void)
{
    return (int) g_running;
}
