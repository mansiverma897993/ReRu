// SPDX-License-Identifier: AGPL-3.0-only
use crate::{
    eviction, lazy_free::Detached, mark_modified, protocol, pubsub::glob_matches, remove_expired,
    Store, Value,
};
use std::collections::hash_map::RandomState;
use std::collections::VecDeque;
use std::hash::BuildHasher;
use std::time::{Duration, Instant};

pub fn valid_arity(command: &[Vec<u8>]) -> Option<bool> {
    let name = &command[0];
    if name.eq_ignore_ascii_case(b"DEL")
        || name.eq_ignore_ascii_case(b"UNLINK")
        || name.eq_ignore_ascii_case(b"EXISTS")
        || name.eq_ignore_ascii_case(b"TOUCH")
    {
        Some(command.len() >= 2)
    } else if name.eq_ignore_ascii_case(b"DBSIZE") {
        Some(command.len() == 1)
    } else if name.eq_ignore_ascii_case(b"KEYS") {
        Some(command.len() == 2)
    } else if name.eq_ignore_ascii_case(b"RANDOMKEY") {
        Some(command.len() == 1)
    } else if name.eq_ignore_ascii_case(b"OBJECT") || name.eq_ignore_ascii_case(b"MEMORY") {
        // queue_error and execute validate OBJECT and MEMORY subcommands in full.
        Some(true)
    } else if name.eq_ignore_ascii_case(b"SCAN") {
        Some(command.len() >= 2)
    } else if name.eq_ignore_ascii_case(b"RENAME") || name.eq_ignore_ascii_case(b"RENAMENX") {
        Some(command.len() == 3)
    } else if name.eq_ignore_ascii_case(b"COPY") {
        Some(command.len() >= 3)
    } else if [
        b"TTL".as_slice(),
        b"PTTL",
        b"EXPIRETIME",
        b"PEXPIRETIME",
        b"PERSIST",
    ]
    .iter()
    .any(|candidate| name.eq_ignore_ascii_case(candidate))
    {
        Some(command.len() == 2)
    } else if [b"EXPIRE".as_slice(), b"PEXPIRE", b"EXPIREAT", b"PEXPIREAT"]
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
    {
        Some(command.len() >= 3)
    } else {
        None
    }
}

fn kind(value: &Value) -> &'static [u8] {
    match value {
        Value::String(_) => b"string",
        Value::List(_) => b"list",
        Value::Stream(_) => b"stream",
        Value::Hash(_) => b"hash",
        Value::Set(_) => b"set",
        Value::SortedSet(_) => b"zset",
        Value::VectorSet(_) => b"vectorset",
        Value::Array(_) => b"array",
        Value::JsonDocument(_) => b"ReJSON-RL",
    }
}

// Thresholds follow the Redis 8 defaults: embstr 44 bytes, listpacks of 128
// entries for sets and sorted sets, 512 entries for hashes, 64-byte members,
// an 8 KB list listpack, and intsets of 512 integers.
const MAX_EMBSTR_LEN: usize = 44;
const MAX_LISTPACK_ENTRIES: usize = 128;
const MAX_HASH_LISTPACK_ENTRIES: usize = 512;
const MAX_LISTPACK_VALUE_LEN: usize = 64;
const MAX_LISTPACK_LIST_BYTES: usize = 8 * 1024;
const MAX_INTSET_ENTRIES: usize = 512;

// Approximate the listpack cost of one element: string header, payload, and
// back-length. Integer elements are charged as strings.
fn listpack_entry_bytes(length: usize) -> usize {
    let header = if length <= 63 {
        1usize
    } else if length < 4096 {
        2
    } else {
        5
    };
    let body = header.saturating_add(length);
    let back_length = if body <= 127 {
        1
    } else if body <= 16_383 {
        2
    } else if body <= 2_097_151 {
        3
    } else {
        4
    };
    body.saturating_add(back_length)
}

fn list_fits_one_listpack(items: &VecDeque<Vec<u8>>) -> bool {
    // Six header bytes and one terminator byte frame the entries.
    let mut bytes = 7usize;
    for item in items {
        bytes = bytes.saturating_add(listpack_entry_bytes(item.len()));
        if bytes > MAX_LISTPACK_LIST_BYTES {
            return false;
        }
    }
    true
}

fn integer_encoded(value: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(value) else {
        return false;
    };
    let digits = text.strip_prefix('-').unwrap_or(text);
    let canonical = text == "0"
        || digits
            .as_bytes()
            .first()
            .is_some_and(|byte| matches!(byte, b'1'..=b'9'))
            && digits.bytes().all(|byte| byte.is_ascii_digit());
    canonical && text.parse::<i64>().is_ok()
}

