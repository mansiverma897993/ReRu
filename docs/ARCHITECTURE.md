# Architecture

This document explains how ReRu is put together, so a new contributor can find
the right file before changing behavior. The startup flags of the binary are
documented in [CLI.md](CLI.md).

## Process model

ReRu is a single binary with a deliberately small runtime:

- **One thread per client connection.** `main` accepts a TCP stream, acquires a
  client-limit permit, and spawns a thread named `client`.
- **One shared store.** All connections hold the same
  `Store = Arc<SharedStore>`. State lives behind `Mutex` guards inside it.
- **One command gate.** `SharedStore::command_gate` is a `Mutex<()>` that
  serializes command execution. Redis executes commands one at a time; ReRu
  reproduces that property without an event loop.
- **No async runtime.** Blocking commands park on a `Condvar`
  (`SharedStore::changed`) instead of an async reactor. While waiting, a bounded
  socket read checks for disconnects without adding monitor threads. The probe
  keeps up to 1 MiB for the command reader. One more byte during the wait
  cancels it and closes the connection without running the buffered commands.
- **One registry of live sockets.** `CLIENT KILL` marks matching connections
  for cancellation and shuts down their sockets. Blocked commands check the
  mark after acquiring the command gate. A matching caller shuts down through
  normal connection cleanup after sending its reply. Windows uses a short read
  timeout to check cancellation even if socket shutdown leaves a read pending.
  `CLIENT LIST` copies handles out of the registry before taking metadata
  snapshots and formatting the reply. The socket write holds no registry lock.

