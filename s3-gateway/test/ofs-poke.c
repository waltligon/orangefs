/*
 * ofs-poke: test-only helper for the live interop suite.  XORs one byte of
 * an existing OrangeFS file in place (same object, same xattrs), so the
 * suite can check that both the gateway and pvfs2-enc reject tampered
 * ciphertext.  usage: ofs-poke <path> <offset> <xor-mask>
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "pvfs2.h"
#include "pvfs2-util.h"

int main(int argc, char **argv)
{
    PVFS_credential cred;
    PVFS_fs_id fs;
    PVFS_sysresp_lookup lk;
    PVFS_Request mreq;
    PVFS_sysresp_io resp;
    char path[PVFS_NAME_MAX];
    unsigned char b;
    long long off;
    int ret, i;

    if (argc != 4)
    {
        fprintf(stderr, "usage: %s <path> <offset> <xor-mask>\n", argv[0]);
        return 2;
    }
    off = strtoll(argv[2], NULL, 0);
    if ((ret = PVFS_util_init_defaults()) < 0 ||
        (ret = PVFS_util_gen_credential_defaults(&cred)) < 0 ||
        (ret = PVFS_util_resolve(argv[1], &fs, path, PVFS_NAME_MAX)) < 0)
    {
        PVFS_perror("ofs-poke init", ret);
        return 1;
    }
    memset(&lk, 0, sizeof(lk));
    if ((ret = PVFS_sys_lookup(fs, path, &cred, &lk, PVFS2_LOOKUP_LINK_NO_FOLLOW, NULL)) < 0 ||
        (ret = PVFS_Request_contiguous(1, PVFS_BYTE, &mreq)) < 0)
    {
        PVFS_perror("ofs-poke lookup", ret);
        return 1;
    }
    for (i = 0; i < 2; i++)
    {
        memset(&resp, 0, sizeof(resp));
        ret = PVFS_sys_io(lk.ref, PVFS_BYTE, (PVFS_offset) off, &b, mreq, &cred, &resp,
                          i == 0 ? PVFS_IO_READ : PVFS_IO_WRITE, NULL);
        if (ret < 0 || resp.total_completed != 1)
        {
            PVFS_perror("ofs-poke io", ret < 0 ? ret : -PVFS_EIO);
            return 1;
        }
        if (i == 0)
        {
            b ^= (unsigned char) strtoul(argv[3], NULL, 0);
        }
    }
    PVFS_Request_free(&mreq);
    PVFS_sys_finalize();
    printf("poked %s @%lld (fs %d handle %llu)\n", argv[1], off, (int) lk.ref.fs_id,
           (unsigned long long) lk.ref.handle);
    return 0;
}
