/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Server-side OFSENC1 directory-encryption boundary helpers.
 * These routines compare policy and header metadata only.  They never
 * see keys or plaintext.
 */
#ifndef PINT_ENC_BOUNDARY_H
#define PINT_ENC_BOUNDARY_H

#include <stddef.h>
#include <stdint.h>

#include "pvfs2-types.h"

#define OFS_ENC_POLICY_XATTR   "user.ofs.enc.policy"
#define OFS_ENC_HDR_XATTR      "user.ofs.enc.hdr"
#define OFS_ENC_BIND_XATTR     "user.ofs.enc.bind"
#define OFS_ENC_BIND_UNLINKED  "!unlinked"
/* Included in a server-to-server stamp capability and covered by its
 * signature.  Client getattr never issues this handle. */
#define OFS_ENC_STAMP_HANDLE   (~(PVFS_handle)0)
#define OFS_ENC_POLICY_NONE    "OFSENCPOL1;v=1;alg=NONE"
#define OFS_ENC_POLICY_MAX     160
#define OFS_ENC_HDR_MAX        512
#define OFS_ENC_KEK_ID_MAX     64
#define OFS_ENC_BIND_MAX       80

#define PVFS_HINT_ENC_AWARE_NAME "pvfs.hint.enc_aware"

/* effective policy of a directory or stamped object */
enum PINT_enc_eff
{
    PINT_ENC_EFF_NONE = 0,     /* plaintext boundary */
    PINT_ENC_EFF_KEK = 1,      /* encrypted under kek_id */
    PINT_ENC_EFF_BAD = 2       /* malformed policy or header */
};

typedef struct PINT_enc_eff_policy_s
{
    enum PINT_enc_eff kind;
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    char encoded[OFS_ENC_POLICY_MAX + 1]; /* canonical policy or opt-out */
} PINT_enc_eff_policy;

int PINT_enc_boundary_enabled(void);

/* 1 if the request carries pvfs.hint.enc_aware */
int PINT_enc_request_aware(PVFS_hint hints);

/* parse a directory policy xattr; missing is reported by the caller */
int PINT_enc_parse_policy_value(const char *buf, size_t len,
                                PINT_enc_eff_policy *out);

/* extract kek= from an OFSENC1 header; 0 ok, -1 malformed */
int PINT_enc_header_kek(const char *buf, size_t len,
                        char kek[OFS_ENC_KEK_ID_MAX + 1]);

int PINT_enc_policy_same(const PINT_enc_eff_policy *a,
                         const PINT_enc_eff_policy *b);

/* userspace POSIX mapping: cross-boundary -> EXDEV */
int PVFS_enc_boundary_to_errno(PVFS_error err);

/* kernel downcall mapping: existing errno code the fixed table knows */
PVFS_error PVFS_enc_boundary_kernel_status(PVFS_error err);

void PVFS_sys_enc_set_aware(int aware);
int PVFS_sys_enc_get_aware(void);

#endif
