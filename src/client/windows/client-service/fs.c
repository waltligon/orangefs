/*
 * (C) 2010-2022 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/* 
 * Client Service - file system routines 
 * These routines provide a layer of abstraction between the Dokan
 * callbacks (dokan-interface.c) and OrangeFS. 
 */

#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

#include "pvfs2.h"
#include "str-utils.h"

#include "client-service.h"

const PVFS_util_tab *tab;

int sys_get_symlink_attr(char *fs_path,
                         char *target,
                         PVFS_object_ref *ref, 
                         PVFS_credential *credential,
                         PVFS_sys_attr *attr);

/* split path into base dir and entry name components */
int split_path(char *fs_path, 
               char *base_dir,
               size_t base_dir_len,
               char *entry_name,
               size_t entry_name_len)
{
    int ret;

    /* get base dir */
    ret = PINT_get_base_dir(fs_path, base_dir, (int) base_dir_len);

    if (ret != 0)
        return ret;

    /* get entry name */
    ret = PINT_remove_base_dir(fs_path, entry_name, (int) entry_name_len);

    return ret;
}

/* Known file systems: every pvfs2tab entry plus file systems added by
   URI for multi-mount configurations. The list is built during
   single-threaded startup (fs_initialize, fs_add_uri) before any file
   system dispatcher runs and is read-only afterwards. */
#define FS_MAX_FILESYSTEMS 32

static struct {
    struct PVFS_sys_mntent *mntent;
    int added;          /* PVFS_sys_fs_add succeeded */
    int from_uri;       /* allocated by fs_add_uri */
} fs_list[FS_MAX_FILESYSTEMS];
static int fs_list_count = 0;
static int fs_sys_initialized = 0;

static int fs_sys_init(char *error_msg, size_t error_msg_len)
{
    char errbuf[256];
    int ret;

    if (fs_sys_initialized)
        return 0;

    ret = PVFS_sys_initialize(GOSSIP_NO_DEBUG);
    if (ret < 0)
    {
        PVFS_strerror_r(ret, errbuf, 256);
        _snprintf(error_msg, error_msg_len, "fs_initialize: PVFS_sys_initialize "
            "returned '%s' (%d)", errbuf, ret);
        return ret;
    }
    fs_sys_initialized = 1;
    /* The WinFsp backend handles OFSENC1 objects, so declare encryption
       awareness for every request, including plain creates and renames
       made before the encryption store is first used. */
    PVFS_sys_enc_set_aware(1);

    return 0;
}

/* initialize file systems */
int fs_initialize(const char *tabfile, 
                  char *error_msg,
                  size_t error_msg_len)
{
    int ret, i;

    /* read tab file */
    tab = PVFS_util_parse_pvfstab(tabfile);
    if (!tab)
    {
        _snprintf(error_msg, error_msg_len, "fs_initialize: failed to parse %s", 
            tabfile);
        return -1;
    }

    /* initialize PVFS */
    ret = fs_sys_init(error_msg, error_msg_len);
    if (ret != 0)
        return ret;

    /* add every file system in the tab file; the first entry is
       required (single-mount compatibility), the others are optional
       and only fail the mounts that reference them */
    fs_list_count = 0;
    for (i = 0; i < tab->mntent_count && fs_list_count < FS_MAX_FILESYSTEMS;
         i++)
    {
        ret = PVFS_sys_fs_add(&tab->mntent_array[i]);
        if (ret != 0 && i == 0)
        {
            _snprintf(error_msg, error_msg_len, "fs_initialize: could not initialize "
                "file system from %s.\n\nCheck whether file system is running and "
                "network route from client to server", tab->tabfile_name);

            PINT_release_pvfstab();
            PVFS_sys_finalize();
            fs_sys_initialized = 0;
            return ret;
        }
        fs_list[fs_list_count].mntent = &tab->mntent_array[i];
        fs_list[fs_list_count].added = (ret == 0);
        fs_list[fs_list_count].from_uri = 0;
        fs_list_count++;
    }

    return 0;
}

int fs_count(void)
{
    return fs_list_count;
}

PVFS_fs_id fs_get_id_by_index(int n)
{
    int i, k = 0;

    for (i = 0; i < fs_list_count; i++)
    {
        if (!fs_list[i].added)
            continue;
        if (k++ == n)
            return fs_list[i].mntent->fs_id;
    }

    return PVFS_FS_ID_NULL;
}

int fs_find_by_name(const char *fs_name, PVFS_fs_id *fs_id)
{
    int i;

    if (fs_name == NULL || fs_id == NULL)
        return -PVFS_EINVAL;

    for (i = 0; i < fs_list_count; i++)
    {
        if (fs_list[i].added && !fs_list[i].from_uri &&
            strcmp(fs_list[i].mntent->pvfs_fs_name, fs_name) == 0)
        {
            *fs_id = fs_list[i].mntent->fs_id;
            return 0;
        }
    }

    return -PVFS_ENOENT;
}

