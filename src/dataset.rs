// SPDX-License-Identifier: AGPL-3.0-only
use crate::{persistence, Entry};
use std::collections::hash_map::Entry as MapEntry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::ops::{Bound, Deref};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Default)]
pub(crate) struct Dataset {
    entries: HashMap<Vec<u8>, Entry>,
    expired_keys: HashSet<Vec<u8>>,
    // A rollback snapshot shares the index until key membership changes.
    scan: Arc<ScanIndex>,
}

#[derive(Clone, Default)]
struct ScanIndex {
    tokens: HashMap<Arc<[u8]>, u64>,
    keys: BTreeMap<u64, Arc<[u8]>>,
    next: u64,
}

impl ScanIndex {
    fn insert(&mut self, key: &[u8]) {
        // An odd stride cycles through the u64 space and distributes new keys
        // across it. Zero is reserved for the start and end of an iteration.
        loop {
            self.next = self.next.wrapping_add(0x9e37_79b9_7f4a_7c15);
            if self.next != 0 && !self.keys.contains_key(&self.next) {
                break;
            }
        }
        let key: Arc<[u8]> = Arc::from(key);
        self.keys.insert(self.next, Arc::clone(&key));
        self.tokens.insert(key, self.next);
    }

    fn remove(&mut self, key: &[u8]) {
        if let Some(token) = self.tokens.remove(key) {
            self.keys.remove(&token);
        }
    }

    fn sync(&mut self, key: &[u8], present: bool) {
        if !present {
            self.remove(key);
        } else if !self.tokens.contains_key(key) {
            self.insert(key);
        }
    }
}

// Immutable dereferencing keeps the existing persistence and lookup APIs.
// All key membership changes go through Dataset so SCAN stays in sync.
impl Deref for Dataset {
    type Target = HashMap<Vec<u8>, Entry>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl From<HashMap<Vec<u8>, Entry>> for Dataset {
    fn from(entries: HashMap<Vec<u8>, Entry>) -> Self {
        let mut dataset = Self::default();
        dataset.replace(entries);
        dataset
    }
}

impl Dataset {
    pub fn insert(&mut self, key: Vec<u8>, value: Entry) -> Option<Entry> {
        match self.entries.entry(key) {
            MapEntry::Occupied(mut entry) => Some(entry.insert(value)),
            MapEntry::Vacant(entry) => {
                Arc::make_mut(&mut self.scan).insert(entry.key());
                entry.insert(value);
                None
            }
        }
    }

    pub fn get_or_insert_with(
        &mut self,
        key: Vec<u8>,
        create: impl FnOnce() -> Entry,
    ) -> &mut Entry {
        match self.entries.entry(key) {
            MapEntry::Occupied(entry) => entry.into_mut(),
            MapEntry::Vacant(entry) => {
                let value = create();
                Arc::make_mut(&mut self.scan).insert(entry.key());
                entry.insert(value)
            }
        }
    }

    pub fn get_mut(&mut self, key: &[u8]) -> Option<&mut Entry> {
        self.entries.get_mut(key)
    }

    pub fn remove(&mut self, key: &[u8]) -> Option<Entry> {
        let entry = self.entries.remove(key)?;
        Arc::make_mut(&mut self.scan).remove(key);
        Some(entry)
    }

    pub fn mark_expired(&mut self, key: &[u8]) {
        self.expired_keys.insert(key.to_vec());
    }

    pub fn take_expired_keys(&mut self) -> HashSet<Vec<u8>> {
        std::mem::take(&mut self.expired_keys)
    }

    pub fn clear_expired_keys(&mut self) {
        self.expired_keys.clear();
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.expired_keys.clear();
        let scan = Arc::make_mut(&mut self.scan);
        scan.tokens.clear();
        scan.keys.clear();
    }

    pub fn snapshot(&self) -> HashMap<Vec<u8>, Entry> {
        self.entries.clone()
    }

    pub fn replace(&mut self, entries: HashMap<Vec<u8>, Entry>) {
        // Preserve cursors for keys shared by the old and new replica state.
        self.expired_keys.clear();
        let scan = Arc::make_mut(&mut self.scan);
        scan.tokens.retain(|key, token| {
            if entries.contains_key(key.as_ref()) {
                true
            } else {
                scan.keys.remove(token);
                false
            }
        });
        for key in entries.keys() {
            scan.sync(key, true);
        }
        self.entries = entries;
    }

    pub fn scan_after(&self, cursor: u64) -> impl Iterator<Item = (u64, &[u8], &Entry)> {
        self.scan
            .keys
            .range((Bound::Excluded(cursor), Bound::Unbounded))
            .map(|(&token, key)| (token, key.as_ref(), &self.entries[key.as_ref()]))
    }

    pub fn apply_delta(
        &mut self,
        changed_keys: &HashSet<Vec<u8>>,
        mut changes: HashMap<Vec<u8>, Entry>,
        snapshot_path: Option<&Path>,
    ) -> io::Result<()> {
        let mut previous = Vec::new();
        for key in changed_keys {
            let old = match changes.remove_entry(key) {
                Some((key, entry)) => self.entries.insert(key, entry),
                None => self.entries.remove(key),
            };
            if snapshot_path.is_some() {
                previous.push((key, old));
            }
        }
        if let Some(path) = snapshot_path {
            if let Err(error) =
                persistence::encode(&self.entries).and_then(|bytes| persistence::save(path, &bytes))
            {
                for (key, old) in previous {
                    match old {
                        Some(entry) => {
                            self.entries.insert(key.clone(), entry);
                        }
                        None => {
                            self.entries.remove(key);
                        }
                    }
                }
                return Err(error);
            }
        }
        // A failed disk write leaves both the entries and their tokens intact.
        let scan = Arc::make_mut(&mut self.scan);
        for key in changed_keys {
            scan.sync(key, self.entries.contains_key(key));
        }
        Ok(())
    }
}