// ReRu stores one representation per value type. The reply reports the encoding
// Redis 8 would choose for the same value with default configuration.
fn encoding(value: &Value) -> &'static [u8] {
    match value {
        Value::String(bytes) => {
            if integer_encoded(bytes) {
                b"int"
            } else if bytes.len() <= MAX_EMBSTR_LEN {
                b"embstr"
            } else {
                b"raw"
            }
        }
        Value::List(items) => {
            if list_fits_one_listpack(items) {
                b"listpack"
            } else {
                b"quicklist"
            }
        }
        Value::Hash(fields) => {
            let listpack = fields.len() <= MAX_HASH_LISTPACK_ENTRIES
                && fields.iter().all(|(field, value)| {
                    field.len() <= MAX_LISTPACK_VALUE_LEN && value.len() <= MAX_LISTPACK_VALUE_LEN
                });
            if !listpack {
                b"hashtable"
            } else if fields.deadlines().is_empty() {
                b"listpack"
            } else {
                // Redis keeps a hash with field deadlines in listpackex.
                b"listpackex"
            }
        }
        Value::Set(members) => {
            if members.len() <= MAX_INTSET_ENTRIES
                && members.iter().all(|member| integer_encoded(member))
            {
                b"intset"
            } else if members.len() <= MAX_LISTPACK_ENTRIES
                && members
                    .iter()
                    .all(|member| member.len() <= MAX_LISTPACK_VALUE_LEN)
            {
                b"listpack"
            } else {
                b"hashtable"
            }
        }
        Value::SortedSet(members) => {
            let listpack = members.len() <= MAX_LISTPACK_ENTRIES
                && members
                    .entries()
                    .all(|(member, _)| member.len() <= MAX_LISTPACK_VALUE_LEN);
            if listpack {
                b"listpack"
            } else {
                b"skiplist"
            }
        }
        Value::Stream(_) => b"stream",
        Value::VectorSet(_) => b"vectorset",
        Value::Array(_) => b"array",
        Value::JsonDocument(_) => b"raw",
    }
}

fn object_error(command: &[Vec<u8>]) -> Option<Vec<u8>> {
    let Some(subcommand) = command.get(1) else {
        return Some(protocol::error(
            "wrong number of arguments for 'object' command",
        ));
    };
    if !subcommand.eq_ignore_ascii_case(b"ENCODING")
        && !subcommand.eq_ignore_ascii_case(b"REFCOUNT")
    {
        return Some(protocol::unknown_subcommand("OBJECT", subcommand));
    }
    if command.len() != 3 {
        return Some(protocol::error(&format!(
            "wrong number of arguments for 'object|{}' command",
            String::from_utf8_lossy(subcommand).to_ascii_lowercase()
        )));
    }
    None
}

fn memory_error(command: &[Vec<u8>]) -> Option<Vec<u8>> {
    let Some(subcommand) = command.get(1) else {
        return Some(protocol::error(
            "wrong number of arguments for 'memory' command",
        ));
    };
    if !subcommand.eq_ignore_ascii_case(b"USAGE") {
        return Some(protocol::unknown_subcommand("MEMORY", subcommand));
    }
    if command.len() < 3 {
        return Some(protocol::error(
            "wrong number of arguments for 'memory|usage' command",
        ));
    }
    None
}

/// Validate OBJECT and MEMORY when they are queued, so MULTI aborts like Redis
/// does. Option syntax such as SAMPLES is checked when the command runs.
pub fn queue_error(command: &[Vec<u8>]) -> Option<Vec<u8>> {
    if command[0].eq_ignore_ascii_case(b"OBJECT") {
        object_error(command)
    } else if command[0].eq_ignore_ascii_case(b"MEMORY") {
        memory_error(command)
    } else {
        None
    }
}

fn object(command: &[Vec<u8>], store: &Store) -> Vec<u8> {
    if let Some(error) = object_error(command) {
        return error;
    }
    let encoding_requested = command[1].eq_ignore_ascii_case(b"ENCODING");
    let mut entries = store.entries.lock().unwrap();
    remove_expired(&mut entries, &command[2]);
    let Some(entry) = entries.get(&command[2]) else {
        return b"$-1\r\n".to_vec();
    };
    if encoding_requested {
        protocol::bulk(encoding(&entry.value))
    } else {
        // Values are never shared between keys, so every key owns one reference.
        b":1\r\n".to_vec()
    }
}

