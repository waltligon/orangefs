/*
 * (C) 2026 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/*
 * Multi-filesystem mount configuration parsing (see mount-config.h).
 */

#include <ctype.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "mount-config.h"

static void set_err(char *err, size_t err_len, const char *fmt, ...)
{
    va_list ap;

    if (err == NULL || err_len == 0)
        return;
    va_start(ap, fmt);
    vsnprintf(err, err_len, fmt, ap);
    va_end(ap);
    err[err_len - 1] = '\0';
}

static int copy_str(char *dst, size_t dst_len, const char *src)
{
    size_t n = strlen(src);

    if (n >= dst_len)
        return -1;
    memcpy(dst, src, n + 1);
    return 0;
}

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

/* true if 'prefix' is a path prefix of 'path' at a component boundary */
static int ci_path_prefix(const char *prefix, const char *path)
{
    size_t n = strlen(prefix);
    size_t i;

    if (strlen(path) <= n)
        return 0;
    for (i = 0; i < n; i++)
    {
        if (tolower((unsigned char) prefix[i]) !=
            tolower((unsigned char) path[i]))
            return 0;
    }
    return path[n] == '\\';
}

void ofs_mount_list_init(ofs_mount_list_t *list)
{
    if (list != NULL)
        memset(list, 0, sizeof(*list));
}

int ofs_mount_normalize_point(const char *in, char *out, size_t out_len,
                              int *is_drive)
{
    size_t len, i, o;
    const char *comp;
    char c;

    if (in == NULL || out == NULL || out_len < 3 || is_drive == NULL)
        return -1;

    len = strlen(in);
    if (len == 0 || !isalpha((unsigned char) in[0]))
        return -1;

    /* drive letter: "o", "o:", "o:\" */
    if (len == 1 || (len == 2 && in[1] == ':') ||
        (len == 3 && in[1] == ':' && (in[2] == '\\' || in[2] == '/')))
    {
        out[0] = (char) toupper((unsigned char) in[0]);
        out[1] = ':';
        out[2] = '\0';
        *is_drive = 1;
        return 0;
    }

    /* directory: "X:\dir..." */
    if (len < 4 || in[1] != ':' || (in[2] != '\\' && in[2] != '/'))
        return -1;
    if (len >= out_len)
        return -1;

    out[0] = (char) toupper((unsigned char) in[0]);
    out[1] = ':';
    o = 2;
    for (i = 2; i < len; i++)
    {
        c = in[i] == '/' ? '\\' : in[i];
        /* collapse repeated separators */
        if (c == '\\' && out[o - 1] == '\\')
            continue;
        /* characters Windows does not allow in a path component */
        if (c == ':' || c == '*' || c == '?' || c == '"' || c == '<' ||
            c == '>' || c == '|' || (unsigned char) c < 0x20)
            return -1;
        out[o++] = c;
    }
    /* strip trailing separator */
    while (o > 3 && out[o - 1] == '\\')
        o--;
    out[o] = '\0';
    if (o <= 3)
        return -1;   /* "X:\" alone is a drive, handled above */

    /* reject "." and ".." components */
    comp = out + 3;
    while (*comp)
    {
        const char *end = strchr(comp, '\\');
        size_t clen = end ? (size_t) (end - comp) : strlen(comp);

        if ((clen == 1 && comp[0] == '.') ||
            (clen == 2 && comp[0] == '.' && comp[1] == '.'))
            return -1;
        if (end == NULL)
            break;
        comp = end + 1;
    }

    *is_drive = 0;
    return 0;
}

