// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::HashMap;
use std::io::{self, Read};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_CLIENTS: usize = 10_000;

/// How `CLIENT UNBLOCK` must release a waiting client.
#[derive(Clone, Copy)]
pub enum UnblockMode {
    Timeout = 1,
    Error = 2,
}

// Winsock shutdown can leave a read pending on another thread. Bound the
// wait there so the connection handler can see the kill flag and clean up.
const READ_POLL: Option<Duration> = if cfg!(windows) {
    Some(Duration::from_millis(200))
} else {
    None
};

#[derive(Default)]
pub struct Registry(Mutex<HashMap<u64, Arc<LiveClient>>>);

struct LiveClient {
    id: u64,
    peer: String,
    local: SocketAddr,
    created: Instant,
    socket: TcpStream,
    killed: AtomicBool,
    blocked: AtomicBool,
    unblock: AtomicU8,
    activity: Mutex<Activity>,
}

struct Activity {
    name: String,
    last_command: &'static str,
    last_activity: Instant,
    queued: Option<usize>,
    replica: bool,
}

pub struct ClientSnapshot {
    pub id: u64,
    pub peer: String,
    pub local: SocketAddr,
    pub name: String,
    pub age: u64,
    pub idle: u64,
    pub last_command: &'static str,
    pub queued: Option<usize>,
    pub replica: bool,
}

pub struct Registration<'a> {
    registry: &'a Registry,
    id: u64,
    client: Arc<LiveClient>,
}

impl Registry {
    pub fn blocked_count(&self) -> usize {
        self.0
            .lock()
            .unwrap()
            .values()
            .filter(|client| client.blocked.load(Ordering::Acquire))
            .count()
    }

    pub fn register(
        &self,
        id: u64,
        peer: SocketAddr,
        local: SocketAddr,
        socket: &TcpStream,
    ) -> io::Result<Registration<'_>> {
        let now = Instant::now();
        let client = Arc::new(LiveClient {
            id,
            peer: peer.to_string(),
            local,
            created: now,
            socket: socket.try_clone()?,
            killed: AtomicBool::new(false),
            blocked: AtomicBool::new(false),
            unblock: AtomicU8::new(0),
            activity: Mutex::new(Activity {
                name: String::new(),
                last_command: "NULL",
                last_activity: now,
                queued: None,
                replica: false,
            }),
        });
        self.0.lock().unwrap().insert(id, Arc::clone(&client));
        Ok(Registration {
            registry: self,
            id,
            client,
        })
    }

    pub fn snapshots(&self, ids: Option<&[u64]>) -> Vec<ClientSnapshot> {
        let mut clients: Vec<_> = {
            let clients = self.0.lock().unwrap();
            match ids {
                Some(ids) => ids
                    .iter()
                    .filter_map(|id| clients.get(id).cloned())
                    .collect(),
                None => clients.values().cloned().collect(),
            }
        };
        if ids.is_none() {
            clients.sort_unstable_by_key(|client| client.id);
        }
        let now = Instant::now();
        clients
            .iter()
            .filter(|client| !client.killed.load(Ordering::Relaxed))
            .map(|client| {
                let activity = client.activity.lock().unwrap();
                ClientSnapshot {
                    id: client.id,
                    peer: client.peer.clone(),
                    local: client.local,
                    name: activity.name.clone(),
                    age: now.saturating_duration_since(client.created).as_secs(),
                    idle: now
                        .saturating_duration_since(activity.last_activity)
                        .as_secs(),
                    last_command: activity.last_command,
                    queued: activity.queued,
                    replica: activity.replica,
                }
            })
            .collect()
    }

    pub fn kill(
        &self,
        caller: u64,
        id: Option<u64>,
        addr: Option<&[u8]>,
        skip_me: bool,
    ) -> Vec<u64> {
        let clients = self.0.lock().unwrap();
        let mut killed = Vec::new();
        for (&target, client) in clients.iter() {
            if (skip_me && target == caller)
                || id.is_some_and(|id| id != target)
                || addr.is_some_and(|addr| addr != client.peer.as_bytes())
                || client.killed.swap(true, Ordering::Relaxed)
            {
                continue;
            }
            killed.push(target);
            // Shutdown wakes reads and writes without waiting for the handler.
            // The caller exits its loop after writing its reply.
            if target != caller {
                let _ = client.socket.shutdown(Shutdown::Both);
            }
        }
        killed
    }

    /// Marks a waiting client for release. Returns false unless the client is
    /// currently blocked, so the caller can report an accurate count.
    pub fn unblock(&self, id: u64, mode: UnblockMode) -> bool {
        let clients = self.0.lock().unwrap();
        let Some(client) = clients.get(&id) else {
            return false;
        };
        if client.killed.load(Ordering::Relaxed) || !client.blocked.load(Ordering::Acquire) {
            return false;
        }
        client.unblock.store(mode as u8, Ordering::Release);
        true
    }
}

