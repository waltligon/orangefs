/*
 * (C) 2010-2022 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 *
 * Windows credential functions
 *
 */

#include <stdio.h>
#include <stdlib.h>
#include <time.h>

#include <errno.h>
#include <string.h>

#include <openssl/bio.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/pem.h>

#include "pint-util.h"
#include "pint-crypto-agile.h"

#include "client-service.h"
#include "cred.h"
#include "cert.h"

extern PORANGEFS_OPTIONS goptions;

/* per-thread override used when a mount sets signing-alg */
static __declspec(thread) char tls_signing_alg[32];

void cred_set_signing_alg(const char *alg)
{
    if (alg == NULL || alg[0] == '\0')
        tls_signing_alg[0] = '\0';
    else
    {
        strncpy(tls_signing_alg, alg, sizeof(tls_signing_alg) - 1);
        tls_signing_alg[sizeof(tls_signing_alg) - 1] = '\0';
    }
}

/* get credential for the "SYSTEM" user */
int get_system_credential(PVFS_credential *credential)
{
    int ret = 0;
    PVFS_gid group_array[] = { 0 };

    /* certificate mode signs with the SYSTEM user certificate and key */
    if (goptions->security_mode == SECURITY_MODE_CERT)
    {
        ASN1_UTCTIME *expires = NULL;
        ret = get_user_cert_credential(NULL, "SYSTEM", credential, &expires);
        if (expires != NULL)
            ASN1_UTCTIME_free(expires);
        return ret;
    }

    /* fill in "root" credential for client-side user mapping */
    ret = init_credential(0, group_array, 1, NULL, NULL, credential);

    return ret;
}

/* choose the credential signature algorithm for a key: the configured
   "signing-alg" option, else $PVFS2_SIGNING_ALG, else derived from the
   key type (Ed25519, ECDSA P-256/P-384, RSA-PSS for RSA >= 2048 bits).
   Legacy RSA PKCS#1 v1.5 / SHA-1 is used only when explicitly requested
   ("legacy-rsa-sha1") and the server must run with LegacyCryptoCompat. */
static int select_signing_alg(EVP_PKEY *privkey)
{
    const char *name = NULL;
    int preferred = 0, alg;
    char errbuf[160];

    if (tls_signing_alg[0] != '\0')
    {
        name = tls_signing_alg;
    }
    else if (goptions->signing_alg[0] != '\0')
    {
        name = goptions->signing_alg;
    }
    else
    {
        name = getenv("PVFS2_SIGNING_ALG");
    }

    if (name != NULL && name[0] != '\0' && _stricmp(name, "auto") != 0)
    {
        preferred = PINT_sig_alg_from_name(name);
        if (preferred <= 0)
        {
            _snprintf(errbuf, sizeof(errbuf), "Credential signing error: "
                "unknown signature algorithm '%s'", name);
            report_error(errbuf, -PVFS_EINVAL);
            return -PVFS_EINVAL;
        }
    }

    alg = PINT_sig_alg_for_key(privkey, preferred);
    if (alg <= 0)
    {
        _snprintf(errbuf, sizeof(errbuf), "Credential signing error: key "
            "cannot sign with %s: %s", 
            preferred ? PINT_sig_alg_name(preferred) : 
                        "a modern algorithm (RSA keys must be >= 2048 bits)",
            PINT_sig_strerror(alg));
        report_error(errbuf, -PVFS_ESECURITY);
        return -PVFS_ESECURITY;
    }

    return alg;
}

/* load a PEM private key through a BIO (avoids handing a CRT FILE *
   across the OpenSSL boundary, which needs applink with DLL builds) */
EVP_PKEY *load_private_key(const char *key_file)
{
    BIO *bio;
    EVP_PKEY *privkey;

    bio = BIO_new_file(key_file, "rb");
    if (bio == NULL)
    {
        return NULL;
    }
    privkey = PEM_read_bio_PrivateKey(bio, NULL, NULL, NULL);
    BIO_free(bio);

    return privkey;
}

/* sign credential using specified PEM private key file; the signature
   is a crypto-agile "OFS" v1 envelope (see pint-crypto-agile.h) */
