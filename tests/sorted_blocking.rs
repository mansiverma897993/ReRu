#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, queued, Client, Reply};
use common::Server;
use std::time::Duration;

fn bulk(value: &[u8]) -> Reply {
    Reply::Bulk(Some(value.to_vec()))
}

fn popped(key: &[u8], members: &[(&[u8], &[u8])]) -> Reply {
    array(vec![
        bulk(key),
        array(
            members
                .iter()
                .map(|(member, score)| array(vec![bulk(member), bulk(score)]))
                .collect(),
        ),
    ])
}

#[test]
fn zmpop_prefers_first_nonempty_key_and_preserves_score_order() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"1", b"a", b"2", b"b", b"2", b"c"]),
        integer(3)
    );
    assert_eq!(c.call(&[b"PEXPIRE", b"z", b"60000"]), integer(1));
    assert_eq!(
        c.call(&[b"ZMPOP", b"2", b"missing", b"z", b"MAX", b"COUNT", b"2"]),
        popped(b"z", &[(b"c", b"2"), (b"b", b"2")])
    );
    assert!(matches!(c.call(&[b"PTTL", b"z"]), Reply::Integer(ttl) if ttl > 0));
    assert_eq!(
        c.call(&[b"ZMPOP", b"1", b"z", b"MIN"]),
        popped(b"z", &[(b"a", b"1")])
    );
    assert_eq!(c.call(&[b"TYPE", b"z"]), Reply::Simple(b"none".to_vec()));
    assert_eq!(c.call(&[b"ZMPOP", b"1", b"z", b"MIN"]), Reply::Array(None));
    assert!(matches!(
        c.call(&[b"ZMPOP", b"1", b"z", b"MIN", b"COUNT", b"0"]),
        Reply::Error(_)
    ));
}

#[test]
fn blocking_sorted_pops_wake_on_zadd_and_timeout() {
    let server = Server::start();
    let mut blocked = Client::new(&server);
    let mut writer = Client::new(&server);
    let waiter = std::thread::spawn(move || {
        blocked.call(&[b"BZMPOP", b"2", b"2", b"missing", b"queue", b"MIN"])
    });
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(writer.call(&[b"ZADD", b"queue", b"3", b"job"]), integer(1));
    assert_eq!(waiter.join().unwrap(), popped(b"queue", &[(b"job", b"3")]));
    assert_eq!(
        writer.call(&[b"BZPOPMAX", b"queue", b"0.02"]),
        Reply::Array(None)
    );
    assert_eq!(writer.call(&[b"ZADD", b"queue", b"4", b"next"]), integer(1));
    assert_eq!(
        writer.call(&[b"BZPOPMAX", b"queue", b"1"]),
        array(vec![bulk(b"queue"), bulk(b"next"), bulk(b"4")])
    );
}

#[test]
fn sorted_blocking_commands_return_immediately_in_transactions() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"MULTI"]), ok());
    assert_eq!(
        c.call(&[b"BZMPOP", b"0", b"1", b"missing", b"MIN"]),
        queued()
    );
    assert_eq!(c.call(&[b"BZPOPMIN", b"missing", b"0"]), queued());
    assert_eq!(
        c.call(&[b"EXEC"]),
        array(vec![Reply::Array(None), Reply::Array(None)])
    );
    assert_eq!(c.call(&[b"SET", b"wrong", b"text"]), ok());
    assert!(matches!(
        c.call(&[b"ZMPOP", b"1", b"wrong", b"MIN"]),
        Reply::Error(_)
    ));
}

#[test]
fn type_changes_do_not_wake_blocking_sorted_pops() {
    let server = Server::start();
    let commands: [(Vec<&[u8]>, bool); 3] = [
        (vec![b"BZPOPMIN".as_slice(), b"z", b"2"], false),
        (vec![b"BZPOPMAX".as_slice(), b"z", b"2"], false),
        (vec![b"BZMPOP".as_slice(), b"2", b"1", b"z", b"MIN"], true),
    ];
    for (command, zmpop) in commands {
        let mut blocked = Client::new(&server);
        let mut writer = Client::new(&server);
        assert!(matches!(writer.call(&[b"DEL", b"z"]), Reply::Integer(_)));
        let call: Vec<Vec<u8>> = command.iter().map(|arg| arg.to_vec()).collect();
        let waiter = std::thread::spawn(move || {
            let args: Vec<&[u8]> = call.iter().map(Vec::as_slice).collect();
            blocked.call(&args)
        });
        std::thread::sleep(Duration::from_millis(50));
        // A type change alone must not wake the waiter.
        assert_eq!(writer.call(&[b"SET", b"z", b"text"]), ok());
        std::thread::sleep(Duration::from_millis(100));
        assert!(!waiter.is_finished(), "{command:?} woke on a type change");
        // Only a sorted set with data wakes it.
        assert_eq!(writer.call(&[b"DEL", b"z"]), integer(1));
        assert_eq!(writer.call(&[b"ZADD", b"z", b"3", b"job"]), integer(1));
        let result = waiter.join().unwrap();
        let expected = if zmpop {
            popped(b"z", &[(b"job", b"3")])
        } else {
            array(vec![bulk(b"z"), bulk(b"job"), bulk(b"3")])
        };
        assert_eq!(result, expected, "{command:?}");
    }

    // A wrong type before a ready key errors without consuming the ready key.
    let mut blocked = Client::new(&server);
    let mut writer = Client::new(&server);
    assert!(matches!(
        writer.call(&[b"DEL", b"first", b"ready"]),
        Reply::Integer(_)
    ));
    let waiter = std::thread::spawn(move || blocked.call(&[b"BZPOPMIN", b"first", b"ready", b"2"]));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(writer.call(&[b"SET", b"first", b"text"]), ok());
    assert_eq!(writer.call(&[b"ZADD", b"ready", b"1", b"m"]), integer(1));
    assert_eq!(
        waiter.join().unwrap(),
        Reply::Error(b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec())
    );
    assert_eq!(
        writer.call(&[b"ZRANGE", b"ready", b"0", b"-1", b"WITHSCORES"]),
        array(vec![bulk(b"m"), bulk(b"1")])
    );

    // An existing wrong type still errors on the first call.
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"SET", b"wrong", b"text"]), ok());
    for command in [
        &[b"BZPOPMIN".as_slice(), b"wrong", b"0.05"] as &[&[u8]],
        &[b"BZPOPMAX", b"wrong", b"0.05"],
        &[b"BZMPOP", b"0.05", b"1", b"wrong", b"MIN"],
    ] {
        assert_eq!(
            c.call(command),
            Reply::Error(
                b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec()
            ),
            "{command:?}"
        );
    }
}
