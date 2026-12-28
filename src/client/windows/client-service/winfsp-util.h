/*
 * (C) 2026 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/*
 * Platform-neutral helpers for the WinFsp file system backend:
 * path translation, PVFS error to NTSTATUS mapping, FILETIME
 * conversion and file attribute population.
 *
 * The NTSTATUS and FILE_ATTRIBUTE values are spelled out numerically
 * (OFS_STATUS_*, OFS_FILE_ATTRIBUTE_*) so this module has no Windows
 * header dependency; the unit tests assert they equal the SDK values.
 */

#ifndef __WINFSP_UTIL_H
#define __WINFSP_UTIL_H

#include <stddef.h>
#include <stdint.h>

typedef int32_t ofs_ntstatus_t;

#define OFS_STATUS_SUCCESS                  ((ofs_ntstatus_t) 0x00000000L)
#define OFS_STATUS_END_OF_FILE              ((ofs_ntstatus_t) 0xC0000011L)
#define OFS_STATUS_NO_MORE_FILES            ((ofs_ntstatus_t) 0x80000006L)
#define OFS_STATUS_UNSUCCESSFUL             ((ofs_ntstatus_t) 0xC0000001L)
#define OFS_STATUS_NOT_IMPLEMENTED          ((ofs_ntstatus_t) 0xC0000002L)
#define OFS_STATUS_INVALID_HANDLE           ((ofs_ntstatus_t) 0xC0000008L)
#define OFS_STATUS_INVALID_PARAMETER        ((ofs_ntstatus_t) 0xC000000DL)
#define OFS_STATUS_NO_SUCH_DEVICE           ((ofs_ntstatus_t) 0xC000000EL)
#define OFS_STATUS_INVALID_DEVICE_REQUEST   ((ofs_ntstatus_t) 0xC0000010L)
#define OFS_STATUS_NO_MEMORY                ((ofs_ntstatus_t) 0xC0000017L)
#define OFS_STATUS_ACCESS_DENIED            ((ofs_ntstatus_t) 0xC0000022L)
#define OFS_STATUS_BUFFER_TOO_SMALL         ((ofs_ntstatus_t) 0xC0000023L)
#define OFS_STATUS_OBJECT_NAME_INVALID      ((ofs_ntstatus_t) 0xC0000033L)
#define OFS_STATUS_OBJECT_NAME_NOT_FOUND    ((ofs_ntstatus_t) 0xC0000034L)
#define OFS_STATUS_OBJECT_NAME_COLLISION    ((ofs_ntstatus_t) 0xC0000035L)
#define OFS_STATUS_OBJECT_PATH_NOT_FOUND    ((ofs_ntstatus_t) 0xC000003AL)
#define OFS_STATUS_SHARING_VIOLATION        ((ofs_ntstatus_t) 0xC0000043L)
#define OFS_STATUS_DISK_FULL                ((ofs_ntstatus_t) 0xC000007FL)
#define OFS_STATUS_INSUFFICIENT_RESOURCES   ((ofs_ntstatus_t) 0xC000009AL)
#define OFS_STATUS_MEDIA_WRITE_PROTECTED    ((ofs_ntstatus_t) 0xC00000A2L)
#define OFS_STATUS_DEVICE_BUSY              ((ofs_ntstatus_t) 0x80000011L)
#define OFS_STATUS_IO_TIMEOUT               ((ofs_ntstatus_t) 0xC00000B5L)
#define OFS_STATUS_FILE_IS_A_DIRECTORY      ((ofs_ntstatus_t) 0xC00000BAL)
#define OFS_STATUS_NOT_SUPPORTED            ((ofs_ntstatus_t) 0xC00000BBL)
#define OFS_STATUS_NAME_TOO_LONG            ((ofs_ntstatus_t) 0xC0000106L)
#define OFS_STATUS_DIRECTORY_NOT_EMPTY      ((ofs_ntstatus_t) 0xC0000101L)
#define OFS_STATUS_NOT_A_DIRECTORY          ((ofs_ntstatus_t) 0xC0000103L)
#define OFS_STATUS_TOO_MANY_LINKS           ((ofs_ntstatus_t) 0xC0000265L)
#define OFS_STATUS_NOT_SAME_DEVICE          ((ofs_ntstatus_t) 0xC00000D4L)
#define OFS_STATUS_FILE_TOO_LARGE           ((ofs_ntstatus_t) 0xC0000904L)
#define OFS_STATUS_CONNECTION_REFUSED       ((ofs_ntstatus_t) 0xC0000236L)
#define OFS_STATUS_HOST_UNREACHABLE         ((ofs_ntstatus_t) 0xC000023DL)
#define OFS_STATUS_CANCELLED                ((ofs_ntstatus_t) 0xC0000120L)
#define OFS_STATUS_REPARSE_POINT_NOT_RESOLVED ((ofs_ntstatus_t) 0xC0000280L)
#define OFS_STATUS_DATA_ERROR               ((ofs_ntstatus_t) 0xC000003EL)

