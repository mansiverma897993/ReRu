#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{ok, Client, Reply};
use common::Server;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);
const REPLSYNC: &[u8] = b"*1\r\n$8\r\nREPLSYNC\r\n";

fn bulk(value: &str) -> Reply {
    Reply::Bulk(Some(value.as_bytes().to_vec()))
}

fn wait_for(client: &mut Client, command: &[&[u8]], expected: Reply) {
    let deadline = Instant::now() + WAIT;
    loop {
        let reply = client.call(command);
        if reply == expected {
            return;
        }
        assert!(Instant::now() < deadline, "still {reply:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// One replication frame as ReRu sends it: an 8-byte length, then the body.
fn read_frame(stream: &mut TcpStream) -> Vec<u8> {
    let mut frame = vec![0; 8];
    stream.read_exact(&mut frame).unwrap();
    let size = u64::from_be_bytes(frame[..8].try_into().unwrap()) as usize;
    frame.resize(8 + size, 0);
    stream.read_exact(&mut frame[8..]).unwrap();
    frame
}

/// Real frames captured from a ReRu primary: a full sync holding `key=first`,
/// then the update that changes it to `second`.
fn frames(key: &str, first: &str, second: &str) -> (Vec<u8>, Vec<u8>) {
    let primary = Server::start();
    let mut writer = Client::new(&primary);
    let set = |client: &mut Client, value: &str| {
        assert_eq!(
            client.call(&[b"SET", key.as_bytes(), value.as_bytes()]),
            ok()
        );
    };
    set(&mut writer, first);
    let mut tap = primary.connect().unwrap();
    tap.write_all(REPLSYNC).unwrap();
    let full = read_frame(&mut tap);
    set(&mut writer, second);
    (full, read_frame(&mut tap))
}

/// A primary that the test drives by hand.
struct FakePrimary(TcpListener);

impl FakePrimary {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self(listener)
    }

    fn port(&self) -> String {
        self.0.local_addr().unwrap().port().to_string()
    }

    /// Accepts the follower's next connection and reads its handshake.
    fn accept(&self) -> TcpStream {
        let deadline = Instant::now() + WAIT;
        let mut stream = loop {
            match self.0.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "follower did not connect");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        // `REPLSYNC <port>`: five lines, of which the last is the port.
        let mut handshake = Vec::new();
        while handshake.iter().filter(|byte| **byte == b'\n').count() < 5 {
            let mut byte = [0; 1];
            stream.read_exact(&mut byte).unwrap();
            handshake.push(byte[0]);
        }
        assert!(handshake.starts_with(b"*2\r\n$8\r\nREPLSYNC\r\n"));
        stream
    }

    /// The follower retries every 200 ms; watch for several of those.
    fn assert_no_reconnect(&self) {
        let until = Instant::now() + Duration::from_millis(800);
        while Instant::now() < until {
            match self.0.accept() {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => panic!("abandoned primary was contacted again: {result:?}"),
            }
        }
    }
}

fn assert_link_closed(stream: &mut TcpStream) {
    match stream.read(&mut [0; 1]) {
        Ok(0) => {}
        Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
        result => panic!("follower kept the old link: {result:?}"),
    }
}

#[test]
fn promotion_discards_a_half_received_update() {
    let (full, update) = frames("key", "old", "stale");
    let primary = FakePrimary::new();
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &primary.port()]);
    let mut link = primary.accept();
    link.write_all(&full).unwrap();
    let mut client = Client::new(&replica);
    wait_for(&mut client, &[b"GET", b"key"], bulk("old"));

    // The length and half of the body arrive; the rest is withheld.
    let half = 8 + (update.len() - 8) / 2;
    link.write_all(&update[..half]).unwrap();

    assert_eq!(client.call(&[b"REPLICAOF", b"NO", b"ONE"]), ok());
    assert_eq!(client.call(&[b"SET", b"key", b"local"]), ok());

    // The follower may already have closed the socket.
    let _ = link.write_all(&update[half..]);
    assert_link_closed(&mut link);
    primary.assert_no_reconnect();
    assert_eq!(client.call(&[b"GET", b"key"]), bulk("local"));
}

