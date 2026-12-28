/*
 * Regression tests for the security-structure wire decoders.
 *
 *  1. The hand-written PVFS_certificate / PVFS_capability / PVFS_credential
 *     encoders produce byte-for-byte the same output as the generic
 *     endecode_fields_* macros they replaced (wire compatibility).
 *  2. Valid structures round-trip.
 *  3. Oversized counts, truncated buffers, and unterminated strings are
 *     rejected (PINT_decode_error set) without reading past the buffer.
 *  4. Through the real lebf request decoder (PINT_decode), a valid
 *     GETATTR request decodes and tampered counts (credential groups,
 *     capability handles, hint list) fail with -PVFS_EPROTO.
 *
 * Over-reads are detected by placing each message flush against a
 * PROT_NONE guard page.
 */
#define __PINT_REQPROTO_ENCODE_FUNCS_C
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <unistd.h>
#include <sys/mman.h>

#include "pvfs2-types.h"
#include "pvfs2-req-proto.h"
#include "PINT-reqproto-encode.h"
#include "pint-dist-utils.h"
#include "PINT-reqproto-module.h"

static PVFS_BMI_addr_t test_addr = 0;

static int failures = 0, checks = 0;
#define CHECK(cond, msg) do { checks++; if (!(cond)) { failures++; \
    printf("FAIL: %s (%s:%d)\n", msg, __FILE__, __LINE__); } \
    else printf("ok:   %s\n", msg); } while (0)

/* ---- legacy (macro-generated) encoders for wire comparison ---- */
struct legacy_cert { uint32_t buf_size; PVFS_cert_data buf; };
endecode_fields_1a_struct(legacy_cert, skip4,, uint32_t, buf_size,
                          PVFS_cert_data, buf);
struct legacy_cap {
    char *issuer; PVFS_fs_id fsid; uint32_t sig_size;
    PVFS_signature signature; PVFS_time timeout; uint32_t op_mask;
    uint32_t num_handles; PVFS_handle *handle_array; };
endecode_fields_3a2a_struct(legacy_cap, string, issuer, PVFS_fs_id, fsid,
    skip4,, uint32_t, sig_size, PVFS_signature, signature, PVFS_time,
    timeout, uint32_t, op_mask, uint32_t, num_handles, PVFS_handle,
    handle_array);
struct legacy_cred {
    PVFS_uid userid; uint32_t num_groups; PVFS_gid *group_array;
    char *issuer; PVFS_time timeout; uint32_t sig_size;
    PVFS_signature signature; struct legacy_cert certificate; };
endecode_fields_3a2a1_struct(legacy_cred, skip4,, skip4,, PVFS_uid, userid,
    uint32_t, num_groups, PVFS_gid, group_array, string, issuer, PVFS_time,
    timeout, uint32_t, sig_size, PVFS_signature, signature, legacy_cert,
    certificate);

/* buffer whose end is followed by an inaccessible page */
static char *guarded(size_t len, char **base, size_t *maplen)
{
    long pg = sysconf(_SC_PAGESIZE);
    size_t pages = (len + pg - 1) / pg + 1;
    char *m = mmap(NULL, pages * pg, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) { perror("mmap"); exit(2); }
    mprotect(m + (pages - 1) * pg, pg, PROT_NONE);
    *base = m; *maplen = pages * pg;
    /* keep 8-byte alignment of the start (encoders align absolutely) */
    return m + (pages - 1) * pg - ((len + 7) & ~(size_t) 7);
}

static unsigned char sig[256], certbuf[700];
/* v3: PVFS_handle is a 16-byte PVFS_OID; give every handle distinct upper
 * and lower 64-bit halves so a truncated (8-byte) handle path shows up */
static PVFS_handle handles[5];
static void init_handles(void)
{
    int i, j;
    memset(handles, 0, sizeof(handles));
    for (i = 0; i < 5; i++)
        for (j = 0; j < 16; j++)
            handles[i].u[j] = (unsigned char) (0x10 * (i + 1) + j);
}
static PVFS_gid groups[3] = { 100, 200, 300 };

