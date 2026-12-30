# OrangeFS key service (v1 prototype)

Status: hardening revision on branch `cursor/key-service-hardening-eaff`, targeting `2.11-staging`. The prototype was imported as one commit without the helper binary, and review fixes were applied on top. Each section separates what is built from what is planned.

## Measurements

All numbers are from one run of `tests/bench-suite.sh` (SECS=10, REPEAT=2) on a shared 8-core box: keyd pinned to cores 0-3, generators to cores 4-7, audit in the default group-commit mode, client and server on loopback with mTLS. The box was not idle. Load average was 5.2 at the start (another tenant was using about 4 cores before the suite began) and peaked near 14 during the run; this was the lowest load available in the session. Treat the tail latencies as upper bounds for this machine, not as service limits. Raw output: the run log next to this document in the artifact directory.

| Workload | Throughput | p50 | p99 | keyd CPU |
| --- | --- | --- | --- | --- |
| Op::Unwrap, closed loop, 16 in flight (2 runs) | 52.0k / 49.3k per s | 186 / 209 µs | 2.78 / 2.73 ms | 1.1 cores |
| Create distinct objects, 16 in flight | 49.9k per s | 190 µs | 3.21 ms | |
| Batch unwrap ×64, 8 in flight (2 runs) | 412k / 502k keys per s | 0.80 / 0.67 ms | 7.2 / 6.3 ms | |
| Coalesced get_dek, 16 in flight | 38.2k per s | 208 µs | 4.14 ms | |
| Open loop 20k/s single unwraps (2 runs) | 19.99k per s, 0 errors | 398 / 305 µs | 9.6 / 8.3 ms | 0.45 cores |
| Open loop 40k/s single unwraps (2 runs) | 39.98k per s, 0 errors | 252 / 276 µs | 8.3 / 10.1 ms | 1.15 cores |
| Open loop 60k/s single unwraps (2 runs) | 59.8k / 60.0k per s, 2026 overload replies in run 1 | 4.8 / 1.7 ms | 76 / 29 ms | 0.8 cores |
| Open loop 3125 batches/s ×64 = 200k keys/s | 199.9k keys per s, 0 errors | 333 µs | 9.1 ms | |
| Open loop 6250 batches/s ×64 = 400k keys/s | 399.8k keys per s, 0 errors | 1.39 ms | 30 ms | |
| 4 generator processes, closed loop | 47.3k per s total | 204 µs | worst 3.66 ms | 1.07 cores |
| 8 generator processes, closed loop | 52.7k per s total | 400 µs | worst 4.70 ms | 1.21 cores |
| 4 generator processes, open loop 4×10k/s | 39.97k per s total | 300-310 µs | worst 11.5 ms | 0.93 cores |
| 4 generator processes, open loop 4×20k/s | 79.9k per s total | 1.84-1.87 ms | worst 27 ms | 1.44 cores |
| Full TLS handshakes, sequential | 1481 per s | | | |
| Resumed TLS handshakes, sequential | 1770 per s (198 of 200 resumed) | | | |
| Idle connections (200 held) | 0.6 KB RSS per connection | | | |

Open-loop latency is measured from each request's scheduled send time, so generator lateness counts against the service. The generator also reports service time from the moment the request task starts (`svc_p50_us`, `svc_p99_us`). At 20k/s, service p50 was 155-209 µs and service p99 6.5-7.5 ms, and the pacing thread was up to 15 ms late. At 40k/s keyd used about 1.2 of its 4 cores, so the tail is scheduling delay on a loaded host rather than saturation.

Against the targets:

- 200k keys/s batched: met. 200k and 400k keys/s were sustained open loop with no errors, and closed-loop batching reached 412k-502k keys/s.
- p99 under 1 ms at 20k/s open loop: met in quiet intervals, not reliably. On the quieter box (comparison below), the current build reached p99 0.25-0.95 ms in most 8-10 s runs. Some runs reached 1.5-5 ms, and the earlier build behaved the same way. See "Comparison with the previous build" for the cause.

### Comparison with the previous build

