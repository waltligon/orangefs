# OrangeFS key service (v1 prototype)

Status: revised prototype on branch `cursor/key-service-prototype-2963`, targeting `2.11-staging`. An independent review of `024d6eb` found the quorum and audit paths incorrect. This revision replaces those paths. Built and planned work are marked separately.

## Measurements after the performance pass

VM: 4 cores, shared by keyd and the load generator. Runs of 10 s unless noted. Default audit mode waits for the record to be written to the OS before the response. Rate limits in the test config were raised to 100000/s so they would not cap the benchmark. keyd CPU from `ps` after the run was about 2.1 cores; that figure is an average since process start, not a pinned sample.

| Workload | Rate | p99 |
| --- | --- | --- |
| Unwrap, concurrency 8, default audit | 43390/s | 404 us |
| Pipeline depth 16, concurrency 4 | 34340/s | 3225 us |
| Batch unwrap 32, concurrency 4 | 627102/s | 348 us |
| Unwrap, concurrency 8, strict audit | 39290/s | 459 us |
| Batch unwrap 32, strict audit | 654961/s | 330 us |

Wrap construction microbenchmark on this VM: direct AES-GCM 2.64M/s, HKDF plus AES-GCM 1.03M/s, XChaCha20-Poly1305 0.44M/s. The service uses AES derivation of a per-wrap subkey because it was the faster of the two extended constructions measured. The earlier batch drop came from waiting for one audit flush per item inside a batch. A batch now writes one audit record.

## Review fixes in this revision

Verified and changed:

- Rotation no longer installs a KEK before a quorum commit. Control-plane changes go through openraft 0.9.21. A version is published to the in-memory table only when Raft applies a committed entry. Peer RPCs time out after 2 seconds and do not run on the unwrap path.
- A three-node test rotated with all nodes up, unwrapped on a second replica, rotated with one node down, and failed the rotate when two nodes were down. Concurrent rotates produced one success and one failure.
- Audit default mode writes and flushes to the OS before the response. A create and unwrap were present in the audit file immediately after the calls returned. Strict mode, which waits for `fdatasync`, is configurable with `audit_strict = true` and was not separately benchmarked.
- Replica Raft RPCs require a pinned certificate fingerprint. A CN prefix is not enough.
- Accept errors no longer stop the process. Connections have a 30 s idle timeout and a 1 hour lifetime. The frame limit is 64 KiB.
- Wrap format is now salt plus nonce, with a per-wrap HKDF subkey, length-prefixed AAD, and chunk size plus plaintext size in the AAD. This breaks the previous prototype wrap format.
- DirStore uses a unique temporary name and checks directory fsync errors.
- The dbpf helper gained overwrite and delete for the Raft log. It is still a helper, not a database inside pvfs2-server.

Still not done in this revision: LDAP lookup, client pipelining and coalescing, TLS resumption measurement, paginated LIST in the helper, KS1-required client policy, C ABI size binding (the C path currently binds cs=0 and ps=0), kill-the-proposer fault injection, slapd test, and the expanded benchmark matrix.

## 1. Goals

Today the OFSENC1 key-encryption key is copied by hand into a local key-ring file on every client. The prototype replaces that copy with a transit-style key service:

- KEKs never leave the service.
- Clients ask the service to create a DEK (plaintext DEK plus a wrapped DEK) or to unwrap a wrapped DEK.
- Each wrapped DEK is bound to filesystem id, object id, key id and KEK version.
- Existing local-KEK files and `wrap=A256GCM` headers keep working.
- Performance and scaling are the primary engineering constraints. Security properties are not relaxed to meet them.

## 2. Threat model