const READONLY: &str = "READONLY You can't write against a read only replica.";

fn error(message: &str) -> Reply {
    Reply::Error(message.as_bytes().to_vec())
}

fn follow(client: &mut Client, port: &str) -> Reply {
    client.call(&[b"REPLICAOF", b"127.0.0.1", port.as_bytes()])
}

fn promote(client: &mut Client) {
    assert_eq!(client.call(&[b"REPLICAOF", b"NO", b"ONE"]), ok());
}

fn info(client: &mut Client, section: &[u8], name: &str) -> u64 {
    let Reply::Bulk(Some(bytes)) = client.call(&[b"INFO", section]) else {
        panic!("expected INFO bulk reply")
    };
    String::from_utf8(bytes)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}:")))
        .unwrap()
        .parse()
        .unwrap()
}

/// The CLIENT LIST rows for the replicas attached to a server.
fn replica_rows(client: &mut Client) -> Vec<String> {
    let Reply::Bulk(Some(bytes)) = client.call(&[b"CLIENT", b"LIST", b"TYPE", b"replica"]) else {
        panic!("expected CLIENT LIST bulk reply")
    };
    let rows = String::from_utf8(bytes).unwrap();
    rows.lines()
        .map(|row| row.split_whitespace().next().unwrap().to_owned())
        .collect()
}

fn wait_until(mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "condition did not become true");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn promotion_keeps_data_and_ttls_and_repeats_are_no_ops() {
    let primary = Server::start();
    let mut writer = Client::new(&primary);
    assert_eq!(
        writer.call(&[b"SET", b"key", b"value", b"EX", b"100"]),
        ok()
    );
    let port = primary.port.to_string();
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &port]);
    let mut client = Client::new(&replica);
    wait_for(&mut client, &[b"GET", b"key"], bulk("value"));
    assert_eq!(client.call(&[b"SET", b"key", b"x"]), error(READONLY));

    assert_eq!(client.call(&[b"replicaof", b"no", b"One"]), ok());
    promote(&mut client);
    assert_eq!(client.call(&[b"GET", b"key"]), bulk("value"));
    assert!(matches!(
        client.call(&[b"TTL", b"key"]),
        Reply::Integer(1..=100)
    ));
    assert_eq!(client.call(&[b"SET", b"local", b"1"]), ok());
    // The old primary has no say any more.
    assert_eq!(writer.call(&[b"SET", b"key", b"later"]), ok());
    wait_until(|| replica_rows(&mut writer).is_empty());
    assert_eq!(client.call(&[b"GET", b"key"]), bulk("value"));
}

#[test]
fn following_replaces_data_only_after_a_complete_full_sync() {
    let (full, update) = frames("shared", "first", "second");
    let fake = FakePrimary::new();
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"SET", b"local-only", b"kept"]), ok());

    assert_eq!(follow(&mut client, &fake.port()), ok());
    // Read-only at once, with the old data still readable.
    assert_eq!(client.call(&[b"SET", b"local-only", b"x"]), error(READONLY));
    assert_eq!(client.call(&[b"GET", b"local-only"]), bulk("kept"));
    let hello = client.call(&[b"HELLO"]);
    assert!(
        matches!(&hello, Reply::Array(Some(fields)) if fields.contains(&bulk("replica"))),
        "{hello:?}"
    );

    // A truncated sync, then a corrupt one, leave the dataset alone.
    let mut link = fake.accept();
    link.write_all(&full[..full.len() - 1]).unwrap();
    drop(link);
    let mut link = fake.accept();
    let mut corrupt = full.clone();
    corrupt[8] ^= 0xff;
    link.write_all(&corrupt).unwrap();
    assert_link_closed(&mut link);
    assert_eq!(client.call(&[b"GET", b"local-only"]), bulk("kept"));
    assert_eq!(client.call(&[b"GET", b"shared"]), Reply::Bulk(None));

    let mut link = fake.accept();
    link.write_all(&full).unwrap();
    wait_for(&mut client, &[b"GET", b"shared"], bulk("first"));
    assert_eq!(client.call(&[b"GET", b"local-only"]), Reply::Bulk(None));

    // The same target, in any spelling of the command, keeps the link.
    let already = Reply::Simple(b"OK Already connected to specified master".to_vec());
    assert_eq!(follow(&mut client, &fake.port()), already);
    assert_eq!(
        client.call(&[b"replicaof", b"127.0.0.1", fake.port().as_bytes()]),
        already
    );
    link.write_all(&update).unwrap();
    wait_for(&mut client, &[b"GET", b"shared"], bulk("second"));
    fake.assert_no_reconnect();
}

