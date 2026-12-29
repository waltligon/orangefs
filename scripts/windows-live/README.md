# Windows live checks

These scripts stand up the none, key, and PKI test servers and run the
checks that still need a stable LAN. They do not use a tunnel.

## Linux servers

Build OrangeFS with key and PKI security enabled, then:

    bash scripts/windows-live/start-test-servers.sh /opt/orangefs /var/tmp/ofs-live C:WINDOWS-HOSTNAME

`C:WINDOWS-HOSTNAME` is the Windows computer name with a `C:` prefix. The
script writes throwaway keys under `/var/tmp/ofs-live/client-secrets`.
Copy that directory to the Windows machine. The servers listen on
3335 (none), 3336 (key), and 3337 (PKI).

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