int sign_credential(const char *key_file, 
                    PVFS_credential *cred)
{
    EVP_PKEY *privkey = NULL;
    BOOL key_flag = FALSE;
    PINT_sig_seg segs[PINT_SIG_MAX_PAYLOAD_SEGS];
    PINT_sig_cred_fields fields;
    unsigned char *canon = NULL;
    int nsegs = 0, alg;
    uint32_t sig_len = 0;
    int ret = 0;
    char errbuf[160];

    client_debug("    sign_credential: enter\n");

    if (cred == NULL ||
        (key_file == NULL && goptions->security_mode != SECURITY_MODE_KEY))
    {
        report_error("Credential signing error: ", -PVFS_EINVAL);
        return -PVFS_EINVAL;
    }

    if (key_file != NULL && goptions->key_file[0] != '\0' &&
        _stricmp(key_file, goptions->key_file) == 0 &&
        goptions->private_key != NULL)
    {
        /* key cached at startup -- owned by goptions, not freed here */
        privkey = (EVP_PKEY *) goptions->private_key;
    }
    else if (key_file == NULL && goptions->private_key != NULL)
    {
        privkey = (EVP_PKEY *) goptions->private_key;
    }
    else
    {
        /* read in client private key */
        privkey = load_private_key(key_file);
        if (privkey == NULL)
        {
            report_error("Credential signing error (key): ", -PVFS_ESECURITY);
            return -PVFS_ESECURITY;
        }

        key_flag = TRUE;
    }

    alg = select_signing_alg(privkey);
    if (alg <= 0)
    {
        ret = alg;
        goto sign_credential_exit;
    }

    /* the envelope never exceeds the protocol signature limit */
    cred->signature = (PVFS_signature) malloc(PVFS_REQ_LIMIT_SIGNATURE);
    if (cred->signature == NULL)
    {
        report_error("Credential signing error: ", -PVFS_ENOMEM);
        ret = -PVFS_ENOMEM;
        goto sign_credential_exit;
    }

    /* signed payload: canonical little-endian encoding for envelope
       algorithms, historical layout for legacy RSA/SHA-1; identical to
       pvfs2-gencred and PINT_verify_credential (see pint-crypto-agile.h) */
    memset(&fields, 0, sizeof(fields));
    fields.userid = (uint32_t) cred->userid;
    fields.num_groups = cred->num_groups;
    fields.groups = (const uint32_t *) cred->group_array;
    fields.issuer = cred->issuer;
    fields.timeout = (uint64_t) cred->timeout;
    nsegs = PINT_sig_cred_payload(&fields,
                                  alg == PINT_SIG_ALG_LEGACY_RSA_SHA1,
                                  segs, &canon);
    if (nsegs <= 0)
    {
        _snprintf(errbuf, sizeof(errbuf), "Credential signing error: "
            "cannot encode credential: %s", PINT_sig_strerror(nsegs));
        report_error(errbuf, -PVFS_ESECURITY);
        free(cred->signature);
        cred->signature = NULL;
        cred->sig_size = 0;
        ret = -PVFS_ESECURITY;
        goto sign_credential_exit;
    }

    ret = PINT_sig_sign(PINT_SIG_CTX_CREDENTIAL, alg, privkey, segs, nsegs,
                        (unsigned char *) cred->signature,
                        PVFS_REQ_LIMIT_SIGNATURE, &sig_len);
    PINT_sig_payload_free(canon);
    canon = NULL;
    if (ret != PINT_SIG_OK)
    {
        _snprintf(errbuf, sizeof(errbuf), "Credential signing error: %s "
            "signing failed: %s", PINT_sig_alg_name(alg), 
            PINT_sig_strerror(ret));
        report_error(errbuf, -PVFS_ESECURITY);
        ERR_clear_error();
        free(cred->signature);
        cred->signature = NULL;
        cred->sig_size = 0;
        ret = -PVFS_ESECURITY;
        goto sign_credential_exit;
    }

    cred->sig_size = sig_len;
    ret = 0;

    client_debug("    sign_credential: signed with %s (%u bytes)\n",
                 PINT_sig_alg_name(alg), (unsigned) sig_len);

sign_credential_exit:

    if (key_flag)
    {
        EVP_PKEY_free(privkey);
    }

    client_debug("    sign_credential: exit (%d)\n", ret);

    return ret;
}

