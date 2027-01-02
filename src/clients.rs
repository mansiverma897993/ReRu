// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::{HashMap, VecDeque};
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

// A blocked client may queue this many bytes. Further input cancels the wait.
const MAX_PENDING_INPUT: usize = 1024 * 1024;

// A client that keeps sending must not hold up its own wait, or the waiters
// queued behind it. The next check continues where this one stopped.
const MAX_DRAIN_TIME: Duration = Duration::from_millis(5);

#[derive(Default)]
pub struct Registry {
    clients: Mutex<HashMap<u64, Arc<LiveClient>>>,
    timeout: AtomicU64,
}

struct LiveClient {
    id: u64,
    peer: String,
    local: SocketAddr,
    created: Instant,
    socket: TcpStream,
    killed: AtomicBool,
    blocked: AtomicBool,
    unblock: AtomicU8,
    // Input that arrived while the client was blocked, not yet parsed.
    pending: Mutex<VecDeque<u8>>,
    activity: Mutex<Activity>,
}

struct Activity {
    name: String,
    last_command: &'static str,
    last_activity: Instant,
    queued: Option<usize>,
    replica: bool,
    subscribed: bool,
    command_active: bool,
}

impl LiveClient {
    fn record_input(&self) {
        self.activity.lock().unwrap().last_activity = Instant::now();
    }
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
        self.clients
            .lock()
            .unwrap()
            .values()
            .filter(|client| client.blocked.load(Ordering::Acquire))
            .count()
    }

    pub fn timeout(&self) -> u64 {
        self.timeout.load(Ordering::Relaxed)
    }

    pub fn set_timeout(&self, timeout: u64) {
        self.timeout.store(timeout, Ordering::Relaxed);
    }

    pub fn close_idle(&self) {
        let timeout = self.timeout();
        if timeout == 0 {
            return;
        }
        let timeout = Duration::from_secs(timeout);
        let clients: Vec<_> = self.clients.lock().unwrap().values().cloned().collect();
        let now = Instant::now();
        for client in clients {
            let activity = client.activity.lock().unwrap();
            if activity.replica
                || activity.subscribed
                || activity.command_active
                || client.blocked.load(Ordering::Acquire)
                || now.saturating_duration_since(activity.last_activity) < timeout
                || client.killed.swap(true, Ordering::Relaxed)
            {
                continue;
            }
            drop(activity);
            let _ = client.socket.shutdown(Shutdown::Both);
        }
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
            pending: Mutex::new(VecDeque::new()),
            activity: Mutex::new(Activity {
                name: String::new(),
                last_command: "NULL",
                last_activity: now,
                queued: None,
                replica: false,
                subscribed: false,
                command_active: false,
            }),
        });
        self.clients.lock().unwrap().insert(id, Arc::clone(&client));
        Ok(Registration {
            registry: self,
            id,
            client,
        })
    }

    pub fn snapshots(&self, ids: Option<&[u64]>) -> Vec<ClientSnapshot> {
        let mut clients: Vec<_> = {
            let clients = self.clients.lock().unwrap();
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
        let clients = self.clients.lock().unwrap();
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

    /// Closes every downstream replica link.
    pub fn kill_replicas(&self) {
        for client in self.clients.lock().unwrap().values() {
            if client.activity.lock().unwrap().replica {
                client.killed.store(true, Ordering::Relaxed);
                let _ = client.socket.shutdown(Shutdown::Both);
            }
        }
    }

    /// Marks a waiting client for release. Returns false unless the client is
    /// currently blocked, so the caller can report an accurate count.
    pub fn unblock(&self, id: u64, mode: UnblockMode) -> bool {
        let clients = self.clients.lock().unwrap();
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

    pub fn record_command(&self, name: &'static str) -> CommandActivity<'_> {
        let mut activity = self.client.activity.lock().unwrap();
        activity.last_command = name;
        activity.last_activity = Instant::now();
        activity.command_active = true;
        CommandActivity(&self.client)
    }

    pub fn set_queued(&self, count: Option<usize>) {
        self.client.activity.lock().unwrap().queued = count;
    }

    pub fn mark_replica(&self) {
        self.client.activity.lock().unwrap().replica = true;
    }

    pub fn set_subscribed(&self, subscribed: bool) {
        self.client.activity.lock().unwrap().subscribed = subscribed;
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
        self.registry.clients.lock().unwrap().remove(&self.id);
    }
}

pub struct CommandActivity<'a>(&'a LiveClient);

impl Drop for CommandActivity<'_> {
    fn drop(&mut self) {
        let mut activity = self.0.activity.lock().unwrap();
        activity.last_activity = Instant::now();
        activity.command_active = false;
    }
}

pub struct SocketReader<'a>(&'a LiveClient);