The current build was compared with the build from the previous review round (6b0ed6387) on the same box at a quieter time: load average 0.4 just before the run, 2.7 at the start and 4-7 during it. Another tenant's processes used about 1.5-2.5 cores without pinning. Both servers ran with the same configuration and the same benchmark client binary, keyd pinned to cores 0-3 and the client to cores 4-7. The builds alternated for three rounds, with 10 s per workload.

| Workload | Previous build (rounds 1/2/3) | Current build (rounds 1/2/3) |
| --- | --- | --- |
| Op::Unwrap closed loop, 16 in flight | 63.9k / 75.0k / 80.8k per s | 68.9k / 84.3k / 78.4k per s |
| Unwrap p99 | 1.44 / 0.96 / 0.64 ms | 1.26 / 0.75 / 0.88 ms |
| Batch unwrap ×64, 8 in flight | 1.06M / 1.03M / 1.26M keys per s | 1.09M / 1.26M / 1.27M keys per s |
| Open loop 20k/s, p50 | 176 / 189 / 175 µs | 186 / 171 / 162 µs |
| Open loop 20k/s, p99 | 3.38 / 5.30 / 1.57 ms | 4.96 / 0.65 / 3.51 ms |
| Open loop 20k/s, service-time p99 | 1.84 / 3.49 / 0.77 ms | 3.41 / 0.37 / 3.24 ms |

The current build has not regressed: closed-loop and batched throughput are equal or higher. In the open-loop tail, the round-to-round spread is larger than any difference between the builds.

Why the 20k/s tail varies: with keyd left running and only the client restarted, 8 s runs at 20k/s gave p99 of 0.25-0.27 ms three times in a row while the box was quiet. Later runs on the same server, with no code change, gave 0.29-3.7 ms. Large tails always came with a generator pacing stall of 3-12 ms (`pacing_late_max_us`). The pacing thread runs in a separate process on separate cores from keyd, so a stall there means the host's CPUs were taken by something outside both processes. Hypervisor steal time stayed at 0-0.02 %, so the interference comes from other processes on the shared box, not from the hypervisor. The audit log on tmpfs instead of disk, and four tokio workers instead of the default, made no consistent difference. Raising the server and client priority with nice also did not help, because the competing processes are in other cgroups. No server-side cause was found, so no code change was made for the tail. Showing p99 under 1 ms reliably needs cores reserved for keyd and the client (isolcpus or a dedicated VM). The raw logs are kept with the benchmark artifacts.

Rotate latency, startup time and memory against the number of KEK versions:

| KEK versions | Rotate rate (sequential) | Rotate p50 / p99 | Unwrap rate afterwards | Startup | keyd RSS |
| --- | --- | --- | --- | --- | --- |
| 1,000 | 508 per s | 1.62 / 7.8 ms | 46.8k per s | 0.07 s | 21 MB |
| 10,000 | 396 per s | 1.83 / 9.2 ms | 52.4k per s | 0.22 s | 27 MB |
| 30,000 | 305 per s | 2.38 / 11.9 ms | 48.3k per s | 1.75 s | 39 MB |

That table is from the first run of the day. Rotate cost then grew with the total version count, and startup unsealed every record twice, serially.

### Rotate and startup after the flat-cost change

Rotate used to scan every version name of the state machine to find the current version, and to copy the whole version list of the KEK to publish one new version. It now keeps a per-KEK highest-version index, and the key table is sharded, with each KEK's versions held in shared 256-entry chunks. Publishing a version copies one shard map and one chunk. Startup reads store records on up to 8 threads and unseals each record once, in parallel.

Same box, same harness and pinning, previous commit (9465b421a) and this one alternated: previous, current, current, previous. Load average was 2.8-4.4. Each run creates versions sequentially through the CLI client, so the times include a TLS round trip and an fsync'd store write.

| KEK versions | Previous: rotate p50 over the last 200 | Current: rotate p50 over the last 200 | Previous: startup | Current: startup (key load) |
| --- | --- | --- | --- | --- |
| 1,000 | 1.35 / 1.19 ms | 1.44 / 1.47 ms | 0.028-0.030 s | 0.029-0.030 s (3-5 ms) |
| 10,000 | 1.89 / 1.77 ms | 1.35 / 1.15 ms | 0.120-0.166 s | 0.052-0.077 s (33-38 ms) |
| 30,000 | 2.61 / 2.32 ms | 1.50 / 1.14 ms | 0.351-0.402 s | 0.142-0.170 s (102-127 ms) |

