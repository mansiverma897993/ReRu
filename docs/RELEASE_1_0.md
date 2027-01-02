# ReRu 1.0 support scope and release checks

ReRu 1.0 targets a standalone, in-memory RESP2 cache on loopback or a trusted
private network. Current prereleases remain experimental. Owners agree on
scope changes through the [governance process](../GOVERNANCE.md).

## Supported profile

- Run one ReRu process, TCP, RESP2, and database 0. The initial support envelope
  is 64 concurrent connections, including operator connections, with
  `--maxclients 64 --maxmemory 64mb --maxmemory-policy noeviction`.
  The memory ceiling estimates the dataset. Peak process RSS is measured
  separately. Document the connection thread model and
  [parser limits](INTEROP_TESTING.md#fuzzing-the-resp-parser) alongside it.
- The cache starts empty. Source data lives in the application or its backing
  store, and clients must tolerate misses and rebuild the cache after restart.
  Lists in this profile are transient queues. A successful pop removes the
  item. The profile uses disposable data and has no data files to size or
  restore. Record how long refill takes on the candidate host.
- Validate `redis-cli` 8.10.2 with `-2` and the synchronous
  [redis-py 6.4.0 client](https://redis.readthedocs.io/en/v6.4.0/connections.html)
  with `protocol=2`, `db=0`, and binary responses. Test connect, reconnect,
  binary SET/GET, expiry and RESP error handling with both clients. Test the same
  workflow with default-user authentication enabled and disabled. Use
  `--requirepass-file` for the configured password. Transport is plaintext.

The table defines the 1.0 command and option set. The
[compatibility inventory](COMPATIBILITY.md) also lists preview features.

| Area | Commands and forms | Required behavioral coverage |
| --- | --- | --- |
| Connection | `PING [message]`, `ECHO message`, `AUTH password`, `SELECT 0`, `CLIENT SETINFO LIB-NAME value` / `CLIENT SETINFO LIB-VER value`, `QUIT` | Handshake, invalid password, reconnect, bad arity |
| String cache | `SET key value [NX or XX] [EX seconds or PX milliseconds]`, `GET key`, `DEL key [key ...]`, `EXISTS key [key ...]` | Binary values and keys, missing keys, conditional writes, invalid options, OOM rollback |
| Expiry | `EXPIRE key seconds`, `PEXPIRE key milliseconds`, `TTL key`, `PTTL key`, `PERSIST key` | Expiry while idle, TTL replacement, missing and persistent keys, nonpositive expiry |
| Transient queues | `RPUSH key item [item ...]`, `LPOP key`, `LLEN key`, `BLPOP key timeout` with a finite positive timeout | FIFO order, timeout, wrong type, disconnected waiter leaves the next item available |
| Operations | `INFO server`, `INFO memory`, `INFO clients` | Version, logical memory and client counts, including the documented field differences from Redis |

Before the candidate is signed off, publish this table with links to the passing
test for each supported form, its error case and any observed compatibility
difference. Record which checks used Redis 8.10.2 and which assert ReRu-specific
behavior. Use [#35][issue-35] for the reference pin and [#20][issue-20] for
option-level evidence. Command-name counts alone do not establish this scope.

## Preview features

| Area | Work needed to extend the support promise |
| --- | --- |
| ReRu snapshots, Redis RDB and single-file AOF | Resolve snapshot path collisions [#309][issue-309]. AOF recovery landed in [#220][issue-220]. Before supporting AOF, verify failed writes and fsyncs, restart after interrupted rewrite, and the ignored large-file regression below on the target filesystems. Validate backup, restore and upgrade for each format before adding it. |
| ReRu replication and manual two-node Cluster migration | Keep both in preview. Track Redis PSYNC separately in [#202][issue-202] and automatic failover in [#203][issue-203]. |
| Untrusted networks and multi-user deployments | Review TLS [#219][issue-219] and ACLs [#69][issue-69] before extending the network or access-control scope. |
| Other eviction policies and commands outside the table | Keep in preview. The LRU access-accounting issue [#312][issue-312], SMOVE destination type check [#310][issue-310], and ZADD NX INCR behavior [#311][issue-311] gate those features if their scopes are added. |

The snapshot, RDB and AOF settings must be off for the supported profile. For a
future AOF candidate, run the normal AOF suite plus the ignored case on a host
with enough free disk and memory for its large fixture:

```sh
cargo test --locked --test aof --test aof_rewrite
cargo test --locked --test aof_rewrite rewrite_replays_large_hash_after_copy_and_rename -- --ignored --exact
```

## Candidate checks

Record evidence on the candidate PR or release draft before publication.

1. **Behavior.** Record passing CI for the exact candidate commit, including
   Linux, macOS and Windows tests and the Redis 8.10.2 comparison. Record the
   versioned command matrix and the two client checks. Rerun the blocking FIFO
   and disconnect suites for [#313][issue-313], including the case where the
   next item survives cancellation. Fill all 64 connection slots, verify the
   next connection is refused, then free a slot and reconnect. Verify an OOM
   refusal preserves the old value and its expiry. The [#217][issue-217]
   memory review must show that a small supported write does not copy or
   rescan the entire dataset as unrelated keys grow.
2. **Load.** Run the workload below three times on the same Linux x86-64 host,
   each with a fresh candidate process. Record the host, OS, binary version,
   client version, limits, latency, throughput, and peak RSS.
3. **Restart and rollback.** Start the candidate in a fresh directory with
   persistence off, exercise the supported client workflow, stop it, and
   verify an empty restart and cache refill. Restore from the last supported
   release's files whenever a format is in scope. Record file restore as
   inapplicable for the in-memory profile. For a cache-only upgrade, keep the
   previous binary and settings, switch one instance first and refill from the
   application. On failure, stop the candidate, restart the previous build
   with its original settings, then refill again. For preview persistence,
   keep a separate, immutable backup and test any advertised upgrade on a copy
   using the old and new versions before replacing a live instance.
4. **Archives.** Let the [release workflow](../.github/workflows/release.yml)
   build the candidate tag and create a draft. Verify the archive and its
   published SHA-256 sidecar for Linux x86-64, macOS arm64, macOS x86-64 and
   Windows x86-64. Use `shasum -a 256 -c <archive>.sha256` on Unix or compare
   PowerShell's `Get-FileHash -Algorithm SHA256` output to the sidecar on Windows.
   Extract each archive on its target, record `reru --version` matching the tag
   without the leading `v`, start on loopback and assert `PING`, `SET` and `GET`
   return `PONG`, `OK` and the value. Record archive names, verification results
   and the build run before publishing. Repeat checks for a new release commit
   or rebuilt archives.
5. **Release notes.** Include the exact commit, tested clients and command matrix,
   supported deployment and limits, preview exclusions, upgrade and rollback
   instructions, and evidence links for CI, load, restart and packages. Link back
   to this scope from the README and the published 1.0 notes.

### Load and memory check

Use a dedicated Linux x86-64 test host with at least 4 CPU cores and 8 GiB RAM.
Use the candidate release binary, a disposable Python environment with
`redis==6.4.0`, and an unused loopback port. Start a fresh server for each run
with the profile above, then prefill 45,000 distinct 1 KiB values. Run 32
concurrent connections with one request in flight each. Each client alternates
`SET PX 250` and `GET` over 8,192 possible keys, for 3,125 operations per client.
Cache misses are expected. Record latency from the client, and read the server's
peak RSS from Linux `/proc` before stopping it.

Run from a clean directory with the candidate binary available as `./reru`:

```sh
set -eu
./reru --bind 127.0.0.1 --port 16379 --maxclients 64 \
  --maxmemory 64mb --maxmemory-policy noeviction >reru.log 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true' EXIT
timeout 120s python3 - <<'PY'
from concurrent.futures import ThreadPoolExecutor
from math import ceil
from random import Random
from time import monotonic, perf_counter, sleep

from redis import Redis
from redis.backoff import NoBackoff
from redis.exceptions import ConnectionError
from redis.retry import Retry

def connect():
    return Redis(host="127.0.0.1", port=16379, db=0, protocol=2,
                 socket_connect_timeout=1, socket_timeout=5,
                 retry=Retry(NoBackoff(), 0))

value = b"x" * 1024
with connect() as setup:
    deadline = monotonic() + 5
    while True:
        try:
            assert setup.ping()
            break
        except ConnectionError:
            if monotonic() >= deadline:
                raise
            sleep(0.05)

    for start in range(0, 45000, 16):
        with setup.pipeline(transaction=False) as batch:
            for index in range(start, min(start + 16, 45000)):
                batch.set(f"base:{index}", value)
            assert all(batch.execute())
    assert setup.get("base:44999") == value

def run(seed):
    random = Random(seed)
    latencies = []
    with connect() as client:
        for index in range(3125):
            key = f"cache:{random.randrange(8192)}"
            start = perf_counter()
            if index % 2:
                assert client.get(key) in (None, value)
            else:
                assert client.set(key, value, px=250)
            latencies.append((perf_counter() - start) * 1000)
    return latencies

with ThreadPoolExecutor(max_workers=32) as workers:
    start = perf_counter()
    latencies = sorted(ms for worker in workers.map(run, range(32)) for ms in worker)
    elapsed = perf_counter() - start

with connect() as probe:
    assert probe.set("expiry-probe", value, px=250)
    assert probe.get("expiry-probe") == value
    deadline = monotonic() + 2
    while probe.get("expiry-probe") is not None:
        assert monotonic() < deadline, "expiry probe did not expire"
        sleep(0.025)
    assert probe.get("base:44999") == value

print(f"operations={len(latencies)} ops_per_second={len(latencies) / elapsed:.0f}")
print(f"p99_ms={latencies[ceil(0.99 * len(latencies)) - 1]:.3f}")
PY
awk '/^VmHWM:/ {print "peak_rss_kib=" $2}' "/proc/$pid/status"
```

Save the output from each run. A nonzero exit fails the run. The script stops
the server before the next run.

Each run must complete 100,000 operations without unexpected replies,
connection failures or OOM. Require at least 5,000 operations per second, p99
latency at or below 5 ms, and peak server RSS at or below 256 MiB
(262,144 KiB). These are candidate acceptance budgets for this workload.
Store the raw results next to the exact command, commit and CI links. If a
budget fails, fix the regression or review the supported envelope before
publishing.

[issue-20]: https://github.com/mansiverma897993/ReRu/issues/20
[issue-35]: https://github.com/mansiverma897993/ReRu/issues/35
[issue-69]: https://github.com/mansiverma897993/ReRu/issues/69
[issue-202]: https://github.com/mansiverma897993/ReRu/issues/202
[issue-203]: https://github.com/mansiverma897993/ReRu/issues/203
[issue-217]: https://github.com/mansiverma897993/ReRu/issues/217
[issue-219]: https://github.com/mansiverma897993/ReRu/issues/219
[issue-220]: https://github.com/mansiverma897993/ReRu/issues/220
[issue-309]: https://github.com/mansiverma897993/ReRu/issues/309
[issue-310]: https://github.com/mansiverma897993/ReRu/issues/310
[issue-311]: https://github.com/mansiverma897993/ReRu/issues/311
[issue-312]: https://github.com/mansiverma897993/ReRu/issues/312
[issue-313]: https://github.com/mansiverma897993/ReRu/issues/313
