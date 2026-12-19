// SPDX-License-Identifier: AGPL-3.0-only
use crate::{mark_modified, protocol, pubsub::glob_matches, remove_expired, Entry, Store, Value};
use std::borrow::Cow;
use std::collections::BTreeMap;
mod numeric;
use numeric::Number;

const MAX_REPLY: u64 = 1_000_000;

#[derive(Clone, Default)]
pub struct SparseArray {
    pub items: BTreeMap<u64, Vec<u8>>,
    // u64::MAX is the exhausted insertion cursor, never an occupied index.
    pub next: u64,
}

impl SparseArray {
    pub fn len(&self) -> u64 {
        self.items
            .last_key_value()
            .map_or(0, |(&index, _)| index + 1)
    }

    pub fn estimated_bytes(&self) -> usize {
        self.items.values().fold(32usize, |size, value| {
            size.saturating_add(48).saturating_add(value.len())
        })
    }

    fn ring_resize(&mut self, size: u64) {
        let length = self.len();
        if length == 0
            || length == size
            || (length < size && (self.next == 0 || self.next >= length))
        {
            return;
        }
        // Redis retains consecutive history immediately before the cursor.
        // A hole ends that history. Sparse resizing therefore visits at most
        // the occupied count plus one, even for a huge logical length.
        let mut cursor = if self.next == 0 { length } else { self.next };
        let mut recent = Vec::new();
        for _ in 0..size.min(length) {
            cursor = if cursor == 0 { length - 1 } else { cursor - 1 };
            let Some(value) = self.items.remove(&cursor) else {
                break;
            };
            recent.push(value);
        }
        self.items = recent
            .into_iter()
            .rev()
            .enumerate()
            .map(|(index, value)| (index as u64, value))
            .collect();
        self.next = self.items.len() as u64;
    }
}

pub(crate) fn arity(name: &[u8]) -> Option<i64> {
    Some(match name.to_ascii_uppercase().as_slice() {
        b"ARCOUNT" | b"ARLEN" | b"ARNEXT" => 2,
        b"ARGET" | b"ARSEEK" => 3,
        b"ARGETRANGE" => 4,
        b"ARDEL" | b"ARMGET" | b"ARINSERT" | b"ARLASTITEMS" => -3,
        b"ARSET" | b"ARMSET" | b"ARDELRANGE" | b"ARRING" | b"ARSCAN" => -4,
        b"AROP" => -5,
        b"ARGREP" => -6,
        b"ARINFO" => -2,
        _ => return None,
    })
}

pub fn valid_arity(command: &[Vec<u8>]) -> Option<bool> {
    arity(command.first()?).map(|arity| {
        if arity > 0 {
            command.len() == arity as usize
        } else {
            command.len() >= (-arity) as usize
        }
    })
}

pub fn is_mutating(command: &[Vec<u8>]) -> bool {
    matches!(
        command[0].to_ascii_uppercase().as_slice(),
        b"ARSET" | b"ARMSET" | b"ARDEL" | b"ARDELRANGE" | b"ARINSERT" | b"ARRING" | b"ARSEEK"
    )
}

fn number(value: u64) -> Vec<u8> {
    if value <= i64::MAX as u64 {
        format!(":{value}\r\n").into_bytes()
    } else {
        protocol::bulk(value.to_string().as_bytes())
    }
}

fn reply_array(values: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
    let values: Vec<_> = values.into_iter().collect();
    let mut reply = format!("*{}\r\n", values.len()).into_bytes();
    for value in values {
        reply.extend(value);
    }
    reply
}

fn value_reply(value: Option<&Vec<u8>>) -> Vec<u8> {
    value.map_or_else(|| b"$-1\r\n".to_vec(), |value| protocol::bulk(value))
}

fn unsigned(bytes: &[u8], error: &str) -> Result<u64, Vec<u8>> {
    if bytes.is_empty()
        || !bytes.iter().all(u8::is_ascii_digit)
        || (bytes.len() > 1 && bytes[0] == b'0')
    {
        return Err(protocol::error(error));
    }
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| protocol::error(error))
}

