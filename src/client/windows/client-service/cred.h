/*
 * (C) 2010-2022 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 *
 * Windows credential function declarations
 *
 */

#ifndef __CRED_H
#define __CRED_H

#include "pvfs2-types.h"
#include "pvfs2-req-proto.h"

int init_credential(PVFS_uid uid, PVFS_gid group_array[], uint32_t num_groups,
                    const char *key_file, const PVFS_certificate *cert, 
                    PVFS_credential *cred);

void cleanup_credential(PVFS_credential *cred);                              

int credential_in_group(PVFS_credential *cred, PVFS_gid group);

int get_system_credential(PVFS_credential *credential);

/* load a PEM private key (returns EVP_PKEY *, NULL on error) */
struct evp_pkey_st *load_private_key(const char *key_file);

/* per-thread signing algorithm override for a mount; NULL clears it */
void cred_set_signing_alg(const char *alg);

/* void credential_add_group(PVFS_credential *cred, PVFS_gid group); 

void credential_set_timeout(PVFS_credential *cred, PVFS_time timeout);
*/

#endif