int ofs_mount_parse_uri(const char *uri, char *server, size_t server_len,
                        char *fs_name, size_t fs_name_len)
{
    const char *p, *host, *colon, *slash, *q;
    size_t proto_len, server_part;
    long port;
    char *endp;

    if (uri == NULL || server == NULL || fs_name == NULL)
        return -1;

    p = strstr(uri, "://");
    if (p == NULL)
        return -1;
    proto_len = (size_t) (p - uri);
    if (!((proto_len == 3 && strncmp(uri, "tcp", 3) == 0) ||
          (proto_len == 2 && strncmp(uri, "ib", 2) == 0) ||
          (proto_len == 7 && strncmp(uri, "portals", 7) == 0)))
        return -1;

    host = p + 3;
    slash = strchr(host, '/');
    if (slash == NULL)
        return -1;
    colon = memchr(host, ':', (size_t) (slash - host));
    if (colon == NULL || colon == host)
        return -1;
    for (q = host; q < colon; q++)
    {
        if (!(isalnum((unsigned char) *q) || *q == '.' || *q == '-' ||
              *q == '_'))
            return -1;
    }
    if (colon + 1 == slash)
        return -1;
    port = strtol(colon + 1, &endp, 10);
    if (endp != slash || port < 1 || port > 65535)
        return -1;

    /* file system name */
    q = slash + 1;
    if (*q == '\0')
        return -1;
    for (p = q; *p; p++)
    {
        if (!(isalnum((unsigned char) *p) || *p == '.' || *p == '-' ||
              *p == '_'))
            return -1;
    }

    server_part = (size_t) (slash - uri);
    if (server_part >= server_len || strlen(q) >= fs_name_len)
        return -1;
    memcpy(server, uri, server_part);
    server[server_part] = '\0';
    memcpy(fs_name, q, strlen(q) + 1);

    return 0;
}

static int valid_fs_name(const char *s)
{
    if (*s == '\0')
        return 0;
    for (; *s; s++)
    {
        if (!(isalnum((unsigned char) *s) || *s == '.' || *s == '-' ||
              *s == '_'))
            return 0;
    }
    return 1;
}

static int valid_root(const char *s)
{
    const char *comp;

    if (s[0] != '/')
        return 0;
    if (strchr(s, '\\') != NULL)
        return 0;
    comp = s + 1;
    while (*comp)
    {
        const char *end = strchr(comp, '/');
        size_t clen = end ? (size_t) (end - comp) : strlen(comp);

        if (clen == 0 && end != NULL)
            return 0;   /* "//" */
        if ((clen == 1 && comp[0] == '.') ||
            (clen == 2 && comp[0] == '.' && comp[1] == '.'))
            return 0;
        if (end == NULL)
            break;
        comp = end + 1;
    }
    return 1;
}

