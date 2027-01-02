#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{Client, Reply};
use common::Server;
use std::thread;
use std::time::{Duration, Instant};

fn client_id(client: &mut Client) -> Vec<u8> {
    match client.call(&[b"CLIENT", b"ID"]) {
        Reply::Integer(id) if id > 0 => id.to_string().into_bytes(),
        other => panic!("expected a client ID, got {other:?}"),
    }
}

/// Polls until the target is blocked, then applies the requested reason. A
/// reply of 0 means the client is not blocked yet.
fn unblock_when_blocked(caller: &mut Client, id: &[u8], mode: Option<&[u8]>) -> Reply {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let reply = match mode {
            Some(mode) => caller.call(&[b"CLIENT", b"UNBLOCK", id, mode]),
            None => caller.call(&[b"CLIENT", b"UNBLOCK", id]),
        };
        match reply {
            Reply::Integer(0) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            reply => return reply,
        }
    }
}

#[test]
fn client_unblock_reports_idle_unknown_and_invalid_targets() {
    let server = Server::start();
    let mut caller = Client::new(&server);
    let own_id = client_id(&mut caller);
    assert_eq!(
        caller.call(&[b"CLIENT", b"UNBLOCK", &own_id]),
        Reply::Integer(0)
    );
    assert_eq!(
        caller.call(&[b"CLIENT", b"UNBLOCK", b"999999"]),
        Reply::Integer(0)
    );
    assert_eq!(
        caller.call(&[b"CLIENT", b"UNBLOCK", b"not-a-number"]),
        Reply::Error(b"ERR value is not an integer or out of range".to_vec())
    );
    assert_eq!(
        caller.call(&[b"CLIENT", b"UNBLOCK", b"1", b"SOMETHING"]),
        Reply::Error(b"ERR CLIENT UNBLOCK reason should be TIMEOUT or ERROR".to_vec())
    );
    assert_eq!(
        caller.call(&[b"CLIENT", b"UNBLOCK"]),
        Reply::Error(b"ERR wrong number of arguments for 'client|unblock' command".to_vec())
    );
}

#[test]
fn timeout_mode_returns_the_normal_blocking_timeout_reply() {
    let server = Server::start();
    let mut caller = Client::new(&server);
    let mut blocked = Client::new(&server);
    let id = client_id(&mut blocked);

    blocked.send(&[b"BLPOP", b"missing", b"0"]);
    assert_eq!(
        unblock_when_blocked(&mut caller, &id, Some(b"TIMEOUT")),
        Reply::Integer(1)
    );
    assert_eq!(blocked.read(), Reply::Array(None));
    assert_eq!(blocked.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
    assert_eq!(caller.call(&[b"EXISTS", b"missing"]), Reply::Integer(0));
}

#[test]
fn error_mode_reports_the_redis_unblocked_error() {
    let server = Server::start();
    let mut caller = Client::new(&server);
    let mut blocked = Client::new(&server);
    let id = client_id(&mut blocked);

    blocked.send(&[b"BLPOP", b"missing", b"0"]);
    assert_eq!(
        unblock_when_blocked(&mut caller, &id, Some(b"ERROR")),
        Reply::Integer(1)
    );
    assert_eq!(
        blocked.read(),
        Reply::Error(b"UNBLOCKED client unblocked via CLIENT UNBLOCK".to_vec())
    );
    assert_eq!(blocked.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
}

#[test]
fn default_mode_is_timeout_and_sorted_set_waits_are_covered() {
    let server = Server::start();
    let mut caller = Client::new(&server);
    let mut blocked = Client::new(&server);
    let id = client_id(&mut blocked);

    blocked.send(&[b"BZPOPMIN", b"missing", b"0"]);
    assert_eq!(
        unblock_when_blocked(&mut caller, &id, None),
        Reply::Integer(1)
    );
    assert_eq!(blocked.read(), Reply::Array(None));
    assert_eq!(blocked.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
}

#[test]
fn stream_reads_and_consumer_groups_can_be_unblocked() {
    let server = Server::start();
    let mut caller = Client::new(&server);
    let mut blocked = Client::new(&server);
    let id = client_id(&mut blocked);

    blocked.send(&[b"XREAD", b"BLOCK", b"0", b"STREAMS", b"missing", b"0"]);
    assert_eq!(
        unblock_when_blocked(&mut caller, &id, Some(b"ERROR")),
        Reply::Integer(1)
    );
    assert_eq!(
        blocked.read(),
        Reply::Error(b"UNBLOCKED client unblocked via CLIENT UNBLOCK".to_vec())
    );

    assert_eq!(
        caller.call(&[b"XADD", b"stream", b"1-1", b"field", b"value"]),
        Reply::Bulk(Some(b"1-1".to_vec()))
    );
    assert_eq!(
        caller.call(&[b"XGROUP", b"CREATE", b"stream", b"group", b"$"]),
        Reply::Simple(b"OK".to_vec())
    );
    blocked.send(&[
        b"XREADGROUP",
        b"GROUP",
        b"group",
        b"consumer",
        b"BLOCK",
        b"0",
        b"STREAMS",
        b"stream",
        b">",
    ]);
    assert_eq!(
        unblock_when_blocked(&mut caller, &id, Some(b"TIMEOUT")),
        Reply::Integer(1)
    );
    assert_eq!(blocked.read(), Reply::Array(None));
    assert_eq!(blocked.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
}

#[test]
fn unblocked_clients_can_block_again_and_receive_real_data() {
    let server = Server::start();
    let mut caller = Client::new(&server);
    let mut blocked = Client::new(&server);
    let id = client_id(&mut blocked);

    blocked.send(&[b"BLPOP", b"queue", b"0"]);
    assert_eq!(
        unblock_when_blocked(&mut caller, &id, Some(b"TIMEOUT")),
        Reply::Integer(1)
    );
    assert_eq!(blocked.read(), Reply::Array(None));

    blocked.send(&[b"BLPOP", b"queue", b"0"]);
    assert_eq!(
        caller.call(&[b"RPUSH", b"queue", b"payload"]),
        Reply::Integer(1)
    );
    assert_eq!(
        blocked.read(),
        Reply::Array(Some(vec![
            Reply::Bulk(Some(b"queue".to_vec())),
            Reply::Bulk(Some(b"payload".to_vec())),
        ]))
    );
}
