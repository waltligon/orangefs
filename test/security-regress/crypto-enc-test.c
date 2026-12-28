/*
 * (C) 2026 Omnibond Systems, LLC.  See COPYING in top-level directory.
 *
 * Unit tests for the optional client-side object encryption module
 * (pint-crypto-enc.c, format OFS-ENC-v1).  Stand-alone: OpenSSL only;
 * builds with gcc, clang and MSVC.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <openssl/rand.h>
#include "pint-crypto-enc.h"

static int pass, fail;
#define CHECK(c, msg) do { if (c) { pass++; } else { fail++; \
    printf("FAIL %s:%d %s\n", __FILE__, __LINE__, msg); } } while (0)

/* portable memmem (MSVC has none) */
static const void *find_bytes(const void *h, size_t hl, const void *n,
                              size_t nl)
{
    const unsigned char *p = h;
    size_t i;
    if (nl == 0 || nl > hl) return NULL;
    for (i = 0; i + nl <= hl; i++)
        if (p[i] == *(const unsigned char *) n && !memcmp(p + i, n, nl))
            return p + i;
    return NULL;
}

/* encrypt a whole buffer into disk layout; returns malloc'd buffer */
static unsigned char *enc_all(PINT_enc_ctx *c, const unsigned char *pt,
                              uint64_t ps)
{
    uint32_t cs = c->chunk_size;
    uint64_t n = PINT_enc_chunk_count(ps, cs), i;
    unsigned char *d = malloc((size_t) PINT_enc_disk_size(ps, cs) + 1);
    for (i = 0; i < n; i++)
    {
        uint32_t l = PINT_enc_chunk_plain_len(ps, cs, i);
        if (PINT_enc_encrypt_chunk(c, i, pt + i * cs, l,
                                   d + i * ((uint64_t) cs + 16)) != 0)
        {
            free(d);
            return NULL;
        }
    }
    return d;
}

/* decrypt plaintext range [off,off+len) from the disk image using only the
   disk extent PINT_enc_range reports */
static int dec_range(PINT_enc_ctx *c, const unsigned char *disk,
                     uint64_t off, uint64_t len, unsigned char *out)
{
    uint32_t cs = c->chunk_size;
    uint64_t first, nch, doff, dlen, i, pos = off, w = 0, used = 0;
    unsigned char *buf = malloc(cs);
    int r = PINT_enc_range(c->plaintext_size, cs, off, len, &first, &nch,
                           &doff, &dlen);
    if (r) { free(buf); return r; }
    for (i = first; i < first + nch; i++)
    {
        uint32_t pl = PINT_enc_chunk_plain_len(c->plaintext_size, cs, i);
        uint64_t cstart = i * (uint64_t) cs, s, e;
        r = PINT_enc_decrypt_chunk(c, i, disk + doff + used,
                                   pl + OFS_ENC_TAG_LEN, buf);
        if (r) { free(buf); return r; }
        used += pl + OFS_ENC_TAG_LEN;
        s = pos - cstart;
        e = (off + len < cstart + pl ? off + len : cstart + pl) - cstart;
        memcpy(out + w, buf + s, (size_t) (e - s));
        w += e - s; pos += e - s;
    }
    free(buf);
    if (used != dlen) return -98;
    return w == len ? 0 : -99;
}

static unsigned char kek[32], kek2[32], oid[16], oid2[16];
static char kid[OFS_ENC_KEK_ID_MAX + 1];

