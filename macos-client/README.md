# OrangeFS macOS client (loopback NFSv3)

`ofs-mac-nfs` is a user-space NFSv3 server that runs on the Mac and
serves one or more OrangeFS file systems to the NFS client that ships with
macOS. It listens only on `127.0.0.1`.

## Zero-KEXT architecture

- No kernel extension, no macFUSE, no root or `sudo` for day-to-day mounts.
- A per-user `launchd` agent starts `ofs-mac-nfs` at login.
- A second agent auto-mounts each export with the built-in `mount_nfs`:

  ```
  mount_nfs -o nolocks,vers=3,tcp,port=<p>,mountport=<p>,noresvport 127.0.0.1:/fs1 "$HOME/OrangeFS/fs1"
  ```

- Mount points live under `~/OrangeFS/<fs>` by default (`mount_base` in the
  config). The user owns those directories, so mounting needs no privileges.
- Several file systems can be exported by one daemon (`/fs1`, `/fs2`, ...).
  Each export root answers `..` with itself.

```
  Finder / POSIX apps
        |
  macOS NFS client  --TCP-->  127.0.0.1:<port>  ofs-mac-nfs
                                                   |
                                    FsBackend: OrangeFsBackend (libpvfs2)
                                               LocalDirBackend (testing)
                                                   |
                                            OrangeFS servers
```

## Components

| Path | Purpose |
| --- | --- |
| `ofs-mac-nfs/` | Rust daemon: NFSv3 + MOUNT protocols, multi-export layer, backends |
| `ofs-mac-nfs/src/orangefs.rs` | `OrangeFsBackend` (`--features orangefs`) |
| `ofs-mac-nfs/csrc/ofs_nfs_ffi.c` | libpvfs2 shim: no-follow lookups, chunked I/O, in-process credential signing |
| `packaging/` | launchd plists, `ofs-mount.sh`, `.pkg` / `.dmg` builders, uninstaller |
| `test/macos-live.sh` | live `mount_nfs` tests |
| `test/linux-rpc.sh` | OrangeFS + userspace NFSv3 tests on Linux |

The OrangeFS backend signs a non-root credential in-process with the client
key, matching the Linux libpvfs2 / `pvfs2-gencred` payload. uid/gid 0 are
refused. Credentials are re-signed before they expire.

## Build

```
# OrangeFS client library (Darwin produces lib/libpvfs2.dylib)
./configure --prefix=/opt/orangefs --enable-shared --enable-security=key --disable-server
make && sudo make install

cd macos-client/ofs-mac-nfs
cargo build --release                      # LocalDirBackend only
OFS_PREFIX=/opt/orangefs cargo build --release --features orangefs
cargo test
../test/run-nfs-e2e.sh
```

On macOS, `packaging/build-pkg.sh` builds the daemon, bundles `libpvfs2` and
OpenSSL, and produces a `.pkg`. `packaging/build-dmg.sh` wraps that package
in a `.dmg`. Signing and notarization run only when the matching secrets or
`--sign` / `--notarize` arguments are present.

## Install (macOS)

1. Open the `.dmg` and install the `.pkg`.
2. The postinstall writes the per-user agents, copies the sample config to
   `~/Library/Application Support/OrangeFS/mac-nfs.conf`, and mounts
   configured exports under `mount_base` (default `~/OrangeFS`).
3. Edit the config: set `client_key`, `issuer_host`, `tabfile`, and exports.
4. Uninstall with `/usr/local/orangefs/bin/ofs-uninstall.sh` or the
   uninstaller on the disk image.

## Encryption boundaries

A rename is a normal rename only when the source and destination
directories have the same effective policy: both have no policy, or both
name the same KEK id. Any other move, including a move between different
KEK ids and a move of a whole directory, is refused with `EXDEV`
(`NFS3ERR_XDEV`). `mv` and `FileManager` fall back to copy-then-delete after `EXDEV`.
The copy is written under the destination directory policy. A caller
that issues `rename(2)` itself and does not fall back sees `EXDEV`.
On this VM the Finder control move timed out, so Finder fallback is
not claimed. `FileManager` fallback was verified.

Writes, appends and truncates of an `OFSENC1` object stage a new
ciphertext under a fresh DEK and replace the header. The name, mode,
and other attributes stay on the original object. The header is never
removed. A missing key or a transient error leaves the previous
authenticated version in place. Encrypted files are limited to 256 MiB.

## Current limits

- Encrypted objects larger than 256 MiB are refused with `EFBIG`.
- `io_threads` must be 1.
- NFSv3 only; no NLM locking (mount with `nolocks`).
- Encrypted files are rewritten whole. A bridge buffers UNSTABLE writes per
  file and publishes on COMMIT (or after a second idle) under a per-file lock
  xattr: compare with the header the buffer was decrypted from, reload and
  reapply this client's ranges if another bridge published, then stage and
  publish, all in one lock hold. The lock is renewed while the rewrite runs and
  checked right before the header is replaced. A lock whose token does not
  change for 20 seconds is treated as left by a dead bridge and broken. While
  another bridge holds the lock, requests wait up to 3 seconds and then return
  NFS3ERR_JUKEBOX, so the client retries. Exclusive lock creation needs a
  server with the XATTR_CREATE fix in the trove list write path.
- File handles carry a 128-bit HMAC-SHA256 tag from a per-install key
  (`handle_key`, default `~/Library/Application Support/OrangeFS/ofs-mac-nfs-handle.key`,
  created mode 0600 on first start). Keep the file: a new key makes existing
  handles stale. fileids are derived from the export and object, so they stay
  the same across restarts.