static int parse_option(ofs_mount_config_t *m, const char *arg,
                        char *err, size_t err_len)
{
    const char *eq = strchr(arg, '=');
    char key[32];
    const char *val;
    size_t klen;

    if (eq == NULL)
    {
        set_err(err, err_len, "mount %s: unexpected argument '%s'",
                m->mount_point, arg);
        return -1;
    }
    klen = (size_t) (eq - arg);
    if (klen == 0 || klen >= sizeof(key))
    {
        set_err(err, err_len, "mount %s: bad option '%s'", m->mount_point,
                arg);
        return -1;
    }
    memcpy(key, arg, klen);
    key[klen] = '\0';
    val = eq + 1;

    if (ci_equal(key, "fs"))
    {
        if (m->fs_kind != OFS_FS_SPEC_DEFAULT)
        {
            set_err(err, err_len, "mount %s: file system given twice",
                    m->mount_point);
            return -1;
        }
        if (strstr(val, "://") != NULL)
        {
            if (ofs_mount_parse_uri(val, m->server, sizeof(m->server),
                                    m->fs_name, sizeof(m->fs_name)) != 0)
            {
                set_err(err, err_len, "mount %s: invalid file system URI "
                        "'%s'", m->mount_point, val);
                return -1;
            }
            m->fs_kind = OFS_FS_SPEC_URI;
        }
        else
        {
            if (!valid_fs_name(val) ||
                copy_str(m->fs_name, sizeof(m->fs_name), val) != 0)
            {
                set_err(err, err_len, "mount %s: invalid file system name "
                        "'%s'", m->mount_point, val);
                return -1;
            }
            m->fs_kind = OFS_FS_SPEC_TAB_NAME;
        }
    }
    else if (ci_equal(key, "label"))
    {
        if (*val == '\0' ||
            copy_str(m->volume_label, sizeof(m->volume_label), val) != 0)
        {
            set_err(err, err_len, "mount %s: volume label must be 1-%d "
                    "characters", m->mount_point, OFS_MOUNT_LABEL_MAX - 1);
            return -1;
        }
    }
    else if (ci_equal(key, "root"))
    {
        if (!valid_root(val) || copy_str(m->root, sizeof(m->root), val) != 0)
        {
            set_err(err, err_len, "mount %s: root must be an absolute "
                    "file system path without . or .. ('%s')",
                    m->mount_point, val);
            return -1;
        }
        /* drop trailing slash except for "/" */
        {
            size_t n = strlen(m->root);
            while (n > 1 && m->root[n - 1] == '/')
                m->root[--n] = '\0';
        }
    }
    else if (ci_equal(key, "security-mode"))
    {
        if (ci_equal(val, "default") || ci_equal(val, "none"))
            m->security_mode = OFS_MOUNT_SECURITY_DEFAULT;
        else if (ci_equal(val, "key"))
            m->security_mode = OFS_MOUNT_SECURITY_KEY;
        else if (ci_equal(val, "certificate") || ci_equal(val, "cert") ||
                 ci_equal(val, "pki"))
            m->security_mode = OFS_MOUNT_SECURITY_CERT;
        else
        {
            set_err(err, err_len, "mount %s: security-mode must be none, "
                    "default, key, certificate, cert or pki", m->mount_point);
            return -1;
        }
    }
    else if (ci_equal(key, "key-file"))
    {
        if (*val == '\0' ||
            copy_str(m->key_file, sizeof(m->key_file), val) != 0)
        {
            set_err(err, err_len, "mount %s: invalid key-file",
                    m->mount_point);
            return -1;
        }
    }
    else if (ci_equal(key, "signing-alg"))
    {
        if (*val == '\0' ||
            copy_str(m->signing_alg, sizeof(m->signing_alg), val) != 0)
        {
            set_err(err, err_len, "mount %s: invalid signing-alg",
                    m->mount_point);
            return -1;
        }
    }
    else if (ci_equal(key, "read-only"))
    {
        if (ci_equal(val, "yes") || ci_equal(val, "true") ||
            strcmp(val, "1") == 0)
            m->read_only = 1;
        else if (ci_equal(val, "no") || ci_equal(val, "false") ||
                 strcmp(val, "0") == 0)
            m->read_only = 0;
        else
        {
            set_err(err, err_len, "mount %s: read-only must be yes or no",
                    m->mount_point);
            return -1;
        }
    }
    else
    {
        set_err(err, err_len, "mount %s: unknown option '%s'",
                m->mount_point, key);
        return -1;
    }

    return 0;
}