static void fill_cap(PVFS_capability *c)
{
    memset(c, 0, sizeof(*c));
    c->issuer = "S:server-a"; c->fsid = 0x1234; c->sig_size = sizeof(sig);
    c->signature = sig; c->timeout = 1999999999; c->op_mask = 0x5A5A0007;
    c->num_handles = 5; c->handle_array = handles;
}
static void fill_cred(PVFS_credential *c)
{
    memset(c, 0, sizeof(*c));
    c->userid = 0x11223344; c->num_groups = 3; c->group_array = groups;
    c->issuer = "C:client-host"; c->timeout = 1888888888;
    c->sig_size = sizeof(sig); c->signature = sig;
    c->certificate.buf_size = sizeof(certbuf); c->certificate.buf = certbuf;
}

static void test_wire_identical(void)
{
    char a[16384] __attribute__((aligned(8)));
    char b[16384] __attribute__((aligned(8)));
    char *pa, *pb;
    PVFS_capability cap; struct legacy_cap lcap;
    PVFS_credential cred; struct legacy_cred lcred;
    struct legacy_cert lcert;

    fill_cap(&cap);
    memcpy(&lcap.issuer, &cap.issuer, sizeof(char *));
    lcap.fsid = cap.fsid; lcap.sig_size = cap.sig_size;
    lcap.signature = cap.signature; lcap.timeout = cap.timeout;
    lcap.op_mask = cap.op_mask; lcap.num_handles = cap.num_handles;
    lcap.handle_array = cap.handle_array;
    memset(a, 0xA5, sizeof(a)); memset(b, 0xA5, sizeof(b));
    pa = a; pb = b;
    encode_PVFS_capability(&pa, &cap); encode_legacy_cap(&pb, &lcap);
    CHECK(pa - a == pb - b && memcmp(a, b, sizeof(a)) == 0,
          "capability encoding is byte-identical to the legacy macro");

    fill_cred(&cred);
    lcred.userid = cred.userid; lcred.num_groups = cred.num_groups;
    lcred.group_array = cred.group_array; lcred.issuer = cred.issuer;
    lcred.timeout = cred.timeout; lcred.sig_size = cred.sig_size;
    lcred.signature = cred.signature;
    lcred.certificate.buf_size = cred.certificate.buf_size;
    lcred.certificate.buf = cred.certificate.buf;
    memset(a, 0xA5, sizeof(a)); memset(b, 0xA5, sizeof(b));
    pa = a; pb = b;
    encode_PVFS_credential(&pa, &cred); encode_legacy_cred(&pb, &lcred);
    CHECK(pa - a == pb - b && memcmp(a, b, sizeof(a)) == 0,
          "credential encoding is byte-identical to the legacy macro");

    /* empty issuer / no groups / no cert */
    cred.issuer = ""; cred.num_groups = 0; cred.certificate.buf_size = 0;
    lcred.issuer = ""; lcred.num_groups = 0; lcred.certificate.buf_size = 0;
    memset(a, 0xA5, sizeof(a)); memset(b, 0xA5, sizeof(b));
    pa = a; pb = b;
    encode_PVFS_credential(&pa, &cred); encode_legacy_cred(&pb, &lcred);
    CHECK(pa - a == pb - b && memcmp(a, b, sizeof(a)) == 0,
          "empty-field credential encoding is byte-identical");

    lcert.buf_size = 13; lcert.buf = certbuf;
    memset(a, 0xA5, sizeof(a)); memset(b, 0xA5, sizeof(b));
    pa = a; pb = b;
    cred.certificate.buf_size = 13; cred.certificate.buf = certbuf;
    encode_PVFS_certificate(&pa, &cred.certificate);
    encode_legacy_cert(&pb, &lcert);
    CHECK(pa - a == pb - b && memcmp(a, b, sizeof(a)) == 0,
          "certificate encoding is byte-identical to the legacy macro");
}

#ifndef LEGACY_TREE
/* direct decoder checks need PINT_decode_limit (not in unpatched trees) */
/* encode into a guarded buffer, then decode with the limit set */
static int roundtrip_cred(PVFS_credential *in, PVFS_credential *out,
                          void (*tamper)(char *, size_t), size_t trunc)
{
    char tmp[16384] __attribute__((aligned(8)));
    char *p = tmp, *base, *g, *q; size_t len, ml;
    encode_PVFS_credential(&p, in);
    len = p - tmp;
    if (trunc) len = trunc;
    g = guarded(len, &base, &ml);
    memcpy(g, tmp, len);
    if (tamper) tamper(g, len);
    q = g;
    PINT_decode_limit = g + len; PINT_decode_error = 0;
    decode_PVFS_credential(&q, out);
    PINT_decode_limit = NULL;
    {
        int err = PINT_decode_error;
        if (!err) {  /* keep copies before unmapping */
            out->issuer = strdup(out->issuer);
        }
        munmap(base, ml);
        return err;
    }
}

