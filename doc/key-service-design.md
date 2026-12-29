# OrangeFS key service (v1 prototype)

Status: hardening revision on branch `cursor/key-service-hardening-eaff`, targeting `2.11-staging`. This branch carries the prototype from `cursor/key-service-prototype-2963` at `64e9ea763` as one commit, without the helper binary, and then applies the review fixes. Built and planned work are marked separately.

## Measurements

VM: 4 vCPU Intel Xeon, 15 GiB RAM, KVM. Release build. Mutual TLS on loopback. Audit and authorization on. Client DEK cache TTL 0. Rate limit raised so it would not cap the run. Distinct objects unless noted.

Pinned run: `ofs-keyd` on cores 0-1, generator on cores 2-3. keyd CPU is utime+stime sampled during the run.

| Workload | Rate | p50 | p99 | keyd CPU |
| --- | --- | --- | --- | --- |
| Unwrap `Op::Unwrap`, 2000 distinct objects, concurrency 16, 5 s | 72721/s | 172 us | 778 us | 1.67 cores |
| Unwrap, same object, concurrency 16 | 49438/s | 312 us | 585 us | |
| Create, distinct objects, concurrency 16 | 50621/s | 300 us | 588 us | |
| Batch unwrap 64, concurrency 8, 10 s | 715079 keys/s | 643 us | 1514 us | |
| Pipeline depth 16, concurrency 4 | 57387/s | 1097 us | 1651 us | |
| Coalesced get_dek, concurrency 16, 5 s | 51883/s | 247 us | 1023 us | |
| Many keys, unwrap org/k1, concurrency 8 | 42251/s | 181 us | 336 us | |
| Eight identities, concurrency 8 | 51471/s | 144 us | 300 us | |
| Full handshakes, sequential | 2575/s | | | |
| Resumed handshakes, sequential | 2370/s, 198/200 resumed | | | |
| Concurrent handshakes, 4 clients | 4188/s | | | |
| Open loop 20000/s, concurrency 8, 10 s | 19996/s | 106 us | 896 us | |
| Open loop 40000/s, concurrency 8 | 39074/s | 2768 us | 46125 us | |
| Unwrap unpinned, 4 cores shared, concurrency 16 | 36008/s | 428 us | 836 us | 1.44 cores |
| Rotation under unwrap load | 10/10 rotates; unwrap 32173/s | 237 us | 478 us | |
| Restart failover gap | 62 ms to first successful unwrap | | | |

Idle connections: 200 held connections added 3072 KiB RSS, about 15.4 KiB per connection.

The acceptance bar for this round is single-unwrap p99 under 1 ms at 20000/s offered, and 200000 batched keys/s. Both were met: open-loop p99 was 896 us, and batch unwrap was 715079 keys/s.

Best single-generator unwrap on this VM was 72721/s with keyd on cores 0-1 and the generator on cores 2-3, using 1.67 keyd cores, about 23 us of keyd CPU per unwrap. Four generator processes on the same two generator cores totaled 53802/s, below the single-process result, so the generator cores were the limit in that multi-process run. keyd did not use both of its cores. The VM has 4 cores, so a 4-server-core measurement was not possible here.

Export reads `sm.keys`. Startup cross-checks those records against the store. A snapshot-installed node exported the same 38321 bytes as a healthy peer after the reviewer's 300-entry lag case.

These numbers are from this VM. They are not a production metadata-host claim. Strict-audit cost on a disk with a volatile write cache was not remeasured.

Raw suite output is stored with this document.

## What this revision changed

