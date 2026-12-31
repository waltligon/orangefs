/*
 * (C) 2010-2022 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */
   
/*
 * User cache functions - to speed credential lookup, the 
 * OrangeFS credential (UID/groups) are cached with the username.
 * Cache entries from certificates expire when the certificate 
 * expires.
 */

#include <Windows.h>
#include <sddl.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include <openssl/asn1.h>

#include "pvfs2-types.h"
#include "gen-locks.h"
#include "security-util.h"

#include "client-service.h"
#include "user-cache.h"
#include "cred.h"

/* amount of time cache mgmt thread sleeps (ms) */
#define USER_THREAD_SLEEP_TIME    60000

static HANDLE user_cache_stop_event;

void user_cache_thread_prepare(void)
{
    if (user_cache_stop_event == NULL)
        user_cache_stop_event = CreateEvent(NULL, TRUE, FALSE, NULL);
    else
        ResetEvent(user_cache_stop_event);
}

void user_cache_thread_stop(void)
{
    if (user_cache_stop_event != NULL)
        SetEvent(user_cache_stop_event);
}

extern PORANGEFS_OPTIONS goptions;

struct qhash_table *user_cache;

gen_mutex_t user_cache_mutex;

int user_compare(const void *key, 
                 struct qhash_head *link)
{
    struct user_entry *entry = qhash_entry(link, struct user_entry, hash_link);

    return !stricmp((char *) key, entry->user_name);
}

int add_cache_user(char *user_name, 
             PVFS_credential *credential,
             ASN1_UTCTIME *expires)
{
    struct qhash_head *link;
    struct user_entry *entry;

    /* search for existing entry -- delete if found */
    gen_mutex_lock(&user_cache_mutex);
    link = qhash_search(user_cache, user_name);
    if (link != NULL)
    {        
        client_debug("   add_cache_user: deleting user %s\n", user_name);
        qhash_del(link);
        free(qhash_entry(link, struct user_entry, hash_link));
    }
    gen_mutex_unlock(&user_cache_mutex);

    /* allocate entry */
    entry = (struct user_entry *) calloc(1, sizeof(struct user_entry));
    if (entry == NULL)
    {
        client_debug("   add_cache_user: out of memory\n");
        return -1;
    }
            
    /* add to hash table */
    strncpy(entry->user_name, user_name, 256);
    PINT_copy_credential(credential, &(entry->credential));

    /* set timeout of cache entry no greater than credential timeout */
    entry->expires = expires;
    if (entry->expires == NULL && credential->timeout > 0)
    {
        entry->expires = ASN1_UTCTIME_new();
        if (entry->expires == NULL)
        {
            client_debug("   add_cache_user: out of memory\n");
            return -1;
        }
        ASN1_UTCTIME_set(entry->expires, credential->timeout);
    }
    if (entry->expires != NULL && 
        ASN1_UTCTIME_cmp_time_t(entry->expires, credential->timeout) == 1)
    {
        ASN1_UTCTIME_free(entry->expires);
        entry->expires = ASN1_UTCTIME_new();
        if (entry->expires == NULL)
        {
            client_debug("   add_cache_user: out of memory\n");
            return -1;
        }
        client_debug("   add_cache_user: setting timeout to %u\n", credential->timeout);
        ASN1_UTCTIME_set(entry->expires, credential->timeout);
    }
    
    gen_mutex_lock(&user_cache_mutex);
    qhash_add(user_cache, &entry->user_name, &entry->hash_link);
    if (goptions->user_mode != USER_MODE_SERVER)
    {
        client_debug("   add_cache_user: adding user %s (%u:%u) (expires %s)\n", 
        user_name, credential->userid, credential->group_array[0], 
        entry->expires != NULL ? (char *) entry->expires->data : "never");
    }
    else
    {
        client_debug("   add_cache_user: adding user %s (expires %s)\n", 
        user_name, entry->expires != NULL ? (char *) entry->expires->data : "never");
    }
    gen_mutex_unlock(&user_cache_mutex);

    return 0;
}