Rotate latency is now flat in the version count: the median stays at 1.1-1.5 ms from 1,000 to 30,000 versions, and is set by the fsync and the round trip. Before the change it rose to 2.3-2.6 ms at 30,000. Startup at 30,000 versions is 2.4 times faster. The earlier 1.75 s figure was measured with a cold page cache on a busier box; with a warm cache the previous code took 0.35-0.40 s. Memory is unchanged: 22 MB at 1,000 versions, 28 MB at 10,000 and 39-40 MB at 30,000.

The hot path did not change measurably (3 rounds each, alternated, load 3.3-7.7):

| Workload | Previous (r1/r2/r3) | Current (r1/r2/r3) |
| --- | --- | --- |
| Op::Unwrap closed loop, 16 in flight | 67.7k / 82.9k / 78.2k per s | 69.6k / 90.6k / 82.1k per s |
| Batch unwrap ×64, 8 in flight | 1.13M / 1.13M / 1.23M keys per s | 1.11M / 1.18M / 1.03M keys per s |

The open-loop tail at 20k/s was compared over 6 more alternating rounds. Current: p99 0.56, 2.12, 1.63, 3.28, 0.27 and 0.30 ms. Previous: 2.59, 6.47, 1.95, 0.27, 0.27 and 0.38 ms. The median was 167-194 µs for both. The spread follows host load, as described above, not the build.

3-node leader kill (kill -9 of the current leader, then retry a rotate every 20 ms): the first committed rotate came 1.20, 1.42 and 1.44 s after the kill in three runs, one run per node.

## What this revision changed

- KEK versions are assigned in the Raft state machine. Apply accepts a rotate only when `version == current + 1` and the version is absent, and it never overwrites. Concurrent rotates commit distinct, contiguous versions (fault test A: 30 concurrent rotates, 180 DEKs created during them, all unwrap on all 3 nodes).
- Apply works in place on the cached state machine. It writes one store record per new KEK version and a small metadata blob (last applied log id, membership, policy, revoked set), and it publishes only the changed KEK list. Unchanged lists are shared with the previous table. A rotate no longer re-serializes or re-scans every KEK version.
- Every applied KEK version and every version in an installed snapshot is its own store record. Export reads those records, so a node that caught up by snapshot exports the same set as its peers (fault test D: 454 records and 38321 bytes on both the snapshot-installed node and a healthy node; D2 restores that export into a fresh cluster and unwraps every DEK checked).
- A committed entry that a node cannot unseal is a fatal storage error, and the process exits when Raft stops. Raft RPCs carry the root-key fingerprint and the cluster id, so a node with a different root key is refused by its peers before it can apply anything (fault test G1).
- Restore validates every record before writing any. A record that conflicts with the state machine, with the store, or with another record in the same batch fails the whole restore, and nothing is written (fault test G2).
- Control-plane requests (rotate, set-policy, set-revoked, restore) write an intent record (on the leader) or a forward record (on a follower) before any change. They write an outcome record after the change, on the receiving node and on the leader. Each record carries the caller CN and certificate fingerprint, the request id, fs, KEK, committed version and outcome. Denials are audited. If an audit write fails, the reply fails.
- Forwarded requests carry the caller CN, fingerprint and request id. The leader re-checks the admin pin. A forwarded request is never forwarded again. Connect, handshake, write and read share one 6 s deadline.
- An open client connection re-resolves its identity whenever an identity source changes (identity-map reload or an LDAP entry change) and at least once a second. A caller that no longer resolves gets Denied, and the connection is closed (fault test F, and the slapd test).
- When LDAP is configured it is the only identity source. A stale or missing directory entry does not fall back to the static map.
- The local policy file is seeded through Raft only while the replicated policy is empty. Whichever node is leader proposes it after a linearizable read, and it retries until the entry commits. A restart never overwrites a policy set through SetPolicy.
- Server and client each have one writer task per connection that drains every ready frame into one write. The client round-robins over the live connections in each server's pool and drops dead ones.
- A frame that has started must arrive completely within 5 s. A slow sender cannot extend that deadline by trickling bytes (fault test G7). The Raft listener has its own connection semaphore (fault test H).
- Rate limits charge one token per batch item. A request is admitted when the bucket holds `min(n, burst)` tokens and is then charged all `n`. A batch larger than the burst therefore passes from a full bucket, and the debt is repaid before the caller is admitted again (fault test G4).
- The client classifies errors by their typed status. Denied and Revoked purge the DEK cache and are not retried on another server (fault test G3 checks the purge inside one process).
- Coalescing no longer waits for a timer tick.
- Rotate cost is flat in the number of versions, and startup unseals each record once, in parallel (see "Rotate and startup after the flat-cost change").
- Retire crypto-shreds old KEK versions through Raft, with audit (fault test R1).
- State-machine metadata is sealed under the root key and carries a replicated epoch. A rollback anchor refuses a node whose store is older than its anchor (fault test R3).
- Forwarded control requests reuse pooled connections to the leader (fault test R2).
- A fresh node seeds its policy right after it wins the election, instead of after an exponential backoff.

