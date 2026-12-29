/*
 * pvfs2-keydb: private local store for the OrangeFS key service.
 *
 * Opens one dedicated database through the existing dbpf-db layer and
 * serves it only on a Unix socket.  The peer uid must match --allow-uid
 * (the key service user).  This process is separate from pvfs2-server, so
 * a slow socket client cannot stall metadata request handling.
 *
 * Off unless started.  The database path must sit outside the trove
 * metadata and data directories so wipe/repair cannot remove it as a
 * side effect of deleting collections.db.
 *
 * Values are stored length-prefixed and padded to a fixed slot so the
 * LMDB dbpf_db_get path, which copies the caller-supplied length, never
 * reads past the record.
 */

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <unistd.h>

#include "dbpf-db.h"

#define SLOT 8192
#define MAX_KEY 512
#define KEYSLOT 128
#define MAX_CONNS 64

static dbpf_db *g_db;
static uid_t g_allow_uid = (uid_t)-1;
static volatile sig_atomic_t g_stop;
static int g_listen = -1;
static volatile int g_conns;

/* dbpf-db references these; keep the helper free of the server binary. */
void gossip_err(char *format, ...)
{
    va_list ap;
    va_start(ap, format);
    vfprintf(stderr, format, ap);
    va_end(ap);
}

int trove_errno_to_trove_error(int err)
{
    return err;
}

/* dbpf-db is compiled with OrangeFS malloc redirection. */
void *PINT_malloc(size_t n)
{
    return malloc(n);
}
void PINT_free(void *p)
{
    free(p);
}

/* lmdb backend reads cfg_fs only when cfg is non-NULL; we pass NULL. */
void *cfg_fs;

static void on_sig(int s)
{
    (void)s;
    g_stop = 1;
    if (g_listen >= 0)
    {
        close(g_listen);
        g_listen = -1;
    }
}

static int read_full(int fd, void *buf, size_t n)
{
    unsigned char *p = buf;
    size_t got = 0;
    while (got < n)
    {
        struct pollfd pfd = { fd, POLLIN, 0 };
        int pr = poll(&pfd, 1, 5000);
        if (pr <= 0)
        {
            return -1;
        }
        ssize_t r = read(fd, p + got, n - got);
        if (r <= 0)
        {
            return -1;
        }
        got += (size_t)r;
    }
    return 0;
}

static int write_full(int fd, const void *buf, size_t n)
{
    const unsigned char *p = buf;
    size_t put = 0;
    while (put < n)
    {
        struct pollfd pfd = { fd, POLLOUT, 0 };
        int pr = poll(&pfd, 1, 5000);
        if (pr <= 0)
        {
            return -1;
        }
        ssize_t r = write(fd, p + put, n - put);
        if (r <= 0)
        {
            return -1;
        }
        put += (size_t)r;
    }
    return 0;
}

static int reply(int fd, unsigned char status, const void *val, uint32_t n)
{
    unsigned char hdr[5];
    hdr[0] = status;
    hdr[1] = (unsigned char)n;
    hdr[2] = (unsigned char)(n >> 8);
    hdr[3] = (unsigned char)(n >> 16);
    hdr[4] = (unsigned char)(n >> 24);
    if (write_full(fd, hdr, 5) != 0)
    {
        return -1;
    }
    if (n && write_full(fd, val, n) != 0)
    {
        return -1;
    }
    return 0;
}

static int peer_ok(int fd)
{
#ifdef SO_PEERCRED
    struct ucred cred;
    socklen_t len = sizeof(cred);
    if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &len) != 0)
    {
        return 0;
    }
    return cred.uid == g_allow_uid;
#else
    (void)fd;
    return 0;
#endif
}

static int pack_key(const unsigned char *key, uint16_t klen, unsigned char *out)
{
    if (klen == 0 || klen > KEYSLOT - 1)
    {
        return -1;
    }
    memset(out, 0, KEYSLOT);
    out[0] = (unsigned char)klen;
    memcpy(out + 1, key, klen);
    return 0;
}

