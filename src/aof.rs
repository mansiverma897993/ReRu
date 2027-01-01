// SPDX-License-Identifier: AGPL-3.0-only
use crate::{execute_command, protocol, Entry, Store, Value};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

static REWRITE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub struct Rewrite {
    running: AtomicBool,
    last_ok: AtomicBool,
    completed: AtomicU64,
    base_size: AtomicU64,
}

impl Default for Rewrite {
    fn default() -> Self {
        Self {
            running: AtomicBool::new(false),
            last_ok: AtomicBool::new(true),
            completed: AtomicU64::new(0),
            base_size: AtomicU64::new(0),
        }
    }
}

pub fn info(store: &Store) -> String {
    let state = &store.aof_rewrite;
    let size = store
        .aof_path
        .as_ref()
        .and_then(|path| fs::metadata(path).ok())
        .map_or(0, |metadata| metadata.len());
    format!("aof_enabled:{}\r\naof_rewrite_in_progress:{}\r\naof_last_bgrewrite_status:{}\r\naof_rewrites:{}\r\naof_current_size:{size}\r\naof_base_size:{}\r\n\r\n",
        u8::from(store.aof_path.is_some()),
        u8::from(state.running.load(Ordering::Acquire)),
        if state.last_ok.load(Ordering::Relaxed) { "ok" } else { "err" },
        state.completed.load(Ordering::Relaxed),
        state.base_size.load(Ordering::Relaxed))
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// Caller holds command_gate so no append can race with copying the tail or
// replacing the file. Close all handles before rename for Windows compatibility.
fn install_rewrite(path: &Path, temporary: &Path, offset: u64) -> io::Result<u64> {
    let mut original = File::open(path)?;
    if original.metadata()?.len() < offset {
        return Err(invalid("AOF shrank during rewrite"));
    }
    original.seek(SeekFrom::Start(offset))?;
    let mut output = OpenOptions::new().append(true).open(temporary)?;
    io::copy(&mut original, &mut output)?;
    output.sync_all()?;
    let size = output.metadata()?.len();
    drop(original);
    drop(output);
    fs::rename(temporary, path)?;
    // Sync the directory entry after rename on Unix. Windows directory fsync is
    // unavailable through std; power-loss durability there is filesystem-dependent.
    #[cfg(unix)]
    File::open(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?
    .sync_all()?;
    Ok(size)
}

fn rewrite_file(
    path: &Path,
    entries: HashMap<Vec<u8>, Entry>,
    offset: u64,
    store: &Store,
) -> io::Result<u64> {
    let mut name = path
        .file_name()
        .ok_or_else(|| invalid("invalid AOF filename"))?
        .to_os_string();
    name.push(format!(
        ".rewrite-{}-{}.tmp",
        std::process::id(),
        REWRITE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary_path = path.with_file_name(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)?;
    let temporary = Temporary(temporary_path);
    let result = (|| {
        let mut output = Vec::new();
        command(&mut output, &[b"MULTI"]);
        file.write_all(&output)?;
        let now = Instant::now();
        for (key, entry) in entries {
            if entry.expires_at.is_some_and(|deadline| deadline.at <= now) {
                continue;
            }
            output.clear();
            append_value(&mut output, &key, &entry)?;
            file.write_all(&output)?;
        }
        output.clear();
        command(&mut output, &[b"EXEC"]);
        file.write_all(&output)?;
        file.sync_all()
    })();
    drop(file);
    result?;
    let _gate = store.command_gate.lock().unwrap();
    install_rewrite(path, &temporary.0, offset)
}

// Caller holds command_gate while taking the snapshot and its matching log offset.
pub fn bgrewrite(command: &[Vec<u8>], store: &Store) -> Vec<u8> {
    if command.len() != 1 {
        return protocol::error("wrong number of arguments for 'bgrewriteaof' command");
    }
    let Some(path) = store.aof_path.clone() else {
        return protocol::error("BGREWRITEAOF requires --appendonly FILE in ReRu");
    };
    if store.aof_rewrite.running.swap(true, Ordering::AcqRel) {
        return protocol::error("Background append only file rewriting already in progress");
    }
    let offset = match fs::metadata(&path) {
        Ok(metadata) => metadata.len(),
        Err(_) => {
            store.aof_rewrite.last_ok.store(false, Ordering::Relaxed);
            store.aof_rewrite.running.store(false, Ordering::Release);
            return protocol::error("Cannot read append only file");
        }
    };
    let entries = store.entries.lock().unwrap().snapshot();
    let worker_store = Arc::clone(store);
    let result = std::thread::Builder::new()
        .name("aof-rewrite".into())
        .spawn(move || {
            let result = rewrite_file(&path, entries, offset, &worker_store);
            let state = &worker_store.aof_rewrite;
            match result {
                Ok(size) => {
                    state.base_size.store(size, Ordering::Relaxed);
                    state.completed.fetch_add(1, Ordering::Relaxed);
                    state.last_ok.store(true, Ordering::Relaxed);
                }
                Err(error) => {
                    state.last_ok.store(false, Ordering::Relaxed);
                    eprintln!("AOF rewrite failed: {error}");
                }
            }
            state.running.store(false, Ordering::Release);
        });
    if result.is_err() {
        store.aof_rewrite.last_ok.store(false, Ordering::Relaxed);
        store.aof_rewrite.running.store(false, Ordering::Release);
        return protocol::error("Cannot start append only file rewrite");
    }
    b"+Background append only file rewriting started\r\n".to_vec()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn command(output: &mut Vec<u8>, args: &[&[u8]]) {
    output.extend(format!("*{}\r\n", args.len()).as_bytes());
    for arg in args {
        output.extend(protocol::bulk(arg));
    }
}

// Target payload size for batching. An indivisible item can exceed it.
const MAX_REPLAY_COMMAND_BYTES: usize = 32 * 1024 * 1024;

fn chunk_items<'a, I>(items: I, mut emit: impl FnMut(Vec<&'a [u8]>))
where
    I: IntoIterator<Item = &'a [u8]>,
{
    let mut chunk: Vec<&'a [u8]> = Vec::new();
    let mut bytes = 0usize;
    for item in items {
        let too_many = chunk.len() == 1022;
        let too_large =
            !chunk.is_empty() && bytes.saturating_add(item.len()) > MAX_REPLAY_COMMAND_BYTES;
        if too_many || too_large {
            emit(std::mem::take(&mut chunk));
            bytes = 0;
        }
        bytes = bytes.saturating_add(item.len());
        chunk.push(item);
    }
    if !chunk.is_empty() {
        emit(chunk);
    }
}

fn append_value(output: &mut Vec<u8>, key: &[u8], entry: &Entry) -> io::Result<()> {
    match &entry.value {
        Value::String(value) => {
            if value.len() <= MAX_REPLAY_COMMAND_BYTES {
                command(output, &[b"SET", key, value]);
            } else {
                // A grown string can exceed the protocol bulk limit; emit it in
                // replay-sized chunks so the AOF still loads.
                let (first, rest) = value.split_at(MAX_REPLAY_COMMAND_BYTES);
                command(output, &[b"SET", key, first]);
                for chunk in rest.chunks(MAX_REPLAY_COMMAND_BYTES) {
                    command(output, &[b"APPEND", key, chunk]);
                }
            }
        }
        Value::List(items) => {
            chunk_items(items.iter().map(Vec::as_slice), |chunk| {
                let mut args: Vec<&[u8]> = vec![b"RPUSH", key];
                args.extend(chunk);
                command(output, &args);
            });
        }
        Value::Hash(hash) => {
            let mut fields: Vec<_> = hash.iter().collect();
            fields.sort_by(|left, right| left.0.cmp(right.0));
            let mut args: Vec<&[u8]> = vec![b"HSET", key];
            let mut bytes = 0usize;
            for (field, value) in fields {
                let pair = field.len().saturating_add(value.len());
                let full = args.len() + 2 > 1024;
                let too_large =
                    args.len() > 2 && bytes.saturating_add(pair) > MAX_REPLAY_COMMAND_BYTES;
                if full || too_large {
                    command(output, &args);
                    args.truncate(2);
                    bytes = 0;
                }
                args.push(field);
                args.push(value);
                bytes = bytes.saturating_add(pair);
            }
            if args.len() > 2 {
                command(output, &args);
            }
            let mut deadlines: Vec<_> = hash.deadlines().iter().collect();
            deadlines.sort_by_key(|(field, _)| *field);
            for (field, deadline) in deadlines {
                let millis = deadline.unix_ms.to_string();
                command(
                    output,
                    &[
                        b"HPEXPIREAT",
                        key,
                        millis.as_bytes(),
                        b"FIELDS",
                        b"1",
                        field,
                    ],
                );
            }
        }
        Value::Set(members) => {
            let mut members: Vec<_> = members.iter().collect();
            members.sort();
            chunk_items(members.iter().map(|member| member.as_slice()), |chunk| {
                let mut args: Vec<&[u8]> = vec![b"SADD", key];
                args.extend(chunk);
                command(output, &args);
            });
        }
        Value::SortedSet(members) => {
            let members: Vec<_> = members.entries().collect();
            let mut start = 0;
            while start < members.len() {
                let mut end = start;
                let mut bytes = 0usize;
                while end < members.len() && end - start < 511 {
                    let add = members[end].0.len();
                    if end > start && bytes.saturating_add(add) > MAX_REPLAY_COMMAND_BYTES {
                        break;
                    }
                    bytes = bytes.saturating_add(add);
                    end += 1;
                }
                let chunk = &members[start..end];
                let scores: Vec<_> = chunk.iter().map(|(_, score)| score.to_string()).collect();
                let mut args: Vec<&[u8]> = vec![b"ZADD", key];
                for ((member, _), score) in chunk.iter().zip(&scores) {
                    args.push(score.as_bytes());
                    args.push(member);
                }
                command(output, &args);
                start = end;
            }
        }
        Value::Array(array) => {
            for (&index, value) in &array.items {
                command(
                    output,
                    &[b"ARSET", key, index.to_string().as_bytes(), value],
                );
            }
            command(output, &[b"ARSEEK", key, array.next.to_string().as_bytes()]);
        }
        Value::VectorSet(set) => {
            let mut members: Vec<_> = set.members.iter().collect();
            members.sort_by_key(|(member, _)| *member);
            for (member, vector) in members {
                let bytes = vector
                    .input
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect::<Vec<_>>();
                if set.quantization == crate::vector_sets::Quantization::F32 {
                    command(output, &[b"VADD", key, b"FP32", &bytes, member, b"NOQUANT"]);
                } else {
                    command(output, &[b"VADD", key, b"FP32", &bytes, member]);
                }
                if !vector.attribute.is_empty() {
                    command(output, &[b"VSETATTR", key, member, &vector.attribute]);
                }
            }
        }
        Value::Stream(stream) => {
            append_stream(output, key, stream);
        }
    }
    if let Some(deadline) = entry.expires_at {
        let time = deadline.unix_ms.to_string();
        command(output, &[b"PEXPIREAT", key, time.as_bytes()]);
    }
    Ok(())
}

fn append_stream(output: &mut Vec<u8>, key: &[u8], stream: &crate::streams::Stream) {
    use std::collections::BTreeSet;
    // Create an empty stream even when it has no live entries or groups.
    command(
        output,
        &[
            b"XGROUP",
            b"CREATE",
            key,
            b"__reru_aof_empty__",
            b"0",
            b"MKSTREAM",
        ],
    );
    command(output, &[b"XGROUP", b"DESTROY", key, b"__reru_aof_empty__"]);
    // Restore PEL entries on temporary payloads. Trimming these (rather than
    // XDEL) preserves max-deleted-entry-id, including its zero sentinel. A
    // trimmed pending ID may exceed last-generated-id after an explicit reset.
    let pending_ids: BTreeSet<_> = stream
        .groups
        .values()
        .flat_map(|group| group.pending.keys().copied())
        .collect();
    for id in &pending_ids {
        command(
            output,
            &[
                b"XADD",
                key,
                id.to_string().as_bytes(),
                b"__reru_aof_pending__",
                b"",
            ],
        );
    }
    for (name, group) in &stream.groups {
        let last = group.last_delivered.to_string();
        let read = group
            .entries_read
            .map_or_else(|| "-1".to_owned(), |n| n.to_string());
        command(
            output,
            &[
                b"XGROUP",
                b"CREATE",
                key,
                name,
                last.as_bytes(),
                b"ENTRIESREAD",
                read.as_bytes(),
            ],
        );
        for consumer in group.consumers.keys() {
            command(output, &[b"XGROUP", b"CREATECONSUMER", key, name, consumer]);
        }
        for (id, pending) in &group.pending {
            let id = id.to_string();
            let at = pending.delivered_at.to_string();
            let deliveries = pending.deliveries.to_string();
            command(
                output,
                &[
                    b"XCLAIM",
                    key,
                    name,
                    &pending.consumer,
                    b"0",
                    id.as_bytes(),
                    b"TIME",
                    at.as_bytes(),
                    b"RETRYCOUNT",
                    deliveries.as_bytes(),
                    b"FORCE",
                    b"JUSTID",
                ],
            );
        }
    }
    if !pending_ids.is_empty() {
        command(output, &[b"XTRIM", key, b"MAXLEN", b"0"]);
        command(output, &[b"XSETID", key, b"0-0"]);
    }
    for item in &stream.entries {
        let id = item.id.to_string();
        let mut args: Vec<&[u8]> = vec![b"XADD", key, id.as_bytes()];
        args.extend(item.fields.iter().map(Vec::as_slice));
        command(output, &args);
    }
    command(
        output,
        &[
            b"XSETID",
            key,
            stream.last_generated_id.to_string().as_bytes(),
            b"ENTRIESADDED",
            stream.entries_added.to_string().as_bytes(),
            b"MAXDELETEDID",
            stream.max_deleted_id.to_string().as_bytes(),
        ],
    );
}

pub fn append(
    path: &Path,
    changed_keys: &[Vec<u8>],
    entries: &HashMap<Vec<u8>, Entry>,
) -> io::Result<()> {
    let mut output = Vec::new();
    command(&mut output, &[b"MULTI"]);
    let mut keys = changed_keys.to_vec();
    keys.sort();
    let now = Instant::now();
    for key in keys {
        command(&mut output, &[b"DEL", &key]);
        if let Some(entry) = entries
            .get(&key)
            .filter(|entry| entry.expires_at.is_none_or(|deadline| deadline.at > now))
        {
            append_value(&mut output, &key, entry)?;
        }
    }
    command(&mut output, &[b"EXEC"]);
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let original_len = file.metadata()?.len();
    if let Err(error) = file.write_all(&output).and_then(|_| file.sync_data()) {
        let _ = file.set_len(original_len);
        return Err(error);
    }
    Ok(())
}

/// Older builds accepted field deadlines beyond Redis's 46-bit range. Clamp
/// them during replay so a legacy AOF still loads.
fn clamp_field_deadline(command: &mut [Vec<u8>]) {
    if command.len() < 3 {
        return;
    }
    let millis = command[0].eq_ignore_ascii_case(b"HPEXPIREAT");
    let seconds = command[0].eq_ignore_ascii_case(b"HEXPIREAT");
    if !millis && !seconds {
        return;
    }
    let Some(value) = protocol::parse_int(&command[2]) else {
        return;
    };
    let max = crate::collections::MAX_FIELD_DEADLINE_MS;
    let limit = if millis { max } else { max / 1000 };
    if i128::from(value) > limit {
        command[2] = limit.to_string().into_bytes();
    }
}

fn read_replay_command(
    reader: &mut impl io::BufRead,
    max_bulk: usize,
) -> io::Result<Option<Vec<Vec<u8>>>> {
    // RENAME or COPY can pair an indivisible item with a longer key.
    // VADD rewrites text components as FP32. Allow one full vector plus
    // 1 KiB for generated metadata such as an expanded decimal ZADD score.
    let vector_bytes = crate::vector_sets::MAX_DIMENSIONS * size_of::<f32>();
    let max_total = 2 * max_bulk + vector_bytes + 1024;
    protocol::read_command_with_limits(reader, protocol::MAX_ARGS, max_bulk, max_total)
}

pub fn replay(path: &Path, store: &Store) -> io::Result<()> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    let mut reader = BufReader::new(file);
    let mut committed = 0;
    let mut transaction: Option<Vec<Vec<Vec<u8>>>> = None;
    let mut partial_tail = false;
    loop {
        let command = match read_replay_command(&mut reader, protocol::MAX_BULK) {
            Ok(Some(command)) => command,
            Ok(None) => break,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                partial_tail = true;
                break;
            }
            Err(error) => return Err(error),
        };
        if command.is_empty() {
            continue;
        }
        if command.len() == 1 && command[0].eq_ignore_ascii_case(b"MULTI") {
            if transaction.replace(Vec::new()).is_some() {
                return Err(invalid("nested AOF transaction"));
            }
        } else if command.len() == 1 && command[0].eq_ignore_ascii_case(b"EXEC") {
            let batch = transaction
                .take()
                .ok_or_else(|| invalid("AOF EXEC without MULTI"))?;
            for item in batch {
                let reply = execute_command(&item, store, false, None);
                if reply.starts_with(b"-") {
                    return Err(invalid("AOF command failed during replay"));
                }
            }
            committed = reader.stream_position()?;
        } else if let Some(batch) = transaction.as_mut() {
            let mut command = command;
            clamp_field_deadline(&mut command);
            batch.push(command);
        } else {
            return Err(invalid("AOF command outside transaction"));
        }
    }
    if partial_tail || transaction.is_some() {
        reader.get_mut().set_len(committed)?;
    }
    store.pending_keys.lock().unwrap().clear();
    store
        .aof_rewrite
        .base_size
        .store(reader.get_ref().metadata()?.len(), Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_handles_a_longer_key_and_an_expanded_score() {
        // Scale down the client limit. Both ZADD k 1e300 <member> and
        // RENAME k <key> fit, but rewrite prints the score in decimal.
        let limit = 1024;
        let key = vec![b'k'; limit - 7];
        let member = vec![b'm'; limit - 10];
        let mut set = crate::sorted_sets::SortedSet::default();
        set.insert(member.clone(), 1e300);
        let entry = Entry {
            value: Value::SortedSet(set),
            expires_at: None,
        };
        let mut output = Vec::new();
        append_value(&mut output, &key, &entry).unwrap();
        let args = read_replay_command(&mut output.as_slice(), limit)
            .unwrap()
            .unwrap();
        assert_eq!(
            args,
            [
                b"ZADD".to_vec(),
                key,
                1e300_f64.to_string().into_bytes(),
                member
            ]
        );
    }

    #[test]
    fn replay_handles_a_longer_key_and_fp32_vector_expansion() {
        use crate::vector_sets::{Quantization, VectorSet, MAX_DIMENSIONS};

        // Scale the client limit down to the size of the rewritten FP32 argument.
        let limit = MAX_DIMENSIONS * size_of::<f32>();
        let key = vec![b'k'; limit - b"RENAME".len() - 1];
        // VADD k VALUES <count> followed by one "1" per dimension and the member.
        let overhead = b"VADDkVALUES".len() + MAX_DIMENSIONS.to_string().len() + MAX_DIMENSIONS;
        let member = vec![b'm'; limit - overhead];
        let mut set = VectorSet::new(MAX_DIMENSIONS, Quantization::Q8);
        set.insert(member.clone(), vec![1.0; MAX_DIMENSIONS]);
        let entry = Entry {
            value: Value::VectorSet(set),
            expires_at: None,
        };
        let mut output = Vec::new();
        append_value(&mut output, &key, &entry).unwrap();
        let args = read_replay_command(&mut output.as_slice(), limit)
            .unwrap()
            .unwrap();
        assert_eq!(
            args,
            [
                b"VADD".to_vec(),
                key,
                b"FP32".to_vec(),
                1.0_f32.to_le_bytes().repeat(MAX_DIMENSIONS),
                member
            ]
        );
    }

    #[test]
    fn large_values_are_chunked_below_the_replay_limit() {
        let mut items = std::collections::VecDeque::new();
        for _ in 0..8 {
            items.push_back(vec![b'x'; 9 * 1024 * 1024]);
        }
        let entry = Entry {
            value: Value::List(items),
            expires_at: None,
        };
        let mut output = Vec::new();
        append_value(&mut output, b"big", &entry).unwrap();

        let mut cursor = std::io::Cursor::new(output.as_slice());
        let mut commands = 0;
        let mut members = 0;
        while let Some(command) = protocol::read_command(&mut cursor).unwrap() {
            let bytes: usize = command.iter().map(Vec::len).sum();
            assert!(bytes <= MAX_REPLAY_COMMAND_BYTES + 1024, "{bytes} bytes");
            members += command.len() - 2;
            commands += 1;
        }
        // One 72 MiB command would exceed the 64 MiB replay limit.
        assert_eq!(commands, 3);
        assert_eq!(members, 8);

        // Strings above the replay budget become SET plus APPEND chunks. Use
        // position-distinct bytes so a reordered chunk is visible.
        let value: Vec<u8> = (0..70 * 1024 * 1024)
            .map(|index| (index % 251) as u8)
            .collect();
        let entry = Entry {
            value: Value::String(value.clone()),
            expires_at: None,
        };
        let mut output = Vec::new();
        append_value(&mut output, b"grown", &entry).unwrap();
        let mut cursor = std::io::Cursor::new(output.as_slice());
        let mut commands = 0;
        let mut reassembled = Vec::with_capacity(value.len());
        while let Some(command) = protocol::read_command(&mut cursor).unwrap() {
            let bytes: usize = command.iter().map(Vec::len).sum();
            assert!(bytes <= MAX_REPLAY_COMMAND_BYTES + 1024, "{bytes} bytes");
            if commands == 0 {
                assert_eq!(command[0], b"SET");
            } else {
                assert_eq!(command[0], b"APPEND");
            }
            reassembled.extend_from_slice(&command[2]);
            commands += 1;
        }
        assert_eq!(commands, 3);
        assert_eq!(reassembled, value);

        // Exactly one budget stays a single SET; one extra byte adds an APPEND.
        for (size, expected) in [
            (MAX_REPLAY_COMMAND_BYTES, 1),
            (MAX_REPLAY_COMMAND_BYTES + 1, 2),
        ] {
            let entry = Entry {
                value: Value::String(vec![b'z'; size]),
                expires_at: None,
            };
            let mut output = Vec::new();
            append_value(&mut output, b"edge", &entry).unwrap();
            let mut cursor = std::io::Cursor::new(output.as_slice());
            let mut commands = 0;
            while let Some(_command) = protocol::read_command(&mut cursor).unwrap() {
                commands += 1;
            }
            assert_eq!(commands, expected, "{size} bytes");
        }
    }

    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn paths() -> (PathBuf, PathBuf) {
        // Include a sequence number so parallel test threads never share a
        // timestamp, which would make one test read another test's file.
        let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "reru-rewrite-{}-{unique}-{sequence}",
            std::process::id()
        ));
        let temporary = base.with_extension("tmp");
        (base, temporary)
    }

    #[test]
    fn rewrite_installs_compacted_base_plus_exact_concurrent_tail() {
        let (path, temp) = paths();
        fs::write(&path, b"old-historynew-writes\0\xff").unwrap();
        fs::write(&temp, b"compacted-base").unwrap();
        let expected = b"compacted-basenew-writes\0\xff";
        assert_eq!(
            install_rewrite(&path, &temp, 11).unwrap(),
            expected.len() as u64
        );
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert!(!temp.exists());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn truncated_source_aborts_rewrite_without_replacing_original() {
        let (path, temp) = paths();
        fs::write(&path, b"keep-original").unwrap();
        fs::write(&temp, b"replacement").unwrap();
        let guard = Temporary(temp.clone());
        assert!(install_rewrite(&path, &temp, 100).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"keep-original");
        drop(guard);
        assert!(!temp.exists());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn writes_resp_arrays() {
        let mut output = Vec::new();
        command(&mut output, &[b"SET", b"a", b"x\0y"]);
        assert_eq!(output, b"*3\r\n$3\r\nSET\r\n$1\r\na\r\n$3\r\nx\0y\r\n");
    }
}
