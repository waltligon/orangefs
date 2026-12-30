/*
 * (C) 2026 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/*
 * Platform-neutral helpers for the WinFsp backend (see winfsp-util.h).
 */

#include <string.h>

/* legacy PVFS headers are /W3 clean; keep this file /W4 clean */
#ifdef _MSC_VER
#pragma warning(push, 3)
#endif
#include "pvfs2-types.h"
#ifdef _MSC_VER
#pragma warning(pop)
#endif

#include "winfsp-util.h"

uint64_t ofs_posix_to_filetime(int64_t t)
{
    /* earliest representable: 1601-01-01 */
    const int64_t min_t = -(int64_t) (OFS_FILETIME_UNIX_EPOCH /
                                      OFS_FILETIME_TICKS_PER_SEC);
    const int64_t max_t = (int64_t) ((UINT64_MAX - OFS_FILETIME_UNIX_EPOCH) /
                                     OFS_FILETIME_TICKS_PER_SEC);

    if (t <= min_t)
        return 0;
    if (t >= max_t)
        t = max_t;
    return (uint64_t) (t - min_t) * OFS_FILETIME_TICKS_PER_SEC;
}

int64_t ofs_filetime_to_posix(uint64_t ft)
{
    if (ft == 0)
        return 0;
    return (int64_t) (ft / OFS_FILETIME_TICKS_PER_SEC) -
           (int64_t) (OFS_FILETIME_UNIX_EPOCH / OFS_FILETIME_TICKS_PER_SEC);
}

ofs_ntstatus_t ofs_pvfs_error_to_ntstatus(int pvfs_ret)
{
    if (pvfs_ret == 0)
        return OFS_STATUS_SUCCESS;
    if (pvfs_ret > 0)
        pvfs_ret = -pvfs_ret;

    switch (-pvfs_ret)
    {
    case PVFS_EPERM:
    case PVFS_EACCES:
    case PVFS_ESECURITY:
        return OFS_STATUS_ACCESS_DENIED;
    case PVFS_ENOENT:
        return OFS_STATUS_OBJECT_NAME_NOT_FOUND;
    case PVFS_ENOTDIR:
        return OFS_STATUS_NOT_A_DIRECTORY;
    case PVFS_EISDIR:
        return OFS_STATUS_FILE_IS_A_DIRECTORY;
    case PVFS_EEXIST:
        return OFS_STATUS_OBJECT_NAME_COLLISION;
    case PVFS_ENOTEMPTY:
        return OFS_STATUS_DIRECTORY_NOT_EMPTY;
    case PVFS_EINVAL:
        return OFS_STATUS_INVALID_PARAMETER;
    case PVFS_ENAMETOOLONG:
        return OFS_STATUS_NAME_TOO_LONG;
    case PVFS_ENOMEM:
        return OFS_STATUS_INSUFFICIENT_RESOURCES;
    case PVFS_ENOSPC:
        return OFS_STATUS_DISK_FULL;
    case PVFS_EROFS:
        return OFS_STATUS_MEDIA_WRITE_PROTECTED;
    case PVFS_EFBIG:
        return OFS_STATUS_FILE_TOO_LARGE;
    case PVFS_EBADF:
        return OFS_STATUS_INVALID_HANDLE;
    case PVFS_EBUSY:
    case PVFS_EAGAIN:
        return OFS_STATUS_DEVICE_BUSY;
    case PVFS_EMLINK:
    case PVFS_ELOOP:
        return OFS_STATUS_TOO_MANY_LINKS;
    case PVFS_ENOSYS:
        return OFS_STATUS_NOT_IMPLEMENTED;
    case PVFS_EOPNOTSUPP:
        return OFS_STATUS_NOT_SUPPORTED;
    case PVFS_ENODEV:
    case PVFS_ENXIO:
        return OFS_STATUS_NO_SUCH_DEVICE;
    case PVFS_ETIMEDOUT:
        return OFS_STATUS_IO_TIMEOUT;
    case PVFS_ECONNREFUSED:
        return OFS_STATUS_CONNECTION_REFUSED;
    case PVFS_EHOSTUNREACH:
        return OFS_STATUS_HOST_UNREACHABLE;
    case PVFS_ECANCEL:
        return OFS_STATUS_CANCELLED;
    case PVFS_EIO:
        return OFS_STATUS_DATA_ERROR;
    case PVFS_EENCBOUND:
        /* Server refused an operation across an encryption boundary.
           Same status the client returns for its own cross-policy
           rename refusal (the Windows form of EXDEV). */
        return OFS_STATUS_NOT_SAME_DEVICE;
    default:
        return OFS_STATUS_UNSUCCESSFUL;
    }
}

