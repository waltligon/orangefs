/*
 * (C) 2001 Clemson University and The University of Chicago
 *
 * See COPYING in top-level directory.
 */

#ifndef __SERVER_CONFIG_H
#define __SERVER_CONFIG_H

#include "pvfs2-types.h"
#include "src/common/llist/llist.h"
#include "src/common/gossip/gossip.h"

#ifdef __PVFS2_TROVE_SUPPORT__
#include "trove.h"
#endif

enum
{
    CTX_GLOBAL           = (1 << 1),
    CTX_DEFAULTS         = (1 << 2),
    CTX_SERVER           = (1 << 3),
    CTX_SERVERDEF        = (1 << 4),
    CTX_SERVER_OPTIONS   = (1 << 5),
    CTX_FILESYSTEM       = (1 << 6),
    CTX_ROOTSERVERS      = (1 << 7),
    CTX_STORAGEHINTS     = (1 << 8),
    CTX_DISTRIBUTION     = (1 << 9),
    CTX_SECURITY         = (1 << 10),
    CTX_EXPORT           = (1 << 11),
    CTX_LDAP             = (1 << 12),
};

typedef struct phys_server_desc_s
{
    PVFS_BMI_addr_t addr;
    char *addr_string;
    int server_type;
} phys_server_desc_t;

/* note that the term bmi_address used here refers to the URL-like
 * string, not the internal BMI_address type
 */
typedef struct host_alias_s
{
    char *host_alias;        /* this is a traditional host name */
    char *host_sid_text;     /* this is a SID in text format */
    PVFS_SID host_sid;       /* this is a SID in binary format */
    char *bmi_address;       /* URI address */
    PINT_llist *server_type; /* bit fields */
    int *attributes;         /* array of integers */
} host_alias_t;

/* V3 obsolete */
#if 0
typedef struct host_handle_mapping_s
{
    struct host_alias_s *alias_mapping;
    char *handle_range;

    /*
     * the handle_range above, represented as a
     * PVFS_handle_extent_array type.  This is a
     * convenient type for sending/receiving over
     * the wire on create/mkdir requests.
     */
    PVFS_handle_extent_array handle_extent_array;
} host_handle_mapping_s;
#endif

/* NOTE NOTE NOTE
 * Any changes made here should also be made to the function
 * copy_filesystem and free_filesystem in server-config.c
 */
typedef struct filesystem_configuration_s
{
    /* FS identity fields */
    char *file_system_name;
    PVFS_fs_id coll_id;

    /* root object and servers for this FS */
    PVFS_handle  root_handle;
    PVFS_handle  root_dirdata_handle;
    int root_sid_count;
    PVFS_SID *root_sid_array; /* array of binary SIDs */

    PINT_llist *root_servers; /* ptrs are type host_alias_t */

    /* FS level defaults - some can be overridden */
    int default_num_dfiles;               /* num dfiles for each file */
    int default_dfile_replication_factor; /* num sids for each dfile */
    int metadata_replication_factor;      /* num sids for each meta object */
    enum PVFS_flowproto_type flowproto;   /* default flowprotocol */
    enum PVFS_encoding_type encoding;     /* encoding used for messages */

    /*
     * misc storage hints.  may need to be a union later depending on
     * which trove storage backends are available
     */
    struct timeval handle_recycle_timeout_sec;
    char *attr_cache_keywords;
    int attr_cache_size;
    int attr_cache_max_num_elems;
    int trove_sync_meta;
    int trove_sync_data;
    int immediate_completion;
    int coalescing_high_watermark;
    int coalescing_low_watermark;
    int file_stuffing;

    char *secret_key;

    int fp_buffer_size;
    int fp_buffers_per_flow;

    int trove_method;

    /* Export flags bitwise OR of flags specified */
    int exp_flags;

    int    ro_count;
    char **ro_hosts;
    int   *ro_netmasks;

    int    root_squash_count;
    char **root_squash_hosts;
    int   *root_squash_netmasks;

    int    root_squash_exceptions_count;
    char **root_squash_exceptions_hosts;
    int   *root_squash_exceptions_netmasks;

    int    all_squash_count;
    char **all_squash_hosts;
    int   *all_squash_netmasks;

    PVFS_uid exp_anon_uid;
    PVFS_gid exp_anon_gid;

    int32_t small_file_size;

    int32_t directio_thread_num;
    int32_t directio_ops_per_queue;
    int32_t directio_timeout;

    size_t db_max_size; /* used to create keyval, dspace, and collection databases.
                         * LMDB only.
                         */

    int32_t split_mem_limit;

    int32_t default_distr_dir_servers_initial;
    int32_t default_distr_dir_servers_max;
    int32_t default_distr_dir_split_size;
} filesystem_configuration_t;

