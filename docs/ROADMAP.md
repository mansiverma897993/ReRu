# ReRu roadmap

ReRu implements Redis-compatible behavior incrementally. The current
`0.1.0-alpha.3` preview covers strings and cache commands, lists, hashes,
sets, sorted sets, bitmaps, HyperLogLog, geospatial queries, sparse arrays,
vector sets with exact search, streams with consumer groups, transactions
with `WATCH`, local Pub/Sub, TTLs, ten eviction policies, and partial `INFO`
and latency reporting.

Optional persistence is in place: ReRu snapshots, a single-file AOF with
manual background rewrite, and a subset of Redis RDB. ReRu-to-ReRu
replication and default-user authentication are tested. Two-node Cluster
routing and manual slot migration are available; gossip and failover remain
pending. RESP2 only.

See the [compatibility status](COMPATIBILITY.md) for the command inventory and
the known behavioral gaps.

Redis 8.10.2 is the pinned compatibility reference. Behavior is implemented
from upstream documentation; the project does not translate Redis source.

## Compatibility target

The [1.0 support scope and release checks](RELEASE_1_0.md) define the
standalone cache milestone. Broader Redis coverage remains on this roadmap.

- Use a pinned Redis release for each compatibility test suite so behavior does
  not change during implementation.
- Match RESP replies, errors, binary strings, expiry, and command edge cases.
- Compare observable behavior against a real Redis server and keep regression
  tests for every command before marking it complete.
- Track command-name presence, verified behavior and subsystem coverage. See
  the compatibility status for the current measured command inventory.
- Keep the server usable after every small, tested commit.

## Work remaining

1. Complete remaining list options and newer stream features: reference-aware
   trimming/deletion, IDMP, negative acknowledgements and CLAIM reads. FIFO
   waiter ordering is implemented.
2. Expand sorted sets, bitmaps, and geospatial indexing; extend hashes and
   sets with remaining command options. Existing scans, random
   access, moves and set algebra still need broader compatibility tests.
3. Expand transaction compatibility testing, Pub/Sub coverage, scripting, and
   the remaining keyspace commands.
4. Expand RDB to streams, legacy encodings and modern Redis types; add save
   scheduling and broader crash recovery. Add automatic AOF rewrite, configuration,
   multipart manifests, and interoperability.
5. Add Redis PSYNC replication, failover, clustering, multi-user ACLs, TLS, and
   configuration.
6. Bring maxmemory accounting and eviction internals closer to Redis, then add RESP3, performance and resource controls, operational tooling, and
   compatibility testing at scale.

## Current limits

- By default data is held only in memory. `--snapshot FILE` saves after each
  write using a ReRu-specific format; it is not Redis RDB. `--appendonly FILE`
  offers single-file RESP command batches with fsync per batch; it lacks Redis
  multipart AOF and automatic rewrite scheduling and cannot be combined with snapshots or replicas.
  Manual BGREWRITEAOF compacts the file, but cloning and final installation still
  block commands and need performance work.
- Explicit `--dir`/`--dbfilename` enables Redis RDB startup loading and manual
  SAVE/BGSAVE. The supported subset exchanges files with Redis 7.0.15, and hash
  field TTLs with 7.4 or newer; stream/legacy/new specialized encodings and
  automatic saves remain pending.
- Replicas receive a full snapshot at connection time and changed-key batches
  after that. A disconnect requires a full resync. Redis PSYNC, offsets, and
  backlog recovery are pending. Changed-key batches invalidate affected watches;
  a full resync invalidates all watches on the replica.
- Only RESP array requests and RESP2 replies are supported.
- Each client uses one operating-system thread, bounded by `--maxclients`
  (default 10000). The optional maxmemory ceiling uses estimated logical dataset size,
  not process memory. Bitmap values have a 64 MiB growth cap.
- Ten maxmemory policies are available. ReRu's memory accounting, LRU/LFU
  algorithms, INFO output, and most CONFIG parameters are not Redis exact.
- Blocking operations use FIFO waiter ordering. A blocked client with more
  than 1 MiB of unread pipelined input is disconnected.
- This project is not a production Redis replacement at this stage.

Upstream references: <https://github.com/redis/redis> and
<https://redis.io/docs/latest/commands/>. Redis 7.2 and earlier use BSD-3-Clause;
Redis 8 offers RSALv2, SSPLv1, or AGPLv3. Any direct source translation must
retain the license and attribution required by the selected release.
