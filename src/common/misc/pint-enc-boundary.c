/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>

#include "pvfs2-internal.h"
#include "pint-enc-boundary.h"
#include "pint-hint.h"
#ifdef __PVFS2_SERVER__
#include "server-config-mgr.h"
#include "server-config.h"
#endif

static int s_enc_aware;

int PINT_enc_boundary_enabled(void)
{
#ifdef __PVFS2_SERVER__
    struct server_configuration_s *cfg = PINT_server_config_mgr_get_config();
    return cfg && cfg->enc_boundary_enforce;
#else
    (void) 0;
    return 0;
#endif
}

int PINT_enc_request_aware(PVFS_hint hints)
{
    int len = 0;
    void *v;

    if (hints == NULL)
    {
        return 0;
    }
    (void) v;
    return PINT_hint_get_value_by_type(hints, PINT_HINT_ENC_AWARE, &len) != NULL;
}

static int kek_id_ok(const char *id)
{
    size_t n, i;

    if (id == NULL)
    {
        return 0;
    }
    n = strlen(id);
    if (n < 1 || n > OFS_ENC_KEK_ID_MAX)
    {
        return 0;
    }
    for (i = 0; i < n; i++)
    {
        unsigned char c = (unsigned char) id[i];
        if (!((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
              (c >= '0' && c <= '9') || c == '-' || c == '_' ||
              c == '.' || c == '/' || c == ':' || c == '@'))
        {
            return 0;
        }
    }
    return 1;
}

int PINT_enc_parse_policy_value(const char *buf, size_t len,
                                PINT_enc_eff_policy *out)
{
    char tmp[OFS_ENC_POLICY_MAX + 1];
    const char *kek;
    const char *cs;
    char *end = NULL;
    unsigned long csv;

    if (out == NULL)
    {
        return -1;
    }
    memset(out, 0, sizeof(*out));
    if (buf == NULL)
    {
        out->kind = PINT_ENC_EFF_BAD;
        return -1;
    }
    while (len > 0 && buf[len - 1] == '\0')
    {
        len--;
    }
    if (len == 0 || len > OFS_ENC_POLICY_MAX || memchr(buf, '\0', len))
    {
        out->kind = PINT_ENC_EFF_BAD;
        return -1;
    }
    memcpy(tmp, buf, len);
    tmp[len] = '\0';

    if (strcmp(tmp, OFS_ENC_POLICY_NONE) == 0)
    {
        out->kind = PINT_ENC_EFF_NONE;
        snprintf(out->encoded, sizeof(out->encoded), "%s", OFS_ENC_POLICY_NONE);
        return 0;
    }

    /* OFSENCPOL1;v=1;alg=A256GCM;cs=<n>;kek=<id>  canonical only */
    if (strncmp(tmp, "OFSENCPOL1;v=1;alg=A256GCM;cs=", 30) != 0)
    {
        out->kind = PINT_ENC_EFF_BAD;
        return -1;
    }
    cs = tmp + 30;
    csv = strtoul(cs, &end, 10);
    if (end == cs || strncmp(end, ";kek=", 5) != 0)
    {
        out->kind = PINT_ENC_EFF_BAD;
        return -1;
    }
    kek = end + 5;
    if (!kek_id_ok(kek) || csv < 4080 || csv > 16777200)
    {
        out->kind = PINT_ENC_EFF_BAD;
        return -1;
    }
    /* reject non-canonical decimals such as leading zeros */
    {
        char canon[OFS_ENC_POLICY_MAX + 1];
        int n = snprintf(canon, sizeof(canon),
                         "OFSENCPOL1;v=1;alg=A256GCM;cs=%lu;kek=%s",
                         csv, kek);
        if (n < 0 || (size_t) n != len || strcmp(canon, tmp) != 0)
        {
            out->kind = PINT_ENC_EFF_BAD;
            return -1;
        }
        snprintf(out->encoded, sizeof(out->encoded), "%s", canon);
    }
    out->kind = PINT_ENC_EFF_KEK;
    snprintf(out->kek_id, sizeof(out->kek_id), "%s", kek);
    return 0;
}

int PINT_enc_header_kek(const char *buf, size_t len,
                        char kek[OFS_ENC_KEK_ID_MAX + 1])
{
    char tmp[OFS_ENC_HDR_MAX + 1];
    char *p, *e;

    if (buf == NULL || kek == NULL)
    {
        return -1;
    }
    while (len > 0 && buf[len - 1] == '\0')
    {
        len--;
    }
    if (len < 8 || len > OFS_ENC_HDR_MAX || memchr(buf, '\0', len))
    {
        return -1;
    }
    memcpy(tmp, buf, len);
    tmp[len] = '\0';
    if (strncmp(tmp, "OFSENC1;", 8) != 0)
    {
        return -1;
    }
    p = strstr(tmp, ";kek=");
    if (p == NULL)
    {
        return -1;
    }
    p += 5;
    e = strchr(p, ';');
    if (e)
    {
        *e = '\0';
    }
    if (!kek_id_ok(p))
    {
        return -1;
    }
    snprintf(kek, OFS_ENC_KEK_ID_MAX + 1, "%s", p);
    return 0;
}

int PINT_enc_policy_same(const PINT_enc_eff_policy *a,
                         const PINT_enc_eff_policy *b)
{
    if (a == NULL || b == NULL)
    {
        return 0;
    }
    if (a->kind == PINT_ENC_EFF_BAD || b->kind == PINT_ENC_EFF_BAD)
    {
        return 0;
    }
    if (a->kind == PINT_ENC_EFF_NONE && b->kind == PINT_ENC_EFF_NONE)
    {
        return 1;
    }
    if (a->kind == PINT_ENC_EFF_KEK && b->kind == PINT_ENC_EFF_KEK &&
        strcmp(a->kek_id, b->kek_id) == 0)
    {
        return 1;
    }
    return 0;
}

int PVFS_enc_boundary_to_errno(PVFS_error err)
{
    PVFS_error a = err < 0 ? -err : err;
    if (a == PVFS_EENCBOUND)
    {
        return EXDEV;
    }
    return 0;
}

PVFS_error PVFS_enc_boundary_kernel_status(PVFS_error err)
{
    PVFS_error a = err < 0 ? -err : err;
    if (a == PVFS_EENCBOUND)
    {
        /* Upstream orangefs PINT_errno_mapping has no EXDEV slot
         * (indices 1..60).  PVFS_EPERM is in that table and fails the
         * operation without looking like success. */
        return err < 0 ? -PVFS_EPERM : PVFS_EPERM;
    }
    return err;
}

void PVFS_sys_enc_set_aware(int aware)
{
    s_enc_aware = aware ? 1 : 0;
}

int PVFS_sys_enc_get_aware(void)
{
    return s_enc_aware;
}