int ofs_mount_add_args(ofs_mount_list_t *list, char **args, int nargs,
                       char *err, size_t err_len)
{
    ofs_mount_config_t m;
    int i;

    if (list == NULL || args == NULL)
    {
        set_err(err, err_len, "mount: no arguments");
        return -1;
    }
    if (nargs < 0)
    {
        for (nargs = 0; args[nargs] != NULL; nargs++)
            ;
    }
    if (nargs < 1 || args[0] == NULL)
    {
        set_err(err, err_len, "mount: missing mount point");
        return -1;
    }
    if (list->count >= OFS_MAX_MOUNTS)
    {
        set_err(err, err_len, "mount %s: too many mounts (maximum %d)",
                args[0], OFS_MAX_MOUNTS);
        return -1;
    }

    memset(&m, 0, sizeof(m));
    m.security_mode = OFS_MOUNT_SECURITY_INHERIT;
    strcpy(m.root, "/");

    if (ofs_mount_normalize_point(args[0], m.mount_point,
                                  sizeof(m.mount_point), &m.is_drive) != 0)
    {
        set_err(err, err_len, "mount: invalid mount point '%s' (use a drive "
                "letter like O: or an absolute directory like "
                "C:\\mnt\\ofs)", args[0]);
        return -1;
    }

    for (i = 1; i < nargs; i++)
    {
        const char *a = args[i];

        if (a == NULL)
            break;
        /* bare second argument: URI or pvfs2tab file system name */
        if (i == 1 && strchr(a, '=') == NULL)
        {
            char opt[OFS_MOUNT_SERVER_MAX + OFS_MOUNT_FS_NAME_MAX + 8];

            if (strlen(a) + 4 >= sizeof(opt))
            {
                set_err(err, err_len, "mount %s: file system too long",
                        m.mount_point);
                return -1;
            }
            snprintf(opt, sizeof(opt), "fs=%s", a);
            if (parse_option(&m, opt, err, err_len) != 0)
                return -1;
            continue;
        }
        if (parse_option(&m, a, err, err_len) != 0)
            return -1;
    }

    if (m.key_file[0] && m.security_mode != OFS_MOUNT_SECURITY_KEY &&
        m.security_mode != OFS_MOUNT_SECURITY_INHERIT)
    {
        set_err(err, err_len, "mount %s: key-file requires "
                "security-mode=key", m.mount_point);
        return -1;
    }

    /* duplicate mount point */
    for (i = 0; i < list->count; i++)
    {
        if (ci_equal(list->mounts[i].mount_point, m.mount_point))
        {
            set_err(err, err_len, "mount %s: duplicate mount point",
                    m.mount_point);
            return -1;
        }
    }

    if (m.volume_label[0] == '\0')
    {
        const char *def = m.fs_name[0] ? m.fs_name : "OrangeFS";
        strncpy(m.volume_label, def, sizeof(m.volume_label) - 1);
    }

    list->mounts[list->count++] = m;
    return 0;
}

int ofs_mount_add_line(ofs_mount_list_t *list, const char *line,
                       char *err, size_t err_len)
{
    char buf[1024];
    char *args[16];
    int n = 0;
    char *p;

    if (line == NULL || strlen(line) >= sizeof(buf))
    {
        set_err(err, err_len, "mount: line too long");
        return -1;
    }
    strcpy(buf, line);
    p = buf;
    while (*p && n < (int) (sizeof(args) / sizeof(args[0])) - 1)
    {
        while (*p == ' ' || *p == '\t')
            p++;
        if (*p == '\0' || *p == '#')
            break;
        if (*p == '"')
        {
            args[n++] = ++p;
            while (*p && *p != '"')
                p++;
        }
        else
        {
            args[n++] = p;
            while (*p && *p != ' ' && *p != '\t')
                p++;
        }
        if (*p)
            *p++ = '\0';
    }
    args[n] = NULL;

    if (n == 0 || !ci_equal(args[0], "mount"))
    {
        set_err(err, err_len, "expected a mount line");
        return -1;
    }

    return ofs_mount_add_args(list, args + 1, n - 1, err, err_len);
}

