// SPDX-License-Identifier: AGPL-3.0-only
//! Native JSON documents with atomic, root-only operations.
mod parser;

use crate::{mark_evicted, mark_modified, protocol, remove_expired, Entry, Store, Value};
use std::sync::Arc;

pub(crate) const MAX_BYTES: usize = 1024 * 1024;
const WRONG_TYPE: &[u8] = b"-Existing key has wrong Redis type\r\n";
const NULL_BULK: &[u8] = b"$-1\r\n";

#[derive(Clone)]
pub(crate) struct Document(Arc<[u8]>);

impl Document {
    pub(crate) fn parse(input: &[u8]) -> Result<Self, String> {
        let size_error = || format!("ERR JSON document exceeds ReRu's {MAX_BYTES}-byte limit");
        if input.len() > MAX_BYTES {
            return Err(size_error());
        }
        let text =
            std::str::from_utf8(input).map_err(|_| "Couldn't parse as UTF-8 string".to_owned())?;
        let compact = parser::compact(text).map_err(|error| error.message(input))?;
        if compact.len() > MAX_BYTES {
            return Err(size_error());
        }
        Ok(Self(compact.into_bytes().into()))
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        16 + self.0.len()
    }

    fn reply(&self, expanded: bool) -> Vec<u8> {
        if !expanded {
            return protocol::bulk(self.bytes());
        }
        let mut reply = format!("${}\r\n[", self.0.len() + 2).into_bytes();
        reply.extend_from_slice(self.bytes());
        reply.extend_from_slice(b"]\r\n");
        reply
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    Set,
    Get,
    Del,
}

impl Command {
    fn find(name: &[u8]) -> Option<Self> {
        if name.eq_ignore_ascii_case(b"JSON.SET") {
            Some(Self::Set)
        } else if name.eq_ignore_ascii_case(b"JSON.GET") {
            Some(Self::Get)
        } else if name.eq_ignore_ascii_case(b"JSON.DEL") {
            Some(Self::Del)
        } else {
            None
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Set => "json.set",
            Self::Get => "json.get",
            Self::Del => "json.del",
        }
    }
}

pub(crate) fn handles(command: &[Vec<u8>]) -> bool {
    Command::find(&command[0]).is_some()
}

pub(crate) fn is_mutating(command: &[Vec<u8>]) -> bool {
    matches!(
        Command::find(&command[0]),
        Some(Command::Set | Command::Del)
    )
}

pub(crate) fn execute(command: &[Vec<u8>], store: &Store) -> Option<Vec<u8>> {
    let operation = Command::find(&command[0])?;
    Some(execute_root(operation, command, store))
}

fn execute_root(operation: Command, command: &[Vec<u8>], store: &Store) -> Vec<u8> {
    let minimum = if operation == Command::Set { 4 } else { 2 };
    if command.len() < minimum {
        return protocol::error(&format!(
            "wrong number of arguments for '{}' command",
            operation.name()
        ));
    }
    let expanded = match command.get(2).map(Vec::as_slice) {
        Some(b"$") => true,
        None | Some(b".") => false,
        _ => return unsupported_path(),
    };
    let (nx, xx) = if operation == Command::Set {
        match &command[4..] {
            [] => (false, false),
            [one] if one.eq_ignore_ascii_case(b"NX") => (true, false),
            [one] if one.eq_ignore_ascii_case(b"XX") => (false, true),
            _ => return protocol::error("syntax error"),
        }
    } else {
        if command.len() > 3 {
            return unsupported_path();
        }
        (false, false)
    };

    let key = &command[1];
    let mut entries = store.entries.lock().unwrap();
    remove_expired(&mut entries, key);
    let current = entries.get(key);
    let document = match current.map(|entry| &entry.value) {
        Some(Value::JsonDocument(document)) => Some(document),
        Some(_) => return WRONG_TYPE.to_vec(),
        None => None,
    };

    match operation {
        Command::Get => document.map_or_else(|| NULL_BULK.to_vec(), |value| value.reply(expanded)),
        Command::Set => {
            let value = match Document::parse(&command[3]) {
                Ok(value) => value,
                Err(message) => return format!("-{message}\r\n").into_bytes(),
            };
            if (nx && current.is_some()) || (xx && current.is_none()) {
                return NULL_BULK.to_vec();
            }
            let expires_at = current.and_then(|entry| entry.expires_at);
            entries.insert(
                key.clone(),
                Entry {
                    value: Value::JsonDocument(value),
                    expires_at,
                },
            );
            drop(entries);
            mark_modified(store, key);
            b"+OK\r\n".to_vec()
        }
        Command::Del => {
            if entries.remove(key).is_none() {
                return b":0\r\n".to_vec();
            }
            drop(entries);
            store.eviction.forget(key);
            mark_evicted(store, key);
            b":1\r\n".to_vec()
        }
    }
}

fn unsupported_path() -> Vec<u8> {
    protocol::error("ReRu JSON commands support only one root path ($ or .)")
}
