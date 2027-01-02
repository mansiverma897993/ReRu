// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod aof;
mod arrays;
mod auth;
mod bitmaps;
mod cache;
mod clients;
mod cluster;
mod collections;
mod command_stats;
mod command_table;
mod connection;
mod dataset;
mod eviction;
mod expiry;
mod geo;
mod hyperloglog;
mod json_documents;
mod keyspace;
mod latency;
mod lazy_free;
mod list_ops;
mod persistence;
mod protocol;
mod pubsub;
mod rdb;
mod replication;
mod slowlog;
mod sort;
mod sorted_sets;
mod stream_groups;
mod streams;
mod vector_sets;
mod waiters;

use dataset::Dataset;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use waiters::{Interest, Waiter};

#[derive(Clone)]
enum Value {
    String(Vec<u8>),
    List(VecDeque<Vec<u8>>),
    Stream(streams::Stream),
    Hash(collections::HashValue),
    Set(HashSet<Vec<u8>>),
    SortedSet(sorted_sets::SortedSet),
    VectorSet(vector_sets::VectorSet),
    Array(arrays::SparseArray),
    JsonDocument(json_documents::Document),
}

/// A key deadline: the monotonic instant used for expiry decisions and the
/// wall-clock millisecond Redis reports from EXPIRETIME/PEXPIRETIME.
#[derive(Clone, Copy)]
pub(crate) struct Deadline {
    pub(crate) at: Instant,
    pub(crate) unix_ms: i64,
}

impl Deadline {
    pub(crate) fn is_live_at(self, now: Instant) -> bool {
        self.at > now
    }

    pub(crate) fn remaining_ms_at(self, now: Instant) -> u128 {
        self.at.saturating_duration_since(now).as_millis()
    }
}

/// Current wall-clock milliseconds since the Unix epoch.
pub(crate) fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

#[derive(Clone)]
struct Entry {
    value: Value,
    expires_at: Option<Deadline>,
}

impl Entry {
    fn is_live_at(&self, now: Instant) -> bool {
        self.expires_at
            .is_none_or(|deadline| deadline.is_live_at(now))
            && !matches!(&self.value, Value::Hash(hash) if !hash.has_live_fields(now))
    }
}

struct SharedStore {
    started_at: Instant,
    entries: Mutex<Dataset>,
    changed: Condvar,
    waiters: waiters::Queues,
    command_gate: Mutex<()>,
    snapshot_path: Option<PathBuf>,
    aof_path: Option<PathBuf>,
    aof_state: aof::State,
    aof_rewrite: aof::Rewrite,
    auth: auth::Settings,
    rdb: rdb::Persistence,
    replicas: Mutex<Vec<replication::Downstream>>,
    role: replication::Role,
    watched_keys: Mutex<HashMap<Vec<u8>, WatchRegistration>>,
    pending_keys: Mutex<HashSet<Vec<u8>>>,
    staged_keys: Mutex<Option<HashSet<Vec<u8>>>>,
    eviction: eviction::Eviction,
    expiry: expiry::Expiry,
    latency: latency::Monitor,
    lazy_free: lazy_free::LazyFree,
    slowlog: slowlog::SlowLog,
    command_stats: command_stats::CommandStats,
    clients: Arc<clients::Limits>,
    client_registry: clients::Registry,
    pubsub: pubsub::Hub,
    cluster: Option<cluster::Cluster>,
    bound_address: SocketAddr,
}

#[derive(Default)]
struct WatchRegistration {
    revision: u64,
    clients: usize,
}

struct ClientWatches {
    store: Store,
    keys: HashMap<Vec<u8>, (u64, Option<Deadline>)>,
}

impl ClientWatches {
    fn new(store: Store) -> Self {
        Self {
            store,
            keys: HashMap::new(),
        }
    }

    // Caller holds command_gate so registration and EXEC observe one command order.
    fn watch(&mut self, keys: &[Vec<u8>]) {
        let mut entries = self.store.entries.lock().unwrap();
        for key in keys {
            remove_expired(&mut entries, key);
        }
        let mut registry = self.store.watched_keys.lock().unwrap();
        for key in keys {
            if self.keys.contains_key(key) {
                continue;
            }
            let registration = registry.entry(key.clone()).or_default();
            registration.clients += 1;
            self.keys.insert(
                key.clone(),
                (
                    registration.revision,
                    entries.get(key).and_then(|entry| entry.expires_at),
                ),
            );
        }
    }

    fn changed(&self) -> bool {
        let registry = self.store.watched_keys.lock().unwrap();
        self.keys.iter().any(|(key, (revision, expiry))| {
            registry
                .get(key)
                .is_none_or(|item| item.revision != *revision)
                || expiry.is_some_and(|deadline| Instant::now() >= deadline.at)
        })
    }

    fn clear(&mut self) {
        let mut registry = self.store.watched_keys.lock().unwrap();
        for key in self.keys.keys() {
            if let Some(registration) = registry.get_mut(key) {
                registration.clients -= 1;
                if registration.clients == 0 {
                    registry.remove(key);
                }
            }
        }
        self.keys.clear();
    }
}

impl Drop for ClientWatches {
    fn drop(&mut self) {
        self.clear();
    }
}

fn mark_modified(store: &Store, key: &[u8]) {
    let mut staged = store.staged_keys.lock().unwrap();
    if let Some(keys) = staged.as_mut() {
        keys.insert(key.to_vec());
        return;
    }
    drop(staged);
    store.changed.notify_all();
    store.eviction.note_modified(key);
    mark_evicted(store, key);
}

fn mark_evicted(store: &Store, key: &[u8]) {
    let mut staged = store.staged_keys.lock().unwrap();
    if let Some(keys) = staged.as_mut() {
        keys.insert(key.to_vec());
        return;
    }
    drop(staged);
    store.pending_keys.lock().unwrap().insert(key.to_vec());
    invalidate_watch(store, key);
}

fn invalidate_watch(store: &Store, key: &[u8]) {
    if let Some(registration) = store.watched_keys.lock().unwrap().get_mut(key) {
        registration.revision = registration.revision.wrapping_add(1);
    }
}

type Store = Arc<SharedStore>;

impl SharedStore {
    fn read_only(&self) -> bool {
        self.role.is_replica()
    }
}

const READONLY_ERROR: &[u8] = b"-READONLY You can't write against a read only replica.\r\n";

/// Whether the current role refuses this client command. CONFIG SET changes
/// this server's settings, not the dataset. The answer is only stable while the
/// caller holds command_gate.
fn write_denied(command: &[Vec<u8>], store: &Store) -> bool {
    store.read_only()
        && is_mutating(command)
        && !(command[0].eq_ignore_ascii_case(b"CONFIG")
            && command
                .get(1)
                .is_some_and(|name| name.eq_ignore_ascii_case(b"SET")))
}

fn connection_closed(probe: Option<&clients::DisconnectProbe>) -> bool {
    probe.is_some_and(clients::DisconnectProbe::disconnected)
}

fn client_killed(probe: Option<&clients::DisconnectProbe>) -> bool {
    probe.is_some_and(clients::DisconnectProbe::killed)
}

/// The reply a waiting command produces when it stops without data: its
/// normal timeout reply, or the Redis error requested by CLIENT UNBLOCK ERROR.
pub(crate) fn blocking_timeout_reply(probe: Option<&clients::DisconnectProbe>) -> Vec<u8> {
    if probe.is_some_and(clients::DisconnectProbe::unblocked_with_error) {
        b"-UNBLOCKED client unblocked via CLIENT UNBLOCK\r\n".to_vec()
    } else {
        b"*-1\r\n".to_vec()
    }
}

// Keep the dataset lock in the Condvar wait, but wake often enough to detect
// a disconnected blocking client even when no key changes. No monitor thread
// or queued waiter survives the connection. Callers probe the socket before they
// take the gate again, never here: a slow client would hold the dataset lock.
fn wait_for_change<'a>(
    store: &Store,
    entries: MutexGuard<'a, Dataset>,
    deadline: Option<Instant>,
    probe: Option<&clients::DisconnectProbe>,
) -> Option<MutexGuard<'a, Dataset>> {
    let remaining = deadline.map(|end| end.saturating_duration_since(Instant::now()));
    if remaining.is_some_and(|duration| duration.is_zero()) {
        return None;
    }
    let timeout = if probe.is_some() {
        Some(
            remaining
                .unwrap_or(Duration::from_millis(20))
                .min(Duration::from_millis(20)),
        )
    } else {
        remaining
    };
    let entries = match timeout {
        Some(duration) => store.changed.wait_timeout(entries, duration).unwrap().0,
        None => store.changed.wait(entries).unwrap(),
    };
    // CLIENT UNBLOCK sets the mode and notifies; a notification that arrives
    // before the wait is still observed by the bounded probe timeout.
    if probe.is_some_and(clients::DisconnectProbe::unblocked) {
        return None;
    }
    Some(entries)
}

fn is_mutating(command: &[Vec<u8>]) -> bool {
    command[0].eq_ignore_ascii_case(b"MIGRATE")
        || command[0].eq_ignore_ascii_case(b"__RERU_IMPORT")
        || (command[0].eq_ignore_ascii_case(b"CONFIG")
            && command
                .get(1)
                .is_some_and(|name| name.eq_ignore_ascii_case(b"SET")))
        || cache::is_mutating(command)
        || geo::is_mutating(command)
        || arrays::is_mutating(command)
        || json_documents::is_mutating(command)
        || list_ops::is_mutating(command)
        || hyperloglog::is_mutating(command)
        || bitmaps::is_mutating(command)
        || sort::is_mutating(command)
        || sorted_sets::is_mutating(command)
        || vector_sets::is_mutating(command)
        || collections::is_mutating(command)
        || stream_groups::is_mutating(command)
        || [
            b"SET".as_slice(),
            b"INCR",
            b"RPUSH",
            b"LPUSH",
            b"LPOP",
            b"BLPOP",
            b"BRPOP",
            b"BLMOVE",
            b"BRPOPLPUSH",
            b"LMPOP",
            b"BLMPOP",
            b"ZMPOP",
            b"BZMPOP",
            b"BZPOPMIN",
            b"BZPOPMAX",
            b"XADD",
            b"XDEL",
            b"XTRIM",
            b"DEL",
            b"UNLINK",
            b"RENAME",
            b"RENAMENX",
            b"COPY",
            b"EXPIRE",
            b"PEXPIRE",
            b"EXPIREAT",
            b"PEXPIREAT",
            b"PERSIST",
            b"FLUSHDB",
            b"FLUSHALL",
            b"RESTORE",
        ]
        .iter()
        .any(|name| command[0].eq_ignore_ascii_case(name))
}

fn record_write(store: &Store, command: &[Vec<u8>], response: &[u8]) {
    // Collection handlers record real changes themselves, including no-op checks.
    if cache::valid_arity(command).is_some()
        || command[0].eq_ignore_ascii_case(b"MIGRATE")
        || command[0].eq_ignore_ascii_case(b"__RERU_IMPORT")
        || stream_groups::valid_arity(command).is_some()
        || rdb::valid_arity(command).is_some()
        || geo::valid_arity(command).is_some()
        || arrays::valid_arity(command).is_some()
        || json_documents::handles(command)
        || list_ops::valid_arity(command).is_some()
        || hyperloglog::valid_arity(command).is_some()
        || bitmaps::valid_arity(command).is_some()
        || sort::valid_arity(command).is_some()
        || sorted_sets::valid_arity(command).is_some()
        || vector_sets::valid_arity(command).is_some()
        || collections::valid_arity(command).is_some()
        || !is_mutating(command)
        || response.starts_with(b"-")
        || command[0].eq_ignore_ascii_case(b"DEL")
        || command[0].eq_ignore_ascii_case(b"UNLINK")
        || command[0].eq_ignore_ascii_case(b"RENAME")
        || command[0].eq_ignore_ascii_case(b"RENAMENX")
        || command[0].eq_ignore_ascii_case(b"COPY")
        || command[0].eq_ignore_ascii_case(b"CONFIG")
        || command[0].eq_ignore_ascii_case(b"BLPOP")
        || command[0].eq_ignore_ascii_case(b"BRPOP")
        || command[0].eq_ignore_ascii_case(b"BLMOVE")
        || command[0].eq_ignore_ascii_case(b"BRPOPLPUSH")
        || command[0].eq_ignore_ascii_case(b"LMPOP")
        || command[0].eq_ignore_ascii_case(b"BLMPOP")
        || command[0].eq_ignore_ascii_case(b"ZMPOP")
        || command[0].eq_ignore_ascii_case(b"BZMPOP")
        || command[0].eq_ignore_ascii_case(b"BZPOPMIN")
        || command[0].eq_ignore_ascii_case(b"BZPOPMAX")
        || command[0].eq_ignore_ascii_case(b"XADD")
        || command[0].eq_ignore_ascii_case(b"XDEL")
        || command[0].eq_ignore_ascii_case(b"XTRIM")
        || command[0].eq_ignore_ascii_case(b"FLUSHDB")
        || command[0].eq_ignore_ascii_case(b"FLUSHALL")
    {
        return;
    }
    if command[0].eq_ignore_ascii_case(b"LPOP")
        && [b"$-1\r\n".as_slice(), b"*-1\r\n", b"*0\r\n"].contains(&response)
    {
        return;
    }
    if [
        b"EXPIRE".as_slice(),
        b"PEXPIRE",
        b"EXPIREAT",
        b"PEXPIREAT",
        b"PERSIST",
    ]
    .iter()
    .any(|name| command[0].eq_ignore_ascii_case(name))
        && response != b":1\r\n"
    {
        return;
    }
    mark_modified(store, &command[1]);
}