| Threat | Prototype response |
| --- | --- |
| Network attacker | Clients and replicas use TLS 1.3 with mutual certificates. The service listens on its own TCP port, not the OrangeFS port. |
| Stolen client certificate | Authorization is per key id by reader and writer groups. Revocation is checked on every request after a bounded poll. |
| Tampered wrapped DEK, wrong object, wrong filesystem, wrong version | AES-256-GCM AAD binds fs id, object id, key id and version. Unwrap fails closed. |
| Tampered stored KEK record | Records are sealed with the root key and the same binding. A bad record refuses startup. |
| Caller of a normal OrangeFS request, xattr, setparam or admin tool | The key database is not a collection and is not reachable through those paths. |
| Slow client on the private store socket | `pvfs2-keydb` is a separate process with a per-connection thread and a 5 s poll timeout. It cannot stall `pvfs2-server`. |
| Full compromise of a metadata host | The key service is intended to run beside the metadata servers. A full compromise of that host exposes the root key file, the in-memory KEKs and the sealed store on that host. The prototype does not claim otherwise. An HSM or TPM unseal backend is planned, not built. |
| Rollback of a disk | See section 7. A quorum rollback can resurrect state. That remains open. |

The file unseal backend is **DEV-ONLY**. It refuses a root-key file that is group- or world-readable.

## 3. Architecture

```
pvfs2-enc / C ABI
    |  TLS, client certificate, own port
    v
ofs-keyd  (Rust, separate user)
    |  Unix socket, SO_PEERCRED == key-service uid
    v
pvfs2-keydb  (C, dbpf-db, LMDB or BDB)
```

Built:

- `ofs-keyd`, `ofs-key-client` (Rust library and C ABI), `ofs-key-bench`, `ofs-key-cli`.
- `pvfs2-keydb`, compiled against the existing `dbpf-db` layer. Both LMDB and BDB binaries were built and exercised.
- Standalone directory store for a deployment hosted by another organization.
- `pvfs2-enc --key-service` and `wrap=KS1` headers.
- Group authorization behind an `Authorizer` trait. An AuthZEN implementation exists only as a deny-all stub.

Not built: LDAP lookup inside the key service, AuthZEN, SSF/CAEP, TPM/HSM unseal, OpenBao, job grants, Windows/Mac/S3 clients.

### Identity

PKI mode on the OrangeFS server maps a certificate to uid and groups through LDAP (`PINT_ldap_map_credential`, subject CN or DN, cached in certcache). The key service uses the same idea: the TLS client certificate must chain to the configured CA, and the subject CN is looked up in an identity map of `cn uid gid,gid`. That map is the prototype stand-in for the LDAP directory the server already queries. Production should query that same LDAP. The map is not a second identity system.

Reader groups may unwrap. Writer groups may create, unwrap and rewrap. Admin CNs may rotate, export and restore. Replica certificates use CN `replica-N` and may call only the replica operations.

Revocation file entries are a CN or a certificate SHA-256 fingerprint. The service reloads the file at most every `revocation_poll_ms` (default 1000, tests used 200). Worst-case revocation delay is that poll interval, because unwrap does not consult disk. The client DEK cache TTL is additional delay on the client; tests set the TTL to 0. SIGHUP reloads the map and the revocation file.

### What pki mapping implies

Key mode trusts the uid in the client-signed credential. The key service does not accept key-mode identities. Only certificate mode is implemented.

## 4. API

Binary frames, little endian:

```
u32 body_len | u8 version=1 | u8 op_or_status | u32 request_id | payload
```

| Op | Who | Result |
| --- | --- | --- |
| CreateDek | writer | version, 32-byte DEK, 60-byte wrapped DEK |
| Unwrap | reader or writer | 32-byte DEK |
| BatchCreate / BatchUnwrap | same | up to 256 items |
| Rewrap | writer | new version and wrapped DEK; the DEK is not returned |
| Rotate | admin | new version, after quorum commit |
| Export / Restore | admin | sealed backup blob |
| ReplicaPrepare / Commit / Fetch / Repair | replica CN | quorum protocol |

C ABI, one DEK interface:

