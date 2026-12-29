# OrangeFS Windows Client: WinFsp Backend and Multi-Filesystem Mounts

This document describes the Windows client service built on
[WinFsp](https://winfsp.dev) instead of Dokan v1, and its support for
mounting several OrangeFS file systems, or several subtrees of one file
system, at the same time.

## Status

| Area | State |
|---|---|
| Multi-mount `orangefs.cfg` parsing and validation | Implemented, unit tested (MSVC and gcc) |
| Mount table lifecycle | Implemented, unit tested |
| Path, NTSTATUS, FILETIME and attribute mapping | Implemented, unit tested |
| WinFsp `FSP_FILE_SYSTEM_INTERFACE` backend | Implemented; MSVC `/W3 /WX` compile check and WinFsp import check in CI |
| Service and console startup and teardown for N mounts | Implemented; MSVC compile check in CI |
| End-to-end drive mount against a live OrangeFS server | **Not yet run.** This needs a Windows host with WinFsp installed, a Windows build of `libpvfs2`, and a reachable server (see "Remaining validation") |

Dokan v1 is frozen with the 2.10 client. The Dokan sources
(`dokan-interface.c`, `dokany-interface.c`) and the legacy `client-gui`
are not part of the WinFsp build. They stay in the tree, unchanged, for
2.10 maintenance builds.

## Architecture

    WinFsp kernel driver (winfsp-x64.sys)
            |
    winfsp-x64.dll  -- one FSP_FILE_SYSTEM + dispatcher per mount
            |
    winfsp-interface.c   FSP_FILE_SYSTEM_INTERFACE callbacks
            |                 UserContext -> orangefs_mount_t
            |-- mount-table.c   per-mount fs_id, root handle, serial, state
            |-- mount-config.c  "mount" lines from orangefs.cfg
            |-- winfsp-util.c   path / NTSTATUS / FILETIME / attributes
            |-- cred.c, cert.c, user-cache.c  requestor credential mapping
            |
    fs.c  fs_*_on(fs_id, ...)  ->  PVFS_sys_*  (libpvfs2)

Design points:

* **No global single-mount state.** Each mount has an `orangefs_mount_t`
  with its `fs_id`, root handle, mount point, volume label, read-only
  flag and per-mount security settings. The mount's `FSP_FILE_SYSTEM`
  `UserContext` points to it, and every callback starts from there.
  The process-wide mount table is built once at startup. It is
  read-only while dispatchers run and is torn down only after every
  dispatcher has stopped.
* **Multi-filesystem `fs.c`.** The client registers every pvfs2tab entry
  (not only the first) and can register more file systems by URI.
  Each operation has an `fs_*_on(fs_id, ...)` form. The older
  `fs_*()` names remain as wrappers on the first file system for the
  Dokan backend.
* **Credentials.** On `Create`/`Open`, the requestor's access token (from
  the WinFsp operation context) is mapped to an OrangeFS credential
  through the existing user-list, certificate or LDAP mapping and the
  user cache. That credential is stored in the per-open file context
  and signs every later operation on the handle. A mount with its own
  `key-file` gets credentials re-signed with that key.
* **Security model.** The Windows layer exposes a permissive security
  descriptor. The OrangeFS servers enforce POSIX permissions with the
  requestor's signed credential on every request. `SetSecurity` is
  accepted and ignored, because Windows ACLs are not stored.
  `READONLY` in directory listings reflects the requestor's write
  permission.
* **Fail-closed I/O.** A short write is reported as an error, never as
  partial success. A read at or past end of file returns
  `STATUS_END_OF_FILE`.
* **Paths.** WinFsp volume-relative UTF-16 paths (`\dir\file`) are
  converted to UTF-8 OrangeFS paths under the mount's `root`. The
  converter rejects `.` and `..` components, stream names (`:`),
  invalid UTF-16 and overlong names. Name case is preserved, and the
  volume reports case-sensitive search to match POSIX semantics.

## Configuration (`orangefs.cfg`)

A single legacy line keeps working unchanged:

    mount O:

Repeat `mount` to add more mounts, up to 16:

    mount <mount-point> [<uri> | <fs-name>] [option=value ...]