int ofs_mount_list_validate(const ofs_mount_list_t *list,
                            char *err, size_t err_len)
{
    int i, j;

    if (list == NULL)
        return -1;
    if (list->count > OFS_MAX_MOUNTS)
    {
        set_err(err, err_len, "too many mounts");
        return -1;
    }

    for (i = 0; i < list->count; i++)
    {
        const ofs_mount_config_t *a = &list->mounts[i];

        for (j = 0; j < list->count; j++)
        {
            const ofs_mount_config_t *b = &list->mounts[j];

            if (i == j)
                continue;
            if (i < j && ci_equal(a->mount_point, b->mount_point))
            {
                set_err(err, err_len, "mount %s: duplicate mount point",
                        a->mount_point);
                return -1;
            }
            /* directory mount on a mounted drive letter */
            if (!a->is_drive && b->is_drive &&
                tolower((unsigned char) a->mount_point[0]) ==
                tolower((unsigned char) b->mount_point[0]))
            {
                set_err(err, err_len, "mount %s: directory is on drive %s, "
                        "which is itself an OrangeFS mount", a->mount_point,
                        b->mount_point);
                return -1;
            }
            /* nested directory mounts */
            if (!a->is_drive && !b->is_drive &&
                ci_path_prefix(b->mount_point, a->mount_point))
            {
                set_err(err, err_len, "mount %s: nested inside mount %s",
                        a->mount_point, b->mount_point);
                return -1;
            }
        }
    }

    return 0;
}

const ofs_mount_config_t *ofs_mount_list_find(const ofs_mount_list_t *list,
                                              const char *mount_point)
{
    char norm[OFS_MOUNT_PATH_MAX];
    int is_drive, i;

    if (list == NULL || mount_point == NULL)
        return NULL;
    if (ofs_mount_normalize_point(mount_point, norm, sizeof(norm),
                                  &is_drive) != 0)
        return NULL;
    for (i = 0; i < list->count; i++)
    {
        if (ci_equal(list->mounts[i].mount_point, norm))
            return &list->mounts[i];
    }
    return NULL;
}

int ofs_mount_config_equal(const ofs_mount_config_t *a,
                           const ofs_mount_config_t *b)
{
    if (a == NULL || b == NULL)
        return 0;
    if (!ci_equal(a->mount_point, b->mount_point))
        return 0;
    if (a->is_drive != b->is_drive ||
        a->fs_kind != b->fs_kind ||
        a->security_mode != b->security_mode ||
        a->read_only != b->read_only)
        return 0;
    if (strcmp(a->fs_name, b->fs_name) != 0 ||
        strcmp(a->server, b->server) != 0 ||
        strcmp(a->root, b->root) != 0 ||
        strcmp(a->volume_label, b->volume_label) != 0 ||
        strcmp(a->key_file, b->key_file) != 0 ||
        strcmp(a->signing_alg, b->signing_alg) != 0)
        return 0;
    return 1;
}

int ofs_mount_diff_compute(const ofs_mount_list_t *current,
                           const ofs_mount_list_t *desired,
                           ofs_mount_diff_t *diff)
{
    int i;

    if (current == NULL || desired == NULL || diff == NULL)
        return -1;
    if (current->count < 0 || current->count > OFS_MAX_MOUNTS ||
        desired->count < 0 || desired->count > OFS_MAX_MOUNTS)
        return -1;

    ofs_mount_list_init(&diff->added);
    ofs_mount_list_init(&diff->removed);
    ofs_mount_list_init(&diff->modified_old);
    ofs_mount_list_init(&diff->modified_new);

    for (i = 0; i < current->count; i++)
    {
        const ofs_mount_config_t *cur = &current->mounts[i];
        const ofs_mount_config_t *des =
            ofs_mount_list_find(desired, cur->mount_point);

        if (des == NULL)
        {
            diff->removed.mounts[diff->removed.count++] = *cur;
        }
        else if (!ofs_mount_config_equal(cur, des))
        {
            diff->modified_old.mounts[diff->modified_old.count++] = *cur;
            diff->modified_new.mounts[diff->modified_new.count++] = *des;
        }
    }

    for (i = 0; i < desired->count; i++)
    {
        const ofs_mount_config_t *des = &desired->mounts[i];

        if (ofs_mount_list_find(current, des->mount_point) == NULL)
            diff->added.mounts[diff->added.count++] = *des;
    }

    return 0;
}
