# OrangeFS client auto-configuration

A person gives one URL. The client fetches and verifies a signed profile,
the person signs in, and mounts plus short-lived certificates are set up
and renewed automatically. A tray or menu-bar panel sits on top of the
same agent interface.

## Components

| Path | Role |
|---|---|
| `ofs-profile` | Profile JWS, OpenID Federation trust chain, pinned mode, seq store, CA hash check, local policy |
| `ofs-enroll` | Profile publisher, `/v1/enroll`, `/v1/renew`, `/v1/devices`, UID leases, LDAP export, `subject_kid_map`, audit log |
| `ofs-agent` | Join CLI, renewal, managed Windows and Mac config, JSON-RPC |
| `ofs-test-idp` | Local test OpenID provider with PKCE and RFC 8693 token exchange |
| `ofs-panel` | Tauri 2 tray and menu-bar control panel |
| `fleet/` | ADMX/ADML and `.mobileconfig` templates |
| `docs/INTEGRATION.md` | Contract for the Windows and Mac clients and installers |

Phase 3 items are not included: hardware keys, AuthZEN inside token
exchange, SSF push, and AI-agent delegation. Those TrustEdge features are
not treated as shipped.

## Identity provider used in tests

No lab TrustEdge is available in this environment. End-to-end tests use
`ofs-test-idp`, a local OpenID provider that implements discovery, PKCE,
refresh tokens, and RFC 8693 token exchange.

## Build and test

```
./scripts/build.sh
./scripts/test.sh
./scripts/lab-up.sh /tmp/ofs-lab
```

Windows: `scripts/test-windows.ps1`  
macOS: `scripts/test-macos.sh`

GitHub Actions workflows in this repository are manual (`workflow_dispatch`)
only.

## Join

```
orangefs-client --join https://fs.example
```

Pinned non-federated join:

```
orangefs-client join 'https://fs.example?pin=sha256:...' --headless
```