* `<mount-point>` is a drive letter (`O:`, `o`, `O:\`) or an absolute
  directory such as `C:\mnt\ofs-org-a`. WinFsp creates the directory,
  so it must not exist yet, but its parent must. Use quotes for paths
  with spaces.
* The file system is one of:
  * omitted: the first entry of `orangefstab` / `pvfs2tab`
  * `fs=<name>` or a bare `<name>`: the pvfs2tab entry with that file
    system name
  * `fs=<proto>://<host>:<port>/<fs-name>` or a bare URI: a config
    server not listed in the tab file (`tcp`, `ib` or `portals`)
* Options:

| Option | Meaning |
|---|---|
| `label=<text>` | Volume label (1-31 characters). Defaults to the file system name |
| `root=/path` | Export only this subtree (project or namespace scoping) |
| `security-mode=default\|key\|certificate` | Per-mount override |
| `key-file=<path>` | Per-mount client key (key mode) |
| `signing-alg=<alg>` | Per-mount signature algorithm (`auto`, `ed25519`, ...) |
| `read-only=yes\|no` | Mount the volume read-only |

Global security keywords (same meaning as the Linux client):

| Keyword | Meaning |
|---|---|
| `security-mode none\|default\|key\|certificate\|cert\|pki` | `none`/`default` leave credentials unsigned. `key` signs every credential in-process with `key-file`. `certificate`/`cert`/`pki` attach the user certificate and sign with that user's key |
| `key-file <path>` | PEM private key used in key mode (Ed25519, ECDSA P-256/P-384, or RSA-PSS) |
| `signing-alg <alg>` | `auto`, `ed25519`, `ecdsa-p256-sha256`, `ecdsa-p384-sha384`, `rsa-pss-sha256`, `rsa-pss-sha384`, or `legacy-rsa-sha1` |
| `security-timeout <seconds>` | Credential lifetime. Defaults to the protocol maximum |
| `user-mode list\|certificate\|server` | How a Windows user is mapped. Certificate security uses `server` unless `certificate` is set |
| `cert-file` / `cert-dir-prefix <path>` | User certificate path; `%u` is replaced with the Windows user name |
| `ca-file` / `ca-path <path>` | CA certificate used to validate user certificates |
| `kek-file <path>` | 32-byte or 64-hex KEK for OFSENC1 objects |
| `kek-ring <path>` | KEK ring (`<kek_id> <64 hex>` lines) used with directory encryption policies |

The WinFsp backend encrypts and decrypts OFSENC1 objects transparently.
A file created in a directory that carries `user.ofs.enc.policy` is stored
as ciphertext with a `user.ofs.enc.hdr` xattr; reads return plaintext.
Range reads, partial writes, append and truncate rewrite the object with
the shared `pint-crypto-enc` helpers. Writes update an in-memory copy.
The object is rewritten once when the handle is flushed or closed, not
once per write. Each rewrite uses a new data key.

A new file in a policy directory gets `user.ofs.enc.hdr` before the
create returns. If that header cannot be stored, the client removes the
object and fails the create. A later write, overwrite, truncate, or size
change of a headerless plaintext object in a policy directory fails
closed and does not convert that object. Reads of plaintext that another
client already stored may continue.

Storage and rewrite live in `src/client/enc/ofs-enc-store.c`, which the
Linux test suite and the WinFsp client share. A flush stages a new
object at mode 0600, encrypts it under a fresh data key bound to that
object's handle, and copies mode, group, and other xattrs before the
owner is transferred. The sibling lock is taken only for the header
compare and the publishing `PVFS_sys_rename`. Lock state is the xattr
`user.ofs.enc.lck`. A waiter treats a lock as abandoned when the same
record stays unchanged for the lease, 60 seconds by default. The holder
refreshes that record during a long rewrite, and it drops the lock only
when the record still names its own id. When the destination exists,
OrangeFS replaces that directory entry and returns the old handle;
concurrent lookups of the name do not see `ENOENT`. A crash leaves the
old complete object or the new complete object. Hidden names are
`.ofs1l.<hash>` for the lock and `.ofs1t.<hash>.<nonce>` for a staged
object. Fault injection is compiled only when `OFS_ENC_STORE_FAULTS` is
defined. The name cache stays enabled; the store invalidates only the
names it looks up.

`Flush` returns a rewrite failure to the caller. WinFsp `Cleanup` cannot
return a status, so a failure that happens only on close is logged and
the stored object stays at the previous complete version. Applications
that need the error must call `FlushFileBuffers`.

A rewrite keeps the original mode. Ownership is copied when the server
allows the writer to set it; otherwise the new object stays owned by
the writer. Other xattrs are copied. The encryption header is replaced.

An encrypted file is held in memory while it is written. The limit is
256 MiB of plaintext per open file. A larger write fails with an out of
memory error and leaves the stored object unchanged. Reads of a larger
file decrypt one range at a time and do not keep the whole file. Prefetch
for small reads loads at most 64 MiB. File creates and directory creates
use the immediate parent directory's `user.ofs.enc.policy`, matching
`pvfs2-enc put` and `pvfs2-enc mkdir`. A new directory copies that parent
policy xattr. A nested directory with no policy of its own stays
unencrypted. Without the matching KEK the client fails closed and writes
nothing.

Moves follow the directory policy, not the file's current encryption
state. A rename is allowed only when the source and destination
directories have the same effective policy: both have no
`user.ofs.enc.policy`, or both name the same KEK id. Any other move,
including a move between two different KEK ids, is refused with
`STATUS_NOT_SAME_DEVICE` (Win32 error 17). The source is left unchanged.
A directory move across a policy boundary is refused the same way and is
not converted.

The client does not convert a refused move. Some Windows callers treat
error 17 as a cue to copy and then delete the source. The live check
records what Explorer, `robocopy /MOV`, and PowerShell `Move-Item` do.

Example:

    mount O:
    mount P: tcp://meta1.example.org:3334/orangefs label=Projects
    mount C:\mnt\ofs-org-a fs=scratch root=/org-a security-mode=key key-file=C:\OrangeFS\org-a.pem
    mount "C:\mnt\ofs org b" fs=scratch root=/org-b read-only=yes

The configuration is rejected if:

* a mount point is duplicated in any spelling (`O:` and `o:\`)
* a directory mount is nested inside another directory mount
* a directory mount sits on a drive letter that is itself mounted
* a mount point is invalid (relative path, `.`/`..`, `* ? " < > | :`)
* a URI is malformed (unknown scheme, missing or out-of-range port,
  missing file system name)
* an option is unknown or invalid, or a file system is given twice
* there are more than 16 mounts

A `-mount` argument on the command line replaces the configured mounts
with that single mount.

## Installer

`installer\build-setup.ps1` builds `orangefs-client-winfsp-setup.exe`.
That setup chains the unmodified WinFsp 2.2 runtime MSI
(`winfsp-2.2.26323.msi`, SHA-256
`36CE01F9EEDBBE6842B7FB4BEDC79D7D4F71983E8ACEB6877B46A07B331C7E19`)
and then `orangefs-client-winfsp-x64.msi`. The client MSI installs the
executable, OpenSSL 3 and VC++ runtime DLLs, writes a sample
`orangefs.cfg`, and registers the `OrangeFS Client` service.

    orangefs-client-winfsp-setup.exe
    msiexec /x orangefs-client-winfsp-x64.msi

Uninstalling the setup bundle or the client MSI removes the OrangeFS
client and leaves the WinFsp runtime installed. A full uninstall also
removes `service.log` and the install folder when that folder is empty.
User configuration and other files stay in place. Rolling back a failed
install does not remove them.

WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos,
https://github.com/winfsp/winfsp. WinFsp is GPLv3 with a FLOSS exception
that permits distributing the unmodified WinFsp installer with software
under an OSD-compatible license, provided this notice is included.
OrangeFS is LGPL. A proprietary redistribution of WinFsp needs a
commercial WinFsp license.

## Prerequisites

* Windows 10/11 or Windows Server 2016 or later, x64
* WinFsp 2.x runtime. Build machines also need the **Developer**
  feature (`inc\winfsp\winfsp.h` and `lib\winfsp-x64.lib` under
  `C:\Program Files (x86)\WinFsp`). Install it with
  `choco install winfsp -y` or with the MSI using `INSTALLLEVEL=1000`.
* Visual Studio 2022 (MSVC) and CMake 3.16 or later
* OpenSSL 3 (for example `vcpkg install openssl:x64-windows`)

## Building

Portable core and unit tests:

    cmake -S src\client\windows\client-service -B build-winfsp -G "NMake Makefiles" ^
          -DOFS_WITH_WINFSP=ON -DWINFSP_ROOT="C:\Program Files (x86)\WinFsp"
    cmake --build build-winfsp
    ctest --test-dir build-winfsp --output-on-failure

On Linux or macOS, the same tests run without the WinFsp checks:

    cmake -S src/client/windows/client-service -B build-winfsp
    cmake --build build-winfsp && ctest --test-dir build-winfsp

The client service is built with `ORANGEFS_WINFSP` defined, from these
sources: `service-main.c`, `winfsp-interface.c`, `mount-config.c`,
`mount-table.c`, `winfsp-util.c`, `fs.c`, `config.c`, `cred.c`,
`cert.c`, `user-cache.c`, `io-cache.c` and `ldap-support.c`. Leave out
`dokan-interface.c` and `dokany-interface.c`. Link it with `libpvfs2`
(Windows build), OpenSSL `libcrypto`, `winfsp-x64.lib` (delay-load
`winfsp-x64.dll`, as `FspLoad` expects), `ws2_32.lib` and
`advapi32.lib`. The existing Visual Studio solution still builds the
Dokan backend. Moving it to this source list is a follow-up.

## CI

`.github/workflows/windows-msvc.yml` runs on `windows-latest`. It:

1. Builds OpenSSL 3 with vcpkg and compile-checks the crypto-agile,
   key ring, issuer policy and object encryption sources.
2. Runs the object encryption unit tests.
3. Installs the WinFsp SDK and checks that its headers and import
   library are present.
4. Builds the WinFsp core and its unit tests with CMake at `/W4 /WX`,
   with the WinFsp SDK checks enabled, and runs them under CTest.
5. Compile-checks `winfsp-interface.c`, `fs.c`, `config.c`,
   `service-main.c`, `cred.c` and the core with `ORANGEFS_WINFSP` at
   `/W3 /WX`.
6. Checks that every WinFsp entry point the backend imports is exported
   by `winfsp-x64.lib`.

A Linux job runs the same unit tests with gcc under ASan and UBSan.

## Migration from Dokan v1

* Uninstall Dokan v1 and install WinFsp. They can coexist, but only one
  OrangeFS client service should run.
* Existing `orangefs.cfg` files with a single `mount X:` line work as
  before. `pvfs2tab` / `orangefstab` lookup is unchanged.
* Directory mount points: Dokan needed an existing empty NTFS directory.
  WinFsp creates the mount directory itself, so remove the empty
  directory before starting the service.
* User mapping in the WinFsp backend is `user-mode list|certificate|server`.
  `user-mode ldap` is not implemented in this backend: the LDAP sources are
  not linked, and the config parser rejects `ldap`. Client-side LDAP mapping
  should be added if a deployment needs the Windows client, rather than the
  server, to look up uid and gid. Server-side LDAP mapping still works with
  `user-mode server`. `user` lines,
  permissions (`new-file-perms`, `new-dir-perms`) and debug options keep
  their meaning.
* Behavior changes:
  * file names are case-sensitive, matching POSIX
  * Windows ACL changes are ignored instead of being rejected
  * short writes surface as I/O errors
  * `SetVolumeLabel` lasts only for the current session
* The legacy `client-gui` is not shipped with the WinFsp client.
  Configuration is done through `orangefs.cfg`.

## Remaining validation

The following need a real Windows host with WinFsp, a Windows
`libpvfs2` build and a reachable OrangeFS server. CI cannot run them:

* Mount one drive letter and one directory mount point. Create, write,
  read back, rename and delete files. Make, list and remove
  directories. Check free space and the volume label.
* Run several concurrent mounts against two file systems, and against
  two `root=` subtrees of one file system. Stop and start the service
  and use console Ctrl+C, and confirm every mount is removed.
* Check credential mapping for user-list and certificate modes, a
  per-mount `key-file`, and access-denied results for unmapped users.
* Run Explorer, `robocopy` and `xcopy` workloads, memory-mapped files
  (paging I/O with `ConstrainedIo`), and large sequential I/O
  throughput against the Dokan v1 client.
