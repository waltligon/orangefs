/*
 * (C) 2026 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/*
 * Unit tests for the WinFsp multi-mount client core:
 *   - multi-mount orangefs.cfg "mount" parsing and validation
 *   - path translation, PVFS error -> NTSTATUS, FILETIME conversion,
 *     file attribute population
 *   - mount table lifecycle
 *
 * Builds on Windows (MSVC, with -DOFS_TEST_WINFSP to also check the
 * WinFsp SDK structures and NTSTATUS values) and on POSIX systems.
 * Exits non-zero if any check fails.
 */

#ifdef OFS_TEST_WINFSP
/* the WinFsp SDK headers are /W3 clean; keep this file /W4 clean */
#pragma warning(push, 3)
#include <winfsp/winfsp.h>
#pragma warning(pop)
#endif

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* legacy PVFS headers are /W3 clean; keep this file /W4 clean */
#ifdef _MSC_VER
#pragma warning(push, 3)
#endif
#include "pvfs2-types.h"
#ifdef _MSC_VER
#pragma warning(pop)
#endif

#include "mount-config.h"
#include "mount-table.h"
#include "winfsp-util.h"

#ifdef OFS_TEST_WINFSP
#include "winfsp-fileinfo.h"
#endif

static int g_pass, g_fail;
static const char *g_group = "";

#define CHECK(cond) do { \
    int cond_ = (cond) ? 1 : 0; \
    if (cond_) g_pass++; \
    else { g_fail++; fprintf(stderr, "FAIL [%s] %s:%d: %s\n", g_group, \
                             __FILE__, __LINE__, #cond); } \
} while (0)

#define CHECK_STR(a, b) do { \
    const char *a_ = (a), *b_ = (b); \
    if (a_ && b_ && strcmp(a_, b_) == 0) g_pass++; \
    else { g_fail++; fprintf(stderr, "FAIL [%s] %s:%d: '%s' != '%s'\n", \
                             g_group, __FILE__, __LINE__, a_ ? a_ : "(null)", \
                             b_ ? b_ : "(null)"); } \
} while (0)

static int add(ofs_mount_list_t *l, const char *line, char *err)
{
    err[0] = '\0';
    return ofs_mount_add_line(l, line, err, 256);
}

/* ---------------------------------------------------------------- */
static void test_config_legacy(void)
{
    ofs_mount_list_t l;
    char err[256];

    g_group = "config-legacy";
    ofs_mount_list_init(&l);
    CHECK(add(&l, "mount O:", err) == 0);
    CHECK(l.count == 1);
    CHECK_STR(l.mounts[0].mount_point, "O:");
    CHECK(l.mounts[0].is_drive == 1);
    CHECK(l.mounts[0].fs_kind == OFS_FS_SPEC_DEFAULT);
    CHECK_STR(l.mounts[0].root, "/");
    CHECK_STR(l.mounts[0].volume_label, "OrangeFS");
    CHECK(l.mounts[0].security_mode == OFS_MOUNT_SECURITY_INHERIT);
    CHECK(ofs_mount_list_validate(&l, err, sizeof(err)) == 0);

    /* lower case and trailing backslash spellings */
    ofs_mount_list_init(&l);
    CHECK(add(&l, "mount o:\\", err) == 0);
    CHECK_STR(l.mounts[0].mount_point, "O:");
    ofs_mount_list_init(&l);
    CHECK(add(&l, "mount q", err) == 0);
    CHECK_STR(l.mounts[0].mount_point, "Q:");

    /* config-file style NULL-terminated args (config.c path) */
    {
        char a0[] = "R:";
        char *args[] = { a0, NULL };
        ofs_mount_list_init(&l);
        CHECK(ofs_mount_add_args(&l, args, -1, err, sizeof(err)) == 0);
        CHECK(l.count == 1 && strcmp(l.mounts[0].mount_point, "R:") == 0);
    }
}

