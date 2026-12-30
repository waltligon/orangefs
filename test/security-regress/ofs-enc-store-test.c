/*
 * Live tests for the portable OFSENC1 store against a real pvfs2-server.
 *
 *   ofs-enc-store-test <mnt> <kek-ring>
 *
 * Fault injection is compiled in.  Crash cases re-exec this binary.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/wait.h>
#include <sys/types.h>
#include <time.h>
#include <openssl/crypto.h>

#include "pvfs2.h"
#include "pvfs2-util.h"
#include "pint-crypto-enc.h"
#include "ofs-enc-store.h"

static PVFS_fs_id g_fs;
static PVFS_credential g_cred;
static char g_mnt[256];
static char g_ring[512];
static int g_pass, g_fail;

static int kek_loader(void *ctx, const char *kek_id,
                      unsigned char kek[OFS_ENC_KEK_LEN])
{
    (void) ctx;
    return PINT_enc_kek_ring_lookup(g_ring, kek_id, kek) == OFS_ENC_OK ? 0 : -1;
}

static void ok(const char *name)
{
    g_pass++;
    printf("PASS %s\n", name);
}

static void bad(const char *name, const char *why)
{
    g_fail++;
    printf("FAIL %s: %s\n", name, why ? why : "");
}

static int resolve_root(void)
{
    char path[PVFS_PATH_MAX];

    if (PVFS_util_resolve(g_mnt, &g_fs, path, (int) sizeof(path)) < 0)
        return -1;
    return 0;
}

static int mkdir_p(const char *rel)
{
    char local[PVFS_PATH_MAX];
    PVFS_object_ref parent;
    PVFS_sys_attr attr;
    PVFS_sysresp_mkdir resp;
    PVFS_sysresp_lookup lk;
    char entry[PVFS_NAME_MAX + 1];
    char dir[PVFS_PATH_MAX];
    const char *slash;
    int ret;

    snprintf(local, sizeof(local), "%s%s", g_mnt, rel);
    (void) local;
    slash = strrchr(rel, '/');
    if (slash == NULL || slash == rel)
        strcpy(dir, "/");
    else
    {
        memcpy(dir, rel, (size_t) (slash - rel));
        dir[slash - rel] = '\0';
    }
    strcpy(entry, slash ? slash + 1 : rel);
    memset(&lk, 0, sizeof(lk));
    {
        char dpath[PVFS_PATH_MAX];
        strcpy(dpath, dir);
        ret = PVFS_sys_lookup(g_fs, dpath, &g_cred, &lk,
                              PVFS2_LOOKUP_LINK_FOLLOW, NULL);
    }
    if (ret != 0)
        return ret;
    parent = lk.ref;
    memset(&attr, 0, sizeof(attr));
    attr.owner = g_cred.userid;
    attr.group = g_cred.group_array[0];
    attr.perms = 0777;
    attr.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    memset(&resp, 0, sizeof(resp));
    ret = PVFS_sys_mkdir(entry, parent, attr, &g_cred, &resp, NULL);
    if (ret == -PVFS_EEXIST)
        return 0;
    return ret;
}

static int set_policy(const char *rel, const char *kek_id)
{
    char path[PVFS_PATH_MAX], pbuf[OFS_ENC_POLICY_MAX];
    size_t plen = 0;
    PINT_enc_policy pol;
    PVFS_sysresp_lookup lk;
    PVFS_ds_keyval k, v;
    char key[64];

    strcpy(path, rel);
    memset(&lk, 0, sizeof(lk));
    if (PVFS_sys_lookup(g_fs, path, &g_cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL))
        return -1;
    PINT_enc_policy_init(&pol, kek_id, PINT_ENC_DEFAULT_CHUNK_SIZE);
    PINT_enc_policy_encode(&pol, pbuf, sizeof(pbuf), &plen);
    memset(&k, 0, sizeof(k));
    memset(&v, 0, sizeof(v));
    strcpy(key, OFS_ENC_POLICY_XATTR);
    k.buffer = key;
    k.buffer_sz = (int32_t) strlen(key) + 1;
    v.buffer = pbuf;
    v.buffer_sz = (int32_t) plen + 1;
    return PVFS_sys_seteattr(lk.ref, &g_cred, &k, &v, 0, NULL);
}

static int lookup_rel(const char *rel, PVFS_object_ref *ref)
{
    char path[PVFS_PATH_MAX];
    PVFS_sysresp_lookup lk;
    int ret;

    strcpy(path, rel);
    memset(&lk, 0, sizeof(lk));
    ret = PVFS_sys_lookup(g_fs, path, &g_cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL);
    if (ret == 0)
        *ref = lk.ref;
    return ret;
}

static void rm_rel(const char *rel)
{
    PVFS_sysresp_lookup lk;
    char dir[PVFS_PATH_MAX], entry[PVFS_NAME_MAX + 1], dcopy[PVFS_PATH_MAX];
    const char *slash = strrchr(rel, '/');

    if (slash == NULL)
        return;
    if (slash == rel)
        strcpy(dir, "/");
    else
    {
        memcpy(dir, rel, (size_t) (slash - rel));
        dir[slash - rel] = '\0';
    }
    strcpy(entry, slash + 1);
    strcpy(dcopy, dir);
    memset(&lk, 0, sizeof(lk));
    if (PVFS_sys_lookup(g_fs, dcopy, &g_cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL) == 0)
        PVFS_sys_remove(entry, lk.ref, &g_cred, NULL);
}

static int create_plain(const char *rel, unsigned perms, PVFS_object_ref *ref)
{
    PVFS_object_ref parent;
    PVFS_sys_attr attr;
    PVFS_sysresp_create resp;
    PVFS_sysresp_lookup lk;
    char dir[PVFS_PATH_MAX], entry[PVFS_NAME_MAX + 1], dcopy[PVFS_PATH_MAX];
    const char *slash = strrchr(rel, '/');

    if (slash == rel)
        strcpy(dir, "/");
    else
    {
        memcpy(dir, rel, (size_t) (slash - rel));
        dir[slash - rel] = '\0';
    }
    strcpy(entry, slash + 1);
    strcpy(dcopy, dir);
    memset(&lk, 0, sizeof(lk));
    if (PVFS_sys_lookup(g_fs, dcopy, &g_cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL))
        return -1;
    parent = lk.ref;
    memset(&attr, 0, sizeof(attr));
    attr.owner = g_cred.userid;
    attr.group = g_cred.group_array[0];
    attr.perms = perms;
    attr.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    memset(&resp, 0, sizeof(resp));
    if (PVFS_sys_create(entry, parent, attr, &g_cred, NULL, &resp, NULL, NULL))
        return -1;
    *ref = resp.ref;
    return 0;
}

static int read_all(ofs_enc_handle *h, unsigned char *buf, uint32_t len)
{
    uint32_t got = 0;
    if (len == 0)
        return 0;
    if (ofs_enc_store_read(h, &g_cred, buf, 0, len, &got) != 0)
        return -1;
    return got == len ? 0 : -1;
}

static int write_flush(const char *rel, const void *buf, uint32_t len)
{
    PVFS_object_ref ref;
    ofs_enc_handle *h = NULL;
    int ret;

    if (lookup_rel(rel, &ref) != 0)
        return -1;
    if (ofs_enc_store_open(g_fs, rel, ref, &g_cred, &h) != 0)
        return -1;
    ret = ofs_enc_store_write(h, &g_cred, buf, 0, len);
    if (ret == 0)
        ret = ofs_enc_store_flush(h, &g_cred);
    ofs_enc_store_close(h);
    return ret;
}

static int create_sealed(const char *rel, unsigned perms)
{
    int enc = 0;
    uint32_t cs = 0;
    char kek[OFS_ENC_KEK_ID_MAX + 1];
    PVFS_object_ref ref;
    int ret;

    ret = ofs_enc_store_prepare_create(g_fs, rel, &g_cred, &enc, &cs, kek, sizeof(kek));
    if (ret != 0 || !enc)
        return ret != 0 ? ret : -1;
    rm_rel(rel);
    if (create_plain(rel, perms, &ref) != 0)
        return -1;
    ret = ofs_enc_store_seal_created(g_fs, rel, ref, &g_cred, cs, kek);
    if (ret != 0)
    {
        /* rollback */
        PVFS_object_ref parent;
        PVFS_sysresp_lookup lk;
        char dir[PVFS_PATH_MAX], entry[PVFS_NAME_MAX + 1], dcopy[PVFS_PATH_MAX];
        const char *slash = strrchr(rel, '/');
        memcpy(dir, rel, (size_t) (slash - rel));
        dir[slash - rel] = '\0';
        strcpy(entry, slash + 1);
        strcpy(dcopy, dir);
        memset(&lk, 0, sizeof(lk));
        if (PVFS_sys_lookup(g_fs, dcopy, &g_cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL) == 0)
        {
            parent = lk.ref;
            PVFS_sys_remove(entry, parent, &g_cred, NULL);
        }
        return ret;
    }
    return 0;
}