// The caller holds command_gate. Bounded writes under noeviction and volatile
// policies are staged so an OOM cannot leave partial data or invalidate WATCH.
fn execute_checked(command: &[Vec<u8>], store: &Store, allow_blocking: bool) -> Vec<u8> {
    run_checked(command, store, || {
        execute_command(command, store, allow_blocking, None)
    })
}

/// `execute_checked` for a caller that has its own way to run the command.
fn run_checked(command: &[Vec<u8>], store: &Store, execute: impl FnOnce() -> Vec<u8>) -> Vec<u8> {
    if let Some(response) = aof_write_gate(command, store) {
        return response;
    }
    let settings = store.eviction.settings();
    if !is_mutating(command)
        || settings.maxmemory == 0
        || command[0].eq_ignore_ascii_case(b"CONFIG")
    {
        let response = execute();
        record_write(store, command, &response);
        return response;
    }
    let importing = command[0].eq_ignore_ascii_case(b"__RERU_IMPORT");
    if settings.policy == eviction::Policy::NoEviction
        && command[0].eq_ignore_ascii_case(b"SET")
        && command.len() >= 3
    {
        store.eviction.touch(command, store);
        return cache::set(command, store, settings.maxmemory);
    }
    if settings.policy.is_allkeys() && !importing {
        let response = execute();
        record_write(store, command, &response);
        if !response.starts_with(b"-") {
            store.eviction.evict(store);
        }
        return response;
    }

    let before = (!lazy_free::defers(command)).then(|| store.entries.lock().unwrap().clone());
    let before_bytes = before
        .as_ref()
        .map(|entries| eviction::dataset_bytes(entries));
    *store.staged_keys.lock().unwrap() = Some(HashSet::new());
    let response = execute();
    record_write(store, command, &response);
    let after_bytes = eviction::dataset_bytes(&store.entries.lock().unwrap());
    let failed = response.starts_with(b"-");
    let overflow = !failed
        && if importing && settings.policy.is_allkeys() {
            !store.eviction.evict_excluding(store, Some(&command[1]))
        } else {
            after_bytes > settings.maxmemory
                && before_bytes.is_some_and(|before| after_bytes > before)
                && (settings.policy == eviction::Policy::NoEviction || !store.eviction.evict(store))
        };
    let changed = store.staged_keys.lock().unwrap().take().unwrap();
    if overflow || failed {
        if let Some(before) = before {
            *store.entries.lock().unwrap() = before;
        }
        return if overflow { eviction::oom() } else { response };
    }
    for key in changed {
        if store.entries.lock().unwrap().contains_key(&key) {
            mark_modified(store, &key);
        } else {
            store.eviction.forget(&key);
            mark_evicted(store, &key);
        }
    }
    response
}

pub(crate) fn misconf(error: &io::Error) -> Vec<u8> {
    let message: String = error
        .to_string()
        .chars()
        .map(|character| match character {
            '\r' | '\n' => ' ',
            other => other,
        })
        .collect();
    format!("-MISCONF Errors persisting the dataset: {message}\r\n").into_bytes()
}

fn aof_write_gate(command: &[Vec<u8>], store: &Store) -> Option<Vec<u8>> {
    let path = store.aof_path.as_ref()?;
    if !is_mutating(command) && !hyperloglog::may_update_cache(command) {
        return None;
    }
    aof::admit(path, &store.aof_state)
        .err()
        .as_ref()
        .map(misconf)
}

pub(crate) fn take_changed_keys(store: &Store) -> Vec<Vec<u8>> {
    let expired_keys = store.entries.lock().unwrap().take_expired_keys();
    let mut pending = store.pending_keys.lock().unwrap();
    pending.extend(expired_keys);
    pending.drain().collect()
}

pub(crate) fn publish_replica_delta(store: &Store, changed_keys: &[Vec<u8>]) -> io::Result<()> {
    if changed_keys.is_empty() {
        return Ok(());
    }

    let mut replicas = store.replicas.lock().unwrap();

    if replicas.is_empty() {
        return Ok(());
    }

    let bytes = persistence::encode_changes(&store.entries.lock().unwrap(), changed_keys)
        .and_then(|bytes| replication::encode(&bytes, Some(changed_keys)));

    match bytes {
        Ok(bytes) => {
            let update: Arc<[u8]> = bytes.into();
            replicas.retain(|replica| replica.sender.try_send(Arc::clone(&update)).is_ok());
            Ok(())
        }
        Err(error) => {
            replicas.clear();
            Err(error)
        }
    }
}

fn save_and_publish(store: &Store) -> io::Result<()> {
    let changed_keys = take_changed_keys(store);
    if changed_keys.is_empty() {
        return Ok(());
    }
    if !store.read_only() {
        store
            .expiry
            .update(&store.entries.lock().unwrap(), &changed_keys);
    }
    if store.snapshot_path.is_none()
        && store.aof_path.is_none()
        && store.replicas.lock().unwrap().is_empty()
    {
        return Ok(());
    }
    let result = (|| {
        if let Some(path) = &store.aof_path {
            aof::append(
                path,
                &changed_keys,
                &store.entries.lock().unwrap(),
                &store.aof_state,
            )?;
        }
        if let Some(path) = &store.snapshot_path {
            let bytes = persistence::encode(&store.entries.lock().unwrap())?;
            persistence::save(path, &bytes)?;
        }
        publish_replica_delta(store, &changed_keys)
    })();
    if result.is_err() {
        store.pending_keys.lock().unwrap().extend(changed_keys);
    }
    result
}

fn write_snapshot_frame(stream: &mut TcpStream, snapshot: &[u8]) -> io::Result<()> {
    stream.write_all(&(snapshot.len() as u64).to_be_bytes())?;
    stream.write_all(snapshot)
}

fn serve_replica(
    mut stream: TcpStream,
    store: &Store,
    client: &clients::Registration<'_>,
    listening_port: u16,
) -> io::Result<()> {
    // Replica frames are written with a single write_all, so give the link a
    // generous timeout instead of the short client reply timeout.
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let (sender, receiver) = mpsc::sync_channel::<Arc<[u8]>>(8);
    let ip = stream.peer_addr()?.ip();
    let online = Arc::new(AtomicBool::new(false));
    let (initial, attached) = {
        let _gate = store.command_gate.lock().unwrap();
        if client.killed() {
            return Ok(());
        }
        // The role may have changed since the command was read.
        if store.read_only() {
            return stream.write_all(&protocol::error("unknown command"));
        }
        let snapshot = persistence::encode(&store.entries.lock().unwrap())?;
        let bytes = replication::encode(&snapshot, None)?;
        client.mark_replica();
        store
            .replicas
            .lock()
            .unwrap()
            .push(replication::Downstream {
                sender,
                ip,
                port: listening_port,
                online: Arc::clone(&online),
            });
        (bytes, replication::Attached::new(&store.replicas, online))
    };
    write_snapshot_frame(&mut stream, &initial)?;
    attached.set_online();
    let probe = client.disconnect_probe()?;
    let _blocking = probe.begin_block();

    while !client.killed() {
        match receiver.recv_timeout(Duration::from_millis(200)) {
            Ok(snapshot) => write_snapshot_frame(&mut stream, &snapshot)?,
            Err(mpsc::RecvTimeoutError::Timeout) if !probe.disconnected() => continue,
            Err(_) => break,
        }
    }
    Ok(())
}

fn remove_expired(store: &mut Dataset, key: &[u8]) {
    let now = Instant::now();
    if store
        .get(key)
        .is_some_and(|entry| entry.expires_at.is_some_and(|expiry| now >= expiry.at))
    {
        store.remove(key);
        store.mark_expired(key);
    } else if let Some(Entry {
        value: Value::Hash(hash),
        ..
    }) = store.get_mut(key)
    {
        if hash.prune(now) > 0 {
            if store
                .get(key)
                .is_some_and(|entry| matches!(&entry.value, Value::Hash(hash) if hash.is_empty()))
            {
                store.remove(key);
            }
            store.mark_expired(key);
        }
    }
}

fn list_range(items: &VecDeque<Vec<u8>>, start: i64, stop: i64) -> Vec<u8> {
    let len = items.len() as i128;
    if len == 0 {
        return protocol::array(&[]);
    }
    let normalize = |index: i64| {
        if index < 0 {
            len + i128::from(index)
        } else {
            i128::from(index)
        }
    };
    let start = normalize(start).max(0);
    let stop = normalize(stop).min(len - 1);
    if start >= len || stop < start {
        return protocol::array(&[]);
    }
    let count = (stop - start + 1) as usize;
    let mut reply = format!("*{count}\r\n").into_bytes();
    for value in items.range(start as usize..=stop as usize) {
        reply.extend(protocol::bulk(value));
    }
    reply
}

fn try_blocking_pop(
    entries: &mut Dataset,
    keys: &[Vec<u8>],
    store: &Store,
    from_right: bool,
    waiter: &Waiter<'_>,
) -> Option<Vec<u8>> {
    for key in keys {
        remove_expired(entries, key);
    }
    // A type error is only reported once the search could return data.
    let servable = keys.iter().any(|key| {
        matches!(
            entries.get(key).map(|entry| &entry.value),
            Some(Value::List(items)) if !items.is_empty()
        )
    });
    for key in keys {
        match entries.get_mut(key) {
            Some(Entry {
                value: Value::List(items),
                ..
            }) => {
                if items.is_empty() {
                    continue;
                }
                if !waiter.has_turn(key, |interest| matches!(interest, Interest::List)) {
                    return None;
                }
                let value = if from_right {
                    items.pop_back().unwrap()
                } else {
                    items.pop_front().unwrap()
                };
                if items.is_empty() {
                    entries.remove(key);
                }
                mark_modified(store, key);
                return Some(protocol::array(&[key.clone(), value]));
            }
            // A type change alone does not wake a blocked client, but a wrong
            // type earlier in the list still wins once another key is ready.
            Some(_) if waiter.waiting() && !servable => {}
            Some(_) => {
                return Some(
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec(),
                );
            }
            None => {}
        }
    }
    None
}

fn blpop_deadline(timeout: &[u8]) -> Result<Option<Instant>, Vec<u8>> {
    let seconds = std::str::from_utf8(timeout)
        .ok()
        .and_then(|text| text.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .ok_or_else(|| protocol::error("timeout is not a float or out of range"))?;
    if seconds == 0.0 {
        return Ok(None);
    }
    let duration = Duration::try_from_secs_f64(seconds)
        .map_err(|_| protocol::error("timeout is not a float or out of range"))?;
    Instant::now()
        .checked_add(duration)
        .map(Some)
        .ok_or_else(|| protocol::error("timeout is not a float or out of range"))
}

struct MultiPopOptions<'a> {
    keys: &'a [Vec<u8>],
    from_right: bool,
    count: usize,
    deadline: Option<Instant>,
}

fn parse_multi_pop(command: &[Vec<u8>], blocking: bool) -> Result<MultiPopOptions<'_>, Vec<u8>> {
    let count_at = if blocking { 2 } else { 1 };
    let wrong_arity = || {
        protocol::error(&format!(
            "wrong number of arguments for '{}' command",
            String::from_utf8_lossy(&command[0]).to_ascii_lowercase()
        ))
    };
    if command.len() < count_at + 3 {
        return Err(wrong_arity());
    }
    let deadline = if blocking {
        blpop_deadline(&command[1])?
    } else {
        None
    };
    let numkeys = protocol::parse_int(&command[count_at])
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| protocol::error("numkeys should be greater than 0"))?;
    let start = count_at + 1;
    let end = start
        .checked_add(numkeys)
        .filter(|end| *end < command.len())
        .ok_or_else(wrong_arity)?;
    let from_right = if command[end].eq_ignore_ascii_case(b"RIGHT") {
        true
    } else if command[end].eq_ignore_ascii_case(b"LEFT") {
        false
    } else {
        return Err(protocol::error("syntax error"));
    };
    let count = if command.len() == end + 1 {
        1
    } else if command.len() == end + 3 && command[end + 1].eq_ignore_ascii_case(b"COUNT") {
        protocol::parse_int(&command[end + 2])
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| protocol::error("count should be greater than 0"))?
    } else {
        return Err(protocol::error("syntax error"));
    };
    Ok(MultiPopOptions {
        keys: &command[start..end],
        from_right,
        count,
        deadline,
    })
}