```c
int ofs_key_get_dek(..., wrapped_in_len == 0 to create, otherwise unwrap);
```

Service addresses come from the trusted client TOML file. They are never read from object metadata.

## 5. Record and header formats

Service wrap (60 bytes): `nonce[12] || AES-256-GCM(DEK) || tag[16]`.

AAD: `"OFS-KEY-WRAP-v1" || fs_id_le32 || oid[16] || kek_id || version_le32`.

Stored record key: `kind || fs_id_le32 || u8 kek_id_len || kek_id || version_le32`.

Stored record value: sealed with the root key. Seal AAD: `"OFS-KEY-SEAL-v1" || kind || fs_id || key_id || version`.

OFSENC1 header, new wrapping type. Local headers are unchanged:

```
OFSENC1;alg=A256GCM;cs=<cs>;ps=<size>;kek=<id>;wrap=A256GCM;wn=<b64>;wd=<b64>
OFSENC1;alg=A256GCM;cs=<cs>;ps=<size>;kek=<id>;wrap=KS1;kv=<version>;wd=<b64 of 60-byte wrap>
```

The decoder still requires the canonical encoding. A KS1 object cannot be opened with a local KEK file, and a local object cannot be opened through the key service.

## 6. Storage and the private socket

`pvfs2-keydb` opens one database with `dbpf_db_open` and serves GET, PUTONCE and LIST. PUTONCE is write-if-absent and is followed by `dbpf_db_sync`, because the LMDB dbpf backend opens with `MDB_MAPASYNC`.

The database path must be outside the trove metadata and data directories. `pvfs2-server --rmfs` unlinks `collections.db` and `storage_attributes.db` and then `rmdir`s those directories. A key database placed inside them is not deleted by name; `rmdir` fails if the directory is not empty, so the wipe does not silently destroy the key store. The recommended layout keeps the key store elsewhere so wipe can still finish.

The feature is off unless an operator starts `pvfs2-keydb` and points `ofs-keyd` at its socket. Existing filesystems start unchanged. No server request path was modified.

Peer check: `SO_PEERCRED` uid must equal `--allow-uid`.

LMDB `dbpf_db_get` copies the caller-supplied length. The helper therefore stores fixed-size slots so a short record cannot cause an over-read.

## 7. Durability and failure behavior

A new KEK version is generated, sealed, prepared and committed.

1. The proposer picks `version = current + 1` and a random proposal id.
2. Each replica accepts a prepare only if that version is uncommitted and no other proposal is prepared.
3. Commit does `put_if_absent` of the sealed record. A different blob for the same version is a conflict.
4. The proposer returns success only after `quorum` commits. With three replicas the prototype uses quorum 2.
5. Unwrap uses the in-memory table loaded from committed records. A version that has not been committed is not used to issue DEKs.

Measured on this VM: rotate succeeds with three replicas and with one replica down; it fails with two replicas down. Two concurrent rotations of the same new key: one committed version 1, the other failed closed with status Unavailable. They did not both commit different KEKs.

Replicas do not open each other's Unix sockets. The socket is local and uid-restricted. Replicas talk to each other over the key-service TLS port with replica certificates. That is how one replica reaches another host's store without exposing the private socket.

Guarantees of this prototype:

- A successful rotate means a quorum stored the same sealed KEK for that version.
- An older version still unwraps.
- Restart reloads sealed records and refuses a record that does not unseal.
- Export writes a root-sealed blob of the sealed records. Restore verifies every record and uses write-if-absent.

Still open:

- A replica that was down during commit does not automatically fetch the missing version. Repair is reload from its own store, or restore from export. Automatic read-repair is not built.
- Policy and grants are a local file, not quorum records. Rolling a policy file back can restore a removed grant. Grant and deletion rollback across replicas is not solved.
- There is no deletion of a KEK version in v1. Old versions remain so existing objects still unwrap.
- Prepare state is in memory. A crash between prepare and commit drops the prepare; a retry uses a new proposal. A committed record is durable.
- Two replicas that both miss quorum leave the proposer returning failure. A later rotate may choose the next version. Operators must not issue DEKs after a failed rotate; the prototype returns an error and does not advance the in-memory current version unless local commit ran. If local commit succeeded and the quorum reply was lost, the proposer returns failure even though its own store has the version. That split is open and should be treated as an incident, not retried blindly.

