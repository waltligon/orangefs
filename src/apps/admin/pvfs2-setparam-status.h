/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Shared helper for the admin tools that change server parameters: runs
 * PVFS_mgmt_setparam_all with per-server error details so a server that
 * denies (or fails) the request is reported and makes the tool exit
 * non-zero, instead of the tool printing success.
 */
#ifndef PVFS2_SETPARAM_STATUS_H
#define PVFS2_SETPARAM_STATUS_H

#include <stdio.h>
#include "pvfs2.h"
#include "pvfs2-mgmt.h"

/* returns 0 if every server accepted the request, else a negative PVFS
 * error (the first per-server error when one is known) */
static int setparam_all_checked(PVFS_fs_id fs_id,
                                const PVFS_credential *cred,
                                enum PVFS_server_param param,
                                struct PVFS_mgmt_setparam_value *value,
                                const char *what)
{
    PVFS_error_details *details = NULL;
    int count = 0, ret, i, first = 0, type = 0;
    char buf[64];

    if (PVFS_mgmt_count_servers(fs_id,
                                PVFS_MGMT_IO_SERVER | PVFS_MGMT_META_SERVER,
                                &count) == 0 && count > 0)
    {
        details = PVFS_error_details_new(count);
    }
    ret = PVFS_mgmt_setparam_all(fs_id, cred, param, value, details, NULL);
    if (ret != 0 && details != NULL)
    {
        for (i = 0; i < details->count_used; i++)
        {
            if (details->error[i].error == 0)
            {
                continue;
            }
            PVFS_strerror_r(details->error[i].error, buf, sizeof(buf));
            fprintf(stderr, "%s: server %s: %s\n", what,
                    PVFS_mgmt_map_addr(fs_id, details->error[i].addr, &type),
                    buf);
            if (first == 0)
            {
                first = details->error[i].error;
            }
        }
        if (first != 0)
        {
            ret = first;
        }
    }
    if (details != NULL)
    {
        PVFS_error_details_free(details);
    }
    return ret;
}

#endif /* PVFS2_SETPARAM_STATUS_H */