static void test_config_multi(void)
{
    ofs_mount_list_t l;
    char err[256];
    const ofs_mount_config_t *m;

    g_group = "config-multi";
    ofs_mount_list_init(&l);
    CHECK(add(&l, "mount O:", err) == 0);
    CHECK(add(&l, "mount P: tcp://meta1.example.org:3334/orangefs "
                  "label=Projects", err) == 0);
    CHECK(add(&l, "mount C:\\mnt\\ofs-org-a fs=scratch root=/org-a/ "
                  "security-mode=key key-file=C:\\OrangeFS\\org-a.pem "
                  "signing-alg=ed25519", err) == 0);
    CHECK(add(&l, "mount \"C:/mnt/ofs org b\" fs=scratch root=/org-b "
                  "read-only=yes", err) == 0);
    CHECK(add(&l, "mount N: security-mode=none", err) == 0);
    CHECK(add(&l, "mount Q: security-mode=pki", err) == 0);
    CHECK(l.count == 6);
    CHECK(ofs_mount_list_validate(&l, err, sizeof(err)) == 0);

    m = &l.mounts[1];
    CHECK(m->fs_kind == OFS_FS_SPEC_URI);
    CHECK_STR(m->server, "tcp://meta1.example.org:3334");
    CHECK_STR(m->fs_name, "orangefs");
    CHECK_STR(m->volume_label, "Projects");

    m = &l.mounts[2];
    CHECK(m->is_drive == 0);
    CHECK_STR(m->mount_point, "C:\\mnt\\ofs-org-a");
    CHECK(m->fs_kind == OFS_FS_SPEC_TAB_NAME);
    CHECK_STR(m->fs_name, "scratch");
    CHECK_STR(m->root, "/org-a");
    CHECK(m->security_mode == OFS_MOUNT_SECURITY_KEY);
    CHECK_STR(m->key_file, "C:\\OrangeFS\\org-a.pem");
    CHECK_STR(m->signing_alg, "ed25519");
    CHECK_STR(m->volume_label, "scratch");

    m = &l.mounts[3];
    CHECK_STR(m->mount_point, "C:\\mnt\\ofs org b");
    CHECK(m->read_only == 1);

    /* lookup by any spelling */
    CHECK(ofs_mount_list_find(&l, "p:") == &l.mounts[1]);
    CHECK(ofs_mount_list_find(&l, "c:/MNT/ofs-org-a/") == &l.mounts[2]);
    CHECK(ofs_mount_list_find(&l, "Z:") == NULL);

    /* key-file with inherited security mode is allowed */
    CHECK(add(&l, "mount K: fs=scratch key-file=C:\\k.pem", err) == 0);
}

static void test_config_reject(void)
{
    ofs_mount_list_t l;
    char err[256];

    g_group = "config-reject";
    ofs_mount_list_init(&l);
    CHECK(add(&l, "mount O:", err) == 0);
    /* duplicate mount point, any spelling */
    CHECK(add(&l, "mount o:\\", err) != 0);
    CHECK(strstr(err, "duplicate") != NULL);
    CHECK(add(&l, "mount C:\\mnt\\a", err) == 0);
    CHECK(add(&l, "mount c:/MNT/a/", err) != 0);
    CHECK(l.count == 2);

    /* invalid mount points */
    CHECK(add(&l, "mount 1:", err) != 0);
    CHECK(add(&l, "mount C:", err) == 0);     /* drive itself is legal */
    CHECK(add(&l, "mount mnt\\relative", err) != 0);
    CHECK(add(&l, "mount C:\\a\\..\\b", err) != 0);
    CHECK(add(&l, "mount C:\\a\\.", err) != 0);
    CHECK(add(&l, "mount C:\\a*b", err) != 0);
    CHECK(add(&l, "mount C:\\a:b", err) != 0);
    CHECK(add(&l, "mount", err) != 0);

    /* invalid file system specs and options */
    CHECK(add(&l, "mount S: http://host:3334/fs", err) != 0);
    CHECK(add(&l, "mount S: tcp://host/fs", err) != 0);
    CHECK(add(&l, "mount S: tcp://host:0/fs", err) != 0);
    CHECK(add(&l, "mount S: tcp://host:70000/fs", err) != 0);
    CHECK(add(&l, "mount S: tcp://host:3334/", err) != 0);
    CHECK(add(&l, "mount S: tcp://ho st:3334/fs", err) != 0);
    CHECK(add(&l, "mount S: fs=bad/name", err) != 0);
    CHECK(add(&l, "mount S: fs=a fs=b", err) != 0);
    CHECK(add(&l, "mount S: root=relative", err) != 0);
    CHECK(add(&l, "mount S: root=/a/../b", err) != 0);
    CHECK(add(&l, "mount S: root=/a//b", err) != 0);
    CHECK(add(&l, "mount S: security-mode=bogus", err) != 0);
    CHECK(add(&l, "mount S: security-mode=default key-file=C:\\k.pem",
              err) != 0);
    CHECK(add(&l, "mount S: label=", err) != 0);
    CHECK(add(&l, "mount S: label=ThisVolumeLabelIsFarTooLongForWindows",
              err) != 0);
    CHECK(add(&l, "mount S: color=blue", err) != 0);
    CHECK(add(&l, "mount S: fs=a stray", err) != 0);
    CHECK(add(&l, "mount S: read-only=maybe", err) != 0);
    CHECK(ofs_mount_list_find(&l, "S:") == NULL);

    /* cross-mount validation */
    ofs_mount_list_init(&l);
    CHECK(add(&l, "mount D:", err) == 0);
    CHECK(add(&l, "mount D:\\ofs", err) == 0);
    CHECK(ofs_mount_list_validate(&l, err, sizeof(err)) != 0);
    CHECK(strstr(err, "drive") != NULL);

    ofs_mount_list_init(&l);
    CHECK(add(&l, "mount C:\\mnt", err) == 0);
    CHECK(add(&l, "mount C:\\mnt\\inner", err) == 0);
    CHECK(ofs_mount_list_validate(&l, err, sizeof(err)) != 0);
    CHECK(strstr(err, "nested") != NULL);

    /* sibling with shared prefix is not nested */
    ofs_mount_list_init(&l);
    CHECK(add(&l, "mount C:\\mnt\\ofs", err) == 0);
    CHECK(add(&l, "mount C:\\mnt\\ofs2", err) == 0);
    CHECK(ofs_mount_list_validate(&l, err, sizeof(err)) == 0);
}

