/*
 * (C) 2010-2022 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */
   
/*
 * Client service declarations 
 */

#ifndef __CLIENT_SERVICE_H
#define __CLIENT_SERVICE_H

#include "wincommon.h"

#include "mount-config.h"

#include "mount-config.h"

#define STR_BUF_LEN         320

#define USER_MODE_NONE        0
#define USER_MODE_LIST        1
#define USER_MODE_CERT        2
#define USER_MODE_LDAP        3
#define USER_MODE_SERVER      4

#define SECURITY_MODE_DEFAULT 0
#define SECURITY_MODE_KEY     1
#define SECURITY_MODE_CERT    2

/*
typedef struct
{
    char host[256];
    int port;
    int secure;
    char bind_dn[256];
    char bind_password[32];
    char search_root[256];
    int search_scope;
    char search_class[32];
    char naming_attr[32];
    char uid_attr[32];
    char gid_attr[32];
} LDAP_OPTIONS, *PLDAP_OPTIONS;
*/

typedef struct
{
    char mount_point[MAX_PATH];
    int threads;
    unsigned int new_file_perms,
                 new_dir_perms;
    int disable_update_write_time;
    int debug;
    int debug_stderr;
    char debug_mask[STR_BUF_LEN];
    int debug_file_flag;
    char debug_file[MAX_PATH];
    int user_mode;
    int security_mode;
    int security_timeout;
    char key_file[MAX_PATH];
    void *private_key;
    /* credential signature algorithm name ("auto" or empty: from key
       type; see PINT_sig_alg_from_name) */
    char signing_alg[32];
    char cert_dir_prefix[MAX_PATH];
    char ca_file[MAX_PATH];
    char kek_file[MAX_PATH];
    char kek_ring[MAX_PATH];
    /* multi-filesystem mounts from repeated "mount" lines; when empty
       the single legacy mount_point is used */
    ofs_mount_list_t mounts;
    /* LDAP_OPTIONS ldap; */
} ORANGEFS_OPTIONS, *PORANGEFS_OPTIONS;

void client_debug(char *format, ...);

#define report_error(msg, err)            _report_error(msg, err, FALSE)

/* report error through logging mechanism */
void _report_error(const char *msg, 
                   int err,
                   BOOL startup);

#endif