int fs_add_uri(const char *server, const char *fs_name,
               const char *mnt_dir, PVFS_fs_id *fs_id,
               char *error_msg, size_t error_msg_len)
{
    struct PVFS_sys_mntent *mntent;
    char errbuf[256];
    int i, ret;

    if (server == NULL || fs_name == NULL || fs_id == NULL)
        return -PVFS_EINVAL;

    /* reuse an existing entry for the same server and file system */
    for (i = 0; i < fs_list_count; i++)
    {
        struct PVFS_sys_mntent *m = fs_list[i].mntent;

        if (fs_list[i].added && m->num_pvfs_config_servers > 0 &&
            strcmp(m->pvfs_fs_name, fs_name) == 0 &&
            strncmp(m->pvfs_config_servers[0], server, strlen(server)) == 0)
        {
            *fs_id = m->fs_id;
            return 0;
        }
    }

    if (fs_list_count >= FS_MAX_FILESYSTEMS)
    {
        _snprintf(error_msg, error_msg_len, "fs_add_uri: too many file systems");
        return -PVFS_ENOMEM;
    }

    ret = fs_sys_init(error_msg, error_msg_len);
    if (ret != 0)
        return ret;

    mntent = PVFS_util_gen_mntent((char *) server, (char *) fs_name);
    if (mntent == NULL)
        return -PVFS_ENOMEM;
    mntent->the_pvfs_config_server = mntent->pvfs_config_servers[0];
    mntent->integrity_check = 1;
    mntent->default_num_dfiles = 0;
    mntent->fs_id = PVFS_FS_ID_NULL;
    if (mnt_dir != NULL)
        mntent->mnt_dir = strdup(mnt_dir);
    mntent->mnt_opts = strdup("rw");

    ret = PVFS_sys_fs_add(mntent);
    if (ret != 0)
    {
        PVFS_strerror_r(ret, errbuf, 256);
        _snprintf(error_msg, error_msg_len, "fs_add_uri: could not add %s/%s: "
            "'%s' (%d)", server, fs_name, errbuf, ret);
        free(mntent->mnt_dir);
        free(mntent->mnt_opts);
        /* PVFS_util_gen_mntent_release frees mntent itself. */
        PVFS_util_gen_mntent_release(mntent);
        return ret;
    }

    fs_list[fs_list_count].mntent = mntent;
    fs_list[fs_list_count].added = 1;
    fs_list[fs_list_count].from_uri = 1;
    fs_list_count++;
    *fs_id = mntent->fs_id;

    return 0;
}

static void fs_release_uri_mntents(void)
{
    int i;

    for (i = 0; i < fs_list_count; i++)
    {
        if (fs_list[i].from_uri)
        {
            PVFS_sys_fs_remove(fs_list[i].mntent);
            free(fs_list[i].mntent->mnt_dir);
            free(fs_list[i].mntent->mnt_opts);
            fs_list[i].mntent->mnt_dir = NULL;
            fs_list[i].mntent->mnt_opts = NULL;
            /* PVFS_util_gen_mntent_release frees the mntent. A second
               free here corrupted the heap on service and console stop. */
            PVFS_util_gen_mntent_release(fs_list[i].mntent);
        }
        fs_list[i].mntent = NULL;
        fs_list[i].added = 0;
    }
    fs_list_count = 0;
}

struct PVFS_sys_mntent *fs_get_mntent(PVFS_fs_id fs_id)
{
    int i;

    /* fs_id 0 (legacy callers): first file system */
    for (i = 0; i < fs_list_count; i++)
    {
        if (!fs_list[i].added)
            continue;
        if (fs_id == 0 || fs_list[i].mntent->fs_id == fs_id)
            return fs_list[i].mntent;
    }

    return (tab != NULL && fs_id == 0) ? &tab->mntent_array[0] : NULL;
}

PVFS_fs_id fs_get_id(int fs_num)
{
    PVFS_fs_id id = fs_get_id_by_index(fs_num);

    return id == PVFS_FS_ID_NULL ? 0 : id;
}

char *fs_get_name(int fs_num)
{
    PVFS_fs_id id = fs_get_id_by_index(fs_num);
    struct PVFS_sys_mntent *mntent = id == PVFS_FS_ID_NULL ? NULL :
        fs_get_mntent(id);

    return mntent ? mntent->pvfs_fs_name : "PVFS2";
}

int fs_resolve_path(const char *local_path, 
                    char *fs_path,
                    size_t fs_path_max)
{
    char *inptr, *outptr;
    size_t count;

    if (local_path == NULL || fs_path == NULL ||
        fs_path_max == 0)
        return -1;

    /* remove drive: if necessary */
    if (strlen(local_path) >= 2 && local_path[1] == ':')
        inptr = (char *) local_path + 2;
    else
        inptr = (char *) local_path;

    /* translate \'s to /'s */
    for (outptr = fs_path, count = 0; 
         *inptr && (count < fs_path_max);
         inptr++, outptr++, count++)
    {
        if (*inptr == '\\')            
            *outptr = '/';
        else
            *outptr = *inptr;
    }
    *outptr = '\0';

    return 0;
}

