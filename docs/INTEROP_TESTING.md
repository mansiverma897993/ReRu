# Interoperability testing

ReRu is validated in four ways:

1. **Unit and integration tests** that run without external services.
2. **Differential tests** that compare ReRu against a live Redis server.
3. **File interoperability checks** that exchange RDB and AOF files with Redis.
4. **Fuzzing** of the RESP parser on a nightly toolchain.

CI runs all four on every pull request, against the pinned Redis 8.10.2. Fuzzing
is limited to 60 seconds there, so run it for longer by hand after a parser
change.

## Differential tests

Some integration tests compare exact RESP replies with a real Redis. They are
skipped unless `RERU_REDIS_REFERENCE_PORT` is set.

```sh
# Start the pinned reference with the JSON module, on a dedicated loopback port.
docker run --rm -d --name reru-reference -p 127.0.0.1:6391:6379 \
  redis:8.10.2 redis-server --save '' --appendonly no
docker exec reru-reference redis-cli COMMAND INFO JSON.SET

RERU_REDIS_REFERENCE_PORT=6391 cargo test

# Only the reference-heavy suites:
RERU_REDIS_REFERENCE_PORT=6391 cargo test \
  --test redis_differential --test rdb --test stream_groups \
  --test hyperloglog --test connection
```

On PowerShell:

```powershell
$env:RERU_REDIS_REFERENCE_PORT = '6391'
cargo test --test redis_differential --test rdb --test stream_groups --test hyperloglog --test connection
Remove-Item Env:RERU_REDIS_REFERENCE_PORT
```

Use a dedicated instance. The tests write keys and may flush databases.
The full reference suite requires Redis 8.10.2 with ReJSON enabled. To run just
the JSON comparisons, use `RERU_REDIS_REFERENCE_PORT=6391 cargo test --locked
--test json_documents`. Stop the container when finished with
`docker stop reru-reference`.

On Apple silicon, `array_numeric_*` and
`representative_resp2_sequences_match_a_real_redis_server` fail. Redis computes
those numbers with `long double`, which has less precision on that platform than
on x86-64 Linux. CI compares on x86-64 Linux.

`sort_matches_redis_8` fails against a Redis that runs on macOS or comes from the
Alpine image. The test sorts list strings that are equal up to a zero byte. The
default Redis image leaves those in list order, and the other two do not.
`sort_by_and_get_match_redis_8` sorts list elements with equal `BY` strings, and
fails against the Alpine image for the same reason.

## RDB interoperability

`scripts/test_rdb_interop.py` checks the full exchange path:

```
Redis -> RDB file -> ReRu load -> ReRu SAVE -> RDB file -> Redis load
```

It creates temporary servers and files, compares values, and validates the
exported file with `redis-check-rdb`.

```sh
python scripts/test_rdb_interop.py --reru target/debug/reru
```

On Windows, run it against a Linux binary through WSL:

```powershell
python scripts/test_rdb_interop.py --wsl Ubuntu --reru target/debug/reru.exe
```

## AOF interoperability

`scripts/test_aof_rewrite_interop.py` compacts ReRu's append-only file, checks it
with `redis-check-aof`, loads it into a dedicated Redis server, and compares
values, expiry deadlines, stream IDs, consumer groups, pending ownership,
deleted and trimmed payloads, explicit ID resets, HyperLogLog strings, and
writes issued after rewrite began.

```sh
python -B scripts/test_aof_rewrite_interop.py --reru target/debug/reru
```

## Fuzzing the RESP parser

`src/protocol.rs` reads the first bytes a client sends, so it gets a fuzz target
of its own. The target lives in `fuzz/`, a separate Cargo workspace that the
repository build does not include. CI fuzzes it for 60 seconds on each
pull request.

Fuzzing uses [`cargo-fuzz`](https://github.com/rust-fuzz/cargo-fuzz), which is
not part of the repository:

```sh
rustup toolchain install nightly
cargo install cargo-fuzz
```

Run the target from the `fuzz/` directory:

```sh
cd fuzz
cargo +nightly fuzz run resp_parser

# Or bound it, which is enough for a smoke check.
cargo +nightly fuzz run resp_parser -- -max_total_time=60
```
The target parses up to eight commands per input and asserts the parser limits:
at most 1,048,576 arguments, at most 256 MiB per argument, and at most 256 MiB
for the combined argument bytes in one command. The parser initially allocates
capacity for at most 1,024 arguments to avoid a large upfront allocation; this
initial allocation limit is separate from the maximum accepted argument count.
The combined-byte limit is also covered by
`protocol::tests::rejects_counts_and_bulk_lengths_against_the_configured_limits`.
Any panic fails the run.

`fuzz/corpus/resp_parser/` holds the seed corpus, which is committed and covers
arrays, bulk-string lengths, two frames in one input, and truncated frames. It
also holds inline commands and bad prefixes, which the parser rejects; ReRu has
no inline command mode. `.gitattributes` marks the directory `-text`; CRLF is
framing here, not a line ending, so the files must not be normalized. libFuzzer
adds discovered inputs to the corpus as it runs; commit useful ones. A crash is
written to `fuzz/artifacts/resp_parser/`; reproduce it with:

```sh
cd fuzz
cargo +nightly fuzz run resp_parser artifacts/resp_parser/crash-<hash>
```

`cargo fuzz` builds with a sanitizer. On Linux and macOS the default address
sanitizer finds overflows and use-after-free as well as panics.

`fuzz/` is its own workspace, so the repository linters do not see it. Check it
from inside the directory when changing the target:

```sh
cd fuzz
cargo +nightly fmt --check
cargo +nightly clippy --all-targets -- -D warnings
```

## Reference version

The tests currently use **Redis 7.0.15** as the reference. The compatibility
target is **Redis 8.10.2**. Run the suite against the pinned version before
claiming coverage for its newer encodings and behaviors.

## Command-name coverage

`scripts/command_coverage.ps1` counts command names with an implementation path
against the pinned Redis metadata:

```powershell
powershell -File scripts/command_coverage.ps1 -RedisSource PATH_TO_REDIS_8_10_2
```

This is a name-presence count, not a behavior score. A command listed there may
still reject options or return different errors.

## Reporting results

When a change touches a command reply, error, expiry, or persistence, include
the commands you ran in the pull request. If you find a difference, add a
regression test before fixing it.
