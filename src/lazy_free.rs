// SPDX-License-Identifier: AGPL-3.0-only
//! Frees the values that `UNLINK` and `FLUSHDB`/`FLUSHALL ASYNC` remove.
//!
//! The command takes values out of the dataset under the usual locks and parks
//! them here. Once it has released `command_gate`, they go to one background
//! thread through a bounded queue.
use crate::{Dataset, Entry, Value};
use std::io;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Mutex, MutexGuard};

// One batch holds what a single command or transaction removed. When this many
// are waiting, the client that removes more frees its own batch.
const MAX_QUEUED_BATCHES: usize = 64;

pub(crate) enum Detached {
    Entry(Entry),
    Dataset(Dataset),
}

impl Detached {
    /// Whether freeing it costs less than handing it to another thread.
    fn is_cheap(&self) -> bool {
        match self {
            Self::Entry(entry) => matches!(entry.value, Value::String(_)),
            Self::Dataset(entries) => entries.is_empty(),
        }
    }
}

/// Whether a command leaves its values here. Such a command never grows the
/// dataset, so it needs no copy to roll back to.
pub(crate) fn defers(command: &[Vec<u8>]) -> bool {
    command[0].eq_ignore_ascii_case(b"UNLINK") || is_async_flush(command)
}

pub(crate) fn is_async_flush(command: &[Vec<u8>]) -> bool {
    (command[0].eq_ignore_ascii_case(b"FLUSHDB") || command[0].eq_ignore_ascii_case(b"FLUSHALL"))
        && command.len() == 2
        && command[1].eq_ignore_ascii_case(b"ASYNC")
}

pub(crate) struct LazyFree {
    detached: Mutex<Vec<Detached>>,
    worker: Worker<Vec<Detached>>,
}

impl LazyFree {
    pub fn start() -> Self {
        Self::with_hook(|| {})
    }

    /// `before_free` runs on the worker before it frees each batch.
    fn with_hook(before_free: impl FnMut() + Send + 'static) -> Self {
        let worker = Worker::start(MAX_QUEUED_BATCHES, before_free).unwrap_or_else(|error| {
            eprintln!("lazy-free thread unavailable, clients will free memory: {error}");
            Worker { queue: None }
        });
        Self {
            detached: Mutex::new(Vec::new()),
            worker,
        }
    }

    /// Park a removed value. The caller holds command_gate.
    pub fn detach(&self, value: Detached) {
        self.detached.lock().unwrap().push(value);
    }

    /// Take command_gate for a command that may park values. Dropping the guard
    /// collects what this command parked, releases the gate, and only then
    /// hands the values over.
    pub fn lock_gate<'a>(&'a self, gate: &'a Mutex<()>) -> ReclaimGate<'a> {
        ReclaimGate {
            lazy_free: self,
            gate: Some(gate.lock().unwrap()),
        }
    }
}

pub(crate) struct ReclaimGate<'a> {
    lazy_free: &'a LazyFree,
    gate: Option<MutexGuard<'a, ()>>,
}

impl Drop for ReclaimGate<'_> {
    fn drop(&mut self) {
        // A panic while parking a value must not turn into an abort here.
        let batch = match self.lazy_free.detached.lock() {
            Ok(mut detached) => std::mem::take(&mut *detached),
            Err(_) => Vec::new(),
        };
        drop(self.gate.take());
        if !batch.iter().all(Detached::is_cheap) {
            self.lazy_free.worker.free(batch);
        }
    }
}

struct Worker<T> {
    queue: Option<SyncSender<T>>,
}

