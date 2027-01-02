// SPDX-License-Identifier: AGPL-3.0-only
use crate::{persistence, protocol, Entry, Store};
use std::collections::{HashMap, HashSet};
use std::io::{self, Cursor, Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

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

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// How often a quiet replica link checks that its role is still current.
const LINK_POLL: Duration = Duration::from_millis(100);
const RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone)]
pub struct Upstream {
    pub host: String,
    pub port: u16,
}

/// Where a replica's link to its primary stands, named as in `ROLE`.
#[derive(Clone, Copy, Default, PartialEq)]
enum LinkState {
    /// Waiting to dial, also after a link was lost.
    #[default]
    Connect,
    Connecting,
    /// The handshake is sent and the full sync is not installed yet.
    Sync,
    Connected,
}

impl LinkState {
    fn name(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Connecting => "connecting",
            Self::Sync => "sync",
            Self::Connected => "connected",
        }
    }
}

/// A replica attached to this primary. The list of these both feeds the
/// replicas and answers `ROLE` and `INFO replication`.
pub struct Downstream {
    pub sender: SyncSender<Arc<[u8]>>,
    pub ip: IpAddr,
    /// The replica's listening port, or 0 if its handshake did not send one.
    pub port: u16,
    /// Set once the full sync has been written to the link.
    pub online: Arc<AtomicBool>,
}

/// Removes a replica from the list when its link ends, however it ends.
/// Without this, an idle primary would list it until the next write failed.
pub struct Attached<'a> {
    replicas: &'a Mutex<Vec<Downstream>>,
    online: Arc<AtomicBool>,
}

impl<'a> Attached<'a> {
    pub fn new(replicas: &'a Mutex<Vec<Downstream>>, online: Arc<AtomicBool>) -> Self {
        Self { replicas, online }
    }

    pub fn set_online(&self) {
        self.online.store(true, Ordering::Release);
    }
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        self.replicas
            .lock()
            .unwrap()
            .retain(|replica| !Arc::ptr_eq(&replica.online, &self.online));
    }
}

#[derive(Default)]
struct State {
    upstream: Option<Upstream>,
    link: LinkState,
    generation: u64,
    demotions: u64,
}

/// Whether this server is a primary or follows one.
///
/// The role only changes while `command_gate` is held, so a caller that holds
/// the gate sees a stable answer. `state` is a leaf lock: nothing else is
/// acquired while it is held. Every change bumps `generation`, and a follower
/// compares its own generation under the gate before it applies anything.
/// Addresses alone would not do: after A -> B -> A the address matches again,
/// but a frame read from the first link to A is still stale.
pub struct Role {
    state: Mutex<State>,
    password: Option<Vec<u8>>,
}