fn index(bytes: &[u8]) -> Result<u64, Vec<u8>> {
    unsigned(bytes, "invalid array index").and_then(|value| {
        if value == u64::MAX {
            Err(protocol::error("invalid array index"))
        } else {
            Ok(value)
        }
    })
}

fn pair(command: &[Vec<u8>]) -> Result<(u64, u64), Vec<u8>> {
    Ok((index(&command[2])?, index(&command[3])?))
}

fn positive_limit(bytes: &[u8]) -> Result<usize, Vec<u8>> {
    let count = protocol::parse_int(bytes)
        .ok_or_else(|| protocol::error("value is not an integer or out of range"))?;
    if count <= 0 {
        return Err(protocol::error("LIMIT must be positive"));
    }
    usize::try_from(count).map_err(|_| protocol::error("value is not an integer or out of range"))
}

enum Action {
    Set(Vec<(u64, Vec<u8>)>),
    Delete(Vec<(u64, u64)>),
    Insert(Vec<Vec<u8>>, Option<u64>),
    Seek(u64),
    Get(Vec<u64>),
    Length,
    Count,
    Next,
    Range(u64, u64),
    Scan(u64, u64, usize),
    Last(u64, bool),
    Op(u64, u64, Vec<u8>, Option<Vec<u8>>),
    Grep(u64, u64, Grep),
    Info(bool),
}

struct Grep {
    predicates: Vec<(Vec<u8>, Vec<u8>)>,
    any: bool,
    nocase: bool,
    values: bool,
    limit: usize,
}

fn syntax() -> Vec<u8> {
    protocol::error("syntax error")
}