#define FS_MAX_LINKS    256

/* Workaround to follow PVFS2 file links */
int sys_lookup_follow_links(PVFS_fs_id fs_id,
                            char *fs_path,
                            PVFS_credential *credential,
                            PVFS_sysresp_lookup *resp,
                            PVFS_sys_attr *attr)
{
    char *real_path, *link_path;
    PVFS_sysresp_getattr resp_getattr;
    int ret, link_flag, count;

    if (fs_path == NULL || strlen(fs_path) == 0 || credential == NULL ||
        resp == NULL)
        return -1;

    /* copy to be used for link paths */
    real_path = strdup(fs_path);
    count = 0;
    do 
    {
        link_flag = FALSE;

        /* lookup the given path on the FS */
        ret = PVFS_sys_lookup(fs_id, real_path, credential, resp,
            PVFS2_LOOKUP_LINK_NO_FOLLOW, NULL);
        if (ret != 0)
            break;

        /* check if it's a link */
        memset(&resp_getattr, 0, sizeof(resp_getattr));
        ret = PVFS_sys_getattr(resp->ref, PVFS_ATTR_SYS_ALL_NOHINT, credential,
            &resp_getattr, NULL);
        if (ret != 0)
            break;

        if (resp_getattr.attr.link_target != NULL)
        {
            /* we have a link -- compute the target */
            link_flag = TRUE;
            link_path = (char *) malloc(PVFS_PATH_MAX + 4);
            if (link_path == NULL)
            {
                PVFS_util_release_sys_attr(&resp_getattr.attr);
                ret = -PVFS_ENOMEM;
                break;
            }
            /* if link target is not absolute, prepend path */
            memset(link_path, 0, PVFS_PATH_MAX + 4);
            if (resp_getattr.attr.link_target[0] != '/')
            {
                char *lastslash = strrchr(real_path, '/');
                if (lastslash)
                {
                    /* copy path including slash */
                    strncpy(link_path, real_path, lastslash - real_path + 1);
                    strncat(link_path, resp_getattr.attr.link_target, 
                        PVFS_PATH_MAX - strlen(link_path));
                }
                else
                {
                    free(link_path);
                    PVFS_util_release_sys_attr(&resp_getattr.attr);
                    ret = -PVFS_EINVAL;                    
                    break;
                }
            }
            else
            {
                /* use absolute link target */
                strncpy(link_path, resp_getattr.attr.link_target, PVFS_PATH_MAX);
            }
            link_path[PVFS_PATH_MAX-1] = '\0';
            /* get file name */
            free(real_path);
            real_path = (char *) malloc(PVFS_PATH_MAX + 4);
            ret = PVFS_util_resolve(link_path, &fs_id, real_path, PVFS_PATH_MAX);
            if (ret == -PVFS_ENOENT)
            {
                /* link may not include the mount point, e.g. /mnt/pvfs2.
                   in this case just use link_path */
                strncpy(real_path, link_path, PVFS_PATH_MAX);
                ret = 0;
            }
            free(link_path);
            /* free attr buffer */            
            PVFS_util_release_sys_attr(&resp_getattr.attr);
        }
        else
        {
            /* copy the attr to the buffer */
            if (attr != NULL)
            {
                memcpy(attr, &resp_getattr.attr, sizeof(PVFS_sys_attr));
            }
            else
            {
                PVFS_util_release_sys_attr(&resp_getattr.attr);
            }
        }                
    } while (ret == 0 && link_flag && (++count) < FS_MAX_LINKS);

    free(real_path);

    if (ret == 0 && count >= FS_MAX_LINKS)
    {
        ret = -PVFS_EMLINK;
    }

    return ret;
}

/* get the attributes of the target of a symlink */
int sys_get_symlink_attr(char *fs_path,
                         char *target,
                         PVFS_object_ref *ref, 
                         PVFS_credential *credential,
                         PVFS_sys_attr *attr)
{
    int ret;
    char link_path[PVFS_PATH_MAX + 4];
    PVFS_sysresp_lookup resp_lookup;

    if (fs_path == NULL || target == NULL || ref == NULL ||
        credential == NULL || attr == NULL)
    {
        return -PVFS_EINVAL;
    }

    if (strlen(fs_path) == 0 || strlen(target) == 0)
    {
        return -PVFS_EINVAL;
    }

    /* if target is relative, append to fs_path */
    memset(link_path, 0, PVFS_PATH_MAX+4);
    if (target[0] != '/') 
    {
        strncpy(link_path, fs_path, PVFS_PATH_MAX);        
        if (link_path[strlen(link_path)-1] != '/')
        {
            strcat(link_path, "/");
        }
        strncat(link_path, target, PVFS_PATH_MAX - strlen(link_path));
    }
    else
    {
        PVFS_fs_id fs_id;
        /* use PVFS_util_resolve to remove preceding mount point */
        ret = PVFS_util_resolve(target, &fs_id, link_path, PVFS_PATH_MAX);
        if (ret == -PVFS_ENOENT)
        {
            /* just use target as path */
            strncpy(link_path, target, PVFS_PATH_MAX);
        }
        else if (ret != 0)
        {
            return ret;
        }
    }

    /* lookup the target and retrieve the attributes */
    ret = sys_lookup_follow_links(ref->fs_id, link_path, credential, &resp_lookup, 
        attr);

    return ret;
}