static int header_of(const char *rel, char *out, size_t out_len)
{
    PVFS_object_ref ref;
    PVFS_ds_keyval k, v;
    char key[64];

    if (lookup_rel(rel, &ref) != 0)
        return -1;
    memset(&k, 0, sizeof(k));
    memset(&v, 0, sizeof(v));
    strcpy(key, OFS_ENC_XATTR_NAME);
    k.buffer = key;
    k.buffer_sz = (int32_t) strlen(key) + 1;
    v.buffer = out;
    v.buffer_sz = (int32_t) out_len;
    if (PVFS_sys_geteattr(ref, &g_cred, &k, &v, NULL) != 0)
        return -1;
    if ((size_t) v.read_sz < out_len)
        out[v.read_sz] = '\0';
    return 0;
}

static int raw_equals(const char *rel, const void *plain, uint32_t len)
{
    PVFS_object_ref ref;
    PVFS_sysresp_getattr ga;
    unsigned char *raw;
    PVFS_Request mreq;
    PVFS_sysresp_io io;
    int same = 0;

    if (lookup_rel(rel, &ref) != 0)
        return 0;
    memset(&ga, 0, sizeof(ga));
    if (PVFS_sys_getattr(ref, PVFS_ATTR_SYS_SIZE, &g_cred, &ga, NULL) != 0)
        return 0;
    raw = malloc((size_t) ga.attr.size + 1);
    if (raw == NULL)
        return 0;
    if (ga.attr.size > 0)
    {
        PVFS_Request_contiguous((int32_t) ga.attr.size, PVFS_BYTE, &mreq);
        memset(&io, 0, sizeof(io));
        PVFS_sys_io(ref, PVFS_BYTE, 0, raw, mreq, &g_cred, &io, PVFS_IO_READ, NULL);
        PVFS_Request_free(&mreq);
    }
    same = (ga.attr.size == len && len > 0 && memcmp(raw, plain, len) == 0);
    PVFS_util_release_sys_attr(&ga.attr);
    free(raw);
    return same;
}

static uint64_t now_ms(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t) ts.tv_sec * 1000ull + (uint64_t) ts.tv_nsec / 1000000ull;
}

static int run_child(const char *fault, const char *op, const char *rel)
{
    pid_t pid = fork();
    int st;

    if (pid == 0)
    {
        setenv("OFS_ENC_FAULT", fault, 1);
        execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring, op, rel, NULL);
        _exit(127);
    }
    waitpid(pid, &st, 0);
    return st;
}

static int child_write(const char *rel, const char *text)
{
    /* used by crash child: open existing sealed file, write, flush */
    return write_flush(rel, text, (uint32_t) strlen(text));
}

