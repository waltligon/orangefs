/* Test helper: pvfs2-xattr stand-in that declares encryption awareness.
   usage: xattr-aware -s|-r -k <key> [-v <val>] <pvfs2-path>   or   -t -k <key> <path> */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "pvfs2.h"
#include "pvfs2-util.h"
int main(int argc, char **argv)
{
    int set = 0, del = 0, get = 0, i;
    const char *key = NULL, *val = NULL, *path = NULL;
    PVFS_fs_id fs; char rel[PVFS_PATH_MAX]; PVFS_credential cred;
    PVFS_sysresp_lookup lk; PVFS_ds_keyval k, v; char kb[256];
    static char vb[8192]; int ret;
    for (i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "-s")) set = 1;
        else if (!strcmp(argv[i], "-r")) del = 1;
        else if (!strcmp(argv[i], "-t")) get = 1;
        else if (!strcmp(argv[i], "-k") && i + 1 < argc) key = argv[++i];
        else if (!strcmp(argv[i], "-v") && i + 1 < argc) val = argv[++i];
        else path = argv[i];
    }
    if (!key || !path) { fprintf(stderr, "usage\n"); return 2; }
    PVFS_sys_enc_set_aware(1);
    if (PVFS_util_init_defaults() || PVFS_util_gen_credential_defaults(&cred)) return 2;
    if (PVFS_util_resolve(path, &fs, rel, PVFS_PATH_MAX)) return 2;
    memset(&lk, 0, sizeof(lk));
    ret = PVFS_sys_lookup(fs, rel, &cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL);
    if (ret) { PVFS_perror("lookup", ret); return 255; }
    memset(&k, 0, sizeof(k)); memset(&v, 0, sizeof(v));
    snprintf(kb, sizeof(kb), "%s", key);
    k.buffer = kb; k.buffer_sz = strlen(kb) + 1;
    if (set) {
        v.buffer = (void *) (val ? val : ""); v.buffer_sz = strlen(v.buffer) + 1;
        ret = PVFS_sys_seteattr(lk.ref, &cred, &k, &v, 0, NULL);
    } else if (del) {
        ret = PVFS_sys_deleattr(lk.ref, &cred, &k, NULL);
    } else {
        v.buffer = vb; v.buffer_sz = sizeof(vb);
        ret = PVFS_sys_geteattr(lk.ref, &cred, &k, &v, NULL);
        if (!ret) printf("key : \"%s\" \tValue : \"%s\"\n", kb, vb);
    }
    if (ret) { PVFS_perror("xattr", ret); return 255; }
    PVFS_sys_finalize();
    return 0;
}
