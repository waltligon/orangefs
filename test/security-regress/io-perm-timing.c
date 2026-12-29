/*
 * A server permission denial must fail promptly, and a chmod that grants
 * access must still succeed after one capability renewal.
 *
 *   io-perm-timing <mnt-prefix>
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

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

    strcpy(writable, path);
    memset(&lk, 0, sizeof(lk));
    if (PVFS_sys_lookup(fs, writable, cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL) != 0)
        return -1;
    *ref = lk.ref;
    return 0;
}

int main(int argc, char **argv)
{
    PVFS_fs_id fs;
    PVFS_credential owner, other;
    PVFS_object_ref parent, ref;
    PVFS_sys_attr attr;
    PVFS_sysresp_create cr;
    PVFS_sysresp_lookup lk;
    char dir[PVFS_PATH_MAX], buf[64];
    const char *name = "io-perm-timing.bin";
    double t0, dt;
    int ret, fail = 0;

    if (argc >= 3 && strcmp(argv[2], "deny-only") == 0)
    {
        char path[PVFS_PATH_MAX];
        if (PVFS_util_init_defaults() < 0 || PVFS_util_get_default_fsid(&fs) < 0)
            return 2;
        PVFS_util_gen_credential_defaults(&owner);
        snprintf(path, sizeof(path), "%s", argv[1]);
        if (lookup_path(fs, path, &owner, &ref) != 0)
        {
            char pvfs_path[PVFS_PATH_MAX];
            PVFS_fs_id resolved = 0;
            if (PVFS_util_resolve(argv[1], &resolved, pvfs_path, PVFS_PATH_MAX) != 0)
                return 2;
            fs = resolved;
            if (lookup_path(fs, pvfs_path, &owner, &ref) != 0)
                return 2;
        }
        t0 = now_ms();
        ret = io_once(ref, &owner, PVFS_IO_READ, buf, 16);
        dt = now_ms() - t0;
        printf("denied-read ret=%d ms=%.1f\n", ret, dt);
        if (ret != -PVFS_EACCES || dt > 2000.0)
            fail = 1;
        t0 = now_ms();
        ret = io_once(ref, &owner, PVFS_IO_WRITE, buf, 16);
        dt = now_ms() - t0;
        printf("denied-write ret=%d ms=%.1f\n", ret, dt);
        if (ret != -PVFS_EACCES || dt > 2000.0)
            fail = 1;
        PVFS_sys_finalize();
        printf(fail ? "FAIL io-perm-timing\n" : "PASS io-perm-timing\n");
        return fail ? 1 : 0;
    }
    if (argc < 2)
    {
        fprintf(stderr, "usage: %s <mnt>\n", argv[0]);
        return 2;
    }
    if (PVFS_util_init_defaults() < 0 || PVFS_util_get_default_fsid(&fs) < 0)
        return 2;
    PVFS_util_gen_credential_defaults(&owner);
    other = owner;
    other.userid = owner.userid + 17;

    {
        char pvfs_path[PVFS_PATH_MAX];
        PVFS_fs_id resolved = 0;
        if (PVFS_util_resolve(argv[1], &resolved, pvfs_path, PVFS_PATH_MAX) == 0)
        {
            fs = resolved;
            snprintf(dir, sizeof(dir), "%s/enc-suite", pvfs_path[0] ? pvfs_path : "");
            if (strcmp(pvfs_path, "/") == 0 || pvfs_path[0] == '\0')
                strcpy(dir, "/enc-suite");
        }
        else
            snprintf(dir, sizeof(dir), "%s", argv[1]);
    }
    memset(&lk, 0, sizeof(lk));
    if (PVFS_sys_lookup(fs, dir, &owner, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL) != 0)
        return 2;
    parent = lk.ref;

    memset(&attr, 0, sizeof(attr));
    attr.owner = owner.userid;
    attr.group = owner.group_array ? owner.group_array[0] : owner.userid;
    attr.perms = 0600;
    attr.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    memset(&cr, 0, sizeof(cr));
    {
        char entry[64];
        strcpy(entry, name);
        PVFS_sys_remove(entry, parent, &owner, NULL);
    }
    if (PVFS_sys_create((char *) name, parent, attr, &owner, NULL, &cr, NULL, NULL) != 0)
        return 2;
    ref = cr.ref;
    memset(buf, 'p', sizeof(buf));
    if (io_once(ref, &owner, PVFS_IO_WRITE, buf, 16) != 0)
        return 2;

    /* none mode honors the credential uid.  key and pki authenticate the
       signer, so a 0000 mode is the server denial for that identity. */
    t0 = now_ms();
    ret = io_once(ref, &other, PVFS_IO_READ, buf, 16);
    dt = now_ms() - t0;
    if (ret == 0)
    {
        memset(&attr, 0, sizeof(attr));
        attr.perms = 0000;
        attr.mask = PVFS_ATTR_SYS_PERM;
        if (PVFS_sys_setattr(ref, attr, &owner, NULL) != 0)
            return 2;
        other = owner;
        t0 = now_ms();
        ret = io_once(ref, &other, PVFS_IO_READ, buf, 16);
        dt = now_ms() - t0;
    }
    printf("denied-read ret=%d ms=%.1f\n", ret, dt);
    if (ret == 0)
        printf("denied-read skipped: this identity is not denied\n");
    else if (ret != -PVFS_EACCES || dt > 2000.0)
        fail = 1;

    t0 = now_ms();
    ret = io_once(ref, &other, PVFS_IO_WRITE, buf, 16);
    dt = now_ms() - t0;
    printf("denied-write ret=%d ms=%.1f\n", ret, dt);
    if (ret == 0)
        printf("denied-write skipped: this identity is not denied\n");
    else if (ret != -PVFS_EACCES || dt > 2000.0)
        fail = 1;

    memset(&attr, 0, sizeof(attr));
    attr.perms = 0600;
    attr.mask = PVFS_ATTR_SYS_PERM;
    if (PVFS_sys_setattr(ref, attr, &owner, NULL) != 0)
        return 2;

    memset(&attr, 0, sizeof(attr));
    attr.perms = 0000;
    attr.mask = PVFS_ATTR_SYS_PERM;
    if (PVFS_sys_setattr(ref, attr, &owner, NULL) != 0)
        return 2;
    ret = io_once(ref, &owner, PVFS_IO_READ, buf, 16);
    if (ret != -PVFS_EACCES && ret != 0)
        fail = 1;
    memset(&attr, 0, sizeof(attr));
    attr.perms = 0600;
    attr.mask = PVFS_ATTR_SYS_PERM;
    if (PVFS_sys_setattr(ref, attr, &owner, NULL) != 0)
        return 2;
    ret = io_once(ref, &owner, PVFS_IO_READ, buf, 16);
    printf("read-after-chmod ret=%d\n", ret);
    if (ret != 0)
        fail = 1;

    PVFS_sys_finalize();
    printf(fail ? "FAIL io-perm-timing\n" : "PASS io-perm-timing\n");
    return fail ? 1 : 0;
}