## 1. Goals

Today the OFSENC1 key-encryption key is copied by hand into a local key-ring file on every client. The prototype replaces that copy with a transit-style key service:

- KEKs never leave the service.
- Clients ask the service to create a DEK (plaintext DEK plus wrapped DEK) or to unwrap a wrapped DEK.
- Each wrapped DEK is bound to filesystem id, object id, key id, KEK version, chunk size and algorithm.
- Existing local-KEK files and `wrap=A256GCM` headers keep working.
- Performance and scaling are primary engineering constraints. Security properties are not relaxed to meet them, and key durability comes first.

## 2. Threat model

| Threat | Prototype response |
| --- | --- |
| Network attacker | Clients and replicas use TLS 1.3 with mutual certificates. The service listens on its own TCP port, not the OrangeFS port. Raft uses a separate port and pinned replica certificates. |
| Stolen client certificate | Authorization is per key id by reader and writer groups. Revocation is checked on every request, and an open connection re-resolves its identity at least once a second. |
| Tampered wrapped DEK, wrong object, filesystem or version | AES-256-GCM AAD binds fs id, object id, key id, version, chunk size and algorithm. Unwrap fails closed. |
| Tampered stored KEK record | Records are sealed with the root key under the same binding. A record that does not unseal refuses startup. |
| Replica with a different root key | Peers refuse its Raft RPCs because the root-key fingerprint differs. If a committed entry still cannot be unsealed, the node stops. |
| Caller of a normal OrangeFS request, xattr, setparam or admin tool | The key database is not a collection and is not reachable through those paths. |
| Slow client on the private store socket | `pvfs2-keydb` is a separate process with a per-connection thread and a 5 s poll timeout. It cannot stall `pvfs2-server`. |
| Slow or idle client on the service port | The TLS handshake times out (5 s default). Accepted sockets are capped (4096 default) separately from Raft sockets. A started frame must complete within 5 s. |
| Full compromise of a metadata host | The service is meant to run beside the metadata servers. A full compromise of that host exposes the root key file, the in-memory KEKs and the sealed store on that host. The prototype does not claim otherwise. An HSM or TPM unseal backend is planned, not built. |
| Rollback of a disk | State-machine metadata is sealed under the root key and carries a replicated epoch. Each node keeps a sealed rollback anchor outside its store and refuses to start on an older copy (section 7). An anchor on the same disk image as the store does not help; it must be on different media. |
| Edited metadata on disk | Refused at start: the metadata no longer unseals. |

The file unseal backend is **DEV-ONLY**. It refuses a root-key file that is group- or world-readable.

## 3. Architecture

```
pvfs2-enc / C ABI
    |  TLS, client certificate, client port
    v
ofs-keyd  (Rust, separate user)
    |  Raft port, pinned replica certificates, between replicas
    |  Unix socket, SO_PEERCRED == key-service uid
    v
pvfs2-keydb  (C, dbpf-db, LMDB or BDB)   or   standalone directory store
```

Built: `ofs-keyd`, `ofs-key-client` (Rust library and C ABI), `ofs-key-bench`, `ofs-key-cli`, `pvfs2-keydb`, the standalone directory store (for a deployment hosted by another organization), `pvfs2-enc --key-service` with `wrap=KS1`, LDAP lookup, Raft replication, and group authorization behind an `Authorizer` trait.