/* lookup PVFS file path 
   returns 0 and handle if exists */
int fs_lookup_on(PVFS_fs_id fs_id,
    char *fs_path,
              PVFS_credential *credential,
              PVFS_handle *handle)
{
    PVFS_sysresp_lookup resp;
    int ret;

    if (fs_path == NULL || credential == NULL || handle == NULL)
        return -1;

    /* lookup the given path on the FS - do not follow links */
    ret = PVFS_sys_lookup(fs_id, fs_path, credential, &resp,
        PVFS2_LOOKUP_LINK_NO_FOLLOW, NULL);

    if (ret == 0)
        *handle = resp.ref.handle;

    return ret;
}

/* create file with specified path
      returns 0 and handle on success */
int fs_create_on(PVFS_fs_id fs_id,
    char *fs_path,
              PVFS_credential *credential,
              PVFS_handle *handle,
              unsigned int perms)
{    
    char *base_dir, *entry_name;
    size_t len;
    PVFS_sysresp_lookup resp_lookup;
    PVFS_object_ref parent_ref;
    int ret;
    PVFS_sys_attr attr;
    PVFS_sysresp_create resp_create;

    if (fs_path == NULL || strlen(fs_path) == 0 || credential == NULL)
        return -PVFS_EINVAL;
    
    /* cannot be only a dir */
    if (fs_path[strlen(fs_path)-1] == '/')
        return -PVFS_EINVAL;

    /* split path into path and file components */
    len = strlen(fs_path) + 1;
    base_dir = (char *) malloc(len);    
    entry_name = (char *) malloc(len);
    if (base_dir == NULL || entry_name == NULL)
    {
        ret = -PVFS_ENOMEM;
        goto fs_create_exit;
    }
    ret = split_path(fs_path, base_dir, len, entry_name, len);
    if (ret != 0)
        goto fs_create_exit;

    /* lookup parent path - follow links */
    ret = sys_lookup_follow_links(fs_id, base_dir, credential, 
        &resp_lookup, NULL);
    if (ret != 0)
        goto fs_create_exit;

    parent_ref.fs_id = resp_lookup.ref.fs_id;
    parent_ref.handle = resp_lookup.ref.handle;

    /* create file */
    memset(&attr, 0, sizeof(PVFS_sys_attr));
    attr.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    attr.owner = credential->userid;
    attr.group = credential->group_array[0];
    /* configurable in options */
    attr.perms = perms;
    attr.atime = attr.mtime = attr.ctime = time(NULL);

    ret = PVFS_sys_create(entry_name, parent_ref, attr,
              credential, NULL, &resp_create, NULL, NULL);
    if (ret)
        goto fs_create_exit;

    *handle = resp_create.ref.handle;

fs_create_exit:
    free(entry_name);
    free(base_dir);

    return ret;
}

/* remove specified directory or file */
int fs_remove_on(PVFS_fs_id fs_id,
    char *fs_path,
              PVFS_credential *credential)
{
    char *base_dir, *entry_name;
    size_t len;
    int ret;
    PVFS_sysresp_lookup resp_lookup;
    PVFS_object_ref parent_ref;

    if (fs_path == NULL || strlen(fs_path) == 0 || credential == NULL)
        return -PVFS_EINVAL;

    /* split path into path and file components */
    len = strlen(fs_path) + 1;
    base_dir = (char *) malloc(len);    
    entry_name = (char *) malloc(len);
    if (base_dir == NULL || entry_name == NULL)
    {
        ret = -PVFS_ENOMEM;
        goto fs_remove_exit;
    }
    ret = split_path(fs_path, base_dir, len, entry_name, len);
    if (ret != 0)
        goto fs_remove_exit;

    /* lookup parent entry - follow links */
    ret = sys_lookup_follow_links(fs_id, base_dir, credential, 
        &resp_lookup, NULL);
    if (ret != 0)
        goto fs_remove_exit;

    parent_ref.fs_id = resp_lookup.ref.fs_id;
    parent_ref.handle = resp_lookup.ref.handle;

    ret = PVFS_sys_remove(entry_name, parent_ref, credential, NULL);

fs_remove_exit:
    free(entry_name);
    free(base_dir);

    return ret;
}