static void tamper_groups_huge(char *g, size_t len) { uint32_t v = 0x7fffffff; memcpy(g + 12, &v, 4); }
static void tamper_groups_33(char *g, size_t len)   { uint32_t v = 33; memcpy(g + 12, &v, 4); }
static void tamper_issuer_len(char *g, size_t len)  { uint32_t v = 0xfffffff0; memcpy(g + 16 + 16, &v, 4); }
static void tamper_issuer_nul(char *g, size_t len)  { g[16 + 16 + 4 + 13] = 'X'; }
static void tamper_issuer_embedded_nul(char *g, size_t len) { g[16 + 16 + 4 + 3] = '\0'; }

static void test_decode_cred(void)
{
    PVFS_credential in, out; int err;
    fill_cred(&in);
    err = roundtrip_cred(&in, &out, NULL, 0);
    CHECK(!err && out.userid == in.userid && out.num_groups == 3 &&
          !memcmp(out.group_array, groups, sizeof(groups)) &&
          !strcmp(out.issuer, in.issuer) && out.timeout == in.timeout &&
          out.sig_size == in.sig_size && !memcmp(out.signature, sig, sizeof(sig)) &&
          out.certificate.buf_size == sizeof(certbuf) &&
          !memcmp(out.certificate.buf, certbuf, sizeof(certbuf)),
          "valid credential round-trips");
    err = roundtrip_cred(&in, &out, tamper_groups_huge, 0);
    CHECK(err && out.group_array == NULL && out.num_groups == 0,
          "num_groups=0x7fffffff rejected (no huge alloc, no over-read)");
    err = roundtrip_cred(&in, &out, tamper_groups_33, 0);
    CHECK(err, "num_groups=33 (> PVFS_SYS_LIMIT_GROUPS) rejected");
    err = roundtrip_cred(&in, &out, tamper_issuer_len, 0);
    CHECK(err, "issuer length 0xfffffff0 rejected");
    err = roundtrip_cred(&in, &out, tamper_issuer_nul, 0);
    CHECK(err, "unterminated issuer string rejected");
    err = roundtrip_cred(&in, &out, tamper_issuer_embedded_nul, 0);
    CHECK(err, "issuer with an embedded NUL byte rejected");
    err = roundtrip_cred(&in, &out, NULL, 16 + 16 + 24 + 16 + 100);
    CHECK(err, "credential truncated inside signature rejected");
    err = roundtrip_cred(&in, &out, NULL, 16 + 16 + 24 + 16 + 256 + 8 + 100);
    CHECK(err, "credential truncated inside certificate rejected");
}

/* nested decodes: push/pop must restore the outer bound exactly */
static void test_decode_bound_nesting(void)
{
    static char outer[64] __attribute__((aligned(8)));
    static char inner[64] __attribute__((aligned(8)));
    PINT_decode_bound_save so, si;
    char *p, *str;
    int ie;

    PINT_decode_limit = NULL; PINT_decode_error = 0;
    PINT_decode_bound_push(&so, outer + 64);
    PINT_decode_bound_push(&si, inner + 32);
    CHECK(PINT_decode_limit == inner + 32 && PINT_decode_error == 0,
          "push installs the nested bound with a clear error flag");
    PINT_decode_error = 1;            /* the nested decode fails */
    ie = PINT_decode_bound_pop(&si);
    CHECK(ie == 1, "pop returns the nested decode's error");
    CHECK(PINT_decode_limit == outer + 64 && PINT_decode_error == 0,
          "pop restores the outer bound and error flag (not NULL)");
    CHECK(!PINT_decode_room(outer + 60, 8) && PINT_decode_room(outer + 56, 8),
          "outer bound still enforced after a nested decode");
    PINT_decode_error = 1;            /* outer error survives a nested ok */
    PINT_decode_bound_push(&si, inner + 64);
    ie = PINT_decode_bound_pop(&si);
    CHECK(ie == 0 && PINT_decode_error == 1,
          "a successful nested decode does not clear an outer error");
    PINT_decode_bound_pop(&so);
    CHECK(PINT_decode_limit == NULL && PINT_decode_error == 0,
          "outermost pop restores the unbounded state");

    /* embedded NUL: length 5, bytes "ab\0cd", terminator */
    memset(inner, 0, sizeof(inner));
    { uint32_t v = 5; memcpy(inner, &v, 4); }
    memcpy(inner + 4, "ab\0cd", 5);
    PINT_decode_bound_push(&so, inner + sizeof(inner));
    p = inner;
    CHECK(PINT_decode_string_bounded(&p, &str, 64) == -1 && p == inner &&
          PINT_decode_error == 1 && str[0] == '\0',
          "PINT_decode_string_bounded rejects an embedded NUL");
    PINT_decode_bound_pop(&so);
    memcpy(inner + 4, "abXcd", 5);
    PINT_decode_bound_push(&so, inner + sizeof(inner));
    p = inner;
    CHECK(PINT_decode_string_bounded(&p, &str, 64) == 0 &&
          strcmp(str, "abXcd") == 0 && PINT_decode_error == 0,
          "same string without the NUL decodes");
    PINT_decode_bound_pop(&so);
}