fn try_multi_pop(
    entries: &mut Dataset,
    options: &MultiPopOptions<'_>,
    store: &Store,
    waiter: &Waiter<'_>,
) -> Option<Vec<u8>> {
    for key in options.keys {
        remove_expired(entries, key);
    }
    let servable = options.keys.iter().any(|key| {
        matches!(
            entries.get(key).map(|entry| &entry.value),
            Some(Value::List(items)) if !items.is_empty()
        )
    });
    for key in options.keys {
        match entries.get_mut(key) {
            Some(Entry {
                value: Value::List(items),
                ..
            }) => {
                if items.is_empty() {
                    continue;
                }
                if !waiter.has_turn(key, |interest| matches!(interest, Interest::List)) {
                    return None;
                }
                let count = options.count.min(items.len());
                let values = if options.from_right {
                    (0..count)
                        .map(|_| items.pop_back().unwrap())
                        .collect::<Vec<_>>()
                } else {
                    items.drain(..count).collect::<Vec<_>>()
                };
                if items.is_empty() {
                    entries.remove(key);
                }
                mark_modified(store, key);
                let mut reply = b"*2\r\n".to_vec();
                reply.extend(protocol::bulk(key));
                reply.extend(protocol::array(&values));
                return Some(reply);
            }
            Some(_) if waiter.waiting() && !servable => {}
            Some(_) => {
                return Some(
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec(),
                );
            }
            None => {}
        }
    }
    None
}

struct ZPopOptions<'a> {
    keys: &'a [Vec<u8>],
    from_max: bool,
    count: usize,
    deadline: Option<Instant>,
    legacy: bool,
}

fn parse_zpop(command: &[Vec<u8>]) -> Result<ZPopOptions<'_>, Vec<u8>> {
    let name = &command[0];
    let legacy = name.eq_ignore_ascii_case(b"BZPOPMIN") || name.eq_ignore_ascii_case(b"BZPOPMAX");
    let blocking = legacy || name.eq_ignore_ascii_case(b"BZMPOP");
    let wrong_arity = || {
        protocol::error(&format!(
            "wrong number of arguments for '{}' command",
            String::from_utf8_lossy(name).to_ascii_lowercase()
        ))
    };
    if legacy {
        if command.len() < 3 {
            return Err(wrong_arity());
        }
        return Ok(ZPopOptions {
            keys: &command[1..command.len() - 1],
            from_max: name.eq_ignore_ascii_case(b"BZPOPMAX"),
            count: 1,
            deadline: blpop_deadline(command.last().unwrap())?,
            legacy: true,
        });
    }
    let count_at = if blocking { 2 } else { 1 };
    if command.len() < count_at + 3 {
        return Err(wrong_arity());
    }
    let deadline = if blocking {
        blpop_deadline(&command[1])?
    } else {
        None
    };
    let numkeys = protocol::parse_int(&command[count_at])
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| protocol::error("numkeys should be greater than 0"))?;
    let start = count_at + 1;
    let end = start
        .checked_add(numkeys)
        .filter(|end| *end < command.len())
        .ok_or_else(wrong_arity)?;
    let from_max = if command[end].eq_ignore_ascii_case(b"MAX") {
        true
    } else if command[end].eq_ignore_ascii_case(b"MIN") {
        false
    } else {
        return Err(protocol::error("syntax error"));
    };
    let count = if command.len() == end + 1 {
        1
    } else if command.len() == end + 3 && command[end + 1].eq_ignore_ascii_case(b"COUNT") {
        protocol::parse_int(&command[end + 2])
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| protocol::error("count should be greater than 0"))?
    } else {
        return Err(protocol::error("syntax error"));
    };
    Ok(ZPopOptions {
        keys: &command[start..end],
        from_max,
        count,
        deadline,
        legacy: false,
    })
}

fn try_zpop(
    entries: &mut Dataset,
    options: &ZPopOptions<'_>,
    store: &Store,
    waiter: &Waiter<'_>,
) -> Option<Vec<u8>> {
    for key in options.keys {
        remove_expired(entries, key);
    }
    // A type error is only reported once the search could return data.
    let servable = waiter.waiting()
        && options.keys.iter().any(|key| {
            matches!(
                entries.get(key).map(|entry| &entry.value),
                Some(Value::SortedSet(scores)) if !scores.is_empty()
            )
        });
    for key in options.keys {
        match entries.get_mut(key) {
            Some(Entry {
                value: Value::SortedSet(scores),
                ..
            }) => {
                if scores.is_empty() {
                    continue;
                }
                if !waiter.has_turn(key, |interest| matches!(interest, Interest::SortedSet)) {
                    return None;
                }
                let selected: Vec<_> = if options.from_max {
                    scores
                        .entries()
                        .rev()
                        .take(options.count)
                        .map(|(member, score)| (member.clone(), score))
                        .collect()
                } else {
                    scores
                        .entries()
                        .take(options.count)
                        .map(|(member, score)| (member.clone(), score))
                        .collect()
                };
                for (member, _) in &selected {
                    scores.remove(member);
                }
                if scores.is_empty() {
                    entries.remove(key);
                }
                mark_modified(store, key);
                if options.legacy {
                    let (member, score) = &selected[0];
                    return Some(protocol::array(&[
                        key.clone(),
                        member.clone(),
                        sorted_sets::score_text(*score),
                    ]));
                }
                let mut reply = b"*2\r\n".to_vec();
                reply.extend(protocol::bulk(key));
                reply.extend(format!("*{}\r\n", selected.len()).as_bytes());
                for (member, score) in selected {
                    reply.extend(b"*2\r\n");
                    reply.extend(protocol::bulk(&member));
                    reply.extend(protocol::bulk(&sorted_sets::score_text(score)));
                }
                return Some(reply);
            }
            // A type change alone does not wake a blocked client, but a wrong
            // type earlier in the list still wins once another key is ready.
            Some(_) if waiter.waiting() && !servable => {}
            Some(_) => {
                return Some(
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec(),
                );
            }
            None => {}
        }
    }
    None
}

fn zpop_command(
    command: &[Vec<u8>],
    store: &Store,
    allow_blocking: bool,
    probe: Option<&clients::DisconnectProbe>,
) -> Vec<u8> {
    let options = match parse_zpop(command) {
        Ok(options) => options,
        Err(error) => return error,
    };
    let blocking = command[0].eq_ignore_ascii_case(b"BZMPOP") || options.legacy;
    let mut waiter = Waiter::new(store, probe);
    loop {
        if connection_closed(probe) {
            return b"*-1\r\n".to_vec();
        }
        let gate = (blocking && allow_blocking).then(|| store.command_gate.lock().unwrap());
        if client_killed(probe) {
            return b"*-1\r\n".to_vec();
        }
        if gate.is_some() {
            if let Some(response) = aof_write_gate(command, store) {
                return response;
            }
            if waiter.read_only() {
                return READONLY_ERROR.to_vec();
            }
        }
        if waiter.cancelled(options.deadline) {
            return blocking_timeout_reply(probe);
        }
        let mut entries = store.entries.lock().unwrap();
        if let Some(response) = try_zpop(&mut entries, &options, store, &waiter) {
            return response;
        }
        if !blocking || !allow_blocking {
            return b"*-1\r\n".to_vec();
        }
        waiter.park(options.keys, |_| Interest::SortedSet);
        drop(gate);
        entries = match wait_for_change(store, entries, options.deadline, probe) {
            Some(entries) => entries,
            None => return blocking_timeout_reply(probe),
        };
        drop(entries);
    }
}

fn blocking_move(
    command: &[Vec<u8>],
    store: &Store,
    allow_blocking: bool,
    probe: Option<&clients::DisconnectProbe>,
) -> Vec<u8> {
    let legacy = command[0].eq_ignore_ascii_case(b"BRPOPLPUSH");
    if command.len() != if legacy { 4 } else { 6 } {
        return protocol::error(&format!(
            "wrong number of arguments for '{}' command",
            String::from_utf8_lossy(&command[0]).to_ascii_lowercase()
        ));
    }
    let deadline = match blpop_deadline(command.last().unwrap()) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let move_command = if legacy {
        vec![
            b"RPOPLPUSH".to_vec(),
            command[1].clone(),
            command[2].clone(),
        ]
    } else {
        for direction in [&command[3], &command[4]] {
            if !direction.eq_ignore_ascii_case(b"LEFT") && !direction.eq_ignore_ascii_case(b"RIGHT")
            {
                return protocol::error("syntax error");
            }
        }
        let mut move_command = vec![b"LMOVE".to_vec()];
        move_command.extend_from_slice(&command[1..5]);
        move_command
    };
    let mut waiter = Waiter::new(store, probe);
    loop {
        if connection_closed(probe) {
            return b"*-1\r\n".to_vec();
        }
        let gate = allow_blocking.then(|| store.command_gate.lock().unwrap());
        if client_killed(probe) {
            return b"*-1\r\n".to_vec();
        }
        if gate.is_some() {
            if let Some(response) = aof_write_gate(command, store) {
                return response;
            }
            if waiter.read_only() {
                return READONLY_ERROR.to_vec();
            }
        }
        if waiter.cancelled(deadline) {
            return blocking_timeout_reply(probe);
        }
        let mut entries = store.entries.lock().unwrap();
        remove_expired(&mut entries, &command[1]);
        let available = match entries.get(&command[1]).map(|entry| &entry.value) {
            Some(Value::List(items)) => {
                !items.is_empty()
                    && waiter.has_turn(&command[1], |interest| matches!(interest, Interest::List))
            }
            // A source that changed type stays blocked after the first pass.
            Some(_) => !waiter.waiting(),
            None => false,
        };
        if available {
            drop(entries);
            let response = if allow_blocking {
                execute_checked(&move_command, store, false)
            } else {
                list_ops::execute(&move_command, store).expect("valid move command")
            };
            drop(gate);
            return response;
        }
        if !allow_blocking {
            return b"$-1\r\n".to_vec();
        }
        waiter.park(&command[1..2], |_| Interest::List);
        drop(gate);
        entries = match wait_for_change(store, entries, deadline, probe) {
            Some(entries) => entries,
            None => return blocking_timeout_reply(probe),
        };
        drop(entries);
    }
}

struct XReadOptions<'a> {
    keys: &'a [Vec<u8>],
    ids: &'a [Vec<u8>],
    count: usize,
    block: Option<Duration>,
}

fn parse_xread(command: &[Vec<u8>]) -> Result<XReadOptions<'_>, Vec<u8>> {
    // XREAD has declared arity -4: fewer arguments is an arity error.
    if command.len() < 4 {
        return Err(protocol::error(
            "wrong number of arguments for 'xread' command",
        ));
    }
    let mut index = 1;
    let mut count = usize::MAX;
    let mut block = None;
    while index < command.len() && !command[index].eq_ignore_ascii_case(b"STREAMS") {
        if index + 1 >= command.len() {
            return Err(protocol::error("syntax error"));
        }
        if command[index].eq_ignore_ascii_case(b"COUNT") {
            let value = protocol::parse_int(&command[index + 1])
                .ok_or_else(|| protocol::error("value is not an integer or out of range"))?;
            // Redis treats a zero or negative count as unlimited.
            count = if value <= 0 {
                usize::MAX
            } else {
                usize::try_from(value).unwrap_or(usize::MAX)
            };
        } else if command[index].eq_ignore_ascii_case(b"BLOCK") {
            let millis = streams::timeout_millis(&command[index + 1]).map_err(protocol::error)?;
            let duration = Duration::from_millis(millis);
            if Instant::now().checked_add(duration).is_none() {
                return Err(protocol::error("timeout is out of range"));
            }
            block = Some(duration);
        } else {
            return Err(protocol::error("syntax error"));
        }
        index += 2;
    }
    if index == command.len() {
        return Err(protocol::error("syntax error"));
    }
    let rest = &command[index + 1..];
    if rest.is_empty() || !rest.len().is_multiple_of(2) {
        return Err(protocol::error("Unbalanced XREAD list of streams"));
    }
    let half = rest.len() / 2;
    Ok(XReadOptions {
        keys: &rest[..half],
        ids: &rest[half..],
        count,
        block,
    })
}

fn try_xread(
    entries: &mut Dataset,
    keys: &[Vec<u8>],
    ids: &[streams::StreamId],
    count: usize,
    waiter: &Waiter<'_>,
) -> Result<Option<Vec<u8>>, Vec<u8>> {
    let mut groups = Vec::new();
    let mut wrong_type = false;
    let mut has_older_reader = false;
    for key in keys {
        remove_expired(entries, key);
    }
    for (key, id) in keys.iter().zip(ids) {
        match entries.get(key).map(|entry| &entry.value) {
            Some(Value::Stream(stream)) => {
                let found = stream.after(*id, count);
                if !found.is_empty() {
                    let latest = stream.entries.last().unwrap().id;
                    has_older_reader |= !waiter.has_turn(
                        key,
                        |interest| matches!(interest, Interest::Stream(after) if *after < latest),
                    );
                    groups.push((key, found));
                }
            }
            Some(_) if waiter.waiting() => wrong_type = true,
            Some(_) => {
                return Err(
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec(),
                )
            }
            None => {}
        }
    }
    if groups.is_empty() {
        return Ok(None);
    }
    if wrong_type {
        return Err(
            b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n".to_vec(),
        );
    }
    if has_older_reader {
        return Ok(None);
    }
    let mut response = format!("*{}\r\n", groups.len()).into_bytes();
    for (key, entries) in groups {
        response.extend_from_slice(b"*2\r\n");
        response.extend(protocol::bulk(key));
        response.extend(streams::stream_entries(&entries));
    }
    Ok(Some(response))
}