/* initialize and sign credential - credential must be allocated */ 
int init_credential(PVFS_uid uid,
                    PVFS_gid group_array[],
                    uint32_t num_groups,
                    const char *key_file,
                    const PVFS_certificate *cert,
                    PVFS_credential *cred)
{
    int ret = 0;

    client_debug("    init_credential: enter\n");

    if (group_array == NULL || cred == NULL || num_groups == 0)
    {
        report_error("Credential error:", -PVFS_EINVAL);
        return -PVFS_EINVAL;
    }

    memset(cred, 0, sizeof(PVFS_credential));    

    /* fill in issuer */
    cred->issuer = (char *) malloc(PVFS_REQ_LIMIT_ISSUER);
    if (!cred->issuer)
    {
        report_error("   init_credential:", -PVFS_ENOMEM);
        return -PVFS_ENOMEM;
    }
    strcpy(cred->issuer, "C:");
    if (gethostname(cred->issuer+2, PVFS_REQ_LIMIT_ISSUER-3) == SOCKET_ERROR)
    {
        char errbuf[256];
		int err;

		err = WSAGetLastError();
        _snprintf(errbuf, sizeof(errbuf), "    init_credential (gethostname): %d", 
            err);
        report_error(errbuf, err);
        free(cred->issuer);
        return -PVFS_ENONET;
    }

    /* fill in uid/groups for non-cert modes */
    cred->group_array = (PVFS_gid *) malloc(sizeof(PVFS_gid) * num_groups);
    if (!cred->group_array)
    {
        report_error("   init_credential:", -PVFS_ENOMEM);
		free(cred->issuer);
        return -PVFS_ENOMEM;
    }

    /* set groups and uid */
    cred->num_groups = num_groups;
    memcpy(cred->group_array, group_array, sizeof(PVFS_gid) * num_groups);
    cred->userid = uid;

    /* match the Linux client default of one hour unless configured */
    cred->timeout = time(NULL) +
        (goptions->security_timeout > 0 ? goptions->security_timeout
                                        : PVFS2_DEFAULT_CREDENTIAL_TIMEOUT);

    /* append certificate if necessary */
    if (cert != NULL)
    {
        cred->certificate.buf = (PVFS_cert_data) malloc(cert->buf_size);
        if (cred->certificate.buf == NULL)
        {
            cleanup_credential(cred);
            return -PVFS_ENOMEM;
        }

        memcpy(cred->certificate.buf, cert->buf, cert->buf_size);
        cred->certificate.buf_size = cert->buf_size;
    }
  
    /* sign credential depending on mode; a per-mount key-file also signs */
    if (goptions->security_mode == SECURITY_MODE_KEY ||
        (key_file != NULL && goptions->security_mode != SECURITY_MODE_CERT))
    {
        if ((ret = sign_credential((key_file != NULL) ? 
                                    key_file : 
                                    goptions->key_file, cred)) != 0)
        {
            cleanup_credential(cred);
            return ret;
        }
    }
    else if (goptions->security_mode == SECURITY_MODE_CERT)
    {
        if ((ret = sign_credential(key_file, cred)) != 0)
        {
            cleanup_credential(cred);
            return ret;
        }
    }

    client_debug("    init_credential: exit (%d)\n", ret);

    return ret;
}

/* free credential fields - caller must free credential */
void cleanup_credential(PVFS_credential *cred)
{
    if (cred) 
    {
        if (cred->group_array)
        {
            free(cred->group_array);
            cred->group_array = NULL;
        }
        if (cred->signature)
        {
            free(cred->signature);
            cred->signature = NULL;
        }
        if (cred->issuer)
        {
            free(cred->issuer);
            cred->issuer = NULL;
        }

        cred->num_groups = 0;
        cred->sig_size = 0;
    }
}

/* check if credential is a member of group */
int credential_in_group(PVFS_credential *cred, PVFS_gid group)
{
    unsigned int i;

    for (i = 0; i < cred->num_groups; i++)
    {
        if (cred->group_array[i] == group)
        {
            return 1;
        }
    }

    return 0;
}

/* add group to credential group list */
/* TODO: remove? */
#if 0
void credential_add_group(PVFS_credential *cred, PVFS_gid group)
{
    PVFS_gid *group_array;
    unsigned int i;

    if (cred->num_groups > 0)
    {
        /* copy existing group array and append group */
        cred->num_groups++;
        group_array = (PVFS_gid *) malloc(sizeof(PVFS_gid) * cred->num_groups);
        for (i = 0; i < cred->num_groups - 1; i++)
        {
            group_array[i] = cred->group_array[i];
        }
        group_array[cred->num_groups-1] = group;

        free(cred->group_array);
        cred->group_array = group_array;
    }
    else
    {
        /* add one group */
        cred->group_array = (PVFS_gid *) malloc(sizeof(PVFS_gid));
        cred->group_array[0] = group;
        cred->num_groups = 1;
    }
}

/* set the credential timeout to current time + timeout
   use PVFS2_DEFAULT_CREDENTIAL_TIMEOUT */
void credential_set_timeout(PVFS_credential *cred, PVFS_time timeout)
{
    cred->timeout = PINT_util_get_current_time() + timeout;
}
#endif
