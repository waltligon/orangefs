# OrangeFS macOS client (loopback NFSv3)

`ofs-mac-nfs` is a small user-space NFSv3 server that runs on the Mac and
serves one or more OrangeFS file systems to the NFS client that ships with
macOS. It listens only on `127.0.0.1`.

## Zero-KEXT architecture

- No kernel extension, no macFUSE, no system daemon, no root or `sudo`.
- A per-user `launchd` agent starts `ofs-mac-nfs` at login.
- macOS mounts each export with its built-in `mount_nfs`:

  ```
  mount_nfs -o nolocks,vers=3,tcp,port=<p>,mountport=<p> 127.0.0.1:/fs1 "$HOME/OrangeFS/fs1"
  ```

- Mount points live under `~/OrangeFS/<fs>`, which the user owns, so mounting
  needs no privileges. `noresvport` lets the mount use an unprivileged source
  port; the daemon also drops any connection that is not from loopback.
- Several file systems can be exported by one daemon (`/fs1`, `/fs2`, ...) and
  mounted side by side under `~/OrangeFS`. Each export root answers `..` with
  itself, so one export cannot be walked into another.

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
| `ofs-mac-nfs/src/backend.rs` | `FsBackend` trait |
| `ofs-mac-nfs/src/local.rs` | `LocalDirBackend`: POSIX directory backend for tests |
| `ofs-mac-nfs/src/orangefs.rs` | `OrangeFsBackend` (`--features orangefs`) |
| `ofs-mac-nfs/csrc/ofs_nfs_ffi.c` | libpvfs2 shim: no-follow lookups, chunked I/O, in-process credential signing |
| `ofs-mac-nfs/vendor/nfsserve/` | vendored nfsserve 0.11.0 with COMMIT, READDIR cookies, RMDIR/REMOVE, UMNT and loopback fixes |
| `packaging/` | launchd plist, `ofs-mount.sh`, `build-pkg.sh`, `build-dmg.sh`, Homebrew cask |
| `test/run-nfs-e2e.sh` | live loopback NFSv3 RPC integration test |

The OrangeFS backend runs libpvfs2 calls on a bounded blocking thread pool,
resolves each path component with `PVFS_sys_ref_lookup` and
`PVFS2_LOOKUP_LINK_NO_FOLLOW`, reads and writes with chunked `PVFS_sys_io`,
and signs a non-root credential in-process with the client key (uid/gid 0 are
refused). Credentials are re-signed before they expire.

## Build

```
cd macos-client/ofs-mac-nfs
cargo build --release                      # LocalDirBackend only
OFS_PREFIX=/opt/orangefs cargo build --release --features orangefs
cargo test
cargo clippy --all-targets
../test/run-nfs-e2e.sh
```

On macOS with OrangeFS support, build libpvfs2 first and point `OFS_PREFIX` at
its install prefix. `--universal` in `build-pkg.sh` builds arm64 and x86_64.

Run locally against directories:

```
ofs-mac-nfs --listen 127.0.0.1:20490 --export fs1=/tmp/fs1 --export fs2=/tmp/fs2
ofs-mac-nfs --config ~/Library/Application\ Support/OrangeFS/mac-nfs.conf
```

## Install (macOS)

1. Build `packaging/build-pkg.sh` and `packaging/build-dmg.sh` on a Mac.
2. For distribution, sign with a Developer ID Installer identity
   (`--sign`) and notarize the dmg (`build-dmg.sh --notarize <profile>`).
3. Install the pkg. Its postinstall writes the per-user agent to
   `~/Library/LaunchAgents/com.omnibond.orangefs-agent.plist`, creates
   `~/OrangeFS` and loads the agent for the logged-in user.
4. Edit `~/Library/Application Support/OrangeFS/mac-nfs.conf` to list exports,
   then run `/usr/local/orangefs/bin/ofs-mount.sh mount`.

Homebrew: `packaging/orangefs-client.rb` is a cask template.

## Current limits

- NFSv3 only; no NLM locking (mount with `nolocks`).
- Not yet exercised with the macOS kernel NFS client or Finder; the live test
  drives the daemon with an NFSv3 RPC client on Linux.
- The OrangeFS backend is compile-checked; it has not yet been run against a
  live OrangeFS deployment from this branch.
- LOOKUP `..` inside an OrangeFS export relies on parents learned while
  walking the tree; an unknown parent resolves to the directory itself.