impl Read for SocketReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while !self.0.killed.load(Ordering::Relaxed) {
            {
                let mut pending = self.0.pending.lock().unwrap();
                if !pending.is_empty() {
                    let count = pending.read(buf)?;
                    if pending.is_empty() {
                        *pending = VecDeque::new();
                    }
                    if count > 0 {
                        self.0.record_input();
                    }
                    return Ok(count);
                }
            }
            match (&self.0.socket).read(buf) {
                Ok(count) if count > 0 => {
                    self.0.record_input();
                    return Ok(count);
                }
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
/// second thread. Bytes read while looking for it are kept for `SocketReader`.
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
        if self.0.blocked.load(Ordering::Relaxed) {
            return self.closed_behind_input();
        }
        is_closed(self.0.socket.peek(&mut [0; 1]))
    }

    /// Unread commands hide a close from `peek`, so move them out of the way.
    /// This can wait for the socket: call it without the gate or dataset lock.
    fn closed_behind_input(&self) -> bool {
        let mut pending = self.0.pending.lock().unwrap();
        let mut chunk = [0; 4096];
        let started = Instant::now();
        let closed = loop {
            // At the limit, still read one byte to distinguish an idle socket
            // from overflow or EOF. Never append that extra byte.
            let remaining = MAX_PENDING_INPUT - pending.len();
            let size = remaining.clamp(1, chunk.len());
            match (&self.0.socket).read(&mut chunk[..size]) {
                Ok(count) if count > remaining => break true,
                Ok(count) if count > 0 => {
                    pending.extend(&chunk[..count]);
                    if pending.len() < MAX_PENDING_INPUT && started.elapsed() >= MAX_DRAIN_TIME {
                        break false;
                    }
                }
                result => break is_closed(result),
            }
        };
        if closed {
            // End the connection without running the commands it left behind.
            self.0.killed.store(true, Ordering::Relaxed);
        }
        closed
    }
}

fn is_closed(read: io::Result<usize>) -> bool {
    match read {
        Ok(count) => count == 0,
        Err(error) => !matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        ),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    #[test]
    fn a_full_pending_buffer_keeps_an_idle_client_until_the_next_byte() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap();
        let mut sender = TcpStream::connect(local).unwrap();
        let (socket, peer) = listener.accept().unwrap();
        let registry = Registry::default();
        let registration = registry.register(1, peer, local, &socket).unwrap();
        let probe = registration.disconnect_probe().unwrap();
        let _blocked = probe.begin_block();
        let pending = &registration.client.pending;
        pending.lock().unwrap().resize(MAX_PENDING_INPUT, b'x');

        assert!(!probe.disconnected());
        assert!(!probe.killed());
        assert_eq!(pending.lock().unwrap().len(), MAX_PENDING_INPUT);

        sender.write_all(b"!").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !probe.disconnected() {
            assert!(
                Instant::now() < deadline,
                "overflow did not cancel the wait"
            );
        }
        assert!(probe.killed());
        assert_eq!(pending.lock().unwrap().len(), MAX_PENDING_INPUT);
    }
}
