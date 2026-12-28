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
#include "sidcache.h"

static int failures = 0, checks = 0;
#define CHECK(cond, msg) do { checks++; if (!(cond)) { failures++; \
    printf("FAIL: %s (%s:%d)\n", msg, __FILE__, __LINE__); } \
    else printf("ok:   %s\n", msg); } while (0)

static char dir[256];
static int parse_flags = PARSE_CONFIG_SERVER | PARSE_CONFIG_INIT;

/* parse a config whose <Security> section holds sec; 0 on success */
static int parse(const char *sec, struct server_configuration_s *cfg)
{
    char path[300];
    FILE *f;
    snprintf(path, sizeof(path), "%s/fs.conf", dir);
    f = fopen(path, "w");
    if (!f) return -1;
    /* v3 (next0) configuration layout: ServerDefines / SIDs and
     * RootServers instead of Aliases and handle ranges */
    fprintf(f,
        "<Defaults>\n\tUnexpectedRequests 50\n\tEventLogging none\n"
        "\tLogStamp datetime\n\tBMIModules bmi_tcp\n"
        "\tFlowModules flowproto_multiqueue\n\tPerfUpdateInterval 1000\n"
        "\tDataStorageSpace %s/data\n\tMetadataStorageSpace %s/meta\n"
        "\tConfigStorageSpace %s/config\n"
        "\tLogFile %s/server.log\n\t<Security>\n%s\t</Security>\n"
        "</Defaults>\n<ServerDefines>\n\t<ServerDef>\n"
        "\t\tAlias localhost\n"
        "\t\tSID 6a3e1d2c-5b4a-4c3d-9e8f-0123456789ab\n"
        "\t\tAddress tcp://localhost:3499\n\t\tType DATA META\n"
        "\t</ServerDef>\n</ServerDefines>\n<FileSystem>\n"
        "\tName orangefs\n\tID 1470715894\n\t<RootServers>\n"
        "\t\tRootHandle 11111111-2222-4333-8444-555555555555\n"
        "\t\tRootDirdataHandle 11111111-2222-4333-8444-666666666666\n"
        "\t\tRootServer localhost\n\t</RootServers>\n"
        "</FileSystem>\n", dir, dir, dir, dir, sec);
    fclose(f);
    /* v3: server_flag is a bit mask; INIT runs the full validation */
    return PINT_parse_config(cfg, path, "localhost", parse_flags);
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
    /* v3: <ServerDefines> entries go into the SID cache while parsing */
    if (SID_initialize() != 0) { printf("SID_initialize failed\n"); return 2; }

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
    /* v3: the SIGHUP reload parses with PARSE_CONFIG_SERVER only (no
     * INIT); TrustStore must still be mapped, and the configuration
     * (with its RootServers section) must parse again in-process */
    parse_flags = PARSE_CONFIG_SERVER;
    r = parse(SK "\t\tTrustStore /etc/ofs/reload\n", &c);
#if defined(ENABLE_SECURITY_KEY)
    CHECK(r == 0 && eq(c.keystore_path, "/etc/ofs/reload"),
          "v3: SIGHUP-style re-parse (no INIT) maps TrustStore to KeyStore");
#else
    CHECK(r == 0 && eq(c.ca_file, "/etc/ofs/reload"),
          "v3: SIGHUP-style re-parse (no INIT) maps TrustStore to CAFile");
#endif
    PINT_config_release(&c);
    parse_flags = PARSE_CONFIG_SERVER | PARSE_CONFIG_INIT;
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
