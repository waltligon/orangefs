# Encryption-boundary changes for aware clients

The server enforces OFSENC1 directory boundaries when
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
* Treat `OFSENCPOL1;v=1;alg=NONE` as an explicit opt-out. While
  enforcement is on, the server copies the parent directory's policy
  onto every new directory, including that opt-out marker. A client
  that still writes the policy after `mkdir` must write the same value
  the server already stored. It must not walk past an opt-out and copy
  an encrypted ancestor onto the new directory.
* `PINT_enc_policy_decode` accepts only an encrypted policy
  (`alg=A256GCM`). The opt-out marker is a separate value. A decoder
  that treats `alg=NONE` as malformed will reject a nested plaintext
  directory.
* Do not strip or rewrite `user.ofs.enc.hdr` unless the client is the
  aware writer performing a rewrite. Do not set `user.ofs.enc.bind`.
  The server writes `!unlinked` there until the first link. An ordinary
  client, including root, cannot set or clear that marker. In security
  mode none a forged capability is outside that guarantee.
* An unaware client cannot create a symlink inside an encrypted
  directory. The first link of a new symlink is refused unless the
  client declares encryption awareness. `pvfs2-ln` does not declare it.
  An aware client may create the symlink. A rename of an object with no
  policy and no bind stamp is a move of an existing object, not a
  new directory.
* Modifying an encrypted file must use a fresh DEK. Create a new object
  in the same directory, write the new ciphertext, set its
  `user.ofs.enc.hdr`, and rename that object over the old name. The
  old object stays intact until the rename, so a concurrent reader
  sees either the previous ciphertext and header or the new pair, and
  a crash before the rename leaves the old file in place. Do not
  delete the header of the live object: without the header, other
  clients can treat the object as plaintext, and a crash in that
  window loses the file. The replacement header must keep the same
  KEK id.
* Policy set, clear, and opt-out are limited to the directory owner or
  uid 0, and only from an aware client.
* Leave a hook for later transparent encryption. Do not treat the
  current kernel client as encryption-aware.

## Server inheritance and a client that copies the policy

On `mkdir`, the server stamps the new directory before the client sees
success:

* encrypted parent: the child receives the same `user.ofs.enc.policy`
* opt-out parent (`alg=NONE`): the child receives `alg=NONE`
* plaintext parent with no policy: the child receives no policy

A client that then copies the immediate parent policy writes the same
bytes the server already stored. That rewrite is allowed for an aware
owner and does not change the boundary.

A nested opt-out survives that rewrite only if the client copies the
immediate parent. If the parent is `alg=NONE`, the client must either
leave the server stamp alone or write `alg=NONE` again. Copying the
nearest encrypted ancestor would replace the opt-out and is refused
only if the client is not allowed to change policy; an aware owner
could otherwise undo the opt-out. Clients should stop doing their own
inheritance once they talk to an enforcing server, and they must treat
`alg=NONE` as plaintext rather than as a decode error.

## S3 gateway (`feat/s3-gateway-prototype`)

* Call the aware declaration before reads and writes.
* Stop walking ancestors for the policy once the server copies it.
  Read the immediate directory policy, and honor the opt-out marker.
* On rename or copy across buckets/prefixes, refuse when effective
  policies differ and surface `EXDEV` (or the gateway equivalent).
* Map server `PVFS_EENCBOUND` instead of treating it as a generic I/O
  error.

## Windows WinFsp (`cursor/windows-winfsp-security-985b`)

Head of that branch is `cb89d86d4`. Encrypted flush is no longer an
in-place header replace. `ofs_enc_flush` mints a fresh DEK and
`enc_stage_and_replace` writes the new ciphertext to a sibling
`.ofs-new` in the same directory, copies the previous object to
`.ofs-bak`, then rewrites the original object and replaces its header.
Recovery copies the backup back if a flush dies between the body write
and the header write. Those siblings stay in the same directory, so
the server's same-directory rename and header-replace rules allow the
flush. The replacement header must keep the same KEK id.

* Set the aware declaration in the WinFsp backend before create, write,
  and read of encrypted objects.
* `ofs_enc_prepare_create` and `ofs_enc_dir_policy` decode the
  immediate parent policy with `PINT_enc_policy_decode`. That decoder
  rejects `alg=NONE`. Treat the opt-out marker as plaintext before
  calling the decoder, or a file created in a nested opt-out directory
  fails.
* Commit `0672d0317` copies only the immediate parent policy on mkdir.
  After the server stamps the child, that copy must write the same
  value, including `alg=NONE`. Do not replace an opt-out with an
  encrypted ancestor policy.
* Keep refusing cross-boundary moves. Return a cross-device error to
  the caller.
* Map `PVFS_EENCBOUND` to the Windows cross-device status used for
  `EXDEV`.

## macOS NFS (`feat/macos-nfs-client`)

Head of that branch is `1172db9b` (`macos-client: transparent
encryption, security matrix, and manual CI`). The NFS bridge does
implement OFSENC1 in `macos-client/ofs-mac-nfs/csrc/ofs_nfs_ffi.c`.

* `ofs_write_plain` loads the plaintext, then `ofs_rewrite` deletes the
  old header, truncates, writes ciphertext under a fresh DEK, and sets
  the new header on the same object. That in-place sequence leaves a
  window where the object has no header. Change the bridge to stage a
  new object with its header in the same directory and rename it over
  the old name. The replacement header must keep the same KEK id.
* `ofs_mkdir` calls `ofs_inherit_policy`, which reads the immediate
  parent with `get_policy` and, when a policy is present, writes it
  onto the child. `get_policy` returns a decode error for `alg=NONE`,
  so mkdir under a nested opt-out fails until the client recognizes
  that marker and leaves the server's `alg=NONE` stamp in place.
* Declare awareness before encrypted reads and writes.
* NFS rename must fail with `NFS3ERR_XDEV` when the server returns
  `PVFS_EENCBOUND`.
* Export decrypted bytes only after the bridge holds the KEK. The
  server refuses unaware reads of ciphertext.
