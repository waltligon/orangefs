# Windows live checks

These scripts stand up the none, key, and PKI test servers and run the
checks that still need a stable LAN. They do not use a tunnel.

## Linux servers

Build OrangeFS with key and PKI security enabled, then:

    bash scripts/windows-live/start-test-servers.sh /opt/orangefs /var/tmp/ofs-live C:WINDOWS-HOSTNAME 192.168.1.10 Docker

`C:WINDOWS-HOSTNAME` is case-sensitive and must equal `C:` followed by
the Windows `gethostname()` output. The fourth argument is the address
Windows uses to reach this host. The script writes throwaway keys under
`/var/tmp/ofs-live/client-secrets`, including two KEKs. `enc-a` uses the
first KEK and `enc-b` uses the second. The key-mode trust store includes
both the Windows issuer and `C:` plus this Linux host's `hostname`.
The servers listen on 3335 (none), 3336 (key), and 3337 (PKI).

PKI with `user-mode server` needs a server built with
`--enable-security=cert`. The server checks the user certificate against
`TrustStore`/`CAFile` and signs with `ServerKey`. LDAP is not required
for `user-mode server`. The WinFsp client does not implement
`user-mode ldap`.

After a Windows write, check raw storage on the server:

    bash scripts/windows-live/verify-raw-storage.sh /var/tmp/ofs-live/none/tab \
      /var/tmp/ofs-live/client-secrets/enc/kek.ring /mixed/enc-a/file.bin /tmp/expected.bin


Stop them by killing the pid files under `/var/tmp/ofs-live/*/server.pid`.

## Windows checks

    powershell -File scripts\windows-live\run-remaining-checks.ps1 `
      -ClientExe C:\OrangeFS\orangefs-client-winfsp.exe `
      -SecretRoot C:\ofs-live\client-secrets `
      -PkiDir C:\ofs-live\client-secrets\pki `
      -ServerHost 192.168.1.10

Add `-IncludeService` from an elevated shell to repeat the service
start and stop cycles. The script runs three console stop cycles under
load in each security mode, then `run-final-matrix.ps1` and
`run-move-boundary.ps1`.