fn memory(command: &[Vec<u8>], store: &Store) -> Vec<u8> {
    if let Some(error) = memory_error(command) {
        return error;
    }
    // SAMPLES is validated for compatibility and then ignored: the estimator
    // always walks the whole value instead of sampling nested elements.
    for option in command[3..].chunks(2) {
        if option.len() != 2 || !option[0].eq_ignore_ascii_case(b"SAMPLES") {
            return protocol::error("syntax error");
        }
        match protocol::parse_int(&option[1]) {
            Some(count) if count >= 0 => {}
            Some(_) => return protocol::error("syntax error"),
            None => return protocol::error("value is not an integer or out of range"),
        }
    }
    let mut entries = store.entries.lock().unwrap();
    remove_expired(&mut entries, &command[2]);
    let Some(entry) = entries.get(&command[2]) else {
        return b"$-1\r\n".to_vec();
    };
    // The same per-entry estimate that maxmemory accounting sums for the dataset.
    format!(":{}\r\n", eviction::entry_bytes(&command[2], entry)).into_bytes()
}

const MAX_SCAN_WORK: usize = 4096;

fn scan(command: &[Vec<u8>], store: &Store) -> Vec<u8> {
    let cursor = match protocol::parse_cursor_u64(&command[1]) {
        Some(value) => value,
        None => return protocol::error("invalid cursor"),
    };
    let mut pattern = None;
    let mut count = 10usize;
    let mut value_type = None;
    let (pairs, leftover) = command[2..].as_chunks::<2>();
    for pair in pairs {
        if pair[0].eq_ignore_ascii_case(b"MATCH") {
            pattern = Some(pair[1].as_slice());
        } else if pair[0].eq_ignore_ascii_case(b"COUNT") {
            count = match protocol::parse_int(&pair[1]) {
                Some(value) if value > 0 => match usize::try_from(value) {
                    Ok(value) => value,
                    Err(_) => return protocol::error("value is not an integer or out of range"),
                },
                Some(_) => return protocol::error("syntax error"),
                None => return protocol::error("value is not an integer or out of range"),
            };
        } else if pair[0].eq_ignore_ascii_case(b"TYPE") {
            value_type = Some(pair[1].as_slice());
        } else {
            return protocol::error("syntax error");
        }
    }
    // An option name without its value, such as `SCAN 0 MATCH`.
    if !leftover.is_empty() {
        return protocol::error("syntax error");
    }
    let now = Instant::now();
    let entries = store.entries.lock().unwrap();
    let mut candidates = entries.scan_after(cursor);
    let mut last = cursor;
    let mut page = Vec::new();
    for (token, key, entry) in candidates.by_ref().take(count.min(MAX_SCAN_WORK)) {
        last = token;
        if entry.expires_at.is_none_or(|deadline| deadline.at > now)
            && pattern.is_none_or(|pattern| glob_matches(pattern, key))
            && value_type.is_none_or(|name| kind(&entry.value).eq_ignore_ascii_case(name))
        {
            page.push(key.to_vec());
        }
    }
    let next = if candidates.next().is_some() { last } else { 0 };
    let mut reply = b"*2\r\n".to_vec();
    reply.extend(protocol::bulk(next.to_string().as_bytes()));
    reply.extend(protocol::array(&page));
    reply
}

#[derive(Default)]
struct ExpiryConditions {
    absent: bool,
    present: bool,
    longer: bool,
    shorter: bool,
}

fn expiry_arguments(command: &[Vec<u8>]) -> Result<(i64, i64, ExpiryConditions), Vec<u8>> {
    let mut conditions = ExpiryConditions::default();
    for option in &command[3..] {
        if option.eq_ignore_ascii_case(b"NX") {
            conditions.absent = true;
        } else if option.eq_ignore_ascii_case(b"XX") {
            conditions.present = true;
        } else if option.eq_ignore_ascii_case(b"GT") {
            conditions.longer = true;
        } else if option.eq_ignore_ascii_case(b"LT") {
            conditions.shorter = true;
        } else {
            return Err(protocol::error(&format!(
                "Unsupported option {}",
                String::from_utf8_lossy(option)
            )));
        }
    }
    if conditions.absent && (conditions.present || conditions.longer || conditions.shorter) {
        return Err(protocol::error(
            "NX and XX, GT or LT options at the same time are not compatible",
        ));
    }
    if conditions.longer && conditions.shorter {
        return Err(protocol::error(
            "GT and LT options at the same time are not compatible",
        ));
    }
    let raw = &command[2];
    let number = std::str::from_utf8(raw)
        .ok()
        .and_then(|text| text.parse::<i64>().ok())
        .filter(|number| number.to_string().as_bytes() == raw)
        .ok_or_else(|| protocol::error("value is not an integer or out of range"))?;
    let invalid_expiry = || {
        protocol::error(&format!(
            "invalid expire time in '{}' command",
            String::from_utf8_lossy(&command[0]).to_ascii_lowercase()
        ))
    };
    let milliseconds = if command[0].eq_ignore_ascii_case(b"EXPIRE")
        || command[0].eq_ignore_ascii_case(b"EXPIREAT")
    {
        number.checked_mul(1000).ok_or_else(invalid_expiry)?
    } else {
        number
    };
    let epoch_ms = crate::unix_millis();
    if epoch_ms <= 0 {
        return Err(invalid_expiry());
    }
    if command[0].eq_ignore_ascii_case(b"EXPIREAT") || command[0].eq_ignore_ascii_case(b"PEXPIREAT")
    {
        Ok((
            milliseconds.saturating_sub(epoch_ms),
            milliseconds,
            conditions,
        ))
    } else {
        let absolute = epoch_ms
            .checked_add(milliseconds)
            .ok_or_else(invalid_expiry)?;
        Ok((milliseconds, absolute, conditions))
    }
}

