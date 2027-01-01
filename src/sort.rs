// SPDX-License-Identifier: AGPL-3.0-only
//! `SORT` and `SORT_RO` for lists, sets and sorted sets.
use crate::cluster::{hash_tag, key_slot};
use crate::eviction::Eviction;
use crate::stream_groups::cstr_eq;
use crate::{
    execute_checked, mark_modified, protocol, remove_expired, run_checked, ClientWatches, Dataset,
    Entry, Store, Value,
};
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
enum Command {
    Sort,
    SortRo,
}

fn parse(name: &[u8]) -> Option<Command> {
    if name.eq_ignore_ascii_case(b"SORT") {
        Some(Command::Sort)
    } else if name.eq_ignore_ascii_case(b"SORT_RO") {
        Some(Command::SortRo)
    } else {
        None
    }
}

pub fn valid_arity(command: &[Vec<u8>]) -> Option<bool> {
    parse(&command[0]).map(|_| command.len() >= 2)
}

/// Redis flags SORT as a write even without STORE, so a replica refuses it.
/// SORT_RO is the form that runs there.
pub fn is_mutating(command: &[Vec<u8>]) -> bool {
    parse(&command[0]) == Some(Command::Sort)
}

/// Where the STORE key is, for Cluster routing and access tracking. Operands
/// are skipped, so a value that spells STORE is not taken for the option.
pub(crate) fn store_key_index(command: &[Vec<u8>]) -> Option<usize> {
    if !is_mutating(command) {
        return None;
    }
    let mut destination = None;
    let mut at = 2;
    while let Some(argument) = command.get(at) {
        if cstr_eq(argument, b"STORE") {
            destination = Some(at + 1);
            at += 2;
        } else if cstr_eq(argument, b"BY") || cstr_eq(argument, b"GET") {
            at += 2;
        } else if cstr_eq(argument, b"LIMIT") {
            at += 3;
        } else {
            at += 1;
        }
    }
    destination.filter(|index| *index < command.len())
}

fn wrong_type() -> Vec<u8> {
    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n".to_vec()
}

/// The bytes that C code sees: a zero byte ends the string.
fn c_string(bytes: &[u8]) -> &[u8] {
    bytes.split(|byte| *byte == 0).next().unwrap_or(b"")
}

/// A key for every element: the element takes the place of the first `*`. With
/// `->field` behind it, the key is a hash and the value is that field.
struct Pattern<'a> {
    before: &'a [u8],
    after: &'a [u8],
    field: Option<&'a [u8]>,
}

impl<'a> Pattern<'a> {
    /// `None` for a pattern without a `*`, which is never looked up. Like the
    /// name of an option, a pattern is searched up to its first zero byte.
    fn parse(pattern: &'a [u8]) -> Option<Self> {
        let text = c_string(pattern);
        let star = text.iter().position(|byte| *byte == b'*')?;
        let after = &pattern[star + 1..];
        // Three bytes, because an arrow with nothing behind it is part of the key.
        let arrow = text[star + 1..]
            .windows(3)
            .position(|bytes| bytes.starts_with(b"->"));
        let (after, field) = match arrow {
            Some(at) => (&after[..at], Some(&after[at + 2..])),
            None => (after, None),
        };
        Some(Self {
            before: &pattern[..star],
            after,
            field,
        })
    }

    /// The Cluster slot of all its keys. Only a hash tag in front of the `*`
    /// keeps them in the same one.
    fn slot(&self) -> Option<u16> {
        hash_tag(self.before).map(key_slot)
    }
}

/// What GET asks for: the element itself (`#`) or the value a pattern names,
/// which is always a nil without a `*`.
enum Get<'a> {
    Element,
    Value(Option<Pattern<'a>>),
}

#[derive(Default)]
struct Options<'a> {
    alpha: bool,
    descending: bool,
    limit: Option<(i64, i64)>,
    destination: Option<&'a [u8]>,
    by: Option<Pattern<'a>>,
    /// BY without a `*`: the elements stay in the order of their key.
    unsorted: bool,
    get: Vec<Get<'a>>,
}