fn parse(command: &[Vec<u8>]) -> Result<Action, Vec<u8>> {
    let name = command[0].to_ascii_uppercase();
    Ok(match name.as_slice() {
        b"ARSET" => {
            let start = index(&command[2])?;
            let count = (command.len() - 3) as u64;
            if start.checked_add(count).is_none() {
                return Err(protocol::error("array index overflow"));
            }
            Action::Set(
                command[3..]
                    .iter()
                    .enumerate()
                    .map(|(offset, value)| (start + offset as u64, value.clone()))
                    .collect(),
            )
        }
        b"ARMSET" => {
            if !command.len().is_multiple_of(2) {
                return Err(protocol::error(
                    "wrong number of arguments for 'armset' command",
                ));
            }
            let values = command[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| Ok((index(&pair[0])?, pair[1].clone())))
                .collect::<Result<_, Vec<u8>>>()?;
            Action::Set(values)
        }
        b"ARDEL" => Action::Delete(
            command[2..]
                .iter()
                .map(|value| index(value).map(|index| (index, index)))
                .collect::<Result<_, _>>()?,
        ),
        b"ARDELRANGE" => {
            if !command.len().is_multiple_of(2) {
                return Err(protocol::error(
                    "wrong number of arguments for 'ardelrange' command",
                ));
            }
            Action::Delete(
                command[2..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|values| Ok((index(&values[0])?, index(&values[1])?)))
                    .collect::<Result<_, Vec<u8>>>()?,
            )
        }
        b"ARSEEK" => Action::Seek(unsigned(&command[2], "invalid array index")?),
        b"ARINSERT" => Action::Insert(command[2..].to_vec(), None),
        b"ARRING" => {
            if protocol::parse_int(&command[2]).is_some_and(|size| size <= 0) {
                return Err(protocol::error("size must be positive"));
            }
            let size = unsigned(&command[2], "value is not an integer or out of range")?;
            Action::Insert(command[3..].to_vec(), Some(size))
        }
        b"ARGET" | b"ARMGET" => Action::Get(
            command[2..]
                .iter()
                .map(|value| index(value))
                .collect::<Result<_, _>>()?,
        ),
        b"ARLEN" => Action::Length,
        b"ARCOUNT" => Action::Count,
        b"ARNEXT" => Action::Next,
        b"ARGETRANGE" => {
            let (start, end) = pair(command)?;
            if start.abs_diff(end) >= MAX_REPLY {
                return Err(protocol::error("range exceeds maximum of 1000000 items"));
            }
            Action::Range(start, end)
        }
        b"ARSCAN" => {
            let (start, end) = pair(command)?;
            let limit = match command.len() {
                4 => usize::MAX,
                6 if command[4].eq_ignore_ascii_case(b"LIMIT") => positive_limit(&command[5])?,
                6 => return Err(syntax()),
                _ => {
                    return Err(protocol::error(
                        "wrong number of arguments for 'arscan' command",
                    ))
                }
            };
            Action::Scan(start, end, limit)
        }
        b"ARLASTITEMS" => {
            let count =
                protocol::parse_int(&command[2]).ok_or_else(|| protocol::error("invalid COUNT"))?;
            let reverse = command.len() == 4 && command[3].eq_ignore_ascii_case(b"REV");
            if command.len() > 4 || (command.len() == 4 && !reverse) {
                return Err(syntax());
            }
            Action::Last(count.max(0) as u64, reverse)
        }
        b"AROP" => {
            let (start, end) = pair(command)?;
            let op = command[4].to_ascii_uppercase();
            if ![
                b"SUM".as_slice(),
                b"MIN",
                b"MAX",
                b"AND",
                b"OR",
                b"XOR",
                b"MATCH",
                b"USED",
            ]
            .contains(&op.as_slice())
            {
                return Err(protocol::error("unknown operation"));
            }
            if op == b"MATCH" && command.len() == 5 {
                return Err(protocol::error("MATCH requires a value argument"));
            }
            if command.len() != if op == b"MATCH" { 6 } else { 5 } {
                return Err(protocol::error(
                    "wrong number of arguments for 'arop' command",
                ));
            }
            Action::Op(start, end, op, command.get(5).cloned())
        }
        b"ARGREP" => {
            let (start, end) = pair(command)?;
            let mut options = Grep {
                predicates: Vec::new(),
                any: false,
                nocase: false,
                values: false,
                limit: usize::MAX,
            };
            let mut at = 4;
            while at < command.len() {
                let token = command[at].to_ascii_uppercase();
                match token.as_slice() {
                    b"EXACT" | b"MATCH" | b"GLOB" => {
                        options
                            .predicates
                            .push((token, command.get(at + 1).ok_or_else(syntax)?.clone()));
                        at += 2;
                    }
                    b"RE" => return Err(protocol::error("ARGREP RE is not supported by ReRu")),
                    b"AND" => {
                        options.any = false;
                        at += 1;
                    }
                    b"OR" => {
                        options.any = true;
                        at += 1;
                    }
                    b"NOCASE" => {
                        options.nocase = true;
                        at += 1;
                    }
                    b"WITHVALUES" => {
                        options.values = true;
                        at += 1;
                    }
                    b"LIMIT" => {
                        options.limit = positive_limit(command.get(at + 1).ok_or_else(syntax)?)?;
                        at += 2;
                    }
                    _ => return Err(syntax()),
                }
            }
            if options.predicates.is_empty() {
                return Err(syntax());
            }
            Action::Grep(start, end, options)
        }
        b"ARINFO" => {
            let full = command.len() == 3 && command[2].eq_ignore_ascii_case(b"FULL");
            if command.len() > 3 || command.len() == 3 && !full {
                return Err(syntax());
            }
            Action::Info(full)
        }
        _ => unreachable!(),
    })
}

fn visit(
    array: &SparseArray,
    start: u64,
    end: u64,
) -> Box<dyn Iterator<Item = (&u64, &Vec<u8>)> + '_> {
    let range = array.items.range(start.min(end)..=start.max(end));
    if start <= end {
        Box::new(range)
    } else {
        Box::new(range.rev())
    }
}

