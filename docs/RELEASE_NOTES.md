# ReRu 0.1.0-alpha.3

1 January 2027 · Prerelease by Mansi Verma

ReRu is a Redis-compatible server written in Rust for development and
compatibility testing. This preview expands command support and improves
persistence recovery and operations.

See the [1.0 support scope and release checks](RELEASE_1_0.md) for the
planned standalone cache profile and the evidence required before publication.

## Highlights

- **Persistence.** AOF recovery tracks the last safe write boundary and blocks
  writes when a failed append needs repair. Redis RDB and `DUMP`/`RESTORE`
  preserve hash-field TTLs.
- **Replication and Cluster.** Promote or retarget a ReRu replica at runtime
  with `REPLICAOF`. The configured two-node Cluster supports manual slot
  migration and includes `CLUSTER INFO`, `NODES`, and slot-key inspection.
- **Data structures and queries.** Added sparse arrays, exact vector search
  with member attributes, and `SORT`/`SORT_RO` with `BY` and `GET` patterns.
- **Operations.** Added `INFO server`, command latency histograms, client
  management commands, and bounded keyspace `SCAN`.

ReRu documents 288 commands and subcommands. Of these, **280 match the 459
entries in the Redis 8.10.2 metadata inventory (61.0% command-name coverage)**,
up from 49.7% in alpha.2. Supported options and behavior are listed in the
[compatibility inventory](https://github.com/mansiverma897993/ReRu/blob/v0.1.0-alpha.3/docs/COMPATIBILITY.md).

## Install and verify

Download the archive and its SHA-256 checksum for Linux x86_64, macOS
arm64/x86_64, or Windows x86_64 from the release page. You can also build the tag
with Rust 1.88 or later.

```sh
git clone --branch v0.1.0-alpha.3 --depth 1 https://github.com/mansiverma897993/ReRu.git
cd ReRu
cargo build --locked --release
./target/release/reru --version
./target/release/reru --port 6379
```

On Windows, use `target\release\reru.exe`. The server binds to loopback by
default. Connect with `redis-cli` and try `PING`, `SET greeting hello`, and
`GET greeting`.

## Upgrading and known limits

- Back up persistence files before upgrading. Keep the original backups for
  rollback because newly persisted types or options may require alpha.3.
- Upgrade primaries and replicas together. Alpha.3 replication uses
  `RERUREP2` and requires matching ReRu builds.
- Use disposable data in a trusted development environment. See the open
  [snapshot filename issue](https://github.com/mansiverma897993/ReRu/issues/309)
  and [blocking queue issue](https://github.com/mansiverma897993/ReRu/issues/313).
- The preview supports RESP2, default-user authentication, manual Cluster
  migration, and a documented subset of Redis persistence. RESP3, TLS,
  multi-user ACLs, Lua, Redis `PSYNC`, and automatic Cluster failover remain
  outside this release's scope.

[Full changelog](https://github.com/mansiverma897993/ReRu/blob/v0.1.0-alpha.3/CHANGELOG.md)
· [Compare with alpha.2](https://github.com/mansiverma897993/ReRu/compare/v0.1.0-alpha.2...v0.1.0-alpha.3)
