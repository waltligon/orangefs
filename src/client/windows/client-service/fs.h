/*
 * (C) 2010-2022 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

 /*
  * Client Service - file system declarations
  */

#ifndef __FS_H
#define __FS_H

#include "pvfs2.h"

int fs_initialize(const char *tabfile,
                  char *error_msg,
                  size_t error_msg_len);

struct PVFS_sys_mntent *fs_get_mntent(PVFS_fs_id fs_id);

int fs_resolve_path(const char *local_path, 
                    char *fs_path,
                    size_t fs_path_max);

int fs_lookup(char *fs_path,
              PVFS_credential *credential,
              PVFS_handle *handle);

int fs_create(char *fs_path,
              PVFS_credential *credential,
              PVFS_handle *handle,
              unsigned int perms);

int fs_remove(char *fs_path,
              PVFS_credential *credential);

int fs_rename(char *old_path, 
              char *new_path,
              PVFS_credential *credential);

int fs_truncate(char *fs_path, 
                PVFS_size size,
                PVFS_credential *credential);

int fs_getattr(char *fs_path,
               PVFS_credential *credential,
               PVFS_sys_attr *attr);

int fs_setattr(char *fs_path,
               PVFS_sys_attr *attr,
               PVFS_credential *credential);

int fs_mkdir(char *fs_path,
             PVFS_credential *credential,
             PVFS_handle *handle,
             unsigned int perms);

int fs_io(enum PVFS_io_type io_type,
          char *fs_path,
          void *buffer,
          size_t buffer_len,
          uint64_t offset,
          PVFS_size *op_len,
          PVFS_credential *credential);

#define fs_read(fs_path, \
                buffer, \
                buffer_len, \
                offset, \
                read_len, \
                credential)  fs_io(PVFS_IO_READ, fs_path, buffer, buffer_len, offset, read_len, credential)


#define fs_write(fs_path, \
                 buffer, \
                 buffer_len, \
                 offset, \
                 write_len, \
                 credential)  fs_io(PVFS_IO_WRITE, fs_path, buffer, buffer_len, offset, write_len, credential)

int fs_io2(enum PVFS_io_type io_type,
           PVFS_object_ref object_ref,
           void *buffer,
           size_t buffer_len,
           uint64_t offset,
           PVFS_size *op_len,
           PVFS_credential *credential);

#define fs_read2(object_ref, \
                 buffer, \
                 buffer_len, \
                 offset, \
                 read_len, \
                 credential) \
                  fs_io2(PVFS_IO_READ, object_ref, buffer, buffer_len, offset, read_len, credential)

#define fs_write2(object_ref, \
                  buffer, \
                  buffer_len, \
                  offset, \
                  write_len, \
                  credential) \
                   fs_io2(PVFS_IO_WRITE, object_ref, buffer, buffer_len, offset, write_len, credential)

int fs_flush(char *fs_path,
             PVFS_credential *credential);

/*
int fs_find_first_file(char *fs_path,
                       PVFS_ds_position *token,
                       PVFS_credential *credential,
                       char *filename,
                       size_t max_name_len);
*/

int fs_find_files(char *fs_path, 
                  PVFS_credential *credential,              
                  PVFS_ds_position *token,
                  int32_t incount,
                  int32_t *outcount,
                  char **filename_array,
                  PVFS_sys_attr *attr_array);

int fs_get_diskfreespace(PVFS_credential *credential,
                         PVFS_size *free_bytes, 
                         PVFS_size *total_bytes);

PVFS_fs_id fs_get_id(int fs_num);

char *fs_get_name(int fs_num);


/* multi-file-system variants: operate on the given fs_id */

int fs_lookup_on(PVFS_fs_id fs_id,
    char *fs_path,
              PVFS_credential *credential,
              PVFS_handle *handle);

int fs_create_on(PVFS_fs_id fs_id,
    char *fs_path,
              PVFS_credential *credential,
              PVFS_handle *handle,
              unsigned int perms);

int fs_remove_on(PVFS_fs_id fs_id,
    char *fs_path,
              PVFS_credential *credential);

int fs_rename_on(PVFS_fs_id fs_id,
    char *old_path, 
              char *new_path,
              PVFS_credential *credential);

int fs_truncate_on(PVFS_fs_id fs_id,
    char *fs_path,
                PVFS_size size,
                PVFS_credential *credential);

int fs_getattr_on(PVFS_fs_id fs_id,
    char *fs_path,
               PVFS_credential *credential,
               PVFS_sys_attr *attr);

int fs_setattr_on(PVFS_fs_id fs_id,
    char *fs_path,
               PVFS_sys_attr *attr,
               PVFS_credential *credential);

int fs_mkdir_on(PVFS_fs_id fs_id,
    char *fs_path,
             PVFS_credential *credential,
             PVFS_handle *handle,
             unsigned int perms);

int fs_io_on(PVFS_fs_id fs_id,
    enum PVFS_io_type io_type,
          char *fs_path,
          void *buffer,
          size_t buffer_len,
          uint64_t offset,
          PVFS_size *op_len,
          PVFS_credential *credential);

int fs_flush_on(PVFS_fs_id fs_id,
    char *fs_path,
             PVFS_credential *credential);

/* read an xattr; 0 found, 1 absent, negative PVFS error otherwise */
int fs_geteattr_on(PVFS_fs_id fs_id, char *fs_path,
                   PVFS_credential *credential, const char *name,
                   char *val, size_t val_len, size_t *read_len);

int fs_seteattr_on(PVFS_fs_id fs_id, char *fs_path,
                   PVFS_credential *credential, const char *name,
                   const char *val);

int fs_find_files_on(PVFS_fs_id fs_id,
    char *fs_path, 
                  PVFS_credential *credential,              
                  PVFS_ds_position *token,
                  int32_t incount,
                  int32_t *outcount,
                  char **filename_array,
                  PVFS_sys_attr *attr_array);

int fs_get_diskfreespace_on(PVFS_fs_id fs_id,
    PVFS_credential *credential,
                         PVFS_size *free_bytes, 
                         PVFS_size *total_bytes);

/* number of file systems known to the client (tab entries + URI) */
int fs_count(void);

/* fs_id of the n-th known file system that was added successfully;
   returns PVFS_FS_ID_NULL if none */
PVFS_fs_id fs_get_id_by_index(int n);

/* look up an added file system by pvfs2tab file system name */
int fs_find_by_name(const char *fs_name, PVFS_fs_id *fs_id);

/* add (or reuse) a file system given a config server URI such as
   "tcp://host:3334" and a file system name */
int fs_add_uri(const char *server, const char *fs_name,
               const char *mnt_dir, PVFS_fs_id *fs_id,
               char *error_msg, size_t error_msg_len);

int fs_finalize();

#endif