#[test]
fn a_b_a_retargeting_ignores_the_first_link_to_a() {
    let (old_full, old_update) = frames("key", "old", "stale");
    let (new_full, new_update) = frames("key", "new", "newer");
    let a = FakePrimary::new();
    let b = FakePrimary::new();
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(follow(&mut client, &a.port()), ok());
    let mut first = a.accept();
    first.write_all(&old_full).unwrap();
    wait_for(&mut client, &[b"GET", b"key"], bulk("old"));
    let half = old_update.len() / 2;
    first.write_all(&old_update[..half]).unwrap();

    assert_eq!(follow(&mut client, &b.port()), ok());
    assert_link_closed(&mut first);
    let mut to_b = b.accept();
    // B's full sync is only half sent when the server goes back to A.
    to_b.write_all(&old_full[..old_full.len() / 2]).unwrap();
    assert_eq!(follow(&mut client, &a.port()), ok());
    assert_link_closed(&mut to_b);

    let mut second = a.accept();
    let _ = first.write_all(&old_update[half..]);
    let _ = to_b.write_all(&old_full[old_full.len() / 2..]);
    assert_eq!(client.call(&[b"GET", b"key"]), bulk("old"));
    second.write_all(&new_full).unwrap();
    wait_for(&mut client, &[b"GET", b"key"], bulk("new"));
    second.write_all(&new_update).unwrap();
    wait_for(&mut client, &[b"GET", b"key"], bulk("newer"));
    b.assert_no_reconnect();
}

#[test]
fn malformed_requests_leave_the_role_alone() {
    let server = Server::start();
    let mut client = Client::new(&server);
    let arity = error("ERR wrong number of arguments for 'replicaof' command");
    assert_eq!(client.call(&[b"REPLICAOF"]), arity);
    assert_eq!(client.call(&[b"REPLICAOF", b"NO"]), arity);
    assert_eq!(client.call(&[b"REPLICAOF", b"a", b"1", b"b"]), arity);
    for port in [
        b"".as_slice(),
        b"abc",
        b"-1",
        b"65536",
        b"+1",
        b"01",
        b" 1",
        b"1\0",
    ] {
        assert_eq!(
            client.call(&[b"REPLICAOF", b"127.0.0.1", port]),
            error("ERR Invalid master port"),
            "{port:?}"
        );
    }
    assert_eq!(
        client.call(&[b"REPLICAOF", b"NO", b"TWO"]),
        error("ERR Invalid master port")
    );
    assert_eq!(
        client.call(&[b"REPLICAOF", b"\xff", b"1"]),
        error("ERR Invalid master host")
    );
    assert_eq!(client.call(&[b"SET", b"key", b"value"]), ok());

    // A target that cannot be reached is still accepted, without waiting.
    assert_eq!(client.call(&[b"REPLICAOF", b"host.invalid", b"0"]), ok());
    assert_eq!(client.call(&[b"SET", b"key", b"x"]), error(READONLY));
    promote(&mut client);
    assert_eq!(client.call(&[b"GET", b"key"]), bulk("value"));
}