fn xread_ids(
    entries: &mut Dataset,
    keys: &[Vec<u8>],
    raw_ids: &[Vec<u8>],
) -> Result<Vec<streams::StreamId>, Vec<u8>> {
    keys.iter()
        .zip(raw_ids)
        .map(|(key, raw)| {
            if raw != b"$" {
                return streams::StreamId::parse_query(raw).map_err(protocol::error);
            }
            remove_expired(entries, key);
            match entries.get(key).map(|entry| &entry.value) {
                Some(Value::Stream(stream)) => Ok(stream.last_id()),
                Some(_) => Err(
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec(),
                ),
                None => Ok(streams::StreamId {
                    milliseconds: 0,
                    sequence: 0,
                }),
            }
        })
        .collect()
}

fn execute_command(
    command: &[Vec<u8>],
    store: &Store,
    allow_blocking: bool,
    probe: Option<&clients::DisconnectProbe>,
) -> Vec<u8> {
    if command[0].eq_ignore_ascii_case(b"MIGRATE") {
        return store.cluster.as_ref().map_or_else(
            || protocol::error("MIGRATE requires cluster mode"),
            |cluster| cluster.migrate(command, store),
        );
    }
    if command[0].eq_ignore_ascii_case(b"__RERU_IMPORT") {
        return store.cluster.as_ref().map_or_else(
            || protocol::error("cluster import requires cluster mode"),
            |cluster| cluster.import(command, store),
        );
    }
    if command[0].eq_ignore_ascii_case(b"CLUSTER") {
        return store.cluster.as_ref().map_or_else(
            || protocol::error("This instance has cluster support disabled"),
            |cluster| cluster.execute(command, store),
        );
    }
    if command[0].eq_ignore_ascii_case(b"COMMAND") {
        return command_table::execute(command);
    }
    if command[0].eq_ignore_ascii_case(b"LATENCY") {
        if command
            .get(1)
            .is_some_and(|name| name.eq_ignore_ascii_case(b"HISTOGRAM"))
        {
            return store.command_stats.histogram(&command[2..]);
        }
        return store.latency.execute(command);
    }
    if command[0].eq_ignore_ascii_case(b"SLOWLOG") {
        return store.slowlog.execute(command);
    }
    if let Some(response) = stream_groups::execute(command, store) {
        return response;
    }
    if command[0].eq_ignore_ascii_case(b"ACL") {
        return auth::acl(command);
    }
    if command[0].eq_ignore_ascii_case(b"BGREWRITEAOF") {
        return aof::bgrewrite(command, store);
    }
    if command[0].eq_ignore_ascii_case(b"REPLICAOF") {
        return replication::replicaof(command, store);
    }
    if command[0].eq_ignore_ascii_case(b"ROLE") {
        return replication::role(command, store);
    }
    store.eviction.touch(command, store);
    if command[0].eq_ignore_ascii_case(b"INFO") {
        eviction::info(command, store)
    } else if command[0].eq_ignore_ascii_case(b"CONFIG") {
        eviction::execute_config(command, store)
    } else if let Some(response) = pubsub::execute(command, &store.pubsub) {
        response
    } else if let Some(response) = cache::execute(command, store) {
        response
    } else if let Some(response) = rdb::execute(command, store) {
        response
    } else if let Some(response) = json_documents::execute(command, store) {
        response
    } else if let Some(response) = arrays::execute(command, store) {
        response
    } else if let Some(response) = geo::execute(command, store) {
        response
    } else if let Some(response) = list_ops::execute(command, store) {
        response
    } else if let Some(response) = hyperloglog::execute(command, store) {
        response
    } else if let Some(response) = bitmaps::execute(command, store) {
        response
    } else if let Some(response) = sort::execute(command, store) {
        response
    } else if let Some(response) = sorted_sets::execute(command, store) {
        response
    } else if let Some(response) = vector_sets::execute(command, store) {
        response
    } else if let Some(response) = collections::execute(command, store) {
        response
    } else if let Some(response) = keyspace::execute(command, store) {
        response
    } else if command[0].eq_ignore_ascii_case(b"UNWATCH") {
        b"+OK\r\n".to_vec()
    } else if command[0].eq_ignore_ascii_case(b"PING") {
        match command.len() {
            1 => b"+PONG\r\n".to_vec(),
            2 => protocol::bulk(&command[1]),
            _ => protocol::error("wrong number of arguments for 'ping' command"),
        }
    } else if command[0].eq_ignore_ascii_case(b"ECHO") {
        if command.len() != 2 {
            protocol::error("wrong number of arguments for 'echo' command")
        } else {
            protocol::bulk(&command[1])
        }
    } else if command[0].eq_ignore_ascii_case(b"TIME") {
        if command.len() != 1 {
            protocol::error("wrong number of arguments for 'time' command")
        } else {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            protocol::array(&[
                now.as_secs().to_string().into_bytes(),
                now.subsec_micros().to_string().into_bytes(),
            ])
        }
    } else if command[0].eq_ignore_ascii_case(b"FLUSHDB")
        || command[0].eq_ignore_ascii_case(b"FLUSHALL")
    {
        if command.len() > 2
            || (command.len() == 2
                && !command[1].eq_ignore_ascii_case(b"SYNC")
                && !command[1].eq_ignore_ascii_case(b"ASYNC"))
        {
            protocol::error("syntax error")
        } else {
            let mut entries = store.entries.lock().unwrap();
            let keys: Vec<_> = entries.keys().cloned().collect();
            if lazy_free::is_async_flush(command) {
                let detached = entries.detach();
                store
                    .lazy_free
                    .detach(lazy_free::Detached::Dataset(detached));
            } else {
                entries.clear();
            }
            drop(entries);
            for key in keys {
                store.eviction.forget(&key);
                mark_evicted(store, &key);
            }
            for registration in store.watched_keys.lock().unwrap().values_mut() {
                registration.revision = registration.revision.wrapping_add(1);
            }
            b"+OK\r\n".to_vec()
        }
    } else if command[0].eq_ignore_ascii_case(b"GET") {
        if command.len() != 2 {
            protocol::error("wrong number of arguments for 'get' command")
        } else {
            let mut store = store.entries.lock().unwrap();
            remove_expired(&mut store, &command[1]);
            match store.get(&command[1]).map(|entry| &entry.value) {
                Some(Value::String(value)) => protocol::bulk(value),
                Some(_) => {
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec()
                }
                None => b"$-1\r\n".to_vec(),
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"INCR") {
        if command.len() != 2 {
            protocol::error("wrong number of arguments for 'incr' command")
        } else {
            let mut entries = store.entries.lock().unwrap();
            remove_expired(&mut entries, &command[1]);
            match entries.get_mut(&command[1]) {
                Some(Entry {
                    value: Value::String(value),
                    ..
                }) => match protocol::parse_int(value).and_then(|number| number.checked_add(1)) {
                    Some(number) => {
                        *value = number.to_string().into_bytes();
                        format!(":{number}\r\n").into_bytes()
                    }
                    None => protocol::error("value is not an integer or out of range"),
                },
                Some(_) => {
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec()
                }
                None => {
                    entries.insert(
                        command[1].clone(),
                        Entry {
                            value: Value::String(b"1".to_vec()),
                            expires_at: None,
                        },
                    );
                    b":1\r\n".to_vec()
                }
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"RPUSH") {
        if command.len() < 3 {
            protocol::error("wrong number of arguments for 'rpush' command")
        } else {
            let changed = &store.changed;
            let mut store = store.entries.lock().unwrap();
            remove_expired(&mut store, &command[1]);
            match store.get_mut(&command[1]) {
                Some(Entry {
                    value: Value::List(items),
                    ..
                }) => {
                    items.extend(command[2..].iter().cloned());
                    changed.notify_all();
                    format!(":{}\r\n", items.len()).into_bytes()
                }
                Some(_) => {
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec()
                }
                None => {
                    store.insert(
                        command[1].clone(),
                        Entry {
                            value: Value::List(command[2..].iter().cloned().collect()),
                            expires_at: None,
                        },
                    );
                    changed.notify_all();
                    format!(":{}\r\n", command.len() - 2).into_bytes()
                }
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"LRANGE") {
        if command.len() != 4 {
            protocol::error("wrong number of arguments for 'lrange' command")
        } else {
            let indexes = [command[2].as_slice(), command[3].as_slice()].map(protocol::parse_int);
            match indexes {
                [Some(start), Some(stop)] => {
                    let mut store = store.entries.lock().unwrap();
                    remove_expired(&mut store, &command[1]);
                    match store.get(&command[1]).map(|entry| &entry.value) {
                            Some(Value::List(items)) => list_range(items, start, stop),
                            Some(_) => b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n".to_vec(),
                            None => protocol::array(&[]),
                        }
                }
                _ => protocol::error("value is not an integer or out of range"),
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"LPUSH") {
        if command.len() < 3 {
            protocol::error("wrong number of arguments for 'lpush' command")
        } else {
            let changed = &store.changed;
            let mut store = store.entries.lock().unwrap();
            remove_expired(&mut store, &command[1]);
            match store.get_mut(&command[1]) {
                Some(Entry {
                    value: Value::List(items),
                    ..
                }) => {
                    for value in &command[2..] {
                        items.push_front(value.clone());
                    }
                    changed.notify_all();
                    format!(":{}\r\n", items.len()).into_bytes()
                }
                Some(_) => {
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec()
                }
                None => {
                    store.insert(
                        command[1].clone(),
                        Entry {
                            value: Value::List(command[2..].iter().rev().cloned().collect()),
                            expires_at: None,
                        },
                    );
                    changed.notify_all();
                    format!(":{}\r\n", command.len() - 2).into_bytes()
                }
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"LLEN") {
        if command.len() != 2 {
            protocol::error("wrong number of arguments for 'llen' command")
        } else {
            let mut store = store.entries.lock().unwrap();
            remove_expired(&mut store, &command[1]);
            match store.get(&command[1]).map(|entry| &entry.value) {
                Some(Value::List(items)) => format!(":{}\r\n", items.len()).into_bytes(),
                Some(_) => {
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec()
                }
                None => b":0\r\n".to_vec(),
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"LPOP") {
        if command.len() != 2 && command.len() != 3 {
            protocol::error("wrong number of arguments for 'lpop' command")
        } else {
            let count = if command.len() == 3 {
                list_ops::parse_count(&command[2])
            } else {
                Ok(1)
            };
            match count {
                Err(error) => error,
                Ok(count) => {
                    let mut store = store.entries.lock().unwrap();
                    remove_expired(&mut store, &command[1]);
                    match store.get_mut(&command[1]) {
                            Some(Entry { value: Value::List(items), .. }) => {
                                if count == 0 {
                                    b"*0\r\n".to_vec()
                                } else {
                                    let values: Vec<_> = items.drain(..count.min(items.len())).collect();
                                    let empty = items.is_empty();
                                    if empty {
                                        store.remove(&command[1]);
                                    }
                                    if command.len() == 2 {
                                        protocol::bulk(&values[0])
                                    } else {
                                        protocol::array(&values)
                                    }
                                }
                            }
                            Some(_) => b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n".to_vec(),
                            None if command.len() == 3 => b"*-1\r\n".to_vec(),
                            None => b"$-1\r\n".to_vec(),
                        }
                }
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"BLPOP") || command[0].eq_ignore_ascii_case(b"BRPOP")
    {
        if command.len() < 3 {
            protocol::error(&format!(
                "wrong number of arguments for '{}' command",
                String::from_utf8_lossy(&command[0]).to_ascii_lowercase()
            ))
        } else {
            match blpop_deadline(command.last().unwrap()) {
                Err(error) => error,
                Ok(deadline) => {
                    let keys = &command[1..command.len() - 1];
                    let mut waiter = Waiter::new(store, probe);
                    loop {
                        if connection_closed(probe) {
                            break b"*-1\r\n".to_vec();
                        }
                        let gate = allow_blocking.then(|| store.command_gate.lock().unwrap());
                        if client_killed(probe) {
                            break b"*-1\r\n".to_vec();
                        }
                        if let Some(response) = aof_write_gate(command, store) {
                            break response;
                        }
                        if gate.is_some() && waiter.read_only() {
                            break READONLY_ERROR.to_vec();
                        }
                        if waiter.cancelled(deadline) {
                            break blocking_timeout_reply(probe);
                        }
                        let mut entries = store.entries.lock().unwrap();
                        if let Some(response) = try_blocking_pop(
                            &mut entries,
                            keys,
                            store,
                            command[0].eq_ignore_ascii_case(b"BRPOP"),
                            &waiter,
                        ) {
                            break response;
                        }
                        if !allow_blocking {
                            break b"*-1\r\n".to_vec();
                        }
                        waiter.park(keys, |_| Interest::List);
                        drop(gate);
                        entries = match wait_for_change(store, entries, deadline, probe) {
                            Some(entries) => entries,
                            None => break blocking_timeout_reply(probe),
                        };
                        drop(entries);
                    }
                }
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"BLMOVE")
        || command[0].eq_ignore_ascii_case(b"BRPOPLPUSH")
    {
        blocking_move(command, store, allow_blocking, probe)
    } else if command[0].eq_ignore_ascii_case(b"LMPOP")
        || command[0].eq_ignore_ascii_case(b"BLMPOP")
    {
        let blocking = command[0].eq_ignore_ascii_case(b"BLMPOP");
        match parse_multi_pop(command, blocking) {
            Err(error) => error,
            Ok(options) => {
                let mut waiter = Waiter::new(store, probe);
                loop {
                    if connection_closed(probe) {
                        break b"*-1\r\n".to_vec();
                    }
                    let gate =
                        (blocking && allow_blocking).then(|| store.command_gate.lock().unwrap());
                    if client_killed(probe) {
                        break b"*-1\r\n".to_vec();
                    }
                    if gate.is_some() {
                        if let Some(response) = aof_write_gate(command, store) {
                            break response;
                        }
                        if waiter.read_only() {
                            break READONLY_ERROR.to_vec();
                        }
                    }
                    if waiter.cancelled(options.deadline) {
                        break blocking_timeout_reply(probe);
                    }
                    let mut entries = store.entries.lock().unwrap();
                    if let Some(response) = try_multi_pop(&mut entries, &options, store, &waiter) {
                        break response;
                    }
                    if !blocking || !allow_blocking {
                        break b"*-1\r\n".to_vec();
                    }
                    waiter.park(options.keys, |_| Interest::List);
                    drop(gate);
                    entries = match wait_for_change(store, entries, options.deadline, probe) {
                        Some(entries) => entries,
                        None => break blocking_timeout_reply(probe),
                    };
                    drop(entries);
                }
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"ZMPOP")
        || command[0].eq_ignore_ascii_case(b"BZMPOP")
        || command[0].eq_ignore_ascii_case(b"BZPOPMIN")
        || command[0].eq_ignore_ascii_case(b"BZPOPMAX")
    {
        zpop_command(command, store, allow_blocking, probe)
    } else if command[0].eq_ignore_ascii_case(b"TYPE") {
        if command.len() != 2 {
            protocol::error("wrong number of arguments for 'type' command")
        } else {
            let mut entries = store.entries.lock().unwrap();
            remove_expired(&mut entries, &command[1]);
            match entries.get(&command[1]).map(|entry| &entry.value) {
                Some(Value::String(_)) => b"+string\r\n".to_vec(),
                Some(Value::List(_)) => b"+list\r\n".to_vec(),
                Some(Value::Stream(_)) => b"+stream\r\n".to_vec(),
                Some(Value::Hash(_)) => b"+hash\r\n".to_vec(),
                Some(Value::Set(_)) => b"+set\r\n".to_vec(),
                Some(Value::SortedSet(_)) => b"+zset\r\n".to_vec(),
                Some(Value::VectorSet(_)) => b"+vectorset\r\n".to_vec(),
                Some(Value::Array(_)) => b"+array\r\n".to_vec(),
                Some(Value::JsonDocument(_)) => b"+ReJSON-RL\r\n".to_vec(),
                None => b"+none\r\n".to_vec(),
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"XADD") {
        streams::add_command(command, store)
    } else if command[0].eq_ignore_ascii_case(b"XRANGE")
        || command[0].eq_ignore_ascii_case(b"XREVRANGE")
    {
        if command.len() != 4 && (command.len() != 6 || !command[4].eq_ignore_ascii_case(b"COUNT"))
        {
            protocol::error(&format!(
                "wrong number of arguments for '{}' command",
                String::from_utf8_lossy(&command[0]).to_ascii_lowercase()
            ))
        } else {
            let reverse = command[0].eq_ignore_ascii_case(b"XREVRANGE");
            let (lower, upper) = if reverse {
                (&command[3], &command[2])
            } else {
                (&command[2], &command[3])
            };
            if let Err(message) = streams::parse_bound(lower, false)
                .and_then(|_| streams::parse_bound(upper, true).map(|_| ()))
            {
                return protocol::error(message);
            }
            let count = if command.len() == 6 {
                match protocol::parse_int(&command[5]) {
                    Some(count) => count,
                    None => return protocol::error("value is not an integer or out of range"),
                }
            } else {
                i64::MAX
            };
            let mut entries = store.entries.lock().unwrap();
            remove_expired(&mut entries, &command[1]);
            match entries.get(&command[1]).map(|entry| &entry.value) {
                Some(Value::Stream(stream)) => {
                    if count <= 0 {
                        b"*-1\r\n".to_vec()
                    } else {
                        let count = usize::try_from(count).unwrap_or(usize::MAX);
                        match if reverse {
                            stream.range_reverse(&command[2], &command[3], Some(count))
                        } else {
                            stream.range(&command[2], &command[3], Some(count))
                        } {
                            Ok(found) => streams::stream_entries(&found),
                            Err(message) => protocol::error(message),
                        }
                    }
                }
                Some(_) => {
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec()
                }
                None => protocol::array(&[]),
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"XDEL") {
        if command.len() < 3 {
            protocol::error("wrong number of arguments for 'xdel' command")
        } else {
            let mut entries = store.entries.lock().unwrap();
            remove_expired(&mut entries, &command[1]);
            match entries.get_mut(&command[1]) {
                Some(Entry {
                    value: Value::Stream(stream),
                    ..
                }) => {
                    let mut ids = HashSet::new();
                    for raw in &command[2..] {
                        match streams::StreamId::parse_query(raw) {
                            Ok(id) => {
                                ids.insert(id);
                            }
                            Err(message) => return protocol::error(message),
                        }
                    }
                    let removed = stream.delete(&ids);
                    if removed != 0 {
                        mark_modified(store, &command[1]);
                    }
                    format!(":{removed}\r\n").into_bytes()
                }
                Some(_) => {
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec()
                }
                None => b":0\r\n".to_vec(),
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"XTRIM") {
        // XTRIM has declared arity -4: fewer arguments is an arity error.
        if command.len() < 4 {
            protocol::error("wrong number of arguments for 'xtrim' command")
        } else if !(command.len() == 4 || (command.len() == 5 && command[3] == b"=")) {
            protocol::error("syntax error")
        } else {
            let threshold = &command[command.len() - 1];
            let maxlen = if command[2].eq_ignore_ascii_case(b"MAXLEN") {
                match protocol::parse_int(threshold) {
                    Some(value) if value >= 0 => match usize::try_from(value) {
                        Ok(value) => Some(value),
                        Err(_) => {
                            return protocol::error("value is not an integer or out of range")
                        }
                    },
                    Some(_) => return protocol::error("The MAXLEN argument must be >= 0."),
                    None => return protocol::error("value is not an integer or out of range"),
                }
            } else {
                None
            };
            let minid = if command[2].eq_ignore_ascii_case(b"MINID") {
                match streams::StreamId::parse_query(threshold) {
                    Ok(value) => Some(value),
                    Err(message) => return protocol::error(message),
                }
            } else {
                None
            };
            if maxlen.is_none() && minid.is_none() {
                return protocol::error("syntax error");
            }
            let mut entries = store.entries.lock().unwrap();
            remove_expired(&mut entries, &command[1]);
            match entries.get_mut(&command[1]) {
                Some(Entry {
                    value: Value::Stream(stream),
                    ..
                }) => {
                    let removed = if let Some(maxlen) = maxlen {
                        stream.trim_maxlen(maxlen)
                    } else {
                        stream.trim_minid(minid.unwrap())
                    };
                    if removed != 0 {
                        mark_modified(store, &command[1]);
                    }
                    format!(":{removed}\r\n").into_bytes()
                }
                Some(_) => {
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec()
                }
                None => b":0\r\n".to_vec(),
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"XREAD") {
        match parse_xread(command) {
            Err(error) => error,
            Ok(options) => {
                let blocking = allow_blocking && options.block.is_some();
                if blocking && connection_closed(probe) {
                    return b"*-1\r\n".to_vec();
                }
                let mut gate = allow_blocking.then(|| store.command_gate.lock().unwrap());
                let mut entries = store.entries.lock().unwrap();
                match xread_ids(&mut entries, options.keys, options.ids) {
                    Err(error) => error,
                    Ok(ids) => {
                        let deadline = match options.block {
                            Some(duration) if !duration.is_zero() => {
                                Instant::now().checked_add(duration)
                            }
                            _ => None,
                        };
                        let mut waiter = Waiter::new(store, probe.filter(|_| blocking));
                        loop {
                            if client_killed(probe) {
                                break b"*-1\r\n".to_vec();
                            }
                            if let Some(response) = aof_write_gate(command, store) {
                                break response;
                            }
                            if waiter.cancelled(deadline) {
                                break blocking_timeout_reply(probe);
                            }
                            match try_xread(
                                &mut entries,
                                options.keys,
                                &ids,
                                options.count,
                                &waiter,
                            ) {
                                Err(error) => break error,
                                Ok(Some(response)) => break response,
                                Ok(None) => {}
                            }
                            if !blocking {
                                break b"*-1\r\n".to_vec();
                            }
                            waiter.park(options.keys, |index| Interest::Stream(ids[index]));
                            drop(gate.take());
                            entries = match wait_for_change(store, entries, deadline, probe) {
                                Some(entries) => entries,
                                None => break blocking_timeout_reply(probe),
                            };
                            drop(entries);
                            if connection_closed(probe) {
                                break b"*-1\r\n".to_vec();
                            }
                            gate = allow_blocking.then(|| store.command_gate.lock().unwrap());
                            entries = store.entries.lock().unwrap();
                        }
                    }
                }
            }
        }
    } else if command[0].eq_ignore_ascii_case(b"XLEN") {
        if command.len() != 2 {
            protocol::error("wrong number of arguments for 'xlen' command")
        } else {
            let mut entries = store.entries.lock().unwrap();
            remove_expired(&mut entries, &command[1]);
            match entries.get(&command[1]).map(|entry| &entry.value) {
                Some(Value::Stream(stream)) => {
                    format!(":{}\r\n", stream.entries.len()).into_bytes()
                }
                Some(_) => {
                    b"-WRONGTYPE Operation against a key holding the wrong kind of value\r\n"
                        .to_vec()
                }
                None => b":0\r\n".to_vec(),
            }
        }
    } else {
        protocol::unknown_command(command)
    }
}

fn validate_queued(command: &[Vec<u8>]) -> Result<(), Vec<u8>> {
    if let Some(error) = keyspace::queue_error(command) {
        return Err(error);
    }
    let name = &command[0];
    let valid = if let Some(valid) = latency::Monitor::valid_arity(command) {
        valid
    } else if let Some(valid) = slowlog::SlowLog::valid_arity(command) {
        valid
    } else if let Some(valid) = connection::valid_arity(command) {
        valid
    } else if let Some(valid) = command_table::valid_arity(command) {
        valid
    } else if let Some(valid) = cluster::valid_arity(command) {
        valid
    } else if name.eq_ignore_ascii_case(b"SAVE")
        || name.eq_ignore_ascii_case(b"BGSAVE")
        || name.eq_ignore_ascii_case(b"BGREWRITEAOF")
    {
        return Err(protocol::error("Command not allowed inside a transaction"));
    } else if name.eq_ignore_ascii_case(b"CONFIG") {
        eviction::valid_arity(command).unwrap_or(false)
    } else if name.eq_ignore_ascii_case(b"PUBSUB")
        && command
            .get(1)
            .is_some_and(|sub| sub.eq_ignore_ascii_case(b"HELP"))
    {
        pubsub::valid_arity(command).unwrap_or(false)
    } else if name.eq_ignore_ascii_case(b"XGROUP") || name.eq_ignore_ascii_case(b"XINFO") {
        stream_groups::valid_arity(command).unwrap_or(false)
    } else if name.eq_ignore_ascii_case(b"ACL") {
        auth::valid_arity(command).unwrap_or(false)
    } else if let Some(valid) = command_table::queued_arity(command) {
        valid
    } else {
        return Err(protocol::unknown_command(command));
    };
    if valid {
        Ok(())
    } else {
        let help = connection::client_subcommand_name(command)
            .or_else(|| stream_groups::help_name(command))
            .or_else(|| {
                command_table::stats_name(command).filter(|n| {
                    matches!(
                        *n,
                        "pubsub|help" | "config|help" | "latency|help" | "slowlog|help"
                    )
                })
            });
        let lower = help.map_or_else(
            || String::from_utf8_lossy(name).to_ascii_lowercase(),
            str::to_owned,
        );
        Err(protocol::error(&format!(
            "wrong number of arguments for '{lower}' command"
        )))
    }
}

fn handle_client(mut stream: TcpStream, store: Store) -> io::Result<()> {
    let mut session = connection::Session::new(&stream)?;
    let client = session.register(&store, &stream)?;
    let mut reader = BufReader::new(client.reader()?);
    stream.set_write_timeout(Some(Duration::from_millis(20)))?;
    let subscription = store
        .pubsub
        .connect(session.id(), Arc::new(Mutex::new(stream.try_clone()?)));
    let mut transaction: Option<Vec<Vec<Vec<u8>>>> = None;
    let mut transaction_error = false;
    let mut asking = false;
    let mut authenticated = !store.auth.required();
    let mut watches = ClientWatches::new(Arc::clone(&store));
    while !client.killed() {
        let command = match protocol::read_command(&mut reader) {
            Ok(Some(command)) => command,
            Ok(None) => break,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) if client.killed() => break,
            Err(error) => {
                let reason = protocol::error_reason(&error);
                let _ = subscription.write(format!("-ERR Protocol error: {reason}\r\n").as_bytes());
                break;
            }
        };
        if client.killed() {
            break;
        }
        if command.is_empty() {
            continue;
        }
        let _command_activity = client.record_command(command_table::activity_name(&command));
        let replies_were_off = session.replies_off();
        let reply_enabled = session.begin_command();
        let is_reply_action = connection::Session::is_reply_action(&command);
        let allow_asking = asking;
        let starts_transaction = command[0].eq_ignore_ascii_case(b"MULTI");
        let ends_transaction =
            command[0].eq_ignore_ascii_case(b"EXEC") || command[0].eq_ignore_ascii_case(b"DISCARD");
        if !command[0].eq_ignore_ascii_case(b"ASKING")
            && !(asking && (command[0].eq_ignore_ascii_case(b"MULTI") || transaction.is_some()))
        {
            asking = false;
        }
        if !authenticated
            && !command[0].eq_ignore_ascii_case(b"AUTH")
            && !command[0].eq_ignore_ascii_case(b"QUIT")
            && !command[0].eq_ignore_ascii_case(b"HELLO")
            && !command[0].eq_ignore_ascii_case(b"RESET")
        {
            store.command_stats.reject(&command);
            if reply_enabled {
                subscription.write(b"-NOAUTH Authentication required.\r\n")?;
            }
            continue;
        }
        let mut started = Instant::now();
        if command[0].eq_ignore_ascii_case(b"RESET") {
            if command.len() != 1 {
                store.command_stats.reject(&command);
                transaction_error |= transaction.is_some();
                if reply_enabled {
                    subscription.write(&protocol::error(
                        "wrong number of arguments for 'reset' command",
                    ))?;
                }
                continue;
            }
            let _gate = store.command_gate.lock().unwrap();
            if client.killed() {
                break;
            }
            started = Instant::now();
            transaction = None;
            client.set_queued(None);
            transaction_error = false;
            asking = false;
            watches.clear();
            subscription.reset();
            client.set_subscribed(false);
            session.reset(&client);
            authenticated = !store.auth.required();
            store
                .command_stats
                .record(&command, b"+RESET\r\n", Some(started.elapsed()));
            if reply_enabled || replies_were_off {
                subscription.write(b"+RESET\r\n")?;
            }
            continue;
        }
        if command[0].eq_ignore_ascii_case(b"REPLSYNC") && !store.read_only() {
            if command.len() > 2 {
                stream.write_all(&protocol::error(
                    "wrong number of arguments for 'replsync' command",
                ))?;
                continue;
            }
            // Replicas from before `ROLE` existed send no port.
            let port = match command.get(1) {
                None => Some(0),
                Some(port) => protocol::parse_int(port).and_then(|port| u16::try_from(port).ok()),
            };
            let Some(port) = port else {
                stream.write_all(&protocol::error("Invalid replica port"))?;
                continue;
            };
            return serve_replica(stream, &store, &client, port);
        }
        if command[0].eq_ignore_ascii_case(b"QUIT") {
            store
                .command_stats
                .record(&command, b"+OK\r\n", Some(started.elapsed()));
            // QUIT has arity -1 in Redis: extra arguments are ignored.
            if reply_enabled {
                subscription.write(b"+OK\r\n")?;
            }
            return Ok(());
        }
        if pubsub::is_subscription_command(&command) && transaction.is_none() {
            let _gate = store.command_gate.lock().unwrap();
            if client.killed() {
                break;
            }
            started = Instant::now();
            // The change writes its own reply; a missing channel is its only error.
            if command_table::violates_declared_arity(&command) {
                store.command_stats.reject(&command);
                subscription.change(&command)?;
            } else {
                subscription.change(&command)?;
                store
                    .command_stats
                    .record(&command, b"", Some(started.elapsed()));
            }
            client.set_subscribed(subscription.active());
            continue;
        }
        if subscription.active() {
            if command[0].eq_ignore_ascii_case(b"PING") {
                let reply = if command.len() > 2 {
                    protocol::error("wrong number of arguments for 'ping' command")
                } else {
                    let payload = command.get(1).map_or(b"".as_slice(), Vec::as_slice);
                    let mut reply = b"*2\r\n".to_vec();
                    reply.extend(protocol::bulk(b"pong"));
                    reply.extend(protocol::bulk(payload));
                    reply
                };
                let _gate = store.command_gate.lock().unwrap();
                started = Instant::now();
                store
                    .command_stats
                    .record(&command, &reply, Some(started.elapsed()));
                if reply_enabled {
                    subscription.write(&reply)?;
                }
            } else {
                store.command_stats.reject(&command);
                let name = connection::client_subcommand_name(&command).map_or_else(
                    || String::from_utf8_lossy(&command[0]).to_ascii_lowercase(),
                    str::to_owned,
                );
                let reason = format!(
                    "Can't execute '{name}': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / QUIT / RESET are allowed in this context"
                );
                if name == "exec" {
                    if reply_enabled {
                        subscription.write(
                            format!("-EXECABORT Transaction discarded because of: {reason}\r\n")
                                .as_bytes(),
                        )?;
                    }
                } else if reply_enabled {
                    subscription.write(&protocol::error(&reason))?;
                }
            }
            continue;
        }
        let route_error = if transaction.is_none() {
            store.cluster.as_ref().and_then(|cluster| {
                cluster.route(&command, &store.entries.lock().unwrap(), allow_asking)
            })
        } else {
            None
        };
        let queued_only = transaction.is_some()
            && !command[0].eq_ignore_ascii_case(b"EXEC")
            && !command[0].eq_ignore_ascii_case(b"DISCARD");
        let latency_started = if queued_only {
            None
        } else {
            store.latency.start(&command)
        };
        let slowlog_started = if queued_only {
            None
        } else {
            store.slowlog.start(&command)
        };
        // MULTI and WATCH run at once inside a transaction; the rest are queued.
        let queues =
            queued_only && !starts_transaction && !command[0].eq_ignore_ascii_case(b"WATCH");
        // Set where the default, up to the end of dispatch, would also count
        // waiting or persistence.
        let mut elapsed = None;
        let mut replied_early = false;
        let mut transaction_reply = false;
        let mut release_subscriptions = false;
        let response = if command[0].eq_ignore_ascii_case(b"AUTH") && transaction.is_none() {
            store.auth.authenticate(&command, &mut authenticated)
        } else if command[0].eq_ignore_ascii_case(b"ASKING") && transaction.is_none() {
            if command.len() != 1 {
                protocol::error("wrong number of arguments for 'asking' command")
            } else if store.cluster.is_none() {
                protocol::error("This instance has cluster support disabled")
            } else {
                asking = true;
                b"+OK\r\n".to_vec()
            }
        } else if let Some(error) = route_error {
            error
        } else if write_denied(&command, &store) {
            // An early answer. The role can still change before the command
            // runs, so every execution path checks again under the gate.
            if transaction.is_some() {
                transaction_error = true;
            }
            READONLY_ERROR.to_vec()
        } else if command[0].eq_ignore_ascii_case(b"WATCH") {
            if command.len() < 2 {
                transaction_error |= transaction.is_some();
                protocol::error("wrong number of arguments for 'watch' command")
            } else if transaction.is_some() {
                protocol::error("WATCH inside MULTI is not allowed")
            } else {
                let _gate = store.command_gate.lock().unwrap();
                if client.killed() {
                    break;
                }
                started = Instant::now();
                watches.watch(&command[1..]);
                b"+OK\r\n".to_vec()
            }
        } else if command[0].eq_ignore_ascii_case(b"UNWATCH") && transaction.is_none() {
            if command.len() != 1 {
                protocol::error("wrong number of arguments for 'unwatch' command")
            } else {
                watches.clear();
                b"+OK\r\n".to_vec()
            }
        } else if command[0].eq_ignore_ascii_case(b"MULTI") {
            if command.len() != 1 {
                transaction_error |= transaction.is_some();
                protocol::error("wrong number of arguments for 'multi' command")
            } else if transaction.is_some() {
                protocol::error("MULTI calls can not be nested")
            } else {
                transaction = Some(Vec::new());
                transaction_error = false;
                b"+OK\r\n".to_vec()
            }
        } else if command[0].eq_ignore_ascii_case(b"DISCARD") {
            if command.len() != 1 {
                transaction_error |= transaction.is_some();
                protocol::error("wrong number of arguments for 'discard' command")
            } else if transaction.take().is_some() {
                transaction_error = false;
                watches.clear();
                b"+OK\r\n".to_vec()
            } else {
                protocol::error("DISCARD without MULTI")
            }
        } else if command[0].eq_ignore_ascii_case(b"EXEC") {
            if command.len() != 1 {
                transaction.take();
                transaction_error = false;
                watches.clear();
                b"-EXECABORT Transaction discarded because of: wrong number of arguments for 'exec' command\r\n".to_vec()
            } else if let Some(queued) = transaction.take() {
                if transaction_error {
                    transaction_error = false;
                    watches.clear();
                    b"-EXECABORT Transaction discarded because of previous errors.\r\n".to_vec()
                } else {
                    let _gate = store.lazy_free.lock_gate(&store.command_gate);
                    if client.killed() {
                        break;
                    }
                    started = Instant::now();
                    let route_error = store.cluster.as_ref().and_then(|cluster| {
                        cluster.route_commands(
                            queued.iter().map(Vec::as_slice),
                            &store.entries.lock().unwrap(),
                            allow_asking,
                        )
                    });
                    let changed = watches.changed();
                    watches.clear();
                    if let Some(error) = route_error {
                        error
                    } else if queued.iter().any(|command| write_denied(command, &store)) {
                        b"-EXECABORT Transaction discarded because of: READONLY You can't write against a read only replica.\r\n".to_vec()
                    } else if changed {
                        b"*-1\r\n".to_vec()
                    } else {
                        let gated_command = queued.iter().find(|queued_command| {
                            is_mutating(queued_command)
                                || hyperloglog::may_update_cache(queued_command)
                        });
                        if let Some(response) = gated_command
                            .and_then(|queued_command| aof_write_gate(queued_command, &store))
                        {
                            transaction_reply = true;
                            response
                        } else {
                            let mut response = if reply_enabled {
                                format!("*{}\r\n", queued.len()).into_bytes()
                            } else {
                                Vec::new()
                            };
                            transaction_reply = true;
                            let writes = queued.iter().any(|command| {
                                is_mutating(command) || hyperloglog::may_update_cache(command)
                            });
                            let subscribes = queued
                                .iter()
                                .any(|command| pubsub::is_subscription_command(command));
                            let holds = subscribes || subscription.active();
                            if holds {
                                subscription.hold();
                            }
                            for queued_command in queued {
                                let queued_started = Instant::now();
                                let result = if queued_command[0].eq_ignore_ascii_case(b"AUTH") {
                                    store.auth.authenticate(&queued_command, &mut authenticated)
                                } else if pubsub::is_subscription_command(&queued_command) {
                                    let reply = subscription.change_frame(&queued_command)?;
                                    client.set_subscribed(subscription.active());
                                    reply
                                } else if queued_command[0].eq_ignore_ascii_case(b"PING")
                                    && subscription.active()
                                {
                                    if queued_command.len() > 2 {
                                        protocol::error(
                                            "wrong number of arguments for 'ping' command",
                                        )
                                    } else {
                                        let payload = queued_command
                                            .get(1)
                                            .map_or(b"".as_slice(), Vec::as_slice);
                                        let mut reply = b"*2\r\n".to_vec();
                                        reply.extend(protocol::bulk(b"pong"));
                                        reply.extend(protocol::bulk(payload));
                                        reply
                                    }
                                } else if let Some(response) = session.execute(
                                    &queued_command,
                                    &store,
                                    &client,
                                    &mut authenticated,
                                ) {
                                    response
                                } else if write_denied(&queued_command, &store) {
                                    // A queued REPLICAOF demoted the server.
                                    READONLY_ERROR.to_vec()
                                } else {
                                    execute_checked(&queued_command, &store, false)
                                };
                                store.command_stats.record(
                                    &queued_command,
                                    &result,
                                    Some(queued_started.elapsed()),
                                );
                                if session.reply_for(
                                    connection::Session::is_reply_action(&queued_command),
                                    !session.replies_off(),
                                ) {
                                    response.extend(result);
                                }
                            }
                            elapsed = Some(started.elapsed());
                            if writes {
                                if let Err(error) = save_and_publish(&store) {
                                    response = misconf(&error);
                                }
                            }
                            if subscribes {
                                // Write the reply while the gate is held so a
                                // delivery cannot overtake it; the budget drops a
                                // stalled client instead of freezing the server.
                                if !response.is_empty() {
                                    subscription.write_transaction(&response)?;
                                }
                                replied_early = true;
                            }
                            release_subscriptions = holds;
                            response
                        }
                    }
                }
            } else {
                protocol::error("EXEC without MULTI")
            }
        } else if let Some(queued) = transaction.as_mut() {
            match validate_queued(&command) {
                Ok(()) => {
                    let route_error = store.cluster.as_ref().and_then(|cluster| {
                        cluster.route(&command, &store.entries.lock().unwrap(), allow_asking)
                    });
                    if let Some(error) = route_error {
                        transaction_error = true;
                        error
                    } else {
                        // The slowlog record after dispatch still borrows the
                        // command, and queued commands are not slowlogged.
                        queued.push(command.clone());
                        client.set_queued(Some(queued.len()));
                        b"+QUEUED\r\n".to_vec()
                    }
                }
                Err(error) => {
                    transaction_error = true;
                    error
                }
            }
        } else if command[0].eq_ignore_ascii_case(b"XREADGROUP") {
            let probe = client.disconnect_probe()?;
            let response = stream_groups::blocking_read(&command, &store, &probe)?;
            if probe.killed() {
                break;
            }
            response
        } else if command[0].eq_ignore_ascii_case(b"BLPOP")
            || command[0].eq_ignore_ascii_case(b"BRPOP")
            || command[0].eq_ignore_ascii_case(b"BLMOVE")
            || command[0].eq_ignore_ascii_case(b"BRPOPLPUSH")
            || command[0].eq_ignore_ascii_case(b"BLMPOP")
            || command[0].eq_ignore_ascii_case(b"BZMPOP")
            || command[0].eq_ignore_ascii_case(b"BZPOPMIN")
            || command[0].eq_ignore_ascii_case(b"BZPOPMAX")
            || command[0].eq_ignore_ascii_case(b"XREAD")
        {
            let probe = client.disconnect_probe()?;
            let admission_error =
                if is_mutating(&command) || hyperloglog::may_update_cache(&command) {
                    let _gate = store.command_gate.lock().unwrap();
                    aof_write_gate(&command, &store)
                } else {
                    None
                };
            let mut response = admission_error
                .unwrap_or_else(|| execute_command(&command, &store, true, Some(&probe)));
            record_write(&store, &command, &response);
            if (is_mutating(&command) || hyperloglog::may_update_cache(&command))
                && !response.starts_with(b"-MISCONF ")
            {
                let _gate = store.command_gate.lock().unwrap();
                if let Err(error) = save_and_publish(&store) {
                    response = misconf(&error);
                }
            }
            // A disconnect or input overflow cancels the wait. Don't send
            // the internal null reply as if the command had timed out.
            if probe.killed() {
                break;
            }
            response
        } else {
            // Only SORT has work to do before its turn.
            let prepared = sort::prepare(&command, &store);
            let ahead = prepared
                .as_ref()
                .map_or(Duration::ZERO, |prepared| prepared.elapsed);
            let _gate = store.lazy_free.lock_gate(&store.command_gate);
            if client.killed() {
                break;
            }
            started = Instant::now();
            let mut response = session
                .execute(&command, &store, &client, &mut authenticated)
                .unwrap_or_else(|| {
                    if let Some(error) = store.cluster.as_ref().and_then(|cluster| {
                        cluster.route(&command, &store.entries.lock().unwrap(), allow_asking)
                    }) {
                        error
                    } else if write_denied(&command, &store) {
                        READONLY_ERROR.to_vec()
                    } else if let Some(prepared) = prepared {
                        prepared.finish(&command, &store)
                    } else {
                        execute_checked(&command, &store, true)
                    }
                });
            elapsed = Some(ahead + started.elapsed());
            if (is_mutating(&command) || hyperloglog::may_update_cache(&command))
                && !response.starts_with(b"-MISCONF ")
            {
                if let Err(error) = save_and_publish(&store) {
                    response = misconf(&error);
                }
            }
            response
        };
        if ends_transaction {
            asking = false;
        }
        if starts_transaction || ends_transaction {
            client.set_queued(transaction.as_ref().map(Vec::len));
        }
        if !queues {
            // The wait inside a blocking command is not execution time, and the
            // two are not measured apart.
            let elapsed = if latency::is_blocking(&command) {
                None
            } else {
                Some(elapsed.unwrap_or_else(|| started.elapsed()))
            };
            store.command_stats.record(&command, &response, elapsed);
        } else if response.starts_with(b"-") {
            store.command_stats.reject(&command);
        }
        store.latency.record(latency_started);
        if store.slowlog.over_threshold(slowlog_started) {
            store.slowlog.record(
                slowlog_started,
                &command,
                session.peer().to_string().as_bytes(),
                client.name().as_bytes(),
            );
        }
        if !replied_early
            && !response.is_empty()
            && (transaction_reply || session.reply_for(is_reply_action, reply_enabled))
        {
            subscription.write(&response)?;
        }
        if release_subscriptions {
            subscription.release()?;
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let started_at = Instant::now();
    let args: Vec<String> = std::env::args().collect();
    const USAGE: &str = "usage: reru [--port PORT] [--bind ADDRESS] [--snapshot FILE] [--appendonly FILE] [--dir DIR] [--dbfilename FILE] [--replicaof HOST PORT] [--requirepass PASSWORD | --requirepass-file FILE] [--masterauth PASSWORD | --masterauth-file FILE] [--maxmemory SIZE] [--maxmemory-policy POLICY] [--maxclients COUNT] [--cluster-node ID@IP:PORT@START-END]... [--cluster-state FILE]";
    if args.len() == 2 && matches!(args[1].as_str(), "--version" | "-V") {
        println!("ReRu {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    if args.len() == 2 && matches!(args[1].as_str(), "--help" | "-h") {
        println!("ReRu {}\n{USAGE}\nExperimental Redis-compatible server. See docs/COMPATIBILITY.md for supported behavior.", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let mut port = 6379;
    let mut bind_address = String::from("127.0.0.1");
    let mut snapshot_path = None;
    let mut aof_path = None;
    let mut rdb_dir = None;
    let mut rdb_filename = None;
    let mut replica_of = None;
    let mut requirepass = None;
    let mut masterauth = None;
    let mut maxmemory = 0;
    let mut maxclients = clients::DEFAULT_MAX_CLIENTS;
    let mut maxmemory_policy = eviction::Policy::NoEviction;
    let mut cluster_nodes = Vec::new();
    let mut cluster_state = None;
    let mut index = 1;
    while index < args.len() {
        let value = args
            .get(index + 1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, USAGE))?;
        match args[index].as_str() {
            "--requirepass" => requirepass = Some(value.as_bytes().to_vec()),
            "--masterauth" => masterauth = Some(value.as_bytes().to_vec()),
            "--requirepass-file" => {
                requirepass = Some(auth::read_password_file(std::path::Path::new(value))?)
            }
            "--masterauth-file" => {
                masterauth = Some(auth::read_password_file(std::path::Path::new(value))?)
            }
            "--port" => {
                port = value.parse::<u16>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "--port must be a valid port")
                })?
            }
            "--bind" => {
                if value.parse::<std::net::IpAddr>().is_err() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--bind must be an IP address",
                    ));
                }
                bind_address = value.to_string();
            }
            "--snapshot" => snapshot_path = Some(PathBuf::from(value)),
            "--maxclients" => {
                maxclients = value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--maxclients must be a positive integer",
                        )
                    })?;
            }
            "--appendonly" => aof_path = Some(PathBuf::from(value)),
            "--dir" => rdb_dir = Some(PathBuf::from(value)),
            "--dbfilename" => {
                let path = PathBuf::from(value);
                if path.components().count() != 1 || path.file_name().is_none() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--dbfilename must be a filename",
                    ));
                }
                rdb_filename = Some(path);
            }
            "--maxmemory" => {
                maxmemory = eviction::parse_size(value).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid --maxmemory size")
                })?
            }
            "--maxmemory-policy" => {
                maxmemory_policy = eviction::Policy::parse(value).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid --maxmemory-policy")
                })?
            }
            "--cluster-node" => cluster_nodes.push(value.to_string()),
            "--cluster-state" => cluster_state = Some(PathBuf::from(value)),
            "--replicaof" => {
                let upstream_port = args
                    .get(index + 2)
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "missing replica port")
                    })?
                    .parse::<u16>()
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "invalid replica port")
                    })?;
                replica_of = Some(replication::Upstream {
                    host: value.to_string(),
                    port: upstream_port,
                });
                index += 1;
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
        }
        index += 2;
    }

    let rdb_path = if rdb_dir.is_some() || rdb_filename.is_some() {
        Some(
            rdb_dir
                .unwrap_or_else(|| PathBuf::from("."))
                .join(rdb_filename.unwrap_or_else(|| PathBuf::from("dump.rdb"))),
        )
    } else {
        None
    };
    if masterauth.is_some() && replica_of.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--masterauth requires --replicaof",
        ));
    }
    if rdb_path.is_some() && (snapshot_path.is_some() || aof_path.is_some()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "RDB mode cannot be combined with --snapshot or --appendonly",
        ));
    }
    if aof_path.is_some() && (snapshot_path.is_some() || replica_of.is_some()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--appendonly cannot be combined with --snapshot or --replicaof",
        ));
    }
    if !cluster_nodes.is_empty() && replica_of.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "static cluster nodes cannot use --replicaof",
        ));
    }

    let listener = TcpListener::bind((bind_address.as_str(), port))?;
    let bound = listener.local_addr()?;
    let cluster = cluster::Cluster::configure(&cluster_nodes, bound, cluster_state)?;
    let entries = if let Some(path) = &snapshot_path {
        persistence::load(path)?
    } else if let Some(path) = &rdb_path {
        rdb::load(path)?
    } else {
        HashMap::new()
    };
    let mut dataset: Dataset = entries.into();
    if replica_of.is_some() {
        dataset.disable_expired_key_tracking();
    }
    let store: Store = Arc::new(SharedStore {
        started_at,
        bound_address: bound,
        entries: Mutex::new(dataset),
        changed: Condvar::new(),
        waiters: waiters::Queues::default(),
        command_gate: Mutex::new(()),
        snapshot_path,
        aof_path,
        rdb: rdb::Persistence::new(rdb_path),
        replicas: Mutex::new(Vec::new()),
        role: replication::Role::new(masterauth.filter(|password| !password.is_empty())),
        watched_keys: Mutex::new(HashMap::new()),
        pending_keys: Mutex::new(HashSet::new()),
        staged_keys: Mutex::new(None),
        eviction: eviction::Eviction::new(maxmemory, maxmemory_policy),
        expiry: expiry::Expiry::default(),
        latency: latency::Monitor::default(),
        lazy_free: lazy_free::LazyFree::start(),
        slowlog: slowlog::SlowLog::default(),
        command_stats: command_stats::CommandStats::default(),
        clients: Arc::new(clients::Limits::new(maxclients)),
        aof_state: aof::State::default(),
        client_registry: clients::Registry::default(),
        aof_rewrite: aof::Rewrite::default(),
        auth: auth::Settings::new(requirepass),
        pubsub: pubsub::Hub::default(),
        cluster,
    });
    if let Some(path) = &store.aof_path {
        aof::replay(path, &store)?;
    }
    if let Some(cluster) = &store.cluster {
        cluster.validate_keys(&store.entries.lock().unwrap())?;
    }
    if replica_of.is_none() {
        store.eviction.evict(&store);
        save_and_publish(&store)?;
    }
    // Take the replica role before the expiry worker starts, so that it never
    // sees a replica as a primary.
    if let Some(upstream) = replica_of {
        let _gate = store.command_gate.lock().unwrap();
        replication::set_upstream(&store, Some(upstream))?;
    }
    expiry::start(&store)?;
    let timeout_store = Arc::clone(&store);
    std::thread::Builder::new()
        .name("client-timeouts".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(100));
            timeout_store.client_registry.close_idle();
        })?;
    eprintln!("ReRu listening on {}:{}", bound.ip(), bound.port());
    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(stream) => stream,
            // A single aborted or resource-limited connection must not stop the
            // listener. Back off briefly so a persistent error cannot spin.
            Err(error) => {
                eprintln!("accept error: {error}");
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        let Some(permit) = store.clients.acquire() else {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
            let _ = stream.write_all(b"-ERR max number of clients reached\r\n");
            continue;
        };
        let store = Arc::clone(&store);
        if let Err(error) = std::thread::Builder::new()
            .name("client".into())
            .spawn(move || {
                let _permit = permit;
                if let Err(error) = handle_client(stream, store) {
                    eprintln!("client error: {error}");
                }
            })
        {
            eprintln!("could not start client thread: {error}");
        }
    }
    Ok(())
}