impl Options<'_> {
    /// The part of the sorted order to keep. A negative offset starts at the
    /// first element and a negative count means "all", both matching Redis.
    fn window(&self, len: usize) -> Range<usize> {
        let (offset, count) = self.limit.unwrap_or((0, -1));
        let start = usize::try_from(offset.max(0)).unwrap_or(len).min(len);
        let count = usize::try_from(count).unwrap_or(len);
        start..start.saturating_add(count).min(len)
    }

    /// Which elements LIMIT leaves is only known after sorting them, so that is
    /// when their values are read.
    fn gets_after_sorting(&self) -> bool {
        self.limit.is_some() && !self.unsorted
    }

    /// Whether command_gate has to be held to the end. Values that are read
    /// after sorting must be from the same moment as the order. And STORE must
    /// not write a result that is older than one of the weights or values in it,
    /// and those are too many to watch.
    fn needs_gate(&self) -> bool {
        let reads_values = self
            .get
            .iter()
            .any(|get| matches!(get, Get::Value(Some(_))));
        if self.destination.is_some() {
            reads_values || self.by.is_some()
        } else {
            reads_values && self.gets_after_sorting()
        }
    }
}

fn parse_integer(bytes: &[u8]) -> Result<i64, Vec<u8>> {
    protocol::parse_int(bytes)
        .ok_or_else(|| protocol::error("value is not an integer or out of range"))
}

fn other_slot(option: &str) -> Vec<u8> {
    protocol::error(&format!(
        "{option} option of SORT denied in Cluster mode when keys formed by the pattern may be in different slots."
    ))
}

/// Read the options from left to right: the first bad one is the error, and
/// the last of a repeated one counts.
fn parse_options<'a>(
    kind: Command,
    key: &[u8],
    mut arguments: &'a [Vec<u8>],
    store: &Store,
) -> Result<Options<'a>, Vec<u8>> {
    let mut options = Options::default();
    // In Cluster mode, the only slot a pattern may name keys in.
    let slot = store.cluster.as_ref().map(|_| key_slot(key));
    while let Some((option, rest)) = arguments.split_first() {
        arguments = if cstr_eq(option, b"ASC") {
            options.descending = false;
            rest
        } else if cstr_eq(option, b"DESC") {
            options.descending = true;
            rest
        } else if cstr_eq(option, b"ALPHA") {
            options.alpha = true;
            rest
        } else {
            match rest {
                [offset, count, rest @ ..] if cstr_eq(option, b"LIMIT") => {
                    options.limit = Some((parse_integer(offset)?, parse_integer(count)?));
                    rest
                }
                [destination, rest @ ..] if cstr_eq(option, b"STORE") && kind == Command::Sort => {
                    options.destination = Some(destination);
                    rest
                }
                [pattern, rest @ ..] if cstr_eq(option, b"BY") => {
                    options.by = Pattern::parse(pattern);
                    match &options.by {
                        Some(by) if slot.is_some() && by.slot() != slot => {
                            return Err(other_slot("BY"))
                        }
                        Some(_) => {}
                        None => options.unsorted = true,
                    }
                    rest
                }
                [pattern, rest @ ..] if cstr_eq(option, b"GET") => {
                    options.get.push(if cstr_eq(pattern, b"#") {
                        Get::Element
                    } else {
                        let value = Pattern::parse(pattern);
                        let named = match &value {
                            Some(value) => value.slot(),
                            None => Some(key_slot(pattern)),
                        };
                        if slot.is_some() && named != slot {
                            return Err(other_slot("GET"));
                        }
                        Get::Value(value)
                    });
                    rest
                }
                _ => return Err(protocol::error("syntax error")),
            }
        };
    }
    // Here the last one does not count: a BY without a `*` wins over any other.
    if options.unsorted {
        options.by = None;
    }
    Ok(options)
}

/// A number the way Redis reads it for SORT: decimal, hexadecimal or an
/// infinity, with an optional sign and nothing around it.
fn parse_number(bytes: &[u8]) -> Option<f64> {
    let text = std::str::from_utf8(bytes).ok()?;
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let hexadecimal = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"));
    let number = if let Some(digits) = hexadecimal {
        let magnitude = parse_hexadecimal(digits)?;
        if text.starts_with('-') {
            -magnitude
        } else {
            magnitude
        }
    } else {
        let number = text.parse::<f64>().ok().filter(|number| !number.is_nan())?;
        let at_limit = number == 0.0 || number.is_infinite();
        if at_limit && !accepted_at_limit(unsigned) {
            return None;
        }
        number
    };
    // -0 equals 0, and like any other tie their bytes decide.
    Some(if number == 0.0 { 0.0 } else { number })
}

