// SPDX-License-Identifier: AGPL-3.0-only
//! Per-command call counters for `INFO commandstats`.
use crate::command_table;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[derive(Default)]
struct Counters {
    calls: AtomicU64,
    // Many commands finish in under a microsecond, so sum a finer unit.
    nanos: AtomicU64,
    rejected: AtomicU64,
    failed: AtomicU64,
}

/// One fixed row per known command. Recording only touches atomics, so it
/// needs no lock, and client input cannot add rows.
pub struct CommandStats {
    rows: BTreeMap<&'static str, Counters>,
}

impl Default for CommandStats {
    fn default() -> Self {
        Self {
            rows: command_table::stats_names()
                .map(|name| (name, Counters::default()))
                .collect(),
        }
    }
}

impl CommandStats {
    /// Count a finished command, using its reply to tell a refusal from a failure.
    pub fn record(&self, command: &[Vec<u8>], response: &[u8], elapsed: Duration) {
        let Some(row) = self.row(command) else {
            return;
        };
        if response.starts_with(b"-") && was_refused(command, response) {
            row.rejected.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        row.calls.fetch_add(1, Ordering::Relaxed);
        row.nanos.fetch_add(nanos, Ordering::Relaxed);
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

    pub fn reset(&self) {
        for row in self.rows.values() {
            for counter in [&row.calls, &row.nanos, &row.rejected, &row.failed] {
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

    fn row(&self, command: &[Vec<u8>]) -> Option<&Counters> {
        self.rows.get(command_table::stats_name(command)?)
    }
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