static int roundtrip_cap(PVFS_capability *in, PVFS_capability *out,
                         int field, uint32_t val, size_t trunc)
{
    char tmp[16384] __attribute__((aligned(8)));
    char *p = tmp, *base, *g, *q; size_t len, ml; int err;
    encode_PVFS_capability(&p, in);
    len = p - tmp; if (trunc) len = trunc;
    g = guarded(len, &base, &ml);
    memcpy(g, tmp, len);
    /* layout: issuer(16) fsid(4) skip(4) sig_size(4) sig(256) pad(4)
               timeout(8) op_mask(4) num_handles(4) handles... */
    if (field == 1) memcpy(g + 24, &val, 4);               /* sig_size */
    if (field == 2) memcpy(g + 24 + 4 + 256 + 4 + 12, &val, 4); /* num_handles */
    q = g;
    PINT_decode_limit = g + len; PINT_decode_error = 0;
    decode_PVFS_capability(&q, out);
    PINT_decode_limit = NULL;
    err = PINT_decode_error;
    if (!err) out->issuer = strdup(out->issuer);
    munmap(base, ml);
    return err;
}

static void test_decode_cap(void)
{
    PVFS_capability in, out; int err;
    fill_cap(&in);
    err = roundtrip_cap(&in, &out, 0, 0, 0);
    CHECK(!err && !strcmp(out.issuer, in.issuer) && out.fsid == in.fsid &&
          out.sig_size == in.sig_size && !memcmp(out.signature, sig, sizeof(sig)) &&
          out.timeout == in.timeout && out.op_mask == in.op_mask &&
          out.num_handles == 5 && !memcmp(out.handle_array, handles, sizeof(handles)),
          "valid capability round-trips");
    CHECK(!err && sizeof(PVFS_handle) == 16 &&
          !memcmp(&out.handle_array[4].u[0], &handles[4].u[0], 8) &&
          !memcmp(&out.handle_array[4].u[8], &handles[4].u[8], 8),
          "v3: decoded capability keeps both 64-bit halves of each 16-byte PVFS_OID");
    err = roundtrip_cap(&in, &out, 0, 0, 24 + 4 + 256 + 4 + 16 + 5 * 16 - 8);
    CHECK(err, "v3: capability truncated inside the last 16-byte PVFS_OID rejected");
    err = roundtrip_cap(&in, &out, 2, 0x40000000, 0);
    CHECK(err && out.num_handles == 0 && out.handle_array == NULL &&
          out.op_mask == 0, "num_handles=0x40000000 rejected, capability left inert");
    err = roundtrip_cap(&in, &out, 2, 1025, 0);
    CHECK(err, "num_handles=1025 (> PVFS_SYS_LIMIT_HANDLES_COUNT) rejected");
    err = roundtrip_cap(&in, &out, 2, 6, 0);
    CHECK(err, "num_handles=6 with only 5 handles on the wire rejected");
    err = roundtrip_cap(&in, &out, 1, 513, 0);
    CHECK(err, "sig_size=513 (> PVFS_SYS_LIMIT_SIGNATURE) rejected");
    err = roundtrip_cap(&in, &out, 0, 0, 24 + 4 + 100);
    CHECK(err, "capability truncated inside signature rejected");
}

#endif /* LEGACY_TREE */