#[test]
fn append_only_and_cluster_servers_refuse_to_follow() {
    let path = common::temp_path("reru-replicaof", ".aof");
    let file = path.to_str().unwrap();
    {
        let server = Server::start_with(&["--appendonly", file]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"key", b"value"]), ok());
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            client.call(&[b"REPLICAOF", b"127.0.0.1", b"1"]),
            error("ERR REPLICAOF is not supported with --appendonly")
        );
        promote(&mut client);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(client.call(&[b"SET", b"key", b"next"]), ok());
    }
    std::fs::remove_file(&path).unwrap();

    // A cluster node must listen on the address the topology gives it, so it
    // cannot use port 0. Take one below the range handed out for that, and
    // check it by connecting, as tests/cluster.rs does. Stagger the start by
    // process ID so parallel copies of this test usually try different ports.
    let start = (std::process::id() % 100) as u16 * 10;
    let port = (0..1_000)
        .map(|offset| 30_000 + (start + offset) % 1_000)
        .find(|port| TcpStream::connect(("127.0.0.1", *port)).is_err())
        .expect("no free port for a cluster node");
    let own = format!("{}@127.0.0.1:{port}@0-8191", "a".repeat(40));
    let peer = format!("{}@127.0.0.1:1@8192-16383", "b".repeat(40));
    let server = Server::start_with(&[
        "--port",
        &port.to_string(),
        "--cluster-node",
        &own,
        "--cluster-node",
        &peer,
    ]);
    let mut client = Client::new(&server);
    let refused = error("ERR REPLICAOF not allowed in cluster mode.");
    assert_eq!(client.call(&[b"REPLICAOF", b"127.0.0.1", b"1"]), refused);
    assert_eq!(client.call(&[b"REPLICAOF", b"NO", b"ONE"]), refused);
}

#[test]
fn demotion_releases_blocked_writers_but_not_blocked_readers() {
    let primary = Server::start();
    let mut writer = Client::new(&primary);
    let server = Server::start();
    let mut client = Client::new(&server);
    let group: &[&[u8]] = &[b"XGROUP", b"CREATE", b"grouped", b"g", b"$", b"MKSTREAM"];
    assert_eq!(client.call(group), ok());
    let writers: [&[&[u8]]; 7] = [
        &[b"BLPOP", b"list", b"0"],
        &[b"BRPOP", b"list", b"0"],
        &[b"BLMOVE", b"list", b"other", b"LEFT", b"RIGHT", b"0"],
        &[b"BLMPOP", b"0", b"1", b"list", b"LEFT"],
        &[b"BZPOPMIN", b"zset", b"0"],
        &[b"BZMPOP", b"0", b"1", b"zset", b"MIN"],
        &[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"c",
            b"BLOCK",
            b"0",
            b"STREAMS",
            b"grouped",
            b">",
        ],
    ];
    let mut blocked: Vec<_> = writers
        .iter()
        .map(|command| {
            let mut client = Client::new(&server);
            client.send(command);
            client
        })
        .collect();
    let mut reader = Client::new(&server);
    reader.send(&[b"XREAD", b"BLOCK", b"0", b"STREAMS", b"stream", b"$"]);
    wait_until(|| info(&mut client, b"clients", "blocked_clients") == 8);

    assert_eq!(follow(&mut client, &primary.port.to_string()), ok());
    for waiter in &mut blocked {
        assert_eq!(waiter.read(), error(READONLY));
    }
    wait_until(|| info(&mut client, b"clients", "blocked_clients") == 1);

    // The reader is still waiting and sees what the new primary writes.
    wait_until(|| replica_rows(&mut writer).len() == 1);
    assert_eq!(
        writer.call(&[b"XADD", b"stream", b"1-1", b"f", b"v"]),
        bulk("1-1")
    );
    let entry = client::array(vec![bulk("1-1"), client::array(vec![bulk("f"), bulk("v")])]);
    let found = client::array(vec![bulk("stream"), client::array(vec![entry])]);
    assert_eq!(reader.read(), client::array(vec![found]));

    // Nothing is left queued ahead of new writers.
    promote(&mut client);
    let mut fresh = Client::new(&server);
    fresh.send(&[b"BLPOP", b"list", b"0"]);
    wait_until(|| info(&mut client, b"clients", "blocked_clients") == 1);
    assert_eq!(
        client.call(&[b"RPUSH", b"list", b"item"]),
        client::integer(1)
    );
    assert_eq!(
        fresh.read(),
        client::array(vec![bulk("list"), bulk("item")])
    );
}