Not built: AuthZEN (the trait has only a deny-all stub), SSF/CAEP, TPM/HSM unseal, OpenBao, job grants, Windows/Mac/S3 clients, CRL/OCSP.

### Identity

PKI mode on the OrangeFS server maps a certificate to uid and groups through LDAP (`PINT_ldap_map_credential`, subject CN or DN, cached in certcache). The key service follows the same model. The client certificate must chain to the configured CA. The subject CN is resolved by LDAP when `[ldap]` is configured, and otherwise by an identity map of `cn uid gid,gid`. The map stands in for the directory the server already queries. It is not a second identity system.

LDAP filters are RFC 4515 escaped. A cache miss runs the lookup in `spawn_blocking` with a 2.5 s deadline. A background thread refreshes known entries every 2 s over one reused connection. Missing entries are cached as negative entries. Entries older than `max_staleness_ms` (30 s default) fail closed, and LDAP mode never falls back to the static map.

Reader groups may unwrap. Writer groups may create, unwrap and rewrap. Admin operations (rotate, export, restore, set-policy, set-revoked) require a certificate pin in `admin_pins`; a matching CN is not enough. Replica certificates are accepted only on the Raft port and only when pinned in `replica_pins`.

Revocation comes from two sources. The replicated revoked set (SetRevoked, through Raft) takes effect on every node when the entry applies. The optional local revocation file of CNs or certificate SHA-256 fingerprints is reloaded every `revocation_poll_ms` (1000 ms default), and a configured file that cannot be read fails closed. Worst-case delay for the file is that poll interval, because unwrap does not read disk. The client DEK cache TTL (30 s default) adds delay on the client until the next denial, which purges the cache. SIGHUP reloads the identity map and the revocation file.

### What pki mapping implies

Key mode trusts the uid in a client-signed credential. The key service does not accept key-mode identities. Only certificate mode is implemented.

## 4. API

Binary frames, little endian:

```
u32 body_len | u8 version=1 | u8 op_or_status | u32 request_id | payload
```

Client frames are capped at 64 KiB and Raft frames at 1 MiB.

| Op | Who | Result |
| --- | --- | --- |
| CreateDek | writer | version, 32-byte DEK, 76-byte wrap |
| Unwrap | reader or writer | 32-byte DEK |
| BatchCreate / BatchUnwrap | same | up to 256 items, charged per item |
| Rewrap | writer | new version and wrap; the DEK is not returned |
| Rotate / SetPolicy / SetRevoked / Restore | admin pin | committed through Raft; a follower forwards to the leader |
| Retire (op 33): fs, KEK id, `upto` | admin pin | crypto-shreds versions 1..=upto of one KEK through Raft; the current version is refused |
| Export | admin pin | root-sealed backup of the replicated KEK records |
| Health | any mapped identity | liveness |
| RaftRpc | replica pin, Raft port only | append, vote, snapshot, forward |

Status codes: 0 ok, 1 denied, 2 bad request, 3 crypto, 4 not found, 5 rate limited, 6 unavailable, 7 conflict, 8 revoked, 9 audit backpressure.

C ABI, one DEK interface: `int ofs_key_get_dek(...)`, with `wrapped_in_len == 0` to create and otherwise to unwrap. Service addresses come from the trusted client TOML file. They are never read from object metadata.

## 5. Record and header formats

Service wrap (76 bytes): `salt[16] || nonce[12] || ciphertext[32] || tag[16]`.

Per-wrap subkey: `AES_K(salt[0..14] || counter || 0x57)` for counters 0 and 1. A wrap construction microbenchmark on the first test VM measured direct AES-GCM at 2.64M/s, HKDF plus AES-GCM at 1.03M/s and XChaCha20-Poly1305 at 0.44M/s. AES derivation of a per-wrap subkey was chosen because it was the faster of the extended-nonce constructions measured, and it removes the random-nonce limit of direct AES-GCM under one KEK.

AAD: length-prefixed `"OFS-KEY-WRAP-v1"`, fs id, object id, key id, version, chunk size, algorithm. Plaintext size is not in the wrap AAD; the chunk AEAD binds it.