int fs_rename_on(PVFS_fs_id fs_id,
    char *old_path, 
              char *new_path,
              PVFS_credential *credential)
{
    char *old_base_dir = NULL, *old_entry_name = NULL,
         *new_base_dir = NULL, *new_entry_name = NULL;
    size_t len;
    int ret;
    PVFS_sysresp_lookup old_resp_lookup, new_resp_lookup;
    PVFS_object_ref old_parent_ref, new_parent_ref;

    if (old_path == NULL || strlen(old_path) == 0 ||
        new_path == NULL || strlen(new_path) == 0 ||
        credential == NULL)
        return -PVFS_EINVAL;

    /* split paths into path and file components */
    len = strlen(old_path) + 1;
    old_base_dir = (char *) malloc(len);    
    old_entry_name = (char *) malloc(len);
    if (old_base_dir == NULL || old_entry_name == NULL)
    {
        ret = -PVFS_ENOMEM;
        goto fs_rename_exit;
    }
    ret = split_path(old_path, old_base_dir, len, old_entry_name, len);
    if (ret != 0)
        goto fs_rename_exit;

    /* lookup parent entry - follow links */
    ret = sys_lookup_follow_links(fs_id, old_base_dir, credential, 
        &old_resp_lookup, NULL);
    if (ret != 0)
        goto fs_rename_exit;

    old_parent_ref.fs_id = old_resp_lookup.ref.fs_id;
    old_parent_ref.handle = old_resp_lookup.ref.handle;

    len = strlen(new_path) + 1;
    new_base_dir = (char *) malloc(len);    
    new_entry_name = (char *) malloc(len);
    if (new_base_dir == NULL || new_entry_name == NULL)
    {
        ret = -PVFS_ENOMEM;
        goto fs_rename_exit;
    }
    ret = split_path(new_path, new_base_dir, len, new_entry_name, len);
    if (ret != 0)
        goto fs_rename_exit;

    /* lookup parent entry - follow links */
    ret = sys_lookup_follow_links(fs_id, new_base_dir, credential, 
        &new_resp_lookup, NULL);
    if (ret != 0)
        goto fs_rename_exit;

    new_parent_ref.fs_id = new_resp_lookup.ref.fs_id;
    new_parent_ref.handle = new_resp_lookup.ref.handle;

    /* rename/move the file */
    ret = PVFS_sys_rename(old_entry_name, old_parent_ref, new_entry_name,
                          new_parent_ref, credential, NULL);

fs_rename_exit:
    
    free(new_entry_name);
    free(new_base_dir);
    free(old_entry_name);
    free(old_base_dir);

    return ret;
}

int fs_truncate_on(PVFS_fs_id fs_id,
    char *fs_path,
                PVFS_size size,
                PVFS_credential *credential)
{
    int ret;
    PVFS_sysresp_lookup resp_lookup;

    if (fs_path == NULL || strlen(fs_path) == 0 || credential == NULL)
    {
        return -PVFS_EINVAL;
    }

    /* lookup file - follow links */
    ret = sys_lookup_follow_links(fs_id, fs_path, credential, 
        &resp_lookup, NULL);
    if (ret != 0)
        goto fs_truncate_exit;

    ret = PVFS_sys_truncate(resp_lookup.ref, size, credential, NULL);

fs_truncate_exit:

    return ret;
}

int fs_getattr_on(PVFS_fs_id fs_id,
    char *fs_path,
               PVFS_credential *credential,
               PVFS_sys_attr *attr)
{
    int ret;
    PVFS_sysresp_lookup resp_lookup;

    if (fs_path == NULL || strlen(fs_path) == 0 ||
        attr == NULL || credential == NULL)
        return -PVFS_EINVAL;

    /* lookup file - follow links 
       attributes will be read and placed in attr */
    ret = sys_lookup_follow_links(fs_id, fs_path, credential, 
        &resp_lookup, attr);
    if (ret != 0)
        goto fs_getattr_exit;

    /* free attr bufs */
    PVFS_util_release_sys_attr(attr);
   
fs_getattr_exit:

    return ret;
}

int fs_setattr_on(PVFS_fs_id fs_id,
    char *fs_path,
               PVFS_sys_attr *attr,
               PVFS_credential *credential)
{
    int ret;
    PVFS_sysresp_lookup resp_lookup;

    if (fs_path == NULL || strlen(fs_path) == 0 ||
        attr == NULL || credential == NULL)
        return -PVFS_EINVAL;

    /* lookup file - follow links */
    ret = sys_lookup_follow_links(fs_id, fs_path, credential, 
        &resp_lookup, NULL);
    if (ret != 0)
        goto fs_setattr_exit;

    /* set attributes */
    ret = PVFS_sys_setattr(resp_lookup.ref, *attr, credential, NULL);

fs_setattr_exit:

    return ret;
}