/// A store without persistence, for unit tests.
#[cfg(test)]
fn test_store(maxmemory: usize, lazy_free: lazy_free::LazyFree) -> Store {
    Arc::new(SharedStore {
        started_at: Instant::now(),
        bound_address: "127.0.0.1:0".parse().unwrap(),
        entries: Mutex::default(),
        changed: Condvar::new(),
        waiters: waiters::Queues::default(),
        command_gate: Mutex::new(()),
        snapshot_path: None,
        aof_path: None,
        rdb: rdb::Persistence::new(None),
        replicas: Mutex::default(),
        role: replication::Role::new(None),
        watched_keys: Mutex::default(),
        pending_keys: Mutex::default(),
        staged_keys: Mutex::default(),
        eviction: eviction::Eviction::new(maxmemory, eviction::Policy::NoEviction),
        expiry: expiry::Expiry::default(),
        latency: latency::Monitor::default(),
        lazy_free,
        slowlog: slowlog::SlowLog::default(),
        command_stats: command_stats::CommandStats::default(),
        clients: Arc::new(clients::Limits::new(8)),
        aof_state: aof::State::default(),
        client_registry: clients::Registry::default(),
        aof_rewrite: aof::Rewrite::default(),
        auth: auth::Settings::new(None),
        pubsub: pubsub::Hub::default(),
        cluster: None,
    })
}