/* the full encrypt/decrypt/tamper suite for one chunk size */
static void suite(uint32_t cs)
{
    char msg[160], hb[OFS_ENC_HDR_MAX];
    uint64_t ps = 5 * (uint64_t) cs + 12345 % cs, dc = (uint64_t) cs + 16;
    uint64_t sizes[7], si, first, nch, doff, dlen;
    unsigned char *pt, *disk, *out;
    PINT_enc_ctx c, d;
    PINT_enc_header h, h2;
    size_t hl = 0;
    int i, r, f0 = fail;

    sizes[0] = 0; sizes[1] = 1; sizes[2] = cs - 1; sizes[3] = cs;
    sizes[4] = (uint64_t) cs + 1; sizes[5] = 3 * (uint64_t) cs;
    sizes[6] = 3 * (uint64_t) cs + 1;

    CHECK(PINT_enc_disk_size(cs, cs) == dc &&
          PINT_enc_disk_size((uint64_t) cs + 1, cs) == dc + 17 &&
          PINT_enc_disk_size(0, cs) == 0, "disk size math");
    CHECK(PINT_enc_range(ps, cs, 2 * (uint64_t) cs + 5, 10, &first, &nch,
                         &doff, &dlen) == 0 && first == 2 && nch == 1 &&
          doff == 2 * dc && dlen == dc, "O(1) range math, mid-chunk");
    CHECK(PINT_enc_range(ps, cs, ps - 1, 1, &first, &nch, &doff, &dlen) == 0
          && first == 5 && dlen == ps - 5 * (uint64_t) cs + 16,
          "range on final short chunk");
    CHECK(PINT_enc_range(ps, cs, ps, 1, &first, &nch, &doff, &dlen) ==
          OFS_ENC_ERR_RANGE, "range past EOF rejected");

    for (si = 0; si < 7; si++)
    {
        uint64_t s = sizes[si];
        unsigned char *p = malloc((size_t) s + 1), *o = malloc((size_t) s + 1);
        unsigned char *dk;
        RAND_bytes(p, (int) s + 1);
        r = PINT_enc_ctx_create(&c, oid, s, cs, kek, kid, &h);
        dk = enc_all(&c, p, s);
        CHECK(r == 0 && dk != NULL, "create + encrypt");
        r = PINT_enc_header_encode(&h, hb, sizeof(hb), &hl);
        CHECK(r == 0 && PINT_enc_header_decode(hb, hl, &h2) == 0 &&
              h2.chunk_size == cs &&
              PINT_enc_ctx_open(&d, oid, kek, &h2) == 0, "header round trip");
        CHECK(dk && dec_range(&d, dk, 0, s, o) == 0 &&
              memcmp(p, o, (size_t) s) == 0, "round trip at boundary size");
        PINT_enc_ctx_cleanse(&c); PINT_enc_ctx_cleanse(&d);
        free(p); free(o); free(dk);
    }

    pt = malloc((size_t) ps); out = malloc((size_t) ps);
    RAND_bytes(pt, (int) ps);
    CHECK(PINT_enc_ctx_create(&c, oid, ps, cs, kek, kid, &h) == 0, "create");
    disk = enc_all(&c, pt, ps);
    CHECK(disk != NULL, "encrypt 6 chunks");
    CHECK(PINT_enc_header_encode(&h, hb, sizeof(hb), &hl) == 0 && hl < 256,
          "header well under the 8192-byte xattr limit");
    snprintf(msg, sizeof(msg), ";cs=%u;ps=%llu;", (unsigned) cs,
             (unsigned long long) ps);
    CHECK(strstr(hb, msg) != NULL, "header holds chunk size and size");
    CHECK(find_bytes(hb, hl, c.dek, 32) == NULL, "header never holds the DEK");
    CHECK(find_bytes(disk, (size_t) PINT_enc_disk_size(ps, cs), pt, 64) ==
          NULL && find_bytes(disk, (size_t) PINT_enc_disk_size(ps, cs),
                             pt + 3 * (uint64_t) cs, 64) == NULL,
          "disk image is ciphertext");
    CHECK(PINT_enc_ctx_open(&d, oid, kek, &h) == 0, "open");
    CHECK(dec_range(&d, disk, 0, ps, out) == 0 &&
          !memcmp(out, pt, (size_t) ps), "multi-chunk round trip");
    {
        uint64_t offs[10][2];
        int ok = 1;
        offs[0][0] = 0;            offs[0][1] = 1;
        offs[1][0] = cs - 1;       offs[1][1] = 2;
        offs[2][0] = cs;           offs[2][1] = cs;
        offs[3][0] = cs - 6;       offs[3][1] = 2 * (uint64_t) cs;
        offs[4][0] = cs + cs / 2;  offs[4][1] = 7;
        offs[5][0] = 2 * (uint64_t) cs - 1; offs[5][1] = 1;
        offs[6][0] = ps - 1;       offs[6][1] = 1;
        offs[7][0] = 3 * (uint64_t) cs + 77; offs[7][1] = ps - (3 * (uint64_t) cs + 77);
        offs[8][0] = 12345 % cs;   offs[8][1] = 4 * (uint64_t) cs;
        offs[9][0] = 5 * (uint64_t) cs; offs[9][1] = ps - 5 * (uint64_t) cs;
        for (i = 0; i < 10; i++)
        {
            memset(out, 0, (size_t) ps);
            if (dec_range(&d, disk, offs[i][0], offs[i][1], out) ||
                memcmp(out, pt + offs[i][0], (size_t) offs[i][1]))
                ok = 0;
        }
        CHECK(ok, "10 byte-range reads (mid-chunk, boundaries, final)");
    }
    {
        unsigned char *a = malloc((size_t) dc);
        CHECK(PINT_enc_encrypt_chunk(&c, 2, pt + 2 * (uint64_t) cs, cs, a) == 0
              && !memcmp(a, disk + 2 * dc, (size_t) dc),
              "nonce derivation deterministic per (DEK, object, chunk)");
        free(a);
    }
    for (i = 0; i < 3; i++)
    {
        uint64_t pos = (i == 0) ? 3 : (i == 1) ? dc + cs / 3 :
                       5 * dc + (ps - 5 * (uint64_t) cs) + 3;
        disk[pos] ^= 0x01;
        CHECK(dec_range(&d, disk, 0, ps, out) == OFS_ENC_ERR_AUTH,
              i == 2 ? "tag bit flip rejected" : "ciphertext bit flip rejected");
        disk[pos] ^= 0x01;
    }
    {
        unsigned char *tmp = malloc((size_t) dc);
        memcpy(tmp, disk + dc, (size_t) dc);
        memcpy(disk + dc, disk + 2 * dc, (size_t) dc);
        memcpy(disk + 2 * dc, tmp, (size_t) dc);
        CHECK(dec_range(&d, disk, cs, cs, out) == OFS_ENC_ERR_AUTH,
              "chunk swap rejected");
        memcpy(disk + 2 * dc, disk + dc, (size_t) dc);
        memcpy(disk + dc, tmp, (size_t) dc);
        free(tmp);
    }
    {
        PINT_enc_header ht = h; PINT_enc_ctx ct;
        ht.plaintext_size = 5 * (uint64_t) cs;
        CHECK(PINT_enc_ctx_open(&ct, oid, kek, &ht) == OFS_ENC_ERR_KEK,
              "header size edit (truncation) rejected");
        ht = h; ht.chunk_size = cs == 65520 ? 65536 : 65520;
        CHECK(PINT_enc_ctx_open(&ct, oid, kek, &ht) == OFS_ENC_ERR_KEK,
              "header chunk-size edit rejected");
        PINT_enc_ctx_cleanse(&ct);
    }
    CHECK(PINT_enc_ctx_open(&c, oid2, kek, &h) == OFS_ENC_ERR_KEK,
          "wrong object id rejected at DEK unwrap");
    {
        PINT_enc_ctx x = d;
        memcpy(x.oid, oid2, 16);
        CHECK(PINT_enc_decrypt_chunk(&x, 0, disk, cs + 16, out) != 0,
              "wrong object id rejected per chunk");
        x = d; x.chunk_size = cs == 65520 ? 65536 : 65520;
        CHECK(PINT_enc_decrypt_chunk(&x, 0, disk, cs + 16, out) != 0,
              "chunk decrypted under another chunk size rejected");
        PINT_enc_ctx_cleanse(&x);
    }
    CHECK(PINT_enc_ctx_open(&c, oid, kek2, &h) == OFS_ENC_ERR_KEK,
          "wrong KEK rejected");
    PINT_enc_ctx_cleanse(&d);
    free(pt); free(out); free(disk);
    printf("   cs=%-8u on-disk chunk=%-8u %s\n", (unsigned) cs,
           (unsigned) (cs + 16), fail == f0 ? "ok" : "FAILED");
}

