/*
 * (C) 2026 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/*
 * Runtime mount table for the multi-filesystem Windows client.
 *
 * One orangefs_mount_t per configured mount carries everything a
 * WinFsp callback needs (its fs_id, root handle, mount point, volume
 * label and per-mount security settings). The WinFsp FSP_FILE_SYSTEM
 * UserContext points at the mount, so callbacks never consult global
 * single-mount state.
 *
 * The table is built once at startup and is read-only while the
 * dispatchers run; teardown happens after every dispatcher stopped,
 * so no lock is needed for lookups.
 */

#ifndef __MOUNT_TABLE_H
#define __MOUNT_TABLE_H

#include <stdint.h>

#include "mount-config.h"

typedef enum {
    OFS_MOUNT_STATE_CONFIGURED = 0,
    OFS_MOUNT_STATE_RESOLVED,    /* fs_id and root handle known */
    OFS_MOUNT_STATE_RUNNING,     /* WinFsp dispatcher started */
    OFS_MOUNT_STATE_FAILED,
    OFS_MOUNT_STATE_STOPPED
} ofs_mount_state_t;

typedef struct orangefs_mount {
    int index;
    ofs_mount_config_t cfg;          /* immutable copy of the config */
    int32_t fs_id;                   /* PVFS_fs_id */
    uint64_t root_handle;            /* PVFS_handle of cfg.root */
    ofs_mount_state_t state;
    int last_error;                  /* PVFS error or NTSTATUS */
    uint32_t volume_serial;
    void *file_system;               /* FSP_FILE_SYSTEM * */
    void *backend;                   /* backend private data */
} orangefs_mount_t;

typedef struct {
    int count;
    orangefs_mount_t mounts[OFS_MAX_MOUNTS];
} ofs_mount_table_t;

/* Build the table from a validated config list. Returns 0 or -1. */
int ofs_mount_table_init(ofs_mount_table_t *table,
                         const ofs_mount_list_t *list);

/* Record the resolved file system for a mount. */
void ofs_mount_table_set_resolved(orangefs_mount_t *mount, int32_t fs_id,
                                  uint64_t root_handle);

orangefs_mount_t *ofs_mount_table_find_point(ofs_mount_table_t *table,
                                             const char *mount_point);

/* First mount whose fs_id matches (several mounts may share a file
   system with different roots). */
orangefs_mount_t *ofs_mount_table_find_fs_id(ofs_mount_table_t *table,
                                             int32_t fs_id);

int ofs_mount_table_count_state(const ofs_mount_table_t *table,
                                ofs_mount_state_t state);

/* Stop callback is invoked once per mount that is RUNNING or RESOLVED,
   in reverse start order; then every entry is cleared. */
typedef void (*ofs_mount_stop_fn)(orangefs_mount_t *mount, void *arg);

void ofs_mount_table_teardown(ofs_mount_table_t *table,
                              ofs_mount_stop_fn stop, void *arg);

/* Stable per-mount volume serial number derived from the mount point
   and file system (FNV-1a). */
uint32_t ofs_mount_volume_serial(const ofs_mount_config_t *cfg,
                                 int32_t fs_id);


/* Add a single mount to an existing table without moving other entries
   (reusing a STOPPED/FAILED slot if available, so existing orangefs_mount_t*
   UserContext pointers remain stable). Returns 0 or -1. */
int ofs_mount_table_add(ofs_mount_table_t *table,
                        const ofs_mount_config_t *cfg,
                        orangefs_mount_t **out_mount);

/* Stop and remove a single mount by mount point without disturbing other
   entries. Returns 0 if found and stopped, or -1 if not found. */
int ofs_mount_table_remove_point(ofs_mount_table_t *table,
                                 const char *mount_point,
                                 ofs_mount_stop_fn stop, void *arg);

/* Snapshot all currently active (RUNNING or RESOLVED) mounts into out. */
void ofs_mount_table_snapshot_active(const ofs_mount_table_t *table,
                                     ofs_mount_list_t *out);

#endif