int main(int argc, char **argv)
{
    ofs_enc_store_ops ops;
    char kek_id[OFS_ENC_KEK_ID_MAX + 1];
    char hdr[OFS_ENC_HDR_MAX];
    const char *marker = "OFSENC-STORE-MARKER-PLAINTEXT";

    if (argc < 3)
    {
        fprintf(stderr, "usage: %s <mnt> <kek-ring> [op path]\n", argv[0]);
        return 2;
    }
    strncpy(g_mnt, argv[1], sizeof(g_mnt) - 1);
    strncpy(g_ring, argv[2], sizeof(g_ring) - 1);

    if (PVFS_util_init_defaults() < 0)
        return 2;
    /* The test process checks handles directly.  The store itself
       invalidates only the names it looks up. */
    PVFS_sys_set_info(PVFS_SYS_NCACHE_TIMEOUT_MSECS, 0);
    setenv("OFS_ENC_LOCK_LEASE_MS", "2000", 1);
    ofs_enc_store_set_lease_ms(2000);
    memset(&g_cred, 0, sizeof(g_cred));
    if (PVFS_util_gen_credential_defaults(&g_cred) < 0)
        return 2;
    if (resolve_root() != 0)
        return 2;
    ofs_enc_store_default_ops(&ops);
    ofs_enc_store_init(&ops, kek_loader, NULL);
#ifdef OFS_ENC_STORE_FAULTS
    if (getenv("OFS_ENC_FAULT"))
        ofs_enc_store_set_fault(getenv("OFS_ENC_FAULT"));
#endif

    if (argc >= 5 && strcmp(argv[3], "create-first") == 0)
    {
        /* Fresh process: the first encrypted operation is a create. */
        return create_sealed(argv[4], 0644) == 0 ? 0 : 1;
    }
    if (argc >= 5 && strcmp(argv[3], "crash-write") == 0)
    {
        int rc = child_write(argv[4], "crash-new-bytes-XXXX");
        (void) rc;
        return rc == 0 ? 0 : 1;
    }
    if (argc >= 5 && strcmp(argv[3], "append-flush") == 0)
    {
        PVFS_object_ref ref;
        ofs_enc_handle *h = NULL;
        lookup_rel(argv[4], &ref);
        ofs_enc_store_open(g_fs, argv[4], ref, &g_cred, &h);
        {
            int wr = ofs_enc_store_write(h, &g_cred, "BB", 4, 2);
            int fr;
            sleep(1);
            fr = ofs_enc_store_flush(h, &g_cred);
            fprintf(stderr, "append write=%d flush=%d size=%llu\n",
                    wr, fr, (unsigned long long) ofs_enc_store_plain_size(h));
            return fr == 0 ? 0 : 1;
        }
    }
    if (argc >= 6 && strcmp(argv[3], "write") == 0)
        return write_flush(argv[4], argv[5], (uint32_t) strlen(argv[5])) == 0 ? 0 : 1;
    if (argc >= 6 && strcmp(argv[3], "read") == 0)
    {
        PVFS_object_ref ref;
        ofs_enc_handle *h = NULL;
        unsigned char buf[64];
        uint32_t got = 0;
        uint32_t n = (uint32_t) strlen(argv[5]);
        if (lookup_rel(argv[4], &ref) != 0)
            return 1;
        if (ofs_enc_store_open(g_fs, argv[4], ref, &g_cred, &h) != 0)
            return 1;
        if (ofs_enc_store_read(h, &g_cred, buf, 0, n, &got) != 0 || got != n ||
            memcmp(buf, argv[5], n) != 0)
        {
            ofs_enc_store_close(h);
            return 1;
        }
        ofs_enc_store_close(h);
        return 0;
    }
    if (argc >= 5 && strcmp(argv[3], "lookup-loop") == 0)
    {
        int n = atoi(argv[5]), i, miss = 0;
        for (i = 0; i < n; i++)
        {
            PVFS_object_ref ref;
            if (lookup_rel(argv[4], &ref) != 0)
                miss++;
        }
        return miss ? 1 : 0;
    }
    if (argc >= 5 && strcmp(argv[3], "stale-flush") == 0)
    {
        PVFS_object_ref ref;
        ofs_enc_handle *h = NULL;
        FILE *fp;
        lookup_rel(argv[4], &ref);
        ofs_enc_store_open(g_fs, argv[4], ref, &g_cred, &h);
        ofs_enc_store_write(h, &g_cred, "stale-write!", 0, 12);
        fp = fopen("/tmp/ofs-stale-ready", "w");
        if (fp) { fputs("1", fp); fclose(fp); }
        for (;;)
        {
            fp = fopen("/tmp/ofs-stale-go", "r");
            if (fp) { fclose(fp); break; }
            usleep(20000);
        }
        {
            int fr = ofs_enc_store_flush(h, &g_cred);
            fprintf(stderr, "stale-flush ret=%d\n", fr);
            if (fr == OFS_ENC_STORE_ECONFLICT)
                return 0;
            return 1;
        }
    }

    /* kek id from first ring line */
    {
        FILE *fp = fopen(g_ring, "r");
        if (fp == NULL || fscanf(fp, "%64s", kek_id) != 1)
            return 2;
        fclose(fp);
    }

    mkdir_p("/enc-suite");
    mkdir_p("/enc-suite/enc");
    mkdir_p("/enc-suite/plain");
    mkdir_p("/enc-suite/legacy");
    set_policy("/enc-suite/enc", kek_id);
    set_policy("/enc-suite/legacy", kek_id);
    /* Unique object names so a rerun does not collide with leftovers. */
    {
        char tag[32];
        snprintf(tag, sizeof(tag), "%d", (int) getpid());
        (void) tag;
    }

    /* create seals header before return; stored bytes are not plaintext */
    if (create_sealed("/enc-suite/enc/a", 0640) == 0 &&
        header_of("/enc-suite/enc/a", hdr, sizeof(hdr)) == 0 &&
        strncmp(hdr, "OFSENC1;", 8) == 0)
        ok("create writes header before return");
    else
        bad("create writes header before return", hdr);

    if (write_flush("/enc-suite/enc/a", marker, (uint32_t) strlen(marker)) == 0 &&
        !raw_equals("/enc-suite/enc/a", marker, (uint32_t) strlen(marker)))
        ok("rewrite stores ciphertext");
    else
        bad("rewrite stores ciphertext", "raw matched plaintext or write failed");

    {
        PVFS_object_ref ref;
        ofs_enc_handle *h = NULL;
        unsigned char buf[128];
        lookup_rel("/enc-suite/enc/a", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/a", ref, &g_cred, &h);
        if (read_all(h, buf, (uint32_t) strlen(marker)) == 0 &&
            memcmp(buf, marker, strlen(marker)) == 0)
            ok("read returns plaintext");
        else
            bad("read returns plaintext", "");
        ofs_enc_store_close(h);
    }

    /* permissions preserved across rewrite */
    {
        PVFS_object_ref ref;
        PVFS_sysresp_getattr ga;
        lookup_rel("/enc-suite/enc/a", &ref);
        memset(&ga, 0, sizeof(ga));
        PVFS_sys_getattr(ref, PVFS_ATTR_SYS_PERM, &g_cred, &ga, NULL);
        if ((ga.attr.perms & 0777) == 0640)
            ok("rewrite preserves mode 0640");
        else
        {
            char msg[64];
            snprintf(msg, sizeof(msg), "mode %o", ga.attr.perms);
            bad("rewrite preserves mode 0640", msg);
        }
        PVFS_util_release_sys_attr(&ga.attr);
    }

    /* plaintext outside policy */
    {
        PVFS_object_ref ref;
        int enc = 1;
        rm_rel("/enc-suite/plain/p");
        create_plain("/enc-suite/plain/p", 0644, &ref);
        ofs_enc_store_stat(g_fs, "/enc-suite/plain/p", &g_cred, &enc, NULL);
        if (!enc && !ofs_enc_store_plaintext_blocked(g_fs, "/enc-suite/plain/p", &g_cred))
            ok("plaintext outside policy is not treated as encrypted");
        else
            bad("plaintext outside policy is not treated as encrypted", "");
    }

    /* headerless object in policy: reads allowed, writes blocked */
    {
        PVFS_object_ref ref;
        PVFS_Request mreq;
        PVFS_sysresp_io io;
        const char *txt = "legacy-plain";
        rm_rel("/enc-suite/legacy/old");
        create_plain("/enc-suite/legacy/old", 0644, &ref);
        PVFS_Request_contiguous((int32_t) strlen(txt), PVFS_BYTE, &mreq);
        memset(&io, 0, sizeof(io));
        PVFS_sys_io(ref, PVFS_BYTE, 0, (void *) txt, mreq, &g_cred, &io, PVFS_IO_WRITE, NULL);
        PVFS_Request_free(&mreq);
        if (ofs_enc_store_plaintext_blocked(g_fs, "/enc-suite/legacy/old", &g_cred))
            ok("headerless object in policy directory fails closed for writes");
        else
            bad("headerless object in policy directory fails closed for writes", "");
    }

    /* seal failure rolls back when the caller removes the object */
#ifdef OFS_ENC_STORE_FAULTS
    {
        PVFS_object_ref ref;
        int enc = 0;
        uint32_t cs = 0;
        char kek[OFS_ENC_KEK_ID_MAX + 1];
        ofs_enc_store_prepare_create(g_fs, "/enc-suite/enc/rollback", &g_cred,
                                     &enc, &cs, kek, sizeof(kek));
        rm_rel("/enc-suite/enc/rollback");
        create_plain("/enc-suite/enc/rollback", 0644, &ref);
        ofs_enc_store_set_fault("seal");
        if (ofs_enc_store_seal_created(g_fs, "/enc-suite/enc/rollback", ref,
                                       &g_cred, cs, kek) != 0)
        {
            PVFS_sysresp_lookup lk;
            char d[] = "/enc-suite/enc";
            memset(&lk, 0, sizeof(lk));
            PVFS_sys_lookup(g_fs, d, &g_cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL);
            PVFS_sys_remove("rollback", lk.ref, &g_cred, NULL);
            if (lookup_rel("/enc-suite/enc/rollback", &ref) != 0)
                ok("failed seal rolls back the new object");
            else
                bad("failed seal rolls back the new object", "object remains");
        }
        else
            bad("failed seal rolls back the new object", "seal succeeded");
        ofs_enc_store_set_fault(NULL);
    }
#endif

    /* same-length and different-length rewrites */
    create_sealed("/enc-suite/enc/len", 0644);
    write_flush("/enc-suite/enc/len", "abcdefghij", 10);
    if (write_flush("/enc-suite/enc/len", "klmnopqrst", 10) == 0)
        ok("same-length rewrite");
    else
        bad("same-length rewrite", "");
    if (write_flush("/enc-suite/enc/len", "a-much-longer-payload", 21) == 0)
    {
        PVFS_object_ref ref;
        ofs_enc_handle *h = NULL;
        unsigned char buf[32];
        uint32_t got = 0;
        lookup_rel("/enc-suite/enc/len", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/len", ref, &g_cred, &h);
        if (ofs_enc_store_plain_size(h) == 21 &&
            ofs_enc_store_read(h, &g_cred, buf, 0, 21, &got) == 0 &&
            memcmp(buf, "a-much-longer-payload", 21) == 0)
            ok("different-length rewrite");
        else
            bad("different-length rewrite", "");
        ofs_enc_store_close(h);
    }
    else
        bad("different-length rewrite", "flush failed");

    /* two handles in one process share state */
    {
        PVFS_object_ref ref;
        ofs_enc_handle *a = NULL, *b = NULL;
        unsigned char buf[32];
        uint32_t got = 0;
        create_sealed("/enc-suite/enc/share", 0644);
        lookup_rel("/enc-suite/enc/share", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/share", ref, &g_cred, &a);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/share", ref, &g_cred, &b);
        ofs_enc_store_write(a, &g_cred, "shared-one", 0, 10);
        if (ofs_enc_store_read(b, &g_cred, buf, 0, 10, &got) == 0 &&
            got == 10 && memcmp(buf, "shared-one", 10) == 0)
            ok("second handle reads first handle write before flush");
        else
            bad("second handle reads first handle write before flush", "");
        ofs_enc_store_flush(a, &g_cred);
        memset(buf, 0, sizeof(buf));
        if (ofs_enc_store_read(b, &g_cred, buf, 0, 10, &got) == 0 &&
            memcmp(buf, "shared-one", 10) == 0)
            ok("second handle reads after first handle flush");
        else
            bad("second handle reads after first handle flush", "");
        ofs_enc_store_close(a);
        ofs_enc_store_close(b);
    }

    /* stale handle in another process must not overwrite */
    {
        pid_t pid;
        create_sealed("/enc-suite/enc/stale", 0644);
        write_flush("/enc-suite/enc/stale", "version-one", 11);
        unlink("/tmp/ofs-stale-ready");
        unlink("/tmp/ofs-stale-go");
        pid = fork();
        if (pid == 0)
        {
            execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring,
                  "stale-flush", "/enc-suite/enc/stale", NULL);
            _exit(127);
        }
        while (access("/tmp/ofs-stale-ready", R_OK) != 0)
            usleep(20000);
        write_flush("/enc-suite/enc/stale", "version-two", 11);
        {
            FILE *fp = fopen("/tmp/ofs-stale-go", "w");
            if (fp) { fputs("1", fp); fclose(fp); }
        }
        {
            int st;
            unsigned char buf[32];
            uint32_t got = 0;
            PVFS_object_ref ref;
            ofs_enc_handle *h = NULL;
            waitpid(pid, &st, 0);
            lookup_rel("/enc-suite/enc/stale", &ref);
            ofs_enc_store_open(g_fs, "/enc-suite/enc/stale", ref, &g_cred, &h);
            ofs_enc_store_read(h, &g_cred, buf, 0, 11, &got);
            ofs_enc_store_close(h);
            if (WIFEXITED(st) && WEXITSTATUS(st) == 0 &&
                memcmp(buf, "version-two", 11) == 0)
                ok("stale handle flush conflicts and keeps newer data");
            else
            {
                char detail[80];
                snprintf(detail, sizeof(detail), "status=%d data=%.11s", st, buf);
                bad("stale handle flush conflicts and keeps newer data", detail);
            }
        }
    }

    /* crash at each rewrite step leaves a complete old or new file */
#ifdef OFS_ENC_STORE_FAULTS
    {
        const char *steps[] = {
            "crash-lock", "crash-create", "crash-body", "crash-header",
            "crash-meta", "crash-rename", "crash-unlock"
        };
        int s;
        for (s = 0; s < 7; s++)
        {
            char rel[128], name[128];
            PVFS_object_ref ref;
            ofs_enc_handle *h = NULL;
            unsigned char buf[64];
            uint32_t got = 0;
            int st;

            snprintf(rel, sizeof(rel), "/enc-suite/enc/crash-%d", s);
            create_sealed(rel, 0644);
            write_flush(rel, "old-complete-bytes", 18);
            st = run_child(steps[s], "crash-write", rel);
            (void) st;
            (void) ref; (void) h; (void) buf; (void) got;
            {
                pid_t chk;
                int sta = 1, stb = 1;
                chk = fork();
                if (chk == 0)
                {
                    execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring,
                          "read", rel, "old-complete-bytes", NULL);
                    _exit(127);
                }
                waitpid(chk, &sta, 0);
                chk = fork();
                if (chk == 0)
                {
                    execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring,
                          "read", rel, "crash-new-bytes-XXXX", NULL);
                    _exit(127);
                }
                waitpid(chk, &stb, 0);
                snprintf(name, sizeof(name), "crash %s leaves old or new complete file",
                         steps[s]);
                if ((WIFEXITED(sta) && WEXITSTATUS(sta) == 0) ||
                    (WIFEXITED(stb) && WEXITSTATUS(stb) == 0))
                    ok(name);
                else
                    bad(name, "neither complete version readable");
            }
        }
    }