static int do_get(const unsigned char *key, uint16_t klen,
                  unsigned char *out, uint32_t *outlen)
{
    unsigned char slot[SLOT];
    unsigned char packed[KEYSLOT];
    struct dbpf_data k, v;
    int rc;

    if (pack_key(key, klen, packed) != 0)
    {
        return 3;
    }
    k.data = packed;
    k.len = KEYSLOT;
    v.data = slot;
    v.len = SLOT;
    rc = dbpf_db_get(g_db, &k, &v);
    if (rc != 0)
    {
        return 1; /* not found or error: treat missing as not found */
    }
    if (v.len != SLOT)
    {
        return 3;
    }
    uint32_t n = (uint32_t)slot[0] | ((uint32_t)slot[1] << 8) |
                 ((uint32_t)slot[2] << 16) | ((uint32_t)slot[3] << 24);
    if (n > SLOT - 4)
    {
        return 3;
    }
    memcpy(out, slot + 4, n);
    *outlen = n;
    return 0;
}

static int do_putonce(const unsigned char *key, uint16_t klen,
                      const unsigned char *val, uint32_t vlen)
{
    unsigned char slot[SLOT];
    unsigned char existing[SLOT];
    unsigned char packed[KEYSLOT];
    uint32_t elen = 0;
    struct dbpf_data k, v;
    int rc;

    if (vlen > SLOT - 4 || pack_key(key, klen, packed) != 0)
    {
        return 3;
    }
    rc = do_get(key, klen, existing, &elen);
    if (rc == 0)
    {
        if (elen == vlen && memcmp(existing, val, vlen) == 0)
        {
            return 0;
        }
        return 2;
    }
    memset(slot, 0, sizeof(slot));
    slot[0] = (unsigned char)vlen;
    slot[1] = (unsigned char)(vlen >> 8);
    slot[2] = (unsigned char)(vlen >> 16);
    slot[3] = (unsigned char)(vlen >> 24);
    memcpy(slot + 4, val, vlen);
    k.data = packed;
    k.len = KEYSLOT;
    v.data = slot;
    v.len = SLOT;
    rc = dbpf_db_putonce(g_db, &k, &v);
    if (rc != 0)
    {
        /* lost a race: re-read */
        if (do_get(key, klen, existing, &elen) == 0 &&
            elen == vlen && memcmp(existing, val, vlen) == 0)
        {
            return 0;
        }
        return 2;
    }
    /* LMDB dbpf opens with MDB_MAPASYNC; sync so the write is durable. */
    if (dbpf_db_sync(g_db) != 0)
    {
        return 3;
    }
    return 0;
}

#define LIST_PAGE 64

static int do_list(int fd, const unsigned char *prefix, uint16_t plen,
                   const unsigned char *cursor_key, uint32_t cursor_len)
{
    struct dbpf_cursor *cur = NULL;
    unsigned char keybuf[MAX_KEY];
    unsigned char slot[SLOT];
    unsigned char *acc = NULL;
    size_t acc_len = 0, acc_cap = 0;
    int rc, op = DBPF_DB_CURSOR_FIRST;
    int emitted = 0;

    rc = dbpf_db_cursor(g_db, &cur, 1);
    if (rc != 0)
    {
        return reply(fd, 3, NULL, 0);
    }
    for (;;)
    {
        struct dbpf_data k, v;
        memset(keybuf, 0, sizeof(keybuf));
        k.data = keybuf;
        k.len = KEYSLOT;
        v.data = slot;
        v.len = SLOT;
        rc = dbpf_db_cursor_get(cur, &k, &v, op, KEYSLOT);
        op = DBPF_DB_CURSOR_NEXT;
        if (rc != 0)
        {
            break;
        }
        if (k.len != KEYSLOT || keybuf[0] == 0 || keybuf[0] > KEYSLOT - 1)
        {
            continue;
        }
        {
            uint16_t rawlen = keybuf[0];
            if (rawlen < plen || memcmp(keybuf + 1, prefix, plen) != 0)
            {
                continue;
            }
            /* Exclusive cursor: skip keys less than or equal to the last key
               of the previous page. */
            if (cursor_len > 0)
            {
                uint16_t n = rawlen < cursor_len ? rawlen : (uint16_t)cursor_len;
                int cmp = memcmp(keybuf + 1, cursor_key, n);
                if (cmp < 0 || (cmp == 0 && rawlen <= cursor_len))
                {
                    continue;
                }
            }
            /* reuse keybuf[0..] as the raw key for the reply below */
            memmove(keybuf, keybuf + 1, rawlen);
            k.len = rawlen;
        }
        if (v.len != SLOT)
        {
            continue;
        }
        uint32_t n = (uint32_t)slot[0] | ((uint32_t)slot[1] << 8) |
                     ((uint32_t)slot[2] << 16) | ((uint32_t)slot[3] << 24);
        if (n > SLOT - 4)
        {
            continue;
        }
        size_t need = acc_len + 2 + k.len + 4 + n;
        if (need > acc_cap)
        {
            size_t nc = acc_cap ? acc_cap * 2 : 4096;
            while (nc < need)
            {
                nc *= 2;
            }
            unsigned char *nb = realloc(acc, nc);
            if (!nb)
            {
                free(acc);
                dbpf_db_cursor_close(cur);
                return reply(fd, 3, NULL, 0);
            }
            acc = nb;
            acc_cap = nc;
        }
        acc[acc_len++] = (unsigned char)k.len;
        acc[acc_len++] = (unsigned char)(k.len >> 8);
        memcpy(acc + acc_len, keybuf, k.len);
        acc_len += k.len;
        acc[acc_len++] = (unsigned char)n;
        acc[acc_len++] = (unsigned char)(n >> 8);
        acc[acc_len++] = (unsigned char)(n >> 16);
        acc[acc_len++] = (unsigned char)(n >> 24);
        memcpy(acc + acc_len, slot + 4, n);
        acc_len += n;
        emitted++;
        if (emitted >= LIST_PAGE)
        {
            break;
        }
    }
    dbpf_db_cursor_close(cur);
    rc = reply(fd, 0, acc, (uint32_t)acc_len);
    free(acc);
    return rc;
}

