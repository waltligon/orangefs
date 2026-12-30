/* Test helper: raw pvfs2-cp stand-in that declares encryption awareness,
   so raw ciphertext can be inspected while EncBoundaryEnforce is on.
   usage: cp-aware <src> <dst>   (either side may be a pvfs2 path) */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include "pvfs2.h"
#include "pvfs2-util.h"
static int is_pvfs(const char *p) { PVFS_fs_id fs; char rel[PVFS_PATH_MAX]; return PVFS_util_resolve(p, &fs, rel, PVFS_PATH_MAX) == 0; }
static PVFS_object_ref lookup(const char *p, PVFS_credential *c, int *err) {
    PVFS_fs_id fs; char rel[PVFS_PATH_MAX]; PVFS_sysresp_lookup lk; PVFS_object_ref z; memset(&z, 0, sizeof(z));
    PVFS_util_resolve(p, &fs, rel, PVFS_PATH_MAX);
    memset(&lk, 0, sizeof(lk));
    *err = PVFS_sys_lookup(fs, rel, c, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL);
    return *err ? z : lk.ref;
}
static int create_pvfs(const char *p, PVFS_credential *c, PVFS_object_ref *ref) {
    PVFS_fs_id fs; char rel[PVFS_PATH_MAX], dir[PVFS_PATH_MAX]; PVFS_sysresp_lookup lk; PVFS_sysresp_create cr; PVFS_sys_attr a; char *slash;
    PVFS_util_resolve(p, &fs, rel, PVFS_PATH_MAX);
    snprintf(dir, sizeof(dir), "%s", rel); slash = strrchr(dir, '/');
    const char *entry = slash + 1; if (slash == dir) dir[1] = 0; else *slash = 0;
    memset(&lk, 0, sizeof(lk));
    if (PVFS_sys_lookup(fs, dir, c, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL)) return -1;
    memset(&a, 0, sizeof(a)); a.owner = c->userid; a.group = c->group_array[0]; a.perms = 0644; a.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    memset(&cr, 0, sizeof(cr));
    if (PVFS_sys_create((char *) entry, lk.ref, a, c, NULL, &cr, NULL, NULL)) return -1;
    *ref = cr.ref; return 0;
}
int main(int argc, char **argv) {
    PVFS_credential cred; unsigned char buf[1 << 20]; int err;
    if (argc != 3) return 2;
    PVFS_sys_enc_set_aware(1);
    if (PVFS_util_init_defaults() || PVFS_util_gen_credential_defaults(&cred)) return 2;
    int sp = is_pvfs(argv[1]), dp = is_pvfs(argv[2]);
    PVFS_object_ref s, d; int sfd = -1, dfd = -1; PVFS_size off = 0;
    if (sp) { s = lookup(argv[1], &cred, &err); if (err) { PVFS_perror("lookup src", err); return 255; } }
    else { sfd = open(argv[1], O_RDONLY); if (sfd < 0) { perror("open src"); return 255; } }
    if (dp) { d = lookup(argv[2], &cred, &err); if (err && create_pvfs(argv[2], &cred, &d)) { fprintf(stderr, "create dst failed\n"); return 255; } }
    else { dfd = open(argv[2], O_WRONLY | O_CREAT | O_TRUNC, 0644); if (dfd < 0) { perror("open dst"); return 255; } }
    for (;;) {
        ssize_t n;
        if (sp) {
            PVFS_Request mreq; PVFS_sysresp_io io;
            PVFS_Request_contiguous(sizeof(buf), PVFS_BYTE, &mreq);
            memset(&io, 0, sizeof(io));
            err = PVFS_sys_io(s, PVFS_BYTE, off, buf, mreq, &cred, &io, PVFS_IO_READ, NULL);
            PVFS_Request_free(&mreq);
            if (err) { PVFS_perror("read", err); return 255; }
            n = io.total_completed;
        } else n = read(sfd, buf, sizeof(buf));
        if (n <= 0) break;
        if (dp) {
            PVFS_Request mreq; PVFS_sysresp_io io;
            PVFS_Request_contiguous((int) n, PVFS_BYTE, &mreq);
            memset(&io, 0, sizeof(io));
            err = PVFS_sys_io(d, PVFS_BYTE, off, buf, mreq, &cred, &io, PVFS_IO_WRITE, NULL);
            PVFS_Request_free(&mreq);
            if (err) { PVFS_perror("write", err); return 255; }
        } else if (write(dfd, buf, n) != n) { perror("write"); return 255; }
        off += n;
    }
    if (sfd >= 0) close(sfd);
    if (dfd >= 0) close(dfd);
    PVFS_sys_finalize();
    return 0;
}
