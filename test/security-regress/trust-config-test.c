/*
 * (C) 2026 Omnibond Systems, LLC.
 *
 * See COPYING in top-level directory.
 *
 * Milestone 3: unified trust settings in the server configuration parser.
 * TrustStore is the new name for KeyStore (key mode) and CAFile (pki /
 * cert mode); CryptoProfile is modern|strict|compat.  The older names
 * must keep working, and conflicting paths must be rejected.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "pvfs2-config.h"
#include "pvfs2-types.h"
#include "server-config.h"

static int failures = 0, checks = 0;
#define CHECK(cond, msg) do { checks++; if (!(cond)) { failures++; \
    printf("FAIL: %s (%s:%d)\n", msg, __FILE__, __LINE__); } \
    else printf("ok:   %s\n", msg); } while (0)

static char dir[256];

/* parse a config whose <Security> section holds sec; 0 on success */
static int parse(const char *sec, struct server_configuration_s *cfg)
{
    char path[300];
    FILE *f;
    snprintf(path, sizeof(path), "%s/fs.conf", dir);
    f = fopen(path, "w");
    if (!f) return -1;
    fprintf(f,
        "<Defaults>\n\tUnexpectedRequests 50\n\tEventLogging none\n"
        "\tLogStamp datetime\n\tBMIModules bmi_tcp\n"
        "\tFlowModules flowproto_multiqueue\n\tPerfUpdateInterval 1000\n"
        "\tDataStorageSpace %s/data\n\tMetadataStorageSpace %s/meta\n"
        "\tLogFile %s/server.log\n\t<Security>\n%s\t</Security>\n"
        "</Defaults>\n<Aliases>\n\tAlias localhost tcp://localhost:3499\n"
        "</Aliases>\n<FileSystem>\n\tName orangefs\n\tID 1470715894\n"
        "\tRootHandle 1048576\n\t<MetaHandleRanges>\n"
        "\t\tRange localhost 3-4611686018427387904\n\t</MetaHandleRanges>\n"
        "\t<DataHandleRanges>\n"
        "\t\tRange localhost 4611686018427387905-9223372036854775806\n"
        "\t</DataHandleRanges>\n</FileSystem>\n", dir, dir, dir, sec);
    fclose(f);
    return PINT_parse_config(cfg, path, "localhost", 1);
}

static int eq(const char *a, const char *b)
{
    return a && b && strcmp(a, b) == 0;
}

#define SK "\t\tServerKey /etc/ofs/server.pem\n"

