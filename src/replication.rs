// SPDX-License-Identifier: AGPL-3.0-only
use crate::{persistence, Entry};
use std::collections::{HashMap, HashSet};
use std::io::{self, Cursor};
use std::path::Path;

const MAGIC: &[u8; 8] = b"RERUREP2";
pub const MAX_FRAME: usize = 512 * 1024 * 1024;

pub enum Update<'a> {
    Full {
        entries: HashMap<Vec<u8>, Entry>,
        snapshot: &'a [u8],
    },
    Delta {
        changed_keys: HashSet<Vec<u8>>,
        entries: HashMap<Vec<u8>, Entry>,
    },
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid ReRu replication frame")
}

pub fn encode(snapshot: &[u8], changed_keys: Option<&[Vec<u8>]>) -> io::Result<Vec<u8>> {
    let mut bytes = MAGIC.to_vec();
    bytes.push(u8::from(changed_keys.is_some()));
    let keys = changed_keys.unwrap_or(&[]);
    bytes.extend((keys.len() as u64).to_be_bytes());
    for key in keys {
        bytes.extend((key.len() as u64).to_be_bytes());
        bytes.extend(key);
        if bytes.len() > MAX_FRAME {
            return Err(invalid());
        }
    }
    if bytes
        .len()
        .checked_add(snapshot.len())
        .is_none_or(|len| len > MAX_FRAME)
    {
        return Err(invalid());
    }
    bytes.extend(snapshot);
    Ok(bytes)
}

pub fn decode(bytes: &[u8]) -> io::Result<Update<'_>> {
    if bytes.len() > MAX_FRAME || !bytes.starts_with(MAGIC) || bytes.len() < 17 {
        return Err(invalid());
    }
    let full_sync = match bytes[8] {
        0 => true,
        1 => false,
        _ => return Err(invalid()),
    };
    let mut cursor = Cursor::new(bytes);
    cursor.set_position(9);
    let count = persistence::read_u64(&mut cursor)?;
    if count > (bytes.len().saturating_sub(17) / 8) as u64
        || (full_sync && count != 0)
        || (!full_sync && count == 0)
    {
        return Err(invalid());
    }
    let mut changed_keys = HashSet::new();
    for _ in 0..count {
        if !changed_keys.insert(persistence::read_bytes(&mut cursor)?) {
            return Err(invalid());
        }
    }
    let snapshot = &bytes[cursor.position() as usize..];
    let entries = persistence::decode(snapshot)?;
    if full_sync {
        return Ok(Update::Full { entries, snapshot });
    }
    if entries.keys().any(|key| !changed_keys.contains(key)) {
        return Err(invalid());
    }
    Ok(Update::Delta {
        changed_keys,
        entries,
    })
}

pub fn apply_delta(
    current: &mut HashMap<Vec<u8>, Entry>,
    changed_keys: &HashSet<Vec<u8>>,
    mut changes: HashMap<Vec<u8>, Entry>,
    snapshot_path: Option<&Path>,
) -> io::Result<()> {
    let mut previous = Vec::new();
    for key in changed_keys {
        let old = match changes.remove_entry(key) {
            Some((key, entry)) => current.insert(key, entry),
            None => current.remove(key),
        };
        if snapshot_path.is_some() {
            previous.push((key, old));
        }
    }
    if let Some(path) = snapshot_path {
        // The caller holds the command gate and dataset lock. Restore the old
        // state before releasing either lock if the new snapshot cannot be saved.
        if let Err(error) =
            persistence::encode(current).and_then(|bytes| persistence::save(path, &bytes))
        {
            for (key, old) in previous {
                match old {
                    Some(entry) => {
                        current.insert(key.clone(), entry);
                    }
                    None => {
                        current.remove(key);
                    }
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_frame_metadata_and_preserves_binary_keys() {
        let snapshot = persistence::encode(&HashMap::new()).unwrap();
        let key = b"key\0data".to_vec();
        let bytes = encode(&snapshot, Some(std::slice::from_ref(&key))).unwrap();
        let Update::Delta {
            changed_keys,
            entries,
        } = decode(&bytes).unwrap()
        else {
            panic!("expected delta");
        };
        assert_eq!(changed_keys, HashSet::from([key.clone()]));
        assert!(entries.is_empty());
        assert!(decode(&encode(&snapshot, Some(&[key.clone(), key])).unwrap()).is_err());
        let mut invalid = bytes.clone();
        invalid[8] = 3;
        assert!(decode(&invalid).is_err());
        invalid[8] = 0;
        assert!(decode(&invalid).is_err());
        assert!(decode(&bytes[..20]).is_err());
    }
}