static void *conn_thread(void *arg)
{
    int fd = (int)(intptr_t)arg;
    if (!peer_ok(fd))
    {
        reply(fd, 3, NULL, 0);
        close(fd);
        return NULL;
    }
    for (;;)
    {
        unsigned char op;
        unsigned char kh[2];
        unsigned char key[MAX_KEY];
        unsigned char vh[4];
        unsigned char *val = NULL;
        uint16_t klen;
        uint32_t vlen;
        unsigned char out[SLOT];
        uint32_t outlen = 0;
        int rc;

        if (read_full(fd, &op, 1) != 0)
        {
            break;
        }
        if (read_full(fd, kh, 2) != 0)
        {
            break;
        }
        klen = (uint16_t)kh[0] | ((uint16_t)kh[1] << 8);
        if (klen == 0 || klen > MAX_KEY || read_full(fd, key, klen) != 0)
        {
            break;
        }
        if (read_full(fd, vh, 4) != 0)
        {
            break;
        }
        vlen = (uint32_t)vh[0] | ((uint32_t)vh[1] << 8) |
               ((uint32_t)vh[2] << 16) | ((uint32_t)vh[3] << 24);
        if (vlen > SLOT)
        {
            break;
        }
        if (vlen)
        {
            val = malloc(vlen);
            if (!val || read_full(fd, val, vlen) != 0)
            {
                free(val);
                break;
            }
        }
        if (op == 1)
        {
            rc = do_get(key, klen, out, &outlen);
            reply(fd, (unsigned char)rc, rc == 0 ? out : NULL, rc == 0 ? outlen : 0);
        }
        else if (op == 2)
        {
            rc = do_putonce(key, klen, val, vlen);
            reply(fd, (unsigned char)rc, NULL, 0);
        }
        else if (op == 3)
        {
            do_list(fd, key, klen, val, vlen);
        }
        else if (op == 4)
        {
            /* overwrite, used by the Raft log */
            unsigned char packed[KEYSLOT];
            unsigned char slot[SLOT];
            struct dbpf_data k, v;
            if (vlen > SLOT - 4 || pack_key(key, klen, packed) != 0)
            {
                reply(fd, 3, NULL, 0);
            }
            else
            {
                memset(slot, 0, sizeof(slot));
                slot[0] = (unsigned char)vlen;
                slot[1] = (unsigned char)(vlen >> 8);
                slot[2] = (unsigned char)(vlen >> 16);
                slot[3] = (unsigned char)(vlen >> 24);
                memcpy(slot + 4, val, vlen);
                k.data = packed;
                k.len = KEYSLOT;
                v.data = slot;
                v.len = SLOT;
                rc = dbpf_db_put(g_db, &k, &v);
                if (rc == 0)
                {
                    rc = dbpf_db_sync(g_db);
                }
                reply(fd, rc == 0 ? 0 : 3, NULL, 0);
            }
        }
        else if (op == 5)
        {
            unsigned char packed[KEYSLOT];
            struct dbpf_data k;
            if (pack_key(key, klen, packed) != 0)
            {
                reply(fd, 3, NULL, 0);
            }
            else
            {
                k.data = packed;
                k.len = KEYSLOT;
                rc = dbpf_db_del(g_db, &k);
                reply(fd, (rc == 0 || rc == 1) ? 0 : 0, NULL, 0);
            }
        }
        else
        {
            reply(fd, 3, NULL, 0);
        }
        free(val);
    }
    close(fd);
    g_conns--;
    return NULL;
}