impl Role {
    pub fn new(password: Option<Vec<u8>>) -> Self {
        Self {
            state: Mutex::default(),
            password,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn is_replica(&self) -> bool {
        self.state().upstream.is_some()
    }

    /// Counts changes to a new primary, so a blocked writer notices a demotion
    /// even if the server was promoted again before it woke.
    pub fn demotions(&self) -> u64 {
        self.state().demotions
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.state().generation == generation
    }

    /// Ignored from a retired follower, so it cannot describe the new link.
    fn set_link(&self, generation: u64, link: LinkState) {
        let mut state = self.state();
        if state.generation == generation {
            state.link = link;
        }
    }

    /// The primary being followed and the state of the link to it, read
    /// together so that a report never mixes two targets.
    fn following(&self) -> Option<(Upstream, LinkState)> {
        let state = self.state();
        state
            .upstream
            .clone()
            .map(|upstream| (upstream, state.link))
    }
}

/// `ROLE`. ReRu keeps no replication offset, so the offset fields Redis
/// requires are 0, or -1 while a replica's link is not connected.
pub fn role(command: &[Vec<u8>], store: &Store) -> Vec<u8> {
    if command.len() != 1 {
        return protocol::error("wrong number of arguments for 'role' command");
    }
    if let Some((upstream, link)) = store.role.following() {
        let offset = if link == LinkState::Connected { 0 } else { -1 };
        let mut reply = b"*5\r\n".to_vec();
        reply.extend(protocol::bulk(b"slave"));
        reply.extend(protocol::bulk(upstream.host.as_bytes()));
        reply.extend(format!(":{}\r\n", upstream.port).into_bytes());
        reply.extend(protocol::bulk(link.name().as_bytes()));
        reply.extend(format!(":{offset}\r\n").into_bytes());
        return reply;
    }
    // As in Redis, a replica still receiving its full sync is not listed here.
    let replicas: Vec<_> = store
        .replicas
        .lock()
        .unwrap()
        .iter()
        .filter(|replica| replica.online.load(Ordering::Acquire))
        .map(|replica| {
            protocol::array(&[
                replica.ip.to_string().into_bytes(),
                replica.port.to_string().into_bytes(),
                b"0".to_vec(),
            ])
        })
        .collect();
    let mut reply = b"*3\r\n".to_vec();
    reply.extend(protocol::bulk(b"master"));
    reply.extend(b":0\r\n");
    reply.extend(format!("*{}\r\n", replicas.len()).into_bytes());
    reply.extend(replicas.concat());
    reply
}

/// The `INFO replication` section. Offsets, lag and replication IDs are left
/// out: they describe PSYNC, which ReRu does not use.
pub fn info(store: &Store) -> String {
    let mut section = String::from("# Replication\r\n");
    if let Some((upstream, link)) = store.role.following() {
        // The host is whatever REPLICAOF was given; it must not start a line.
        let host = upstream.host.replace(char::is_control, "?");
        let status = if link == LinkState::Connected {
            "up"
        } else {
            "down"
        };
        // ReRu has no chained replication, so a replica has no replicas.
        section.push_str(&format!(
            "role:slave\r\nmaster_host:{host}\r\nmaster_port:{}\r\nmaster_link_status:{status}\r\nconnected_slaves:0\r\n",
            upstream.port
        ));
    } else {
        let replicas = store.replicas.lock().unwrap();
        section.push_str(&format!(
            "role:master\r\nconnected_slaves:{}\r\n",
            replicas.len()
        ));
        for (index, replica) in replicas.iter().enumerate() {
            let state = if replica.online.load(Ordering::Acquire) {
                "online"
            } else {
                "send_bulk"
            };
            section.push_str(&format!(
                "slave{index}:ip={},port={},state={state}\r\n",
                replica.ip, replica.port
            ));
        }
    }
    section.push_str("\r\n");
    section
}

/// Makes the server follow `upstream`, or a primary again for `None`, and
/// retires the previous follower without waiting for it. The caller holds
/// `command_gate`, except at startup before the listener accepts clients.
pub fn set_upstream(store: &Store, upstream: Option<Upstream>) -> io::Result<()> {
    let was_replica = store.role.is_replica();
    // Writes made earlier in the same EXEC belong to the primary role: persist
    // and publish them before the downstream links are dropped.
    if !was_replica {
        if let Err(error) = crate::save_and_publish(store) {
            eprintln!("persistence before role change failed: {error}");
        }
    }
    {
        // The new follower blocks on this lock until the role is in place, and
        // a failed spawn leaves the role untouched.
        let mut state = store.role.state();
        let generation = state.generation.wrapping_add(1);
        if let Some(upstream) = upstream.clone() {
            let store = Store::clone(store);
            std::thread::Builder::new()
                .name("replica".into())
                .spawn(move || follow(&upstream, generation, &store))?;
        }
        state.generation = generation;
        if upstream.is_some() {
            state.demotions = state.demotions.wrapping_add(1);
        }
        state.upstream = upstream;
        state.link = LinkState::Connect;
    }
    let is_replica = store.role.is_replica();
    if !was_replica && is_replica {
        // ReRu has no chained replication.
        store.replicas.lock().unwrap().clear();
        store.client_registry.kill_replicas();
        store.expiry.clear();
    } else if was_replica && !is_replica {
        store.expiry.rebuild(&store.entries.lock().unwrap());
    }
    // Taking the dataset lock first means a blocked client is either waiting on
    // the condition variable or has not checked the role yet.
    let _entries = store.entries.lock().unwrap();
    store.changed.notify_all();
    Ok(())
}

/// `REPLICAOF NO ONE` and `REPLICAOF host port`. The caller holds
/// `command_gate`.
pub fn replicaof(command: &[Vec<u8>], store: &Store) -> Vec<u8> {
    if command.len() != 3 {
        return protocol::error("wrong number of arguments for 'replicaof' command");
    }
    if store.cluster.is_some() {
        return protocol::error("REPLICAOF not allowed in cluster mode.");
    }
    let upstream =
        if command[1].eq_ignore_ascii_case(b"NO") && command[2].eq_ignore_ascii_case(b"ONE") {
            if !store.role.is_replica() {
                return b"+OK\r\n".to_vec();
            }
            None
        } else {
            let Some(port) =
                protocol::parse_int(&command[2]).and_then(|port| u16::try_from(port).ok())
            else {
                return protocol::error("Invalid master port");
            };
            let Ok(host) = std::str::from_utf8(&command[1]) else {
                return protocol::error("Invalid master host");
            };
            if store.aof_path.is_some() {
                return protocol::error("REPLICAOF is not supported with --appendonly");
            }
            if store.role.state().upstream.as_ref().is_some_and(|current| {
                current.port == port && current.host.eq_ignore_ascii_case(host)
            }) {
                return b"+OK Already connected to specified master\r\n".to_vec();
            }
            Some(Upstream {
                host: host.to_owned(),
                port,
            })
        };
    match set_upstream(store, upstream) {
        Ok(()) => b"+OK\r\n".to_vec(),
        Err(error) => protocol::error(&format!("cannot start replication: {error}")),
    }
}

/// The follower's side of the link. Reads wake up regularly so that a retired
/// follower stops even when its primary sends nothing.
struct Link<'a> {
    stream: TcpStream,
    role: &'a Role,
    generation: u64,
    deadline: Option<Instant>,
}

impl Read for Link<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            if !self.role.is_current(self.generation) {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            if self.deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match self.stream.read(buffer) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                result => return result,
            }
        }
    }
}