fn aggregate(
    array: &SparseArray,
    start: u64,
    end: u64,
    op: &[u8],
    operand: Option<&[u8]>,
) -> Vec<u8> {
    let mut count = 0u64;
    let mut sum = Number::zero();
    let mut min = Number::Infinity(false);
    let mut max = Number::Infinity(true);
    let mut bits = None;
    for (_, value) in visit(array, start, end) {
        if op == b"USED" || op == b"MATCH" {
            count += u64::from(op == b"USED" || Some(value.as_slice()) == operand);
            continue;
        }
        let Some(parsed) = Number::parse(value) else {
            continue;
        };
        if matches!(op, b"AND" | b"OR" | b"XOR") {
            if let Some(number) = parsed.integer() {
                bits = Some(match (bits, op) {
                    (Some(old), b"AND") => old & number,
                    (Some(old), b"OR") => old | number,
                    (Some(old), b"XOR") => old ^ number,
                    _ => number,
                });
            }
        } else {
            sum = if count == 0 { parsed } else { sum.add(parsed) };
            count += 1;
            if parsed.compare(min).is_lt() {
                min = parsed;
            }
            if parsed.compare(max).is_gt() {
                max = parsed;
            }
        }
    }
    if op == b"USED" || op == b"MATCH" {
        return number(count);
    }
    if matches!(op, b"AND" | b"OR" | b"XOR") {
        return bits.map_or_else(
            || b"$-1\r\n".to_vec(),
            |value| format!(":{value}\r\n").into_bytes(),
        );
    }
    if count == 0 {
        return b"$-1\r\n".to_vec();
    }
    protocol::bulk(
        &match op {
            b"MIN" => min,
            b"MAX" => max,
            _ => sum,
        }
        .text(),
    )
}

fn read(action: Action, array: &SparseArray, exists: bool, single: bool) -> Vec<u8> {
    match action {
        Action::Get(indices) => {
            if single {
                value_reply(array.items.get(&indices[0]))
            } else {
                reply_array(
                    indices
                        .iter()
                        .map(|index| value_reply(array.items.get(index))),
                )
            }
        }
        Action::Length => number(array.len()),
        Action::Count => number(array.items.len() as u64),
        Action::Next => {
            if array.next == u64::MAX {
                b"$-1\r\n".to_vec()
            } else {
                number(array.next)
            }
        }
        Action::Range(start, end) => {
            let values = (0..=start.abs_diff(end)).map(|offset| {
                let index = if start <= end {
                    start + offset
                } else {
                    start - offset
                };
                value_reply(array.items.get(&index))
            });
            reply_array(values)
        }
        Action::Scan(start, end, limit) => reply_array(
            visit(array, start, end)
                .take(limit)
                .map(|(&index, value)| reply_array([number(index), protocol::bulk(value)])),
        ),
        Action::Last(count, reverse) => {
            let count = count.min(array.items.len() as u64);
            if count > MAX_REPLY {
                return protocol::error("range too large");
            }
            let length = array.len();
            if length == 0 {
                return b"*0\r\n".to_vec();
            }
            let cursor = if array.next == 0 { length } else { array.next };
            let values = (0..count).map(|offset| {
                let offset = if reverse { offset } else { count - 1 - offset };
                let index = if offset < cursor {
                    cursor - offset - 1
                } else {
                    length - 1 - (offset - cursor)
                };
                value_reply(array.items.get(&index))
            });
            reply_array(values)
        }
        Action::Op(start, end, op, operand) => {
            aggregate(array, start, end, &op, operand.as_deref())
        }
        Action::Grep(start, end, options) => {
            let matches = visit(array, start, end)
                .filter(|(_, value)| {
                    let value: Cow<'_, [u8]> = if options.nocase {
                        Cow::Owned(value.to_ascii_lowercase())
                    } else {
                        Cow::Borrowed(value.as_slice())
                    };
                    let check = |(kind, pattern): &(Vec<u8>, Vec<u8>)| {
                        let pattern: Cow<'_, [u8]> = if options.nocase {
                            Cow::Owned(pattern.to_ascii_lowercase())
                        } else {
                            Cow::Borrowed(pattern)
                        };
                        match kind.as_slice() {
                            b"EXACT" => value == pattern,
                            b"MATCH" => {
                                pattern.is_empty()
                                    || value
                                        .windows(pattern.len())
                                        .any(|part| part == pattern.as_ref())
                            }
                            _ => glob_matches(&pattern, &value),
                        }
                    };
                    if options.any {
                        options.predicates.iter().any(check)
                    } else {
                        options.predicates.iter().all(check)
                    }
                })
                .take(options.limit)
                .map(|(&index, value)| {
                    if options.values {
                        reply_array([number(index), protocol::bulk(value)])
                    } else {
                        number(index)
                    }
                });
            reply_array(matches)
        }
        Action::Info(full) => {
            if !exists {
                return protocol::error("no such key");
            }
            if full {
                return protocol::error("ARINFO FULL is not supported by ReRu");
            }
            // Report allocation statistics for this sparse representation.
            reply_array([
                protocol::bulk(b"count"),
                number(array.items.len() as u64),
                protocol::bulk(b"len"),
                number(array.len()),
                protocol::bulk(b"next-insert-index"),
                number(if array.next == u64::MAX {
                    0
                } else {
                    array.next
                }),
                protocol::bulk(b"slices"),
                number(array.items.len() as u64),
                protocol::bulk(b"directory-size"),
                number(array.items.len() as u64),
                protocol::bulk(b"super-dir-entries"),
                number(0),
                protocol::bulk(b"slice-size"),
                number(1),
            ])
        }
        _ => unreachable!(),
    }
}