/// Rust reads a decimal that an f64 cannot hold as zero or infinity. Redis
/// refuses it, unless it is at most 19 digits times a power of ten from -342
/// to 308: `1e309` is an error there and `9e308` is infinity.
fn accepted_at_limit(text: &str) -> bool {
    let (digits, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let fraction = digits.split_once('.').map_or(0, |(_, digits)| digits.len());
    let significant = digits
        .bytes()
        .filter(u8::is_ascii_digit)
        .skip_while(|digit| *digit == b'0')
        .count();
    // Without a digit from 1 to 9 this is a plain zero or "inf".
    significant == 0
        || significant <= 19
            && exponent.parse::<i64>().is_ok_and(|exponent| {
                (-342..=308).contains(&exponent.saturating_sub(fraction as i64))
            })
}

/// Hexadecimal digits such as `1.8p3`, which Rust has no parser for. Redis
/// refuses every value here that an f64 cannot hold.
fn parse_hexadecimal(text: &str) -> Option<f64> {
    let (digits, exponent) = match text.split_once(['p', 'P']) {
        Some((digits, exponent)) => (digits, exponent.parse::<i64>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    let mut significand = 0u64;
    let mut power = exponent.checked_sub(4 * fraction.len() as i64)?;
    for digit in whole.chars().chain(fraction.chars()) {
        let digit = u64::from(digit.to_digit(16)?);
        if significand >> 60 == 0 {
            significand = (significand << 4) | digit;
        } else {
            // Past 64 bits a digit can only decide which way to round.
            significand |= u64::from(digit != 0);
            power = power.checked_add(4)?;
        }
    }
    if significand == 0 {
        return Some(0.0);
    }
    // Two factors, because 2^power alone may be outside the range of an f64.
    let power = power.clamp(-2000, 2000) as i32;
    let half = power / 2;
    let number = significand as f64 * 2f64.powi(half) * 2f64.powi(power - half);
    (number != 0.0 && number.is_finite()).then_some(number)
}

/// Reads the keys that patterns name, as they are at one moment.
struct Lookup<'a> {
    entries: &'a Dataset,
    now: Instant,
    /// Only set when eviction has to know about reads.
    eviction: Option<&'a Eviction>,
    key: Vec<u8>,
}

impl<'a> Lookup<'a> {
    fn new(entries: &'a Dataset, now: Instant, store: &'a Store) -> Self {
        let eviction = &store.eviction;
        Self {
            entries,
            now,
            eviction: eviction.tracks_access().then_some(eviction),
            key: Vec::new(),
        }
    }

    /// Anything but a string, or a hash for a pattern with a field, counts as
    /// missing.
    fn get(&mut self, pattern: &Pattern<'_>, element: &[u8]) -> Option<&'a Vec<u8>> {
        self.key.clear();
        self.key.extend_from_slice(pattern.before);
        self.key.extend_from_slice(element);
        self.key.extend_from_slice(pattern.after);
        let entry = self
            .entries
            .get(&self.key)
            .filter(|entry| entry.is_live_at(self.now))?;
        if let Some(eviction) = self.eviction {
            eviction.record_access(&self.key, self.now);
        }
        match (&entry.value, pattern.field) {
            (Value::String(value), None) => Some(value),
            (Value::Hash(hash), Some(field)) => hash
                .get(field)
                .filter(|_| hash.deadline(field).is_none_or(|at| at > self.now)),
            _ => None,
        }
    }
}

/// The elements of a key, whether it is a list, and what BY found for them.
/// Only a list has an order of its own for elements that tie.
struct Elements {
    values: Vec<Vec<u8>>,
    is_list: bool,
    weights: Weights,
}

/// What to sort by, one weight per element.
enum Weights {
    /// There is no BY, so the element itself.
    Element,
    Numbers(Vec<f64>),
    /// With ALPHA. A missing string comes before an empty one.
    Strings(Vec<Option<Vec<u8>>>),
}

fn not_a_number() -> Vec<u8> {
    protocol::error("One or more scores can't be converted into double")
}

/// Copy the elements. Without sorting, those that LIMIT leaves out are not
/// needed, and the others are put in their final order.
fn copy_elements<'e>(
    elements: impl DoubleEndedIterator<Item = &'e Vec<u8>>,
    len: usize,
    options: &Options<'_>,
) -> Vec<Vec<u8>> {
    if !options.unsorted {
        return elements.cloned().collect();
    }
    let window = options.window(len);
    let (skip, take) = (window.start, window.len());
    if options.descending {
        elements.rev().skip(skip).take(take).cloned().collect()
    } else {
        elements.skip(skip).take(take).cloned().collect()
    }
}

fn read_elements(
    key: &[u8],
    options: &Options<'_>,
    lookup: &mut Lookup<'_>,
) -> Result<Elements, Vec<u8>> {
    let mut is_list = false;
    let values = match lookup.entries.get(key).map(|entry| &entry.value) {
        Some(Value::List(items)) => {
            is_list = true;
            copy_elements(items.iter(), items.len(), options)
        }
        Some(Value::Set(members)) => {
            let mut members: Vec<_> = members.iter().collect();
            // Redis has a fixed order for an unsorted set only with STORE, and
            // it is this one.
            if options.unsorted {
                members.sort_unstable();
            }
            copy_elements(members.iter().copied(), members.len(), options)
        }
        Some(Value::SortedSet(members)) => {
            let ordered = members.entries().map(|(member, _)| member);
            copy_elements(ordered, members.len(), options)
        }
        Some(_) => return Err(wrong_type()),
        None => Vec::new(),
    };
    let weights = match &options.by {
        None => Weights::Element,
        Some(pattern) if options.alpha => {
            let compared = |weight: &Vec<u8>| match options.destination {
                Some(_) => weight.clone(),
                None => c_string(weight).to_vec(),
            };
            let found = values
                .iter()
                .map(|element| lookup.get(pattern, element).map(compared));
            Weights::Strings(found.collect())
        }
        Some(pattern) => {
            let found = values
                .iter()
                .map(|element| match lookup.get(pattern, element) {
                    Some(weight) => parse_number(weight).ok_or_else(not_a_number),
                    None => Ok(0.0),
                });
            Weights::Numbers(found.collect::<Result<_, _>>()?)
        }
    };
    Ok(Elements {
        values,
        is_list,
        weights,
    })
}

/// What GET asks for, one row per element.
fn read_values<'e>(
    elements: impl Iterator<Item = &'e Vec<u8>>,
    options: &Options<'_>,
    lookup: &mut Lookup<'_>,
) -> Vec<Option<Vec<u8>>> {
    let mut values = Vec::new();
    for element in elements {
        values.extend(options.get.iter().map(|get| match get {
            Get::Element => Some(element.clone()),
            Get::Value(None) => None,
            Get::Value(Some(pattern)) => lookup.get(pattern, element).cloned(),
        }));
    }
    values
}

struct Item {
    number: f64,
    /// How many leading bytes of the value are compared.
    compared: usize,
    position: usize,
    value: Vec<u8>,
}

/// Put the elements in their final order, without those that LIMIT leaves out.
fn sort(elements: Elements, options: &Options<'_>) -> Result<Vec<Item>, Vec<u8>> {
    let Elements {
        values,
        is_list,
        weights,
    } = elements;
    let mut items = Vec::with_capacity(values.len());
    for (position, value) in values.into_iter().enumerate() {
        let number = match &weights {
            Weights::Numbers(numbers) => numbers[position],
            Weights::Element if !options.alpha && !options.unsorted => {
                parse_number(&value).ok_or_else(not_a_number)?
            }
            _ => 0.0,
        };
        // Without STORE, Redis compares ALPHA strings as C strings: a NUL ends
        // the comparison and ties stay in the order of the list. Ties of the
        // strings that BY finds always do. In a set or sorted set neither has a
        // fixed order there, so here all bytes of the element count.
        let compared = match &weights {
            Weights::Strings(_) if is_list => 0,
            Weights::Element if options.alpha && options.destination.is_none() && is_list => {
                c_string(&value).len()
            }
            _ => value.len(),
        };
        items.push(Item {
            number,
            compared,
            position,
            value,
        });
    }
    if options.unsorted {
        return Ok(items);
    }
    let compare_bytes =
        |left: &Item, right: &Item| left.value[..left.compared].cmp(&right.value[..right.compared]);
    Ok(match &weights {
        Weights::Strings(strings) => select(items, options, |left, right| {
            strings[left.position]
                .cmp(&strings[right.position])
                .then_with(|| compare_bytes(left, right))
        }),
        _ => select(items, options, |left, right| {
            left.number
                .total_cmp(&right.number)
                .then_with(|| compare_bytes(left, right))
        }),
    })
}

/// Sort by `compare` and DESC, and keep what LIMIT selects.
fn select(
    mut items: Vec<Item>,
    options: &Options<'_>,
    compare: impl Fn(&Item, &Item) -> Ordering,
) -> Vec<Item> {
    let compare = |left: &Item, right: &Item| {
        let order = compare(left, right);
        let order = if options.descending {
            order.reverse()
        } else {
            order
        };
        order.then(left.position.cmp(&right.position))
    };
    let window = options.window(items.len());
    if window.is_empty() {
        return Vec::new();
    }
    // Split off what LIMIT leaves out before sorting, so that a few elements
    // of a large key stay cheap.
    if window.end < items.len() {
        items.select_nth_unstable_by(window.end, compare);
        items.truncate(window.end);
    }
    if window.start > 0 {
        items.select_nth_unstable_by(window.start, compare);
        items.drain(..window.start);
    }
    items.sort_unstable_by(compare);
    items
}

/// Read and sort. The result is in its final order, with `None` for a nil. The
/// caller holds command_gate, or passes it in to have it released for the sort.
fn read_and_sort(
    key: &[u8],
    options: &Options<'_>,
    store: &Store,
    gate: Option<MutexGuard<'_, ()>>,
) -> Result<Vec<Option<Vec<u8>>>, Vec<u8>> {
    let mut entries = store.entries.lock().unwrap();
    remove_expired(&mut entries, key);
    let now = Instant::now();
    let mut lookup = Lookup::new(&entries, now, store);
    let elements = read_elements(key, options, &mut lookup)?;
    let mut values = if options.gets_after_sorting() {
        Vec::new()
    } else {
        read_values(elements.values.iter(), options, &mut lookup)
    };
    drop(entries);
    drop(gate);
    let sorted = sort(elements, options)?;
    if options.get.is_empty() {
        return Ok(sorted.into_iter().map(|item| Some(item.value)).collect());
    }
    if options.gets_after_sorting() {
        // If a pattern reads other keys here, the caller still holds the gate.
        let entries = store.entries.lock().unwrap();
        let mut lookup = Lookup::new(&entries, now, store);
        let elements = sorted.iter().map(|item| &item.value);
        return Ok(read_values(elements, options, &mut lookup));
    }
    let columns = options.get.len();
    let cells = sorted
        .iter()
        .flat_map(|item| item.position * columns..(item.position + 1) * columns);
    Ok(cells.map(|cell| values[cell].take()).collect())
}

fn reply(values: &[Option<Vec<u8>>]) -> Vec<u8> {
    let mut reply = format!("*{}\r\n", values.len()).into_bytes();
    for value in values {
        match value {
            Some(value) => reply.extend(protocol::bulk(value)),
            None => reply.extend(b"$-1\r\n"),
        }
    }
    reply
}

/// A list has no nil, so STORE writes an empty string for it.
fn without_nils(values: Vec<Option<Vec<u8>>>) -> Vec<Vec<u8>> {
    values.into_iter().map(Option::unwrap_or_default).collect()
}

fn store_list(destination: &[u8], list: Vec<Vec<u8>>, store: &Store) -> Vec<u8> {
    let count = list.len();
    let mut entries = store.entries.lock().unwrap();
    remove_expired(&mut entries, destination);
    if count == 0 {
        if entries.remove(destination).is_some() {
            mark_modified(store, destination);
        }
    } else {
        entries.insert(
            destination.to_vec(),
            Entry {
                value: Value::List(list.into()),
                expires_at: None,
            },
        );
        mark_modified(store, destination);
    }
    format!(":{count}\r\n").into_bytes()
}

fn run(kind: Command, command: &[Vec<u8>], store: &Store) -> Result<Vec<u8>, Vec<u8>> {
    let options = parse_options(kind, &command[1], &command[2..], store)?;
    let values = read_and_sort(&command[1], &options, store, None)?;
    Ok(match options.destination {
        Some(destination) => store_list(destination, without_nils(values), store),
        None => reply(&values),
    })
}

/// The whole command in one go, for a caller that holds command_gate.
pub fn execute(command: &[Vec<u8>], store: &Store) -> Option<Vec<u8>> {
    let kind = parse(&command[0])?;
    if valid_arity(command) == Some(false) {
        return Some(protocol::error(&format!(
            "wrong number of arguments for '{}' command",
            String::from_utf8_lossy(&command[0]).to_ascii_lowercase()
        )));
    }
    Some(run(kind, command, store).unwrap_or_else(|error| error))
}

/// A SORT with its elements already in order. See `prepare`.
pub struct Prepared<'a> {
    /// Time spent on it so far, without the wait for command_gate.
    pub elapsed: Duration,
    outcome: Outcome<'a>,
}