The tradeoff is intentional: the code stays readable at the cost of one OS
thread per connection. See [Project status](../README.md#project-status).

## Data model

`src/main.rs` owns the core types:

```rust
enum Value {
    String(Vec<u8>),
    List(VecDeque<Vec<u8>>),
    Stream(streams::Stream),
    Hash(collections::HashValue),
    Set(HashSet<Vec<u8>>),
    SortedSet(sorted_sets::SortedSet),
    VectorSet(vector_sets::VectorSet),
    Array(arrays::SparseArray),
    JsonDocument(json_documents::Document),
}
```

Lists use `VecDeque`, so `LPUSH` and `LPOP` are O(1) at both ends instead of
copying the whole list.

```rust
struct Entry {
    value: Value,
    expires_at: Option<Instant>,
}
```

Keys are binary-safe `Vec<u8>`. Expiry uses monotonic `Instant`, not wall-clock
time, so clock changes do not extend or shorten a TTL.

`Dataset` wraps the hash map with an ordered SCAN index. Key membership changes
update both under the dataset mutex. Each key has a stable nonzero `u64` token
for its lifetime. A cursor resumes after that token, even if its key was
deleted. Tokens are spread across the cursor range so new keys do not all extend
the end of an active scan. Hash map growth or shrinkage leaves tokens intact.
Each page seeks into the ordered index and examines bounded candidates, with
no per-connection scan state. The index uses O(number of keys) extra metadata
and keeps one shared copy of each key name. Snapshot loads build the index, and
replica replacement preserves tokens for keys present in both datasets.

`SharedStore` also holds the persistence paths, the replica senders, watch
registrations, eviction state, expiry index, client limits, AOF rewrite state,
authentication settings, and the pub/sub hub.

## Module map

| Module | Responsibility |
| --- | --- |
| `main.rs` | Core types, command dispatch, blocking helpers, client loop, startup |
| `command_table.rs` | Metadata for `COMMAND`, `COMMAND COUNT`, and `COMMAND INFO` |
| `cluster.rs` | Two-node slot ownership, migration states, routing, transfer, and topology replies |
| `lib.rs` | Library root; exports `protocol` for out-of-tree tooling such as `fuzz/` |
| `protocol.rs` | RESP2 reader and reply writers; size and argument limits |
| `connection.rs` | `HELLO`, `SELECT`, `CLIENT`, `RESET`, per-socket metadata |
| `command_stats.rs` | Lock-free per-command counters and latency histograms for `INFO commandstats`, `INFO latencystats`, and `LATENCY HISTOGRAM`, plus error reply counts for `INFO errorstats` |
| `lazy_free.rs` | Background thread and bounded queue that free values removed by `UNLINK` and `ASYNC` flushes |
| `latency.rs` | Command latency threshold, per-second spike samples, and `LATENCY` inspection/reset commands |
| `cache.rs` | String and cache commands, conditional writes, expiry on access |
| `list_ops.rs` | List commands and blocking pops/moves |
| `collections.rs` | Hash and set commands |
| `sorted_sets.rs` | Sorted sets, ranges, and blocking pops |
| `sorted_sets/algebra.rs` | `ZUNION`, `ZINTER`, `ZDIFF` and store variants |
| `sort.rs` | `SORT` and `SORT_RO`, which sort a copy without the command gate |
| `vector_sets.rs` | Q8/FP32 vector storage, member attributes and exact `VSIM ... TRUTH` search |
| `arrays.rs` | Sparse indexed byte strings, cursor/ring insertion, ranges, predicates and aggregates |
| `json_documents.rs` | Bounded root JSON parsing, compact documents, and root command replies |
| `bitmaps.rs` | Bit operations and `BITFIELD` |
| `streams.rs` | Stream storage, IDs, ranges, trimming, entry replies |
| `stream_groups.rs` | Consumer groups, pending entries, claiming, `XINFO` |
| `geo.rs` | Geohash encoding, distance, radius and box search |
| `hyperloglog.rs` | HYLL interchange and approximate counting |
| `keyspace.rs` | `DEL`, `EXISTS`, `SCAN`, `RENAME`, `COPY`, expiry inspection |
| `dataset.rs` | Dataset membership and ordered SCAN index |
| `expiry.rs` | Deadline index and the background expiry thread |
| `eviction.rs` | Logical memory estimate and the ten eviction policies |
| `clients.rs` | Connection limit permits, counters and blocked-client disconnect probe |
| `waiters.rs` | Per-key FIFO registration and cleanup for blocked commands under the command gate |
| `pubsub.rs` | Channel and pattern subscriptions, delivery hub |
| `persistence.rs` | ReRu snapshot format (save, load, frames) |
| `aof.rs` | Append-only file: replay, append, background rewrite |
| `rdb.rs` | Redis RDB subset: load, `SAVE`, `BGSAVE`, `DUMP`, `RESTORE` |
| `replication.rs` | Replica frame encoding, the runtime role, `REPLICAOF` and the follower |
| `auth.rs` | Default-user password settings and password-file parsing |

Each module owns its command handlers as `pub fn` functions that take the
parsed command and the store, and return raw RESP bytes.

## Command path

1. `handle_client` reads one command with `protocol::read_command`.
2. Session-scoped commands (`HELLO`, `CLIENT`, `RESET`, `AUTH`) are handled by
   `connection::Session` before the dataset is touched.
3. `MULTI` queues commands, validates arity, and replays the queue on `EXEC`
   while holding the command gate.
4. Blocking commands (`BLPOP`, `XREAD`, `BZPOPMIN`, …) take a separate path that
   waits on the condition variable with a deadline.
5. Everything else goes through `execute_command`, a dispatch over the command
   name that delegates to the owning module. `SORT` and `SORT_RO` outside a
   transaction sort a copy of the elements first, in `sort::prepare`, before
   they take the command gate to finish. They hold it from the start for a
   `STORE` with patterns that read other keys, and for a `GET` that has to wait
   for the sort because of `LIMIT`.
6. After a mutating command, `record_write` updates watch registrations,
   `is_mutating` decides whether persistence runs, and `save_and_publish`
   writes the snapshot/AOF and forwards the change to replicas.
7. Values removed by `UNLINK` or an `ASYNC` flush are parked in `lazy_free.rs`
   while the locks are held. The guard that holds the command gate collects them,
   releases the gate, then hands them to the `lazy-free` thread. The client
   thread frees them if the queue is full or the thread is gone.

Cluster mode stores per-slot ownership and local migration state in a separate
atomic `--cluster-state` file. A client connection carries one-command `ASKING`
state. `MIGRATE` sends one ReRu snapshot value to the configured peer; the
target commits it before replying, and the source deletes only after `+OK`.

## Persistence and replication pipeline

Arrays use an ordered `BTreeMap<u64, Vec<u8>>` of occupied positions and a
separate insertion cursor. Holes consume no per-index storage. Logical length
is the highest occupied index plus one. Indices stop at `u64::MAX - 1`, while
the cursor may equal `u64::MAX` to represent exhaustion. All write operands
are validated before mutation. Dense range replies are limited to one million
positions. Scans, deletions, aggregates and ring resizing visit occupied
positions rather than allocating the logical array length.

ReRu snapshot tag 11 stores the cursor, occupied count, and sorted pairs of
big-endian u64 index and length-prefixed binary value. Decoding checks the
remaining input size, rejects duplicate/exhausted indices and empty array
keys, and retains the existing snapshot size limit. Replication and Cluster
migration share this codec. AOF emits `ARSET` for occupied slots followed by
`ARSEEK` to restore the cursor, including exhaustion. Key TTLs use the existing
entry deadline. Memory estimates charge payload bytes and sparse entry metadata.
Array content is estimated as 32 bytes plus 48 bytes and the value length for
each occupied position, in addition to the usual key-entry overhead.
Redis RDB array encoding is explicitly unsupported.

`arrays/numeric.rs` implements the extended numeric range used by array
aggregates with a 64-bit binary significand. Parsing, addition and 17-digit
reply rounding use integer arithmetic, including decimal and hexadecimal
inputs, infinities, cancellation and nonzero subnormals. Numeric strings must
be shorter than Redis's 5120-byte conversion limit. This bounds parsing work
and keeps aggregate replies independent of the host C floating-point ABI,
without adding a runtime dependency.

JSON documents store immutable, compact UTF-8 in shared reference-counted
bytes. Root writes validate and normalize input before replacing the value,
retaining the existing entry deadline. The memory estimate charges the
document bytes plus 16 bytes for shared allocation metadata and the usual
key-entry charge. Key copies and maxmemory rollback can share document bytes.

ReRu snapshot tag 13 stores a length-prefixed JSON document. Decode checks the
document length before allocating and validates JSON using the same parser.
Replication and Cluster migration share the snapshot codec. AOF emits one
root `JSON.SET` followed by the key expiry when present. Older ReRu builds
reject snapshots containing tag 13. Redis RDB module encoding remains outside
the supported subset.

`save_and_publish` is the single write-out point:

- **Snapshot mode** writes the whole dataset through `persistence.rs`.
- **AOF mode** appends the RESP transaction through `aof.rs`, then fsyncs
  according to the configured mode.
- **RDB mode** does not write on every change; `SAVE` and `BGSAVE` call `rdb.rs`.
- **Replication** sends a full snapshot on connect. Later frames carry the
  values and deletions for modified keys, with one shared frame queued for all
  replicas. Updates from a transaction apply under the command gate as a batch.

AOF replay runs at startup before the listener serves traffic. Background AOF
rewrite snapshots the dataset, records writes that arrive during the rewrite,
and appends them to the compacted file.

## Expiry

`expiry.rs` keeps one deadline record per expiring key. A hash stores field
deadlines beside its values; the index tracks the earliest key or field deadline
for that hash. A background thread wakes on due deadlines and deletes in bounded
batches. Reads also prune expired hash fields and check key `expires_at` lazily.

## Eviction

`eviction.rs` computes a logical dataset estimate and, when it exceeds
`--maxmemory`, applies the configured policy. The estimate is not process RSS;
allocator overhead and connection buffers are excluded. `noeviction` returns an
error instead of deleting keys. Under `noeviction`, `SET` checks its projected
growth before mutation. Growing writes still calculate the dataset estimate;
same-size and shrinking `SET` updates skip that scan.

## Concurrency rules

- Take `command_gate` before mutating shared state.
- Work done on a copy without the gate must check, once it has the gate, that
  its source is unchanged before it writes. `SORT ... STORE` does this with
  `ClientWatches`.
- Do not hold a lock while blocking on `changed`; wait on the condition
  variable and re-check.
- Notify `changed` after any write that could unblock a waiter.
- Blocking paths must return immediately inside `MULTI`/`EXEC`.
- The primary/replica role changes only under `command_gate`. Its own lock is a
  leaf: take nothing while holding it. A check of the role is authoritative only
  under the gate, so write paths check again at the point of execution.
- A follower applies a frame only if, under the gate, its generation is still
  the current one. Role changes never join the old follower; it exits on its
  next read, connect or retry.

## Testing structure

Integration tests live in `tests/`, one file per area (`cache.rs`, `streams.rs`,
`rdb.rs`, …). Each test starts a real server process through
`tests/common/mod.rs`, speaks raw RESP through `tests/common/client.rs`, and
asserts exact replies. Reference-dependent tests run only when
`RERU_REDIS_REFERENCE_PORT` points at a live Redis server.

## Where to add a command

1. Handler in the module that owns the data type.
2. Dispatch arm in `execute_command` in `main.rs`.
3. Mutating classification in `is_mutating` if the command changes state.
4. Integration test in the matching `tests/` file.
5. Entry in `docs/COMPATIBILITY.md`.
