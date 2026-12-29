/*
 * Fallback AIO implementations cannot store completion status in struct
 * aiocb on platforms whose aiocb has no __error_code / __return_value
 * fields (Darwin). Keep that status beside the control block instead of
 * treating a missing field as a zero-length transfer.
 */
#ifndef DBPF_AIO_STATUS_H
#define DBPF_AIO_STATUS_H

#include <aio.h>
#include <sys/types.h>

void dbpf_aiocb_status_set(struct aiocb *cb, int error, ssize_t ret);
int dbpf_aiocb_status_error(const struct aiocb *cb);
ssize_t dbpf_aiocb_status_return(struct aiocb *cb);

#endif