int main(void)
{
    struct server_configuration_s c;
    int r;

    snprintf(dir, sizeof(dir), "%s/ofs-cfgtest.%d",
             getenv("TMPDIR") ? getenv("TMPDIR") : "/tmp", (int) getpid());
    if (mkdir(dir, 0700) != 0) { perror(dir); return 2; }

    r = parse(SK "\t\tCryptoProfile strict\n"
              "\t\tAllowedAlgorithms ed25519\n\t\tLegacyCryptoCompat no\n"
#if defined(ENABLE_SECURITY_KEY)
              "\t\tKeystore /etc/ofs/ks\n"
#elif defined(ENABLE_SECURITY_CERT)
              "\t\tCAFile /etc/ofs/ca.pem\n"
#endif
              , &c);
    CHECK(r == 0 && eq(c.crypto_profile, "strict") &&
          eq(c.allowed_algorithms, "ed25519") &&
          eq(c.legacy_crypto_compat, "no"),
          "CryptoProfile stored; AllowedAlgorithms/LegacyCryptoCompat kept");
    PINT_config_release(&c);

    r = parse(SK "\t\tCryptoProfile COMPAT\n"
#if defined(ENABLE_SECURITY_KEY)
              "\t\tKeystore /etc/ofs/ks\n"
#elif defined(ENABLE_SECURITY_CERT)
              "\t\tCAFile /etc/ofs/ca.pem\n"
#endif
              , &c);
    CHECK(r == 0 && eq(c.crypto_profile, "COMPAT"),
          "CryptoProfile is case-insensitive");
    PINT_config_release(&c);

    r = parse(SK "\t\tCryptoProfile fips-140\n"
#if defined(ENABLE_SECURITY_KEY)
              "\t\tKeystore /etc/ofs/ks\n"
#elif defined(ENABLE_SECURITY_CERT)
              "\t\tCAFile /etc/ofs/ca.pem\n"
#endif
              , &c);
    CHECK(r != 0, "unknown CryptoProfile is a configuration error");
    PINT_config_release(&c);

#if defined(ENABLE_SECURITY_KEY)
    r = parse(SK "\t\tKeyStore /etc/ofs/ks\n", &c);
    CHECK(r == 0 && eq(c.keystore_path, "/etc/ofs/ks") && !c.trust_store,
          "key mode: legacy KeyStore still works");
    PINT_config_release(&c);
    r = parse(SK "\t\tTrustStore /etc/ofs/trust\n", &c);
    CHECK(r == 0 && eq(c.keystore_path, "/etc/ofs/trust") &&
          eq(c.trust_store, "/etc/ofs/trust"),
          "key mode: TrustStore sets the KeyStore path");
    PINT_config_release(&c);
    r = parse(SK "\t\tTrustStore /etc/ofs/ks\n\t\tKeyStore /etc/ofs/ks\n", &c);
    CHECK(r == 0 && eq(c.keystore_path, "/etc/ofs/ks"),
          "key mode: TrustStore and KeyStore with the same path are fine");
    PINT_config_release(&c);
    r = parse(SK "\t\tTrustStore /etc/ofs/a\n\t\tKeyStore /etc/ofs/b\n", &c);
    CHECK(r != 0, "key mode: TrustStore and KeyStore paths that differ fail");
    PINT_config_release(&c);
    r = parse(SK, &c);
    CHECK(r != 0, "key mode: neither TrustStore nor KeyStore fails");
    PINT_config_release(&c);
    r = parse("\t\tTrustStore /etc/ofs/trust\n", &c);
    CHECK(r != 0, "key mode: ServerKey still required");
    PINT_config_release(&c);
#elif defined(ENABLE_SECURITY_CERT)
    r = parse(SK "\t\tCAFile /etc/ofs/ca.pem\n", &c);
    CHECK(r == 0 && eq(c.ca_file, "/etc/ofs/ca.pem"),
          "pki mode: legacy CAFile still works");
    PINT_config_release(&c);
    r = parse(SK "\t\tTrustStore /etc/ofs/ca.pem\n", &c);
    CHECK(r == 0 && eq(c.ca_file, "/etc/ofs/ca.pem") && !c.keystore_path,
          "pki mode: TrustStore sets the CA certificate (not KeyStore)");
    PINT_config_release(&c);
    r = parse(SK "\t\tTrustStore /etc/ofs/ca.pem\n"
              "\t\tKeyStore /etc/ofs/servers\n", &c);
    CHECK(r == 0 && eq(c.ca_file, "/etc/ofs/ca.pem") &&
          eq(c.keystore_path, "/etc/ofs/servers"),
          "pki mode: TrustStore (CA) + KeyStore (per-server keys)");
    PINT_config_release(&c);
    r = parse(SK "\t\tTrustStore /etc/ofs/a.pem\n\t\tCAFile /etc/ofs/b.pem\n",
              &c);
    CHECK(r != 0, "pki mode: TrustStore and CAFile paths that differ fail");
    PINT_config_release(&c);
    r = parse(SK, &c);
    CHECK(r != 0, "pki mode: neither TrustStore nor CAFile fails");
    PINT_config_release(&c);
#else
    r = parse("\t\tTrustStore /etc/ofs/trust\n", &c);
    CHECK(r == 0 && !c.keystore_path && !c.ca_file,
          "none mode: TrustStore accepted and ignored");
    PINT_config_release(&c);
#endif

#if defined(ENABLE_SECURITY_KEY) || defined(ENABLE_SECURITY_CERT)
#if defined(ENABLE_SECURITY_KEY)
#define TS_LINE "\t\tTrustStore /etc/ofs/trust\n"
#else
#define TS_LINE "\t\tTrustStore /etc/ofs/ca.pem\n"
#endif
    r = parse(SK TS_LINE "\t\tRevokedKeyIDsFile /etc/ofs/revoked-kids\n"
              "\t\tRevokedKeyIDs 00112233445566778899aabbccddeeff\n", &c);
    CHECK(r == 0 && eq(c.revoked_key_ids_file, "/etc/ofs/revoked-kids") &&
          eq(c.revoked_key_ids, "00112233445566778899aabbccddeeff"),
          "RevokedKeyIDsFile stored alongside inline RevokedKeyIDs");
    CHECK(r == 0 && c.max_credential_timeout == 3600 &&
          c.credential_timeout == 3600,
          "MaxCredentialTimeoutSecs defaults to 3600 s");
    PINT_config_release(&c);
    r = parse(SK TS_LINE "\t\tMaxCredentialTimeoutSecs 7200\n", &c);
    CHECK(r == 0 && c.max_credential_timeout == 7200 &&
          !c.revoked_key_ids_file,
          "MaxCredentialTimeoutSecs 7200 stored; no RevokedKeyIDsFile");
    PINT_config_release(&c);
    r = parse(SK TS_LINE "\t\tMaxCredentialTimeoutSecs 0\n", &c);
    CHECK(r != 0, "MaxCredentialTimeoutSecs 0 is a configuration error");
    PINT_config_release(&c);
    r = parse(SK TS_LINE "\t\tMaxCredentialTimeoutSecs 315360001\n", &c);
    CHECK(r != 0, "MaxCredentialTimeoutSecs above ten years is an error");
    PINT_config_release(&c);
#endif

    {
        char cmd[300];
        snprintf(cmd, sizeof(cmd), "rm -rf '%s'", dir);
        if (system(cmd) != 0) { /* best effort */ }
    }
    printf("trust-config-test: %d/%d checks passed\n", checks - failures,
           checks);
    return failures ? 1 : 0;
}