## 8. Hot path

Unwrap does:

- no storage I/O
- no directory lookup
- no fsync
- no global lock

KEKs live in an `ArcSwap` table. Authorization reads an in-memory policy. Rate limits are sharded mutexes, one shard per identity hash. Audit is enqueued to a bounded channel. If the queue is full the request fails closed with status 9. The writer batches records and does not fsync on the request path. Audit lines contain time, identity, operation, filesystem, key id and result. They do not contain DEKs, KEKs or wrapped blobs.

The client keeps a connection pool, fails over to the next configured server, and caches DEKs by filesystem, object, key id and version with a TTL and a size bound. `ofs_key_client_purge` drops the cache. Batch unwrap is implemented. Per-client coalescing of concurrent single unwraps into one batch is not implemented; callers that want batching use BatchUnwrap. A pre-issued DEK pool is not implemented. The tradeoff: a pool DEK must be bound to an object id before the object exists, which means reserving handles. An unbound pool would break object binding, so the prototype does not pre-issue unbound DEKs.

## 9. Measured results

VM: 4 vCPU Intel Xeon, x86_64, 16 GiB RAM reported, Ubuntu 24.04, KVM. Server and load generator shared the machine. One pinned run placed `ofs-keyd` on cores 0-1 and the load generator on cores 2-3. The headline numbers below are unpinned on all 4 cores, release build, audit and authorization on, client DEK cache TTL 0, loopback TLS, established connections. Raw lines are in the benchmark log copied with this document.

| Workload | Rate | p50 | p99 | p99.9 |
| --- | --- | --- | --- | --- |
The numbers below are from the first prototype and are superseded for the audit path. After audit writes before the response, a 10 s run on this 4-core VM measured single unwrap concurrency 1 at 16219/s, p99 88 us, and batch-32 concurrency 4 at 142573 DEK/s, p99 1501 us. The 20000/s unwrap target is no longer met once each response waits for the audit write. The earlier table is retained as the pre-durability measurement.

| Single unwrap, concurrency 1 | 23232/s | 44 us | 70 us | 109 us |
| Single unwrap, concurrency 8 | 77504/s | 99 us | 238 us | 2573 us |
| Batch unwrap, concurrency 4, batch 32 | 554336 DEK/s | 207 us | 588 us | 917 us |
| Batch unwrap, concurrency 4, batch 64 | 676179 DEK/s | 341 us | 893 us | 1204 us |
| Batch unwrap, concurrency 8, batch 64 | 821990 DEK/s | 584 us | 1495 us | 2105 us |
| Handshake plus one create, sequential client | 997/s | | | |
| pvfs2-enc put of a 12-byte file, local KEK | 51.0 ms average, n=15 | | | |
| pvfs2-enc put of a 12-byte file, key service | 50.4 ms average, n=15 | | | |

Pinned run, before the audit-writer change, server on 2 cores and generator on 2 cores: single unwrap concurrency 1 was 18636/s, p99 98 us. That run is the shared-machine lower bound. After audit batching, the unpinned concurrency-1 result is above 20000/s and p99 is under 1 ms.

Starting targets were p99 under 1 ms, about 20000 unwraps/s and about 200000 batched DEKs/s. Those targets were met on this VM for the unpinned runs. They are not a claim about a production metadata host.

The first batch-64 run failed closed with audit status 9 because the audit writer issued one write per record and the queue filled. Batching the writer removed that failure. Further unwrap gains on this VM are limited by TLS and by sharing 4 cores with the load generator, not by storage.