enum Outcome<'a> {
    Reply(Vec<u8>),
    Store {
        destination: &'a [u8],
        list: Vec<Vec<u8>>,
        source: ClientWatches,
    },
}

/// Do the slow part of a SORT before its turn under command_gate: take the
/// gate only to copy what it needs, and sort that while other clients go on.
/// `None` leaves the command to `execute`: it has a wrong argument, or has to
/// hold the gate all the time.
pub fn prepare<'a>(command: &'a [Vec<u8>], store: &Store) -> Option<Prepared<'a>> {
    let kind = parse(&command[0])?;
    let key = command.get(1)?;
    let options = parse_options(kind, key, &command[2..], store).ok()?;
    if options.needs_gate() {
        return None;
    }
    let mut source = ClientWatches::new(Arc::clone(store));
    let gate = store.command_gate.lock().unwrap();
    let started = Instant::now();
    store.eviction.touch(command, store);
    if options.destination.is_some() {
        source.watch(&command[1..2]);
    }
    let values = read_and_sort(key, &options, store, Some(gate));
    let outcome = match (values, options.destination) {
        (Ok(values), Some(destination)) => Outcome::Store {
            destination,
            list: without_nils(values),
            source,
        },
        (Ok(values), None) => Outcome::Reply(reply(&values)),
        (Err(error), _) => Outcome::Reply(error),
    };
    Some(Prepared {
        elapsed: started.elapsed(),
        outcome,
    })
}