#[cfg(test)]
mod aof_rewrite_regression_tests {
    use super::*;
    use std::path::Path;

    fn make_store(path: &Path) -> Store {
        Arc::new(SharedStore {
            started_at: Instant::now(),
            entries: Mutex::new(Dataset::default()),
            changed: Condvar::new(),
            waiters: waiters::Queues::default(),
            command_gate: Mutex::new(()),
            snapshot_path: None,
            aof_path: Some(path.to_path_buf()),
            aof_state: aof::State::default(),
            aof_rewrite: aof::Rewrite::default(),
            auth: auth::Settings::new(None),
            rdb: rdb::Persistence::new(None),
            replicas: Mutex::new(Vec::new()),
            role: replication::Role::new(None),
            watched_keys: Mutex::new(HashMap::new()),
            pending_keys: Mutex::new(HashSet::new()),
            staged_keys: Mutex::new(None),
            eviction: eviction::Eviction::new(0, eviction::Policy::NoEviction),
            expiry: expiry::Expiry::default(),
            latency: latency::Monitor::default(),
            lazy_free: lazy_free::LazyFree::start(),
            slowlog: slowlog::SlowLog::default(),
            command_stats: command_stats::CommandStats::default(),
            clients: Arc::new(clients::Limits::new(usize::MAX)),
            client_registry: clients::Registry::default(),
            pubsub: pubsub::Hub::default(),
            cluster: None,
            bound_address: "127.0.0.1:0".parse().unwrap(),
        })
    }