int ofs_utf16_to_utf8(const uint16_t *in, char *out, size_t out_len)
{
    size_t o = 0;
    uint32_t cp;

    if (in == NULL || out == NULL || out_len == 0)
        return -1;

    while (*in)
    {
        cp = *in++;
        if (cp >= 0xD800 && cp <= 0xDBFF)
        {
            uint32_t lo = *in;
            if (lo < 0xDC00 || lo > 0xDFFF)
                return -1;
            in++;
            cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
        }
        else if (cp >= 0xDC00 && cp <= 0xDFFF)
            return -1;

        if (cp < 0x80)
        {
            if (o + 1 >= out_len) return -1;
            out[o++] = (char) cp;
        }
        else if (cp < 0x800)
        {
            if (o + 2 >= out_len) return -1;
            out[o++] = (char) (0xC0 | (cp >> 6));
            out[o++] = (char) (0x80 | (cp & 0x3F));
        }
        else if (cp < 0x10000)
        {
            if (o + 3 >= out_len) return -1;
            out[o++] = (char) (0xE0 | (cp >> 12));
            out[o++] = (char) (0x80 | ((cp >> 6) & 0x3F));
            out[o++] = (char) (0x80 | (cp & 0x3F));
        }
        else
        {
            if (o + 4 >= out_len) return -1;
            out[o++] = (char) (0xF0 | (cp >> 18));
            out[o++] = (char) (0x80 | ((cp >> 12) & 0x3F));
            out[o++] = (char) (0x80 | ((cp >> 6) & 0x3F));
            out[o++] = (char) (0x80 | (cp & 0x3F));
        }
    }
    out[o] = '\0';
    return (int) o;
}

int ofs_utf8_to_utf16(const char *in, uint16_t *out, size_t out_len)
{
    const unsigned char *p = (const unsigned char *) in;
    size_t o = 0;
    uint32_t cp;
    int extra, i;

    if (in == NULL || out == NULL || out_len == 0)
        return -1;

    while (*p)
    {
        if (*p < 0x80) { cp = *p++; extra = 0; }
        else if ((*p & 0xE0) == 0xC0) { cp = *p++ & 0x1F; extra = 1; }
        else if ((*p & 0xF0) == 0xE0) { cp = *p++ & 0x0F; extra = 2; }
        else if ((*p & 0xF8) == 0xF0) { cp = *p++ & 0x07; extra = 3; }
        else return -1;

        for (i = 0; i < extra; i++)
        {
            if ((*p & 0xC0) != 0x80)
                return -1;
            cp = (cp << 6) | (*p++ & 0x3F);
        }
        /* reject overlong encodings and surrogates */
        if ((extra == 1 && cp < 0x80) || (extra == 2 && cp < 0x800) ||
            (extra == 3 && (cp < 0x10000 || cp > 0x10FFFF)) ||
            (cp >= 0xD800 && cp <= 0xDFFF))
            return -1;

        if (cp >= 0x10000)
        {
            if (o + 2 >= out_len) return -1;
            cp -= 0x10000;
            out[o++] = (uint16_t) (0xD800 + (cp >> 10));
            out[o++] = (uint16_t) (0xDC00 + (cp & 0x3FF));
        }
        else
        {
            if (o + 1 >= out_len) return -1;
            out[o++] = (uint16_t) cp;
        }
    }
    out[o] = 0;
    return (int) o;
}

