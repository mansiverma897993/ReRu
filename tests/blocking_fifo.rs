#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, Client, Reply};
use common::Server;
use std::time::{Duration, Instant};

fn bulk(value: &[u8]) -> Reply {
    Reply::Bulk(Some(value.to_vec()))
}

fn wait_for_blocked(observer: &mut Client, count: usize) {
    let expected = format!("blocked_clients:{count}\r");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let reply = observer.call(&[b"INFO", b"clients"]);
        if let Reply::Bulk(Some(report)) = &reply {
            if report
                .split(|byte| *byte == b'\n')
                .any(|line| line == expected.as_bytes())
            {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected:?}, got {reply:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn list_waiters_share_fifo_order_across_commands() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    let mut first = Client::new(&server);
    let mut second = Client::new(&server);
    let mut third = Client::new(&server);
    first.send(&[b"BLPOP", b"unused", b"list", b"0"]);
    wait_for_blocked(&mut writer, 1);
    second.send(&[b"BLMOVE", b"list", b"dest", b"RIGHT", b"LEFT", b"0"]);
    wait_for_blocked(&mut writer, 2);
    third.send(&[b"BLMPOP", b"0", b"1", b"list", b"LEFT", b"COUNT", b"2"]);
    wait_for_blocked(&mut writer, 3);

    assert_eq!(
        writer.call(&[b"RPUSH", b"list", b"a", b"b", b"c", b"d"]),
        integer(4)
    );
    assert_eq!(first.read(), array(vec![bulk(b"list"), bulk(b"a")]));
    assert_eq!(second.read(), bulk(b"d"));
    assert_eq!(
        third.read(),
        array(vec![bulk(b"list"), array(vec![bulk(b"b"), bulk(b"c")])])
    );
    assert_eq!(
        writer.call(&[b"LRANGE", b"dest", b"0", b"-1"]),
        array(vec![bulk(b"d")])
    );
    assert_eq!(
        writer.call(&[b"BLMOVE", b"list", b"dest", b"UP", b"LEFT", b"0"]),
        Reply::Error(b"ERR syntax error".to_vec())
    );
    wait_for_blocked(&mut writer, 0);
}

#[test]
fn timed_out_and_disconnected_waiters_release_all_keys() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    let mut timed = Client::new(&server);
    let mut dropped = Client::new(&server);
    let mut last = Client::new(&server);
    timed.send(&[b"BLPOP", b"a", b"b", b"0.5"]);
    wait_for_blocked(&mut writer, 1);
    dropped.send(&[b"BRPOP", b"b", b"0"]);
    wait_for_blocked(&mut writer, 2);
    last.send(&[b"BLPOP", b"b", b"a", b"0"]);
    wait_for_blocked(&mut writer, 3);
    drop(dropped);
    assert_eq!(timed.read(), Reply::Array(None));
    wait_for_blocked(&mut writer, 1);
    assert_eq!(writer.call(&[b"RPUSH", b"b", b"kept"]), integer(1));
    assert_eq!(last.read(), array(vec![bulk(b"b"), bulk(b"kept")]));
    wait_for_blocked(&mut writer, 0);
}

#[test]
fn sorted_set_waiters_share_fifo_order() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    let mut first = Client::new(&server);
    let mut second = Client::new(&server);
    let mut third = Client::new(&server);
    first.send(&[b"BZPOPMIN", b"z", b"0"]);
    wait_for_blocked(&mut writer, 1);
    second.send(&[b"BZPOPMAX", b"z", b"0"]);
    wait_for_blocked(&mut writer, 2);
    third.send(&[b"BZMPOP", b"0", b"1", b"z", b"MIN"]);
    wait_for_blocked(&mut writer, 3);

    assert_eq!(
        writer.call(&[b"ZADD", b"z", b"1", b"a", b"2", b"b", b"3", b"c"]),
        integer(3)
    );
    assert_eq!(
        first.read(),
        array(vec![bulk(b"z"), bulk(b"a"), bulk(b"1")])
    );
    assert_eq!(
        second.read(),
        array(vec![bulk(b"z"), bulk(b"c"), bulk(b"3")])
    );
    assert_eq!(
        third.read(),
        array(vec![
            bulk(b"z"),
            array(vec![array(vec![bulk(b"b"), bulk(b"2")])])
        ])
    );
}

fn stream_reply(id: &[u8], value: &[u8]) -> Reply {
    array(vec![array(vec![
        bulk(b"s"),
        array(vec![array(vec![
            bulk(id),
            array(vec![bulk(b"f"), bulk(value)]),
        ])]),
    ])])
}

#[test]
fn stream_readers_share_entries_and_groups_get_independent_fifo_turns() {
    let server = Server::start();
    let mut writer = Client::new(&server);
    let mut future = Client::new(&server);
    let mut reader = Client::new(&server);
    let mut older = Client::new(&server);
    let mut younger = Client::new(&server);
    let mut other_group = Client::new(&server);
    assert_eq!(
        writer.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0", b"MKSTREAM"]),
        ok()
    );
    assert_eq!(
        writer.call(&[b"XGROUP", b"CREATE", b"s", b"other", b"0"]),
        ok()
    );
    future.send(&[b"XREAD", b"BLOCK", b"0", b"STREAMS", b"s", b"1-0"]);
    wait_for_blocked(&mut writer, 1);
    reader.send(&[b"XREAD", b"BLOCK", b"0", b"STREAMS", b"s", b"0-0"]);
    wait_for_blocked(&mut writer, 2);
    older.send(&[
        b"XREADGROUP",
        b"GROUP",
        b"g",
        b"older",
        b"COUNT",
        b"1",
        b"BLOCK",
        b"0",
        b"STREAMS",
        b"s",
        b">",
    ]);
    wait_for_blocked(&mut writer, 3);
    younger.send(&[
        b"XREADGROUP",
        b"GROUP",
        b"g",
        b"younger",
        b"COUNT",
        b"1",
        b"BLOCK",
        b"0",
        b"STREAMS",
        b"s",
        b">",
    ]);
    wait_for_blocked(&mut writer, 4);
    other_group.send(&[
        b"XREADGROUP",
        b"GROUP",
        b"other",
        b"reader",
        b"COUNT",
        b"1",
        b"BLOCK",
        b"0",
        b"STREAMS",
        b"s",
        b">",
    ]);
    wait_for_blocked(&mut writer, 5);

    assert_eq!(
        writer.call(&[b"XADD", b"s", b"1-0", b"f", b"a"]),
        bulk(b"1-0")
    );
    assert_eq!(reader.read(), stream_reply(b"1-0", b"a"));
    assert_eq!(older.read(), stream_reply(b"1-0", b"a"));
    assert_eq!(other_group.read(), stream_reply(b"1-0", b"a"));
    wait_for_blocked(&mut writer, 2);
    assert_eq!(
        writer.call(&[b"XADD", b"s", b"2-0", b"f", b"b"]),
        bulk(b"2-0")
    );
    assert_eq!(future.read(), stream_reply(b"2-0", b"b"));
    assert_eq!(younger.read(), stream_reply(b"2-0", b"b"));
    wait_for_blocked(&mut writer, 0);
}
