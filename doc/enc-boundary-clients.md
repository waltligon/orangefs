# Encryption-boundary changes for aware clients

The server now enforces OFSENC1 directory boundaries when
`EncBoundaryEnforce yes` is set in `<Defaults>`. Keys and plaintext stay
on the client. The server compares `user.ofs.enc.policy`,
`user.ofs.enc.hdr`, and the server-written `user.ofs.enc.bind` stamp.

These branches were not modified. Each aware client must:

## Shared rules

* Declare encryption awareness with hint `pvfs.hint.enc_aware` (or
  `PVFS_sys_enc_set_aware(1)` in libpvfs2). The declaration stops
  accidents. It is not proof against a malicious client.
* Map `PVFS_EENCBOUND` to `EXDEV` for POSIX callers.
* Refuse rename and overwrite when the source and destination effective
  policies differ (both plaintext, or the same KEK id).
* Treat `OFSENCPOL1;v=1;alg=NONE` as an explicit opt-out. A missing
  policy on a directory created while enforcement is on should not
  happen: the server copies the parent policy, or the opt-out marker,
  onto every new directory.
* Do not strip or rewrite `user.ofs.enc.hdr` unless the client is the
  aware writer performing a rewrite. Do not set `user.ofs.enc.bind`.
* Modifying an encrypted file must use a fresh DEK. Either rewrite the
  same object and replace the header (same KEK id), removing the old
  header first if readers must not pair it with new bytes, or stage a
  new object in the same directory and rename it over the old name.
  The server rejects a replacement header that changes the KEK id.
* Policy set, clear, and opt-out are limited to the directory owner or
  uid 0, and only from an aware client.
* Leave a hook for later transparent encryption. Do not treat the
  current kernel client as encryption-aware.

## S3 gateway (`feat/s3-gateway-prototype`)

* Call the aware declaration before reads and writes.
* Stop walking ancestors for the policy once the server copies it.
  Read the immediate directory policy, and honor the opt-out marker.
* On rename or copy across buckets/prefixes, refuse when effective
  policies differ and surface `EXDEV` (or the gateway equivalent).
* Map server `PVFS_EENCBOUND` instead of treating it as a generic I/O
  error.

## Windows WinFsp (`cursor/windows-winfsp-security-985b`, PR from `feat/windows-winfsp-client`)

* Set the aware declaration in the WinFsp backend before create, write,
  and read of encrypted objects. `ofs_enc_write` currently truncates,
  writes new ciphertext under a fresh DEK, and replaces the header with
  `PVFS_sys_seteattr`. That replace stays allowed for an aware client
  when the KEK id is unchanged. If the client moves to stage-and-replace,
  create the new object in the same directory and rename it over the
  old name.
* Keep refusing cross-boundary moves, matching the earlier Windows and
  macOS decision. Return a cross-device error to the caller.
* Inherit policy from the server copy; still honor an explicit opt-out.
* Map `PVFS_EENCBOUND` to the Windows cross-device status used for
  `EXDEV`.

## macOS NFS (`feat/macos-nfs-client`, PR #3)

* The NFS bridge does not yet implement OFSENC1. `orangefs.rs` write
  and setattr currently call `ofs_io` and `truncate` on plaintext.
  Add client-side encrypt/decrypt, the aware declaration, and
  policy/opt-out handling. A modifying write or truncate must mint a
  fresh DEK and either replace the header on the same object or
  stage-and-replace inside the same directory.
* NFS rename must fail with `NFS3ERR_XDEV` when the server returns
  `PVFS_EENCBOUND`.
* Do not export raw ciphertext to unaware NFS clients when enforcement
  is on; the server will refuse those reads, and the bridge should
  present decrypted bytes only after it holds the KEK.