int fs_mkdir_on(PVFS_fs_id fs_id,
    char *fs_path,
             PVFS_credential *credential,
             PVFS_handle *handle,
             unsigned int perms)
{
    char *base_dir, *entry_name;
    size_t len;
    PVFS_sysresp_lookup resp_lookup;
    PVFS_object_ref parent_ref;
    PVFS_sys_attr attr;
    PVFS_sysresp_mkdir resp_mkdir;
    int ret;

    if (fs_path == NULL || strlen(fs_path) == 0 || credential == NULL)
        return -PVFS_EINVAL;
    
    /* split path into path and file components */
    len = strlen(fs_path) + 1;
    base_dir = (char *) malloc(len);    
    entry_name = (char *) malloc(len);
    if (base_dir == NULL || entry_name == NULL)
    {
        ret = -PVFS_ENOMEM;
        goto fs_mkdir_exit;
    }
    ret = split_path(fs_path, base_dir, len, entry_name, len);
    if (ret != 0)
        goto fs_mkdir_exit;

    /* lookup parent path - follow links */
    ret = sys_lookup_follow_links(fs_id, base_dir, credential, 
        &resp_lookup, NULL);

    if (ret != 0)
        goto fs_mkdir_exit;

    parent_ref.fs_id = resp_lookup.ref.fs_id;
    parent_ref.handle = resp_lookup.ref.handle;

    /* create file */
    memset(&attr, 0, sizeof(PVFS_sys_attr));
    attr.mask = PVFS_ATTR_SYS_ALL_SETABLE;
    attr.owner = credential->userid;
    attr.group = credential->group_array[0];
    /* configurable in options */
    attr.perms = perms;
    attr.atime = attr.mtime = attr.ctime = time(NULL);

    ret = PVFS_sys_mkdir(entry_name, parent_ref, attr, credential,
                         &resp_mkdir, NULL);

    if (ret == 0)
        *handle = resp_mkdir.ref.handle;

fs_mkdir_exit:
    free(entry_name);
    free(base_dir);

    return ret;
}

/* NOTE: deprecated... use fs_io2 */
int fs_io_on(PVFS_fs_id fs_id,
    enum PVFS_io_type io_type,
          char *fs_path,
          void *buffer,
          size_t buffer_len,
          uint64_t offset,
          PVFS_size *op_len,
          PVFS_credential *credential)
{
    PVFS_sysresp_lookup resp_lookup;    
    PVFS_Request file_req, mem_req;
    PVFS_object_ref object_ref;
    PVFS_sysresp_io resp_io;
    int ret;

    if (fs_path == NULL || strlen(fs_path) == 0 ||
        buffer == NULL || credential == NULL)
        return -PVFS_EINVAL;

    /* lookup file - follow links */
    ret = sys_lookup_follow_links(fs_id, fs_path, credential, 
        &resp_lookup, NULL);
    if (ret != 0)
        goto fs_io_exit;

    /* copy object ref */
    object_ref.fs_id = resp_lookup.ref.fs_id;
    object_ref.handle = resp_lookup.ref.handle;

    /* get memory buffer */
    file_req = PVFS_BYTE;

    ret = PVFS_Request_contiguous((int32_t) buffer_len, PVFS_BYTE, &mem_req);
    if (ret != 0)
        goto fs_io_exit;

    /* perform io operation */
    ret = PVFS_sys_io(object_ref, file_req, offset, buffer, mem_req,
                      credential, &resp_io, io_type, NULL);
    if (ret == 0 && op_len != NULL)
    {
        *op_len = resp_io.total_completed;
    }

    PVFS_Request_free(&mem_req);

fs_io_exit:

    return ret;
}

/* new IO function designed for IO cache */
int fs_io2(enum PVFS_io_type io_type,
           PVFS_object_ref object_ref,
           void *buffer,
           size_t buffer_len,
           uint64_t offset,
           PVFS_size *op_len,
           PVFS_credential *credential)
{
    PVFS_Request file_req, mem_req;
    PVFS_sysresp_io resp_io;
    int ret;

    if (buffer == NULL || credential == NULL)
        return -PVFS_EINVAL;

    file_req = PVFS_BYTE;

    ret = PVFS_Request_contiguous((int32_t) buffer_len, PVFS_BYTE, &mem_req);
    if (ret != 0)
        goto fs_io2_exit;

    ret = PVFS_sys_io(object_ref, file_req, offset, buffer, mem_req, credential, 
        &resp_io, io_type, NULL);

    if (ret == 0 && op_len != NULL)
    {
        *op_len = resp_io.total_completed;
    }

fs_io2_exit:

    PVFS_Request_free(&mem_req);

    return ret;
}

