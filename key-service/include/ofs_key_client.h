/* C ABI for the OrangeFS key-service client.  See doc/key-service-design.md. */
#ifndef OFS_KEY_CLIENT_H
#define OFS_KEY_CLIENT_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct OfsKeyClient OfsKeyClient;

/* config_path names a trusted local TOML file.  Service addresses are never
   taken from object metadata. */
int ofs_key_client_open(const char *config_path, OfsKeyClient **out);
void ofs_key_client_close(OfsKeyClient *cli);
void ofs_key_client_purge(OfsKeyClient *cli);

/* wrapped_in_len == 0 creates a DEK; otherwise unwraps.
   dek_out receives 32 bytes.  wrapped_out_len is in/out and must be >= 60
   when a wrapped blob is returned. */
int ofs_key_get_dek(OfsKeyClient *cli,
                    uint32_t fs_id,
                    const uint8_t oid[16],
                    const char *kek_id,
                    const uint8_t *wrapped_in,
                    uint32_t wrapped_in_len,
                    uint32_t version_in,
                    uint32_t chunk_size,
                    uint8_t dek_out[32],
                    uint32_t *version_out,
                    uint8_t *wrapped_out,
                    uint32_t *wrapped_out_len);

#ifdef __cplusplus
}
#endif

#endif