fn connect(upstream: &Upstream) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "primary address did not resolve");
    for address in format!("{}:{}", upstream.host, upstream.port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// One connection to the primary: handshake, full sync, then updates.
fn sync(upstream: &Upstream, generation: u64, store: &Store) -> io::Result<()> {
    store.role.set_link(generation, LinkState::Connecting);
    let stream = connect(upstream)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(LINK_POLL))?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    let mut link = Link {
        stream,
        role: &store.role,
        generation,
        deadline: None,
    };
    if let Some(password) = &store.role.password {
        link.stream
            .write_all(&protocol::array(&[b"AUTH".to_vec(), password.clone()]))?;
        link.deadline = Some(Instant::now() + CONNECT_TIMEOUT);
        let mut reply = [0; 5];
        link.read_exact(&mut reply)?;
        if &reply != b"+OK\r\n" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "primary authentication failed",
            ));
        }
        link.deadline = None;
    }
    // Do not ask a retired primary to encode a snapshot nobody will apply.
    if !store.role.is_current(generation) {
        return Ok(());
    }
    // The primary cannot see this server's listening port on the link itself.
    link.stream.write_all(&protocol::array(&[
        b"REPLSYNC".to_vec(),
        store.bound_address.port().to_string().into_bytes(),
    ]))?;
    store.role.set_link(generation, LinkState::Sync);
    let mut synced = false;
    loop {
        let mut length = [0; 8];
        link.read_exact(&mut length)?;
        let size = u64::from_be_bytes(length);
        if size > MAX_FRAME as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "replica snapshot too large",
            ));
        }
        let mut bytes = vec![0; size as usize];
        link.read_exact(&mut bytes)?;
        // Decode outside the gate; only installing the result holds it.
        if !apply(store, generation, decode(&bytes)?, &mut synced)? {
            return Ok(());
        }
    }
}

/// Installs one decoded frame. Returns false, without touching anything, if the
/// role changed since this follower started.
pub(crate) fn apply(
    store: &Store,
    generation: u64,
    update: Update,
    synced: &mut bool,
) -> io::Result<bool> {
    let _gate = store.command_gate.lock().unwrap();
    if !store.role.is_current(generation) {
        return Ok(false);
    }
    match update {
        Update::Full { entries, snapshot } if !*synced => {
            if let Some(path) = &store.snapshot_path {
                persistence::save(path, snapshot)?;
            }
            store.entries.lock().unwrap().replace(entries);
            for item in store.watched_keys.lock().unwrap().values_mut() {
                item.revision = item.revision.wrapping_add(1);
            }
            *synced = true;
            store.role.set_link(generation, LinkState::Connected);
        }
        Update::Delta {
            changed_keys,
            entries,
        } if *synced => {
            store.entries.lock().unwrap().apply_delta(
                &changed_keys,
                entries,
                store.snapshot_path.as_deref(),
            )?;
            for key in &changed_keys {
                crate::invalidate_watch(store, key);
            }
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected ReRu replication frame",
            ));
        }
    }
    store.changed.notify_all();
    Ok(true)
}

/// Keeps the link to one primary up until the role moves on.
fn follow(upstream: &Upstream, generation: u64, store: &Store) {
    while store.role.is_current(generation) {
        let result = sync(upstream, generation, store);
        store.role.set_link(generation, LinkState::Connect);
        if let Err(error) = result {
            if store.role.is_current(generation) {
                eprintln!(
                    "replica link {}:{}: {error}",
                    upstream.host.escape_debug(),
                    upstream.port
                );
            }
        }
        std::thread::sleep(RETRY_DELAY);
    }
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
