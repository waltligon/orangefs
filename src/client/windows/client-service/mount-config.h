/*
 * (C) 2026 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/*
 * Multi-filesystem mount configuration for the Windows client.
 *
 * Parses the "mount" keyword of orangefs.cfg into a bounded list of
 * mount specifications. A single legacy line ("mount O:") still works;
 * repeating the keyword adds more mounts:
 *
 *   mount O:
 *   mount P: tcp://meta1.example.org:3334/orangefs label=Projects
 *   mount C:\mnt\ofs-org-a fs=scratch root=/org-a security-mode=key
 *         key-file=C:\OrangeFS\org-a.pem signing-alg=ed25519
 *
 * This module is plain C with no Windows or PVFS dependencies so that
 * it can be unit tested on any platform.
 */

#ifndef __MOUNT_CONFIG_H
#define __MOUNT_CONFIG_H

#include <stddef.h>

#define OFS_MAX_MOUNTS            16
#define OFS_MOUNT_PATH_MAX        260
#define OFS_MOUNT_LABEL_MAX       32
#define OFS_MOUNT_FS_NAME_MAX     128
#define OFS_MOUNT_SERVER_MAX      256
#define OFS_MOUNT_ALG_MAX         32

/* how the file system of a mount is selected */
typedef enum {
    OFS_FS_SPEC_DEFAULT = 0,   /* first entry of the pvfs2tab file */
    OFS_FS_SPEC_TAB_NAME,      /* pvfs2tab entry by file system name */
    OFS_FS_SPEC_URI            /* proto://host:port/fs-name */
} ofs_fs_spec_kind_t;

/* per-mount security mode override (values match SECURITY_MODE_*) */
#define OFS_MOUNT_SECURITY_INHERIT  (-1)
#define OFS_MOUNT_SECURITY_DEFAULT  0
#define OFS_MOUNT_SECURITY_KEY      1
#define OFS_MOUNT_SECURITY_CERT     2

typedef struct {
    /* normalized mount point: "O:" or "C:\mnt\ofs-org-a" */
    char mount_point[OFS_MOUNT_PATH_MAX];
    int is_drive;                        /* 1 = drive letter mount */
    ofs_fs_spec_kind_t fs_kind;
    char fs_name[OFS_MOUNT_FS_NAME_MAX]; /* TAB_NAME or URI fs name */
    char server[OFS_MOUNT_SERVER_MAX];   /* URI: "tcp://host:port" */
    char root[OFS_MOUNT_PATH_MAX];       /* subtree exported, "/" default */
    char volume_label[OFS_MOUNT_LABEL_MAX];
    int security_mode;                   /* OFS_MOUNT_SECURITY_* */
    char key_file[OFS_MOUNT_PATH_MAX];   /* optional override */
    char signing_alg[OFS_MOUNT_ALG_MAX]; /* optional override */
    int read_only;
} ofs_mount_config_t;

typedef struct {
    int count;
    ofs_mount_config_t mounts[OFS_MAX_MOUNTS];
} ofs_mount_list_t;

void ofs_mount_list_init(ofs_mount_list_t *list);

/* Normalize a mount point. Accepts "o", "O:", "o:\" for drives and an
   absolute directory path "X:\dir[\sub]" (forward slashes accepted).
   Returns 0 and sets *is_drive, or -1 if invalid. */
int ofs_mount_normalize_point(const char *in, char *out, size_t out_len,
                              int *is_drive);

/* Parse "proto://host:port/fs-name". Returns 0 on success. */
int ofs_mount_parse_uri(const char *uri, char *server, size_t server_len,
                        char *fs_name, size_t fs_name_len);

/* Add a mount from the arguments of one "mount" line (args[0] is the
   mount point). args may be NULL-terminated (nargs < 0) or counted.
   Returns 0 on success, -1 with a message in err on failure. */
int ofs_mount_add_args(ofs_mount_list_t *list, char **args, int nargs,
                       char *err, size_t err_len);

/* Convenience for tests and tools: parse one line such as
   "mount P: fs=scratch label=Scratch". */
int ofs_mount_add_line(ofs_mount_list_t *list, const char *line,
                       char *err, size_t err_len);

/* Cross-mount validation run after the whole file is read: rejects
   directory mounts nested in another mount or placed on a drive letter
   that is itself mounted. */
int ofs_mount_list_validate(const ofs_mount_list_t *list,
                            char *err, size_t err_len);

/* Case-insensitive lookup by mount point (any accepted spelling). */
const ofs_mount_config_t *ofs_mount_list_find(const ofs_mount_list_t *list,
                                              const char *mount_point);


/* Compare two normalized mount configurations for equality (mount_point
   is compared case-insensitively; all other fields are exact). */
int ofs_mount_config_equal(const ofs_mount_config_t *a,
                           const ofs_mount_config_t *b);

/* Result of comparing a running mount list against a desired config list. */
typedef struct {
    ofs_mount_list_t added;
    ofs_mount_list_t removed;
    ofs_mount_list_t modified_old;
    ofs_mount_list_t modified_new;
} ofs_mount_diff_t;

/* Compute added, removed, and modified mounts between current and desired.
   Unchanged mounts are omitted from all four lists. Returns 0 or -1. */
int ofs_mount_diff_compute(const ofs_mount_list_t *current,
                           const ofs_mount_list_t *desired,
                           ofs_mount_diff_t *diff);

#endif
