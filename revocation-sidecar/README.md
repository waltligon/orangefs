# ofs-revocation-sidecar

A lightweight Rust sidecar that turns signed federated revocation signals into
OrangeFS `RevokedKeyIDs` updates and a `SIGHUP` trust reload on a running
`pvfs2-server` (Milestone 3 live reload, `purge_by_kid`). HTTP stays out of
`pvfs2-server`: the sidecar only edits the server config file and signals it.

## What it does

1. Polls one or more peer `/.well-known/revoked-subjects` feeds (TrustEdge
   format: the body is one compact JWS, `typ` `trustedge-revoked-subjects+jwt`,
   payload `iss`, `iat`, `exp`, `jti`, `cursor`, `entries[].subject`).
2. Optionally listens for SSF push delivery on a local address
   (`POST /ssf/events`) carrying signed CAEP Security Event Tokens, either as
   the raw compact JWS (`application/secevent+jwt`) or as JSON
   `{"set": "<jwt>"}`. CAEP `session-revoked` events, and
   `credential-change` events with `change_type` `revoke` or `delete`,
   revoke the named subject. Other verified events are acknowledged and ignored.
3. Maps federated subjects to OrangeFS key ids with `subject_kid_map`
   (JSON or TOML, reloaded when the file changes).
4. When the effective `RevokedKeyIDs` set changes, rewrites only that line
   inside `<Security>` of `fs.conf` (temp file + `fsync` + atomic
   `rename`, every other byte preserved) and sends `SIGHUP` to the pid in
   `server_pid_file`. An unchanged set touches neither the file nor the server.

## Fail-closed behaviour

- Only `EdDSA` (Ed25519), `ES256` and `RS256` are accepted, and the header
  algorithm must match the configured key type. `alg: none`, HMAC algorithms,
  `crit` headers, tampered signatures, signatures from unconfigured keys,
  expired tokens, `iat` in the future, missing `iat`, and issuer mismatches
  are rejected.
- Feed responses must carry `exp`. SETs may omit `exp` (RFC 8417); when
  present it is enforced.
- A rejected feed or SET never modifies `fs.conf` and never signals the server.
- Network errors, HTTP errors and unparsable responses keep the last verified
  revocation state. The sidecar never clears `RevokedKeyIDs` because a feed
  could not be fetched.
- With `preserve_existing_revoked = true` (default), `RevokedKeyIDs` already
  in `fs.conf` at sidecar start are kept, so manually configured revocations
  survive.
- Feeds are polled without `since`, so each verified response is the full list.
- `SIGHUP` is only sent to a process whose `/proc/<pid>/cmdline` contains
  `pvfs2-server`, unless `allow_any_pid_process = true`.
- If the config was written but `SIGHUP` could not be delivered (missing pid
  file, server down), the signal is retried on the next reconcile.
- Trusted key files must hold public keys; private keys are refused.

Revocation is additive: the sidecar does not un-revoke a subject. To lift a
revocation, stop the sidecar, edit `fs.conf`, and send `SIGHUP` yourself.

## Configuration

~~~toml
orangefs_config = "/etc/orangefs/fs.conf"
server_pid_file = "/var/run/pvfs2-server.pid"
subject_kid_map = "/etc/orangefs/subject-kids.json"
preserve_existing_revoked = true
poll_interval_secs = 30
clock_skew_secs = 60
state_file = "/var/lib/ofs-revocation/ssf-subjects.json"

ssf_listen = "127.0.0.1:8443"
ssf_trusted_keys = ["/etc/orangefs/trustedge-edge.pub.pem"]
ssf_issuer = "https://edge.example/t/org-a"
ssf_audience = "orangefs-sidecar"

[[feeds]]
url = "https://edge.example/t/org-a/.well-known/revoked-subjects"
trusted_key_files = ["/etc/orangefs/trustedge-edge.pub.pem"]
issuer = "https://edge.example/t/org-a"
poll_interval_secs = 15
~~~

Relative paths are resolved against the directory of the config file.
Trusted keys may be PEM public keys or JWK / single-key JWK set files.

Subject map, JSON:

~~~json
{
  "subject-alice": ["0123456789abcdef0123456789abcdef"],
  "subject-bob": "fedcba9876543210fedcba9876543210"
}
~~~

or TOML:

~~~toml
[subjects]
"subject-alice" = ["0123456789abcdef0123456789abcdef"]
~~~

A key id is the OrangeFS kid: the first 16 bytes of SHA-256 over the DER
SubjectPublicKeyInfo, as 32 hex characters.

~~~
openssl pkey -in key.pem -pubout -outform DER | openssl dgst -sha256 -binary | head -c16 | od -An -tx1 | tr -d ' \n'
~~~

The sidecar needs write permission on `fs.conf` and its directory, and
permission to signal `pvfs2-server` (normally the same user).

## Run

~~~
cargo build --release
./target/release/ofs-revocation-sidecar /etc/orangefs/revocation-sidecar.toml
~~~

`--once` polls each feed one time, reconciles and exits.

## Tests

~~~
cargo test
test/run-live.sh /path/to/key-mode/install
~~~

`test/run-live.sh` starts an isolated key-mode `pvfs2-server` (ports 3570,
mock feed 3580, SSF receiver 3581), checks that tampered, wrongly signed,
expired, unsigned and plain-JSON feeds and bad SETs leave `fs.conf` untouched,
then checks feed-driven and SSF-driven revocation end to end on one server pid.
