/*
 * cred-ttl-check: mint a credential with a chosen lifetime and use it.
 * usage: cred-ttl-check <timeout-seconds> [sleep-seconds-before-use]
 * Generates a credential with PVFS_util_gen_credential (key or pki mode,
 * default key/certificate), optionally waits, then looks up and getattrs
 * the file system root on the server.  Exit 0 if the server accepted the
 * credential, 1 if it refused it, 2 on a setup error.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "pvfs2.h"
#include "pvfs2-util.h"

int main(int argc, char **argv)
{
    PVFS_credential cred;
    PVFS_sysresp_lookup lk;
    PVFS_sysresp_getattr ga;
    PVFS_fs_id fs;
    unsigned long t;
    int wait = 0, ret;

    if (argc < 2)
    {
        fprintf(stderr, "usage: %s <timeout-seconds> [sleep]\n", argv[0]);
        return 2;
    }
    t = strtoul(argv[1], NULL, 10);
    if (argc > 2)
    {
        wait = atoi(argv[2]);
    }
    if (PVFS_util_init_defaults() < 0 || PVFS_util_get_default_fsid(&fs) < 0)
    {
        fprintf(stderr, "cred-ttl-check: init failed\n");
        return 2;
    }
    memset(&cred, 0, sizeof(cred));
    ret = PVFS_util_gen_credential(NULL, NULL, (unsigned int) t, NULL, NULL,
                                   &cred);
    if (ret < 0)
    {
        PVFS_perror("cred-ttl-check: gen_credential", ret);
        return 2;
    }
    if (wait > 0)
    {
        sleep((unsigned) wait);
    }
    memset(&lk, 0, sizeof(lk));
    ret = PVFS_sys_lookup(fs, "/", &cred, &lk, PVFS2_LOOKUP_LINK_NO_FOLLOW,
                          NULL);
    if (ret == 0)
    {
        memset(&ga, 0, sizeof(ga));
        ret = PVFS_sys_getattr(lk.ref, PVFS_ATTR_SYS_ALL_NOHINT, &cred, &ga,
                               NULL);
        if (ret == 0)
        {
            PVFS_util_release_sys_attr(&ga.attr);
        }
    }
    printf("cred-ttl-check: timeout %lu s: %s\n", t,
           ret == 0 ? "accepted" : "refused");
    if (ret != 0)
    {
        PVFS_perror("cred-ttl-check", ret);
    }
    PVFS_sys_finalize();
    return ret == 0 ? 0 : 1;
}
