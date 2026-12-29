#include <errno.h>
#include <pthread.h>
#include <string.h>

#include "dbpf-aio-status.h"

#define DBPF_AIO_STATUS_SLOTS 1024

struct dbpf_aio_status_slot
{
    struct aiocb *cb;
    int error;
    ssize_t ret;
    int used;
};

static struct dbpf_aio_status_slot slots[DBPF_AIO_STATUS_SLOTS];
static pthread_mutex_t slots_lock = PTHREAD_MUTEX_INITIALIZER;

static struct dbpf_aio_status_slot *find_slot(const struct aiocb *cb, int alloc)
{
    int i;
    int free_i = -1;
    for (i = 0; i < DBPF_AIO_STATUS_SLOTS; i++)
    {
        if (slots[i].used && slots[i].cb == cb)
        {
            return &slots[i];
        }
        if (!slots[i].used && free_i < 0)
        {
            free_i = i;
        }
    }
    if (alloc && free_i >= 0)
    {
        slots[free_i].used = 1;
        slots[free_i].cb = (struct aiocb *) cb;
        slots[free_i].error = EINPROGRESS;
        slots[free_i].ret = 0;
        return &slots[free_i];
    }
    return NULL;
}

void dbpf_aiocb_status_set(struct aiocb *cb, int error, ssize_t ret)
{
    struct dbpf_aio_status_slot *slot;
    pthread_mutex_lock(&slots_lock);
    slot = find_slot(cb, 1);
    if (slot)
    {
        slot->error = error;
        slot->ret = ret;
    }
    pthread_mutex_unlock(&slots_lock);
}

int dbpf_aiocb_status_error(const struct aiocb *cb)
{
    int error = EINVAL;
    struct dbpf_aio_status_slot *slot;
    pthread_mutex_lock(&slots_lock);
    slot = find_slot(cb, 0);
    if (slot)
    {
        error = slot->error;
    }
    pthread_mutex_unlock(&slots_lock);
    return error;
}

ssize_t dbpf_aiocb_status_return(struct aiocb *cb)
{
    ssize_t ret = -1;
    struct dbpf_aio_status_slot *slot;
    pthread_mutex_lock(&slots_lock);
    slot = find_slot(cb, 0);
    if (slot)
    {
        ret = slot->ret;
        slot->used = 0;
        slot->cb = NULL;
    }
    pthread_mutex_unlock(&slots_lock);
    return ret;
}
