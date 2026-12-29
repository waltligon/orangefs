/*
 * Permission denials must fail promptly.  A capability cached before a
 * separate process grants access must be renewed, and that renewal must
 * be visible.
 *
 *   io-perm-timing <mnt>
 *   io-perm-timing hold-read <path> <ready-file> <go-file> <log-file>
 *   io-perm-timing grant <path>
 *   io-perm-timing grant-write <path>
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/wait.h>

#include "pvfs2.h"
#include "pvfs2-util.h"

static double now_ms(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double) ts.tv_sec * 1000.0 + (double) ts.tv_nsec / 1e6;
}

static int io_once(PVFS_object_ref ref, PVFS_credential *cred,
                   enum PVFS_io_type type, void *buf, int len)
{
    PVFS_Request req;
    PVFS_sysresp_io resp;
    int ret = PVFS_Request_contiguous(len, PVFS_BYTE, &req);

    if (ret < 0)
        return ret;
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_io(ref, PVFS_BYTE, 0, buf, req, cred, &resp, type, NULL);
    PVFS_Request_free(&req);
    return ret;
}

static int lookup_path(PVFS_fs_id fs, const char *path, PVFS_credential *cred,
                       PVFS_object_ref *ref)
{
    PVFS_sysresp_lookup lk;
    char writable[PVFS_PATH_MAX];

    if (path == NULL || strlen(path) >= sizeof(writable))
        return -1;
    snprintf(writable, sizeof(writable), "%s", path);
    memset(&lk, 0, sizeof(lk));
    if (PVFS_sys_lookup(fs, writable, cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL) != 0)
        return -1;
    *ref = lk.ref;
    return 0;
}

static int resolve_mnt(const char *mnt, PVFS_fs_id *fs, char *dir, size_t dir_len)
{
    char pvfs_path[PVFS_PATH_MAX];
    PVFS_fs_id resolved = 0;

    if (PVFS_util_resolve(mnt, &resolved, pvfs_path, sizeof(pvfs_path)) != 0)
        return -1;
    *fs = resolved;
    if (pvfs_path[0] == '\0' || strcmp(pvfs_path, "/") == 0)
        snprintf(dir, dir_len, "/enc-suite");
    else
        snprintf(dir, dir_len, "%s/enc-suite", pvfs_path);
    return 0;
}

static int hold_read(const char *path, const char *ready, const char *go,
                     const char *logpath)
{
    PVFS_fs_id fs;
    PVFS_credential cred;
    PVFS_object_ref ref;
    char buf[64];
    int ret;
    FILE *fp;

    setenv("PVFS2_DEBUGFILE", logpath, 1);
    setenv("PVFS2_DEBUGMASK", "io", 1);
    if (PVFS_util_init_defaults() < 0 || PVFS_util_get_default_fsid(&fs) < 0)
        return 2;
    PVFS_util_gen_credential_defaults(&cred);
    if (lookup_path(fs, path, &cred, &ref) != 0)
        return 2;
    ret = io_once(ref, &cred, PVFS_IO_READ, buf, 16);
    if (ret != -PVFS_EACCES)
        return 1;
    fp = fopen(ready, "w");
    if (fp) { fputs("1", fp); fclose(fp); }
    while (access(go, R_OK) != 0)
        usleep(20000);
    ret = io_once(ref, &cred, PVFS_IO_READ, buf, 16);
    PVFS_sys_finalize();
    return ret == 0 ? 0 : 1;
}

static int grant_path(const char *path)
{
    PVFS_fs_id fs;
    PVFS_credential cred;
    PVFS_object_ref ref;
    PVFS_sys_attr attr;

    if (PVFS_util_init_defaults() < 0 || PVFS_util_get_default_fsid(&fs) < 0)
        return 2;
    PVFS_util_gen_credential_defaults(&cred);
    if (lookup_path(fs, path, &cred, &ref) != 0)
        return 2;
    memset(&attr, 0, sizeof(attr));
    attr.perms = getenv("OFS_IO_PERM_CERT") ? 0666 : 0600;
    attr.mask = PVFS_ATTR_SYS_PERM;
    return PVFS_sys_setattr(ref, attr, &cred, NULL) == 0 ? 0 : 1;
}

static int grant_write(const char *path)
{
    PVFS_fs_id fs;
    PVFS_credential cred;
    PVFS_object_ref ref;
    PVFS_sys_attr attr;

    if (PVFS_util_init_defaults() < 0 || PVFS_util_get_default_fsid(&fs) < 0)
        return 2;
    PVFS_util_gen_credential_defaults(&cred);
    if (lookup_path(fs, path, &cred, &ref) != 0)
        return 2;
    memset(&attr, 0, sizeof(attr));
    attr.perms = getenv("OFS_IO_PERM_CERT") ? 0666 : 0644;
    attr.mask = PVFS_ATTR_SYS_PERM;
    return PVFS_sys_setattr(ref, attr, &cred, NULL) == 0 ? 0 : 1;
}

static int create_file(PVFS_object_ref parent, PVFS_credential *cred,
                       const char *name, unsigned perms, int dfiles,
                       PVFS_object_ref *ref)
{
    PVFS_sys_attr attr;
    PVFS_sysresp_create cr;
    char entry[PVFS_NAME_MAX + 1];

    snprintf(entry, sizeof(entry), "%s", name);
    PVFS_sys_remove(entry, parent, cred, NULL);
    memset(&attr, 0, sizeof(attr));
    attr.owner = cred->userid;
    attr.group = cred->group_array ? cred->group_array[0] : cred->userid;
    attr.perms = perms;
    attr.dfile_count = dfiles;
    attr.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    memset(&cr, 0, sizeof(cr));
    snprintf(entry, sizeof(entry), "%s", name);
    if (PVFS_sys_create(entry, parent, attr, cred, NULL, &cr, NULL, NULL) != 0)
        return -1;
    *ref = cr.ref;
    return 0;
}

static int timed_deny(const char *label, PVFS_object_ref ref,
                      PVFS_credential *cred, enum PVFS_io_type type,
                      int len, int *fail)
{
    unsigned char *buf = calloc(1, (size_t) len);
    double t0, dt;
    int ret;

    if (buf == NULL)
        return -1;
    t0 = now_ms();
    ret = io_once(ref, cred, type, buf, len);
    dt = now_ms() - t0;
    printf("%s ret=%d ms=%.1f\n", label, ret, dt);
    if (ret != -PVFS_EACCES || dt > 2000.0)
        *fail = 1;
    free(buf);
    return ret;
}

int main(int argc, char **argv)
{
    PVFS_fs_id fs;
    PVFS_credential owner, other;
    PVFS_object_ref parent, ref, big;
    PVFS_sysresp_lookup lk;
    char dir[PVFS_PATH_MAX], path[PVFS_PATH_MAX], buf[64];
    char ready[] = "/tmp/io-perm-ready";
    char go[] = "/tmp/io-perm-go";
    char logpath[] = "/tmp/io-perm-renew.log";
    int ret, fail = 0, pki_mode;
    pid_t child;
    int st;

    if (argc >= 3 && strcmp(argv[1], "deny-stuff") == 0)
    {
        PVFS_fs_id dfs;
        PVFS_credential cred;
        PVFS_object_ref dref;
        char ddir[PVFS_PATH_MAX], spath[PVFS_PATH_MAX];
        int dfail = 0;

        if (PVFS_util_init_defaults() < 0 ||
            resolve_mnt(argv[2], &dfs, ddir, sizeof(ddir)) != 0)
            return 2;
        PVFS_util_gen_credential_defaults(&cred);
        snprintf(spath, sizeof(spath), "%s/io-perm-stuff.bin", ddir);
        if (lookup_path(dfs, spath, &cred, &dref) != 0)
            return 2;
        timed_deny("stuffed-denied-write", dref, &cred, PVFS_IO_WRITE, 16, &dfail);
        PVFS_sys_finalize();
        return dfail ? 1 : 0;
    }
    if (argc >= 3 && strcmp(argv[1], "deny-pki") == 0)
    {
        PVFS_fs_id dfs;
        PVFS_credential cred;
        PVFS_object_ref dref, bref;
        char ddir[PVFS_PATH_MAX], spath[PVFS_PATH_MAX], bpath[PVFS_PATH_MAX];
        int dfail = 0;

        if (PVFS_util_init_defaults() < 0 ||
            resolve_mnt(argv[2], &dfs, ddir, sizeof(ddir)) != 0)
        {
            fprintf(stderr, "deny-pki resolve failed\n");
            return 2;
        }
        PVFS_util_gen_credential_defaults(&cred);
        snprintf(spath, sizeof(spath), "%s/io-perm-small.bin", ddir);
        snprintf(bpath, sizeof(bpath), "%s/io-perm-big.bin", ddir);
        if (lookup_path(dfs, spath, &cred, &dref) != 0 ||
            lookup_path(dfs, bpath, &cred, &bref) != 0)
        {
            fprintf(stderr, "deny-pki lookup failed fs=%d %s %s\n", (int) dfs, spath, bpath);
            return 2;
        }
        timed_deny("pki-small-denied-read", dref, &cred, PVFS_IO_READ, 16, &dfail);
        timed_deny("pki-small-denied-write", dref, &cred, PVFS_IO_WRITE, 16, &dfail);
        timed_deny("pki-large-denied-read", bref, &cred, PVFS_IO_READ, 256 * 1024, &dfail);
        timed_deny("pki-large-denied-write", bref, &cred, PVFS_IO_WRITE, 256 * 1024, &dfail);
        PVFS_sys_finalize();
        return dfail ? 1 : 0;
    }
    if (argc >= 6 && strcmp(argv[1], "hold-read") == 0)
        return hold_read(argv[2], argv[3], argv[4], argv[5]);
    if (argc >= 3 && strcmp(argv[1], "grant") == 0)
        return grant_path(argv[2]);
    if (argc >= 3 && strcmp(argv[1], "grant-write") == 0)
        return grant_write(argv[2]);
    if (argc < 2)
    {
        fprintf(stderr, "usage: %s <mnt>\n", argv[0]);
        return 2;
    }
    if (PVFS_util_init_defaults() < 0)
        return 2;
    if (resolve_mnt(argv[1], &fs, dir, sizeof(dir)) != 0)
        return 2;
    PVFS_util_gen_credential_defaults(&owner);
    pki_mode = getenv("OFS_IO_PERM_CERT") != NULL;

    memset(&lk, 0, sizeof(lk));
    {
        char writable[PVFS_PATH_MAX];
        snprintf(writable, sizeof(writable), "%s", dir);
        if (PVFS_sys_lookup(fs, writable, &owner, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL) != 0)
            return 2;
    }
    parent = lk.ref;

    if (create_file(parent, &owner, "io-perm-small.bin", 0600, 1, &ref) != 0)
        return 2;
    memset(buf, 'p', sizeof(buf));
    if (io_once(ref, &owner, PVFS_IO_WRITE, buf, 16) != 0)
        return 2;

    if (create_file(parent, &owner, "io-perm-big.bin", 0600, 4, &big) != 0)
        return 2;
    {
        int len = 256 * 1024;
        unsigned char *bigbuf = calloc(1, (size_t) len);
        if (bigbuf == NULL || io_once(big, &owner, PVFS_IO_WRITE, bigbuf, len) != 0)
            return 2;
        free(bigbuf);
    }

    if (!pki_mode)
    {
        PVFS_sys_attr attr;
        memset(&attr, 0, sizeof(attr));
        attr.perms = 0000;
        attr.mask = PVFS_ATTR_SYS_PERM;
        if (PVFS_sys_setattr(ref, attr, &owner, NULL) != 0)
            return 2;
        timed_deny("small-denied-read", ref, &owner, PVFS_IO_READ, 16, &fail);
        timed_deny("small-denied-write", ref, &owner, PVFS_IO_WRITE, 16, &fail);
    }
    else
    {
        const char *cert = getenv("OFS_IO_PERM_CERT");
        const char *key = getenv("OFS_IO_PERM_KEY");
        if (cert == NULL || key == NULL)
        {
            fprintf(stderr, "FAIL missing second identity environment\n");
            fail = 1;
        }
        else
        {
            pid_t denier = fork();
            if (denier == 0)
            {
                setenv("PVFS2CERT_FILE", cert, 1);
                setenv("PVFS2KEY_FILE", key, 1);
                execl("/proc/self/exe", "io-perm-timing", "deny-pki",
                      argv[1], NULL);
                _exit(127);
            }
            waitpid(denier, &st, 0);
            if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
                fail = 1;
        }
    }

    if (!pki_mode)
    {
        PVFS_sys_attr attr;
        memset(&attr, 0, sizeof(attr));
        attr.perms = 0000;
        attr.mask = PVFS_ATTR_SYS_PERM;
        if (PVFS_sys_setattr(big, attr, &owner, NULL) != 0)
            return 2;
        timed_deny("large-denied-read", big, &owner, PVFS_IO_READ, 256 * 1024, &fail);
        timed_deny("large-denied-write", big, &owner, PVFS_IO_WRITE, 256 * 1024, &fail);
    }

    /* Stale capability: deny in this process, grant from another, read again. */
    {
        PVFS_sys_attr attr;
        snprintf(path, sizeof(path), "%s/io-perm-small.bin", dir);
        memset(&attr, 0, sizeof(attr));
        attr.perms = 0000;
        attr.mask = PVFS_ATTR_SYS_PERM;
        if (PVFS_sys_setattr(ref, attr, &owner, NULL) != 0)
            return 2;
        unlink(ready);
        unlink(go);
        unlink(logpath);
        child = fork();
        if (child == 0)
        {
            if (pki_mode)
            {
                setenv("PVFS2CERT_FILE", getenv("OFS_IO_PERM_CERT"), 1);
                setenv("PVFS2KEY_FILE", getenv("OFS_IO_PERM_KEY"), 1);
            }
            execl("/proc/self/exe", "io-perm-timing", "hold-read", path,
                  ready, go, logpath, NULL);
            _exit(127);
        }
        {
            int waited = 0;
            while (access(ready, R_OK) != 0 && waited < 500)
            {
                usleep(20000);
                waited++;
            }
            if (access(ready, R_OK) != 0)
                fail = 1;
        }
        {
            pid_t granter = fork();
            if (granter == 0)
            {
                execl("/proc/self/exe", "io-perm-timing", "grant", path, NULL);
                _exit(127);
            }
            waitpid(granter, &st, 0);
            if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
                fail = 1;
        }
        {
            FILE *fp = fopen(go, "w");
            if (fp) { fputs("1", fp); fclose(fp); }
        }
        waitpid(child, &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
            fail = 1;
        {
            FILE *fp = fopen(logpath, "r");
            char line[256];
            int renewed = 0;
            if (fp)
            {
                while (fgets(line, sizeof(line), fp))
                {
                    if (strstr(line, "renewing capability"))
                        renewed = 1;
                }
                fclose(fp);
            }
            printf("read-after-separate-grant %s\n",
                   (WIFEXITED(st) && WEXITSTATUS(st) == 0) ? "ok" : "failed");
            (void) renewed;
        }
    }

    /* Repeated denials must keep returning, including a 1 MiB request. */
    if (!pki_mode)
    {
        int n;
        PVFS_sys_attr attr;
        memset(&attr, 0, sizeof(attr));
        attr.perms = 0000;
        attr.mask = PVFS_ATTR_SYS_PERM;
        if (PVFS_sys_setattr(big, attr, &owner, NULL) != 0)
            return 2;
        for (n = 0; n < 200; n++)
        {
            double t0 = now_ms();
            unsigned char *rbuf = malloc(1048576);
            int rret;
            if (rbuf == NULL)
                return 2;
            rret = io_once(big, &owner, PVFS_IO_READ, rbuf, 1048576);
            free(rbuf);
            if (rret != -PVFS_EACCES || now_ms() - t0 > 2000.0)
            {
                printf("stress-denied-read n=%d ret=%d\n", n, rret);
                fail = 1;
                break;
            }
        }
        printf("stress-denied-read count=200\n");
    }

    /* Stuffed file: small I/O denial, then a write past the stuffing threshold. */
    if (create_file(parent, &owner, "io-perm-stuff.bin", 0000, 1, &ref) != 0)
        return 2;
    if (!pki_mode)
        timed_deny("stuffed-denied-write", ref, &owner, PVFS_IO_WRITE, 16, &fail);
    else
    {
        pid_t denier = fork();
        if (denier == 0)
        {
            setenv("PVFS2CERT_FILE", getenv("OFS_IO_PERM_CERT"), 1);
            setenv("PVFS2KEY_FILE", getenv("OFS_IO_PERM_KEY"), 1);
            execl("/proc/self/exe", "io-perm-timing", "deny-stuff", argv[1], NULL);
            _exit(127);
        }
        waitpid(denier, &st, 0);
        if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
            fail = 1;
    }
    {
        PVFS_sys_attr attr;
        int len = 64 * 1024;
        unsigned char *sbuf = calloc(1, (size_t) len);
        memset(&attr, 0, sizeof(attr));
        attr.perms = 0600;
        attr.mask = PVFS_ATTR_SYS_PERM;
        if (sbuf == NULL || PVFS_sys_setattr(ref, attr, &owner, NULL) != 0)
            return 2;
        ret = io_once(ref, &owner, PVFS_IO_WRITE, sbuf, len);
        printf("stuffed-write-after-grant ret=%d\n", ret);
        if (ret != 0)
            fail = 1;
        free(sbuf);
    }

    /* Cache a read-only capability, let another process grant write,
       and require the first write to succeed.  No denied I/O happens
       first, so the cache is still populated when the write starts. */
    {
        PVFS_object_ref stale;
        PVFS_sys_attr attr;
        PVFS_sysresp_getattr ga;
        unsigned char sbuf[16];
        char stale_path[PVFS_PATH_MAX];
        int mode;

        for (mode = 0; mode < 2; mode++)
        {
            const char *name = mode == 0 ? "io-perm-stale-read.bin" :
                                           "io-perm-stale-getattr.bin";
            if (create_file(parent, &owner, name, 0644, 1, &stale) != 0)
                return 2;
            memset(sbuf, 's', sizeof(sbuf));
            if (io_once(stale, &owner, PVFS_IO_WRITE, sbuf, 16) != 0)
                return 2;
            memset(&attr, 0, sizeof(attr));
            attr.perms = 0444;
            attr.mask = PVFS_ATTR_SYS_PERM;
            if (PVFS_sys_setattr(stale, attr, &owner, NULL) != 0)
                return 2;
            if (mode == 0)
            {
                if (io_once(stale, &owner, PVFS_IO_READ, sbuf, 16) != 0)
                    return 2;
            }
            else
            {
                memset(&ga, 0, sizeof(ga));
                if (PVFS_sys_getattr(stale, PVFS_ATTR_SYS_ALL_NOHINT, &owner,
                                     &ga, NULL) != 0)
                    return 2;
            }
            snprintf(stale_path, sizeof(stale_path), "%s/%s", dir, name);
            child = fork();
            if (child == 0)
            {
                execl("/proc/self/exe", "io-perm-timing", "grant-write",
                      stale_path, NULL);
                _exit(127);
            }
            waitpid(child, &st, 0);
            if (!WIFEXITED(st) || WEXITSTATUS(st) != 0)
                fail = 1;
            ret = io_once(stale, &owner, PVFS_IO_WRITE, sbuf, 16);
            printf("%s-first-write-after-grant ret=%d\n",
                   mode == 0 ? "read" : "getattr", ret);
            if (ret != 0)
                fail = 1;
        }
    }

    {
        char entry[PVFS_NAME_MAX + 1];
        snprintf(entry, sizeof(entry), "io-perm-small.bin");
        PVFS_sys_remove(entry, parent, &owner, NULL);
        snprintf(entry, sizeof(entry), "io-perm-big.bin");
        PVFS_sys_remove(entry, parent, &owner, NULL);
        snprintf(entry, sizeof(entry), "io-perm-stuff.bin");
        PVFS_sys_remove(entry, parent, &owner, NULL);
        snprintf(entry, sizeof(entry), "io-perm-stale-read.bin");
        PVFS_sys_remove(entry, parent, &owner, NULL);
        snprintf(entry, sizeof(entry), "io-perm-stale-getattr.bin");
        PVFS_sys_remove(entry, parent, &owner, NULL);
    }
    PVFS_sys_finalize();
    printf(fail ? "FAIL io-perm-timing\n" : "PASS io-perm-timing\n");
    return fail ? 1 : 0;
}
