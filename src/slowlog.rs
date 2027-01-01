// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded record of commands that took longer than the configured threshold.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_THRESHOLD_US: i64 = 10_000;
const DEFAULT_MAX_LEN: usize = 128;
const MAX_ARGS: usize = 32;
const MAX_ARG_LEN: usize = 128;
const DEFAULT_GET_COUNT: i64 = 10;

struct Entry {
    id: u64,
    timestamp: u64,
    duration_us: u64,
    args: Vec<Vec<u8>>,
    address: Vec<u8>,
    name: Vec<u8>,
}

#[derive(Default)]
struct State {
    entries: VecDeque<Entry>,
    next_id: u64,
}

pub struct SlowLog {
    threshold_us: AtomicI64,
    max_len: AtomicUsize,
    state: Mutex<State>,
}

impl Default for SlowLog {
    fn default() -> Self {
        Self {
            threshold_us: AtomicI64::new(DEFAULT_THRESHOLD_US),
            max_len: AtomicUsize::new(DEFAULT_MAX_LEN),
            state: Mutex::new(State::default()),
        }
    }
}

impl SlowLog {
    pub fn threshold_us(&self) -> i64 {
        self.threshold_us.load(Ordering::Relaxed)
    }

    pub fn set_threshold_us(&self, threshold_us: i64) {
        self.threshold_us.store(threshold_us, Ordering::Relaxed);
    }

    pub fn max_len(&self) -> usize {
        self.max_len.load(Ordering::Relaxed)
    }

    pub fn set_max_len(&self, max_len: usize) {
        self.max_len.store(max_len, Ordering::Relaxed);
    }

    // A negative threshold or a zero-length log disables recording. The clock
    // is not read and the state is not locked on the disabled path.
    pub fn start(&self, command: &[Vec<u8>]) -> Option<Instant> {
        if self.threshold_us() < 0 || self.max_len() == 0 {
            return None;
        }
        // Time spent waiting in a blocking command is not execution time.
        if crate::latency::is_blocking(command) {
            return None;
        }
        Some(Instant::now())
    }

    /// True when the command has crossed the threshold. Callers use this to
    /// skip client metadata allocation on every command.
    pub fn over_threshold(&self, started: Option<Instant>) -> bool {
        let Some(started) = started else {
            return false;
        };
        let threshold_us = self.threshold_us();
        threshold_us >= 0 && started.elapsed().as_micros() >= threshold_us as u128
    }

    pub fn record(
        &self,
        started: Option<Instant>,
        command: &[Vec<u8>],
        address: &[u8],
        name: &[u8],
    ) {
        let Some(started) = started else {
            return;
        };
        let threshold_us = self.threshold_us();
        if threshold_us < 0 {
            return;
        }
        let duration_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        if duration_us < threshold_us as u64 {
            return;
        }
        let max_len = self.max_len();
        if max_len == 0 {
            return;
        }
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let args = truncate_args(command);
        let mut state = self.state.lock().unwrap();
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        if state.entries.len() >= max_len {
            state.entries.pop_front();
        }
        state.entries.push_back(Entry {
            id,
            timestamp,
            duration_us,
            args,
            address: address.to_vec(),
            name: name.to_vec(),
        });
    }

    pub fn valid_arity(command: &[Vec<u8>]) -> Option<bool> {
        if !command[0].eq_ignore_ascii_case(b"SLOWLOG") {
            return None;
        }
        Some(match command.get(1).map(Vec::as_slice) {
            Some(subcommand) if subcommand.eq_ignore_ascii_case(b"GET") => {
                matches!(command.len(), 2 | 3)
            }
            Some(subcommand)
                if subcommand.eq_ignore_ascii_case(b"HELP")
                    || subcommand.eq_ignore_ascii_case(b"LEN")
                    || subcommand.eq_ignore_ascii_case(b"RESET") =>
            {
                command.len() == 2
            }
            Some(_) => true,
            None => false,
        })
    }

    pub fn execute(&self, command: &[Vec<u8>]) -> Vec<u8> {
        let Some(subcommand) = command.get(1) else {
            return crate::protocol::error("wrong number of arguments for 'slowlog' command");
        };
        if subcommand.eq_ignore_ascii_case(b"HELP") {
            if command.len() != 2 {
                return arity_error("slowlog|help");
            }
            return crate::protocol::help(&[
                "SLOWLOG HELP",
                "SLOWLOG GET [count]",
                "SLOWLOG LEN",
                "SLOWLOG RESET",
            ]);
        }
        if subcommand.eq_ignore_ascii_case(b"GET") {
            if command.len() > 3 {
                return arity_error("slowlog|get");
            }
            let count = match command.get(2) {
                None => DEFAULT_GET_COUNT,
                Some(raw) => match crate::protocol::parse_int(raw) {
                    Some(count) if count >= -1 => count,
                    _ => {
                        return crate::protocol::error(
                            "count should be greater than or equal to -1",
                        )
                    }
                },
            };
            return self.get(count);
        }
        if subcommand.eq_ignore_ascii_case(b"LEN") {
            if command.len() != 2 {
                return arity_error("slowlog|len");
            }
            let length = self.state.lock().unwrap().entries.len();
            return integer(length as u64);
        }
        if subcommand.eq_ignore_ascii_case(b"RESET") {
            if command.len() != 2 {
                return arity_error("slowlog|reset");
            }
            // Entry IDs keep counting after a reset, as in Redis.
            self.state.lock().unwrap().entries.clear();
            return b"+OK\r\n".to_vec();
        }
        crate::protocol::unknown_subcommand("SLOWLOG", subcommand)
    }

