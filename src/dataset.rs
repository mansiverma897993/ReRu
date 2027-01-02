// SPDX-License-Identifier: AGPL-3.0-only
use crate::{eviction::entry_bytes, persistence, Entry};
use std::collections::hash_map::Entry as MapEntry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::ops::{Bound, Deref};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone)]
pub(crate) struct Dataset {
    entries: HashMap<Vec<u8>, Entry>,
    expired_keys: HashSet<Vec<u8>>,
    track_expired_keys: bool,
    // A rollback snapshot shares the index until key membership changes.
    scan: Arc<ScanIndex>,
    memory: LogicalMemory,
    // Values edited through &mut are charged once at the next memory query.
    // Repeated edits between queries only need the original and final sizes.
    edited: HashSet<Vec<u8>>,
}

#[derive(Clone, Default)]
struct LogicalMemory {
    bytes: u128,
    // The last estimated size of each clean entry. Keep expired entries here
    // until removal or editing, even after their deadline bucket is deducted.
    charged: HashMap<Vec<u8>, usize>,
    // Multiple keys may have the same deadline. Drop each bucket once, even
    // on replicas, where logically expired entries may stay in the map.
    deadlines: BTreeMap<Instant, u128>,
    expired_through: Option<Instant>,
}

impl LogicalMemory {
    fn add(&mut self, key: &[u8], entry: &Entry) {
        let bytes = entry_bytes(key, entry);
        let previous = self.charged.insert(key.to_vec(), bytes);
        debug_assert!(previous.is_none());
        let bytes = bytes as u128;
        if let Some(deadline) = entry.expires_at {
            if self.expired_through.is_some_and(|now| deadline.at <= now) {
                return;
            }
            *self.deadlines.entry(deadline.at).or_default() += bytes;
        }
        self.bytes += bytes;
    }

    fn remove(&mut self, key: &[u8], expires_at: Option<Instant>) {
        let bytes = self.charged.remove(key).expect("entry must be charged") as u128;
        if let Some(deadline) = expires_at {
            if self.expired_through.is_some_and(|now| deadline <= now) {
                return;
            }
            let bucket = self.deadlines.get_mut(&deadline).unwrap();
            *bucket -= bytes;
            if *bucket == 0 {
                self.deadlines.remove(&deadline);
            }
        }
        self.bytes -= bytes;
    }

    fn live_bytes(&mut self, now: Instant) -> usize {
        debug_assert!(self.expired_through.is_none_or(|previous| previous <= now));
        while self
            .deadlines
            .first_key_value()
            .is_some_and(|(at, _)| *at <= now)
        {
            let (_, expired) = self.deadlines.pop_first().unwrap();
            self.bytes -= expired;
        }
        self.expired_through = Some(now);
        usize::try_from(self.bytes).unwrap_or(usize::MAX)
    }
}