static void test_config_max(void)
{
    ofs_mount_list_t l;
    char err[256], line[64];
    int i;

    g_group = "config-max";
    ofs_mount_list_init(&l);
    for (i = 0; i < OFS_MAX_MOUNTS; i++)
    {
        snprintf(line, sizeof(line), "mount C:\\mnt\\ofs%02d", i);
        CHECK(add(&l, line, err) == 0);
    }
    CHECK(l.count == OFS_MAX_MOUNTS);
    CHECK(add(&l, "mount Z:", err) != 0);
    CHECK(strstr(err, "too many") != NULL);
    CHECK(l.count == OFS_MAX_MOUNTS);
    CHECK(ofs_mount_list_validate(&l, err, sizeof(err)) == 0);
}

/* ---------------------------------------------------------------- */
static void test_paths(void)
{
    char out[64];
    static const uint16_t w_root[] = { '\\', 0 };
    static const uint16_t w_file[] = { '\\', 'd', '\\', 'f', '.', 't', 0 };
    /* "\\caf\u00e9\\\U0001F600" */
    static const uint16_t w_uni[] = { '\\', 'c', 'a', 'f', 0x00E9, '\\',
                                      0xD83D, 0xDE00, 0 };
    static const uint16_t w_bad[] = { '\\', 0xD83D, 'x', 0 };
    uint16_t w16[32];

    g_group = "paths";
    CHECK(ofs_win_path_to_fs(w_root, "/", out, sizeof(out)) ==
          OFS_STATUS_SUCCESS);
    CHECK_STR(out, "/");
    CHECK(ofs_win_path_to_fs(w_file, "/", out, sizeof(out)) ==
          OFS_STATUS_SUCCESS);
    CHECK_STR(out, "/d/f.t");
    CHECK(ofs_win_path_to_fs(w_file, "/org-a", out, sizeof(out)) ==
          OFS_STATUS_SUCCESS);
    CHECK_STR(out, "/org-a/d/f.t");
    CHECK(ofs_win_path_to_fs(w_root, "/org-a/", out, sizeof(out)) ==
          OFS_STATUS_SUCCESS);
    CHECK_STR(out, "/org-a");
    CHECK(ofs_win_path_to_fs(w_uni, "/", out, sizeof(out)) ==
          OFS_STATUS_SUCCESS);
    CHECK_STR(out, "/caf\xc3\xa9/\xf0\x9f\x98\x80");
    CHECK(ofs_win_path_to_fs(w_bad, "/", out, sizeof(out)) ==
          OFS_STATUS_OBJECT_NAME_INVALID);

    CHECK(ofs_win_path_utf8_to_fs("\\\\a\\\\b\\", "/", out, sizeof(out))
          == OFS_STATUS_SUCCESS);
    CHECK_STR(out, "/a/b");
    CHECK(ofs_win_path_utf8_to_fs("", NULL, out, sizeof(out)) ==
          OFS_STATUS_SUCCESS);
    CHECK_STR(out, "/");
    CHECK(ofs_win_path_utf8_to_fs("\\Mixed\\CaSe", "/", out, sizeof(out))
          == OFS_STATUS_SUCCESS);
    CHECK_STR(out, "/Mixed/CaSe");   /* case preserved */
    CHECK(ofs_win_path_utf8_to_fs("\\a\\..\\etc", "/", out, sizeof(out))
          == OFS_STATUS_OBJECT_NAME_INVALID);
    CHECK(ofs_win_path_utf8_to_fs("\\..", "/org-a", out, sizeof(out))
          == OFS_STATUS_OBJECT_NAME_INVALID);
    CHECK(ofs_win_path_utf8_to_fs("\\a\\.\\b", "/", out, sizeof(out))
          == OFS_STATUS_OBJECT_NAME_INVALID);
    CHECK(ofs_win_path_utf8_to_fs("\\f.txt:stream", "/", out, sizeof(out))
          == OFS_STATUS_OBJECT_NAME_INVALID);
    CHECK(ofs_win_path_utf8_to_fs("\\...", "/", out, sizeof(out))
          == OFS_STATUS_SUCCESS);   /* "..." is a legal name */
    CHECK(ofs_win_path_utf8_to_fs("\\0123456789012345678901234567890"
          "1234567890123456789012345678901234", "/", out, sizeof(out))
          == OFS_STATUS_NAME_TOO_LONG);
    CHECK(ofs_win_path_utf8_to_fs(NULL, "/", out, sizeof(out)) ==
          OFS_STATUS_INVALID_PARAMETER);

    CHECK_STR(ofs_fs_basename("/a/b"), "b");
    CHECK_STR(ofs_fs_basename("/"), "");

    /* UTF-8 <-> UTF-16 round trip and rejection of overlong forms */
    CHECK(ofs_utf8_to_utf16("caf\xc3\xa9\xf0\x9f\x98\x80", w16, 32) == 6);
    CHECK(w16[3] == 0x00E9 && w16[4] == 0xD83D && w16[5] == 0xDE00);
    CHECK(ofs_utf16_to_utf8(w16, out, sizeof(out)) == 9);
    CHECK_STR(out, "caf\xc3\xa9\xf0\x9f\x98\x80");
    CHECK(ofs_utf8_to_utf16("\xc0\xaf", w16, 32) == -1);
    CHECK(ofs_utf8_to_utf16("\xed\xa0\x80", w16, 32) == -1);
    CHECK(ofs_utf8_to_utf16("abc", w16, 3) == -1);  /* no room for NUL */
}