#[test]
fn transactions_and_watches_follow_the_current_role() {
    let server = Server::start();
    let mut client = Client::new(&server);
    let mut other = Client::new(&server);
    let queued = client::queued();
    let one = |value: Reply| client::array(vec![value]);
    let aborted =
        error("EXECABORT Transaction discarded because of: READONLY You can't write against a read only replica.");
    // Port 1 never completes a sync, so no data is replaced.
    let demote = |client: &mut Client| assert_eq!(follow(client, "1"), ok());

    // A write queued before the demotion cannot run.
    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(client.call(&[b"SET", b"key", b"1"]), queued);
    demote(&mut other);
    assert_eq!(client.call(&[b"EXEC"]), aborted);
    assert_eq!(client.call(&[b"GET", b"key"]), Reply::Bulk(None));
    promote(&mut client);

    // A role change that replaces nothing leaves WATCH alone.
    assert_eq!(client.call(&[b"WATCH", b"key"]), ok());
    demote(&mut other);
    promote(&mut other);
    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(client.call(&[b"SET", b"key", b"2"]), queued);
    assert_eq!(client.call(&[b"EXEC"]), one(ok()));

    // REPLICAOF inside EXEC: the writes before it apply, the ones after do not.
    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(client.call(&[b"SET", b"key", b"3"]), queued);
    assert_eq!(client.call(&[b"REPLICAOF", b"127.0.0.1", b"1"]), queued);
    assert_eq!(client.call(&[b"SET", b"key", b"4"]), queued);
    assert_eq!(
        client.call(&[b"EXEC"]),
        client::array(vec![ok(), ok(), error(READONLY)])
    );
    assert_eq!(client.call(&[b"GET", b"key"]), bulk("3"));
}

#[test]
fn a_full_sync_invalidates_watches_even_for_removed_keys() {
    let (full, _) = frames("incoming", "a", "b");
    let fake = FakePrimary::new();
    let server = Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"SET", b"disappears", b"x"]), ok());
    let mut watcher = Client::new(&server);
    assert_eq!(watcher.call(&[b"WATCH", b"disappears"]), ok());

    assert_eq!(follow(&mut client, &fake.port()), ok());
    let mut link = fake.accept();
    link.write_all(&full).unwrap();
    wait_for(&mut client, &[b"GET", b"incoming"], bulk("a"));
    assert_eq!(watcher.call(&[b"MULTI"]), ok());
    assert_eq!(watcher.call(&[b"PING"]), client::queued());
    assert_eq!(watcher.call(&[b"EXEC"]), Reply::Array(None));
}

#[test]
fn demotion_drops_downstream_replicas_until_promotion() {
    let upstream = Server::start();
    let mut upstream_client = Client::new(&upstream);
    assert_eq!(upstream_client.call(&[b"SET", b"from", b"upstream"]), ok());
    let middle = Server::start();
    let mut client = Client::new(&middle);
    assert_eq!(client.call(&[b"SET", b"from", b"middle"]), ok());
    let port = middle.port.to_string();
    let downstream = Server::start_with(&["--replicaof", "127.0.0.1", &port]);
    let mut leaf = Client::new(&downstream);
    wait_for(&mut leaf, &[b"GET", b"from"], bulk("middle"));
    let attached = replica_rows(&mut client);
    assert_eq!(attached.len(), 1);

    // Neither a no-op nor a rejected request touches the link.
    promote(&mut client);
    client.call(&[b"REPLICAOF", b"127.0.0.1", b"nope"]);
    assert_eq!(replica_rows(&mut client), attached);

    // An idle link is closed by the demotion itself.
    let mut tap = middle.connect().unwrap();
    tap.write_all(REPLSYNC).unwrap();
    read_frame(&mut tap);
    assert_eq!(follow(&mut client, &upstream.port.to_string()), ok());
    assert_link_closed(&mut tap);
    wait_for(&mut client, &[b"GET", b"from"], bulk("upstream"));
    wait_until(|| replica_rows(&mut client).is_empty());

    // No chaining: the server refuses to serve a sync while it follows.
    assert_eq!(
        client.call(&[b"REPLSYNC"]),
        error("ERR unknown command 'REPLSYNC'")
    );
    assert_eq!(leaf.call(&[b"GET", b"from"]), bulk("middle"));

    // The downstream replica retries, and syncs afresh after promotion.
    promote(&mut client);
    wait_for(&mut leaf, &[b"GET", b"from"], bulk("upstream"));
    assert_eq!(client.call(&[b"SET", b"from", b"promoted"]), ok());
    wait_for(&mut leaf, &[b"GET", b"from"], bulk("promoted"));
}

