# Client and installer integration contract

This branch implements profile verification, enrollment, the client agent,
and the control panel. The Windows client branch
`cursor/windows-winfsp-security-985b` and the Mac client branch
`feat/macos-nfs-client` are not modified here.

## What the clients accept today

Windows security branch:

- `user-mode certificate`
- `security-mode certificate` (also `cert` and `pki`)
- per-mount `security-mode=certificate`
- `cert-dir-prefix`, with `%USERNAME%` expansion; the client then opens
  `<expanded-prefix>\orangefs-cert.pem`
- `key-file`, with the same `%USERNAME%` expansion
- `ca-file`
- quoted arguments, so paths with spaces are valid when quoted
- `user-mode`, `security-mode`, `cert-dir-prefix`, and `key-file` are global

Mac client:

- `client_key`, `client_cert`, `signing_alg`, `cred_ttl`
- `[export]` with `backend`, `tabfile`, and `fs`
- quoted values
- unknown keys are rejected, including `security_mode` and export `root`

## Generated files

Windows managed file (`managed.d\<entity-host>.cfg`):

```
user-mode certificate
security-mode certificate
signing-alg ecdsa-p256-sha256
security-timeout 300
cert-dir-prefix "C:\ProgramData\OrangeFS\certs\<entity-host>\%USERNAME%"
key-file "C:\ProgramData\OrangeFS\certs\<entity-host>\%USERNAME%\orangefs-cert-key.pem"
ca-file "C:\ProgramData\OrangeFS\ca-bundle.pem"
mount S: tcp://meta1.example:3334/scratch root=/ label=Scratch security-mode=certificate
```

The agent writes:

- `certs\<entity-host>\<Windows user>\orangefs-cert.pem`
- `certs\<entity-host>\<Windows user>\orangefs-cert-key.pem`

Mac managed file (`managed-<entity-host>.conf`) plus a generated tabfile:

```
client_key = "/Library/Application Support/OrangeFS/device.key"
client_cert = "/Library/Application Support/OrangeFS/certs/<entity-host>/<user>.pem"
signing_alg = ecdsa-p256-sha256
cred_ttl = 300

[export Scratch]
backend = orangefs
tabfile = "/Library/Application Support/OrangeFS/managed-<entity-host>.tab"
fs = /Scratch
```

The tabfile line is the server endpoint:

```
tcp://meta1.example:3334/scratch /Scratch pvfs2 defaults 0 0
```

## Multiple organizations

The current Windows client has one global `user-mode`, `security-mode`,
`cert-dir-prefix`, and `key-file`. The Mac client has one global
`client_key` and `client_cert`. One managed organization can be active in
each client process. Joining a second organization replaces the managed
certificate pointer. Simultaneous multi-organization certificate mounts
need a later per-mount certificate path in the clients. That is not
requested for this wiring step.

## Minimal client changes still required

Windows:

1. Add `include-dir` so `orangefs.cfg` can load `managed.d` without editing
   hand-written lines.

Mac:

1. Add `include = <path>` so `mac-nfs.conf` can load the managed file.
2. Add export `root` if subtree mounts from a profile must be honored.
   Until then the generated export serves the file-system root named in
   the tabfile.

No other keyword changes are required. Generated files already use
keywords those branches accept.

## Agent service

Windows:

- Service name `OrangeFSAgent`, installed with `ofs-agent install-service`
  and started by the Service Control Manager through `ofs-agent service`
- Named pipe `\\.\pipe\orangefs-agent`
- Pipe ACL: SYSTEM and Administrators full; Interactive users read/write
  without FILE_CREATE_PIPE_INSTANCE. The agent creates the first instance
  (FILE_FLAG_FIRST_PIPE_INSTANCE), keeps it for its lifetime, and rejects
  remote clients. Clients connect at SECURITY_IDENTIFICATION level.
- Caller identity comes from the pipe client's token (TokenUser SID).
  Per-user state lives in `users\<SID>`, readable only by SYSTEM and
  Administrators.
- Multiple users: `managed.d\<entity-host>.cfg` is shared. It holds the
  union of the mounts every joined user selected. A user's leave or mount
  change never removes another user's mounts, and a user cannot join a
  different organization while another user on the computer is joined to
  one. The client service restarts only when the managed file changes;
  otherwise the agent signals the credential-reload event.
- ACLs are set by SID with a protected DACL (SetNamedSecurityInfoW), not
  icacls names. Links and junctions in agent-written paths are refused.
- Each pipe connection is served on its own thread (up to 16 instances).
  A caller has 10 s to send its request line; at most 2 requests per SID
  run at once. Malformed requests get a JSON-RPC error and never stop the
  agent. HTTP calls to IdPs and enrollment servers time out (10 s connect,
  30 s total); an interactive sign-in waits at most 5 minutes.
