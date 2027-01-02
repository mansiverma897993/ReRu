#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, Client, Reply};
use common::Server;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn wait_clients(c: &mut Client, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let Reply::Bulk(Some(info)) = c.call(&[b"INFO", b"clients"]) else {
            panic!("expected INFO")
        };
        if String::from_utf8(info)
            .unwrap()
            .lines()
            .any(|s| s == format!("connected_clients:{count}"))
        {
            return;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn connection_limit_rejects_and_releases_slots_on_quit_disconnect_and_bad_resp() {
    let server = Server::start_with(&["--maxclients", "2"]);
    let mut control = Client::new(&server);
    wait_clients(&mut control, 1);
    let mut second = Client::new(&server);
    assert_eq!(second.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    let mut rejected = Client::new(&server);
    assert_eq!(
        rejected.read(),
        Reply::Error(b"ERR max number of clients reached".to_vec())
    );
    assert_eq!(second.call(&[b"QUIT"]), ok());
    wait_clients(&mut control, 1);
    let mut replacement = Client::new(&server);
    assert_eq!(
        replacement.call(&[b"PING"]),
        Reply::Simple(b"PONG".to_vec())
    );
    drop(replacement);
    wait_clients(&mut control, 1);
    let mut malformed = server.connect().unwrap();
    malformed.write_all(b"*not-a-number\r\n").unwrap();
    let mut buf = [0; 128];
    let _ = malformed.read(&mut buf);
    drop(malformed);
    wait_clients(&mut control, 1);
    let mut final_client = Client::new(&server);
    assert_eq!(
        final_client.call(&[b"PING"]),
        Reply::Simple(b"PONG".to_vec())
    );
    let Reply::Bulk(Some(info)) = control.call(&[b"INFO", b"stats"]) else {
        panic!("expected INFO")
    };
    assert!(String::from_utf8(info)
        .unwrap()
        .contains("rejected_connections:1\r\n"));
}

#[test]
fn runtime_limit_changes_are_atomic_and_do_not_disconnect_existing_clients() {
    let server = Server::start();
    let mut control = Client::new(&server);
    let mut second = Client::new(&server);
    assert_eq!(second.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    assert_eq!(
        control.call(&[b"CONFIG", b"SET", b"maxclients", b"1"]),
        ok()
    );
    assert_eq!(second.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    let mut rejected = Client::new(&server);
    assert!(matches!(rejected.read(), Reply::Error(_)));
    assert!(matches!(
        control.call(&[
            b"CONFIG",
            b"SET",
            b"maxclients",
            b"3",
            b"maxmemory-policy",
            b"invalid"
        ]),
        Reply::Error(_)
    ));
    assert_eq!(
        control.call(&[b"CONFIG", b"GET", b"maxclients"]),
        array(vec![
            Reply::Bulk(Some(b"maxclients".to_vec())),
            Reply::Bulk(Some(b"1".to_vec()))
        ])
    );
    assert!(matches!(
        control.call(&[b"CONFIG", b"SET", b"maxclients", b"0"]),
        Reply::Error(_)
    ));
    assert_eq!(
        control.call(&[b"CONFIG", b"SET", b"maxclients", b"3"]),
        ok()
    );
    let mut third = Client::new(&server);
    assert_eq!(third.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
}

#[test]
fn runtime_timeout_defaults_validates_and_releases_idle_client_slots() {
    let server = Server::start_with(&["--maxclients", "2"]);
    let mut control = Client::new(&server);
    assert_eq!(
        control.call(&[b"CONFIG", b"GET", b"timeout"]),
        array(vec![
            Reply::Bulk(Some(b"timeout".to_vec())),
            Reply::Bulk(Some(b"0".to_vec()))
        ])
    );
    let parse_error =
        b"ERR CONFIG SET failed (possibly related to argument 'timeout') - argument couldn't be parsed into an integer";
    let range_error =
        b"ERR CONFIG SET failed (possibly related to argument 'timeout') - argument must be between 0 and 2147483647 inclusive";
    for (value, expected) in [
        (b"-1".as_slice(), range_error.as_slice()),
        (b"invalid".as_slice(), parse_error.as_slice()),
        (b"18446744073709551616".as_slice(), parse_error.as_slice()),
        (b"2147483648".as_slice(), range_error.as_slice()),
        (b"\xff".as_slice(), parse_error.as_slice()),
    ] {
        assert_eq!(
            control.call(&[b"CONFIG", b"SET", b"timeout", value]),
            Reply::Error(expected.to_vec())
        );
    }
    assert_eq!(
        control.call(&[b"CONFIG", b"GET", b"timeout"]),
        array(vec![
            Reply::Bulk(Some(b"timeout".to_vec())),
            Reply::Bulk(Some(b"0".to_vec()))
        ])
    );

    let mut idle = Client::new(&server);
    assert_eq!(idle.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    assert_eq!(control.call(&[b"CONFIG", b"SET", b"timeout", b"1"]), ok());
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(350));
        assert_eq!(control.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    }
    idle.assert_closed();
    wait_clients(&mut control, 1);
    let mut replacement = Client::new(&server);
    assert_eq!(
        replacement.call(&[b"PING"]),
        Reply::Simple(b"PONG".to_vec())
    );
}

#[test]
fn timeout_keeps_active_clients_and_subscribers() {
    let server = Server::start();
    let mut control = Client::new(&server);
    assert_eq!(control.call(&[b"CONFIG", b"SET", b"timeout", b"1"]), ok());
    let mut active = Client::new(&server);
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(350));
        assert_eq!(active.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    }

    let mut subscriber = Client::new(&server);
    assert_eq!(
        subscriber.call(&[b"SUBSCRIBE", b"room"]),
        array(vec![
            Reply::Bulk(Some(b"subscribe".to_vec())),
            Reply::Bulk(Some(b"room".to_vec())),
            integer(1)
        ])
    );
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(
        subscriber.call(&[b"PING"]),
        array(vec![
            Reply::Bulk(Some(b"pong".to_vec())),
            Reply::Bulk(Some(Vec::new()))
        ])
    );
}

#[test]
fn timeout_does_not_close_blocked_clients() {
    let server = Server::start();
    let mut control = Client::new(&server);
    assert_eq!(control.call(&[b"CONFIG", b"SET", b"timeout", b"1"]), ok());
    let mut blocked = Client::new(&server);
    blocked.send(&[b"BLPOP", b"queue", b"0"]);
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(350));
        assert_eq!(control.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    }
    assert_eq!(control.call(&[b"RPUSH", b"queue", b"value"]), integer(1));
    assert_eq!(
        blocked.read(),
        array(vec![
            Reply::Bulk(Some(b"queue".to_vec())),
            Reply::Bulk(Some(b"value".to_vec()))
        ])
    );
}

#[test]
fn timeout_tracks_request_bytes_and_closes_stalled_partial_requests() {
    let server = Server::start();
    let mut control = Client::new(&server);
    assert_eq!(control.call(&[b"CONFIG", b"SET", b"timeout", b"1"]), ok());

    let mut uploading = server.connect().unwrap();
    uploading.write_all(b"*2\r\n$4\r\nECHO\r\n$5\r\nh").unwrap();
    for chunk in [b"e".as_slice(), b"l".as_slice(), b"lo\r\n".as_slice()] {
        std::thread::sleep(Duration::from_millis(450));
        assert_eq!(control.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
        uploading.write_all(chunk).unwrap();
    }
    let mut reply = [0; 11];
    uploading.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"$5\r\nhello\r\n");

    let mut stalled = server.connect().unwrap();
    stalled.write_all(b"*2\r\n$4\r\nECHO\r\n$5\r\nh").unwrap();
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(350));
        assert_eq!(control.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    }
    let mut byte = [0];
    assert_eq!(stalled.read(&mut byte).unwrap(), 0);
}

#[test]
fn timeout_does_not_close_replica_links() {
    let primary = Server::start();
    let mut control = Client::new(&primary);
    assert_eq!(control.call(&[b"CONFIG", b"SET", b"timeout", b"1"]), ok());
    let primary_port = primary.port.to_string();
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &primary_port]);
    wait_clients(&mut control, 2);
    let replica_id = replica_link_id(&mut control);
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(350));
        assert_eq!(control.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    }
    assert_eq!(replica_link_id(&mut control), replica_id);
    assert_eq!(control.call(&[b"SET", b"replicated", b"value"]), ok());

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let mut reader = Client::new(&replica);
        if reader.call(&[b"GET", b"replicated"]) == Reply::Bulk(Some(b"value".to_vec())) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "replica did not receive the write"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn client_id(client: &mut Client) -> String {
    let Reply::Integer(id) = client.call(&[b"CLIENT", b"ID"]) else {
        panic!("expected integer client ID");
    };
    id.to_string()
}

fn replica_link_id(client: &mut Client) -> String {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let Reply::Bulk(Some(list)) = client.call(&[b"CLIENT", b"LIST", b"TYPE", b"REPLICA"])
        else {
            panic!("expected replica client list");
        };
        if let Some(id) = std::str::from_utf8(&list)
            .unwrap()
            .lines()
            .find_map(|line| {
                line.split_whitespace()
                    .find_map(|field| field.strip_prefix("id="))
            })
        {
            return id.to_owned();
        }
        assert!(Instant::now() < deadline, "replica link was not registered");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn client_kill_filters_by_id_and_address_and_releases_the_client_slot() {
    let server = Server::start_with(&["--maxclients", "3"]);
    let mut control = Client::new(&server);
    wait_clients(&mut control, 1);
    let mut target = Client::new(&server);
    let mut other = Client::new(&server);
    let id = client_id(&mut target);
    let other_id = client_id(&mut other);
    let Reply::Bulk(Some(info)) = other.call(&[b"CLIENT", b"INFO"]) else {
        panic!("expected CLIENT INFO");
    };
    let info = std::str::from_utf8(&info).unwrap();
    let addr = info
        .split_whitespace()
        .find_map(|part| part.strip_prefix("addr="))
        .unwrap()
        .as_bytes();

    let kill_id = &[b"CLIENT".as_slice(), b"KILL", b"ID", id.as_bytes()];
    assert_eq!(
        control.call(&[b"CLIENT", b"KILL", b"ID", b"0"]),
        Reply::Error(b"ERR client-id should be greater than 0".to_vec())
    );
    assert_eq!(
        control.call(&[
            b"CLIENT",
            b"KILL",
            b"ID",
            id.as_bytes(),
            b"SKIPME",
            b"maybe"
        ]),
        Reply::Error(b"ERR syntax error".to_vec())
    );
    assert_eq!(
        control.call(&[b"CLIENT", b"KILL", b"ID", id.as_bytes(), b"ADDR", addr]),
        integer(0)
    );
    assert_eq!(control.call(kill_id), integer(1));
    target.assert_closed();
    assert_eq!(control.call(kill_id), integer(0));
    assert_eq!(other.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    wait_clients(&mut control, 2);
    let mut replacement = Client::new(&server);
    assert_ne!(client_id(&mut replacement), id);
    assert_eq!(
        control.call(&[b"CLIENT", b"KILL", b"ADDR", addr]),
        integer(1)
    );
    other.assert_closed();
    assert_eq!(
        control.call(&[b"CLIENT", b"KILL", b"ID", other_id.as_bytes()]),
        integer(0)
    );
}

#[test]
fn client_kill_skips_the_caller_by_default_and_replies_before_self_disconnect() {
    let server = Server::start();
    let mut caller = Client::new(&server);
    let id = client_id(&mut caller);
    assert_eq!(
        caller.call(&[b"CLIENT", b"KILL", b"ID", id.as_bytes()]),
        integer(0)
    );
    assert_eq!(
        caller.call(&[b"CLIENT", b"KILL"]),
        Reply::Error(b"ERR wrong number of arguments for 'client|kill' command".to_vec())
    );
    caller.send_pipeline(&[
        &[b"CLIENT", b"KILL", b"ID", id.as_bytes(), b"sKiPmE", b"No"],
        &[b"SET", b"after-kill", b"ignored"],
    ]);
    assert_eq!(caller.read(), integer(1));
    caller.assert_closed();
    let mut control = Client::new(&server);
    assert_eq!(control.call(&[b"GET", b"after-kill"]), Reply::Bulk(None));
}

#[test]
fn client_kill_cleans_up_subscriptions_and_blocking_waits() {
    let server = Server::start();
    let mut control = Client::new(&server);
    let mut subscriber = Client::new(&server);
    let subscriber_id = client_id(&mut subscriber);
    let channel = Reply::Bulk(Some(b"room".to_vec()));
    assert_eq!(
        subscriber.call(&[b"SUBSCRIBE", b"room"]),
        array(vec![
            Reply::Bulk(Some(b"subscribe".to_vec())),
            Reply::Bulk(Some(b"room".to_vec())),
            integer(1)
        ])
    );
    assert_eq!(
        control.call(&[b"PUBSUB", b"CHANNELS"]),
        array(vec![channel])
    );
    assert_eq!(
        control.call(&[b"CLIENT", b"KILL", b"ID", subscriber_id.as_bytes()]),
        integer(1)
    );
    assert_eq!(control.call(&[b"PUBSUB", b"CHANNELS"]), array(vec![]));
    subscriber.assert_closed();
    wait_clients(&mut control, 1);

    let mut blocked = Client::new(&server);
    let blocked_id = client_id(&mut blocked);
    assert_eq!(blocked.call(&[b"WATCH", b"queue"]), ok());
    blocked.send(&[b"BLPOP", b"queue", b"0"]);
    assert_eq!(
        control.call(&[b"CLIENT", b"KILL", b"ID", blocked_id.as_bytes()]),
        integer(1)
    );
    assert_eq!(control.call(&[b"RPUSH", b"queue", b"keep"]), integer(1));
    blocked.assert_closed();
    wait_clients(&mut control, 1);
    assert_eq!(
        control.call(&[b"LPOP", b"queue"]),
        Reply::Bulk(Some(b"keep".to_vec()))
    );
}

#[test]
fn idle_read_cancellation_preserves_slow_split_requests() {
    let server = Server::start();
    let mut socket = server.connect().unwrap();
    socket.write_all(b"*2\r\n$4\r\nECHO\r\n$4\r\nsl").unwrap();
    std::thread::sleep(Duration::from_millis(450));
    socket.write_all(b"ow\r\n").unwrap();
    let mut reply = [0; 10];
    socket.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"$4\r\nslow\r\n");
}