static void test_errors(void)
{
    g_group = "errors";
    CHECK(ofs_pvfs_error_to_ntstatus(0) == OFS_STATUS_SUCCESS);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ENOENT) ==
          OFS_STATUS_OBJECT_NAME_NOT_FOUND);
    CHECK(ofs_pvfs_error_to_ntstatus(PVFS_ENOENT) ==
          OFS_STATUS_OBJECT_NAME_NOT_FOUND);   /* positive tolerated */
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_EPERM) == OFS_STATUS_ACCESS_DENIED);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_EACCES) ==
          OFS_STATUS_ACCESS_DENIED);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ESECURITY) ==
          OFS_STATUS_ACCESS_DENIED);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_EEXIST) ==
          OFS_STATUS_OBJECT_NAME_COLLISION);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ENOTEMPTY) ==
          OFS_STATUS_DIRECTORY_NOT_EMPTY);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ENOTDIR) ==
          OFS_STATUS_NOT_A_DIRECTORY);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_EISDIR) ==
          OFS_STATUS_FILE_IS_A_DIRECTORY);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_EENCBOUND) ==
          OFS_STATUS_NOT_SAME_DEVICE);
    CHECK(ofs_pvfs_error_to_ntstatus(PVFS_EENCBOUND) ==
          OFS_STATUS_NOT_SAME_DEVICE);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ENOSPC) == OFS_STATUS_DISK_FULL);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_EROFS) ==
          OFS_STATUS_MEDIA_WRITE_PROTECTED);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ENAMETOOLONG) ==
          OFS_STATUS_NAME_TOO_LONG);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ENOMEM) ==
          OFS_STATUS_INSUFFICIENT_RESOURCES);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_EINVAL) ==
          OFS_STATUS_INVALID_PARAMETER);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ETIMEDOUT) ==
          OFS_STATUS_IO_TIMEOUT);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ECONNREFUSED) ==
          OFS_STATUS_CONNECTION_REFUSED);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_EHOSTUNREACH) ==
          OFS_STATUS_HOST_UNREACHABLE);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ENOSYS) ==
          OFS_STATUS_NOT_IMPLEMENTED);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_EIO) == OFS_STATUS_DATA_ERROR);
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_ECANCEL) == OFS_STATUS_CANCELLED);
    CHECK(ofs_pvfs_error_to_ntstatus(-12345) == OFS_STATUS_UNSUCCESSFUL);
    /* every failure maps to an NTSTATUS error or warning, never success */
    CHECK(ofs_pvfs_error_to_ntstatus(-PVFS_EBUSY) < 0);
}