`ofs-keyd` RSS after the benchmark was about 17 MiB. Memory per idle connection was not isolated.

8-core and 3-replica throughput scaling was not fully measured. The VM has 4 cores. Replica unwrap is local, so client-side balancing can use more than one replica, but that matrix was not run.

### Capacity sketch for 100000 clients

Use the measured 23000 unwraps/s per replica on this small VM as a conservative per-replica figure, not as a data-center number. 100000 clients opening one encrypted file per second would need about 5 such replicas if every open missed the client cache. With a 30 s client DEK cache, repeat reads of the same object do not reach the service. A create storm of 100000 ranks is about 100 seconds of create work at 1000 handshakes/s per replica if every rank does a fresh handshake, or a few seconds if connections are already up and creates are batched. These are arithmetic projections from the table above. They are not a measured 100000-client run.

## 10. Tests run

`key-service/tests/run-tests.sh` and `key-service/tests/quorum-test.sh` generate certificates at runtime. Covered: create, reader unwrap, reader cannot create, unauthorized unwrap, wrong object, wrong filesystem, tampered wrap, old version after rotate, rewrap, revocation, rate limit, restart persistence, tampered store record, export/restore, audit contents, trove LMDB backend, BDB keydb put/get, quorum with one and two replicas down, concurrent rotation. `crypto-enc-test` still passes, so local-KEK headers remain compatible. KS1 header encode/decode round trip passed. Protocol parser unit tests and a 20000-iteration mutation loop passed. `pvfs2-keydb` ran under AddressSanitizer for put, get and a truncated request. The C ABI create/unwrap/close path under valgrind reported 0 bytes definitely lost. Valgrind also reported uninitialized reads inside ring/rustls; those stacks are in the TLS library, not in the C ABI wrapper.

## 11. PVFS_REQ_REPLICATE

On `v3-security-port`, `PVFS_REQ_REPLICATE` is a server control mode. A primary metadata server fans a write out to replica servers and waits for them. Reusing it for key records would take all of the following, none of which exists on 2.11:

- A new server operation, because the key store is intentionally outside the request protocol.
- A decision to put KEK ciphertext on the OrangeFS wire, which this design rejects.
- Quorum logic, conflict detection and repair. The v3 mode replicates a request; it does not by itself prevent two rotations from committing different KEKs for one version.
- Authentication of replica servers to each other for this new payload.

The prototype therefore replicates over the key service's own TLS port and does not reuse `PVFS_REQ_REPLICATE`.

## 12. Windows and Mac

`src/client/enc/ofs-enc-store.c` on `cursor/windows-winfsp-security-985b` is the shared store those clients use for DEKs. It was not ported. The integration is: when the store would look up a local KEK, call `ofs_key_get_dek` instead if the trusted client config names a key service, and write `wrap=KS1` headers. Local key rings remain the fallback. Service addresses stay in that trusted config.

## 13. Later phases

- Query the same LDAP the server uses, instead of the identity map file.
- TrustEdge AuthZEN behind the existing trait.
- SSF/CAEP push so revocation does not wait for the poll interval.
- TPM or HSM unseal; remove the file backend from production builds.
- OpenBao or another KMS as a store/unseal backend.
- Job grants with a bounded lifetime.
- Automatic replica repair and quorum-backed policy records.
- Windows, Mac and S3 clients.
- v3 replication only if it gains quorum and conflict rules; do not relay key operations through the OrangeFS port.

## 14. How to rerun

```
cd key-service && cargo build --release
bash key-service/tests/run-tests.sh
bash key-service/tests/quorum-test.sh
```

Build `pvfs2-keydb` with the tree's dbpf include path and either `dbpf-db-lmdb.c` plus `-llmdb` or `dbpf-db-bdb.c` plus `-ldb`. The helper needs `PINT_malloc`/`PINT_free` stubs because dbpf is compiled with OrangeFS malloc redirection.