ofs_ntstatus_t ofs_win_path_utf8_to_fs(const char *win_path,
                                       const char *root,
                                       char *fs_path, size_t fs_path_len)
{
    size_t root_len, o;
    const char *p;

    if (win_path == NULL || fs_path == NULL || fs_path_len < 2)
        return OFS_STATUS_INVALID_PARAMETER;
    if (root == NULL || root[0] != '/')
        root = "/";

    /* start with the mount root, without trailing slash */
    root_len = strlen(root);
    while (root_len > 1 && root[root_len - 1] == '/')
        root_len--;
    if (root_len == 1)
        root_len = 0;           /* root "/" contributes nothing */
    if (root_len + 1 >= fs_path_len)
        return OFS_STATUS_NAME_TOO_LONG;
    memcpy(fs_path, root, root_len);
    o = root_len;

    p = win_path;
    while (*p)
    {
        const char *start;
        size_t clen;

        /* skip separators */
        while (*p == '\\' || *p == '/')
            p++;
        if (*p == '\0')
            break;
        start = p;
        while (*p && *p != '\\' && *p != '/')
        {
            if (*p == ':')
                return OFS_STATUS_OBJECT_NAME_INVALID;   /* streams */
            p++;
        }
        clen = (size_t) (p - start);
        if ((clen == 1 && start[0] == '.') ||
            (clen == 2 && start[0] == '.' && start[1] == '.'))
            return OFS_STATUS_OBJECT_NAME_INVALID;
        if (clen > 255)
            return OFS_STATUS_NAME_TOO_LONG;
        if (o + 1 + clen + 1 > fs_path_len)
            return OFS_STATUS_NAME_TOO_LONG;
        fs_path[o++] = '/';
        memcpy(fs_path + o, start, clen);
        o += clen;
    }

    if (o == 0)
        fs_path[o++] = '/';     /* volume root */
    fs_path[o] = '\0';
    return OFS_STATUS_SUCCESS;
}

ofs_ntstatus_t ofs_win_path_to_fs(const uint16_t *win_path,
                                  const char *root,
                                  char *fs_path, size_t fs_path_len)
{
    char utf8[4 * 1024 + 4];

    if (win_path == NULL)
        return OFS_STATUS_INVALID_PARAMETER;
    if (ofs_utf16_to_utf8(win_path, utf8, sizeof(utf8)) < 0)
        return OFS_STATUS_OBJECT_NAME_INVALID;
    return ofs_win_path_utf8_to_fs(utf8, root, fs_path, fs_path_len);
}

const char *ofs_fs_basename(const char *fs_path)
{
    const char *s;

    if (fs_path == NULL)
        return "";
    s = strrchr(fs_path, '/');
    return s ? s + 1 : fs_path;
}

void ofs_fill_file_info(ofs_file_info_t *fi, const ofs_stat_t *st,
                        const char *name, int writable)
{
    uint32_t attr = 0;

    if (fi == NULL || st == NULL)
        return;
    memset(fi, 0, sizeof(*fi));

    if (st->is_dir)
        attr |= OFS_FILE_ATTRIBUTE_DIRECTORY;
    if (name != NULL && name[0] == '.' && strcmp(name, ".") != 0 &&
        strcmp(name, "..") != 0)
        attr |= OFS_FILE_ATTRIBUTE_HIDDEN;
    if (!writable)
        attr |= OFS_FILE_ATTRIBUTE_READONLY;
    if (attr == 0)
        attr = OFS_FILE_ATTRIBUTE_NORMAL;
    fi->file_attributes = attr;

    fi->file_size = st->is_dir ? 0 : st->size;
    fi->allocation_size = (fi->file_size + OFS_ALLOCATION_UNIT - 1) /
                          OFS_ALLOCATION_UNIT * OFS_ALLOCATION_UNIT;

    /* OrangeFS has no birth time; ctime is the closest available */
    fi->creation_time = ofs_posix_to_filetime(st->ctime);
    fi->last_access_time = ofs_posix_to_filetime(st->atime);
    fi->last_write_time = ofs_posix_to_filetime(st->mtime);
    fi->change_time = ofs_posix_to_filetime(st->ctime);
    fi->index_number = st->handle;
}
