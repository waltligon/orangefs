/*
 * (C) 2026 Omnibond Systems, LLC.  See COPYING in top-level directory.
 *
 * In-process vs pvfs2-gencred credential signing (key mode):
 *   1. equivalence: with a deterministic (Ed25519) client key, a credential
 *      signed in-process encodes byte-for-byte identical to the one
 *      pvfs2-gencred returns for the same second;
 *   2. latency of PVFS_util_gen_credential, PVFS2_FORCE_GENCRED_EXEC=1 vs
 *      in-process;
 *   3. fresh-credential metadata op against a live server: new credential
 *      + getattr of the root, both paths.
 * usage: inproc-sign-bench <iterations> [--live]
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <sys/time.h>

#define __PINT_REQPROTO_ENCODE_FUNCS_C
#include "pvfs2-config.h"
#include "pvfs2.h"
#include "pvfs2-util.h"
#include "src/proto/pvfs2-req-proto.h"
#include "security-util.h"

static double now_us(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1e6 + ts.tv_nsec / 1e3;
}

static int cmpd(const void *a, const void *b)
{
    double x = *(const double *) a, y = *(const double *) b;
    return x < y ? -1 : x > y;
}

static void report(const char *label, double *v, int n)
{
    double s = 0;
    int i;
    for (i = 0; i < n; i++) s += v[i];
    qsort(v, n, sizeof(double), cmpd);
    printf("  %-34s n=%d mean=%8.1f us  p50=%8.1f us  p99=%8.1f us\n",
           label, n, s / n, v[n / 2], v[(int) (n * 0.99)]);
}

static size_t enc(PVFS_credential *c, char *buf, size_t n)
{
    char *p = buf;
    memset(buf, 0, n);
    encode_PVFS_credential(&p, c);
    return (size_t) (p - buf);
}

static int gen(int exec, PVFS_credential *c)
{
    if (exec) setenv("PVFS2_FORCE_GENCRED_EXEC", "1", 1);
    else unsetenv("PVFS2_FORCE_GENCRED_EXEC");
    memset(c, 0, sizeof(*c));
    return PVFS_util_gen_credential(NULL, NULL, 0, NULL, NULL, c);
}

int main(int argc, char **argv)
{
    int n = argc > 1 ? atoi(argv[1]) : 200, live = argc > 2, i, m, ok = 0;
    static char ba[sizeof(PVFS_credential) + extra_size_PVFS_credential];
    static char bb[sizeof(PVFS_credential) + extra_size_PVFS_credential];
    PVFS_credential a, b;
    double *t = malloc(sizeof(double) * n);
    int fails = 0;

    if (live && PVFS_util_init_defaults() < 0)
    {
        fprintf(stderr, "init failed\n");
        return 2;
    }

    /* 1. equivalence (and again after an in-place key rotation, which the
          in-process key cache must notice) */
again:
    ok = 0;
    for (i = 0; i < 50 && !ok; i++)
    {
        size_t la, lb;
        if (gen(0, &a) || gen(1, &b))
        {
            printf("FAIL credential generation\n");
            return 1;
        }
        if (a.timeout == b.timeout)
        {
            la = enc(&a, ba, sizeof(ba));
            lb = enc(&b, bb, sizeof(bb));
            printf("  in-process vs exec: uid %u/%u groups %u/%u issuer "
                   "%s/%s sig %u/%u bytes, encoded %zu/%zu bytes\n",
                   a.userid, b.userid, a.num_groups, b.num_groups,
                   a.issuer, b.issuer, a.sig_size, b.sig_size, la, lb);
            if (la == lb && memcmp(ba, bb, la) == 0)
            {
                printf("PASS in-process credential is byte-identical to "
                       "pvfs2-gencred output (%zu bytes)\n", la);
                ok = 1;
            }
            else
            {
                printf("DIFF encoded credentials differ (expected only for "
                       "randomized signature algorithms)\n");
                ok = 2;
            }
        }
        PINT_cleanup_credential(&a);
        PINT_cleanup_credential(&b);
    }
    if (!ok)
    {
        printf("FAIL no same-second pair\n");
        fails++;
    }
    if (getenv("ISB_ROTATE_SRC") && getenv("ISB_ROTATE_DST"))
    {
        if (rename(getenv("ISB_ROTATE_SRC"), getenv("ISB_ROTATE_DST")) != 0)
        {
            printf("FAIL rotate\n");
            return 1;
        }
        unsetenv("ISB_ROTATE_SRC");
        printf("  client key rotated in place; re-checking\n");
        goto again;
    }
    if (getenv("ISB_EQUIV_ONLY"))
    {
        return fails ? 1 : 0;
    }

    /* 2. latency */
    for (m = 1; m >= 0; m--)
    {
        for (i = 0; i < n; i++)
        {
            double t0 = now_us();
            if (gen(m, &a)) { printf("FAIL gen\n"); return 1; }
            t[i] = now_us() - t0;
            PINT_cleanup_credential(&a);
        }
        report(m ? "gen_credential (exec pvfs2-gencred)" :
                   "gen_credential (in-process)", t, n);
    }

    /* 3. live: fresh credential + getattr(root) */
    if (live)
    {
        const PVFS_util_tab *tab = PVFS_util_parse_pvfstab(NULL);
        PVFS_fs_id fs = tab->mntent_array[0].fs_id;
        PVFS_sysresp_lookup lk;
        PVFS_sysresp_getattr ga;
        for (m = 1; m >= 0; m--)
        {
            for (i = 0; i < n; i++)
            {
                double t0 = now_us();
                int r;
                gen(m, &a);
                memset(&lk, 0, sizeof(lk));
                r = PVFS_sys_lookup(fs, "/", &a, &lk,
                                    PVFS2_LOOKUP_LINK_NO_FOLLOW, NULL);
                if (r == 0)
                    r = PVFS_sys_getattr(lk.ref, PVFS_ATTR_SYS_ALL_NOHINT,
                                         &a, &ga, NULL);
                t[i] = now_us() - t0;
                PINT_cleanup_credential(&a);
                if (r) { PVFS_perror("live op", r); fails++; break; }
            }
            if (i == n)
                report(m ? "fresh cred + lookup/getattr (exec)" :
                           "fresh cred + lookup/getattr (in-proc)", t, n);
        }
        PVFS_sys_finalize();
    }
    free(t);
    return fails ? 1 : 0;
}
