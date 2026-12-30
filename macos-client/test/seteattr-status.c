/* seteattr-status.c - server errors from PVFS_sys_seteattr must reach the
 * caller. Before the fix, set_eattr_comp_fn read an op_status that
 * msgpairarray never filled from the server response, so a create-only
 * write of an existing key and a replace of a missing key both returned 0.
 *
 * usage: seteattr-status <pvfs2 path of a new file>
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include "pvfs2.h"

static int failures = 0;

static void expect(const char *what, int cond)
{
    printf("%s %s\n", cond ? "PASS" : "FAIL", what);
    if (!cond) failures++;
}

static int setkv(PVFS_object_ref ref, PVFS_credential *cred, const char *k,
                 const char *v, int flags)
{
    PVFS_ds_keyval key, val;
    memset(&key, 0, sizeof(key));
    memset(&val, 0, sizeof(val));
    key.buffer = (void *) k;
    key.buffer_sz = (int32_t) strlen(k) + 1;
    val.buffer = (void *) v;
    val.buffer_sz = (int32_t) strlen(v) + 1;
    return PVFS_sys_seteattr(ref, cred, &key, &val, flags, NULL);
}

static int getkv(PVFS_object_ref ref, PVFS_credential *cred, const char *k,
                 char *out, size_t outlen)
{
    PVFS_ds_keyval key, val;
    int ret;
    memset(&key, 0, sizeof(key));
    memset(&val, 0, sizeof(val));
    key.buffer = (void *) k;
    key.buffer_sz = (int32_t) strlen(k) + 1;
    val.buffer = out;
    val.buffer_sz = (int32_t) outlen;
    ret = PVFS_sys_geteattr(ref, cred, &key, &val, NULL);
    if (ret < 0) return ret;
    if (val.read_sz >= 0 && (size_t) val.read_sz < outlen) out[val.read_sz] = '\0';
    return 0;
}

int main(int argc, char **argv)
{
    PVFS_fs_id fs;
    PVFS_credential cred;
    PVFS_sysresp_create cr;
    PVFS_object_ref parent;
    PVFS_sys_attr attr;
    char dir[PVFS_NAME_MAX + 1];
    char buf[128];
    int ret;

    if (argc != 2) { fprintf(stderr, "usage: %s <path>\n", argv[0]); return 2; }
    if (PVFS_util_init_defaults() < 0) { fprintf(stderr, "init failed\n"); return 2; }
    if (PVFS_util_get_default_fsid(&fs) < 0) { fprintf(stderr, "fsid failed\n"); return 2; }
    PVFS_util_gen_credential_defaults(&cred);
    {
        /* Resolve the parent directory of the new file. */
        char *slash = strrchr(argv[1], '/');
        char pdir[PVFS_PATH_MAX + 1], fspath[PVFS_PATH_MAX + 1];
        PVFS_sysresp_lookup lk;
        size_t n;
        if (!slash || slash == argv[1]) { fprintf(stderr, "bad path\n"); return 2; }
        snprintf(dir, sizeof(dir), "%s", slash + 1);
        n = (size_t) (slash - argv[1]);
        memcpy(pdir, argv[1], n);
        pdir[n] = '\0';
        if (PVFS_util_resolve(pdir, &fs, fspath, sizeof(fspath)) < 0)
        { fprintf(stderr, "cannot resolve %s\n", pdir); return 2; }
        if (fspath[0] == '\0') snprintf(fspath, sizeof(fspath), "/");
        memset(&lk, 0, sizeof(lk));
        if (PVFS_sys_lookup(fs, fspath, &cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL) < 0)
        { fprintf(stderr, "parent lookup of %s failed\n", fspath); return 2; }
        parent = lk.ref;
    }
    memset(&attr, 0, sizeof(attr));
    attr.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    attr.owner = cred.userid;
    attr.group = cred.group_array[0];
    attr.perms = 0644;
    memset(&cr, 0, sizeof(cr));
    ret = PVFS_sys_create(dir, parent, attr, &cred, NULL, &cr, NULL, NULL);
    if (ret < 0) { PVFS_perror("create", ret); return 2; }

    ret = setkv(cr.ref, &cred, "user.t.status", "one", 0);
    expect("plain seteattr succeeds", ret == 0);

    ret = setkv(cr.ref, &cred, "user.t.status", "two", PVFS_XATTR_CREATE);
    printf("  create-only on existing key returned %d (EEXIST is %d)\n", ret, -PVFS_EEXIST);
    expect("create-only write of an existing key returns EEXIST", ret == -PVFS_EEXIST);
    memset(buf, 0, sizeof(buf));
    ret = getkv(cr.ref, &cred, "user.t.status", buf, sizeof(buf));
    expect("create-only write of an existing key keeps the old value", ret == 0 && strcmp(buf, "one") == 0);

    ret = setkv(cr.ref, &cred, "user.t.missing", "x", PVFS_XATTR_REPLACE);
    printf("  replace of missing key returned %d (ENOENT is %d)\n", ret, -PVFS_ENOENT);
    expect("replace of a missing key returns an error", ret < 0);

    ret = setkv(cr.ref, &cred, "user.t.new", "n", PVFS_XATTR_CREATE);
    expect("create-only write of a new key succeeds", ret == 0);
    ret = setkv(cr.ref, &cred, "user.t.status", "three", PVFS_XATTR_REPLACE);
    expect("replace of an existing key succeeds", ret == 0);
    memset(buf, 0, sizeof(buf));
    ret = getkv(cr.ref, &cred, "user.t.status", buf, sizeof(buf));
    expect("replace stores the new value", ret == 0 && strcmp(buf, "three") == 0);

    PVFS_sys_remove(dir, parent, &cred, NULL);
    PVFS_sys_finalize();
    printf("SETEATTR-STATUS %s (%d failed)\n", failures ? "FAILED" : "OK", failures);
    return failures ? 1 : 0;
}
