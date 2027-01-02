// SPDX-License-Identifier: AGPL-3.0-only
//! Per-command call counters and latency histograms for `INFO commandstats`,
//! `INFO latencystats` and `LATENCY HISTOGRAM`, and the error reply counts of
//! `INFO errorstats`.
use crate::command_table;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Distinct error prefixes kept before Redis stops counting them.
const MAX_ERROR_PREFIXES: usize = 128;
/// The only row left after that, until `CONFIG RESETSTAT`.
const ERRORS_DISABLED: &str = "ERRORSTATS_DISABLED";

/// Histogram buckets per power of two, the precision Redis shows.
const STEPS: usize = 128;
/// Longer calls count as one second, as in Redis.
const MAX_NANOS: u64 = 1_000_000_000;
const BUCKETS: usize = bucket_of(MAX_NANOS) + 1;

#[derive(Default)]
struct Counters {
    calls: AtomicU64,
    // Many commands finish in under a microsecond, so sum a finer unit.
    nanos: AtomicU64,
    rejected: AtomicU64,
    failed: AtomicU64,
    histogram: Histogram,
}

/// Calls per duration bucket. The buckets take 24 KB, so the first call of a
/// command creates them. After that, recording is one atomic add.
#[derive(Default)]
struct Histogram(OnceLock<Box<[AtomicU64]>>);

impl Histogram {
    fn add(&self, nanos: u64) {
        let buckets = self
            .0
            .get_or_init(|| (0..BUCKETS).map(|_| AtomicU64::new(0)).collect());
        // Redis shows a call too short to measure as one nanosecond.
        let bucket = bucket_of(nanos.clamp(1, MAX_NANOS));
        buckets[bucket].fetch_add(1, Ordering::Relaxed);
    }

    fn buckets(&self) -> &[AtomicU64] {
        self.0.get().map_or(&[], |buckets| buckets)
    }

    /// The buckets in use and their calls. A report reads this copy, so that its
    /// numbers fit together while other clients keep recording.
    fn snapshot(&self) -> Vec<(usize, u64)> {
        self.buckets()
            .iter()
            .map(|calls| calls.load(Ordering::Relaxed))
            .enumerate()
            .filter(|(_, calls)| *calls > 0)
            .collect()
    }
}

/// One fixed row per known command. Recording only touches atomics, so it
/// needs no lock, and client input cannot add rows. Only error replies take the
/// lock on their prefix counts.
pub struct CommandStats {
    rows: BTreeMap<&'static str, Counters>,
    errors: Mutex<BTreeMap<String, u64>>,
}

impl Default for CommandStats {
    fn default() -> Self {
        Self {
            rows: command_table::stats_names()
                .map(|name| (name, Counters::default()))
                .collect(),
            errors: Mutex::default(),
        }
    }
}

