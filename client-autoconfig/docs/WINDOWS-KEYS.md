# Windows keys, DPAPI, and the client PEM files

The OrangeFS agent and the Windows client do not read the same key object.

- The agent creates a device key and writes it as a PEM file under
  `C:\ProgramData\OrangeFS\users\<sid>\device.key`.
- `protect_key_file` then writes a DPAPI blob beside that PEM
  (`device.key.dpapi`) and restricts both files with an ACL.
- Enrollment copies the device PEM to
  `certs\<organization-host>\<Windows user>\orangefs-cert-key.pem`.
  The Windows client loads that PEM. It does not call DPAPI and it does
  not read the `.dpapi` blob.

DPAPI here uses `CryptProtectData` without `CRYPTPROTECT_LOCAL_MACHINE`,
so the blob is wrapped for the account that runs the agent. The agent
service runs as LocalSystem, so only LocalSystem can unwrap that blob.
The client service also runs as LocalSystem and reads the PEM directly.
Unwrapping the blob is not required for mount I/O.

Isolation comes from the file ACL, not from DPAPI:

- A per-user key or certificate grants full control to SYSTEM and
  Administrators, and read access to the owning Windows user.
- Other users are not granted access, so one user cannot read another
  user's key.
- `managed.d` grants Users read and execute only. Users cannot replace
  managed configuration.
- `ca-bundle.pem` grants Users read access.

The PEM stays on disk because the client signs credentials from that
file. The DPAPI blob is an extra wrap of the same device-key bytes for
the agent. Deleting the blob does not change what the client reads.