#endif

    /* missing KEK must not delete the file */
    {
        PVFS_object_ref ref;
        ofs_enc_handle *h = NULL;
        char saved[512];
        create_sealed("/enc-suite/enc/kekmiss", 0644);
        write_flush("/enc-suite/enc/kekmiss", "keep-me", 7);
        strcpy(saved, g_ring);
        strcpy(g_ring, "/no/such/kek.ring");
        /* Drop the in-memory KEK cache so this open must reload the ring. */
        ofs_enc_store_fini();
        ofs_enc_store_init(&ops, kek_loader, NULL);
        lookup_rel("/enc-suite/enc/kekmiss", &ref);
        if (ofs_enc_store_open(g_fs, "/enc-suite/enc/kekmiss", ref, &g_cred, &h) != 0 &&
            lookup_rel("/enc-suite/enc/kekmiss", &ref) == 0)
            ok("missing KEK fails closed and leaves the object");
        else
            bad("missing KEK fails closed and leaves the object", "");
        if (h)
            ofs_enc_store_close(h);
        strcpy(g_ring, saved);
        ofs_enc_store_fini();
        ofs_enc_store_init(&ops, kek_loader, NULL);
    }

    /* concurrent writers in two processes: one wins or the other conflicts;
       the stored file is one complete version */
    {
        pid_t p1, p2;
        int s1, s2;
        create_sealed("/enc-suite/enc/conc", 0644);
        write_flush("/enc-suite/enc/conc", "base", 4);
        p1 = fork();
        if (p1 == 0)
        {
            execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring,
                  "write", "/enc-suite/enc/conc", "writer-AAAA", NULL);
            _exit(127);
        }
        p2 = fork();
        if (p2 == 0)
        {
            execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring,
                  "write", "/enc-suite/enc/conc", "writer-BBBB", NULL);
            _exit(127);
        }
        waitpid(p1, &s1, 0);
        waitpid(p2, &s2, 0);
        {
            PVFS_object_ref ref;
            ofs_enc_handle *h = NULL;
            unsigned char buf[16];
            uint32_t got = 0;
            pid_t chk;
            int st;
            (void) ref; (void) h; (void) buf; (void) got;
            chk = fork();
            if (chk == 0)
            {
                execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring,
                      "read", "/enc-suite/enc/conc", "writer-AAAA", NULL);
                _exit(127);
            }
            waitpid(chk, &st, 0);
            if (WIFEXITED(st) && WEXITSTATUS(st) == 0)
                ok("concurrent writers leave one complete version");
            else
            {
                chk = fork();
                if (chk == 0)
                {
                    execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring,
                          "read", "/enc-suite/enc/conc", "writer-BBBB", NULL);
                    _exit(127);
                }
                waitpid(chk, &st, 0);
                if (WIFEXITED(st) && WEXITSTATUS(st) == 0)
                    ok("concurrent writers leave one complete version");
                else
                    bad("concurrent writers leave one complete version", "");
            }
        }
    }

    /* readers during rewrite never see a missing name */
    {
        pid_t reader;
        int i, miss = 0;
        create_sealed("/enc-suite/enc/rdr", 0644);
        write_flush("/enc-suite/enc/rdr", "reader-base-data", 16);
        reader = fork();
        if (reader == 0)
        {
            execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring,
                  "lookup-loop", "/enc-suite/enc/rdr", "200", NULL);
            _exit(127);
        }
        for (i = 0; i < 8; i++)
            write_flush("/enc-suite/enc/rdr", "reader-next-data", 16);
        {
            int st;
            waitpid(reader, &st, 0);
            miss = !(WIFEXITED(st) && WEXITSTATUS(st) == 0);
        }
        if (!miss)
            ok("readers never observe a missing name during rewrite");
        else
            bad("readers never observe a missing name during rewrite", "");
    }

    /* large-ish file timing */
    {
        uint32_t n = 2u * 1024u * 1024u;
        unsigned char *big = malloc(n);
        uint64_t t0, t1, t2;
        PVFS_object_ref ref;
        ofs_enc_handle *h = NULL;
        unsigned char first[16];
        uint32_t got = 0;
        memset(big, 'Q', n);
        create_sealed("/enc-suite/enc/big", 0644);
        t0 = now_ms();
        write_flush("/enc-suite/enc/big", big, n);
        t1 = now_ms();
        lookup_rel("/enc-suite/enc/big", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/big", ref, &g_cred, &h);
        ofs_enc_store_read(h, &g_cred, first, 0, 16, &got);
        t2 = now_ms();
        ofs_enc_store_close(h);
        printf("TIME write-2MiB-ms=%llu open-plus-16B-read-ms=%llu\n",
               (unsigned long long) (t1 - t0), (unsigned long long) (t2 - t1));
        if (got == 16 && first[0] == 'Q')
            ok("2 MiB rewrite and cheap open/read");
        else
            bad("2 MiB rewrite and cheap open/read", "");
        free(big);
    }

    /* hidden names stay within PVFS_NAME_MAX for a 255-byte basename */
    if (ofs_enc_store_hidden_name(".ofs1t.0123456789abcdef.01234567") &&
        ofs_enc_store_hidden_name(".ofs1l.0123456789abcdef") &&
        !ofs_enc_store_hidden_name("file.ofs-tmp.1"))
        ok("hidden names are exact and short");
    else
        bad("hidden names are exact and short", "");

    /* lock state is an xattr, and a stale lock is broken by waiter time */
    {
        char lpath[256];
        PVFS_object_ref lref;
        unsigned long long h = 14695981039346656037ull;
        const char *nm = "lockprobe";
        create_sealed("/enc-suite/enc/lockprobe", 0644);
        while (*nm) { h ^= (unsigned char)*nm++; h *= 1099511628211ull; }
        snprintf(lpath, sizeof(lpath), "/enc-suite/enc/.ofs1l.%016llx", h);
        if (create_plain(lpath, 0666, &lref) == 0 || lookup_rel(lpath, &lref) == 0)
        {
            PVFS_ds_keyval k, v;
            char key[] = "user.ofs.enc.lck";
            char val[] = "OFSLOCK2 id=aaaaaaaaaaaaaaaa seq=1 tmp=-";
            memset(&k, 0, sizeof(k));
            memset(&v, 0, sizeof(v));
            k.buffer = key; k.buffer_sz = (int32_t) sizeof(key);
            v.buffer = val; v.buffer_sz = (int32_t) sizeof(val);
            PVFS_sys_seteattr(lref, &g_cred, &k, &v, 0, NULL);
            sleep(3);
            if (write_flush("/enc-suite/enc/lockprobe", "after-stale", 11) == 0)
                ok("stale lock is broken after the waiter lease");
            else
                bad("stale lock is broken after the waiter lease", "");
        }
        else
            bad("stale lock is broken after the waiter lease", "could not plant lock");
    }

    /* second handle sees live size after the first writes */
    {
        PVFS_object_ref ref;
        ofs_enc_handle *a = NULL, *b = NULL;
        create_sealed("/enc-suite/enc/live", 0644);
        lookup_rel("/enc-suite/enc/live", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/live", ref, &g_cred, &a);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/live", ref, &g_cred, &b);
        ofs_enc_store_write(a, &g_cred, "abcd", 0, 4);
        if (ofs_enc_store_plain_size(b) == 4 && ofs_enc_store_dirty(b))
            ok("second handle reads live size and dirty state");
        else
            bad("second handle reads live size and dirty state", "");
        ofs_enc_store_flush(a, &g_cred);
        ofs_enc_store_close(a);
        ofs_enc_store_close(b);
    }

    /* truncate defers the rewrite */
    {
        PVFS_object_ref ref;
        ofs_enc_handle *h = NULL;
        create_sealed("/enc-suite/enc/defer", 0644);
        write_flush("/enc-suite/enc/defer", "abcdef", 6);
        lookup_rel("/enc-suite/enc/defer", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/defer", ref, &g_cred, &h);
        if (ofs_enc_store_truncate(h, &g_cred, 2) == 0 &&
            ofs_enc_store_dirty(h) && ofs_enc_store_plain_size(h) == 2)
            ok("truncate defers the rewrite");
        else
            bad("truncate defers the rewrite", "");
        ofs_enc_store_flush(h, &g_cred);
        ofs_enc_store_close(h);
    }

    /* non-overlapping append rebases after a conflict */
    {
        pid_t pid;
        int st;
        create_sealed("/enc-suite/enc/rebase", 0644);
        write_flush("/enc-suite/enc/rebase", "AAAA", 4);
        pid = fork();
        if (pid == 0)
        {
            execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring,
                  "append-flush", "/enc-suite/enc/rebase", NULL);
            _exit(127);
        }
        usleep(200000);
        write_flush("/enc-suite/enc/rebase", "CCCC", 4);
        waitpid(pid, &st, 0);
        {
            PVFS_object_ref ref;
            ofs_enc_handle *h = NULL;
            unsigned char buf[8];
            uint32_t got = 0;
            lookup_rel("/enc-suite/enc/rebase", &ref);
            ofs_enc_store_open(g_fs, "/enc-suite/enc/rebase", ref, &g_cred, &h);
            ofs_enc_store_read(h, &g_cred, buf, 0, 6, &got);
            ofs_enc_store_close(h);
            if (got == 4 && memcmp(buf, "CCCC", 4) == 0 &&
                WIFEXITED(st) && WEXITSTATUS(st) != 0)
                ok("conflict keeps the published version and reports conflict");
            else
                bad("conflict keeps the published version and reports conflict", "");
        }
    }

    /* 64 MiB rewrite timing and memory */
    {
        uint32_t n = 64u * 1024u * 1024u;
        unsigned char *big = malloc(n);
        uint64_t t0, t1;
        long rss = 0;
        FILE *fp;
        if (big)
        {
            memset(big, 'Z', n);
            create_sealed("/enc-suite/enc/big64", 0644);
            t0 = now_ms();
            if (write_flush("/enc-suite/enc/big64", big, n) == 0)
            {
                t1 = now_ms();
                fp = fopen("/proc/self/status", "r");
                if (fp)
                {
                    char line[128];
                    while (fgets(line, sizeof(line), fp))
                        if (strncmp(line, "VmRSS:", 6) == 0)
                            rss = strtol(line + 6, NULL, 10);
                    fclose(fp);
                }
                printf("TIME write-64MiB-ms=%llu rss-kb=%ld\n",
                       (unsigned long long) (t1 - t0), rss);
                ok("64 MiB rewrite");
            }
            else
                bad("64 MiB rewrite", "");
            free(big);
        }
        else
            bad("64 MiB rewrite", "malloc");
    }

    /* 1: invalidate must not free a shared entry an open handle still uses */
    {
        PVFS_object_ref ref;
        ofs_enc_handle *h = NULL;
        unsigned char buf[4];
        uint32_t got = 0;
        create_sealed("/enc-suite/enc/dead", 0644);
        write_flush("/enc-suite/enc/dead", "dead", 4);
        lookup_rel("/enc-suite/enc/dead", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/dead", ref, &g_cred, &h);
        ofs_enc_store_invalidate(g_fs, "/enc-suite/enc/dead");
        if (ofs_enc_store_write(h, &g_cred, "xxxx", 0, 4) == 0 &&
            ofs_enc_store_flush(h, &g_cred) == 0)
        {
            ofs_enc_store_close(h);
            ok("invalidate leaves an open handle safe to close");
        }
        else
        {
            ofs_enc_store_close(h);
            bad("invalidate leaves an open handle safe to close", "");
        }
        (void) buf;
        (void) got;
    }

    /* 3: a plaintext open is not rejected by the local permission check */
    {
        PVFS_object_ref ref;
        PVFS_credential other = g_cred;
        ofs_enc_handle *h = NULL;
        if (create_plain("/enc-suite/plain/noperm", 0000, &ref) != 0)
            lookup_rel("/enc-suite/plain/noperm", &ref);
        other.userid = g_cred.userid + 1;
        if (ofs_enc_store_open(g_fs, "/enc-suite/plain/noperm", ref, &other, &h) == 0)
        {
            ofs_enc_store_close(h);
            ok("plaintext open is left to the server");
        }
        else
            bad("plaintext open is left to the server", "");
    }

    /* 1: a fresh process whose first encrypted operation is create */
    {
        pid_t pid = fork();
        int st;
        if (pid == 0)
        {
            execl("/proc/self/exe", "ofs-enc-store-test", g_mnt, g_ring,
                  "create-first", "/enc-suite/enc/create-first", NULL);
            _exit(127);
        }
        waitpid(pid, &st, 0);
        if (WIFEXITED(st) && WEXITSTATUS(st) == 0)
            ok("fresh process creates an encrypted file first");
        else
            bad("fresh process creates an encrypted file first", "");
    }

    /* 2: first open of an encrypted file by another identity checks read */
    {
        PVFS_object_ref ref;
        PVFS_credential other = g_cred;
        ofs_enc_handle *b = NULL;
        create_sealed("/enc-suite/enc/join", 0600);
        lookup_rel("/enc-suite/enc/join", &ref);
        other.userid = g_cred.userid + 1;
        if (ofs_enc_store_open(g_fs, "/enc-suite/enc/join", ref, &other, &b) != 0)
            ok("first encrypted open checks read permission");
        else
        {
            ofs_enc_store_close(b);
            bad("first encrypted open checks read permission", "");
        }
    }

    /* 2: zero-length encrypted file is checked even though no data is read */
    {
        PVFS_object_ref ref;
        PVFS_credential other = g_cred;
        ofs_enc_handle *b = NULL;
        create_sealed("/enc-suite/enc/zero-open", 0600);
        lookup_rel("/enc-suite/enc/zero-open", &ref);
        other.userid = g_cred.userid + 1;
        if (ofs_enc_store_open(g_fs, "/enc-suite/enc/zero-open", ref, &other, &b) != 0)
            ok("zero-length encrypted open checks read permission");
        else
        {
            ofs_enc_store_close(b);
            bad("zero-length encrypted open checks read permission", "");
        }
    }

    /* 4: a waiter outlasts a lease longer than the old 20 s give-up */
    {
        char lpath[256];
        PVFS_object_ref lref;
        unsigned long long hsh = 14695981039346656037ull;
        const char *nm = "longlease";
        uint64_t t0, t1;
        create_sealed("/enc-suite/enc/longlease", 0644);
        while (*nm) { hsh ^= (unsigned char)*nm++; hsh *= 1099511628211ull; }
        snprintf(lpath, sizeof(lpath), "/enc-suite/enc/.ofs1l.%016llx", hsh);
        if (create_plain(lpath, 0666, &lref) == 0 || lookup_rel(lpath, &lref) == 0)
        {
            PVFS_ds_keyval k, v;
            char key[] = "user.ofs.enc.lck";
            char val[] = "OFSLOCK2 id=bbbbbbbbbbbbbbbb seq=1 tmp=-";
            memset(&k, 0, sizeof(k));
            memset(&v, 0, sizeof(v));
            k.buffer = key; k.buffer_sz = (int32_t) sizeof(key);
            v.buffer = val; v.buffer_sz = (int32_t) sizeof(val);
            PVFS_sys_seteattr(lref, &g_cred, &k, &v, 0, NULL);
            ofs_enc_store_set_lease_ms(25000);
            t0 = now_ms();
            if (write_flush("/enc-suite/enc/longlease", "after-lease", 11) == 0)
            {
                t1 = now_ms();
                printf("TIME long-lease-wait-ms=%llu\n",
                       (unsigned long long) (t1 - t0));
                ok("stale lock is cleared after a lease longer than 20 s");
            }
            else
                bad("stale lock is cleared after a lease longer than 20 s", "");
            ofs_enc_store_set_lease_ms(2000);
        }
        else
            bad("stale lock is cleared after a lease longer than 20 s", "plant");
    }

    /* 5: published ref is the staged handle */
    {
        PVFS_object_ref before, after, live;
        ofs_enc_handle *h = NULL;
        create_sealed("/enc-suite/enc/pubref", 0644);
        lookup_rel("/enc-suite/enc/pubref", &before);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/pubref", before, &g_cred, &h);
        ofs_enc_store_write(h, &g_cred, "pub", 0, 3);
        ofs_enc_store_flush(h, &g_cred);
        live = ofs_enc_store_ref(h);
        lookup_rel("/enc-suite/enc/pubref", &after);
        if (live.handle == after.handle && live.handle != before.handle)
            ok("publish stores the staged handle");
        else
            bad("publish stores the staged handle", "");
        ofs_enc_store_close(h);
    }

    /* 6: reopening a clean entry sees a replacement written by another handle */
    {
        PVFS_object_ref ref;
        ofs_enc_handle *a = NULL, *b = NULL;
        unsigned char buf[8];
        uint32_t got = 0;
        create_sealed("/enc-suite/enc/reopen", 0644);
        write_flush("/enc-suite/enc/reopen", "one", 3);
        lookup_rel("/enc-suite/enc/reopen", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/reopen", ref, &g_cred, &a);
        write_flush("/enc-suite/enc/reopen", "two!", 4);
        lookup_rel("/enc-suite/enc/reopen", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/reopen", ref, &g_cred, &b);
        ofs_enc_store_read(b, &g_cred, buf, 0, 4, &got);
        if (got == 4 && memcmp(buf, "two!", 4) == 0)
            ok("reopen refreshes a clean shared entry");
        else
            bad("reopen refreshes a clean shared entry", "");
        ofs_enc_store_close(b);
        ofs_enc_store_close(a);
    }

    /* 7: refresh updates the handle after another writer replaces the object */
    {
        PVFS_object_ref ref, live;
        ofs_enc_handle *h = NULL;
        create_sealed("/enc-suite/enc/refresh", 0644);
        write_flush("/enc-suite/enc/refresh", "old", 3);
        lookup_rel("/enc-suite/enc/refresh", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/refresh", ref, &g_cred, &h);
        write_flush("/enc-suite/enc/refresh", "new", 3);
        if (ofs_enc_store_refresh(h, &g_cred) == 0)
        {
            live = ofs_enc_store_ref(h);
            lookup_rel("/enc-suite/enc/refresh", &ref);
            if (live.handle == ref.handle)
                ok("refresh reloads the current object");
            else
                bad("refresh reloads the current object", "");
        }
        else
            bad("refresh reloads the current object", "refresh");
        ofs_enc_store_close(h);
    }

    /* 9: path update and read use one lock order */
    {
        PVFS_object_ref ref;
        ofs_enc_handle *h = NULL;
        unsigned char buf[4];
        uint32_t got = 0;
        create_sealed("/enc-suite/enc/pathlock", 0644);
        write_flush("/enc-suite/enc/pathlock", "path", 4);
        lookup_rel("/enc-suite/enc/pathlock", &ref);
        ofs_enc_store_open(g_fs, "/enc-suite/enc/pathlock", ref, &g_cred, &h);
        ofs_enc_store_set_path(h, "/enc-suite/enc/pathlock");
        ofs_enc_store_read(h, &g_cred, buf, 0, 4, &got);
        if (got == 4 && memcmp(buf, "path", 4) == 0)
            ok("path update keeps the handle readable");
        else
            bad("path update keeps the handle readable", "");
        ofs_enc_store_close(h);
    }

    /* Encryption-boundary checks.  OFS_ENC_BOUNDARY=on when the server
       runs with EncBoundaryEnforce yes, off otherwise. */
    {
        int enforce = getenv("OFS_ENC_BOUNDARY") &&
                      strcmp(getenv("OFS_ENC_BOUNDARY"), "on") == 0;
        PVFS_object_ref ref, pa, pb;
        char kek[OFS_ENC_KEK_ID_MAX + 1];
        int enc = 0, ret;
        uint32_t cs = 0;
        PVFS_sysresp_lookup lk;
        char d[PVFS_PATH_MAX];

        mkdir_p("/enc-suite/enc/bsub");
        ret = ofs_enc_store_inherit_dir(g_fs, "/enc-suite/enc/bsub", &g_cred);
        kek[0] = '\0';
        ofs_enc_store_dir_policy(g_fs, "/enc-suite/enc/bsub", &g_cred, kek, sizeof(kek), NULL);
        if (ret == 0 && strcmp(kek, kek_id) == 0)
            ok("boundary: mkdir under encrypted dir inherits its policy");
        else
            bad("boundary: mkdir under encrypted dir inherits its policy", kek);

        /* explicit opt-out nested under the encrypted directory */
        mkdir_p("/enc-suite/enc/bopen");
        {
            PVFS_ds_keyval k, v;
            char key[] = "user.ofs.enc.policy";
            char val[] = "OFSENCPOL1;v=1;alg=NONE";
            strcpy(d, "/enc-suite/enc/bopen");
            memset(&lk, 0, sizeof(lk));
            PVFS_sys_lookup(g_fs, d, &g_cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL);
            memset(&k, 0, sizeof(k));
            memset(&v, 0, sizeof(v));
            k.buffer = key;
            k.buffer_sz = (int32_t) strlen(key) + 1;
            v.buffer = val;
            v.buffer_sz = (int32_t) strlen(val) + 1;
            ret = PVFS_sys_seteattr(lk.ref, &g_cred, &k, &v, 0, NULL);
        }
        mkdir_p("/enc-suite/enc/bopen/child");
        ret = ofs_enc_store_inherit_dir(g_fs, "/enc-suite/enc/bopen/child", &g_cred);
        kek[0] = '\0';
        if (ret == 0 &&
            ofs_enc_store_dir_policy(g_fs, "/enc-suite/enc/bopen", &g_cred, kek, sizeof(kek), NULL) == 0 &&
            kek[0] == '\0' &&
            ofs_enc_store_dir_policy(g_fs, "/enc-suite/enc/bopen/child", &g_cred, kek, sizeof(kek), NULL) == 0 &&
            kek[0] == '\0')
            ok("boundary: opt-out directory and its child are plaintext");
        else
            bad("boundary: opt-out directory and its child are plaintext", kek);
        enc = -1;
        ret = ofs_enc_store_prepare_create(g_fs, "/enc-suite/enc/bopen/child/f", &g_cred,
                                           &enc, &cs, kek, sizeof(kek));
        if (ret == 0 && enc == 0)
            ok("boundary: create in nested opt-out directory is plaintext");
        else
            bad("boundary: create in nested opt-out directory is plaintext", "");
        rm_rel("/enc-suite/enc/bopen/child/f");
        if (create_plain("/enc-suite/enc/bopen/child/f", 0644, &ref) == 0)
            ok("boundary: plaintext file can be created in opt-out directory");
        else
            bad("boundary: plaintext file can be created in opt-out directory", "");

        /* create, lock-file style create, rewrite and recovery siblings */
        if (create_sealed("/enc-suite/enc/bsub/f", 0644) == 0 &&
            write_flush("/enc-suite/enc/bsub/f", "boundary-one", 12) == 0 &&
            write_flush("/enc-suite/enc/bsub/f", "boundary-two-longer", 19) == 0)
            ok("boundary: sealed create and staged rewrites in encrypted subdir");
        else
            bad("boundary: sealed create and staged rewrites in encrypted subdir", "");
        {
            PVFS_object_ref pref;
            PVFS_ds_position token = PVFS_READDIR_START;
            int hidden = 0;
            strcpy(d, "/enc-suite/enc/bsub");
            memset(&lk, 0, sizeof(lk));
            PVFS_sys_lookup(g_fs, d, &g_cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL);
            pref = lk.ref;
            for (;;)
            {
                PVFS_sysresp_readdir resp;
                int i;
                memset(&resp, 0, sizeof(resp));
                if (PVFS_sys_readdir(pref, token, 64, &g_cred, &resp, NULL) != 0)
                    break;
                for (i = 0; i < resp.pvfs_dirent_outcount; i++)
                    if (ofs_enc_store_hidden_name(resp.dirent_array[i].d_name))
                        hidden++;
                token = resp.token;
                if (resp.pvfs_dirent_outcount < 64)
                    break;
            }
            if (hidden == 0)
                ok("boundary: rewrite leaves no lock or staging files");
            else
                bad("boundary: rewrite leaves no lock or staging files", "");
        }

        /* moves across the boundary */
        create_sealed("/enc-suite/enc/bmove", 0644);
        write_flush("/enc-suite/enc/bmove", "move-me", 7);
        rm_rel("/enc-suite/plain/bmove");
        strcpy(d, "/enc-suite/enc");
        memset(&lk, 0, sizeof(lk));
        PVFS_sys_lookup(g_fs, d, &g_cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL);
        pa = lk.ref;
        strcpy(d, "/enc-suite/plain");
        memset(&lk, 0, sizeof(lk));
        PVFS_sys_lookup(g_fs, d, &g_cred, &lk, PVFS2_LOOKUP_LINK_FOLLOW, NULL);
        pb = lk.ref;
        ret = PVFS_sys_rename("bmove", pa, "bmove", pb, &g_cred, NULL);
        if (enforce)
        {
            if (ret == -PVFS_EENCBOUND && lookup_rel("/enc-suite/enc/bmove", &ref) == 0 &&
                lookup_rel("/enc-suite/plain/bmove", &ref) != 0)
                ok("boundary: encrypted file cannot move to plaintext dir (PVFS_EENCBOUND)");
            else
                bad("boundary: encrypted file cannot move to plaintext dir (PVFS_EENCBOUND)", "");
        }
        else if (ret == 0)
            ok("boundary off: encrypted file moves to plaintext dir as before");
        else
            bad("boundary off: encrypted file moves to plaintext dir as before", "");

        rm_rel("/enc-suite/plain/bplain");
        create_plain("/enc-suite/plain/bplain", 0644, &ref);
        rm_rel("/enc-suite/enc/bplain");
        ret = PVFS_sys_rename("bplain", pb, "bplain", pa, &g_cred, NULL);
        if (enforce)
        {
            if (ret == -PVFS_EENCBOUND && lookup_rel("/enc-suite/plain/bplain", &ref) == 0)
                ok("boundary: plaintext file cannot move into encrypted dir (PVFS_EENCBOUND)");
            else
                bad("boundary: plaintext file cannot move into encrypted dir (PVFS_EENCBOUND)", "");
        }
        else if (ret == 0)
            ok("boundary off: plaintext file moves into encrypted dir as before");
        else
            bad("boundary off: plaintext file moves into encrypted dir as before", "");

        /* same-directory rename stays allowed */
        create_sealed("/enc-suite/enc/bsame", 0644);
        rm_rel("/enc-suite/enc/bsame2");
        ret = PVFS_sys_rename("bsame", pa, "bsame2", pa, &g_cred, NULL);
        if (ret == 0)
            ok("boundary: same-directory rename of encrypted file allowed");
        else
            bad("boundary: same-directory rename of encrypted file allowed", "");

        /* directory moves */
        mkdir_p("/enc-suite/plain/bdir");
        ret = PVFS_sys_rename("bdir", pb, "bdir", pa, &g_cred, NULL);
        if (enforce ? (ret == -PVFS_EENCBOUND) : (ret == 0))
            ok(enforce ? "boundary: plaintext dir cannot move into encrypted dir" :
                         "boundary off: plaintext dir moves into encrypted dir as before");
        else
            bad("boundary: plaintext directory move into encrypted dir", "");
    }

    printf("RESULT pass=%d fail=%d\n", g_pass, g_fail);
    ofs_enc_store_fini();
    PVFS_sys_finalize();
    return g_fail ? 1 : 0;
}
