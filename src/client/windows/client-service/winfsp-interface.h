/*
 * (C) 2026 Omnibond Systems, LLC
 *
 * See COPYING in top-level directory.
 */

/*
 * WinFsp file system backend for the Windows client (replaces the
 * Dokan v1 backend). One FSP_FILE_SYSTEM and dispatcher per configured
 * mount; every callback finds its mount through
 * FSP_FILE_SYSTEM::UserContext.
 */

#ifndef __WINFSP_INTERFACE_H
#define __WINFSP_INTERFACE_H

#include "client-service.h"

/* Start every configured mount and block until winfsp_request_stop()
   is called (service stop, shutdown or console Ctrl+C), then unmount
   all of them. Returns 0 if at least one mount ran. */
int winfsp_run(PORANGEFS_OPTIONS options);

/* Ask winfsp_run() to tear down all mounts and return. Safe to call
   from a service control handler or a console control handler. */
void winfsp_request_stop(void);

/* Number of mounts currently dispatching (for status reporting). */
int winfsp_running_mounts(void);

#endif