static void test_times(void)
{
    g_group = "filetime";
    CHECK(ofs_posix_to_filetime(0) == OFS_FILETIME_UNIX_EPOCH);
    CHECK(ofs_filetime_to_posix(OFS_FILETIME_UNIX_EPOCH) == 0);
    /* 2026-12-28T00:00:00Z = 1798416000 */
    CHECK(ofs_posix_to_filetime(1798416000LL) ==
          OFS_FILETIME_UNIX_EPOCH + 1798416000ULL * 10000000ULL);
    CHECK(ofs_filetime_to_posix(ofs_posix_to_filetime(1798416000LL)) ==
          1798416000LL);
    /* sub-second ticks truncate */
    CHECK(ofs_filetime_to_posix(OFS_FILETIME_UNIX_EPOCH + 9999999ULL) == 0);
    /* pre-1970 */
    CHECK(ofs_filetime_to_posix(ofs_posix_to_filetime(-86400)) == -86400);
    /* before 1601 clamps; 0 FILETIME means unset */
    CHECK(ofs_posix_to_filetime(-20000000000LL) == 0);
    CHECK(ofs_filetime_to_posix(0) == 0);
    /* far future does not overflow */
    CHECK(ofs_posix_to_filetime(INT64_MAX) > OFS_FILETIME_UNIX_EPOCH);
}

static void test_file_info(void)
{
    ofs_stat_t st;
    ofs_file_info_t fi;

    g_group = "file-info";
    memset(&st, 0, sizeof(st));
    st.size = 5000;
    st.atime = 100;
    st.mtime = 200;
    st.ctime = 300;
    st.handle = 0x1122334455667788ULL;
    ofs_fill_file_info(&fi, &st, "data.bin", 1);
    CHECK(fi.file_attributes == OFS_FILE_ATTRIBUTE_NORMAL);
    CHECK(fi.file_size == 5000);
    CHECK(fi.allocation_size == 8192);
    CHECK(fi.last_access_time == ofs_posix_to_filetime(100));
    CHECK(fi.last_write_time == ofs_posix_to_filetime(200));
    CHECK(fi.change_time == ofs_posix_to_filetime(300));
    CHECK(fi.creation_time == ofs_posix_to_filetime(300));
    CHECK(fi.index_number == 0x1122334455667788ULL);

    ofs_fill_file_info(&fi, &st, ".profile", 0);
    CHECK(fi.file_attributes ==
          (OFS_FILE_ATTRIBUTE_HIDDEN | OFS_FILE_ATTRIBUTE_READONLY));

    st.is_dir = 1;
    ofs_fill_file_info(&fi, &st, "..", 1);
    CHECK(fi.file_attributes == OFS_FILE_ATTRIBUTE_DIRECTORY);
    CHECK(fi.file_size == 0 && fi.allocation_size == 0);

    st.is_dir = 0;
    st.size = 4096;
    ofs_fill_file_info(&fi, &st, "x", 1);
    CHECK(fi.allocation_size == 4096);

#ifdef OFS_TEST_WINFSP
    {
        FSP_FSCTL_FILE_INFO f;

        ofs_fill_file_info(&fi, &st, ".x", 0);
        memset(&f, 0xAB, sizeof(f));
        ofs_to_fsp_file_info(&f, &fi);
        CHECK(f.FileAttributes == (FILE_ATTRIBUTE_HIDDEN |
                                   FILE_ATTRIBUTE_READONLY));
        CHECK(f.FileSize == 4096 && f.AllocationSize == 4096);
        CHECK(f.LastWriteTime == fi.last_write_time);
        CHECK(f.IndexNumber == st.handle);
        CHECK(f.ReparseTag == 0 && f.HardLinks == 0 && f.EaSize == 0);
        CHECK(sizeof(FSP_FSCTL_FILE_INFO) == 72);
    }
#endif
}