impl<T: Send + 'static> Worker<T> {
    /// The thread frees what is still queued and exits once the worker drops.
    fn start(capacity: usize, mut before_free: impl FnMut() + Send + 'static) -> io::Result<Self> {
        let (queue, batches) = mpsc::sync_channel(capacity);
        std::thread::Builder::new()
            .name("lazy-free".into())
            .spawn(move || {
                for batch in batches {
                    before_free();
                    drop(batch);
                }
            })?;
        Ok(Self { queue: Some(queue) })
    }

    /// Never waits. The error of a full queue or a dead thread gives the batch
    /// back, and it is freed here, on the calling thread.
    fn free(&self, batch: T) {
        if let Some(queue) = &self.queue {
            drop(queue.try_send(batch));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{eviction, execute_checked, handle_client, protocol, test_store, Deadline, Store};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::Arc;
    use std::thread::ThreadId;
    use std::time::{Duration, Instant};

    const LIMIT: Duration = Duration::from_secs(10);

    /// Reports the thread that frees it.
    struct Probe(Sender<ThreadId>);

    impl Drop for Probe {
        fn drop(&mut self) {
            let _ = self.0.send(std::thread::current().id());
        }
    }

    /// A hook that reports each batch, then holds the worker until told to go on.
    fn hold() -> (impl FnMut() + Send + 'static, Receiver<()>, Sender<()>) {
        let (reached, at_hook) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let hook = move || {
            let _ = reached.send(());
            let _ = released.recv();
        };
        (hook, at_hook, release)
    }

    #[test]
    fn a_full_queue_is_freed_by_the_caller_without_waiting() {
        let (hook, at_hook, release) = hold();
        let worker = Worker::start(1, hook).unwrap();
        let (sender, freed) = mpsc::channel();
        worker.free(Probe(sender.clone()));
        at_hook.recv_timeout(LIMIT).unwrap();
        worker.free(Probe(sender.clone()));
        assert!(freed.try_recv().is_err());

        worker.free(Probe(sender));
        let here = std::thread::current().id();
        assert_eq!(freed.try_recv(), Ok(here));

        drop(release);
        for _ in 0..2 {
            assert_ne!(freed.recv_timeout(LIMIT).unwrap(), here);
        }
    }

    #[test]
    fn a_missing_or_dead_worker_leaves_the_caller_to_free() {
        let here = std::thread::current().id();
        let (queue, batches) = mpsc::sync_channel(1);
        drop(batches);
        for queue in [None, Some(queue)] {
            let (sender, freed) = mpsc::channel();
            Worker { queue }.free(Probe(sender));
            assert_eq!(freed.try_recv(), Ok(here));
        }
    }

    #[test]
    fn queued_batches_are_freed_after_shutdown() {
        let (hook, at_hook, release) = hold();
        let worker = Worker::start(2, hook).unwrap();
        let (sender, freed) = mpsc::channel();
        worker.free(Probe(sender.clone()));
        at_hook.recv_timeout(LIMIT).unwrap();
        worker.free(Probe(sender.clone()));
        worker.free(Probe(sender));
        assert!(freed.try_recv().is_err());

        drop((worker, release));
        let here = std::thread::current().id();
        for _ in 0..3 {
            assert_ne!(freed.recv_timeout(LIMIT).unwrap(), here);
        }
        // The thread owns the hook, so its channel closes when the thread exits.
        for _ in 0..2 {
            at_hook.recv_timeout(LIMIT).unwrap();
        }
        assert_eq!(
            at_hook.recv_timeout(LIMIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    struct Client(TcpStream);

    impl Client {
        fn connect(store: &Store) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client.set_read_timeout(Some(LIMIT)).unwrap();
            let (server, _) = listener.accept().unwrap();
            let store = Arc::clone(store);
            std::thread::spawn(move || handle_client(server, store));
            Self(client)
        }

        /// Send one command per line and check the exact bytes that come back.
        fn expect(&mut self, commands: &str, reply: &str) {
            for command in commands.lines() {
                let words: Vec<_> = command.split(' ').map(|word| word.into()).collect();
                self.0.write_all(&protocol::array(&words)).unwrap();
            }
            let mut bytes = vec![0; reply.len()];
            self.0.read_exact(&mut bytes).unwrap();
            assert_eq!(String::from_utf8_lossy(&bytes), reply, "{commands:?}");
        }
    }

    // Each command removes a set, whose only copy is then held on the worker.
    // Everything else has to work in the meantime.
    #[test]
    fn other_clients_are_served_while_values_are_being_freed() {
        for maxmemory in [0, 1 << 30] {
            for (command, reply) in [
                ("UNLINK big", ":1\r\n"),
                ("FLUSHDB ASYNC", "+OK\r\n"),
                ("FLUSHALL async", "+OK\r\n"),
                (
                    "MULTI\nUNLINK big\nEXISTS big\nEXEC",
                    "+OK\r\n+QUEUED\r\n+QUEUED\r\n*2\r\n:1\r\n:0\r\n",
                ),
            ] {
                let (hook, at_hook, release) = hold();
                let store = test_store(maxmemory, LazyFree::with_hook(hook));
                let mut remover = Client::connect(&store);
                let mut other = Client::connect(&store);
                remover.expect("SADD big a b c", ":3\r\n");

                remover.expect(command, reply);
                at_hook.recv_timeout(LIMIT).unwrap();

                other.expect("EXISTS big", ":0\r\n");
                other.expect("SADD big new", ":1\r\n");
                remover.expect("SMEMBERS big", "*1\r\n$3\r\nnew\r\n");
                // The queue takes the next one without waiting for the first.
                other.expect("UNLINK big", ":1\r\n");
                other.expect("DBSIZE", ":0\r\n");

                drop(release);
                at_hook.recv_timeout(LIMIT).unwrap();
            }
        }
    }

    #[test]
    fn unlink_after_info_does_not_reestimate_the_set() {
        for maxmemory in [0, 1 << 30] {
            let store = test_store(maxmemory, LazyFree::start());
            let members = (0..250_000u32)
                .map(|number| number.to_be_bytes().to_vec())
                .collect();
            {
                let mut entries = store.entries.lock().unwrap();
                entries.get_or_insert_with(b"large".to_vec(), || Entry {
                    value: Value::Set(members),
                    expires_at: None,
                });
                entries.insert(
                    b"keep".to_vec(),
                    Entry {
                        value: Value::String(b"value".to_vec()),
                        expires_at: None,
                    },
                );
            }
            let info = vec![b"INFO".to_vec(), b"memory".to_vec()];
            let unlink = vec![b"UNLINK".to_vec(), b"large".to_vec()];
            let before_info = eviction::entry_estimates();
            let report = execute_checked(&info, &store, false);
            assert_eq!(eviction::entry_estimates(), before_info + 1);
            assert!(String::from_utf8(report)
                .unwrap()
                .contains("used_memory:5000142\r\n"));

            let before_unlink = eviction::entry_estimates();
            {
                let _gate = store.lazy_free.lock_gate(&store.command_gate);
                assert_eq!(execute_checked(&unlink, &store, false), b":1\r\n");
            }
            assert_eq!(eviction::entry_estimates(), before_unlink);
            let report = execute_checked(&info, &store, false);
            assert!(String::from_utf8(report)
                .unwrap()
                .contains("used_memory:73\r\n"));
        }
    }

    #[test]
    fn synchronous_deletes_and_strings_do_not_reach_the_worker() {
        let (hook, at_hook, _release) = hold();
        let store = test_store(0, LazyFree::with_hook(hook));
        let mut client = Client::connect(&store);
        for (command, reply) in [
            ("DEL big", ":1\r\n"),
            ("FLUSHDB", "+OK\r\n"),
            ("FLUSHDB SYNC", "+OK\r\n"),
            ("FLUSHALL", "+OK\r\n"),
            ("FLUSHALL SYNC", "+OK\r\n"),
        ] {
            client.expect("SADD big a b c", ":3\r\n");
            client.expect(command, reply);
            client.expect("EXISTS big", ":0\r\n");
        }
        client.expect("SET text value\nUNLINK text", "+OK\r\n:1\r\n");
        client.expect("PING", "+PONG\r\n");
        assert!(store.lazy_free.detached.lock().unwrap().is_empty());
        assert!(at_hook.try_recv().is_err());
    }

    // The expiry worker is not running here, so the expired set is still stored.
    #[test]
    fn an_expired_value_is_freed_but_not_counted() {
        let (hook, at_hook, _release) = hold();
        let store = test_store(0, LazyFree::with_hook(hook));
        let mut client = Client::connect(&store);
        client.expect("SADD big a b c", ":3\r\n");
        let expired = Deadline {
            at: Instant::now(),
            unix_ms: 0,
        };
        let mut entries = store.entries.lock().unwrap();
        entries.get_mut(b"big").unwrap().expires_at = Some(expired);
        drop(entries);

        client.expect("UNLINK big", ":0\r\n");
        at_hook.recv_timeout(LIMIT).unwrap();
        assert!(store.entries.lock().unwrap().is_empty());
    }
}