- Interactive sign-in: the agent (LocalSystem, session 0) cannot show a
  browser. `join.confirm` waits for the callback while the panel polls
  `join.pending` and opens the returned URL with explorer.exe. The URL
  (which carries the OIDC state) is stored only in the caller's private
  directory. The loopback callback answers 400 to requests whose state does
  not match and keeps waiting.
- Administrators: `admin.users` lists joined users and `admin.leave
  {"user": "<id>"}` leaves for one of them (device revoked at the
  enrollment server, that user's mounts dropped). The caller must be an
  elevated member of Administrators (Unix: root).
- Device key: Windows stores only a DPAPI blob (`device.key.dpapi`,
  SYSTEM scope when the agent runs as the service) ACL'd to SYSTEM and
  Administrators, and unwraps it at load. DPAPI keeps the key from being
  usable if the file is copied to another computer; it does not protect it
  from an administrator or SYSTEM on this computer. The client service's
  copy (`certs\<host>\<user>\orangefs-cert-key.pem`) stays plaintext PEM
  because the C client loads PEM; its protection is the SYSTEM and
  Administrators ACL.
- `ofs-agent harden-state` (installer, and at service start) removes links
  and junctions anywhere in the state tree and replaces planted ACEs.
  `ofs-agent leave-all` (uninstall) leaves for every joined user and
  removes agent-generated files; `orangefs.cfg` and `policy.json` stay.
- Profile fields written into client configuration are rejected if they
  contain control characters or quotes; token fields must not contain
  whitespace.
- Policy from `HKLM\Software\Policies\OrangeFS\Client`
- Device key: file ACL restricted to SYSTEM and Administrators, plus a
  DPAPI blob

macOS:

- launchd daemon `packaging/org.orangefs.agent.plist`
- socket `/var/run/orangefs/agent.sock`, mode 0660, peer uid checked
- managed preferences domain `org.orangefs.client`
- device key mode 0600, with a Keychain generic-password wrap secret

Linux test socket: `$ORANGEFS_AGENT_STATE/agent.sock`. A caller whose uid
is neither root nor the socket owner is refused, so one local user cannot
drive another user's agent.

## Local control interface

JSON-RPC 2.0, one request per line: `profiles.list`, `join.begin`,
`join.confirm`, `mounts.set`, `status.get`, `events.subscribe`,
`diag.export`, `leave`, `renew`.

`join.confirm` with `headless: false` opens the system browser. The panel
talks to the running agent socket; it does not hold keys or tokens.

## Lab

```
client-autoconfig/scripts/lab-up.sh /tmp/ofs-lab
```

prints a join URL for later Windows and Mac integration tests. The lab
uses a local test IdP, not TrustEdge.

## Per-mount changes without a restart (implemented)

`ofs-agent` computes a structured `ManagedDiff` (distinguishing global
configuration changes from mount-only deltas) whenever `mounts.set`,
`mounts.add`, `mounts.remove`, `join`, or `leave` updates the managed
configuration, and writes `mount-delta.json` plus per-platform mount tables
(`managed.d/<host>.cfg`, `managed-<host>.conf`, `managed-<host>.tab`,
`managed-<host>.linux.tab`, `managed-<host>.mounts.json`):

- **Windows**: When only mount entries change, `ofs-agent` signals
  `Global\OrangeFSClientReloadMounts` (without restarting the shared client
  service). If an older Windows client binary does not have that event open,
  `ofs-agent` falls back to restarting `OrangeFS Client`.
- **macOS**: Hot-unmounts removed exports via `ofs-mount.sh unmount <name>`
  and hot-mounts added exports via `ofs-mount.sh mount <name>`, leaving
  unaffected exports mounted.
- **Linux**: Hot-unmounts removed mounts via `umount <point>` and mounts added
  entries via `mount -t pvfs2 <uri> <point>` (or delegates to the optional
  `ORANGEFS_MOUNT_HELPER` hook when configured).
- **Global keyword changes** (`user-mode`, `security-mode`, `cert-dir-prefix`,
  `key-file`, `ca-file`, `security-timeout`) still trigger a service restart.

(Previous design note below retained for reference:)

Today any change to `managed.d` restarts the shared client service, which
briefly drops every user's mounts. A small change in the client would avoid
that: the service keeps a table of mounts keyed by drive letter or
directory, and the agent signals a second named event
(`Global\OrangeFSClientReloadMounts`, same SYSTEM/Administrators DACL as
the credential event). On that event the service re-reads only the mount
lines from `orangefs.cfg` plus `managed.d`, computes the difference, and
calls the existing per-mount start/stop paths (FspFileSystemSetMountPoint /
FspFileSystemRemoveMountPoint) for added and removed entries. Global
keywords (user-mode, security-mode, cert-dir-prefix, key-file) still need a
restart, so the agent would restart only when those lines change.