int get_cache_user(char *user_name, 
                    PVFS_credential *credential)
{
    struct qhash_head *link;
    struct user_entry *entry;

    /* locate user by user_name */
    gen_mutex_lock(&user_cache_mutex);
    link = qhash_search(user_cache, user_name);
    if (link != NULL)
    {
        /* if cache hit -- return credential */
        entry = qhash_entry(link, struct user_entry, hash_link);
        /* an expired credential must be minted again, not reused */
        if ((entry->expires != NULL &&
             ASN1_UTCTIME_cmp_time_t(entry->expires, time(NULL)) == -1) ||
            (entry->credential.timeout > 0 &&
             (PVFS_time) time(NULL) >= entry->credential.timeout))
        {
            PVFS_credential fresh;
            PVFS_gid gid = entry->credential.num_groups > 0 ?
                           entry->credential.group_array[0] : 0;
            PVFS_uid uid = entry->credential.userid;

            memset(&fresh, 0, sizeof(fresh));
            if (goptions->user_mode == USER_MODE_LIST &&
                init_credential(uid, &gid, 1, NULL, NULL, &fresh) == 0)
            {
                PINT_cleanup_credential(&entry->credential);
                entry->credential = fresh;
                if (entry->expires != NULL)
                    ASN1_UTCTIME_set(entry->expires, fresh.timeout);
                PINT_copy_credential(&entry->credential, credential);
                gen_mutex_unlock(&user_cache_mutex);
                return 0;
            }
            gen_mutex_unlock(&user_cache_mutex);
            return 1;
        }
        PINT_copy_credential(&(entry->credential), credential);
        if (goptions->user_mode != USER_MODE_SERVER)
        {
            client_debug("   get_cache_user: hit for %s (%u:%u)\n", user_name,
                credential->userid, credential->group_array[0]);
        }
        else
        {
            client_debug("   get_cache_user: hit for %s\n", user_name);
        }

        gen_mutex_unlock(&user_cache_mutex);

        return 0;
    }

    gen_mutex_unlock(&user_cache_mutex);

    /* cache miss */
    return 1;
}

/* remove user entry -- note user_cache_mutex 
   should be locked */
/* *** not currently needed
int remove_user(char *user_name)
{
    struct qhash_head *link; 
    
    link = qhash_search_and_remove(user_cache, user_name);
    if (link != NULL)
    {
        free(qhash_entry(link, struct user_entry, hash_link));
    }

    return 0;
}
*/

void user_cache_flush(void)
{
    int i;
    struct qhash_head *head;
    struct user_entry *entry;

    if (user_cache == NULL)
        return;

    gen_mutex_lock(&user_cache_mutex);
    for (i = 0; i < user_cache->table_size; i++)
    {
        while ((head = qhash_search_at_index(user_cache, i)) != NULL)
        {
            entry = qhash_entry(head, struct user_entry, hash_link);
            qhash_del(head);
            PINT_cleanup_credential(&(entry->credential));
            if (entry->expires != NULL)
                ASN1_UTCTIME_free(entry->expires);
            free(entry);
        }
    }
    gen_mutex_unlock(&user_cache_mutex);
}

static HANDLE user_cache_reload_event;
static HANDLE user_cache_reload_thread;
static volatile LONG user_cache_reload_stop_flag;

static DWORD WINAPI user_cache_reload_thread_main(LPVOID unused)
{
    HANDLE waits[2];

    (void) unused;
    waits[0] = user_cache_reload_event;
    waits[1] = user_cache_stop_event;
    while (!user_cache_reload_stop_flag)
    {
        DWORD n = 2;
        DWORD rc;

        if (waits[1] == NULL)
            n = 1;
        rc = WaitForMultipleObjects(n, waits, FALSE, INFINITE);
        if (user_cache_reload_stop_flag)
            break;
        if (rc == WAIT_OBJECT_0)
        {
            /* Reset first: a renewal signalled while the flush runs must
               cause another flush, not be lost. */
            ResetEvent(user_cache_reload_event);
            user_cache_flush();
        }
        else
            break;
    }
    return 0;
}