#ifdef OFS_TEST_WINFSP
static void test_sdk_constants(void)
{
    g_group = "sdk-constants";
    CHECK(OFS_STATUS_SUCCESS == STATUS_SUCCESS);
    CHECK(OFS_STATUS_END_OF_FILE == STATUS_END_OF_FILE);
    CHECK(OFS_STATUS_NO_MORE_FILES == STATUS_NO_MORE_FILES);
    CHECK(OFS_STATUS_UNSUCCESSFUL == STATUS_UNSUCCESSFUL);
    CHECK(OFS_STATUS_NOT_IMPLEMENTED == STATUS_NOT_IMPLEMENTED);
    CHECK(OFS_STATUS_INVALID_HANDLE == STATUS_INVALID_HANDLE);
    CHECK(OFS_STATUS_INVALID_PARAMETER == STATUS_INVALID_PARAMETER);
    CHECK(OFS_STATUS_NO_SUCH_DEVICE == STATUS_NO_SUCH_DEVICE);
    CHECK(OFS_STATUS_INVALID_DEVICE_REQUEST == STATUS_INVALID_DEVICE_REQUEST);
    CHECK(OFS_STATUS_NO_MEMORY == STATUS_NO_MEMORY);
    CHECK(OFS_STATUS_ACCESS_DENIED == STATUS_ACCESS_DENIED);
    CHECK(OFS_STATUS_BUFFER_TOO_SMALL == STATUS_BUFFER_TOO_SMALL);
    CHECK(OFS_STATUS_OBJECT_NAME_INVALID == STATUS_OBJECT_NAME_INVALID);
    CHECK(OFS_STATUS_OBJECT_NAME_NOT_FOUND == STATUS_OBJECT_NAME_NOT_FOUND);
    CHECK(OFS_STATUS_OBJECT_NAME_COLLISION == STATUS_OBJECT_NAME_COLLISION);
    CHECK(OFS_STATUS_OBJECT_PATH_NOT_FOUND == STATUS_OBJECT_PATH_NOT_FOUND);
    CHECK(OFS_STATUS_SHARING_VIOLATION == STATUS_SHARING_VIOLATION);
    CHECK(OFS_STATUS_DISK_FULL == STATUS_DISK_FULL);
    CHECK(OFS_STATUS_INSUFFICIENT_RESOURCES == STATUS_INSUFFICIENT_RESOURCES);
    CHECK(OFS_STATUS_MEDIA_WRITE_PROTECTED == STATUS_MEDIA_WRITE_PROTECTED);
    CHECK(OFS_STATUS_DEVICE_BUSY == STATUS_DEVICE_BUSY);
    CHECK(OFS_STATUS_IO_TIMEOUT == STATUS_IO_TIMEOUT);
    CHECK(OFS_STATUS_FILE_IS_A_DIRECTORY == STATUS_FILE_IS_A_DIRECTORY);
    CHECK(OFS_STATUS_NOT_SUPPORTED == STATUS_NOT_SUPPORTED);
    CHECK(OFS_STATUS_NAME_TOO_LONG == STATUS_NAME_TOO_LONG);
    CHECK(OFS_STATUS_DIRECTORY_NOT_EMPTY == STATUS_DIRECTORY_NOT_EMPTY);
    CHECK(OFS_STATUS_NOT_A_DIRECTORY == STATUS_NOT_A_DIRECTORY);
    CHECK(OFS_STATUS_TOO_MANY_LINKS == STATUS_TOO_MANY_LINKS);
    CHECK(OFS_STATUS_NOT_SAME_DEVICE == STATUS_NOT_SAME_DEVICE);
    CHECK(OFS_STATUS_FILE_TOO_LARGE == STATUS_FILE_TOO_LARGE);
    CHECK(OFS_STATUS_CONNECTION_REFUSED == STATUS_CONNECTION_REFUSED);
    CHECK(OFS_STATUS_HOST_UNREACHABLE == STATUS_HOST_UNREACHABLE);
    CHECK(OFS_STATUS_CANCELLED == STATUS_CANCELLED);
    CHECK(OFS_STATUS_DATA_ERROR == STATUS_DATA_ERROR);
    CHECK(OFS_FILE_ATTRIBUTE_READONLY == FILE_ATTRIBUTE_READONLY);
    CHECK(OFS_FILE_ATTRIBUTE_HIDDEN == FILE_ATTRIBUTE_HIDDEN);
    CHECK(OFS_FILE_ATTRIBUTE_DIRECTORY == FILE_ATTRIBUTE_DIRECTORY);
    CHECK(OFS_FILE_ATTRIBUTE_ARCHIVE == FILE_ATTRIBUTE_ARCHIVE);
    CHECK(OFS_FILE_ATTRIBUTE_NORMAL == FILE_ATTRIBUTE_NORMAL);
    /* FILETIME epoch against the Win32 conversion */
    {
        SYSTEMTIME s;
        FILETIME ft;
        ULARGE_INTEGER u;

        memset(&s, 0, sizeof(s));
        s.wYear = 1970; s.wMonth = 1; s.wDay = 1;
        CHECK(SystemTimeToFileTime(&s, &ft));
        u.LowPart = ft.dwLowDateTime;
        u.HighPart = ft.dwHighDateTime;
        CHECK(u.QuadPart == OFS_FILETIME_UNIX_EPOCH);
    }
}
#endif