impl Registration<'_> {
    pub fn killed(&self) -> bool {
        self.client.killed.load(Ordering::Relaxed)
    }

    pub fn record_command(&self, name: &'static str) {
        let mut activity = self.client.activity.lock().unwrap();
        activity.last_command = name;
        activity.last_activity = Instant::now();
    }

    pub fn set_queued(&self, count: Option<usize>) {
        self.client.activity.lock().unwrap().queued = count;
    }

    pub fn mark_replica(&self) {
        self.client.activity.lock().unwrap().replica = true;
    }

    pub fn name(&self) -> String {
        self.client.activity.lock().unwrap().name.clone()
    }

    pub fn set_name(&self, name: &[u8]) {
        let mut activity = self.client.activity.lock().unwrap();
        activity.name.clear();
        activity.name.push_str(&String::from_utf8_lossy(name));
    }

    pub fn disconnect_probe(&self) -> io::Result<DisconnectProbe<'_>> {
        self.client
            .socket
            .set_read_timeout(Some(Duration::from_millis(1)))?;
        Ok(DisconnectProbe(&self.client))
    }

    pub fn reader(&self) -> io::Result<SocketReader<'_>> {
        self.client.socket.set_read_timeout(READ_POLL)?;
        Ok(SocketReader(&self.client))
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.registry.0.lock().unwrap().remove(&self.id);
    }
}

pub struct SocketReader<'a>(&'a LiveClient);

impl Read for SocketReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while !self.0.killed.load(Ordering::Relaxed) {
            match (&self.0.socket).read(buf) {
                // Retry inside Read so a timeout in the middle of a RESP
                // frame preserves parser progress and the bytes already read.
                Err(error)
                    if READ_POLL.is_some()
                        && matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                {
                    continue
                }
                result => return result,
            }
        }
        Ok(0)
    }
}

/// Marks the connection as blocked for as long as it is held.
pub struct Blocking<'a>(&'a LiveClient);

impl Drop for Blocking<'_> {
    fn drop(&mut self) {
        self.0.blocked.store(false, Ordering::Release);
    }
}

/// A short read timeout lets a blocked command observe FIN/RST without a
/// second thread or consuming bytes from the client's command stream.
pub struct DisconnectProbe<'a>(&'a LiveClient);

impl<'a> DisconnectProbe<'a> {
    pub fn begin_block(&self) -> Blocking<'a> {
        self.0.unblock.store(0, Ordering::Relaxed);
        self.0.blocked.store(true, Ordering::Release);
        Blocking(self.0)
    }

    pub fn killed(&self) -> bool {
        self.0.killed.load(Ordering::Relaxed)
    }

    pub fn unblocked(&self) -> bool {
        self.0.unblock.load(Ordering::Acquire) != 0
    }

    pub fn unblocked_with_error(&self) -> bool {
        self.0.unblock.load(Ordering::Acquire) == UnblockMode::Error as u8
    }

    pub fn disconnected(&self) -> bool {
        if self.killed() {
            return true;
        }
        match self.0.socket.peek(&mut [0; 1]) {
            Ok(0) => true,
            Ok(_) => false,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                false
            }
            Err(_) => true,
        }
    }
}

impl Drop for DisconnectProbe<'_> {
    fn drop(&mut self) {
        // Clones share the timeout. Restore the command reader's setting.
        let _ = self.0.socket.set_read_timeout(READ_POLL);
    }
}

pub struct Limits {
    maximum: AtomicUsize,
    active: AtomicUsize,
    received: AtomicU64,
    rejected: AtomicU64,
}

impl Limits {
    pub fn new(maximum: usize) -> Self {
        Self {
            maximum: AtomicUsize::new(maximum),
            active: AtomicUsize::new(0),
            received: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
        }
    }

    pub fn maximum(&self) -> usize {
        self.maximum.load(Ordering::Relaxed)
    }
    pub fn set_maximum(&self, maximum: usize) {
        self.maximum.store(maximum, Ordering::Relaxed);
    }

    pub fn acquire(self: &Arc<Self>) -> Option<Permit> {
        self.received.fetch_add(1, Ordering::Relaxed);
        let maximum = self.maximum();
        let mut active = self.active.load(Ordering::Relaxed);
        loop {
            if active >= maximum {
                self.rejected.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            match self.active.compare_exchange_weak(
                active,
                active + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Permit(Arc::clone(self))),
                Err(current) => active = current,
            }
        }
    }

    pub fn info(&self, blocked: usize) -> String {
        format!(
            "# Clients\r\nconnected_clients:{}\r\nmaxclients:{}\r\nblocked_clients:{blocked}\r\n\r\n",
            self.active.load(Ordering::Relaxed),
            self.maximum()
        )
    }

    pub fn stats(&self) -> String {
        format!(
            "total_connections_received:{}\r\nrejected_connections:{}\r\n",
            self.received.load(Ordering::Relaxed),
            self.rejected.load(Ordering::Relaxed)
        )
    }

    pub fn reset_stats(&self) {
        self.received.store(0, Ordering::Relaxed);
        self.rejected.store(0, Ordering::Relaxed);
    }
}

// Covers QUIT, malformed input, disconnected clients and failed thread spawns.
pub struct Permit(Arc<Limits>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}