int fs_geteattr_on(PVFS_fs_id fs_id, char *fs_path,
                   PVFS_credential *credential, const char *name,
                   char *val, size_t val_len, size_t *read_len)
{
    PVFS_sysresp_lookup resp;
    PVFS_ds_keyval k, v;
    char key[128];
    int ret;

    if (fs_path == NULL || credential == NULL || name == NULL ||
        val == NULL || read_len == NULL)
        return -PVFS_EINVAL;

    ret = sys_lookup_follow_links(fs_id, fs_path, credential, &resp, NULL);
    if (ret != 0)
        return ret;

    memset(&k, 0, sizeof(k));
    memset(&v, 0, sizeof(v));
    strncpy(key, name, sizeof(key) - 1);
    k.buffer = key;
    k.buffer_sz = (int32_t) strlen(key) + 1;
    v.buffer = val;
    v.buffer_sz = (int32_t) val_len;
    ret = PVFS_sys_geteattr(resp.ref, credential, &k, &v, NULL);
    if (ret == -PVFS_ENOENT || ret == -PVFS_ENODATA)
        return 1;
    if (ret != 0)
        return ret;
    *read_len = (size_t) v.read_sz;
    return 0;
}

int fs_seteattr_on(PVFS_fs_id fs_id, char *fs_path,
                   PVFS_credential *credential, const char *name,
                   const char *val)
{
    PVFS_sysresp_lookup resp;
    PVFS_ds_keyval k, v;
    char key[128];
    int ret;

    if (fs_path == NULL || credential == NULL || name == NULL || val == NULL)
        return -PVFS_EINVAL;

    ret = sys_lookup_follow_links(fs_id, fs_path, credential, &resp, NULL);
    if (ret != 0)
        return ret;

    memset(&k, 0, sizeof(k));
    memset(&v, 0, sizeof(v));
    strncpy(key, name, sizeof(key) - 1);
    k.buffer = key;
    k.buffer_sz = (int32_t) strlen(key) + 1;
    v.buffer = (void *) val;
    v.buffer_sz = (int32_t) strlen(val) + 1;
    return PVFS_sys_seteattr(resp.ref, credential, &k, &v, 0, NULL);
}

int fs_flush_on(PVFS_fs_id fs_id,
    char *fs_path,
             PVFS_credential *credential)
{
    int ret;
    PVFS_sysresp_lookup resp_lookup;

    if (fs_path == NULL || strlen(fs_path) == 0 || credential == NULL)
        return -PVFS_EINVAL;

    /* lookup file - follow links */
    ret = sys_lookup_follow_links(fs_id, fs_path, credential, 
        &resp_lookup, NULL);
    if (ret != 0)
        goto fs_flush_exit;

    /* flush file */
    ret = PVFS_sys_flush(resp_lookup.ref, credential, NULL);

fs_flush_exit:

    return ret;
}

int fs_find_files_on(PVFS_fs_id fs_id,
    char *fs_path, 
                  PVFS_credential *credential,              
                  PVFS_ds_position *token,
                  int32_t incount,
                  int32_t *outcount,
                  char **filename_array,
                  PVFS_sys_attr *attr_array)
{
    int ret, i;
    PVFS_sysresp_lookup resp_lookup;
    PVFS_sysresp_readdirplus resp_readdirplus;
    PVFS_object_ref ref;
    PVFS_sysresp_getattr resp_getattr;

    if (fs_path == NULL || strlen(fs_path) == 0 || token == NULL ||
        outcount == NULL || filename_array == NULL || attr_array == NULL ||
        credential == NULL)
        return -PVFS_EINVAL;

    /* lookup path - follow links */
    ret = sys_lookup_follow_links(fs_id, fs_path, credential, 
        &resp_lookup, NULL);
    if (ret != 0)
        goto fs_readdir_exit;

    /* read up to incount entries, starting with token */
    memset(&resp_readdirplus, 0, sizeof(resp_readdirplus));
    ret = PVFS_sys_readdirplus(resp_lookup.ref, *token, incount, credential, 
                               PVFS_ATTR_SYS_ALL_NOHINT, &resp_readdirplus, NULL);
    if (ret != 0)
        goto fs_readdir_exit;

    /* copy output results */
    *outcount = resp_readdirplus.pvfs_dirent_outcount;
    if (*outcount != 0)
    {
        *token = resp_readdirplus.token;
            
        for (i = 0; i < *outcount; i++)
        {
            strncpy(filename_array[i], resp_readdirplus.dirent_array[i].d_name, PVFS_NAME_MAX);
            if (resp_readdirplus.stat_err_array[i] == 0)
            {
                memcpy(&attr_array[i], &resp_readdirplus.attr_array[i], sizeof(PVFS_sys_attr));
                /* DEBUG
                if (resp_readdirplus.attr_array[i].link_target)
                {
                    DbgPrint("    %s link: %s\n", filename_array[i], resp_readdirplus.attr_array[i].link_target);                    
                }
                */
            }
            else
            {
                /* attempt to get attrs with PVFS_sys_getattr */
                ref.fs_id = fs_id;
                ref.handle = resp_readdirplus.dirent_array[i].handle;
                memset(&resp_getattr, 0, sizeof(PVFS_sysresp_getattr));
                ret = PVFS_sys_getattr(ref, PVFS_ATTR_SYS_ALL_NOHINT, credential,
                    &resp_getattr, NULL);
                if (ret == 0)
                {
                    memcpy(&attr_array[i], &resp_getattr.attr, sizeof(PVFS_sys_attr));                    
                }
                else {
                    break;
                }
            }
            /* get attributes of symbolic link if applicable */
            if (attr_array[i].link_target != NULL)
            {
                ref.fs_id = fs_id;
                ref.handle = resp_readdirplus.dirent_array[i].handle;
                /* note: ignore return code... just use attrs of the symlink */
                sys_get_symlink_attr(fs_path, attr_array[i].link_target, 
                    &ref, credential, &attr_array[i]);
            }
            /* clear allocated fields */
            PVFS_util_release_sys_attr(&attr_array[i]);
        }

        /* free memory */        
        free(resp_readdirplus.dirent_array);
        free(resp_readdirplus.stat_err_array);
        free(resp_readdirplus.attr_array);
    }

fs_readdir_exit:

    return ret;
}