/* ---------------------------------------------------------------- */
static int g_stop_calls;
static int g_stop_order[OFS_MAX_MOUNTS];

static void stop_cb(orangefs_mount_t *m, void *arg)
{
    int *tag = (int *) arg;

    if (*tag == 42)
        g_stop_order[g_stop_calls++] = m->index;
}

static void test_mount_table(void)
{
    ofs_mount_list_t l;
    ofs_mount_table_t t;
    char err[256];
    int tag = 42;
    uint32_t s1, s2;

    g_group = "mount-table";
    ofs_mount_list_init(&l);
    CHECK(add(&l, "mount O:", err) == 0);
    CHECK(add(&l, "mount P: fs=scratch root=/org-a", err) == 0);
    CHECK(add(&l, "mount C:\\mnt\\b fs=scratch root=/org-b", err) == 0);

    CHECK(ofs_mount_table_init(&t, &l) == 0);
    CHECK(t.count == 3);
    CHECK(ofs_mount_table_count_state(&t, OFS_MOUNT_STATE_CONFIGURED) == 3);
    CHECK(ofs_mount_table_find_point(&t, "p:\\") == &t.mounts[1]);
    CHECK(ofs_mount_table_find_point(&t, "c:/mnt/B") == &t.mounts[2]);
    CHECK(ofs_mount_table_find_point(&t, "Q:") == NULL);
    /* fs_id lookup only for resolved mounts */
    CHECK(ofs_mount_table_find_fs_id(&t, 7) == NULL);

    ofs_mount_table_set_resolved(&t.mounts[0], 5, 1000);
    ofs_mount_table_set_resolved(&t.mounts[1], 7, 2000);
    ofs_mount_table_set_resolved(&t.mounts[2], 7, 3000);
    CHECK(t.mounts[1].root_handle == 2000);
    CHECK(ofs_mount_table_find_fs_id(&t, 5) == &t.mounts[0]);
    CHECK(ofs_mount_table_find_fs_id(&t, 7) == &t.mounts[1]);
    CHECK(ofs_mount_table_find_fs_id(&t, 9) == NULL);

    /* serials are stable and distinct per mount */
    s1 = ofs_mount_volume_serial(&t.mounts[1].cfg, 7);
    s2 = ofs_mount_volume_serial(&t.mounts[2].cfg, 7);
    CHECK(s1 == t.mounts[1].volume_serial);
    CHECK(s1 != s2);
    CHECK(ofs_mount_volume_serial(&t.mounts[1].cfg, 7) == s1);

    t.mounts[0].state = OFS_MOUNT_STATE_RUNNING;
    t.mounts[2].state = OFS_MOUNT_STATE_RUNNING;
    t.mounts[1].state = OFS_MOUNT_STATE_FAILED;
    CHECK(ofs_mount_table_count_state(&t, OFS_MOUNT_STATE_RUNNING) == 2);

    g_stop_calls = 0;
    ofs_mount_table_teardown(&t, stop_cb, &tag);
    CHECK(g_stop_calls == 2);
    CHECK(g_stop_order[0] == 2 && g_stop_order[1] == 0);  /* reverse */
    CHECK(t.count == 0);
    CHECK(ofs_mount_table_find_point(&t, "O:") == NULL);
    /* teardown is idempotent */
    ofs_mount_table_teardown(&t, stop_cb, &tag);
    CHECK(g_stop_calls == 2);

    /* bad input */
    CHECK(ofs_mount_table_init(NULL, &l) != 0);
    l.count = OFS_MAX_MOUNTS + 1;
    CHECK(ofs_mount_table_init(&t, &l) != 0);
}