static void usage(void)
{
    fprintf(stderr,
            "usage: pvfs2-keydb --db PATH --socket PATH --allow-uid UID [--create]\n");
}

int main(int argc, char **argv)
{
    const char *dbpath = NULL, *sockpath = NULL;
    int create = 0, i, created_flag_unused = 0;
    struct sockaddr_un addr;
    struct stat st;

    (void)created_flag_unused;
    for (i = 1; i < argc; i++)
    {
        if (!strcmp(argv[i], "--db") && i + 1 < argc)
        {
            dbpath = argv[++i];
        }
        else if (!strcmp(argv[i], "--socket") && i + 1 < argc)
        {
            sockpath = argv[++i];
        }
        else if (!strcmp(argv[i], "--allow-uid") && i + 1 < argc)
        {
            g_allow_uid = (uid_t)strtoul(argv[++i], NULL, 10);
        }
        else if (!strcmp(argv[i], "--create"))
        {
            create = 1;
        }
        else
        {
            usage();
            return 2;
        }
    }
    if (!dbpath || !sockpath || g_allow_uid == (uid_t)-1)
    {
        usage();
        return 2;
    }

    if (stat(dbpath, &st) != 0)
    {
        if (!create)
        {
            fprintf(stderr, "pvfs2-keydb: database %s does not exist\n", dbpath);
            return 1;
        }
    }
    else
    {
        create = 0; /* already present: open, do not recreate */
    }

    if (dbpf_db_open((char *)dbpath, 0, &g_db, create, NULL) != 0)
    {
        fprintf(stderr, "pvfs2-keydb: dbpf_db_open failed\n");
        return 1;
    }

    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);
    signal(SIGPIPE, SIG_IGN);

    unlink(sockpath);
    g_listen = socket(AF_UNIX, SOCK_STREAM, 0);
    if (g_listen < 0)
    {
        perror("socket");
        return 1;
    }
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    if (strlen(sockpath) >= sizeof(addr.sun_path))
    {
        fprintf(stderr, "pvfs2-keydb: socket path too long\n");
        return 1;
    }
    strcpy(addr.sun_path, sockpath);
    if (bind(g_listen, (struct sockaddr *)&addr, sizeof(addr)) != 0 ||
        listen(g_listen, 64) != 0)
    {
        perror("bind/listen");
        return 1;
    }
    /* directory permissions are the operator's job; socket is 0660 */
    chmod(sockpath, 0660);

    fprintf(stderr, "pvfs2-keydb: serving %s on %s for uid %u\n",
            dbpath, sockpath, (unsigned)g_allow_uid);

    while (!g_stop)
    {
        int cfd = accept(g_listen, NULL, NULL);
        pthread_t th;
        if (cfd < 0)
        {
            if (g_stop)
            {
                break;
            }
            continue;
        }
        if (!peer_ok(cfd))
        {
            close(cfd);
            continue;
        }
        if (g_conns >= MAX_CONNS)
        {
            close(cfd);
            continue;
        }
        g_conns++;
        if (pthread_create(&th, NULL, conn_thread, (void *)(intptr_t)cfd) != 0)
        {
            g_conns--;
            close(cfd);
            continue;
        }
        pthread_detach(th);
    }
    dbpf_db_close(g_db);
    unlink(sockpath);
    return 0;
}