    #[test]
    fn blocking_pop_change_survives_rewrite_before_save_and_restart() {
        let path = std::env::temp_dir().join(format!(
            "reru-pending-rewrite-{}-{}.aof",
            std::process::id(),
            unix_millis()
        ));
        let store = make_store(&path);
        aof::replay(&path, &store).unwrap();
        {
            let _gate = store.command_gate.lock().unwrap();
            assert_eq!(
                execute_checked(
                    &[b"RPUSH".to_vec(), b"k".to_vec(), b"x".to_vec()],
                    &store,
                    false
                ),
                b":1\r\n"
            );
            save_and_publish(&store).unwrap();
        }

        let gate = store.command_gate.lock().unwrap();
        assert_eq!(
            aof::bgrewrite(&[b"BGREWRITEAOF".to_vec()], &store),
            b"+Background append only file rewriting started\r\n"
        );
        assert_eq!(
            execute_checked(
                &[b"BLPOP".to_vec(), b"k".to_vec(), b"0".to_vec()],
                &store,
                false
            ),
            b"*2\r\n$1\r\nk\r\n$1\r\nx\r\n"
        );
        drop(gate);

        let deadline = Instant::now() + Duration::from_secs(5);
        while aof::info(&store).contains("aof_rewrite_in_progress:1\r\n") {
            assert!(Instant::now() < deadline, "AOF rewrite did not finish");
            std::thread::yield_now();
        }

        let restarted = make_store(&path);
        aof::replay(&path, &restarted).unwrap();
        assert_eq!(
            execute_checked(&[b"LLEN".to_vec(), b"k".to_vec()], &restarted, false),
            b":0\r\n"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn empty_rewrite_delta_does_not_send_a_replica_frame() {
        let path = std::env::temp_dir().join(format!(
            "reru-empty-replica-delta-{}-{}.aof",
            std::process::id(),
            unix_millis()
        ));
        let store = make_store(&path);
        let (sender, receiver) = mpsc::sync_channel(1);
        store
            .replicas
            .lock()
            .unwrap()
            .push(replication::Downstream {
                sender,
                ip: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                port: 0,
                online: Arc::new(AtomicBool::new(false)),
            });
        publish_replica_delta(&store, &[]).unwrap();

        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }
}

#[cfg(test)]
mod role_tests {
    use super::*;
    use replication::{Role, Update, Upstream};

    fn store() -> Store {
        test_store(0, lazy_free::LazyFree::start())
    }

    fn store_with_aof_path(aof_path: PathBuf) -> Store {
        Arc::new(SharedStore {
            started_at: Instant::now(),
            entries: Mutex::default(),
            changed: Condvar::new(),
            waiters: waiters::Queues::default(),
            command_gate: Mutex::new(()),
            snapshot_path: None,
            aof_path: Some(aof_path),
            aof_state: aof::State::default(),
            aof_rewrite: aof::Rewrite::default(),
            auth: auth::Settings::new(None),
            rdb: rdb::Persistence::new(None),
            replicas: Mutex::default(),
            role: Role::new(None),
            watched_keys: Mutex::default(),
            pending_keys: Mutex::default(),
            staged_keys: Mutex::default(),
            eviction: eviction::Eviction::new(0, eviction::Policy::NoEviction),
            expiry: expiry::Expiry::default(),
            latency: latency::Monitor::default(),
            lazy_free: lazy_free::LazyFree::start(),
            slowlog: slowlog::SlowLog::default(),
            command_stats: command_stats::CommandStats::default(),
            clients: Arc::new(clients::Limits::new(1)),
            client_registry: clients::Registry::default(),
            pubsub: pubsub::Hub::default(),
            cluster: None,
            bound_address: "127.0.0.1:0".parse().unwrap(),
        })
    }

    fn follow(store: &Store, port: u16) {
        let _gate = store.command_gate.lock().unwrap();
        // Nothing listens on these ports; only the role matters here.
        let upstream = Upstream {
            host: "127.0.0.1".to_owned(),
            port,
        };
        replication::set_upstream(store, Some(upstream)).unwrap();
    }

    fn string(value: &[u8]) -> HashMap<Vec<u8>, Entry> {
        let entry = Entry {
            value: Value::String(value.to_vec()),
            expires_at: None,
        };
        HashMap::from([(b"key".to_vec(), entry)])
    }

    fn value(store: &Store) -> Vec<u8> {
        match &store
            .entries
            .lock()
            .unwrap()
            .get(b"key".as_slice())
            .unwrap()
            .value
        {
            Value::String(value) => value.clone(),
            _ => panic!("expected a string"),
        }
    }

    #[test]
    fn decoded_frames_from_a_retired_link_are_not_applied_after_a_b_a() {
        let store = store();
        store.entries.lock().unwrap().replace(string(b"kept"));
        follow(&store, 1);
        // set_upstream bumps the generation once per change, starting at 0.
        let first_link = 1;
        follow(&store, 2);
        follow(&store, 1);

        let full = || Update::Full {
            entries: string(b"stale"),
            snapshot: &[],
        };
        let delta = Update::Delta {
            changed_keys: HashSet::from([b"key".to_vec()]),
            entries: string(b"stale"),
        };
        let mut synced = false;
        assert!(!replication::apply(&store, first_link, full(), &mut synced).unwrap());
        let mut synced = true;
        assert!(!replication::apply(&store, first_link, delta, &mut synced).unwrap());
        assert_eq!(value(&store), b"kept");

        // The same frame from the current link to the same address applies.
        let mut synced = false;
        assert!(replication::apply(&store, 3, full(), &mut synced).unwrap());
        assert_eq!(value(&store), b"stale");
    }

    #[test]
    fn expiry_tracking_follows_runtime_role_changes_with_aof_enabled() {
        let store = store_with_aof_path(PathBuf::from("role-expiry-test.aof"));
        let deadline = Instant::now() + Duration::from_secs(60);
        let entry = Entry {
            value: Value::String(b"expires".to_vec()),
            expires_at: Some(Deadline {
                at: deadline,
                unix_ms: unix_millis() + 60_000,
            }),
        };
        store
            .entries
            .lock()
            .unwrap()
            .replace(HashMap::from([(b"key".to_vec(), entry)]));
        store.expiry.rebuild(&store.entries.lock().unwrap());
        assert_eq!(store.expiry.indexed_keys(), 1);

        follow(&store, 1);
        assert!(store.read_only());
        assert_eq!(store.expiry.indexed_keys(), 0);

        {
            let _gate = store.command_gate.lock().unwrap();
            replication::set_upstream(&store, None).unwrap();
        }
        assert!(!store.read_only());
        assert_eq!(store.expiry.indexed_keys(), 1);
    }

    #[test]
    fn promotion_preserves_failed_aof_until_rewrite_and_resumes_expiry() {
        let path = std::env::temp_dir().join(format!(
            "reru-role-aof-failure-{}-{}.aof",
            std::process::id(),
            unix_millis()
        ));
        let store = store_with_aof_path(path.clone());
        aof::replay(&path, &store).unwrap();
        {
            let _gate = store.command_gate.lock().unwrap();
            assert_eq!(
                execute_checked(
                    &[
                        b"SET".to_vec(),
                        b"expires".to_vec(),
                        b"soon".to_vec(),
                        b"PX".to_vec(),
                        b"60000".to_vec(),
                    ],
                    &store,
                    false
                ),
                b"+OK\r\n"
            );
            save_and_publish(&store).unwrap();
        }
        expiry::start(&store).unwrap();

        // AOF-enabled replicas cannot currently be created through commands;
        // set the role internally to cover promotion with a failed AOF.
        std::fs::write(&path, []).unwrap();
        assert!(aof::admit(&path, &store.aof_state).is_err());
        assert!(store.aof_state.is_failed());
        {
            let _gate = store.command_gate.lock().unwrap();
            replication::set_upstream(
                &store,
                Some(Upstream {
                    host: "127.0.0.1".to_owned(),
                    port: 1,
                }),
            )
            .unwrap();
        }
        assert!(store.read_only());
        assert_eq!(store.expiry.indexed_keys(), 0);

        let reply = {
            let _gate = store.command_gate.lock().unwrap();
            replication::replicaof(
                &[b"REPLICAOF".to_vec(), b"NO".to_vec(), b"ONE".to_vec()],
                &store,
            )
        };
        assert_eq!(reply, b"+OK\r\n");
        assert!(!store.read_only());
        assert!(store.aof_state.is_failed());
        assert_eq!(store.expiry.indexed_keys(), 1);

        {
            let _gate = store.command_gate.lock().unwrap();
            assert_eq!(
                execute_checked(
                    &[b"SET".to_vec(), b"blocked".to_vec(), b"value".to_vec()],
                    &store,
                    false
                ),
                b"-MISCONF Errors persisting the dataset: AOF requires rewrite\r\n"
            );
            assert_eq!(
                execute_checked(
                    &[
                        b"SET".to_vec(),
                        b"blocked-again".to_vec(),
                        b"value".to_vec()
                    ],
                    &store,
                    false
                ),
                b"-MISCONF Errors persisting the dataset: AOF requires rewrite\r\n"
            );
            assert!(!store
                .entries
                .lock()
                .unwrap()
                .contains_key(b"blocked".as_slice()));
            assert!(!store
                .entries
                .lock()
                .unwrap()
                .contains_key(b"blocked-again".as_slice()));
            assert_eq!(
                aof::bgrewrite(&[b"BGREWRITEAOF".to_vec()], &store),
                b"+Background append only file rewriting started\r\n"
            );
        }

        let rewrite_deadline = Instant::now() + Duration::from_secs(5);
        while aof::info(&store).contains("aof_rewrite_in_progress:1\r\n") {
            assert!(
                Instant::now() < rewrite_deadline,
                "AOF rewrite did not finish"
            );
            std::thread::yield_now();
        }
        assert!(!store.aof_state.is_failed());
        {
            let _gate = store.command_gate.lock().unwrap();
            assert_eq!(
                execute_checked(
                    &[b"SET".to_vec(), b"recovered".to_vec(), b"yes".to_vec()],
                    &store,
                    false
                ),
                b"+OK\r\n"
            );
            save_and_publish(&store).unwrap();
            assert_eq!(
                execute_checked(
                    &[b"PEXPIRE".to_vec(), b"expires".to_vec(), b"100".to_vec(),],
                    &store,
                    false
                ),
                b":1\r\n"
            );
            save_and_publish(&store).unwrap();
        }

        let expiry_deadline = Instant::now() + Duration::from_secs(5);
        while store.expiry.active_expired_keys() == 0 {
            assert!(
                Instant::now() < expiry_deadline,
                "active expiry did not resume after AOF recovery"
            );
            std::thread::yield_now();
        }
        assert!(!store
            .entries
            .lock()
            .unwrap()
            .contains_key(b"expires".as_slice()));
        std::fs::remove_file(path).unwrap();
    }
}