#define OFS_FILE_ATTRIBUTE_READONLY   0x00000001u
#define OFS_FILE_ATTRIBUTE_HIDDEN     0x00000002u
#define OFS_FILE_ATTRIBUTE_DIRECTORY  0x00000010u
#define OFS_FILE_ATTRIBUTE_ARCHIVE    0x00000020u
#define OFS_FILE_ATTRIBUTE_NORMAL     0x00000080u

/* FILETIME (100 ns ticks since 1601-01-01 UTC) of the POSIX epoch */
#define OFS_FILETIME_UNIX_EPOCH   116444736000000000ULL
#define OFS_FILETIME_TICKS_PER_SEC 10000000ULL

#define OFS_ALLOCATION_UNIT 4096ULL

/* Convert seconds since the POSIX epoch to FILETIME ticks. Times
   before 1601 clamp to 0. */
uint64_t ofs_posix_to_filetime(int64_t t);

/* Convert FILETIME ticks to POSIX seconds (floor). 0 means "unset". */
int64_t ofs_filetime_to_posix(uint64_t ft);

/* Map a PVFS return code (0 or -PVFS_E*) to an NTSTATUS. */
ofs_ntstatus_t ofs_pvfs_error_to_ntstatus(int pvfs_ret);

/* Translate a WinFsp volume-relative UTF-16 path ("\\dir\\file")
   into an OrangeFS path rooted at 'root' ("/" or "/org-a"), UTF-8
   encoded with '/' separators. Rejects "." / ".." components, stream
   names (':'), invalid UTF-16 and overflow. On success returns
   OFS_STATUS_SUCCESS. */
ofs_ntstatus_t ofs_win_path_to_fs(const uint16_t *win_path,
                                  const char *root,
                                  char *fs_path, size_t fs_path_len);

/* Same, for a UTF-8 input path (used by tests and tools). */
ofs_ntstatus_t ofs_win_path_utf8_to_fs(const char *win_path,
                                       const char *root,
                                       char *fs_path, size_t fs_path_len);

/* UTF-8 <-> UTF-16 helpers (no locale dependency). Return the number
   of code units written excluding the terminator, or -1 on error. */
int ofs_utf16_to_utf8(const uint16_t *in, char *out, size_t out_len);
int ofs_utf8_to_utf16(const char *in, uint16_t *out, size_t out_len);

/* Last component of an OrangeFS path ("/a/b" -> "b", "/" -> "") */
const char *ofs_fs_basename(const char *fs_path);

/* Neutral view of the OrangeFS attributes the backend needs. */
typedef struct {
    int is_dir;
    int is_symlink;
    uint64_t size;
    int64_t atime, mtime, ctime;   /* POSIX seconds */
    uint64_t handle;               /* becomes IndexNumber */
} ofs_stat_t;

/* Neutral mirror of FSP_FSCTL_FILE_INFO. */
typedef struct {
    uint32_t file_attributes;
    uint64_t allocation_size;
    uint64_t file_size;
    uint64_t creation_time;
    uint64_t last_access_time;
    uint64_t last_write_time;
    uint64_t change_time;
    uint64_t index_number;
} ofs_file_info_t;

/* Populate file info. 'name' is the last path component (for the
   dot-file HIDDEN convention), 'writable' is the result of the
   caller's permission check for the requesting credential. */
void ofs_fill_file_info(ofs_file_info_t *fi, const ofs_stat_t *st,
                        const char *name, int writable);

#endif
