/*
 * (C) 2026 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/*
 * Copy the neutral ofs_file_info_t into WinFsp's FSP_FSCTL_FILE_INFO.
 * Include <winfsp/winfsp.h> before this header.
 */

#ifndef __WINFSP_FILEINFO_H
#define __WINFSP_FILEINFO_H

#include "winfsp-util.h"

static __inline void ofs_to_fsp_file_info(FSP_FSCTL_FILE_INFO *out,
                                          const ofs_file_info_t *in)
{
    memset(out, 0, sizeof(*out));
    out->FileAttributes = in->file_attributes;
    out->ReparseTag = 0;
    out->AllocationSize = in->allocation_size;
    out->FileSize = in->file_size;
    out->CreationTime = in->creation_time;
    out->LastAccessTime = in->last_access_time;
    out->LastWriteTime = in->last_write_time;
    out->ChangeTime = in->change_time;
    out->IndexNumber = in->index_number;
    out->HardLinks = 0;
    out->EaSize = 0;
}

#endif