int main(void)
{
    char hb[OFS_ENC_HDR_MAX];
    size_t hl = 0;
    PINT_enc_ctx c;
    PINT_enc_header h, h2;
    int i;

    RAND_bytes(kek, 32); RAND_bytes(kek2, 32);
    PINT_enc_oid_from_handle(7, 0x1122334455667788ULL, oid);
    PINT_enc_oid_from_handle(7, 0x1122334455667789ULL, oid2);
    CHECK(oid[0] == 7 && oid[4] == 0x88 && oid[11] == 0x11 && oid[15] == 0,
          "2.x object id layout (u32 fsid | u64 handle | u32 0, LE)");
    PINT_enc_kek_default_id(kek, kid);
    CHECK(strlen(kid) == 18 && kid[0] == 'k' && kid[1] == '-',
          "default kek id");
    CHECK(!PINT_enc_kek_id_valid("bad id") && !PINT_enc_kek_id_valid("") &&
          PINT_enc_kek_id_valid("org-a/kek-2026.1"), "kek id charset");

    /* stripe -> chunk size (on-disk chunk = stripe, or an exact divisor) */
    {
        static const struct { unsigned long long stripe, max; unsigned cs; int exact; }
        tbl[] = {
            { 65536ULL, 0, 65520, 1 },            /* 64 KiB default */
            { 262144ULL, 0, 262128, 1 },          /* 256 KiB */
            { 1048576ULL, 0, 1048560, 1 },        /* 1 MiB */
            { 4194304ULL, 0, 1048560, 1 },        /* 4 MiB: 4 sub-chunks */
            { 67108864ULL, 0, 1048560, 1 },       /* 64 MiB: 64 sub-chunks */
            { 4096ULL, 0, 4080, 1 },              /* minimum */
            { 2048ULL, 0, 65520, 0 },             /* below minimum: default */
            { 3145728ULL, 0, 1048560, 1 },        /* 3 MiB = 3 x 1 MiB */
            { 1572864ULL, 0, 786416, 1 },         /* 1.5 MiB -> 2 x 768 KiB */
            { 1048577ULL, 0, 61665, 1 },          /* 17 x 61681 */
            { 1048583ULL, 0, 65520, 0 },          /* prime: no divisor */
            { 4194304ULL, 4194304ULL, 4194288, 1 },   /* cap raised to 4 MiB */
            { 67108864ULL, 16777216ULL, 16777200, 1 },/* cap 16 MiB */
            { 67108864ULL, 33554432ULL, 16777200, 1 },/* cap clamped to 16 MiB */
            { 262144ULL, 65536ULL, 65520, 1 },    /* cap lowered: 4 sub-chunks */
            { 1048583ULL, 32768ULL, 32752, 0 },   /* fallback respects cap */
            { 262144ULL, 1024ULL, 4080, 1 },      /* cap clamped to 4 KiB */
        };
        int ok = 1;
        for (i = 0; i < (int) (sizeof(tbl) / sizeof(tbl[0])); i++)
        {
            uint32_t got = PINT_enc_stripe_to_chunk(tbl[i].stripe, tbl[i].max);
            uint64_t od = (uint64_t) got + 16;
            if (got != tbl[i].cs ||
                (tbl[i].exact && tbl[i].stripe >= 4096 &&
                 tbl[i].stripe % od != 0))
            {
                ok = 0;
                printf("   stripe %llu max %llu -> %u (want %u)\n",
                       tbl[i].stripe, tbl[i].max, (unsigned) got, tbl[i].cs);
            }
        }
        CHECK(ok, "stripe_to_chunk: 64K/256K/1M/4M/64M/min/fallback/caps");
        CHECK(PINT_enc_stripe_to_chunk(4194304ULL, 0) + 16 == 1048576 &&
              4194304ULL / (PINT_enc_stripe_to_chunk(4194304ULL, 0) + 16)
              == 4, "4 MiB stripe = exactly 4 encrypted sub-chunks");
        CHECK(67108864ULL / (PINT_enc_stripe_to_chunk(67108864ULL, 0) + 16)
              == 64, "64 MiB stripe = exactly 64 encrypted sub-chunks");
    }
    /* dist_params parsing */
    {
        uint64_t s = 0;
        const char *p1 = "strip_size:262144";
        const char *p2 = "foo:1,strip_size:1048576,bar:2";
        CHECK(PINT_enc_stripe_from_dist_params(p1, strlen(p1) + 1, &s) == 0
              && s == 262144, "dist_params strip_size");
        CHECK(PINT_enc_stripe_from_dist_params(p2, strlen(p2), &s) == 0 &&
              s == 1048576, "dist_params among other params");
        CHECK(PINT_enc_stripe_from_dist_params("strip_size:", 11, &s) != 0 &&
              PINT_enc_stripe_from_dist_params("other:5", 7, &s) != 0 &&
              PINT_enc_stripe_from_dist_params("strip_size:12x", 14, &s) != 0,
              "dist_params without a valid strip_size");
    }
    CHECK(PINT_enc_chunk_size_valid(4080) && PINT_enc_chunk_size_valid(65520)
          && PINT_enc_chunk_size_valid(16777200) &&
          !PINT_enc_chunk_size_valid(4079) &&
          !PINT_enc_chunk_size_valid(16777201), "chunk size bounds");
    CHECK(PINT_ENC_DEFAULT_CHUNK_SIZE == 65520, "default chunk size 65520");

    /* full suite at several chunk sizes, including the defaults for 64 KiB
       and 256 KiB stripes */
    suite(65520);
    suite(262128);
    suite(65536);
    suite(4080);
    suite(1048560);

    /* header encodings */
    CHECK(PINT_enc_ctx_create(&c, oid, 1000, 65520, kek, kid, &h) == 0 &&
          PINT_enc_header_encode(&h, hb, sizeof(hb), &hl) == 0,
          "create small object");
    printf("   header (%u bytes): %s\n", (unsigned) hl, hb);
    {
        char bad[OFS_ENC_HDR_MAX], *p;
        strcpy(bad, hb); bad[0] = 'X';
        CHECK(PINT_enc_header_decode(bad, strlen(bad), &h2) ==
              OFS_ENC_ERR_FORMAT, "bad magic rejected");
        strcpy(bad, hb); strcat(bad, ";x=1");
        CHECK(PINT_enc_header_decode(bad, strlen(bad), &h2) ==
              OFS_ENC_ERR_FORMAT, "unknown field rejected");
        CHECK(PINT_enc_header_decode(hb, hl - 1, &h2) == OFS_ENC_ERR_FORMAT,
              "truncated header rejected");
        CHECK(PINT_enc_header_decode(hb, hl + 1, &h2) == 0,
              "trailing NUL tolerated");
        strcpy(bad, hb); p = strstr(bad, "cs=65520");
        memcpy(p, "cs=00520", 8);
        CHECK(PINT_enc_header_decode(bad, strlen(bad), &h2) ==
              OFS_ENC_ERR_FORMAT, "non-canonical chunk size rejected");
        strcpy(bad, hb); p = strstr(bad, "cs=65520");
        memcpy(p, "cs=1000;", 8);
        CHECK(PINT_enc_header_decode(bad, strlen(bad), &h2) ==
              OFS_ENC_ERR_FORMAT, "chunk size below 4080 rejected");
    }
    {
        PINT_enc_ctx e; PINT_enc_header he; unsigned char t[100];
        unsigned char p[100];
        memset(p, 0, sizeof(p));
        CHECK(PINT_enc_ctx_create(&e, oid, 100, 4000, kek, kid, &he) ==
              OFS_ENC_ERR_ARG, "create with invalid chunk size refused");
        PINT_enc_ctx_create(&e, oid, 100, 65520, kek, kid, &he);
        CHECK(PINT_enc_encrypt_chunk(&e, 0, p, 50, t) == OFS_ENC_ERR_RANGE,
              "wrong chunk length rejected");
        CHECK(PINT_enc_encrypt_chunk(&e, 1, p, 1, t) == OFS_ENC_ERR_RANGE,
              "chunk index past EOF rejected");
        PINT_enc_ctx_cleanse(&e);
        CHECK(e.ready == 0 && e.dek[0] == 0 && e.dek[31] == 0,
              "cleanse wipes key state");
    }
    PINT_enc_ctx_cleanse(&c);

    /* directory encryption policy */
    {
        PINT_enc_policy p, q;
        char pb[OFS_ENC_POLICY_MAX + 1];
        size_t pl = 0;
        unsigned char k3[32];
        FILE *rf;
#ifdef _WIN32
        const char *ring = "ofs-crypto-enc-test.ring";
#else
        const char *ring = "/tmp/ofs-crypto-enc-test.ring";
#endif

        CHECK(PINT_enc_policy_init(&p, "org-a/project-x", 65520) == 0 &&
              PINT_enc_policy_encode(&p, pb, sizeof(pb), &pl) == 0 &&
              strcmp(pb, "OFSENCPOL1;v=1;alg=A256GCM;cs=65520;"
                     "kek=org-a/project-x") == 0, "policy canonical encoding");
        CHECK(PINT_enc_policy_decode(pb, pl, &q) == 0 &&
              PINT_enc_policy_valid(&q) &&
              strcmp(q.kek_id, "org-a/project-x") == 0 &&
              q.chunk_size == 65520, "policy round trip");
        CHECK(PINT_enc_policy_init(&p, "org-a/big", 262128) == 0 &&
              PINT_enc_policy_encode(&p, pb, sizeof(pb), &pl) == 0 &&
              PINT_enc_policy_decode(pb, pl, &q) == 0 &&
              q.chunk_size == 262128, "policy with 256 KiB stripe chunk");
        CHECK(PINT_enc_policy_decode(pb, pl + 1, &q) == 0,
              "policy trailing NUL tolerated");
        CHECK(PINT_enc_policy_init(&p, "bad id", 65520) == OFS_ENC_ERR_ARG &&
              PINT_enc_policy_init(&p, "a", 100) == OFS_ENC_ERR_ARG,
              "policy with invalid kek id or chunk size refused");
        {
            static const char *bad[] = {
                "OFSENCPOL1;v=2;alg=A256GCM;cs=65520;kek=a",
                "OFSENCPOL1;v=1;alg=A128GCM;cs=65520;kek=a",
                "OFSENCPOL1;v=1;alg=A256GCM;cs=4000;kek=a",
                "OFSENCPOL1;v=1;alg=A256GCM;cs=065520;kek=a",
                "OFSENCPOL1;v=1;alg=A256GCM;cs=99999999;kek=a",
                "OFSENCPOL1;v=1;alg=A256GCM;cs=65520;kek=",
                "OFSENCPOL1;v=1;alg=A256GCM;cs=65520;kek=a;x=1",
                "OFSENCPOL1;v=1;alg=A256GCM;cs=65520;kek=a b",
                "OFSENCPOL1;v=1;alg=A256GCM;kek=a",
                "ofsencpol1;v=1;alg=A256GCM;cs=65520;kek=a" };
            int nb = 0, nbad = (int) (sizeof(bad) / sizeof(bad[0]));
            for (i = 0; i < nbad; i++)
                nb += PINT_enc_policy_decode(bad[i], strlen(bad[i]), &q) ==
                      OFS_ENC_ERR_FORMAT;
            CHECK(nb == nbad, "10 malformed/non-canonical policies rejected");
        }
        rf = fopen(ring, "w");
        fprintf(rf, "# org KEK ring\n\norg-a/project-x ");
        for (i = 0; i < 32; i++) fprintf(rf, "%02x", kek[i]);
        fprintf(rf, "\n  org-b/shared\t");
        for (i = 0; i < 32; i++) fprintf(rf, "%02X", kek2[i]);
        fprintf(rf, "\n");
        fclose(rf);
        CHECK(PINT_enc_kek_ring_lookup(ring, "org-a/project-x", k3) == 0 &&
              !memcmp(k3, kek, 32), "ring lookup (first entry)");
        CHECK(PINT_enc_kek_ring_lookup(ring, "org-b/shared", k3) == 0 &&
              !memcmp(k3, kek2, 32), "ring lookup (tabs, upper-case hex)");
        CHECK(PINT_enc_kek_ring_lookup(ring, "org-c/none", k3) ==
              OFS_ENC_ERR_KEK, "ring lookup of unknown kek id fails closed");
        rf = fopen(ring, "a"); fprintf(rf, "org-d/bad 1234\n"); fclose(rf);
        CHECK(PINT_enc_kek_ring_lookup(ring, "org-c/none", k3) ==
              OFS_ENC_ERR_IO, "malformed ring line rejected");
        CHECK(PINT_enc_kek_ring_lookup("/nonexistent/ring", "a", k3) ==
              OFS_ENC_ERR_IO, "missing ring rejected");
        remove(ring);
    }
    printf("crypto-enc-test: %d passed, %d failed\n", pass, fail);
    return fail ? 1 : 0;
}
