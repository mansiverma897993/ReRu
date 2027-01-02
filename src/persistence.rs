// SPDX-License-Identifier: AGPL-3.0-only
use crate::{
    collections::{FieldDeadline, HashValue},
    streams, Entry, Value,
};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 8] = b"RERUSNP1";
const MAX_SNAPSHOT: usize = 512 * 1024 * 1024;
const JSON_TAG: u8 = 13;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid ReRu snapshot")
}

pub(crate) fn put_u64(output: &mut Vec<u8>, value: u64) {
    output.extend(value.to_be_bytes());
}

pub(crate) fn put_bytes(output: &mut Vec<u8>, bytes: &[u8]) -> io::Result<()> {
    put_u64(output, u64::try_from(bytes.len()).map_err(|_| invalid())?);
    output.extend(bytes);
    if output.len() > MAX_SNAPSHOT {
        return Err(invalid());
    }
    Ok(())
}

fn bounded_count(cursor: &Cursor<&[u8]>, count: u64, minimum_bytes: usize) -> io::Result<usize> {
    let count = usize::try_from(count).map_err(|_| invalid())?;
    let remaining = cursor
        .get_ref()
        .len()
        .saturating_sub(cursor.position() as usize);
    if count > remaining / minimum_bytes.max(1) {
        return Err(invalid());
    }
    Ok(count)
}