/* ---- through the real lebf request decoder ---- */
static int find32(const char *buf, size_t len, uint32_t v)
{
    size_t i;
    for (i = 0; i + 4 <= len; i++)
        if (!memcmp(buf + i, &v, 4)) return (int) i;
    return -1;
}

static void test_lebf(void)
{
    struct PVFS_server_req req;
    struct PINT_decoded_msg dec;
    PVFS_capability cap; PVFS_credential cred;
    char *msg, *g, *base; size_t len, ml; int ret, off;

    fill_cap(&cap); fill_cred(&cred); cred.certificate.buf_size = 0;
    PINT_SERVREQ_GETATTR_FILL(req, 0, cap, cred, 9, handles[2], PVFS_ATTR_COMMON_ALL, NULL);
    /* same bytes lebf_encode_req() emits: generic header, then the
       request; built here directly so no BMI buffers are needed */
    {
        static char ebuf[32768] __attribute__((aligned(8)));
        char *ep = ebuf + PINT_ENC_GENERIC_HEADER_SIZE;
        *(int32_t *) ebuf = htobmi32(PVFS2_PROTO_VERSION);
        *(int32_t *) (ebuf + 4) = htobmi32(ENCODING_LE_BFIELD);
        encode_PVFS_server_req(&ep, &req);
        encode_PVFS_servreq_getattr(&ep, &req.u.getattr);
        len = ep - ebuf;
        CHECK(len > 0, "GETATTR request encodes");
        msg = malloc(len); memcpy(msg, ebuf, len);
    }

#define DECODE_GUARDED(mutate, expect, label) do { \
        g = guarded(len, &base, &ml); memcpy(g, msg, len); mutate; \
        ret = PINT_decode(g, PINT_DECODE_REQ, &dec, test_addr, len); \
        CHECK(expect, label); \
        if (ret == 0) PINT_decode_release(&dec, PINT_DECODE_REQ); \
        munmap(base, ml); } while (0)

    DECODE_GUARDED((void) 0, ret == 0 &&
        dec.stub_dec.req.u.getattr.credential.userid == 0x11223344 &&
        dec.stub_dec.req.capability.op_mask == 0x5A5A0007 &&
        dec.stub_dec.req.capability.num_handles == 5,
        "valid GETATTR decodes via PINT_decode");

    off = find32(msg, len, 0x11223344);   /* credential userid */
    DECODE_GUARDED({ uint32_t v = 0x7fffffff; memcpy(g + off + 4, &v, 4); },
        ret == -PVFS_EPROTO, "GETATTR with num_groups=0x7fffffff -> -PVFS_EPROTO");
    DECODE_GUARDED({ uint32_t v = 64; memcpy(g + off + 4, &v, 4); },
        ret == -PVFS_EPROTO, "GETATTR with num_groups=64 -> -PVFS_EPROTO");

    off = find32(msg, len, 0x5A5A0007);   /* capability op_mask */
    DECODE_GUARDED({ uint32_t v = 0x10000000; memcpy(g + off + 4, &v, 4); },
        ret == -PVFS_EPROTO, "GETATTR with num_handles=0x10000000 -> -PVFS_EPROTO");

    {   /* hint count follows op, padding and the capability */
        char cbuf[4096] __attribute__((aligned(8))), *cp = cbuf;
        encode_PVFS_capability(&cp, &cap);
        off = PINT_ENC_GENERIC_HEADER_SIZE + 8 + (int)(cp - cbuf);
        DECODE_GUARDED({ uint32_t v = 0x7fffffff; memcpy(g + off, &v, 4); },
            ret == -PVFS_EPROTO, "GETATTR with hint count=0x7fffffff -> -PVFS_EPROTO, no over-read");
    }

    {   size_t full = len; len = full / 2;
        DECODE_GUARDED((void) 0, ret != 0, "GETATTR truncated to half -> error, no over-read");
        len = full; }
    free(msg);
}

int main(void)
{
    memset(sig, 0x5c, sizeof(sig)); memset(certbuf, 0x3e, sizeof(certbuf));
    setvbuf(stdout, NULL, _IONBF, 0);
    init_handles();
    PINT_dist_initialize(NULL);
    PINT_encode_initialize();
    test_wire_identical();
#ifndef LEGACY_TREE
    test_decode_cred();
    test_decode_cap();
    test_decode_bound_nesting();
#endif
    test_lebf();
    PINT_encode_finalize();
    printf("\n%d checks, %d failures\n", checks, failures);
    return failures ? 1 : 0;
}
