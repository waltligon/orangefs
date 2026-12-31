/*
 * (C) 2026 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/*
 * Runtime mount table (see mount-table.h).
 */

#include <ctype.h>
#include <string.h>

#include "mount-table.h"

static int ci_equal(const char *a, const char *b)
{
    while (*a && *b)
    {
        if (tolower((unsigned char) *a) != tolower((unsigned char) *b))
            return 0;
        a++;
        b++;
    }
    return *a == *b;
}

int ofs_mount_table_init(ofs_mount_table_t *table,
                         const ofs_mount_list_t *list)
{
    int i;

    if (table == NULL || list == NULL || list->count < 0 ||
        list->count > OFS_MAX_MOUNTS)
        return -1;

    memset(table, 0, sizeof(*table));
    for (i = 0; i < list->count; i++)
    {
        orangefs_mount_t *m = &table->mounts[i];

        m->index = i;
        m->cfg = list->mounts[i];
        m->state = OFS_MOUNT_STATE_CONFIGURED;
        m->fs_id = 0;
    }
    table->count = list->count;
    return 0;
}

void ofs_mount_table_set_resolved(orangefs_mount_t *mount, int32_t fs_id,
                                  uint64_t root_handle)
{
    if (mount == NULL)
        return;
    mount->fs_id = fs_id;
    mount->root_handle = root_handle;
    mount->volume_serial = ofs_mount_volume_serial(&mount->cfg, fs_id);
    mount->state = OFS_MOUNT_STATE_RESOLVED;
}

orangefs_mount_t *ofs_mount_table_find_point(ofs_mount_table_t *table,
                                             const char *mount_point)
{
    char norm[OFS_MOUNT_PATH_MAX];
    int is_drive, i;

    if (table == NULL || mount_point == NULL)
        return NULL;
    if (ofs_mount_normalize_point(mount_point, norm, sizeof(norm),
                                  &is_drive) != 0)
        return NULL;
    for (i = 0; i < table->count; i++)
    {
        if (table->mounts[i].state == OFS_MOUNT_STATE_STOPPED)
            continue;
        if (ci_equal(table->mounts[i].cfg.mount_point, norm))
            return &table->mounts[i];
    }
    return NULL;
}

orangefs_mount_t *ofs_mount_table_find_fs_id(ofs_mount_table_t *table,
                                             int32_t fs_id)
{
    int i;

    if (table == NULL)
        return NULL;
    for (i = 0; i < table->count; i++)
    {
        orangefs_mount_t *m = &table->mounts[i];

        if ((m->state == OFS_MOUNT_STATE_RESOLVED ||
             m->state == OFS_MOUNT_STATE_RUNNING) && m->fs_id == fs_id)
            return m;
    }
    return NULL;
}

int ofs_mount_table_count_state(const ofs_mount_table_t *table,
                                ofs_mount_state_t state)
{
    int i, n = 0;

    if (table == NULL)
        return 0;
    for (i = 0; i < table->count; i++)
    {
        if (table->mounts[i].state == state)
            n++;
    }
    return n;
}

void ofs_mount_table_teardown(ofs_mount_table_t *table,
                              ofs_mount_stop_fn stop, void *arg)
{
    int i;

    if (table == NULL)
        return;
    for (i = table->count - 1; i >= 0; i--)
    {
        orangefs_mount_t *m = &table->mounts[i];

        if (stop != NULL && (m->state == OFS_MOUNT_STATE_RUNNING ||
                             m->state == OFS_MOUNT_STATE_RESOLVED))
            stop(m, arg);
        m->state = OFS_MOUNT_STATE_STOPPED;
        m->file_system = NULL;
        m->backend = NULL;
    }
    table->count = 0;
}

uint32_t ofs_mount_volume_serial(const ofs_mount_config_t *cfg,
                                 int32_t fs_id)
{
    uint32_t h = 2166136261u;
    const unsigned char *p;
    int i;

    if (cfg != NULL)
    {
        for (p = (const unsigned char *) cfg->mount_point; *p; p++)
        {
            h ^= (uint32_t) tolower(*p);
            h *= 16777619u;
        }
        for (p = (const unsigned char *) cfg->root; *p; p++)
        {
            h ^= *p;
            h *= 16777619u;
        }
    }
    for (i = 0; i < 4; i++)
    {
        h ^= (uint32_t) ((fs_id >> (8 * i)) & 0xFF);
        h *= 16777619u;
    }
    return h;
}

int ofs_mount_table_add(ofs_mount_table_t *table,
                        const ofs_mount_config_t *cfg,
                        orangefs_mount_t **out_mount)
{
    int i, slot = -1;
    orangefs_mount_t *m;

    if (table == NULL || cfg == NULL)
        return -1;
    if (ofs_mount_table_find_point(table, cfg->mount_point) != NULL)
        return -1;

    for (i = 0; i < table->count; i++)
    {
        if (table->mounts[i].state == OFS_MOUNT_STATE_STOPPED ||
            table->mounts[i].state == OFS_MOUNT_STATE_FAILED)
        {
            slot = i;
            break;
        }
    }
    if (slot < 0)
    {
        if (table->count >= OFS_MAX_MOUNTS)
            return -1;
        slot = table->count++;
    }

    m = &table->mounts[slot];
    memset(m, 0, sizeof(*m));
    m->index = slot;
    m->cfg = *cfg;
    m->state = OFS_MOUNT_STATE_CONFIGURED;
    m->fs_id = 0;
    if (out_mount != NULL)
        *out_mount = m;
    return 0;
}

int ofs_mount_table_remove_point(ofs_mount_table_t *table,
                                 const char *mount_point,
                                 ofs_mount_stop_fn stop, void *arg)
{
    orangefs_mount_t *m;

    m = ofs_mount_table_find_point(table, mount_point);
    if (m == NULL)
        return -1;

    if (stop != NULL && (m->state == OFS_MOUNT_STATE_RUNNING ||
                         m->state == OFS_MOUNT_STATE_RESOLVED))
        stop(m, arg);

    m->state = OFS_MOUNT_STATE_STOPPED;
    m->file_system = NULL;
    m->backend = NULL;
    m->fs_id = 0;
    m->root_handle = 0;
    return 0;
}

void ofs_mount_table_snapshot_active(const ofs_mount_table_t *table,
                                     ofs_mount_list_t *out)
{
    int i;

    if (out == NULL)
        return;
    ofs_mount_list_init(out);
    if (table == NULL)
        return;

    for (i = 0; i < table->count; i++)
    {
        const orangefs_mount_t *m = &table->mounts[i];

        if ((m->state == OFS_MOUNT_STATE_RUNNING ||
             m->state == OFS_MOUNT_STATE_RESOLVED) &&
            out->count < OFS_MAX_MOUNTS)
        {
            out->mounts[out->count++] = m->cfg;
        }
    }
}