/*
int fs_find_first_file(char *fs_path,
                       PVFS_ds_position *token,
                       PVFS_credential *credential,
                       char *filename,
                       size_t max_name_len)
{
    if (token == NULL)
    {
        return -PVFS_EINVAL;
    }

   *token = PVFS_READDIR_START;
   return fs_find_next_file(fs_path, token, credential, filename, max_name_len);
}
*/

int fs_get_diskfreespace_on(PVFS_fs_id fs_id,
    PVFS_credential *credential,
                         PVFS_size *free_bytes, 
                         PVFS_size *total_bytes)
{
    PVFS_sysresp_statfs resp_statfs;
    int ret;

    if (free_bytes == NULL || total_bytes == NULL || credential == NULL)
    {
        return -PVFS_EINVAL;
    }

    ret = PVFS_sys_statfs(fs_id, credential, &resp_statfs, NULL);

    if (ret == 0)
    {
        *free_bytes = resp_statfs.statfs_buf.bytes_available;
        *total_bytes = resp_statfs.statfs_buf.bytes_total;
    }

    return ret;
}

int fs_finalize()
{
    fs_release_uri_mntents();
    PVFS_sys_finalize();

    return 0;
}

/* single-file-system wrappers (first file system); used by the legacy
   Dokan backend. Multi-mount code calls the *_on variants. */

int fs_lookup(char *fs_path,
              PVFS_credential *credential,
              PVFS_handle *handle)
{
    return fs_lookup_on(fs_get_id(0), fs_path, credential, handle);
}

int fs_create(char *fs_path,
              PVFS_credential *credential,
              PVFS_handle *handle,
              unsigned int perms)
{
    return fs_create_on(fs_get_id(0), fs_path, credential, handle, perms);
}

int fs_remove(char *fs_path,
              PVFS_credential *credential)
{
    return fs_remove_on(fs_get_id(0), fs_path, credential);
}

int fs_rename(char *old_path, 
              char *new_path,
              PVFS_credential *credential)
{
    return fs_rename_on(fs_get_id(0), old_path, new_path, credential);
}

int fs_truncate(char *fs_path,
                PVFS_size size,
                PVFS_credential *credential)
{
    return fs_truncate_on(fs_get_id(0), fs_path, size, credential);
}

int fs_getattr(char *fs_path,
               PVFS_credential *credential,
               PVFS_sys_attr *attr)
{
    return fs_getattr_on(fs_get_id(0), fs_path, credential, attr);
}

int fs_setattr(char *fs_path,
               PVFS_sys_attr *attr,
               PVFS_credential *credential)
{
    return fs_setattr_on(fs_get_id(0), fs_path, attr, credential);
}

int fs_mkdir(char *fs_path,
             PVFS_credential *credential,
             PVFS_handle *handle,
             unsigned int perms)
{
    return fs_mkdir_on(fs_get_id(0), fs_path, credential, handle, perms);
}

int fs_io(enum PVFS_io_type io_type,
          char *fs_path,
          void *buffer,
          size_t buffer_len,
          uint64_t offset,
          PVFS_size *op_len,
          PVFS_credential *credential)
{
    return fs_io_on(fs_get_id(0), io_type, fs_path, buffer, buffer_len, offset, op_len, credential);
}

int fs_flush(char *fs_path,
             PVFS_credential *credential)
{
    return fs_flush_on(fs_get_id(0), fs_path, credential);
}

int fs_find_files(char *fs_path, 
                  PVFS_credential *credential,              
                  PVFS_ds_position *token,
                  int32_t incount,
                  int32_t *outcount,
                  char **filename_array,
                  PVFS_sys_attr *attr_array)
{
    return fs_find_files_on(fs_get_id(0), fs_path, credential, token, incount, outcount, filename_array, attr_array);
}

int fs_get_diskfreespace(PVFS_credential *credential,
                         PVFS_size *free_bytes, 
                         PVFS_size *total_bytes)
{
    return fs_get_diskfreespace_on(fs_get_id(0), credential, free_bytes, total_bytes);
}