- KEK versions are assigned in the Raft state machine. Apply accepts a rotate only when `version == current + 1` and the version is absent. Concurrent rotates commit distinct versions. A regression run created 121 DEKs across concurrent rotates and unwrapped all of them.
- Raft has its own listener and a 1 MiB frame limit. Append batches are capped at 32 entries and use postcard. Snapshots are written as one blob with metadata, and catch-up after 1000 missed rotates succeeded. A forced snapshot (`snapshot_logs = 40`) also caught up.
- Apply-time seal failures return a deterministic error response. They do not halt the node.
- Rotate, policy, revocation and restore sent to a follower are forwarded to the leader. The CLI tries every configured server.
- Audit records include object id, request id and certificate fingerprint. A batch record lists the object ids. Rotate, policy, revocation and restore are audited. NotFound is audited. kill -9 after 20 acknowledged creates left 20 create records.
- Unwrap runs on the connection task. Policy is parsed once into a map. Audit waits on a oneshot.
- LDAP filters are escaped. Lookups use timeouts and `spawn_blocking`. Missing names are negatively cached. A deleted directory entry is dropped on refresh. A slapd test covers mapping, filter injection and deprovisioning.
- TLS handshake timeout is 5 s. A connection semaphore caps accepted sockets. The client times out the response body read.
- Client connections are persistent and multiplexed, with a window of 32 and per-server pools. Concurrent `get_dek` unwraps are coalesced. TLS session tickets are stored in the shared client config. A sequential probe resumed 198 of 200 handshakes.
- Outbound Raft pins the peer server certificate and uses the configured server name. There is no localhost fallback. Admin rights require an admin pin. Peer connections are reused. Raft RPCs carry the cluster id. Bootstrap is the one-time `--bootstrap` flag.
- Restore is validated, then applied through the Raft log.
- Rate limits charge one token per batch item. A denied or revoked unwrap purges the client DEK cache.
- Wrap subkey derivation uses a 14-byte salt prefix, a counter and domain tag `0x57`. The wrap stays 76 bytes.
- Published KEK tables and unsealed plaintext buffers are zeroized.
- Helper LIST returns at most 64 records and accepts a cursor. The helper checks the peer uid before starting a thread and caps connections at `MAX_CONNS`.
- The unused prepare/commit replica path was removed.

## 1. Goals

Today the OFSENC1 key-encryption key is copied by hand into a local key-ring file on every client. The prototype replaces that copy with a transit-style key service:

- KEKs never leave the service.
- Clients ask the service to create a DEK or to unwrap a wrapped DEK.
- Each wrapped DEK is bound to filesystem id, object id, key id, KEK version, chunk size and algorithm.
- Existing local-KEK files and `wrap=A256GCM` headers keep working.
- Performance and scaling matter, and key durability comes first.

## 2. Threat model

| Threat | Prototype response |
| --- | --- |
| Network attacker | Clients and replicas use TLS 1.3 with mutual certificates. Raft uses a separate port and pinned replica certificates. |
| Stolen client certificate | Authorization is per key id by reader and writer groups. Revocation is checked on every request. |
| Tampered wrapped DEK or wrong object | AES-256-GCM AAD binds fs id, object id, key id, version, chunk size and algorithm. |
| Tampered stored KEK record | Records are sealed with the root key. A bad record refuses startup. |
| Rollback of a disk | A quorum rollback can resurrect state. That remains open. |

The file unseal backend is **DEV-ONLY**.

## 3. Architecture

```
pvfs2-enc / C ABI
    |  TLS, client certificate, client port
    v
ofs-keyd
    |  Raft port, pinned replica certificates
    |  Unix socket, SO_PEERCRED == key-service uid
    v
pvfs2-keydb
```

Built: `ofs-keyd`, `ofs-key-client`, `ofs-key-bench`, `ofs-key-cli`, `pvfs2-keydb`, standalone directory store, `wrap=KS1`, LDAP lookup, Raft replication.

Not built: AuthZEN, SSF/CAEP, TPM/HSM unseal, OpenBao, job grants, Windows/Mac/S3 clients, CRL/OCSP.

### Identity

The client certificate must chain to the configured CA. The subject CN is resolved by LDAP when `[ldap]` is set, otherwise by the identity map. LDAP is off unless configured. Admin operations require a certificate pin in `admin_pins`. A matching CN is not enough.

## 4. API