pub(crate) fn read_u64(cursor: &mut Cursor<&[u8]>) -> io::Result<u64> {
    let mut bytes = [0; 8];
    cursor.read_exact(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

pub(crate) fn read_bytes(cursor: &mut Cursor<&[u8]>) -> io::Result<Vec<u8>> {
    read_bytes_with_limit(cursor, MAX_SNAPSHOT)
}

fn read_bytes_with_limit(cursor: &mut Cursor<&[u8]>, limit: usize) -> io::Result<Vec<u8>> {
    let len = usize::try_from(read_u64(cursor)?).map_err(|_| invalid())?;
    if len > limit
        || len
            > cursor
                .get_ref()
                .len()
                .saturating_sub(cursor.position() as usize)
    {
        return Err(invalid());
    }
    let mut bytes = vec![0; len];
    cursor.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub fn encode(entries: &HashMap<Vec<u8>, Entry>) -> io::Result<Vec<u8>> {
    encode_entries(entries.iter())
}

pub fn encode_changes(entries: &HashMap<Vec<u8>, Entry>, keys: &[Vec<u8>]) -> io::Result<Vec<u8>> {
    let changed: Vec<_> = keys
        .iter()
        .filter_map(|key| entries.get_key_value(key))
        .collect();
    encode_entries(changed.into_iter())
}

fn encode_entries<'a>(
    entries: impl ExactSizeIterator<Item = (&'a Vec<u8>, &'a Entry)>,
) -> io::Result<Vec<u8>> {
    let mut output = MAGIC.to_vec();
    put_u64(
        &mut output,
        u64::try_from(entries.len()).map_err(|_| invalid())?,
    );
    for (key, entry) in entries {
        put_bytes(&mut output, key)?;
        let expiry = match entry.expires_at {
            Some(deadline) => u64::try_from(deadline.unix_ms).map_err(|_| invalid())?,
            None => u64::MAX,
        };
        put_u64(&mut output, expiry);
        match &entry.value {
            Value::String(value) => {
                output.push(1);
                put_bytes(&mut output, value)?;
            }
            Value::List(items) => {
                output.push(2);
                put_u64(
                    &mut output,
                    u64::try_from(items.len()).map_err(|_| invalid())?,
                );
                for item in items {
                    put_bytes(&mut output, item)?;
                }
            }
            Value::Stream(stream) => {
                output.push(8);
                put_u64(&mut output, stream.last_generated_id.milliseconds);
                put_u64(&mut output, stream.last_generated_id.sequence);
                put_u64(
                    &mut output,
                    u64::try_from(stream.entries.len()).map_err(|_| invalid())?,
                );
                for item in &stream.entries {
                    put_u64(&mut output, item.id.milliseconds);
                    put_u64(&mut output, item.id.sequence);
                    put_u64(
                        &mut output,
                        u64::try_from(item.fields.len()).map_err(|_| invalid())?,
                    );
                    for field in &item.fields {
                        put_bytes(&mut output, field)?;
                    }
                }
                crate::stream_groups::encode_metadata(stream, &mut output)?;
            }
            Value::Hash(fields) => {
                let with_expiry = !fields.deadlines().is_empty();
                output.push(if with_expiry { 9 } else { 4 });
                put_u64(&mut output, fields.len() as u64);
                for (field, value) in fields {
                    put_bytes(&mut output, field)?;
                    put_bytes(&mut output, value)?;
                    if with_expiry {
                        let deadline = fields
                            .deadline_record(field)
                            .map(|at| u64::try_from(at.unix_ms).map_err(|_| invalid()))
                            .transpose()?
                            .unwrap_or(u64::MAX);
                        put_u64(&mut output, deadline);
                    }
                }
            }
            Value::Set(members) => {
                output.push(5);
                put_u64(&mut output, members.len() as u64);
                for member in members {
                    put_bytes(&mut output, member)?;
                }
            }
            Value::SortedSet(members) => {
                output.push(6);
                put_u64(&mut output, members.len() as u64);
                for (member, score) in members.entries() {
                    put_bytes(&mut output, member)?;
                    put_u64(&mut output, score.to_bits());
                }
            }
            Value::Array(array) => {
                output.push(11);
                put_u64(&mut output, array.next);
                put_u64(&mut output, array.items.len() as u64);
                for (&index, value) in &array.items {
                    put_u64(&mut output, index);
                    put_bytes(&mut output, value)?;
                }
            }
            Value::JsonDocument(document) => {
                output.push(JSON_TAG);
                put_bytes(&mut output, document.bytes())?;
            }
            Value::VectorSet(set) => {
                let with_attributes = set.has_attributes();
                output.push(if with_attributes { 12 } else { 10 });
                put_u64(&mut output, set.dimensions as u64);
                output.push(u8::from(
                    set.quantization == crate::vector_sets::Quantization::F32,
                ));
                put_u64(&mut output, set.members.len() as u64);
                let mut members: Vec<_> = set.members.iter().collect();
                members.sort_by_key(|(member, _)| *member);
                for (member, vector) in members {
                    put_bytes(&mut output, member)?;
                    let bytes = vector
                        .input
                        .iter()
                        .flat_map(|v| v.to_le_bytes())
                        .collect::<Vec<_>>();
                    put_bytes(&mut output, &bytes)?;
                    if with_attributes {
                        put_bytes(&mut output, &vector.attribute)?;
                    }
                }
            }
        }
    }
    if output.len() > MAX_SNAPSHOT {
        return Err(invalid());
    }
    Ok(output)
}

pub fn decode(bytes: &[u8]) -> io::Result<HashMap<Vec<u8>, Entry>> {
    if bytes.len() > MAX_SNAPSHOT || !bytes.starts_with(MAGIC) {
        return Err(invalid());
    }
    let mut cursor = Cursor::new(bytes);
    cursor.set_position(MAGIC.len() as u64);
    let raw = read_u64(&mut cursor)?;
    let count = bounded_count(&cursor, raw, 17)?;
    let now_system = SystemTime::now();
    let now_instant = Instant::now();
    let mut entries = HashMap::new();
    for _ in 0..count {
        let key = read_bytes(&mut cursor)?;
        let expiry = read_u64(&mut cursor)?;
        let mut kind = [0];
        cursor.read_exact(&mut kind)?;
        let value = match kind[0] {
            1 => Value::String(read_bytes(&mut cursor)?),
            2 => {
                let raw = read_u64(&mut cursor)?;
                let count = bounded_count(&cursor, raw, 8)?;
                let mut items = Vec::with_capacity(count);
                for _ in 0..count {
                    items.push(read_bytes(&mut cursor)?);
                }
                Value::List(items.into())
            }
            3 | 7 | 8 => {
                let last_generated_id = if kind[0] >= 7 {
                    Some(streams::StreamId {
                        milliseconds: read_u64(&mut cursor)?,
                        sequence: read_u64(&mut cursor)?,
                    })
                } else {
                    None
                };
                let raw = read_u64(&mut cursor)?;
                let count = bounded_count(&cursor, raw, 24)?;
                let mut stream = streams::Stream::default();
                for _ in 0..count {
                    let id = streams::StreamId {
                        milliseconds: read_u64(&mut cursor)?,
                        sequence: read_u64(&mut cursor)?,
                    };
                    let raw = read_u64(&mut cursor)?;
                    let fields_count = bounded_count(&cursor, raw, 8)?;
                    if fields_count % 2 != 0 {
                        return Err(invalid());
                    }
                    let mut fields = Vec::with_capacity(fields_count);
                    for _ in 0..fields_count {
                        fields.push(read_bytes(&mut cursor)?);
                    }
                    if stream.entries.last().is_some_and(|last| id <= last.id) {
                        return Err(invalid());
                    }
                    stream.entries.push(streams::StreamEntry { id, fields });
                }
                stream.last_generated_id = last_generated_id.unwrap_or_else(|| {
                    stream
                        .entries
                        .last()
                        .map_or(streams::StreamId::default(), |entry| entry.id)
                });
                if stream
                    .entries
                    .last()
                    .is_some_and(|entry| stream.last_generated_id < entry.id)
                {
                    return Err(invalid());
                }
                stream.entries_added = stream.entries.len() as u64;
                if kind[0] == 8 {
                    crate::stream_groups::decode_metadata(&mut stream, &mut cursor)?;
                }
                Value::Stream(stream)
            }
            4 | 9 => {
                let raw = read_u64(&mut cursor)?;
                let count = bounded_count(&cursor, raw, 16)?;
                if count == 0 {
                    return Err(invalid());
                }
                let mut fields = HashValue::default();
                let mut seen = HashSet::new();
                for _ in 0..count {
                    let field = read_bytes(&mut cursor)?;
                    let value = read_bytes(&mut cursor)?;
                    let field_expiry = if kind[0] == 9 {
                        read_u64(&mut cursor)?
                    } else {
                        u64::MAX
                    };
                    if !seen.insert(field.clone()) {
                        return Err(invalid());
                    }
                    if field_expiry != u64::MAX {
                        let absolute = UNIX_EPOCH
                            .checked_add(Duration::from_millis(field_expiry))
                            .ok_or_else(invalid)?;
                        let Ok(remaining) = absolute.duration_since(now_system) else {
                            continue;
                        };
                        let at = now_instant.checked_add(remaining).ok_or_else(invalid)?;
                        let unix_ms = i64::try_from(field_expiry).map_err(|_| invalid())?;
                        fields.set_deadline(&field, Some(FieldDeadline { at, unix_ms }));
                    }
                    fields.insert(field, value);
                }
                Value::Hash(fields)
            }
            5 => {
                let raw = read_u64(&mut cursor)?;
                let count = bounded_count(&cursor, raw, 8)?;
                if count == 0 {
                    return Err(invalid());
                }
                let mut members = HashSet::new();
                for _ in 0..count {
                    if !members.insert(read_bytes(&mut cursor)?) {
                        return Err(invalid());
                    }
                }
                Value::Set(members)
            }
            6 => {
                let raw = read_u64(&mut cursor)?;
                let count = bounded_count(&cursor, raw, 16)?;
                if count == 0 {
                    return Err(invalid());
                }
                let mut members = crate::sorted_sets::SortedSet::default();
                for _ in 0..count {
                    let member = read_bytes(&mut cursor)?;
                    let score = f64::from_bits(read_u64(&mut cursor)?);
                    if score.is_nan() || members.insert(member, score).is_some() {
                        return Err(invalid());
                    }
                }
                Value::SortedSet(members)
            }
            11 => {
                let next = read_u64(&mut cursor)?;
                let raw = read_u64(&mut cursor)?;
                let count = bounded_count(&cursor, raw, 16)?;
                if count == 0 {
                    return Err(invalid());
                }
                let mut array = crate::arrays::SparseArray {
                    next,
                    ..Default::default()
                };
                for _ in 0..count {
                    let index = read_u64(&mut cursor)?;
                    let value = read_bytes(&mut cursor)?;
                    if index == u64::MAX || array.items.insert(index, value).is_some() {
                        return Err(invalid());
                    }
                }
                Value::Array(array)
            }
            JSON_TAG => {
                let bytes = read_bytes_with_limit(&mut cursor, crate::json_documents::MAX_BYTES)?;
                let document =
                    crate::json_documents::Document::parse(&bytes).map_err(|_| invalid())?;
                Value::JsonDocument(document)
            }
            10 | 12 => {
                let dimensions = usize::try_from(read_u64(&mut cursor)?).map_err(|_| invalid())?;
                if !(1..=crate::vector_sets::MAX_DIMENSIONS).contains(&dimensions) {
                    return Err(invalid());
                }
                let mut mode = [0];
                cursor.read_exact(&mut mode)?;
                let quantization = match mode[0] {
                    0 => crate::vector_sets::Quantization::Q8,
                    1 => crate::vector_sets::Quantization::F32,
                    _ => return Err(invalid()),
                };
                let raw = read_u64(&mut cursor)?;
                let count = bounded_count(&cursor, raw, 16)?;
                if count == 0 {
                    return Err(invalid());
                }
                let mut set = crate::vector_sets::VectorSet::new(dimensions, quantization);
                for _ in 0..count {
                    let member = read_bytes(&mut cursor)?;
                    let bytes = read_bytes(&mut cursor)?;
                    if bytes.len() != dimensions * 4 || set.members.contains_key(&member) {
                        return Err(invalid());
                    }
                    let values = bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .copied()
                        .map(f32::from_le_bytes)
                        .collect::<Vec<_>>();
                    if values.iter().any(|v| !v.is_finite()) {
                        return Err(invalid());
                    }
                    let mut vector = crate::vector_sets::Vector::new(values, quantization);
                    if kind[0] == 12 {
                        vector.attribute = read_bytes(&mut cursor)?;
                    }
                    set.members.insert(member, vector);
                }
                Value::VectorSet(set)
            }
            _ => return Err(invalid()),
        };
        let expires_at = if expiry == u64::MAX {
            None
        } else {
            let deadline = UNIX_EPOCH
                .checked_add(Duration::from_millis(expiry))
                .ok_or_else(invalid)?;
            let unix_ms = i64::try_from(expiry).map_err(|_| invalid())?;
            match deadline.duration_since(now_system) {
                Ok(remaining) => Some(crate::Deadline {
                    at: now_instant.checked_add(remaining).ok_or_else(invalid)?,
                    unix_ms,
                }),
                Err(_) => continue,
            }
        };
        if matches!(&value, Value::Hash(hash) if hash.is_empty()) {
            continue;
        }
        if entries.insert(key, Entry { value, expires_at }).is_some() {
            return Err(invalid());
        }
    }
    if cursor.position() as usize != bytes.len() {
        return Err(invalid());
    }
    Ok(entries)
}

pub fn load(path: &Path) -> io::Result<HashMap<Vec<u8>, Entry>> {
    let backup = path.with_extension("bak");
    for candidate in [path, backup.as_path()] {
        match fs::read(candidate) {
            Ok(bytes) => match decode(&bytes) {
                Ok(entries) => return Ok(entries),
                Err(error) if candidate == backup.as_path() => return Err(error),
                Err(_) => {}
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if path.exists() {
        return Err(invalid());
    }
    Ok(HashMap::new())
}

pub fn save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_SNAPSHOT {
        return Err(invalid());
    }
    let temporary = path.with_extension("tmp");
    let backup = path.with_extension("bak");
    let mut file = File::create(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if path.exists() {
        if backup.exists() {
            fs::remove_file(&backup)?;
        }
        fs::rename(path, &backup)?;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        if backup.exists() && !path.exists() {
            let _ = fs::rename(&backup, path);
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_snapshot_rejects_invalid_documents_and_oversized_lengths() {
        let mut frame = MAGIC.to_vec();
        put_u64(&mut frame, 1);
        put_bytes(&mut frame, b"json").unwrap();
        put_u64(&mut frame, u64::MAX);
        frame.push(JSON_TAG);

        let mut malformed = frame.clone();
        put_bytes(&mut malformed, b"[").unwrap();
        assert_eq!(
            decode(&malformed).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );

        put_u64(&mut frame, crate::json_documents::MAX_BYTES as u64 + 1);
        assert_eq!(
            decode(&frame).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }

    fn collection_snapshot(kind: u8, count: u64, values: &[&[u8]]) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        put_u64(&mut bytes, 1);
        put_bytes(&mut bytes, b"key").unwrap();
        put_u64(&mut bytes, u64::MAX);
        bytes.push(kind);
        put_u64(&mut bytes, count);
        for value in values {
            put_bytes(&mut bytes, value).unwrap();
        }
        bytes
    }

    #[test]
    fn key_count_bound_tracks_remaining_bytes_instead_of_a_fixed_cap() {
        let bytes = vec![0u8; 17 * 1_000_001];
        let cursor = Cursor::new(bytes.as_slice());
        assert_eq!(bounded_count(&cursor, 1_000_001, 17).unwrap(), 1_000_001);
        assert!(bounded_count(&cursor, 1_000_002, 17).is_err());
    }

    #[test]
    fn validates_hash_and_set_snapshot_payloads() {
        let hash = collection_snapshot(4, 1, &[b"f\0", b"v\0"]);
        let set = collection_snapshot(5, 1, &[b"m\0"]);
        assert!(
            matches!(&decode(&hash).unwrap()[b"key".as_slice()].value, Value::Hash(fields) if fields.get(b"f\0".as_slice()).unwrap() == b"v\0")
        );
        assert!(
            matches!(&decode(&set).unwrap()[b"key".as_slice()].value, Value::Set(members) if members.contains(b"m\0".as_slice()))
        );
        for bytes in [
            collection_snapshot(4, 2, &[b"f", b"1", b"f", b"2"]),
            collection_snapshot(5, 2, &[b"m", b"m"]),
            collection_snapshot(4, 0, &[]),
            collection_snapshot(5, 0, &[]),
            collection_snapshot(5, 1_000_000_000, &[]),
            hash[..hash.len() - 1].to_vec(),
            set[..set.len() - 1].to_vec(),
        ] {
            assert!(decode(&bytes).is_err());
        }
    }

    #[test]
    fn rejects_invalid_sorted_set_snapshot_scores_and_duplicates() {
        let mut entries = HashMap::new();
        let mut set = crate::sorted_sets::SortedSet::default();
        set.insert(b"one".to_vec(), 1.5);
        set.insert(b"two".to_vec(), f64::INFINITY);
        entries.insert(
            b"scores".to_vec(),
            Entry {
                value: Value::SortedSet(set),
                expires_at: None,
            },
        );
        let valid = encode(&entries).unwrap();
        let decoded = decode(&valid).unwrap();
        let Value::SortedSet(restored) = &decoded[b"scores".as_slice()].value else {
            panic!("expected zset")
        };
        assert_eq!(restored.get(b"one"), Some(1.5));
        assert_eq!(restored.get(b"two"), Some(f64::INFINITY));

        let mut invalid = valid.clone();
        let score_offset = valid.len() - 8;
        invalid[score_offset..].copy_from_slice(&f64::NAN.to_bits().to_be_bytes());
        assert!(decode(&invalid).is_err());

        let mut duplicate = valid.clone();
        // Replace the second member's three bytes with the first member's bytes.
        let position = duplicate
            .windows(3)
            .position(|window| window == b"two")
            .unwrap();
        duplicate[position..position + 3].copy_from_slice(b"one");
        assert!(decode(&duplicate).is_err());
    }

    #[test]
    fn array_snapshot_rejects_empty_duplicate_invalid_and_truncated_slots() {
        let mut valid = MAGIC.to_vec();
        put_u64(&mut valid, 1);
        put_bytes(&mut valid, b"array").unwrap();
        put_u64(&mut valid, u64::MAX);
        valid.push(11);
        put_u64(&mut valid, u64::MAX);
        let count_offset = valid.len();
        put_u64(&mut valid, 2);
        let first_index = valid.len();
        put_u64(&mut valid, 0);
        put_bytes(&mut valid, b"zero\0").unwrap();
        let second_index = valid.len();
        put_u64(&mut valid, u64::MAX - 1);
        put_bytes(&mut valid, b"last").unwrap();
        assert!(
            matches!(&decode(&valid).unwrap()[b"array".as_slice()].value,
            Value::Array(array) if array.next==u64::MAX && array.items.len()==2 && array.len()==u64::MAX)
        );
        let mut duplicate = valid.clone();
        duplicate[second_index..second_index + 8].copy_from_slice(&0u64.to_be_bytes());
        let mut invalid_index = valid.clone();
        invalid_index[first_index..first_index + 8].copy_from_slice(&u64::MAX.to_be_bytes());
        let mut empty = valid.clone();
        empty[count_offset..count_offset + 8].copy_from_slice(&0u64.to_be_bytes());
        let mut oversized = valid.clone();
        oversized[count_offset..count_offset + 8].copy_from_slice(&u64::MAX.to_be_bytes());
        for bytes in [
            duplicate,
            invalid_index,
            empty,
            oversized,
            valid[..valid.len() - 1].to_vec(),
        ] {
            assert!(decode(&bytes).is_err());
        }
    }

    #[test]
    fn vector_snapshot_rejects_bad_dimensions_modes_values_and_duplicates() {
        let mut valid = MAGIC.to_vec();
        put_u64(&mut valid, 1);
        put_bytes(&mut valid, b"key").unwrap();
        put_u64(&mut valid, u64::MAX);
        valid.push(10);
        let dimension_offset = valid.len();
        put_u64(&mut valid, 2);
        let mode_offset = valid.len();
        valid.push(0);
        let count_offset = valid.len();
        put_u64(&mut valid, 1);
        put_bytes(&mut valid, b"member").unwrap();
        let values = [1f32.to_le_bytes(), 0f32.to_le_bytes()].concat();
        put_bytes(&mut valid, &values).unwrap();
        assert!(
            matches!(&decode(&valid).unwrap()[b"key".as_slice()].value, Value::VectorSet(set) if set.dimensions == 2 && set.members.contains_key(b"member".as_slice()))
        );

        let mut bad_dimension = valid.clone();
        bad_dimension[dimension_offset..dimension_offset + 8].copy_from_slice(&0u64.to_be_bytes());
        let mut bad_mode = valid.clone();
        bad_mode[mode_offset] = 2;
        let mut nan = valid.clone();
        let value_offset = nan.len() - 8;
        nan[value_offset..value_offset + 4].copy_from_slice(&f32::NAN.to_le_bytes());
        let mut duplicate = valid.clone();
        duplicate[count_offset..count_offset + 8].copy_from_slice(&2u64.to_be_bytes());
        put_bytes(&mut duplicate, b"member").unwrap();
        put_bytes(&mut duplicate, &values).unwrap();
        for invalid in [
            bad_dimension,
            bad_mode,
            nan,
            duplicate,
            valid[..valid.len() - 1].to_vec(),
        ] {
            assert!(decode(&invalid).is_err());
        }
    }

    #[test]
    fn vector_attribute_snapshot_round_trips_and_rejects_damaged_input() {
        let mut valid = MAGIC.to_vec();
        put_u64(&mut valid, 1);
        put_bytes(&mut valid, b"key").unwrap();
        put_u64(&mut valid, u64::MAX);
        let kind_offset = valid.len();
        valid.push(12);
        let dimension_offset = valid.len();
        put_u64(&mut valid, 2);
        let mode_offset = valid.len();
        valid.push(0);
        let count_offset = valid.len();
        put_u64(&mut valid, 2);
        let values = [1f32.to_le_bytes(), 0f32.to_le_bytes()].concat();
        put_bytes(&mut valid, b"a").unwrap();
        put_bytes(&mut valid, &values).unwrap();
        let value_offset = valid.len() - 8;
        put_bytes(&mut valid, b"text\0").unwrap();
        put_bytes(&mut valid, b"b").unwrap();
        let second_member = valid.len() - 1;
        put_bytes(&mut valid, &values).unwrap();
        let last_attribute = valid.len();
        put_bytes(&mut valid, b"").unwrap();

        let decoded = decode(&valid).unwrap();
        let Value::VectorSet(set) = &decoded[b"key".as_slice()].value else {
            panic!("expected vector set")
        };
        assert_eq!(set.members[b"a".as_slice()].attribute, b"text\0");
        assert!(set.members[b"b".as_slice()].attribute.is_empty());
        assert_eq!(encode(&decoded).unwrap(), valid);

        let damage = |offset: usize, bytes: &[u8]| {
            let mut damaged = valid.clone();
            damaged[offset..offset + bytes.len()].copy_from_slice(bytes);
            damaged
        };
        for invalid in [
            damage(kind_offset, &[10]),
            damage(dimension_offset, &0u64.to_be_bytes()),
            damage(mode_offset, &[2]),
            damage(count_offset, &0u64.to_be_bytes()),
            damage(count_offset, &3u64.to_be_bytes()),
            damage(count_offset, &u64::MAX.to_be_bytes()),
            damage(value_offset, &f32::NAN.to_le_bytes()),
            damage(second_member, b"a"),
            damage(last_attribute, &1u64.to_be_bytes()),
            damage(last_attribute, &u64::MAX.to_be_bytes()),
            valid[..last_attribute].to_vec(),
            valid[..valid.len() - 1].to_vec(),
        ] {
            assert!(decode(&invalid).is_err());
        }
    }
}