typedef struct distribution_param_config_s
{
    char *name;
    int64_t value;  /* Temporarily hard code to 64bit type */

} distribution_param_config_t;

/* Config struct to hold overloaded distribution defaults */
typedef struct distribution_config_s
{
    char *name;
    PINT_llist *param_list;

} distribution_config_t;

/* note that the term bmi_address used here refers to the URL-like
 * string, not the internal BMI_address type
 */
typedef struct server_configuration_s
{
    PVFS_SID host_sid;             /* SID of this server                    */
    char *host_id;                 /* bmi_address of this server            */
    /* V3 host_index is probably obsolete */
    int host_index;                /* index in table of this server         */
    char *server_alias;            /* command line server-alias parameter   */

    int my_server_options;         /* indicates current config entries
                                    * being processed are intended
                                    * for the local server
                                    */
    int server_defaults;           /* indicates the current config entries
                                    * being processed are generated by 
                                    * PINT_dotconf_set_defaults not
                                    * actual config entries
                                    */

    char *config_path;             /* name of the file to save sidcache     */
    char *data_path;               /* path to data storage directory        */
    char *meta_path;               /* path to metadata storage directory    */
    char *fs_config_filename;      /* the fs.conf file name                 */
    size_t fs_config_buflen;       /* the fs.conf file length               */
    char *fs_config_buf;           /* the fs.conf file contents             */

    int  initial_unexpected_requests;
    int  server_job_bmi_timeout;   /* job timeout values in seconds         */
    int  server_job_flow_timeout;
    int  client_job_bmi_timeout; 
    int  client_job_flow_timeout;
    int  client_retry_limit;       /* how many times to retry client ops    */
    int  client_retry_delay_ms;    /* delay between retries                 */
    int  perf_update_history;      /* how many sample to keep               */
    int  perf_update_interval;     /* how quickly (in msecs) to             */
                                   /*    update perf monitor                */
    char *logfile;                 /* what log file to write to             */
    char *logtype;                 /* "file" or "syslog" destination        */
    enum gossip_logstamp logstamp_type; /* how to timestamp logs            */
    char *event_logging;
    int enable_events;
    char *bmi_modules;             /* BMI modules                           */
    char *bmi_opts;                /* BMI options                           */
    char *flow_modules;            /* Flow modules                          */

    int tcp_buffer_size_receive;   /* Size of TCP receive buffer, is set
                                      later with setsockopt */
    int tcp_buffer_size_send;      /* Size of TCP send buffer */
    int tcp_bind_specific;         /* Flag indicates if we should bind to
                                    * specific server address
                                    */
#ifdef USE_TRUSTED
    int ports_enabled; /* Should we enable trusted port connections at all? */
    unsigned long allowed_ports[2]; /* {Min, Max} value of ports from       */
                                   /*   which connections will be allowed   */
    int network_enabled;           /* Should we enable trusted network      */
                                   /*   connections at all?                 */
    int allowed_networks_count;    /* Number of trusted networks parsed     */
    char **allowed_networks;       /* BMI addresses of the trusted networks */
    int *allowed_masks;            /* Netmasks for each of the              */
                                   /*   specified trusted network           */
    void *security;                /* BMI module specific information       */
    void (*security_dtor)(void *); /* Destructor to free BMI module         */
                                   /*   specific information                */
#endif /* USE_TRUSTED */
    int  prev_context;              /* currently only used for security     */
    int configuration_context;
    host_alias_t *new_host;         /* temp spot for a new host alias       */
    PINT_llist *host_aliases;       /* ptrs are type host_alias_t           */
        /* This calls into the dotconf config file code */
    PINT_llist *file_systems;       /* ptrs are type                        */
                                    /*   filesystem_configuration_t         */
    distribution_config_t default_dist_config;  /* distribution conf        */
    int db_cache_size_bytes;        /* cache size to use in berkeley db     */
                                    /*   if zero, use defaults              */
    char *db_cache_type;

    size_t db_max_size;             /* size used for collections and        */
                                    /*    storage_attributes databases      */
                                    /*    Applies to LMDB only.             */
                                    
    int trove_alt_aio_mode;         /* enables experimental alternative AIO
                                     * implementation for some types of 
                                     * operations 
                                     */
    int trove_max_concurrent_io;    /* allow the number of aio operations to
                                     * be configurable.
                                     */
    int trove_method;
	
    char *keystore_path;             /* location of trusted server public keys */
    char *serverkey_path;            /* location of server private key */
    char *ca_file;                   /* location of CA certificate */
    /* crypto agility (see src/common/security/pint-security-policy.h) */
    char *signing_algorithm;         /* SigningAlgorithm */
    char *allowed_algorithms;        /* AllowedAlgorithms */
    char *legacy_crypto_compat;      /* LegacyCryptoCompat yes|no */
    char *revoked_key_ids;           /* RevokedKeyIDs */
    char *ca_key_path;               /* CAKeyFile (certificate mode) */
    char *admin_issuers;             /* AdminIssuers (see pint-security.h) */
    char *trust_store;               /* TrustStore: KeyStore (key mode) or
                                      * CAFile (pki/cert mode) */
    char *crypto_profile;            /* CryptoProfile modern|strict|compat */
    char *user_cert_dn;              /* dn that forms the root of the 
                                      * user certificate dn
                                      */
    int user_cert_exp;               /* expiration of a user certificate 
                                      * in days
                                      */

    char *ldap_hosts;                /* list of LDAP host URIs */
    char *ldap_bind_dn;              /* LDAP bind user */
    char *ldap_bind_password;        /* LDAP bind password */
    int ldap_search_mode;            /* PVFS2_LDAP_SEARCH_CN or ..._DN */
    char *ldap_search_root;          /* DN of LDAP search container */
    char *ldap_search_class;         /* LDAP user class name */
    char *ldap_search_attr;          /* LDAP naming attribute */
    int ldap_search_scope;           /* Corresponds to SUBTREE or ONELEVEL */
    char *ldap_uid_attr;             /* attribute that stores UID */
    char *ldap_gid_attr;             /* attribute that stores GID */
    int ldap_search_timeout;         /* search timeout in seconds */

    int credential_timeout;          /* credential timeout in seconds */
    int capability_timeout;          /* capability timeout in seconds */

    int bypass_timeout_check;        /* Correlates to TurnOffTimeouts in server conf file */
                                     /* Only applies to a server.                         */
                                     /* 1 = don't check for timeout                       */
                                     /* 0 = check for timeout                             */

    int credcache_timeout;           /* credential cache timeout in seconds */
    int capcache_timeout;            /* capability cache timeout in seconds */
    int certcache_timeout;           /* certificate cache timeout in seconds */

    void *private_data;
    int32_t tree_width;             /* treee based collective operations ?  */
    int32_t tree_threshold;
} server_configuration_t;