#[test]
fn promotion_starts_active_expiry_and_demotion_stops_it() {
    let primary = Server::start();
    let mut writer = Client::new(&primary);
    assert_eq!(
        writer.call(&[b"SET", b"synced", b"v", b"PX", b"3000"]),
        ok()
    );
    let port = primary.port.to_string();
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &port]);
    let mut client = Client::new(&replica);
    wait_for(&mut client, &[b"GET", b"synced"], bulk("v"));
    // Detach from the primary first, so the deletion can only be local.
    promote(&mut client);
    assert_eq!(info(&mut client, b"memory", "reru_expiry_index_keys"), 1);
    // INFO does not touch keys, so only the worker can reclaim this one.
    wait_until(|| info(&mut client, b"stats", "reru_active_expired_keys") == 1);
    assert_eq!(info(&mut client, b"memory", "reru_retained_keys"), 0);

    // One EXEC, so the worker cannot run between the write and the demotion.
    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(
        client.call(&[b"SET", b"local", b"v", b"PX", b"200"]),
        client::queued()
    );
    assert_eq!(
        client.call(&[b"REPLICAOF", b"127.0.0.1", b"1"]),
        client::queued()
    );
    assert_eq!(client.call(&[b"EXEC"]), client::array(vec![ok(), ok()]));
    assert_eq!(info(&mut client, b"memory", "reru_expiry_index_keys"), 0);
    // Past the deadline and several worker cycles, the replica still holds it.
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(info(&mut client, b"memory", "reru_retained_keys"), 1);
    promote(&mut client);
    wait_until(|| info(&mut client, b"stats", "reru_active_expired_keys") == 2);
}

#[test]
fn an_authenticated_replica_keeps_its_password_for_later_targets() {
    let primary = Server::start_with(&["--requirepass", "secret"]);
    let mut writer = Client::new(&primary);
    assert_eq!(writer.call(&[b"AUTH", b"secret"]), ok());
    assert_eq!(writer.call(&[b"SET", b"key", b"one"]), ok());
    let port = primary.port.to_string();
    let replica =
        Server::start_with(&["--replicaof", "127.0.0.1", &port, "--masterauth", "secret"]);
    let mut client = Client::new(&replica);
    wait_for(&mut client, &[b"GET", b"key"], bulk("one"));
    promote(&mut client);
    assert_eq!(writer.call(&[b"SET", b"key", b"two"]), ok());
    assert_eq!(follow(&mut client, &port), ok());
    wait_for(&mut client, &[b"GET", b"key"], bulk("two"));
}

#[test]
fn rapid_role_changes_leave_exactly_one_follower() {
    let primary = Server::start();
    let mut observer = Client::new(&primary);
    let other = Server::start();
    let server = Server::start();
    let mut client = Client::new(&server);
    let port = server.port;
    let writer = std::thread::spawn(move || {
        let mut writer = Client::on_port(port);
        for _ in 0..300 {
            let reply = writer.call(&[b"SET", b"busy", b"1"]);
            assert!(reply == ok() || reply == error(READONLY), "{reply:?}");
        }
    });
    for round in 0..40 {
        let target = if round % 2 == 0 { &primary } else { &other };
        assert_eq!(follow(&mut client, &target.port.to_string()), ok());
        if round % 3 == 0 {
            promote(&mut client);
        }
    }
    writer.join().unwrap();
    assert_eq!(follow(&mut client, &primary.port.to_string()), ok());
    assert_eq!(observer.call(&[b"SET", b"final", b"yes"]), ok());
    wait_for(&mut client, &[b"GET", b"final"], bulk("yes"));
    wait_until(|| replica_rows(&mut observer).len() == 1);
    let mut others = Client::new(&other);
    wait_until(|| replica_rows(&mut others).is_empty());
    promote(&mut client);
    wait_until(|| replica_rows(&mut observer).is_empty());
}