impl Default for Dataset {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            expired_keys: HashSet::new(),
            track_expired_keys: true,
            scan: Arc::default(),
            memory: LogicalMemory::default(),
            edited: HashSet::new(),
        }
    }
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
    pub fn logical_bytes_at(&mut self, now: Instant) -> usize {
        for key in self.edited.drain() {
            self.memory.add(&key, &self.entries[&key]);
        }
        // Reuse small allocations, but don't let an earlier large batch make
        // later memory queries scan a large table of empty buckets.
        const MAX_RETAINED_EDIT_CAPACITY: usize = 1024;
        if self.edited.capacity() > MAX_RETAINED_EDIT_CAPACITY {
            self.edited = HashSet::new();
        }
        self.memory.live_bytes(now)
    }

    pub fn insert(&mut self, key: Vec<u8>, value: Entry) -> Option<Entry> {
        match self.entries.entry(key) {
            MapEntry::Occupied(mut entry) => {
                if !self.edited.remove(entry.key()) {
                    self.memory.remove(
                        entry.key(),
                        entry.get().expires_at.map(|deadline| deadline.at),
                    );
                }
                self.memory.add(entry.key(), &value);
                Some(entry.insert(value))
            }
            MapEntry::Vacant(entry) => {
                self.memory.add(entry.key(), &value);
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
        let was_clean = !self.edited.contains(&key);
        if was_clean {
            self.edited.insert(key.clone());
        }
        match self.entries.entry(key) {
            MapEntry::Occupied(entry) => {
                if was_clean {
                    self.memory.remove(
                        entry.key(),
                        entry.get().expires_at.map(|deadline| deadline.at),
                    );
                }
                entry.into_mut()
            }
            MapEntry::Vacant(entry) => {
                let value = create();
                Arc::make_mut(&mut self.scan).insert(entry.key());
                entry.insert(value)
            }
        }
    }

    pub fn get_mut(&mut self, key: &[u8]) -> Option<&mut Entry> {
        let entry = self.entries.get_mut(key)?;
        if !self.edited.contains(key) {
            self.memory
                .remove(key, entry.expires_at.map(|deadline| deadline.at));
            self.edited.insert(key.to_vec());
        }
        Some(entry)
    }

    pub fn remove(&mut self, key: &[u8]) -> Option<Entry> {
        let entry = self.entries.remove(key)?;
        if !self.edited.remove(key) {
            self.memory
                .remove(key, entry.expires_at.map(|deadline| deadline.at));
        }
        Arc::make_mut(&mut self.scan).remove(key);
        Some(entry)
    }

    pub fn mark_expired(&mut self, key: &[u8]) {
        if self.track_expired_keys {
            self.expired_keys.insert(key.to_vec());
        }
    }

    pub fn disable_expired_key_tracking(&mut self) {
        self.track_expired_keys = false;
        self.expired_keys.clear();
    }

    pub fn take_expired_keys(&mut self) -> HashSet<Vec<u8>> {
        std::mem::take(&mut self.expired_keys)
    }

    pub fn clear(&mut self) {
        self.edited = HashSet::new();
        self.memory = LogicalMemory::default();
        self.entries.clear();
        self.expired_keys.clear();
        let scan = Arc::make_mut(&mut self.scan);
        scan.tokens.clear();
        scan.keys.clear();
    }

    /// Take out every key and value, leaving an empty dataset. New keys carry on
    /// from the same SCAN position, as they do after `clear`.
    pub fn detach(&mut self) -> Self {
        let next = self.scan.next;
        let detached = std::mem::take(self);
        Arc::make_mut(&mut self.scan).next = next;
        detached
    }

    pub fn snapshot(&self) -> HashMap<Vec<u8>, Entry> {
        self.entries.clone()
    }

    pub fn replace(&mut self, entries: HashMap<Vec<u8>, Entry>) {
        // Preserve cursors for keys shared by the old and new replica state.
        self.expired_keys.clear();
        self.edited = HashSet::new();
        let scan = Arc::make_mut(&mut self.scan);
        scan.tokens.retain(|key, token| {
            if entries.contains_key(key.as_ref()) {
                true
            } else {
                scan.keys.remove(token);
                false
            }
        });
        self.memory = LogicalMemory::default();
        for (key, entry) in &entries {
            scan.sync(key, true);
            self.memory.add(key, entry);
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
            previous.push((key, old));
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
        for (key, old) in previous {
            if let Some(old) = old {
                if !self.edited.remove(key) {
                    self.memory
                        .remove(key, old.expires_at.map(|deadline| deadline.at));
                }
            }
            let new = self.entries.get(key);
            if let Some(entry) = new {
                self.memory.add(key, entry);
            }
            scan.sync(key, new.is_some());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::{FieldDeadline, HashValue};
    use crate::{eviction::dataset_bytes_at, Deadline, Value};
    use std::time::Duration;

    fn string(bytes: &[u8], expires_at: Option<Instant>) -> Entry {
        Entry {
            value: Value::String(bytes.to_vec()),
            expires_at: expires_at.map(|at| Deadline { at, unix_ms: 0 }),
        }
    }

    fn check(dataset: &mut Dataset, now: Instant) {
        assert_eq!(
            dataset.logical_bytes_at(now),
            dataset_bytes_at(dataset, now)
        );
    }

    #[test]
    fn reconciliation_does_not_retain_large_dirty_key_history() {
        let now = Instant::now();
        let mut small_batch_capacities = Vec::new();
        for history in [100_u32, 250_000] {
            let mut dataset = Dataset::default();
            for index in 0..history {
                dataset.get_or_insert_with(index.to_le_bytes().to_vec(), || string(b"old", None));
            }
            assert_eq!(dataset.edited.len(), history as usize);
            let original_capacity = dataset.edited.capacity();
            check(&mut dataset, now);
            assert!(dataset.edited.is_empty());
            if history == 100 {
                assert_eq!(dataset.edited.capacity(), original_capacity);
            } else {
                assert_eq!(dataset.edited.capacity(), 0);
            }

            for index in 0_u32..100 {
                dataset.get_mut(&index.to_le_bytes()).unwrap().value =
                    Value::String(b"a longer value".to_vec());
            }
            small_batch_capacities.push(dataset.edited.capacity());
            check(&mut dataset, now);
        }
        assert_eq!(small_batch_capacities[0], small_batch_capacities[1]);
    }

    #[test]
    fn reconciliation_discards_large_empty_dirty_set_after_removal() {
        let mut dataset = Dataset::default();
        dataset.get_or_insert_with(b"old".to_vec(), || string(b"dirty", None));
        dataset.edited.reserve(250_000);
        dataset.remove(b"old");
        assert!(dataset.edited.is_empty());
        assert!(dataset.edited.capacity() >= 250_000);

        check(&mut dataset, Instant::now());
        assert_eq!(dataset.edited.capacity(), 0);
    }

    #[test]
    fn clear_and_replace_discard_large_dirty_key_capacity() {
        let now = Instant::now();
        for replace in [false, true] {
            for remove_dirty in [false, true] {
                let mut dataset = Dataset::default();
                dataset.get_or_insert_with(b"old".to_vec(), || string(b"dirty", None));
                dataset.edited.reserve(250_000);
                assert!(dataset.edited.capacity() >= 250_000);
                if remove_dirty {
                    dataset.remove(b"old");
                    assert!(dataset.edited.is_empty());
                }

                if replace {
                    dataset.replace(HashMap::from([(
                        b"new".to_vec(),
                        string(b"replacement", None),
                    )]));
                } else {
                    dataset.clear();
                    dataset.insert(b"new".to_vec(), string(b"replacement", None));
                }
                assert!(dataset.edited.is_empty());
                assert_eq!(dataset.edited.capacity(), 0);
                dataset.get_mut(b"new").unwrap().value = Value::String(b"edited".to_vec());
                check(&mut dataset, now);
            }
        }
    }

    #[test]
    fn logical_bytes_follow_edits_and_expiry_before_physical_removal() {
        let mut dataset = Dataset::default();
        let start = Instant::now();
        let early = start + Duration::from_secs(1);
        let late = start + Duration::from_secs(2);
        dataset.insert(b"a".to_vec(), string(b"one", Some(early)));
        dataset.insert(b"b".to_vec(), string(b"larger", Some(early)));
        dataset
            .get_or_insert_with(b"c".to_vec(), || string(b"", None))
            .value = Value::List(vec![b"member".to_vec()].into());
        check(&mut dataset, start);
        dataset
            .get_mut(b"b")
            .unwrap()
            .expires_at
            .as_mut()
            .unwrap()
            .at = late;
        check(&mut dataset, early);
        assert_eq!(dataset.len(), 3);
        // Editing a logically expired replica entry can make it live again.
        dataset.get_mut(b"a").unwrap().expires_at = None;
        check(&mut dataset, early);
        dataset
            .get_or_insert_with(b"c".to_vec(), || unreachable!())
            .value = Value::String(b"overwritten".to_vec());
        check(&mut dataset, late);
        dataset.remove(b"b");
        dataset.remove(b"absent");
        dataset.insert(b"a".to_vec(), string(b"old deadline", Some(early)));
        check(&mut dataset, late);
        dataset.clear();
        check(&mut dataset, late);
    }

    #[test]
    fn charged_sizes_survive_expiry_edits_and_replacement() {
        let mut dataset = Dataset::default();
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        dataset.insert(b"a".to_vec(), string(b"one", Some(deadline)));
        dataset.insert(b"b".to_vec(), string(b"larger", Some(deadline)));
        dataset.insert(b"keep".to_vec(), string(b"value", None));
        check(&mut dataset, now);

        // Removing one of two entries in the same deadline bucket must leave
        // the other's contribution intact until the deadline passes.
        dataset.remove(b"a");
        check(&mut dataset, now);
        dataset.insert(b"a".to_vec(), string(b"replaced", Some(deadline)));
        check(&mut dataset, deadline);
        dataset.remove(b"a");
        check(&mut dataset, deadline);

        // An already expired clean entry can be replaced with another expired
        // entry, then made live and removed while still dirty.
        dataset.insert(b"b".to_vec(), string(b"expired", Some(deadline)));
        check(&mut dataset, deadline);
        dataset.get_mut(b"b").unwrap().expires_at = None;
        check(&mut dataset, deadline);
        dataset.get_mut(b"b").unwrap().value = Value::String(b"edited".to_vec());
        dataset.remove(b"b");
        check(&mut dataset, deadline);

        dataset.get_mut(b"keep").unwrap().value = Value::String(b"dirty".to_vec());
        dataset.insert(b"keep".to_vec(), string(b"new", None));
        check(&mut dataset, deadline);
        dataset.remove(b"keep");
        check(&mut dataset, deadline);
    }

    #[test]
    fn replica_accounting_changes_only_when_the_delta_is_committed() {
        let now = Instant::now();
        let a = b"a".to_vec();
        let b = b"b".to_vec();
        let c = b"c".to_vec();
        let mut dataset = Dataset::from(HashMap::from([
            (a.clone(), string(b"first", None)),
            (b.clone(), string(b"second", None)),
        ]));
        dataset.get_mut(&b).unwrap().value = Value::String(b"edited".to_vec());
        let keys = HashSet::from([a.clone(), b.clone(), c.clone()]);
        let changes = HashMap::from([
            (a.clone(), string(b"larger than before", None)),
            (c.clone(), string(b"new", None)),
        ]);
        // A regular file can't be the parent directory of a snapshot.
        let invalid = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("Cargo.toml")
            .join("snapshot");
        assert!(dataset
            .apply_delta(&keys, changes.clone(), Some(&invalid))
            .is_err());
        assert!(dataset.contains_key(&b) && !dataset.contains_key(&c));
        check(&mut dataset, now);
        dataset.apply_delta(&keys, changes, None).unwrap();
        assert!(!dataset.contains_key(&b) && dataset.contains_key(&c));
        check(&mut dataset, now);
        dataset.replace(HashMap::from([(a, string(b"reload", None))]));
        check(&mut dataset, now);
    }

    #[test]
    fn passive_expiry_tracks_changes_and_preserves_accounting() {
        let now = Instant::now();
        let deadline = FieldDeadline {
            at: now,
            unix_ms: 0,
        };
        let mut partial = HashValue::default();
        partial.insert(b"old".to_vec(), b"expired".to_vec());
        partial.insert(b"keep".to_vec(), b"live".to_vec());
        partial.set_deadline(b"old", Some(deadline));
        let mut empty = HashValue::default();
        empty.insert(b"old".to_vec(), b"expired".to_vec());
        empty.set_deadline(b"old", Some(deadline));
        let mut live = HashValue::default();
        live.insert(b"keep".to_vec(), b"live".to_vec());

        let mut dataset = Dataset::default();
        for (key, hash) in [
            (b"partial".as_slice(), partial),
            (b"empty".as_slice(), empty),
            (b"live".as_slice(), live),
        ] {
            dataset.insert(
                key.to_vec(),
                Entry {
                    value: Value::Hash(hash),
                    expires_at: None,
                },
            );
        }
        dataset.insert(b"expired".to_vec(), string(b"value", Some(now)));
        dataset.logical_bytes_at(Instant::now());

        crate::remove_expired(&mut dataset, b"live");
        assert!(!dataset.edited.contains(b"live".as_slice()));
        crate::remove_expired(&mut dataset, b"partial");
        crate::remove_expired(&mut dataset, b"empty");
        crate::remove_expired(&mut dataset, b"expired");
        assert!(matches!(
            &dataset.get(b"partial".as_slice()).unwrap().value,
            Value::Hash(hash) if hash.len() == 1 && hash.contains_key(b"keep".as_slice())
        ));
        assert!(!dataset.contains_key(b"empty".as_slice()));
        assert!(!dataset.contains_key(b"expired".as_slice()));
        assert_eq!(
            dataset.take_expired_keys(),
            HashSet::from([b"partial".to_vec(), b"empty".to_vec(), b"expired".to_vec()])
        );
        check(&mut dataset, Instant::now());
    }

    #[test]
    fn disabled_expiry_tracking_drops_existing_records_and_ignores_new_ones() {
        let mut dataset = Dataset::default();
        dataset.mark_expired(b"before");
        dataset.disable_expired_key_tracking();
        dataset.mark_expired(b"after");

        assert!(dataset.take_expired_keys().is_empty());
    }
}