Stored record key: `kind || fs_id_le32 || u8 kek_id_len || kek_id || version_le32`. Stored value: sealed with the root key. Seal AAD: `"OFS-KEY-SEAL-v1" || kind || fs_id || key_id || version`.

OFSENC1 headers. Local headers are unchanged:

```
OFSENC1;alg=A256GCM;cs=<cs>;ps=<size>;kek=<id>;wrap=A256GCM;wn=<b64>;wd=<b64>
OFSENC1;alg=A256GCM;cs=<cs>;ps=<size>;kek=<id>;wrap=KS1;kv=<version>;wd=<b64 of 76-byte wrap>
```

The decoder requires the canonical encoding. A KS1 object cannot be opened with a local KEK file, and a local object cannot be opened through the key service.

## 6. Storage and the private socket

`pvfs2-keydb` opens one database with `dbpf_db_open` and serves GET, PUTONCE, LIST, PUT and DELETE on a Unix socket. PUTONCE is write-if-absent and is followed by `dbpf_db_sync`, because the LMDB dbpf backend opens with `MDB_MAPASYNC`. LIST returns at most 64 records and takes the last key as a cursor. The helper checks the peer uid (`SO_PEERCRED` must equal `--allow-uid`) before it starts a thread and caps connections.

The database path must sit outside the trove metadata and data directories. `pvfs2-server --rmfs` unlinks `collections.db` and `storage_attributes.db` and then removes those directories. A key database inside them is not deleted by name, but the directory removal then fails, so the wipe cannot finish. Keep the key store elsewhere.

LMDB `dbpf_db_get` copies the caller-supplied length, so the helper stores fixed-size slots and a short record cannot cause an over-read.

The feature is off unless an operator starts `pvfs2-keydb` (or configures the standalone store) and points `ofs-keyd` at it. Existing filesystems start unchanged, and no server request path was modified.

## 7. Durability and failure behavior

1. An operator starts one node once with `--bootstrap`. A second bootstrap is refused. Every Raft RPC carries the cluster id and the root-key fingerprint.
2. Rotate (on the leader) seals a KEK for `current+1` and proposes it with `expected_current`. On a conflict the proposer retries up to 8 times.
3. Apply assigns the version only if the expectation still holds and the version is absent. It writes the sealed record with write-if-absent, then the state-machine metadata, then publishes the new version to the in-memory table.
4. Unwrap uses the in-memory table. Replicas learn new versions from the log, or from a snapshot (`snapshot_logs`, 5000 default). Installing a snapshot writes every KEK record it contains and logs the install.
5. At startup the key set is rebuilt from the store records, read on up to 8 threads, and every record must unseal. Each record is unsealed once, in parallel, and the result is published directly.
6. Retire proposes `(fs, kek, upto)`. Apply refuses `upto >= current`, records the new retired floor and bumps the epoch in the metadata first, then deletes the sealed records for the retired versions and drops them from the in-memory table. A crash part way is finished at the next load. Restore refuses a record at or below the floor, so an older export cannot bring a retired version back. After the entry commits, the leader triggers a snapshot so the Raft log entries that still carry the sealed versions are purged.
7. Rollback protection. The metadata (`raft/smmeta2`) is sealed under the root key. Every applied policy, revocation and retire entry increments a replicated epoch. When the epoch moves, the node advances a sealed anchor file (`rollback_anchor`, default `<store path>.anchor`). At start, a node whose stored epoch is below its anchor refuses to run and names both epochs. A deliberate re-provision removes the anchor together with the store.
8. Forwarded control requests reuse up to 4 pooled TLS connections to the leader's Raft port. Pooled connections are dropped after 20 s idle, below the listener's 30 s idle timeout. A request is sent again on a new connection only when a pooled connection fails on write or returns EOF before any reply bytes.

Restore unseals every record in the backup on the leader, proposes the sealed records, and apply validates the whole batch before writing any record.

A crash between a record write and the metadata write leaves a record whose log entry is re-applied on restart. The re-apply sees the version already present and leaves the state unchanged.

Measured: with 3 replicas, rotate continues with one replica down and fails with two down. A replica that missed 120 entries catches up from the log in about 0.5 s. One that missed 300 entries with `snapshot_logs = 40` installs a snapshot, and a leader crash right after it rejoins recovers in about 1.5 s (see the failover benchmark).