impl Prepared<'_> {
    /// The caller holds command_gate.
    pub fn finish(self, command: &[Vec<u8>], store: &Store) -> Vec<u8> {
        match self.outcome {
            Outcome::Reply(reply) => reply,
            // The source was written in the meantime. Storing the older order
            // after that write would not look atomic, so sort again, this time
            // with the gate held.
            Outcome::Store { source, .. } if source.changed() => {
                execute_checked(command, store, true)
            }
            Outcome::Store {
                destination, list, ..
            } => run_checked(command, store, || store_list(destination, list, store)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_have_the_value_redis_gives_them() {
        for (text, expected) in [
            ("-12.5e1", -125.0),
            ("-0", 0.0),
            ("0x10", 16.0),
            ("-0X1.8p+3", -12.0),
            ("0x.8p-1", 0.25),
            ("0x1p-1074", f64::from_bits(1)),
            ("0x1.fffffffffffffp1023", f64::MAX),
            // Halfway goes to the even neighbour, and any later digit tips it.
            ("0x1.00000000000008p0", 1.0),
            ("0x1.000000000000080000001p0", 1.0 + f64::EPSILON),
            ("9e308", f64::INFINITY),
            ("-1e-342", 0.0),
            ("0e99999999999999999999", 0.0),
        ] {
            let number = parse_number(text.as_bytes());
            assert_eq!(number.map(f64::to_bits), Some(expected.to_bits()), "{text}");
        }
        for text in [
            "+-5",
            "0x-1",
            "0x1p1024",
            "0x1.fffffffffffff8p1023",
            "0x1p-1075",
            "0x1p99999999999999999999",
            "1e309",
            "1e-343",
            "1e99999999999999999999",
            "0.1e-9223372036854775808",
            "0x.1p-9223372036854775808",
            // With 20 digits only the value counts, and this one is too large.
            "18446744073709551616e289",
        ] {
            assert_eq!(parse_number(text.as_bytes()), None, "{text}");
        }
    }
}