enum
{
    PARSE_CONFIG_SERVER = (1 << 0),
    PARSE_CONFIG_INIT   = (1 << 1)
};

int PINT_parse_config(
        struct server_configuration_s *config_s,
        char *global_config_filename,
        char *server_alias_name,
        int server_flag);

void PINT_config_release(struct server_configuration_s *config_s);

#ifdef USE_TRUSTED

int PINT_config_get_allowed_ports(
        struct server_configuration_s *config,
        int  *enabled,
        unsigned long *allowed_ports);

int PINT_config_get_allowed_networks(
        struct server_configuration_s *config,
        int  *enabled,
        int   *allowed_networks_count,
        char  ***allowed_networks,
        int   **allowed_masks);

#endif

char *PINT_config_get_host_addr_ptr(
        struct server_configuration_s *config_s,
        char *alias);

char *PINT_config_get_host_alias_ptr(
        struct server_configuration_s *config_s,
        char *bmi_address);

int PINT_config_is_valid_configuration(
        struct server_configuration_s *config_s);

int PINT_config_is_valid_collection_id(
        struct server_configuration_s *config_s,
        PVFS_fs_id fs_id);

struct filesystem_configuration_s *PINT_config_find_fs_name(
        struct server_configuration_s *config_s,
        char *fs_name);

struct filesystem_configuration_s *PINT_config_find_fs_id(
        struct server_configuration_s *config_s,
        PVFS_fs_id fs_id);

PVFS_fs_id PINT_config_get_fs_id_by_fs_name(
        struct server_configuration_s *config_s,
        char *fs_name);

PINT_llist *PINT_config_get_filesystems(
        struct server_configuration_s *config_s);

int PINT_config_trim_filesystems_except(
        struct server_configuration_s *config_s,
        PVFS_fs_id fs_id);

int PINT_config_get_fs_key(
        struct server_configuration_s *config,
        PVFS_fs_id fs_id,
        char **key,
        int *length);

#ifdef __PVFS2_TROVE_SUPPORT__
int PINT_config_pvfs2_mkspace(struct server_configuration_s *config);
int PINT_config_pvfs2_rmspace(struct server_configuration_s *config);
int PINT_config_get_trove_sync_meta(struct server_configuration_s *config,
                                    PVFS_fs_id fs_id);
int PINT_config_get_trove_sync_data(struct server_configuration_s *config,
                                    PVFS_fs_id fs_id);
#endif

/*
 * Local variables:
 *  c-indent-level: 4
 *  c-basic-offset: 4
 * End:
 *
 * vim: ts=8 sts=4 sw=4 expandtab
 */

#endif  /* __SERVER_CONFIG_H */