    fn get(&self, count: i64) -> Vec<u8> {
        let state = self.state.lock().unwrap();
        let limit = if count < 0 {
            usize::MAX
        } else {
            usize::try_from(count).unwrap_or(usize::MAX)
        };
        let entries: Vec<Vec<u8>> = state
            .entries
            .iter()
            .rev()
            .take(limit)
            .map(entry_reply)
            .collect();
        resp_array(&entries)
    }
}

fn truncate_args(command: &[Vec<u8>]) -> Vec<Vec<u8>> {
    if command.len() <= MAX_ARGS {
        return command.iter().map(|arg| truncate_arg(arg)).collect();
    }
    let mut args: Vec<Vec<u8>> = command[..MAX_ARGS - 1]
        .iter()
        .map(|arg| truncate_arg(arg))
        .collect();
    args.push(format!("... ({} more arguments)", command.len() - (MAX_ARGS - 1)).into_bytes());
    args
}

fn truncate_arg(arg: &[u8]) -> Vec<u8> {
    if arg.len() <= MAX_ARG_LEN {
        return arg.to_vec();
    }
    let mut truncated = arg[..MAX_ARG_LEN].to_vec();
    truncated
        .extend_from_slice(format!(" ... ({} more bytes)", arg.len() - MAX_ARG_LEN).as_bytes());
    truncated
}

fn entry_reply(entry: &Entry) -> Vec<u8> {
    let args: Vec<Vec<u8>> = entry
        .args
        .iter()
        .map(|arg| crate::protocol::bulk(arg))
        .collect();
    resp_array(&[
        integer(entry.id),
        integer(entry.timestamp),
        integer(entry.duration_us),
        resp_array(&args),
        crate::protocol::bulk(&entry.address),
        crate::protocol::bulk(&entry.name),
    ])
}

fn integer(value: u64) -> Vec<u8> {
    format!(":{value}\r\n").into_bytes()
}

fn arity_error(name: &str) -> Vec<u8> {
    crate::protocol::error(&format!("wrong number of arguments for '{name}' command"))
}

fn resp_array(values: &[Vec<u8>]) -> Vec<u8> {
    let mut response = format!("*{}\r\n", values.len()).into_bytes();
    for value in values {
        response.extend_from_slice(value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::SlowLog;

    fn command(parts: &[&[u8]]) -> Vec<Vec<u8>> {
        parts.iter().map(|part| part.to_vec()).collect()
    }

    #[test]
    fn arguments_are_truncated_like_redis() {
        let slowlog = SlowLog::default();
        slowlog.set_threshold_us(0);
        let long = vec![b'x'; 200];
        let parts: Vec<&[u8]> = vec![b"SET", b"big", &long];
        slowlog.record(
            Some(std::time::Instant::now()),
            &command(&parts),
            b"::1",
            b"",
        );
        let reply = slowlog.execute(&command(&[b"SLOWLOG", b"GET", b"1"]));
        assert!(reply
            .windows(20)
            .any(|window| window == b" ... (72 more bytes)".as_slice()));

        let keys: Vec<Vec<u8>> = (0..40)
            .map(|index| format!("k{index}").into_bytes())
            .collect();
        let mut parts: Vec<&[u8]> = vec![b"DEL"];
        parts.extend(keys.iter().map(Vec::as_slice));
        slowlog.record(
            Some(std::time::Instant::now()),
            &command(&parts),
            b"::1",
            b"",
        );
        let reply = slowlog.execute(&command(&[b"SLOWLOG", b"GET", b"1"]));
        assert!(reply
            .windows(23)
            .any(|window| window == b"... (10 more arguments)".as_slice()));
    }

    #[test]
    fn disabled_threshold_and_zero_length_record_nothing() {
        let slowlog = SlowLog::default();
        slowlog.set_threshold_us(-1);
        slowlog.record(
            Some(std::time::Instant::now()),
            &command(&[b"GET", b"k"]),
            b"::1",
            b"",
        );
        assert_eq!(slowlog.execute(&command(&[b"SLOWLOG", b"LEN"])), b":0\r\n");

        slowlog.set_threshold_us(0);
        slowlog.set_max_len(0);
        slowlog.record(
            Some(std::time::Instant::now()),
            &command(&[b"GET", b"k"]),
            b"::1",
            b"",
        );
        assert_eq!(slowlog.execute(&command(&[b"SLOWLOG", b"LEN"])), b":0\r\n");
    }
}