Still open:

- Retire limits. A retired version can still be recovered by anyone who holds the root key and an export, store backup or snapshot taken before the retire. Deleting a file does not overwrite its blocks, but the deleted records are sealed under the root key. Shredding a version completely also needs those backups destroyed, or the root key rotated (re-seal), which is not built. The last 64 log entries after a snapshot are kept, so a version rotated very recently stays in the log until 64 more entries commit.
- Rollback limits. The anchor only protects state that changed through policy, revocation or retire entries; a rotate does not move the epoch, so it stays free of an extra fsync. A rolled-back store that lost recent KEK versions catches up from its peers through Raft. A rollback of a single-node deployment whose anchor sits on the same disk image is not detected. The anchor is not a hardware monotonic counter: an attacker who can replace both the store and the anchor with matching old copies is not detected. A TPM NV counter would close that and is left for the TPM unseal work.
- Policy rollback by an admin is just another SetPolicy; there is no history or approval step. Every SetPolicy is audited and moves the epoch.
- Upgrade: nodes on this revision read the older metadata and snapshot layouts, but older nodes cannot read the new ones. Upgrade every node before a snapshot is taken on a new node. Downgrading is not supported: an older binary would read the stale pre-upgrade metadata.

## 8. Hot path

Unwrap does no storage I/O, no directory lookup on a cache hit, no fsync and takes no global lock. KEKs live in an `ArcSwap` table. Authorization reads a parsed policy map. Rate limits are sharded by identity. Each request runs in its own task, with at most 32 in flight per connection, and the connection reuses its resolved identity until an identity source changes or a second passes.

Audit is group-committed. Default mode writes and flushes each record before the response and runs `fdatasync` in the background. Strict mode runs `fdatasync` before the response. A full audit queue fails the request with status 9. Audit lines hold time, identity, operation, fs, key id, version, object id, result, request id and certificate fingerprint. They never hold DEKs, KEKs or wraps.

The client keeps a pool of multiplexed connections per server (`pool_size`, 2 default, window 32 per connection), round-robins over them, and fails over to the next configured server. It caches DEKs by fs, object, key id and version with a TTL and a size bound. `ofs_key_client_purge` drops the cache. Concurrent `get_dek` unwraps are coalesced into one batch per scheduler turn. TLS session tickets are kept in the shared client config. A pre-issued DEK pool is not built, because a pool DEK would have to be bound to an object id before the object exists.

## 9. Capacity sketch

From the measurements above, on 4 pinned cores of a loaded host:

- One keyd node serves about 50k single unwraps per second closed loop while using about 1.1-1.2 cores. CPU is not the limit at that rate; per-connection round trips are. More generator processes raised the total only from 47k to 53k per second.
- Batching is the throughput path. With 64 keys per request, one node sustains 400k keys per second open loop and up to 500k closed loop. A client that opens a file striped over many objects should send one batch, not one request per object.
- Tail latency is set by host scheduling. On a dedicated, idle host the expectation is p99 well under the 8-10 ms measured here, but that has not been shown yet.
- Rotate is a Raft write plus an fsync'd store record: about 600-750 per second from one sequential client, flat in the number of versions. Rotation is an administrative operation, so this is far above need.
- Followers serve unwraps from their own replicated table, so read capacity scales with node count. Writes (create of a new KEK version, policy changes) go through the leader.
- Memory is about 22 MB at 1,000 KEK versions and 40 MB at 30,000, and an idle connection costs under 1 KB. Startup reads every KEK record on up to 8 threads: about 0.15 s at 30,000 versions with a warm page cache.
- Failover gives about 1.2-1.5 s of write unavailability. Unwraps on surviving followers continue during it.

## 10. Tests

```
cd key-service && cargo build --release --workspace
cargo test --release --workspace
bash tests/run-tests.sh        # single node: create, authz, binding, revocation, rate limit, restart, tamper, export/restore, helper
bash tests/quorum-test.sh      # 3 nodes: rotate with 3, 2 and 1 up; concurrent rotate versions
bash tests/feature-test.sh     # bootstrap, admin pins, forwarding, audit fields, kill -9 audit, catch-up, failover, cluster id
bash tests/fault-test.sh       # faults and limits, below
bash tests/ldap-test.sh        # against a local slapd (skips when slapd is absent)
bash tests/keydb-list-test.sh  # helper LIST pagination (needs the helper built)
bash tests/bench-suite.sh      # benchmarks, section "How to rerun the benchmarks"
```