- Remaining gap: there is no age-based sweep of orphaned `.ofs-enc-stg-*`
  stage objects.

## Loopback caller check

The listener accepts a connection only when the operating system reports
that the client end of that loopback TCP connection is owned by root or by
`allow_uid`. `allow_uid` defaults to the uid that runs the daemon, which for
the installed LaunchAgent is the user who installed it. Root is allowed
because the macOS NFS client runs in the kernel, so connections made by
`mount_nfs` are owned by root.

On each RPC call that carries AUTH_SYS credentials, the credential uid must
also be root or `allow_uid`. A request from another local account through the
kernel NFS client is answered with an RPC authentication error. AUTH_NULL
calls are not checked this way, because clients use AUTH_NULL for some
protocol calls; those calls are covered only by the connection check.

On Linux the owner is read from `/proc/net/tcp` and `/proc/net/tcp6`.
If the owner cannot be determined, the connection is refused.

On macOS an unprivileged daemon cannot use `sysctl
net.inet.tcp.pcblist_n` or `netstat` to see another process's sockets:
`pcblist_n` returns only header records, and `netstat -anv` prints nothing
when it is started by this daemon. `lsof` does list established TCP sockets
owned by the same user, including sockets of that user's other processes.
The daemon matches the client socket by the peer port and its own local
port and reads the owner from the `lsof` user column.

The macOS NFS client runs in the kernel. Its loopback socket is owned by
`kernel_task` and is not listed by `lsof`. If `lsof` runs successfully and
does not show the client socket, the connection is treated as the kernel
NFS client, which is treated as root. AUTH_SYS is then checked: the
credential uid must be root or `allow_uid`. `mount_nfs` is started by the
logged-in user with `noresvport`, and the kernel connection was observed
with an unprivileged source port, so a reserved source port is not used
as the test.

Limits:

- The check trusts the kernel's socket ownership and the AUTH_SYS uid that
  the kernel NFS client sends. It is not a cryptographic authentication.
- Root can act as any user, and a process running as root can open its own
  connection. Root is already able to read the user's files.
- Another local user who can run code as root, or who can change
  `allow_uid` in the user's config, is outside this check.
- `caller_check = no` turns the check off. Use that only for testing.
- If the daemon is started as root and `allow_uid` is not set, only root is
  allowed.
- On macOS, `lsof` run by the daemon lists that user's sockets and does not
  list root sockets or the kernel NFS socket. Sockets of other local users
  were not visible either in the checks that could be run without root.
  A connection whose client socket `lsof` does not show is therefore
  treated as the kernel client. If another local user can open a userspace
  connection that `lsof` also does not show, that connection is accepted at
  the connection check, and AUTH_SYS can be forged by a userspace client.
  The AUTH_SYS check still rejects a credential uid other than root or
  `allow_uid`, but it cannot tell a forged credential from a real one.
- AUTH_NULL calls are not checked by credential uid, because clients use
  AUTH_NULL for some protocol calls. They are covered only by the
  connection check.

Test: `python3 macos-client/test/caller-check.py <ofs-mac-nfs>`.
- LOOKUP `..` inside an OrangeFS export relies on parents learned while
  walking the tree; an unknown parent resolves to the directory itself.

### Authenticated caller identification (Unix domain socket + mount capability token + resvport)

To address the macOS loopback visibility and AUTH_SYS forgery limits:

1. **Per-user Unix domain socket (`unix_socket` / `--unix-socket`)**: binds a
   mode-`0600` Unix domain socket and verifies every connecting client directly
   with kernel peer credentials (`getpeereid()` on macOS, `SO_PEERCRED` on
   Linux). Non-root clients cannot forge `AUTH_SYS uid=0`: the server enforces
   `AUTH_SYS uid == peer_uid` on every RPC call.
2. **Per-session 128-bit mount capability token (`mount_token_file` /
   `--mount-token-file`) + CSPRNG filehandle generation**: generates a random
   128-bit hex token written to a mode-`0600` file, requires `MOUNTPROC3_MNT`
   to present `/<token>/<export>` (constant-time match), hides exports from
   `MOUNTPROC3_EXPORT`, and derives the 64-bit filehandle generation from
   `/dev/urandom` so handles cannot be guessed. `ofs-mount.sh` reads the token
   automatically and passes `resvport` when run as root.
3. **Fail-closed loopback check on macOS**: `macos_peer_uid` first queries
   `sysctl net.inet.tcp.pcblist_n` (sees all users' sockets when run as root),
   then `lsof` for same-user sockets. An unseen socket is accepted as
   `kernel_task` (uid 0) **only** if it uses a privileged reserved source port
   (`peer.port() < 1024`, which only root/kernel can bind) or if a secret
   `mount_token_file` is active. Without a mount token, unseen unprivileged-port
   sockets (`>= 1024`) are rejected (fail closed).

**Remaining inherent protocol limit**: macOS's built-in kernel NFSv3 client
(`mount_nfs`) only speaks INET/INET6 TCP/UDP, not Unix domain sockets. When
running unprivileged with `mount_nfs -o noresvport`, isolation from other local
users on the same Mac therefore relies on the mode-`0600` 128-bit
`mount_token_file` plus CSPRNG filehandle generation (or running the mount
helper as root with `resvport`, where the kernel enforces source port `< 1024`).