```
u32 body_len | u8 version=1 | u8 op_or_status | u32 request_id | payload
```

| Op | Who | Result |
| --- | --- | --- |
| CreateDek / Unwrap / BatchCreate / BatchUnwrap / Rewrap | reader or writer by policy | DEK or wrapped DEK |
| Rotate / Export / Restore / SetPolicy / SetRevoked | admin pin | control plane, forwarded to the leader |
| RaftRpc | replica pin, Raft port only | append, vote, snapshot, forward |

C ABI: `ofs_key_get_dek`. A KS1 wrap is 76 bytes.

## 5. Record and header formats

Service wrap (76 bytes): `salt[16] || nonce[12] || ciphertext[32] || tag[16]`.

Subkey: `AES_K(salt[0..14] || counter || 0x57)` for counters 0 and 1.

AAD: length-prefixed `"OFS-KEY-WRAP-v1"`, fs id, object id, key id, version, chunk size, algorithm. Plaintext size is not in the wrap AAD. It is bound by the chunk AEAD.

KS1 header:

```
OFSENC1;alg=A256GCM;cs=<cs>;ps=<size>;kek=<id>;wrap=KS1;kv=<version>;wd=<b64 of 76-byte wrap>
```

## 6. Storage

`pvfs2-keydb` serves GET, PUTONCE, LIST, PUT and DELETE on a Unix socket. LIST returns at most 64 records. The client repeats LIST with the last key as the cursor. Values occupy fixed slots. The database path must sit outside the trove directories.

## 7. Durability

1. An operator starts one node with `--bootstrap`. A second bootstrap is refused.
2. Rotate seals a KEK for `current+1` and proposes it with `expected_current`.
3. Apply assigns the version only if the expectation still holds and the version is absent.
4. The version is published after the state machine is saved.
5. Unwrap uses the in-memory table. Replicas learn new versions from the Raft log or a snapshot.

Restore unseals every record, then proposes the sealed records. Apply writes them with write-if-absent and refuses a conflicting blob.

## 8. Hot path

Unwrap does no storage I/O. KEKs live in an `ArcSwap` table. Policy is a parsed map. Audit is group-committed. Default mode writes and flushes before the response. The client pools connections per server and pipelines requests.

## 9. Capacity sketch

Use 36000 unwraps/s as the shared-core figure from the unpinned 4-core run, and 48000/s as the pinned 2-core server figure. 100000 clients opening one encrypted file per second need about 3 replicas of this VM's class if every open misses the client cache. With a 30 s client cache, repeat reads of the same object do not reach the service. A create storm of 100000 ranks is about 39 s of create work at the measured 2575 full handshakes/s if every rank starts cold, or about 2 s if connections are already up and creates run at the measured 50600/s. These are arithmetic projections from the table above.

## 10. Tests

```
cd key-service && cargo build --release
bash tests/run-tests.sh
bash tests/quorum-test.sh
bash tests/feature-test.sh
bash tests/ldap-test.sh
bash tests/keydb-list-test.sh
bash tests/bench-suite.sh
```

`run-tests.sh` covers create, authorization, binding, revocation, rate limit, restart, tamper, export/restore and the trove helper. `quorum-test.sh` covers three-node rotate, replica unwrap, loss of quorum, and concurrent rotate versions. `feature-test.sh` covers bootstrap, admin pins, leader forwarding, concurrent rotate durability, audit fields, kill -9 audit, rate limit, cache denial, 1000-entry catch-up, snapshot catch-up, client failover, restore through Raft, cluster-id mismatch and pipelining. `ldap-test.sh` runs against slapd. `keydb-list-test.sh` lists 150 helper records in pages of 64.

## 11. Later phases

- TPM or HSM unseal.
- SSF/CAEP push into the Raft-replicated revoked set.
- CRL or OCSP.
- Per-filesystem KS1-required policy published by the server.
- A stable file id that survives copy and restore.
- Windows, Mac and S3 clients.
