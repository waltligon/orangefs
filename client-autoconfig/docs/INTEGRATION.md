# Client and installer integration contract

This branch implements profile verification, enrollment, the client agent,
and the control panel. The Windows client (`feat/windows-winfsp-client`) and
Mac client (`feat/macos-nfs-client`) are owned by other work and are not
modified here. Wire them using the contract below.

## Shared agent state

| Item | Windows | macOS | Linux test default |
|---|---|---|---|
| Agent state | `C:\ProgramData\OrangeFS` | `/Library/Application Support/OrangeFS` | `$HOME/.orangefs` or `ORANGEFS_AGENT_STATE` |
| Device key | `...\device.key` (ACL + DPAPI wrap in the installer) | `.../device.key` (mode 0600, Keychain wrap in the installer) | `device.key` mode 0600 |
| User certificate | `...\certs\<entity-host>\<lease-username>.pem` | same layout under the Mac state dir | same |
| CA bundle | `...\ca-bundle.pem` (OrangeFS only; never the OS trust store) | same | same |
| Managed config | `C:\ProgramData\OrangeFS\managed.d\<entity-host>.cfg` | `managed-<entity-host>.conf` | written under the agent state dir |

Override the state directory with `ORANGEFS_AGENT_STATE`.

## Windows client (`orangefs.cfg`)

Hand-written `orangefs.cfg` stays first-class. The agent writes only files
under `managed.d`. The client parser needs:

```
include-dir C:\ProgramData\OrangeFS\managed.d
```

Each managed file contains:

```
user-mode certificate
cert-dir-prefix C:\ProgramData\OrangeFS\certs\<entity-host>
security-mode certificate
mount S: tcp://meta1.example:3334/scratch root=/ label=Scratch security-mode=cert
```

The current Windows branch still keeps `security-mode`, `user-mode certificate`,
and `cert-dir-prefix` in a disabled keyword block, and it does not yet parse
`include-dir`. Re-enable those keywords and add `include-dir` before the
generated file can be consumed. Hand-written mount lines win on drive-letter
conflicts; the agent then falls back to a folder under the user profile.

Certificate lookup: `cert-dir-prefix` plus the interactive user, matching the
existing `user-mode certificate` design. The client-service reloads the key
file when it changes, so renewal needs no service restart.

Service registration:

- `OrangeFS Client` — existing WinFsp client-service
- `OrangeFS Agent` — `ofs-agent serve` (named pipe `\\.\pipe\orangefs-agent`, ACL: SYSTEM, Administrators, interactive user)
- Control panel — tray app, started at logon, talks JSON-RPC to the agent

## Mac client (`mac-nfs.conf`)

Hand-written `mac-nfs.conf` stays first-class. The agent writes
`managed-<entity-host>.conf`. The Mac parser needs an `include` line:

```
include = /Library/Application Support/OrangeFS/managed-<entity-host>.conf
```

Generated keys the Mac client must accept:

```
security_mode = certificate
client_key = /Library/Application Support/OrangeFS/device.key
client_cert = /Library/Application Support/OrangeFS/certs/<entity-host>/<lease-username>.pem
cred_ttl = 300

[export Scratch]
backend = orangefs
fs = scratch
root = /
```

The current Mac parser accepts `client_key` and `[export]` sections, and
rejects unknown keys. Add `include`, `security_mode`, `client_cert`, and
export `root` before the generated file can be consumed.

launchd:

- `/Library/LaunchDaemons/org.orangefs.agent.plist` — `ofs-agent serve --socket /var/run/orangefs/agent.sock` (mode 0660)
- existing per-user `ofs-mac-nfs` agent reads the managed export file
- control panel — menu-bar app

## Local control interface

JSON-RPC 2.0, one request per line.

| Method | Purpose |
|---|---|
| `profiles.list` | joined profiles |
| `join.begin` | fetch and verify a profile; returns organization, trust chain, mounts, warnings |
| `join.confirm` | system-browser sign-in, enroll, write managed config |
| `mounts.set` | enable or disable a managed mount |
| `status.get` | certificate expiry, next renewal, revocation, lease |
| `events.subscribe` | expiry, revocation, renewal failure, profile change |
| `diag.export` | redacted bundle; never keys, tokens, or CSRs |
| `leave` | revoke the device, delete managed files, keys, and certificates |
| `renew` | refresh the certificate |

Linux tests also accept the same methods on stdin (`ofs-agent rpc`) and on
`$ORANGEFS_AGENT_STATE/agent.sock`.

## Installer properties and policy

Windows MSI / Burn:

```
PROFILE_URL, TRUST_ANCHOR, TRUST_ANCHOR_JWK_SHA256,
AUTO_JOIN, ALLOW_USER_JOIN, MIN_SECURITY_MODE
```

These map to `HKLM\Software\Policies\OrangeFS\Client` and to the ADMX
template in `fleet/windows/OrangeFS.admx`. The agent also reads
`ORANGEFS_PROFILE_URL`, `ORANGEFS_TRUST_ANCHOR`,
`ORANGEFS_TRUST_ANCHOR_JWK_SHA256`, `ORANGEFS_AUTO_JOIN`,
`ORANGEFS_ALLOW_USER_JOIN`, and `ORANGEFS_MIN_SECURITY_MODE`.

macOS `.pkg` takes no install-time arguments. Jamf or Intune delivers
`fleet/macos/org.orangefs.client.mobileconfig` for the managed-preferences
domain `org.orangefs.client`.

A person still signs in once. MDM can preset the profile URL and pin the
trust anchor.

## Server configuration (no pvfs2-server code change)

- Build `--enable-security=pki`
- `TrustStore` holds the enrollment CA bundle
- LDAP points at the tree `ofs-enroll` exports (`posixAccount` CN = lease username)
- `RevokedKeyIDsFile` is fed by the revocation sidecar using `subject_kid_map`
- `MaxCredentialTimeoutSecs` stays at 3600 or lower
- `CryptoProfile` is `modern` or `strict`

Live test on this branch: `RevokedKeyIDsFile` revocation **does** block
pki-mode user-certificate keys. `pvfs2-server` is unchanged.

## subject_kid_map

`ofs-enroll` writes JSON compatible with `feat/revocation-sidecar`:

```json
{ "user-1": ["d339884bc3ad62a26fa727cbde502d5a"] }
```

The map key is the federated `sub` from the revoked-subjects feed. Kids are
kept until certificate expiry plus 300 s skew.