pub fn execute(command: &[Vec<u8>], store: &Store) -> Option<Vec<u8>> {
    if command[0].eq_ignore_ascii_case(b"OBJECT") {
        return Some(object(command, store));
    }
    if command[0].eq_ignore_ascii_case(b"MEMORY") {
        return Some(memory(command, store));
    }
    let valid = valid_arity(command)?;
    let name = &command[0];
    if !valid {
        return Some(protocol::error(&format!(
            "wrong number of arguments for '{}' command",
            String::from_utf8_lossy(name).to_ascii_lowercase()
        )));
    }
    if name.eq_ignore_ascii_case(b"DBSIZE") {
        let entries = store.entries.lock().unwrap();
        let now = Instant::now();
        let count = entries
            .values()
            .filter(|entry| entry.expires_at.is_none_or(|deadline| deadline.at > now))
            .count();
        return Some(format!(":{count}\r\n").into_bytes());
    }
    if name.eq_ignore_ascii_case(b"KEYS") {
        let entries = store.entries.lock().unwrap();
        let now = Instant::now();
        let mut keys: Vec<_> = entries
            .iter()
            .filter(|(key, entry)| {
                entry.expires_at.is_none_or(|deadline| deadline.at > now)
                    && glob_matches(&command[1], key)
            })
            .map(|(key, _)| key.clone())
            .collect();
        keys.sort();
        return Some(protocol::array(&keys));
    }
    if name.eq_ignore_ascii_case(b"SCAN") {
        return Some(scan(command, store));
    }
    if name.eq_ignore_ascii_case(b"RANDOMKEY") {
        let random = RandomState::new();
        let now = Instant::now();
        let entries = store.entries.lock().unwrap();
        let key = entries
            .iter()
            .filter(|(_, entry)| entry.expires_at.is_none_or(|deadline| deadline.at > now))
            .min_by_key(|(key, _)| random.hash_one(key))
            .map(|(key, _)| key);
        return Some(key.map_or_else(|| b"$-1\r\n".to_vec(), |key| protocol::bulk(key)));
    }
    if name.eq_ignore_ascii_case(b"UNLINK") {
        let now = Instant::now();
        let mut entries = store.entries.lock().unwrap();
        let mut count = 0;
        for key in &command[1..] {
            let Some(entry) = entries.remove(key) else {
                continue;
            };
            // An expired key is removed without being counted, as in DEL.
            if entry.is_live_at(now) {
                mark_modified(store, key);
                count += 1;
            }
            store.lazy_free.detach(Detached::Entry(entry));
        }
        return Some(format!(":{count}\r\n").into_bytes());
    }
    if name.eq_ignore_ascii_case(b"DEL")
        || name.eq_ignore_ascii_case(b"EXISTS")
        || name.eq_ignore_ascii_case(b"TOUCH")
    {
        let mut entries = store.entries.lock().unwrap();
        let mut count = 0;
        for key in &command[1..] {
            remove_expired(&mut entries, key);
            if name.eq_ignore_ascii_case(b"DEL") {
                if entries.remove(key).is_some() {
                    mark_modified(store, key);
                    count += 1;
                }
            } else if entries.contains_key(key) {
                count += 1;
            }
        }
        return Some(format!(":{count}\r\n").into_bytes());
    }
    if name.eq_ignore_ascii_case(b"RENAME") || name.eq_ignore_ascii_case(b"RENAMENX") {
        let mut entries = store.entries.lock().unwrap();
        let source = &command[1];
        let destination = &command[2];
        remove_expired(&mut entries, source);
        remove_expired(&mut entries, destination);
        if !entries.contains_key(source) {
            return Some(protocol::error("no such key"));
        }
        let nx = name.eq_ignore_ascii_case(b"RENAMENX");
        if source == destination || (nx && entries.contains_key(destination)) {
            return Some(if nx {
                b":0\r\n".to_vec()
            } else {
                b"+OK\r\n".to_vec()
            });
        }
        let entry = entries.remove(source).unwrap();
        entries.insert(destination.clone(), entry);
        mark_modified(store, source);
        mark_modified(store, destination);
        store.changed.notify_all();
        return Some(if nx {
            b":1\r\n".to_vec()
        } else {
            b"+OK\r\n".to_vec()
        });
    }
    if name.eq_ignore_ascii_case(b"COPY") {
        if command[3..]
            .iter()
            .any(|option| !option.eq_ignore_ascii_case(b"REPLACE"))
        {
            return Some(protocol::error("syntax error"));
        }
        let mut entries = store.entries.lock().unwrap();
        let source = &command[1];
        let destination = &command[2];
        remove_expired(&mut entries, source);
        remove_expired(&mut entries, destination);
        if source == destination {
            return Some(protocol::error(
                "source and destination objects are the same",
            ));
        }
        if command.len() == 3 && entries.contains_key(destination) {
            return Some(b":0\r\n".to_vec());
        }
        let Some(entry) = entries.get(source).cloned() else {
            return Some(b":0\r\n".to_vec());
        };
        entries.insert(destination.clone(), entry);
        mark_modified(store, destination);
        store.changed.notify_all();
        return Some(b":1\r\n".to_vec());
    }
    if [b"TTL".as_slice(), b"PTTL", b"EXPIRETIME", b"PEXPIRETIME"]
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
    {
        let mut entries = store.entries.lock().unwrap();
        remove_expired(&mut entries, &command[1]);
        let value = match entries.get(&command[1]) {
            None => -2,
            Some(entry) => match entry.expires_at {
                None => -1,
                Some(deadline) => {
                    if name.eq_ignore_ascii_case(b"PEXPIRETIME") {
                        deadline.unix_ms
                    } else if name.eq_ignore_ascii_case(b"EXPIRETIME") {
                        deadline.unix_ms / 1000 + i64::from(deadline.unix_ms % 1000 >= 500)
                    } else {
                        let milliseconds = deadline.remaining_ms_at(Instant::now());
                        if name.eq_ignore_ascii_case(b"PTTL") {
                            milliseconds as i64
                        } else {
                            ((milliseconds + 500) / 1000) as i64
                        }
                    }
                }
            },
        };
        return Some(format!(":{value}\r\n").into_bytes());
    }
    if name.eq_ignore_ascii_case(b"PERSIST") {
        let mut entries = store.entries.lock().unwrap();
        remove_expired(&mut entries, &command[1]);
        let changed = entries
            .get_mut(&command[1])
            .is_some_and(|entry| entry.expires_at.take().is_some());
        return Some(if changed {
            b":1\r\n".to_vec()
        } else {
            b":0\r\n".to_vec()
        });
    }
    let (milliseconds, absolute_unix, conditions) = match expiry_arguments(command) {
        Ok(arguments) => arguments,
        Err(error) => return Some(error),
    };
    let now = Instant::now();
    let deadline = if milliseconds <= 0 {
        now
    } else {
        match now.checked_add(Duration::from_millis(milliseconds as u64)) {
            Some(deadline) => deadline,
            None => return Some(protocol::error("invalid expire time")),
        }
    };
    let mut entries = store.entries.lock().unwrap();
    remove_expired(&mut entries, &command[1]);
    let Some(entry) = entries.get_mut(&command[1]) else {
        return Some(b":0\r\n".to_vec());
    };
    let old = entry.expires_at;
    let skipped = (conditions.absent && old.is_some())
        || (conditions.present && old.is_none())
        || (conditions.longer && old.is_none_or(|previous| deadline <= previous.at))
        || (conditions.shorter && old.is_some_and(|previous| deadline >= previous.at));
    if skipped {
        return Some(b":0\r\n".to_vec());
    }
    if milliseconds <= 0 {
        entries.remove(&command[1]);
    } else {
        entry.expires_at = Some(crate::Deadline {
            at: deadline,
            unix_ms: absolute_unix,
        });
    }
    Some(b":1\r\n".to_vec())
}