void user_cache_reload_start(void)
{
    PSECURITY_DESCRIPTOR sd = NULL;
    SECURITY_ATTRIBUTES sa;

    if (user_cache_reload_thread != NULL)
        return;

    /* The agent runs as LocalSystem and signals this event after a
       certificate renewal. Open mounts stay up; the next request
       reloads the certificate and key.
       Only SYSTEM and Administrators may open the event. A NULL DACL
       would let any local user flush every user's credentials at will.
       If the name already exists another process created it first
       (squatting); do not use an object this service does not own. */
    if (!ConvertStringSecurityDescriptorToSecurityDescriptorA(
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)", SDDL_REVISION_1, &sd, NULL))
    {
        report_error("reload event security descriptor failed: ",
                     GetLastError());
        return;
    }
    sa.nLength = sizeof(sa);
    sa.lpSecurityDescriptor = sd;
    sa.bInheritHandle = FALSE;
    user_cache_reload_event = CreateEventA(&sa, TRUE, FALSE,
                                           "Global\\OrangeFSClientReloadCreds");
    LocalFree(sd);
    if (user_cache_reload_event != NULL &&
        GetLastError() == ERROR_ALREADY_EXISTS)
    {
        CloseHandle(user_cache_reload_event);
        user_cache_reload_event = NULL;
        report_error("reload event already exists; credential reload "
                     "disabled: ", ERROR_ALREADY_EXISTS);
        return;
    }
    if (user_cache_reload_event == NULL)
        return;
    user_cache_reload_stop_flag = 0;
    user_cache_reload_thread = CreateThread(NULL, 0, user_cache_reload_thread_main,
                                            NULL, 0, NULL);
}

void user_cache_reload_stop(void)
{
    InterlockedExchange(&user_cache_reload_stop_flag, 1);
    if (user_cache_reload_event != NULL)
        SetEvent(user_cache_reload_event);
    if (user_cache_reload_thread != NULL)
    {
        WaitForSingleObject(user_cache_reload_thread, 5000);
        CloseHandle(user_cache_reload_thread);
        user_cache_reload_thread = NULL;
    }
    if (user_cache_reload_event != NULL)
    {
        CloseHandle(user_cache_reload_event);
        user_cache_reload_event = NULL;
    }
}

unsigned int user_cache_thread(void *options)
{
    int i;
    struct qhash_head *head;
    struct user_entry *entry;
    time_t now;

    if (user_cache_stop_event == NULL)
        user_cache_stop_event = CreateEvent(NULL, TRUE, FALSE, NULL);

    /* remove expired user entries from user cache */
    do
    {
        if (user_cache_stop_event != NULL &&
            WaitForSingleObject(user_cache_stop_event,
                                USER_THREAD_SLEEP_TIME) == WAIT_OBJECT_0)
            break;
        if (user_cache_stop_event == NULL)
            Sleep(USER_THREAD_SLEEP_TIME);

        client_debug("user_cache_thread: checking\n");

        now = time(NULL);

        gen_mutex_lock(&user_cache_mutex);
        for (i = 0; i < user_cache->table_size; i++)
        {
            head = qhash_search_at_index(user_cache, i);
            if (head != NULL)
            {    
                entry = qhash_entry(head, struct user_entry, hash_link);
                if (entry->expires != NULL && 
                    ASN1_UTCTIME_cmp_time_t(entry->expires, now) == -1)
                {   
                    client_debug("user_cache_thread: removing %s\n", entry->user_name);
                    qhash_del(head);
                    PINT_cleanup_credential(&(entry->credential));
                    ASN1_UTCTIME_free(entry->expires);
                    free(entry);
                }
            }
        }
        gen_mutex_unlock(&user_cache_mutex);

        client_debug("user_cache_thread: check complete\n");

    } while (1);

    return 0;
}
