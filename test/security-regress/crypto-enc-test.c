/*
 * (C) 2026 Omnibond Systems, LLC.  See COPYING in top-level directory.
 *
 * Unit tests for the optional client-side object encryption module
 * (pint-crypto-enc.c, format OFS-ENC-v1).  Stand-alone: OpenSSL only.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <openssl/rand.h>
#include "pint-crypto-enc.h"

static int pass, fail;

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
#define CHECK(c, msg) do { if (c) { pass++; } else { fail++; \
    printf("FAIL %s:%d %s\n", __FILE__, __LINE__, msg); } } while (0)

/* encrypt a whole buffer into disk layout; returns malloc'd buffer */
static unsigned char *enc_all(PINT_enc_ctx *c, const unsigned char *pt,
                              uint64_t ps)
{
    uint64_t n = PINT_enc_chunk_count(ps), i;
    unsigned char *d = malloc(PINT_enc_disk_size(ps) + 1);
    for (i = 0; i < n; i++)
    {
        uint32_t l = PINT_enc_chunk_plain_len(ps, i);
        if (PINT_enc_encrypt_chunk(c, i, pt + i * OFS_ENC_CHUNK_SIZE, l,
                                   d + i * OFS_ENC_DISK_CHUNK) != 0)
        {
            free(d);
            return NULL;
        }
    }
    return d;
}

/* decrypt plaintext range [off,off+len) from the disk image */
static int dec_range(PINT_enc_ctx *c, const unsigned char *disk,
                     uint64_t off, uint64_t len, unsigned char *out)
{
    uint64_t first, nch, doff, dlen, i;
    unsigned char buf[OFS_ENC_CHUNK_SIZE];
    int r = PINT_enc_range(c->plaintext_size, off, len, &first, &nch,
                           &doff, &dlen);
    uint64_t pos = off, w = 0;
    if (r) return r;
    for (i = first; i < first + nch; i++)
    {
        uint32_t pl = PINT_enc_chunk_plain_len(c->plaintext_size, i);
        uint64_t cstart = i * (uint64_t) OFS_ENC_CHUNK_SIZE, s, e;
        r = PINT_enc_decrypt_chunk(c, i, disk + i * OFS_ENC_DISK_CHUNK,
                                   pl + OFS_ENC_TAG_LEN, buf);
        if (r) return r;
        s = pos - cstart;
        e = (off + len < cstart + pl ? off + len : cstart + pl) - cstart;
        memcpy(out + w, buf + s, e - s);
        w += e - s; pos += e - s;
    }
    return w == len ? 0 : -99;
}