static void test_mount_hot_reload(void)
{
    ofs_mount_list_t cur, des, snap;
    ofs_mount_diff_t diff;
    ofs_mount_table_t t;
    orangefs_mount_t *m_o, *m_p, *m_q, *m_r;
    char err[256];
    int tag = 42;

    g_group = "mount-hot-reload";

    ofs_mount_list_init(&cur);
    CHECK(add(&cur, "mount O: tcp://srv:3334/fs1 root=/a label=Alpha", err) == 0);
    CHECK(add(&cur, "mount P: tcp://srv:3334/fs1 root=/b label=Beta", err) == 0);
    CHECK(add(&cur, "mount R: tcp://srv:3334/fs1 root=/r1 label=Gamma", err) == 0);

    ofs_mount_list_init(&des);
    CHECK(add(&des, "mount o: tcp://srv:3334/fs1 root=/a label=Alpha", err) == 0);
    CHECK(add(&des, "mount R: tcp://srv:3334/fs1 root=/r2 label=Gamma", err) == 0);
    CHECK(add(&des, "mount Q: tcp://srv:3334/fs2 root=/q label=Delta", err) == 0);

    CHECK(ofs_mount_config_equal(&cur.mounts[0], &des.mounts[0]) == 1);
    CHECK(ofs_mount_config_equal(&cur.mounts[2], &des.mounts[1]) == 0);

    CHECK(ofs_mount_diff_compute(&cur, &des, &diff) == 0);
    CHECK(diff.added.count == 1);
    CHECK(strcmp(diff.added.mounts[0].mount_point, "Q:") == 0);
    CHECK(diff.removed.count == 1);
    CHECK(strcmp(diff.removed.mounts[0].mount_point, "P:") == 0);
    CHECK(diff.modified_old.count == 1);
    CHECK(diff.modified_new.count == 1);
    CHECK(strcmp(diff.modified_old.mounts[0].root, "/r1") == 0);
    CHECK(strcmp(diff.modified_new.mounts[0].root, "/r2") == 0);

    CHECK(ofs_mount_table_init(&t, &cur) == 0);
    ofs_mount_table_set_resolved(&t.mounts[0], 1, 100);
    t.mounts[0].state = OFS_MOUNT_STATE_RUNNING;
    ofs_mount_table_set_resolved(&t.mounts[1], 1, 200);
    t.mounts[1].state = OFS_MOUNT_STATE_RUNNING;
    ofs_mount_table_set_resolved(&t.mounts[2], 1, 300);
    t.mounts[2].state = OFS_MOUNT_STATE_RUNNING;
    m_o = ofs_mount_table_find_point(&t, "O:");
    m_p = ofs_mount_table_find_point(&t, "P:");
    CHECK(m_o == &t.mounts[0] && m_p == &t.mounts[1]);

    g_stop_calls = 0;
    CHECK(ofs_mount_table_remove_point(&t, "P:", stop_cb, &tag) == 0);
    CHECK(g_stop_calls == 1 && g_stop_order[0] == 1);
    CHECK(ofs_mount_table_find_point(&t, "P:") == NULL);
    CHECK(ofs_mount_table_find_point(&t, "O:") == m_o);
    CHECK(m_o->state == OFS_MOUNT_STATE_RUNNING);

    m_q = NULL;
    CHECK(ofs_mount_table_add(&t, &diff.added.mounts[0], &m_q) == 0);
    CHECK(m_q == &t.mounts[1]);
    ofs_mount_table_set_resolved(m_q, 2, 400);
    m_q->state = OFS_MOUNT_STATE_RUNNING;

    CHECK(ofs_mount_table_remove_point(&t, "R:", stop_cb, &tag) == 0);
    m_r = NULL;
    CHECK(ofs_mount_table_add(&t, &diff.modified_new.mounts[0], &m_r) == 0);
    CHECK(m_r == &t.mounts[2]);
    ofs_mount_table_set_resolved(m_r, 1, 500);
    m_r->state = OFS_MOUNT_STATE_RUNNING;

    ofs_mount_table_snapshot_active(&t, &snap);
    CHECK(snap.count == 3);
    CHECK(ofs_mount_diff_compute(&snap, &des, &diff) == 0);
    CHECK(diff.added.count == 0 && diff.removed.count == 0 &&
          diff.modified_old.count == 0 && diff.modified_new.count == 0);
    CHECK(ofs_mount_table_find_point(&t, "O:") == m_o);

    CHECK(ofs_mount_table_add(&t, &des.mounts[0], NULL) != 0);
    CHECK(ofs_mount_table_remove_point(&t, "Z:", stop_cb, &tag) != 0);

    ofs_mount_table_teardown(&t, stop_cb, &tag);
}

int main(void)
{
    test_config_legacy();
    test_config_multi();
    test_config_reject();
    test_config_max();
    test_paths();
    test_errors();
    test_times();
    test_file_info();
#ifdef OFS_TEST_WINFSP
    test_sdk_constants();
#endif
    test_mount_table();
    test_mount_hot_reload();

    printf("test-winfsp-unit: %d passed, %d failed\n", g_pass, g_fail);
    return g_fail == 0 ? 0 : 1;
}