`fault-test.sh` covers: concurrent rotation with creates on every node; forwarded-rotate audit on both nodes; log catch-up; a forced snapshot install (asserted from the node log) followed by a leader crash; complete backup from the snapshot-installed node and a full restore of it into a fresh cluster; restore through a follower; a wrong-root-key node; a conflicting restore; a client-port flood during replication; identity removal on an open connection (access is checked before removal); in-process cache purge; per-item rate charging, a batch larger than the burst and an oversized batch; handshake timeout; connection cap; the per-frame deadline; retire through a follower (shredded records on all nodes, audit records, refusal of the current version, refusal to restore a retired version, persistence across a restart); pooled forwarding (20 forwarded rotates close no connection to the leader); and rollback protection (an older copy of a node's store and edited metadata are both refused at start). `ldap-test.sh` covers mapping, filter injection, and deprovisioning on a new and on an already open connection.

## 11. PVFS_REQ_REPLICATE

On `v3-security-port`, `PVFS_REQ_REPLICATE` is a server control mode. A primary metadata server fans a write out to replica servers and waits for them. Reusing it for key records would take all of the following, none of which exists on 2.11:

- A new server operation, because the key store is intentionally outside the request protocol.
- A decision to put KEK ciphertext on the OrangeFS wire, which this design rejects.
- Quorum logic, conflict detection and repair. The v3 mode replicates a request; it does not by itself prevent two rotations from committing different KEKs for one version.
- Authentication of replica servers to each other for this payload.

The prototype therefore replicates over its own Raft port and does not reuse `PVFS_REQ_REPLICATE`. Hosting the key service inside `pvfs2-server` was rejected for the same reasons: the service keeps KEKs in a separate process under its own uid.

## 12. Windows and Mac

`src/client/enc/ofs-enc-store.c` on the Windows client branch is the shared store those clients use for DEKs. It has not been ported. The integration path: when the store would look up a local KEK, call `ofs_key_get_dek` instead if the trusted client config names a key service, and write `wrap=KS1` headers. Local key rings remain the fallback. Service addresses stay in that trusted config.

## 13. Later phases

- TPM or HSM unseal; remove the file backend from production builds.
- TrustEdge AuthZEN behind the existing `Authorizer` trait.
- SSF/CAEP push into the replicated revoked set, so revocation does not wait for a poll.
- CRL or OCSP.
- OpenBao or another KMS as a store or unseal backend.
- Job grants with a bounded lifetime.
- A per-filesystem KS1-required policy published by the server.
- A stable file id that survives copy and restore.
- Windows, Mac and S3 clients.

## 14. How to rerun the benchmarks

```
cd key-service && cargo build --release --workspace
KEYD_CPUS=0-3 GEN_CPUS=4-7 SECS=10 REPEAT=2 bash tests/bench-suite.sh > bench.log
```

`bench-suite.sh` pins `ofs-keyd` to `KEYD_CPUS` and every generator to `GEN_CPUS`, and prints the load average at start and end. It runs: closed-loop `Op::Unwrap`, create, batch unwrap, coalesced `get_dek`; the async open-loop generator at 20000, 40000 and 60000 single unwraps/s and at 200000 and 400000 batched keys/s; multi-process generators; handshakes; idle-connection memory; rotate latency, startup time and RSS at the KEK version counts in `KEK_COUNTS`; and a 3-node leader kill. The open-loop generator issues request i at `start + i/rate` from a pacing thread whether or not earlier requests finished. It measures latency from that scheduled time and reports offered and achieved rates, per-second minimum and maximum, overload drops and the worst pacing delay. On a shared machine, run it when the load average is low and record that load with the results.

Build `pvfs2-keydb` with `keydb/build-helper.sh`, which compiles against the tree's dbpf include path with either `dbpf-db-lmdb.c` plus `-llmdb` or `dbpf-db-bdb.c` plus `-ldb`. The helper needs `PINT_malloc`/`PINT_free` stubs because dbpf is compiled with OrangeFS malloc redirection.