impl CommandStats {
    /// Count a finished command, using its reply to tell a refusal from a failure.
    /// Without a measured time the call counts, but stays out of the histogram.
    pub fn record(&self, command: &[Vec<u8>], response: &[u8], elapsed: Option<Duration>) {
        self.count_error(response);
        let Some(row) = self.row(command) else {
            return;
        };
        if response.starts_with(b"-") && was_refused(command, response) {
            row.rejected.fetch_add(1, Ordering::Relaxed);
            return;
        }
        row.calls.fetch_add(1, Ordering::Relaxed);
        if let Some(elapsed) = elapsed {
            let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
            row.nanos.fetch_add(nanos, Ordering::Relaxed);
            row.histogram.add(nanos);
        }
        if response.starts_with(b"-") {
            row.failed.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Count a command refused before execution.
    pub fn reject(&self, command: &[Vec<u8>]) {
        if let Some(row) = self.row(command) {
            row.rejected.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Count a reply under its first word if it is an error.
    pub fn count_error(&self, reply: &[u8]) {
        let Some(error) = reply.strip_prefix(b"-") else {
            return;
        };
        let prefix = error.split(|byte| b" \r".contains(byte)).next();
        let prefix = String::from_utf8_lossy(prefix.unwrap_or_default());
        let mut errors = self.errors.lock().unwrap();
        if errors.contains_key(ERRORS_DISABLED) {
            return;
        }
        if let Some(count) = errors.get_mut(prefix.as_ref()) {
            *count += 1;
        } else if errors.len() < MAX_ERROR_PREFIXES {
            errors.insert(prefix.into_owned(), 1);
        } else {
            errors.clear();
            errors.insert(ERRORS_DISABLED.to_owned(), 1);
        }
    }

    pub fn error_info(&self) -> String {
        let mut report = String::from("# Errorstats\r\n");
        for (prefix, count) in self.errors.lock().unwrap().iter() {
            let _ = write!(report, "errorstat_{prefix}:count={count}\r\n");
        }
        report
    }

    pub fn reset(&self) {
        self.errors.lock().unwrap().clear();
        for row in self.rows.values() {
            for counter in [&row.calls, &row.nanos, &row.rejected, &row.failed]
                .into_iter()
                .chain(row.histogram.buckets())
            {
                counter.store(0, Ordering::Relaxed);
            }
        }
    }

    pub fn info(&self) -> String {
        let mut report = String::from("# Commandstats\r\n");
        for (name, row) in &self.rows {
            let calls = row.calls.load(Ordering::Relaxed);
            let rejected = row.rejected.load(Ordering::Relaxed);
            let failed = row.failed.load(Ordering::Relaxed);
            if calls == 0 && rejected == 0 && failed == 0 {
                continue;
            }
            let usec = row.nanos.load(Ordering::Relaxed) / 1_000;
            let per_call = if calls == 0 {
                0.0
            } else {
                usec as f64 / calls as f64
            };
            let _ = write!(
                report,
                "cmdstat_{name}:calls={calls},usec={usec},usec_per_call={per_call:.2},rejected_calls={rejected},failed_calls={failed}\r\n"
            );
        }
        report
    }

    pub fn latency_info(&self) -> String {
        let mut report = String::from("# Latencystats\r\n");
        for (name, row) in &self.rows {
            let snapshot = row.histogram.snapshot();
            if snapshot.is_empty() {
                continue;
            }
            let [p50, p99, p999] = [500, 990, 999].map(|per_mille| {
                let nanos = percentile(&snapshot, per_mille);
                format!("{}.{:03}", nanos / 1_000, nanos % 1_000)
            });
            let _ = write!(
                report,
                "latency_percentiles_usec_{name}:p50={p50},p99={p99},p99.9={p999}\r\n"
            );
        }
        report
    }

    /// The `LATENCY HISTOGRAM` reply: every command with a measured call, or
    /// only the named ones, in the order given.
    pub fn histogram(&self, names: &[Vec<u8>]) -> Vec<u8> {
        let rows: Vec<_> = if names.is_empty() {
            self.rows.iter().collect()
        } else {
            names.iter().flat_map(|name| self.family(name)).collect()
        };
        let mut found = 0;
        let mut entries = String::new();
        for (name, row) in rows {
            let bounds = cumulative(&row.histogram.snapshot());
            let Some((_, calls)) = bounds.last() else {
                continue;
            };
            found += 1;
            let _ = write!(
                entries,
                "${}\r\n{name}\r\n*4\r\n$5\r\ncalls\r\n:{calls}\r\n$14\r\nhistogram_usec\r\n*{}\r\n",
                name.len(),
                bounds.len() * 2
            );
            for (bound, calls) in &bounds {
                let _ = write!(entries, ":{bound}\r\n:{calls}\r\n");
            }
        }
        format!("*{}\r\n{entries}", found * 2).into_bytes()
    }

    /// The row with this name and those of its subcommands. Only `COMMAND` runs
    /// both on its own and with a subcommand.
    fn family(&self, name: &[u8]) -> Vec<(&&'static str, &Counters)> {
        let name = String::from_utf8_lossy(name).to_ascii_lowercase();
        self.rows
            .iter()
            .filter(|(row, _)| {
                row.strip_prefix(name.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('|'))
            })
            .collect()
    }

    fn row(&self, command: &[Vec<u8>]) -> Option<&Counters> {
        self.rows.get(command_table::stats_name(command)?)
    }
}

/// Durations below 256 ns have a bucket each. From there on, every power of two
/// is divided into `STEPS` equal buckets.
const fn bucket_of(nanos: u64) -> usize {
    let shift = (nanos | 255).ilog2() - STEPS.ilog2();
    shift as usize * STEPS + (nanos >> shift) as usize
}

/// The longest duration in a bucket. Redis shows it for every call in the bucket.
const fn bucket_limit(bucket: usize) -> u64 {
    let shift = (bucket / STEPS).saturating_sub(1);
    (((bucket - shift * STEPS + 1) as u64) << shift) - 1
}

/// The `LATENCY HISTOGRAM` bound for a bucket, in microseconds. In Redis a
/// bound is the limit of a bucket that starts at a power of two, 1024 ns or
/// more, except that the last one is the end of the range that holds one second.
fn bound_usec(bucket: usize) -> u64 {
    let last = bucket.next_multiple_of(STEPS).max(bucket_of(1_024));
    bucket_limit(last).min((1 << 30) - 1) / 1_000
}

/// Each bound that has calls of its own, with the number of calls up to it.
fn cumulative(snapshot: &[(usize, u64)]) -> Vec<(u64, u64)> {
    let mut bounds: Vec<(u64, u64)> = Vec::new();
    let mut total = 0;
    for &(bucket, calls) in snapshot {
        total += calls;
        let bound = bound_usec(bucket);
        match bounds.last_mut() {
            Some((last, count)) if *last == bound => *count = total,
            _ => bounds.push((bound, total)),
        }
    }
    bounds
}

/// The limit of the bucket that holds a percentile. Redis rounds the rank to the
/// nearest call: the slowest of 50 calls is the p99, the slowest of 51 is not.
fn percentile(snapshot: &[(usize, u64)], per_mille: u64) -> u64 {
    let calls: u64 = snapshot.iter().map(|(_, calls)| calls).sum();
    let rank = ((calls * per_mille + 500) / 1_000).max(1);
    let mut seen = 0;
    snapshot
        .iter()
        .find(|(_, calls)| {
            seen += calls;
            seen >= rank
        })
        .map_or(0, |(bucket, _)| bucket_limit(*bucket))
}

/// Redis refuses these before running the command. Arity is checked against the
/// metadata because the error text varies: MSET can return an argument-count
/// error for a call that does run.
fn was_refused(command: &[Vec<u8>], response: &[u8]) -> bool {
    if command_table::violates_declared_arity(command) {
        return true;
    }
    [
        b"-OOM ".as_slice(),
        b"-READONLY ",
        b"-MOVED ",
        b"-ASK ",
        b"-CROSSSLOT ",
        b"-TRYAGAIN ",
    ]
    .iter()
    .any(|prefix| response.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(durations: &[u64]) -> Vec<(usize, u64)> {
        let histogram = Histogram::default();
        for nanos in durations {
            histogram.add(*nanos);
        }
        histogram.snapshot()
    }

    #[test]
    fn bucket_limits_have_known_values() {
        for (nanos, limit) in [
            (1, 1),
            (255, 255),
            (256, 257),
            (511, 511),
            (512, 515),
            (1_023, 1_023),
            (1_024, 1_031),
            // Redis 8.10.2 shows these as 2.007, 3.007, 13.055 and 1002438.655.
            (2_000, 2_007),
            (3_000, 3_007),
            (13_000, 13_055),
            (MAX_NANOS, 1_002_438_655),
        ] {
            assert_eq!(bucket_limit(bucket_of(nanos)), limit, "{nanos} ns");
        }
        for power in 8..30 {
            let start = 1 << power;
            assert_eq!(bucket_limit(bucket_of(start - 1)), start - 1);
            assert_eq!(bucket_limit(bucket_of(start)), start + start / 128 - 1);
        }
    }

    #[test]
    fn buckets_cover_every_duration_without_gaps() {
        assert_eq!(BUCKETS, 3_055);
        assert_eq!(bucket_of(0), 0);
        for bucket in 0..BUCKETS {
            assert_eq!(bucket_of(bucket_limit(bucket)), bucket);
            assert_eq!(bucket_of(bucket_limit(bucket) + 1), bucket + 1);
        }
        // Nothing falls outside: zero counts as 1 ns, and one second is the top.
        assert_eq!(
            snapshot(&[0, 1, MAX_NANOS, MAX_NANOS + 1, u64::MAX]),
            [(1, 2), (BUCKETS - 1, 3)]
        );
    }

    #[test]
    fn bounds_are_those_of_redis_and_counts_add_up() {
        let mut bounds: Vec<_> = (0..BUCKETS).map(bound_usec).collect();
        bounds.dedup();
        assert_eq!(
            bounds,
            [
                1, 2, 4, 8, 16, 33, 66, 132, 264, 528, 1056, 2113, 4227, 8454, 16908, 33816, 67633,
                135266, 270532, 541065, 1073741
            ]
        );
        assert_eq!(
            cumulative(&snapshot(&[1, 1_031, 1_032, 33_023, 33_024, MAX_NANOS])),
            [(1, 2), (2, 3), (33, 4), (66, 5), (1073741, 6)]
        );
        assert_eq!(cumulative(&[]), []);
    }

    #[test]
    fn percentiles_have_known_values() {
        let hundred: Vec<u64> = (1..=100).map(|micros| micros * 1_000).collect();
        let hundred = snapshot(&hundred);
        assert_eq!(percentile(&hundred, 500), 50_175);
        assert_eq!(percentile(&hundred, 990), 99_327);
        assert_eq!(percentile(&hundred, 999), 100_351);
        // One slow call among quick ones, with the answers of Redis 8.10.2.
        for (calls, slow) in [
            (1, [true, true, true]),
            (2, [false, true, true]),
            (50, [false, true, true]),
            (51, [false, false, true]),
            (500, [false, false, true]),
            (501, [false, false, false]),
        ] {
            let mut durations = vec![1_000; calls];
            durations[0] = 20_000_000;
            let snapshot = snapshot(&durations);
            let found =
                [500, 990, 999].map(|per_mille| percentile(&snapshot, per_mille) > 20_000_000);
            assert_eq!(found, slow, "{calls} calls");
        }
    }

    #[test]
    fn too_many_error_prefixes_disable_errorstats_until_reset() {
        let stats = CommandStats::default();
        for index in 0..MAX_ERROR_PREFIXES {
            stats.count_error(format!("-E{index} x\r\n").as_bytes());
        }
        // A known prefix still counts when the table is full.
        stats.count_error(b"-E0\r\n");
        assert_eq!(stats.error_info().lines().count(), 1 + MAX_ERROR_PREFIXES);
        assert!(stats.error_info().contains("errorstat_E0:count=2\r\n"));

        stats.count_error(b"-NEW x\r\n");
        stats.count_error(b"-E0 x\r\n");
        assert_eq!(
            stats.error_info(),
            "# Errorstats\r\nerrorstat_ERRORSTATS_DISABLED:count=1\r\n"
        );
        stats.reset();
        stats.count_error(b"-E0 x\r\n");
        assert_eq!(
            stats.error_info(),
            "# Errorstats\r\nerrorstat_E0:count=1\r\n"
        );
    }

    #[test]
    fn reports_with_known_times_are_exact() {
        let stats = CommandStats::default();
        let get = [b"GET".to_vec(), b"k".to_vec()];
        let blpop = [b"BLPOP".to_vec(), b"k".to_vec(), b"1".to_vec()];
        stats.record(&get, b"$-1\r\n", Some(Duration::from_micros(2)));
        stats.record(&get, b"$-1\r\n", Some(Duration::from_micros(3)));
        stats.record(&blpop, b"*-1\r\n", None);
        assert!(stats.info().contains("cmdstat_blpop:calls=1,usec=0,"));
        assert_eq!(
            stats.latency_info(),
            "# Latencystats\r\nlatency_percentiles_usec_get:p50=2.007,p99=3.007,p99.9=3.007\r\n"
        );
        assert_eq!(
            String::from_utf8(stats.histogram(&[])).unwrap(),
            "*2\r\n$3\r\nget\r\n*4\r\n$5\r\ncalls\r\n:2\r\n$14\r\nhistogram_usec\r\n*4\r\n:2\r\n:1\r\n:4\r\n:2\r\n"
        );
        stats.reset();
        assert_eq!(stats.latency_info(), "# Latencystats\r\n");
        assert_eq!(stats.histogram(&[]), b"*0\r\n");
    }
}
