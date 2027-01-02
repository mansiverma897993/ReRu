# Changelog

All notable changes to ReRu are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Because ReRu is pre-1.0, minor versions may include breaking changes.

## [Unreleased]

### Added

- Added native JSON documents with root-level JSON.SET, JSON.GET and JSON.DEL.
  Documents preserve key expiry and survive ReRu snapshots, AOF rewrite/replay
  and replication. Redis RDB and DUMP/RESTORE exclude JSON documents (#240).

### Fixed

- A disconnected client can no longer take data when a large pipeline hides
  the disconnect. If the probe reads more than 1 MiB while blocked, ReRu
  cancels the wait and closes the connection, even for a live client (#313).

## [0.1.0-alpha.3] - 2027-01-01

### Changed

- The replica handshake is now `REPLSYNC <port>`, so a primary can report each
  replica's listening port. Upgrade primaries before replicas.
- Nonblocking stream reads no longer probe the client socket; blocking XREAD
  checks for disconnects outside the command gate and dataset lock.
- `UNLINK`, `FLUSHDB ASYNC`, and `FLUSHALL ASYNC` free large values on a
  background thread, so other clients no longer wait for it. `DEL` and the
  synchronous flush modes are unchanged.
- `GEOHASH key` and `GEOPOS key` now return an empty array when no
  members are supplied, while retaining wrong-type and missing-argument errors.
- Unknown command errors now include the command name and a bounded preview of
  leading arguments (matching Redis 8.10.2, with 128-byte limits and CR/LF
  sanitized to spaces), both directly and at queue time inside `MULTI`.
- Blocked list and sorted-set commands serve eligible clients in per-key FIFO
  order. Blocking stream reads use the same ordering, with independent wait
  queues for each consumer group. `INFO clients` reports `blocked_clients`.
- ReRu replicas receive one initial snapshot, then batches containing only
  changed keys. Primary and replica must both use the new `RERUREP2` format.
- `SET` under `noeviction` checks growth before writing and avoids cloning the
  dataset. Overwrites that do not grow the dataset also skip the full estimate.
- `XREAD`, `XREADGROUP`, `XTRIM`, `SCAN`, and `BITCOUNT` return the argument-count
  error only when a call breaks the arity in `COMMAND INFO`. A valid count with
  an invalid option now returns `ERR syntax error`, as Redis does.

### Added

- Added `ROLE` and the `INFO replication` section, which report a server's role,
  its primary and link status, and its connected replicas. ReRu keeps no
  replication offsets.
- Added `SLOWLOG HELP` and `LATENCY HELP` for supported diagnostic subcommands.
- Added `CLUSTER COUNTKEYSINSLOT` and `CLUSTER GETKEYSINSLOT`, so an operator can
  list a slot's keys in batches during manual resharding. Expired keys are not
  reported, and an importing node includes keys written to it with `ASKING`.
- `CONFIG HELP` and `PUBSUB HELP` list supported subcommands and their syntax.
- Added `REPLICAOF NO ONE` and `REPLICAOF host port` to promote, demote and
  retarget a running server. Demotion releases blocked writers with `READONLY`
  and closes downstream replica links.
- Added the `INFO server` section with the ReRu version, bound TCP port,
  process and platform details, server mode, and monotonic uptime.
- Added the runtime `timeout` setting to `CONFIG GET`/`CONFIG SET` (default
  `0`, disabled), closing idle clients and freeing their client-limit slots.
  Active commands, blocked clients, Pub/Sub subscribers, and replica links are
  exempt, and runtime changes apply to existing connections.
- Added `CLUSTER INFO` and `CLUSTER NODES` in two-node cluster mode, reporting
  slot ownership, `myself,master`/`master` flags, and local migrating/importing
  slots. Gossip message counters, bus port, ping/pong timestamps, failure
  counts, and failover epochs are documented as fixed or omitted.
- Added nonblocking `LMOVEM` for atomic batch moves between lists, with
  `COUNT`, `EXACTLY`, `OBO` and `BULK`. `BLMOVEM` is not implemented.
- Added `SORT` and `SORT_RO` for lists, sets and sorted sets with `ASC`, `DESC`,
  `ALPHA` and `LIMIT`, and `SORT ... STORE`. Other clients are served while a
  large key is being sorted.
- Added `BY` and `GET` patterns to `SORT` and `SORT_RO`, for strings and hash
  fields. Other clients wait for the whole sort if the patterns read other keys
  and the command has `STORE`, or `LIMIT` with such a `GET`.
- Added `XGROUP HELP` and `XINFO HELP`, listing the stream syntax ReRu supports.
- Added the `commandstats` section to `INFO`, with calls, execution time,
  rejected calls and failed calls per command and subcommand. It is included in
  `INFO all` and `INFO everything` but not in the default report, and
  `CONFIG RESETSTAT` clears it.
- Added `LATENCY HISTOGRAM [command ...]` and the `latencystats` section of
  `INFO` with p50, p99 and p99.9 per command, using the buckets and bounds of
  Redis 8.10.2. `CONFIG RESETSTAT` clears both. Outside `MULTI`, commands that
  can block are left out, because ReRu does not measure their execution time.

- Added a Criterion benchmark suite for seven core commands over RESP, with a
  CI smoke run and instructions for comparing branches.
- Added sparse arrays and the `AR*` command family, including independent
  insertion cursors, ring resizing, ranges, predicates and aggregates. Arrays
  participate in snapshots, AOF rewrite/reload, replication and Cluster
  migration. Redis array RDB encoding, regex predicates and `ARINFO FULL`
  remain explicitly unsupported.

- Added `GEORADIUS`, `GEORADIUSBYMEMBER`, and their `_RO` variants using
  the existing geo search engine, with decorated replies, count/order options,
  and sorted-set `STORE`/`STOREDIST` destinations.

- Added the `keyspace` section to `INFO` (`db0:keys,expires,avg_ttl,subexpiry`),
  omitting the `db0` row when empty, excluding expired keys, counting live hash
  keys with field deadlines once in `subexpiry`, and reporting the local mean
  remaining key-level TTL in milliseconds as `avg_ttl`.

- Added `SLOWLOG GET`, `SLOWLOG LEN`, and `SLOWLOG RESET` with
  `slowlog-log-slower-than` and `slowlog-max-len` in `CONFIG GET`/`CONFIG SET`.
  Entries include client address and name and are truncated like Redis.
  Blocking commands are not recorded, so wait time is not reported as command
  duration.

- Added `CLIENT UNBLOCK client-id [TIMEOUT|ERROR]` to release a client blocked
  in a list, sorted-set, or stream command and report whether it was blocked.

- Added `CLIENT LIST` with live connection fields, client ID filters, and type
  filters for regular clients, subscribers, and connected ReRu replicas.

- Added `CLIENT KILL` to disconnect matching clients by ID or peer address,
  with `SKIPME` and cleanup for subscriptions, watches and blocked commands.

- Added `HGETDEL` and exact `SUNIONCARD` and `SDIFFCARD` with `LIMIT`.

- Added hash field TTLs to Redis RDB files and `DUMP` payloads. ReRu reads both
  Redis encodings (types 24 and 25) and writes type 24 with RDB version 12.
  `SAVE`, `BGSAVE` and `DUMP` no longer refuse such hashes.

- Added `MEMORY USAGE key [SAMPLES count]`, which reports ReRu's logical
  per-key estimate (key name, value and entry overhead) rather than allocator
  memory or process RSS. `SAMPLES` is validated and ignored.

- Added connection-local `CLIENT REPLY ON|OFF|SKIP` with raw RESP reply
  suppression, pipeline and transaction handling, and RESET recovery.

- Added manual two-node Cluster slot migration with persistent ownership,
  `CLUSTER SETSLOT`, connection-local `ASKING`, `ASK`/`TRYAGAIN` routing and
  acknowledged ReRu-to-ReRu `MIGRATE` with binary values and TTLs.

- Added bounded Q8/FP32 vector sets with `VADD`, `VCARD`, `VDIM`, `VEMB`,
  `VREM`, and exact `VSIM ... TRUTH`, including key expiry, transactions,
  maxmemory rollback, ReRu snapshot/AOF persistence and replication.

- Added `CONFIG GET` support for reporting the actual bound address (`bind`)
  and port (`port`), including OS-assigned ephemeral ports.
- Added `VSETATTR` and `VGETATTR` to store and read one attribute per vector-set
  member. The text is kept as sent, without a JSON check, as in Redis. Attributes
  are part of ReRu snapshots, AOF files, replication and Cluster migration.
  Older builds cannot read a snapshot that contains one.

### Fixed

- `XGROUP DESTROY` returns Redis's missing-key error when the stream key does
  not exist, while still returning `0` when the stream exists but the group is
  absent.
- AOF replay now accepts rewritten commands that exceed the client byte
  limit after `RENAME` or `COPY` gives a large item a longer key.
- Match Redis errors for conflicting `ZADD` options, multiple pairs with
  `ZADD INCR`, negative `SETRANGE` offsets and extra `BITOP NOT` sources.
- The Docker image builds again. It had failed since the benchmark suite was
  added.
- `COMMAND INFO` reports no key positions for `SLOWLOG` and its subcommands.
- A client that sent more commands while blocked and then disconnected no
  longer takes the next list item, sorted-set member or consumer-group entry.
  Closing only the sending side also ends the connection without running the
  commands sent before it, as in Redis.
- Blocked clients no longer hold the dataset lock while their sockets are
  checked, so many waiting clients slow other commands less.
- `COMMAND INFO "slowlog|get"` reports arity `-2`, because the count is optional.
- `ZRANK` and `ZREVRANK` accept `WITHSCORE` and return the rank and score in one reply.
- Keyspace `SCAN` no longer sorts the whole keyspace per page or skips stable
  keys when another client deletes or inserts unrelated keys. Treat cursors as
  opaque and continue through empty pages until the response cursor is `0`.

- `COMMAND INFO MIGRATE` reports Redis's legacy key position.
- `MULTI` now uses `COMMAND` arity metadata for ordinary commands: variadic
  commands queue at their minimum arity and report invalid argument shapes in
  `EXEC`, while fixed-arity errors still abort at queue time.
- A Pub/Sub subscriber removed after a failed publish no longer aborts the
  server when it sends another subscription command.
- Large replies are retried until the client drains them instead of being
  truncated by the 500 ms socket write timeout.
- The AOF writer splits large keys below the replay bulk limit, and snapshots
  with more than 1,000,000 keys decode again.
- AOF writes are gated before mutation while persistence is failed and return
  `-MISCONF` without closing the connection. `INFO persistence` reports
  `aof_last_write_status`, `aof_write_state`, `aof_last_synced_size`,
  `aof_write_failures`, and `aof_last_write_error`. Recovery replays only
  complete transactions, retains the last acknowledged prefix and absolute
  TTLs, and persists lazy expiry changes after repair. Append-failed mutations
  remain visible in memory and may become durable after recovery. Each AOF
  transaction is written in one write followed by one sync. On sync failure
  ReRu writes and syncs a same-length `VOID` marker before rollback; if voiding
  and rollback both fail, restart may replay the batch. A power loss before
  sync completes could persist `EXEC` without the full body. AOF rewrites
  preserve pending changes made after their snapshot and skip empty replica
  deltas.
- `ZADD ... GT|LT INCR` compares the resulting score instead of the increment.
- Negative hash-field expiry values are rejected instead of deleting fields.
- Out-of-range score and weight literals are rejected instead of storing
  infinity.
- Arity errors on `EXEC`, `DISCARD`, `MULTI`, and `WATCH` abort the queued
  transaction. Variadic `PING`, `FLUSHDB`, and `FLUSHALL` queue and report
  their argument error inside `EXEC`; `INFO` accepts multiple sections and the
  `all` alias, and `FLUSHDB`/`FLUSHALL` reject excess arguments with
  `ERR syntax error`. Replicas now skip eviction when `maxmemory` is lowered.
- `CONFIG SET` is accepted on a replica, and `COPY` with identical keys returns
  the Redis error.
- `GETRANGE`, `SUBSTR`, `BITCOUNT`, and `BITPOS` clamp very negative end indexes
  like Redis, and `BITPOS` distinguishes a missing key from an empty string.
- `GEOPOS` and `WITHCOORD` print coordinates in Redis's shortest round-trip and
  small-value exponent form, and fractional `STOREDIST` destination scores are
  readable by GEO commands again.
- Subscription acknowledgements share a 750 ms batch budget and publish
  deliveries a 100 ms budget (100 ms and 20 ms without progress), so a
  non-reading subscriber cannot hold the command gate for tens of seconds.
- `XAUTOCLAIM` counts tombstone deletions against `COUNT`, so the claimed
  entries and the returned cursor match Redis.
- Blocked `BLPOP`, `BLMOVE`, `BLMPOP`, and `XREAD` clients no longer wake with
  WRONGTYPE on a type change alone; multi-key forms still report it once another
  key can serve data.
- The parser accepts up to 1,048,576 arguments and 256 MiB of argument bytes,
  below Redis's defaults so one command fits ReRu's persistence frames.
- Malformed frames reply `-ERR Protocol error: <reason>` before closing, and
  empty `*0`/`*-1` frames are ignored like Redis.
- `HELLO` reports `replica` on a read-only replica, matching Redis's HELLO role
  field. `INFO replication` reports replication information.
- `PFADD`, `PFCOUNT`, and `PFMERGE` use the generic WRONGTYPE error for non-string
  keys; a string with a bad sketch header keeps the HyperLogLog-specific text.
- `QUIT` ignores extra arguments, replies `+OK`, and closes the connection.
- `HSETEX`, `HGETEX`, `HEXPIRE`, and `HPEXPIRE` accept condition and expiry
  options before or after `FIELDS`, report `unknown argument: <token>` for
  unrecognized tokens, and use Redis's texts for duplicate `FIELDS`, conflicting
  flags, short or extra field lists, and invalid counts. The `HTTL`/`HPERSIST`
  family uses Redis's own field-count messages. `HGETEX` is always treated as a
  write, so options placed after `FIELDS` are persisted and rejected on a
  replica, and a missing expiry value reports `missing expire time`.
- `GETEX` validates option syntax first, then the key and type, and only then
  the expiry value, so a missing key replies nil and a wrong type replies
  WRONGTYPE without value errors.
- `XINFO STREAM` compares `FULL` and `COUNT` as C strings, treats `COUNT 0` as
  unlimited, and falls back to the default count of 10 for a negative count.
- `XINFO STREAM` argument-shape errors and per-group `NOGROUP` texts match
  Redis: `XGROUP`/`XINFO CONSUMERS` name the missing group, `XPENDING` keeps the
  combined key/group text, and malformed `XINFO STREAM` shapes report the
  subcommand error after the key and type are resolved. `XGROUP SETID` resolves
  the group before parsing the ID, and non-UTF-8 key/group names are echoed as
  raw bytes.
- Hash field deadlines are capped at the 46-bit millisecond range Redis uses:
  larger `HEXPIRE`/`HPEXPIRE`/`HEXPIREAT`/`HPEXPIREAT`/`HSETEX`/`HGETEX` values
  report `invalid expire time in '<cmd>' command`. `HTTL` rounds the remaining
  time up to the next second, and `HEXPIRETIME` rounds the absolute second up.
  A legacy AOF with a larger stored deadline is clamped during replay so the
  server still starts.
- Key expiry now stores the wall-clock millisecond alongside the monotonic
  deadline, so `PEXPIRETIME` returns the exact requested absolute value for
  `PEXPIREAT`/`EXPIREAT`/`SET EXAT|PXAT`/`GETEX EXAT|PXAT` and across snapshots,
  AOF replay, and replicas. `EXPIRETIME` rounds the absolute second half up.
- AOF string values larger than the replay budget are written as a `SET` plus
  `APPEND` chunks, so a string grown past the protocol bulk limit replays.
- Pub/Sub output is buffered per subscriber and written by its own thread, so a
  paused reader receives the whole frame instead of a truncated one. Publish no
  longer skips a live listener; a subscriber is dropped only above 32 MiB of
  buffered output or after staying above 8 MiB for 60 seconds.
- `PUBSUB NUMPAT` reads a reference-counted pattern map instead of rebuilding a
  set of every listener's patterns on each call.
- `BZPOPMIN`, `BZPOPMAX`, and `BZMPOP` stay blocked when a watched key only
  changes type; a sorted set with data is required to wake them, while an
  existing wrong type still errors on the first call.
- Stream IDs use Redis's C-string parsing: leading whitespace before either
  number, `+`, leading zeros, and bytes after a NUL are accepted; trailing bytes
  are rejected. `XGROUP CREATE` resolves the key and type before parsing the ID
  and reports Redis's MKSTREAM message, stream arity errors name the
  command/subcommand, unknown subcommands are reported, and `XCLAIM` option
  names stop at a NUL.
- `XCLAIM` resolves the key, type, and group before parsing IDs and options,
  reports `Unrecognized XCLAIM option '<token>'` for unknown tokens, and returns
  an empty array when only options follow the min-idle time.
- `XCLAIM` reports `Invalid IDLE/TIME/RETRYCOUNT option argument for XCLAIM`
  for unusable option values, accepts negative values, and `XSETID ...
  ENTRIESADDED` rejects negatives with `entries_added must be positive`.
- `XAUTOCLAIM` and `XCLAIM` accept a negative `min-idle-time` (every pending
  entry is eligible) and reject non-canonical values with Redis's
  `Invalid min-idle-time argument` text. `XAUTOCLAIM COUNT` rejects zero,
  negative, non-canonical, and overflow values with `COUNT must be > 0`.
- `SET` and `GETEX` parse only the last value of a repeated expiry option and
  reject an `NX`/`XX` conflict as soon as the second flag is seen, so a bad
  earlier value or flag pair no longer wins the error.
- Integer command arguments now use Redis's canonical `string2ll` form across
  `INCRBY`/`DECRBY`/`INCR`, list and sorted-set indexes and counts, hash and
  key expiry, bitmap offsets and widths, stream trim limits, `SELECT`, `HELLO`,
  scan `COUNT`, multi-key `numkeys`/`COUNT`, geo `COUNT`, and stream-group
  options; values such as `010`, `+1` and `-0` are rejected. Wire-level bulk and
  multibulk lengths are canonical as well. Scan cursors and stream IDs keep
  Redis's lenient parsers.
- `SUBSCRIBE`, `UNSUBSCRIBE`, `PSUBSCRIBE`, and `PUNSUBSCRIBE` inside `MULTI`
  are queued and run by `EXEC`; the connection enters subscribed mode with the
  acknowledgements nested in the `EXEC` reply. A `PING` after a subscription in
  the same `EXEC` uses the subscribed reply shape, messages published to the
  connection inside `EXEC` are delivered after the transaction reply, and
  `EXEC` inside subscribed mode replies `EXECABORT`. The subscribed-mode
  rejection message now uses Redis's text.
- Sorted-set score replies use Redis-style formatting: exact integers print
  without an exponent and small or very large magnitudes use exponent form
  (`1e+300`, `1e-7`, `1e+20`) instead of a fully expanded decimal. Digit
  selection uses Rust's shortest round-trip algorithm, so some values differ
  from Redis's Grisu2 in trailing digits, and values between about `1e18` and
  `1e23` can print in exponent form where Redis keeps a fixed decimal.
- `SPOP`, `SRANDMEMBER`, and `HRANDFIELD` return the whole collection for a
  positive count above its size instead of a count error, and validate the count
  before the key lookup. `SRANDMEMBER`/`HRANDFIELD` reject `i64::MIN` with
  Redis's range error; `HRANDFIELD WITHVALUES` rejects counts outside
  ±`i64::MAX/2`; `SPOP` rejects negative or non-canonical counts with
  `value is out of range, must be positive`.
- `XRANGE`/`XREVRANGE` return a null array for `COUNT 0` or a negative count on
  an existing stream, and an empty array for a missing key. Bounds are validated
  before the count, non-canonical counts are rejected, and counts above `i64`
  range now error instead of returning every entry.
- `XCLAIM` and `XAUTOCLAIM` register their consumer even when no entry is
  claimed, matching Redis's `XINFO CONSUMERS`.
- `XREAD` and `XREADGROUP` treat `COUNT 0` or a negative count as unlimited.
- `XACK` and `XDEL` resolve the key, type, and group before parsing IDs, so a
  missing key replies 0 and a wrong type replies WRONGTYPE.
- `SET` and `GETEX` accept repeated flags and repeated expiry options with the
  same unit (last wins); mixing units or combining KEEPTTL/PERSIST with an
  expiry is a syntax error.
- `SET`, `SETEX`, `PSETEX`, and `GETEX` report `value is not an integer or out of
  range` for non-canonical or out-of-range integers, and reject zero, negative,
  or second-to-millisecond overflow with `invalid expire time`.

## [0.1.0-alpha.2] - 2026-11-15

### Added

- Added `CLIENT HELP` with RESP2 help strings for supported connection
  subcommands, including ReRu's supported `KILL` and `LIST` filters.
- Command latency monitoring with the `latency-monitor-threshold` runtime
  setting and `LATENCY LATEST`, `HISTORY`, and `RESET`. Monitoring is disabled
  by default, blocking wait time is excluded, same-second spikes merge by
  maximum latency, and at most 160 recent command samples are kept.
- `OBJECT ENCODING` and `OBJECT REFCOUNT`. The encoding is an advisory Redis 8
  label for the stored value, and every present key reports one reference.
- `LCS` with `LEN`, `IDX`, `MINMATCHLEN`, and `WITHMATCHLEN`. All forms are
  capped at 8,000,000 table cells.
- Static two-node Cluster routing with CRC16/hash-tag slots, `CLUSTER KEYSLOT`,
  `CLUSTER SHARDS`, `CLUSTER SLOTS`, `MOVED`, and `CROSSSLOT` replies. Dynamic
  membership, migration, and failover remain unsupported.
- Hash-field TTL commands (`HEXPIRE`, `HPEXPIRE`, `HEXPIREAT`, `HPEXPIREAT`,
  `HTTL`, `HPTTL`, `HEXPIRETIME`, `HPEXPIRETIME`, `HPERSIST`, `HGETEX`, `HSETEX`),
  with background expiry and ReRu snapshot/AOF preservation.
- OpenSSF Scorecard workflow (`.github/workflows/scorecard.yml`), run weekly and
  on pushes to `main`, with third-party actions pinned to commit SHAs.
- "Claiming an issue" rules in `CONTRIBUTING.md` for program contributors
  (SWoC, GSSoC, 24 Pull Requests).
- `docs/COMPARISON.md`: a sourced table of how ReRu differs from Redis, Valkey,
  Dragonfly, KeyDB, Redka, KiviDB, Garnet and Kvrocks, including where ReRu is
  weaker.
- `GOVERNANCE.md`: the owners, the lazy-consensus decision rule, the no-CLA
  contribution terms, and the release and response-time commitments.
- SPDX license headers (`// SPDX-License-Identifier: AGPL-3.0-only`) added to all files under `src/` and `tests/`.
- Docker Compose quickstart with AOF persistence (`docker-compose.yml`),
  documented in the README.
- Contributor recognition: `.all-contributorsrc` and `CONTRIBUTORS.md` seeded from existing commit authors, linked from the README and CONTRIBUTING.md.
- CLI reference: every startup flag documented in [docs/CLI.md](docs/CLI.md),
  linked from the README and the architecture notes.
- `ZRANGESTORE`, which stores a rank, score or lex range from one sorted set into
  another. The destination is replaced, loses any TTL, and is deleted when the
  range is empty. `LIMIT` without `BYSCORE` or `BYLEX` now returns the Redis
  error text.
- `scripts/bench_vs_redis.py` and `docs/BENCHMARKS.md`: a reproducible
  comparison against a running Redis with medians, p99 latency, and an explicit
  list of what the numbers do not prove.
- `cargo-fuzz` target `resp_parser` that drives the RESP command parser with
  arbitrary bytes, plus a committed seed corpus. The crate now also builds as a
  library so the parser is reachable from `fuzz/`. Fuzzing needs a nightly
  toolchain and is run by hand; see `docs/INTEROP_TESTING.md`.
- Redis-compatible `COMMAND`, `COMMAND COUNT`, and `COMMAND INFO` metadata
  discovery, including nil entries for unknown command names.
- `CONFIG RESETSTAT` to clear the statistics counters exposed by `INFO`.

### Changed

- README banner, architecture diagram, and social preview redrawn with light and
  dark variants, generated by `scripts/gen_readme_assets.py`. The README header
  adds live CI and release badges.
- Both crates declare `#![forbid(unsafe_code)]`. Adding an `unsafe` block now
  fails the build instead of relying on review.

### Fixed

- `BLMOVE` and `BRPOPLPUSH` return a nil array when they time out, as Redis does,
  while keeping a nil bulk inside `MULTI` where they do not block. `LPOP`, `RPOP`
  and the `LPOS` options now use Redis's error text for unusable counts.
- Lists use a `VecDeque`, so `LPUSH` and `LPOP` no longer copy the whole list. At
  20,000 elements they are about 2.5x faster and p99 falls from about 12 ms to
  about 1.6 ms under load.
- Sorted-set ranges now match Redis for a negative `LIMIT` offset (an empty
  selection instead of an error), for unparsable score bounds
  (`ERR min or max is not a float`), and for an empty score bound (read as zero).
- Closed blocking list, sorted-set and stream clients stop waiting promptly and
  cannot consume later writes; client slots are released after disconnect.

## [0.1.0-alpha.1] - 2026-11-07

First public preview. Experimental; not a production Redis replacement.

### Added

- RESP2 server with binary-safe strings, lists, hashes, sets, sorted sets,
  bitmaps, streams with consumer groups, and geospatial commands.
- Transactions (`MULTI`, `EXEC`, `DISCARD`, `WATCH`, `UNWATCH`) and local
  pub/sub.
- TTLs, deadline-indexed background expiry, ten eviction policies, configurable
  memory estimates, and client connection limits.
- Persistence: ReRu snapshots, single-file AOF with manual `BGREWRITEAOF`
  compaction, and a subset of Redis RDB including `SAVE`, `BGSAVE`, `DUMP`, and
  `RESTORE`.
- ReRu-to-ReRu replication with authenticated upstream connections.
- Default-user authentication via `AUTH`, `ACL WHOAMI`, `--requirepass`, and
  `--requirepass-file`.
- HyperLogLog `PFADD`, `PFCOUNT`, and `PFMERGE` with Redis dense/sparse binary
  interchange.
- Stream consumer groups, pending-message recovery, `XINFO` diagnostics, and
  atomic `XADD` trimming.
- RESP2 `HELLO`, `SELECT 0`, `CLIENT` metadata commands, and `RESET`.
- Partial `INFO` sections for memory, stats, clients, and persistence.
- `--bind ADDRESS` startup option so the server can listen on a container
  network while still defaulting to `127.0.0.1`.
- `Dockerfile` and `.dockerignore` for container builds.
- Open-source project scaffolding: AGPL-3.0 license, contributing guide, code of
  conduct, security policy, changelog, architecture and interoperability docs,
  issue and pull request templates, and CI.
- README banner, at-a-glance statistics, feature cards, architecture diagram,
  and social preview assets.
- One-command development setup: `Makefile`, `cargo` aliases, a pinned toolchain,
  a dev container, VS Code recommendations, and `docs/DEVELOPMENT.md` with
  troubleshooting.
- 204 integration and unit tests, including differential tests against Redis
  7.0.15.
- Windows packaging script and Redis RDB/AOF interoperability helpers.
- 20 scoped contributor issues with area, difficulty, and good-first labels.

### Changed

- License changed from MIT to AGPL-3.0 before the first public release, so
  modified versions and hosted forks must publish their source.

### Fixed

- A transient socket accept error no longer shuts down the whole server. The
  listener logs the error and continues accepting connections.
- Integration tests no longer race for ports or temporary file names. Each
  server binds an operating-system-assigned port and reports it on startup, and
  temporary paths include a per-process sequence number.
- Replaced the deprecated `AtomicUsize::fetch_update` with a compare-exchange
  loop, so the client-limit check builds cleanly on both the MSRV and the
  newest stable toolchain.
- The pub/sub disconnect test allows a bounded window for the listener thread
  to release its subscriptions, removing a Windows-only flake.

### Known limitations

- RESP2 only; no RESP3.
- No TLS and no multi-user ACLs.
- No Lua, functions, clustering, failover, or Redis `PSYNC`.
- Command coverage is 203 of 459 Redis 8.10.2 metadata entries (44.2% name
  presence), not complete behavior.
- Blocking commands do not yet implement Redis FIFO waiter ordering.
- Memory limits use a logical dataset estimate, not process RSS.

[Unreleased]: https://github.com/mansiverma897993/ReRu/compare/v0.1.0-alpha.3...HEAD
[0.1.0-alpha.3]: https://github.com/mansiverma897993/ReRu/releases/tag/v0.1.0-alpha.3
[0.1.0-alpha.2]: https://github.com/mansiverma897993/ReRu/releases/tag/v0.1.0-alpha.2
[0.1.0-alpha.1]: https://github.com/mansiverma897993/ReRu/releases/tag/v0.1.0-alpha.1