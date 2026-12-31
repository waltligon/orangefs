# Windows live checks

These scripts build the three compile-time security modes, stand up the
none, key and PKI test servers, and run the checks that still need a
stable LAN. They do not use a tunnel.

## Build

Security mode is fixed at configure time, so each mode needs its own
prefix:

    bash scripts/windows-live/build-modes.sh /path/to/orangefs /var/tmp/ofs-modes

That writes `/var/tmp/ofs-modes/inst-none`, `inst-key` and `inst-pki`.

## Linux servers

    bash scripts/windows-live/start-test-servers.sh /var/tmp/ofs-live 192.168.1.10 3335 C:WINDOWS-HOSTNAME docker

`SERVER_ADDR` is the address Windows uses to reach this host, not
`127.0.0.1`. `BASE_PORT` defaults to 3335. Additional arguments are
Windows user names; the default is `docker`. Certificates are also
written for `SYSTEM` and `ofs-admin`.

The script writes throwaway keys under the work directory, including two
KEKs. `enc-a` uses the first KEK and `enc-b` uses the second. Each mode
is seeded with the mixed tree, Linux-written sample files, a zero-length
encrypted file, and a damaged policy directory.

Key mode uses `CryptoProfile modern` and `LegacyCryptoCompat no`.

PKI maps the certificate CN through LDAP. The script starts a throwaway
user-space slapd on `127.0.0.1:3389` with anonymous bind, base
`ou=people,dc=ofs,dc=test`, naming attribute `cn`, and
`uidNumber`/`gidNumber`. The first Windows user CN maps to uid 1001.
`AdminIssuers` is
`/O=OrangeFS-WinFsp/CN=SYSTEM,/O=OrangeFS-WinFsp/CN=ofs-admin`.
If slapd is missing, the script stops unless `OFS_PKI_LDAP_FALLBACK=1`.

Generated Windows configuration:

    mount O: tcp://SERVER:3335/orangefs
    user-mode list
    security-mode none
    kek-ring C:\ofs-live\client-secrets\enc\kek.ring

    mount P: tcp://SERVER:3336/orangefs
    user-mode list
    security-mode key
    key-file C:\ofs-live\client-secrets\key\alg\ed25519.pem
    signing-alg ed25519
    security-timeout 3600
    kek-ring C:\ofs-live\client-secrets\enc\kek.ring

    mount Q: tcp://SERVER:3337/orangefs
    user-mode server
    security-mode pki
    security-timeout 3600
    ca-file C:\ofs-live\client-secrets\pki\ca.pem
    cert-dir-prefix C:\ofs-live\client-secrets\pki\%USERNAME%.pem
    key-file C:\ofs-live\client-secrets\pki\%USERNAME%.key
    kek-ring C:\ofs-live\client-secrets\enc\kek.ring

The exact lines, including the address and port used for that run, are
written to `$WORKDIR/cfg/windows-none.cfg`, `windows-key.cfg` and
`windows-pki.cfg`.

Stop the servers and slapd with:

    bash scripts/windows-live/stop-test-servers.sh /var/tmp/ofs-live

## Verify raw storage

After a Windows write, `run-enc-checks.ps1` writes a manifest of
`path`, SHA-256 of the plaintext, and KEK id or `plaintext`. On the
server:

    bash scripts/windows-live/verify-raw-storage.sh \
      /var/tmp/ofs-modes/inst-none \
      /var/tmp/ofs-live/none/tab \
      /var/tmp/ofs-live/client-secrets/enc/kek.ring \
      /path/to/manifest.txt

Paths in the manifest are OrangeFS paths under the tab mount prefix,
for example `/mnt/ofs-live-none/mixed/enc-a/file.bin` when the tab
mount point is `/mnt/ofs-live-none`. Zero-length files are accepted.

## Linux encryption suite

    bash scripts/windows-live/run-linux-enc-suite.sh /var/tmp/ofs-live

## Windows checks

    powershell -File scripts\windows-live\run-remaining-checks.ps1 `
      -ClientExe C:\OrangeFS\orangefs-client-winfsp.exe `
      -SecretRoot C:\ofs-live\client-secrets `
      -PkiDir C:\ofs-live\client-secrets\pki `
      -ServerHost 192.168.1.10

`run-enc-checks.ps1` covers WriteAllBytes, WriteAllText, CreateNew with
Flush, cmd copy, zero-length files, overwrite, append, robocopy /MOV
across a policy boundary, and a process kill during rewrites. It writes
the manifest used by `verify-raw-storage.sh`.