int main(void)
{
    unsigned char kek[32], kek2[32], oid[16], oid2[16];
    unsigned char *pt, *disk, *out;
    PINT_enc_ctx c, d;
    PINT_enc_header h, h2;
    char hb[OFS_ENC_HDR_MAX], kid[OFS_ENC_KEK_ID_MAX + 1];
    size_t hl = 0;
    uint64_t ps = 5 * 65536 + 12345, first, nch, doff, dlen;
    static const uint64_t sizes[] = { 0, 1, 65535, 65536, 65537,
                                      3 * 65536, 3 * 65536 + 1 };
    size_t si;
    int i, r;

    RAND_bytes(kek, 32); RAND_bytes(kek2, 32);
    PINT_enc_oid_from_handle(7, 0x1122334455667788ULL, oid);
    PINT_enc_oid_from_handle(7, 0x1122334455667789ULL, oid2);
    CHECK(oid[0] == 7 && oid[4] == 0x88 && oid[11] == 0x11 && oid[15] == 0,
          "2.x object id layout (u32 fsid | u64 handle | u32 0, LE)");

    /* sizes and range math */
    CHECK(PINT_enc_disk_size(0) == 0, "disk size 0");
    CHECK(PINT_enc_disk_size(1) == 17, "disk size 1");
    CHECK(PINT_enc_disk_size(65536) == 65552, "disk size 1 chunk");
    CHECK(PINT_enc_disk_size(65537) == 65552 + 17, "disk size 1 chunk + 1");
    CHECK(PINT_enc_range(ps, 65536 * 2 + 5, 10, &first, &nch, &doff, &dlen)
          == 0 && first == 2 && nch == 1 && doff == 2 * 65552 &&
          dlen == 65552, "O(1) range math, mid-chunk");
    CHECK(PINT_enc_range(ps, 65530, 20, &first, &nch, &doff, &dlen) == 0 &&
          first == 0 && nch == 2 && doff == 0, "range spanning boundary");
    CHECK(PINT_enc_range(ps, ps - 1, 1, &first, &nch, &doff, &dlen) == 0 &&
          first == 5 && dlen == 12345 + 16, "range on final short chunk");
    CHECK(PINT_enc_range(ps, ps, 1, &first, &nch, &doff, &dlen) ==
          OFS_ENC_ERR_RANGE, "range past EOF rejected");

    PINT_enc_kek_default_id(kek, kid);
    CHECK(strlen(kid) == 18 && kid[0] == 'k' && kid[1] == '-',
          "default kek id");
    CHECK(!PINT_enc_kek_id_valid("bad id") && !PINT_enc_kek_id_valid("") &&
          PINT_enc_kek_id_valid("org-a/kek-2026.1"), "kek id charset");

    /* round trip at boundary sizes */
    for (si = 0; si < sizeof(sizes) / sizeof(sizes[0]); si++)
    {
        uint64_t s = sizes[si];
        unsigned char *p = malloc(s + 1), *o = malloc(s + 1), *dk;
        RAND_bytes(p, (int) s + 1);
        r = PINT_enc_ctx_create(&c, oid, s, kek, kid, &h);
        dk = enc_all(&c, p, s);
        CHECK(r == 0 && dk != NULL, "create + encrypt");
        r = PINT_enc_header_encode(&h, hb, sizeof(hb), &hl);
        CHECK(r == 0 && PINT_enc_header_decode(hb, hl, &h2) == 0 &&
              PINT_enc_ctx_open(&d, oid, kek, &h2) == 0, "header round trip");
        CHECK(dk && dec_range(&d, dk, 0, s, o) == 0 && memcmp(p, o, s) == 0,
              "full round trip at boundary size");
        PINT_enc_ctx_cleanse(&c); PINT_enc_ctx_cleanse(&d);
        free(p); free(o); free(dk);
    }

    /* multi-chunk object */
    pt = malloc(ps); out = malloc(ps);
    RAND_bytes(pt, (int) ps);
    CHECK(PINT_enc_ctx_create(&c, oid, ps, kek, kid, &h) == 0, "create");
    disk = enc_all(&c, pt, ps);
    CHECK(disk != NULL, "encrypt 6 chunks");
    CHECK(PINT_enc_header_encode(&h, hb, sizeof(hb), &hl) == 0 &&
          hl < 256, "header well under the 8192-byte xattr limit");
    printf("   header (%zu bytes): %s\n", hl, hb);
    CHECK(strstr(hb, "ps=340025;") != NULL && strstr(hb, kid) != NULL,
          "header holds size and kek id");
    CHECK(find_bytes(hb, hl, c.dek, 32) == NULL, "header never holds the DEK");
    CHECK(find_bytes(disk, PINT_enc_disk_size(ps), pt, 64) == NULL &&
          find_bytes(disk, PINT_enc_disk_size(ps), pt + 65536 * 3, 64) == NULL,
          "disk image is ciphertext, not plaintext");
    CHECK(PINT_enc_ctx_open(&d, oid, kek, &h) == 0, "open");
    CHECK(dec_range(&d, disk, 0, ps, out) == 0 && !memcmp(out, pt, ps),
          "multi-chunk round trip");
    {
        static const uint64_t offs[][2] = {
            {0, 1}, {65535, 2}, {65536, 65536}, {65530, 65536 * 2},
            {100000, 7}, {131071, 1}, {340024, 1}, {200000, 140025},
            {12345, 300000}, {65536 * 5, 12345} };
        int ok = 1;
        for (i = 0; i < (int) (sizeof(offs) / sizeof(offs[0])); i++)
        {
            memset(out, 0, ps);
            if (dec_range(&d, disk, offs[i][0], offs[i][1], out) ||
                memcmp(out, pt + offs[i][0], offs[i][1]))
            {
                ok = 0;
                printf("   range %llu+%llu failed\n",
                       (unsigned long long) offs[i][0],
                       (unsigned long long) offs[i][1]);
            }
        }
        CHECK(ok, "10 arbitrary byte-range reads (mid-chunk, boundaries, "
              "final chunk)");
    }
    /* deterministic nonce: same DEK/object/index gives same ciphertext */
    {
        unsigned char a[65552];
        CHECK(PINT_enc_encrypt_chunk(&c, 2, pt + 2 * 65536, 65536, a) == 0 &&
              !memcmp(a, disk + 2 * 65552, 65552),
              "nonce derivation deterministic per (DEK, object, chunk)");
    }
    /* fresh DEK per write: same plaintext, new ciphertext */
    {
        PINT_enc_ctx c3; PINT_enc_header h3; unsigned char *d3;
        PINT_enc_ctx_create(&c3, oid, ps, kek, kid, &h3);
        d3 = enc_all(&c3, pt, ps);
        CHECK(d3 && memcmp(d3, disk, 65552) != 0 &&
              memcmp(h3.wrapped_dek, h.wrapped_dek, 48) != 0,
              "rewrite uses a fresh DEK (no nonce reuse)");
        PINT_enc_ctx_cleanse(&c3); free(d3);
    }

    /* single-bit tamper in ciphertext */
    for (i = 0; i < 3; i++)
    {
        uint64_t pos = (i == 0) ? 3 : (i == 1) ? 65552 + 40000 : 5 * 65552 + 12345 + 3;
        disk[pos] ^= 0x01;
        r = dec_range(&d, disk, 0, ps, out);
        CHECK(r == OFS_ENC_ERR_AUTH, i == 2 ? "tag bit flip rejected" :
              "ciphertext single-bit flip rejected");
        disk[pos] ^= 0x01;
    }
    CHECK(dec_range(&d, disk, 0, ps, out) == 0, "untampered still decrypts");
    /* chunk swap */
    {
        unsigned char *tmp = malloc(65552);
        memcpy(tmp, disk + 65552, 65552);
        memcpy(disk + 65552, disk + 2 * 65552, 65552);
        memcpy(disk + 2 * 65552, tmp, 65552);
        CHECK(dec_range(&d, disk, 65536, 65536, out) == OFS_ENC_ERR_AUTH &&
              dec_range(&d, disk, 2 * 65536, 10, out) == OFS_ENC_ERR_AUTH,
              "chunk swap rejected");
        memcpy(disk + 2 * 65552, disk + 65552, 65552);
        memcpy(disk + 65552, tmp, 65552);
        free(tmp);
    }
    /* truncation: drop final chunk and pretend the object is shorter */
    {
        PINT_enc_header ht = h; PINT_enc_ctx ct;
        ht.plaintext_size = 5 * 65536;
        CHECK(PINT_enc_ctx_open(&ct, oid, kek, &ht) == OFS_ENC_ERR_KEK,
              "header size edit (truncation) rejected by DEK wrap");
        PINT_enc_ctx_cleanse(&ct);
        CHECK(PINT_enc_decrypt_chunk(&d, 5, disk + 5 * 65552, 1000 + 16,
                                     out) == OFS_ENC_ERR_AUTH,
              "short final chunk rejected");
    }
    /* wrong object id: header moved to / ciphertext copied to object 2 */
    CHECK(PINT_enc_ctx_open(&c, oid2, kek, &h) == OFS_ENC_ERR_KEK,
          "wrong object id rejected at DEK unwrap");
    {
        /* even with the right DEK, chunks are bound to the object */
        PINT_enc_ctx x = d;
        memcpy(x.oid, oid2, 16);
        CHECK(PINT_enc_decrypt_chunk(&x, 0, disk, 65552, out) != 0,
              "wrong object id rejected per chunk");
        PINT_enc_ctx_cleanse(&x);
    }
    /* wrong KEK */
    CHECK(PINT_enc_ctx_open(&c, oid, kek2, &h) == OFS_ENC_ERR_KEK,
          "wrong KEK rejected");
    /* header tamper */
    {
        PINT_enc_header ht = h; PINT_enc_ctx ct;
        strcpy(ht.kek_id, "other-kek");
        CHECK(PINT_enc_ctx_open(&ct, oid, kek, &ht) == OFS_ENC_ERR_KEK,
              "kek id edit rejected");
        ht = h; ht.wrapped_dek[5] ^= 0x80;
        CHECK(PINT_enc_ctx_open(&ct, oid, kek, &ht) == OFS_ENC_ERR_KEK,
              "wrapped DEK bit flip rejected");
    }
    /* malformed headers */
    {
        char bad[OFS_ENC_HDR_MAX];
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
        {
            char *cs;
            strcpy(bad, hb); cs = strstr(bad, "cs=65536"); cs[3] = '3';
            CHECK(PINT_enc_header_decode(bad, strlen(bad), &h2) ==
                  OFS_ENC_ERR_FORMAT, "non-64KiB chunk size rejected");
        }
    }
    /* encrypt API misuse */
    CHECK(PINT_enc_encrypt_chunk(&c, 0, pt, 100, disk) != 0,
          "encrypt on a failed/cleansed context rejected");
    {
        PINT_enc_ctx e; PINT_enc_header he; unsigned char t[65552];
        PINT_enc_ctx_create(&e, oid, ps, kek, kid, &he);
        CHECK(PINT_enc_encrypt_chunk(&e, 0, pt, 100, t) == OFS_ENC_ERR_RANGE,
              "wrong chunk length rejected");
        CHECK(PINT_enc_encrypt_chunk(&e, 6, pt, 1, t) == OFS_ENC_ERR_RANGE,
              "chunk index past EOF rejected");
        PINT_enc_ctx_cleanse(&e);
        CHECK(e.ready == 0 && e.dek[0] == 0 && e.dek[31] == 0,
              "cleanse wipes key state");
    }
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

        CHECK(PINT_enc_policy_init(&p, "org-a/project-x") == 0 &&
              PINT_enc_policy_encode(&p, pb, sizeof(pb), &pl) == 0 &&
              strcmp(pb, "OFSENCPOL1;v=1;alg=A256GCM;cs=65536;"
                     "kek=org-a/project-x") == 0, "policy canonical encoding");
        CHECK(PINT_enc_policy_decode(pb, pl, &q) == 0 &&
              PINT_enc_policy_valid(&q) &&
              strcmp(q.kek_id, "org-a/project-x") == 0 &&
              q.chunk_size == 65536, "policy round trip");
        CHECK(PINT_enc_policy_decode(pb, pl + 1, &q) == 0,
              "policy trailing NUL tolerated");
        CHECK(PINT_enc_policy_init(&p, "bad id") == OFS_ENC_ERR_ARG,
              "policy with invalid kek id refused");
        {
            static const char *bad[] = {
                "OFSENCPOL1;v=2;alg=A256GCM;cs=65536;kek=a",
                "OFSENCPOL1;v=1;alg=A128GCM;cs=65536;kek=a",
                "OFSENCPOL1;v=1;alg=A256GCM;cs=4096;kek=a",
                "OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=",
                "OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=a;x=1",
                "OFSENCPOL1;v=1;alg=A256GCM;cs=65536;kek=a b",
                "OFSENC1;v=1;alg=A256GCM;cs=65536;kek=a",
                "ofsencpol1;v=1;alg=A256GCM;cs=65536;kek=a" };
            int nb = 0;
            for (i = 0; i < 8; i++)
                nb += PINT_enc_policy_decode(bad[i], strlen(bad[i]), &q) ==
                      OFS_ENC_ERR_FORMAT;
            CHECK(nb == 8, "8 malformed/non-canonical policies rejected");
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
    PINT_enc_ctx_cleanse(&d);
    free(pt); free(out); free(disk);
    printf("crypto-enc-test: %d passed, %d failed\n", pass, fail);
    return fail ? 1 : 0;
}