pub fn execute(command: &[Vec<u8>], store: &Store) -> Option<Vec<u8>> {
    valid_arity(command)?;
    Some(execute_inner(command, store))
}

fn execute_inner(command: &[Vec<u8>], store: &Store) -> Vec<u8> {
    if valid_arity(command) == Some(false) {
        return protocol::error(&format!(
            "wrong number of arguments for '{}' command",
            String::from_utf8_lossy(&command[0]).to_ascii_lowercase()
        ));
    }
    let action = match parse(command) {
        Ok(action) => action,
        Err(reply) => return reply,
    };
    let key = &command[1];
    let mut entries = store.entries.lock().unwrap();
    remove_expired(&mut entries, key);
    let current = match entries.get(key).map(|entry| &entry.value) {
        Some(Value::Array(array)) => Some(array),
        Some(_) => {
            return b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                .to_vec()
        }
        None => None,
    };
    if !is_mutating(command) {
        return read(
            action,
            current.unwrap_or(&SparseArray::default()),
            current.is_some(),
            command[0].eq_ignore_ascii_case(b"ARGET"),
        );
    }
    if current.is_none() && matches!(action, Action::Seek(_) | Action::Delete(_)) {
        return number(0);
    }
    if let Action::Insert(values, None) = &action {
        if current
            .map_or(0, |array| array.next)
            .checked_add(values.len() as u64)
            .is_none()
        {
            return protocol::error("insert index overflow");
        }
    }
    let entry = entries.get_or_insert_with(key.clone(), || Entry {
        value: Value::Array(SparseArray::default()),
        expires_at: None,
    });
    let Value::Array(array) = &mut entry.value else {
        unreachable!()
    };
    let mut modified = true;
    let response = match action {
        Action::Set(values) => {
            let mut added = 0;
            for (index, value) in values {
                added += u64::from(array.items.insert(index, value).is_none());
            }
            number(added)
        }
        Action::Delete(ranges) => {
            let before = array.items.len();
            for (start, end) in ranges {
                array
                    .items
                    .retain(|&index, _| index < start.min(end) || index > start.max(end));
            }
            modified = before != array.items.len();
            number((before - array.items.len()) as u64)
        }
        Action::Seek(index) => {
            array.next = index;
            number(1)
        }
        Action::Insert(values, size) => {
            if let Some(size) = size {
                array.ring_resize(size);
                array.next %= size;
            }
            let mut last = array.next;
            for value in values {
                if let Some(size) = size {
                    array.next %= size;
                }
                last = array.next;
                array.items.insert(last, value);
                array.next = last + 1;
            }
            number(last)
        }
        _ => unreachable!(),
    };
    if modified {
        if array.items.is_empty() {
            entries.remove(key);
        }
        mark_modified(store, key);
    }
    response
}
