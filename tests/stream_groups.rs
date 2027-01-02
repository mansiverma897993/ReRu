#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;
use client::{array, integer, ok, queued, Client, Reply};
use common::Server;
use std::time::{Duration, Instant};

fn bulk(value: &[u8]) -> Reply {
    Reply::Bulk(Some(value.to_vec()))
}
fn entry(id: &[u8], value: &[u8]) -> Reply {
    array(vec![bulk(id), array(vec![bulk(b"f"), bulk(value)])])
}
fn delivered(items: Vec<Reply>) -> Reply {
    array(vec![array(vec![bulk(b"s"), array(items)])])
}
fn seed(c: &mut Client) {
    for n in 1..=3 {
        let id = format!("{n}-0");
        assert_eq!(
            c.call(&[b"XADD", b"s", id.as_bytes(), b"f", id.as_bytes()]),
            bulk(id.as_bytes())
        );
    }
    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]), ok());
}
fn read(c: &mut Client, who: &[u8], id: &[u8], count: &[u8]) -> Reply {
    c.call(&[
        b"XREADGROUP",
        b"GROUP",
        b"g",
        who,
        b"COUNT",
        count,
        b"STREAMS",
        b"s",
        id,
    ])
}
fn summary(count: i64, first: &[u8], last: &[u8], consumers: &[(&[u8], &[u8])]) -> Reply {
    array(vec![
        integer(count),
        bulk(first),
        bulk(last),
        array(
            consumers
                .iter()
                .map(|(name, n)| array(vec![bulk(name), bulk(n)]))
                .collect(),
        ),
    ])
}
fn wait(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}
#[test]
fn lifecycle_binary_names_key_ttl_and_errors_are_atomic() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert!(matches!(
        c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]),
        Reply::Error(_)
    ));
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"s", b"g\0\xff", b"$", b"MKSTREAM"]),
        ok()
    );
    assert_eq!(c.call(&[b"XLEN", b"s"]), integer(0));
    assert_eq!(c.call(&[b"PEXPIRE", b"s", b"60000"]), integer(1));
    assert!(
        matches!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g\0\xff", b"0"]), Reply::Error(e) if e.starts_with(b"BUSYGROUP"))
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATECONSUMER", b"s", b"g\0\xff", b"c\0"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATECONSUMER", b"s", b"g\0\xff", b"c\0"]),
        integer(0)
    );
    assert!(matches!(c.call(&[b"PTTL", b"s"]), Reply::Integer(n) if n>0));
    assert_eq!(
        c.call(&[b"XGROUP", b"DELCONSUMER", b"s", b"g\0\xff", b"c\0"]),
        integer(0)
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"DESTROY", b"s", b"g\0\xff"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"DESTROY", b"s", b"g\0\xff"]),
        integer(0)
    );
    assert!(matches!(
        c.call(&[
            b"XGROUP",
            b"CREATE",
            b"absent",
            b"g",
            b"invalid",
            b"MKSTREAM"
        ]),
        Reply::Error(_)
    ));
    assert_eq!(c.call(&[b"EXISTS", b"absent"]), integer(0));
    c.call(&[b"SET", b"string", b"v"]);
    assert!(
        matches!(c.call(&[b"XGROUP", b"CREATE", b"string", b"g", b"0"]), Reply::Error(e) if e.starts_with(b"WRONGTYPE"))
    );
}

#[test]
fn groups_distribute_once_pending_replays_and_acknowledgements_handle_deleted_payloads() {
    let server = Server::start();
    let mut c = Client::new(&server);
    seed(&mut c);
    assert_eq!(
        read(&mut c, b"alice", b">", b"1"),
        delivered(vec![entry(b"1-0", b"1-0")])
    );
    assert_eq!(
        read(&mut c, b"bob", b">", b"1"),
        delivered(vec![entry(b"2-0", b"2-0")])
    );
    assert_eq!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"alice",
            b"NOACK",
            b"STREAMS",
            b"s",
            b">"
        ]),
        delivered(vec![entry(b"3-0", b"3-0")])
    );
    assert_eq!(
        c.call(&[b"XPENDING", b"s", b"g"]),
        summary(2, b"1-0", b"2-0", &[(b"alice", b"1"), (b"bob", b"1")])
    );
    assert_eq!(
        read(&mut c, b"alice", b"0", b"10"),
        delivered(vec![entry(b"1-0", b"1-0")])
    );
    let Reply::Array(Some(rows)) = c.call(&[b"XPENDING", b"s", b"g", b"-", b"+", b"10", b"alice"])
    else {
        panic!()
    };
    let Reply::Array(Some(row)) = &rows[0] else {
        panic!()
    };
    assert_eq!(row[3], integer(2));
    c.call(&[b"XDEL", b"s", b"1-0"]);
    assert_eq!(
        read(&mut c, b"alice", b"0", b"10"),
        delivered(vec![array(vec![bulk(b"1-0"), Reply::Array(None)])])
    );
    assert_eq!(
        c.call(&[b"XACK", b"s", b"g", b"1-0", b"1-0", b"2-0"]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"XPENDING", b"s", b"g"]),
        array(vec![
            integer(0),
            Reply::Bulk(None),
            Reply::Bulk(None),
            Reply::Array(None)
        ])
    );
    assert_eq!(read(&mut c, b"alice", b">", b"1"), Reply::Array(None));
    assert_eq!(read(&mut c, b"alice", b"0", b"1"), delivered(vec![]));
}

#[test]
fn claiming_tracks_ownership_retry_counts_idle_and_autoclaim_tombstone_cleanup() {
    let server = Server::start();
    let mut c = Client::new(&server);
    seed(&mut c);
    read(&mut c, b"alice", b">", b"3");
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"bob", b"60000", b"1-0"]),
        array(vec![])
    );
    assert_eq!(
        c.call(&[
            b"XCLAIM",
            b"s",
            b"g",
            b"bob",
            b"0",
            b"1-0",
            b"RETRYCOUNT",
            b"8",
            b"IDLE",
            b"5000",
            b"JUSTID"
        ]),
        array(vec![bulk(b"1-0")])
    );
    let Reply::Array(Some(rows)) =
        c.call(&[b"XPENDING", b"s", b"g", b"IDLE", b"4000", b"-", b"+", b"10"])
    else {
        panic!()
    };
    assert_eq!(rows.len(), 1);
    let Reply::Array(Some(row)) = &rows[0] else {
        panic!()
    };
    assert_eq!(row[1], bulk(b"bob"));
    assert_eq!(row[3], integer(8));
    c.call(&[b"XDEL", b"s", b"2-0"]);
    assert_eq!(
        c.call(&[
            b"XAUTOCLAIM",
            b"s",
            b"g",
            b"carol",
            b"0",
            b"0-0",
            b"COUNT",
            b"1",
            b"JUSTID"
        ]),
        array(vec![bulk(b"2-0"), array(vec![bulk(b"1-0")]), array(vec![])])
    );
    assert_eq!(
        c.call(&[
            b"XAUTOCLAIM",
            b"s",
            b"g",
            b"carol",
            b"0",
            b"2-0",
            b"COUNT",
            b"1"
        ]),
        array(vec![bulk(b"3-0"), array(vec![]), array(vec![bulk(b"2-0")])])
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"DELCONSUMER", b"s", b"g", b"carol"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"bob", b"0", b"1-0", b"FORCE", b"JUSTID"]),
        array(vec![bulk(b"1-0")])
    );
    assert_eq!(
        c.call(&[b"XPENDING", b"s", b"g"]),
        summary(2, b"1-0", b"3-0", &[(b"alice", b"1"), (b"bob", b"1")])
    );
}

#[test]
fn blocking_delivery_timeout_group_destruction_and_exec_are_supported() {
    let server = Server::start();
    let mut c = Client::new(&server);
    c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0", b"MKSTREAM"]);
    let port = server.port;
    let worker = std::thread::spawn(move || {
        let mut c = Client::on_port(port);
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"alice",
            b"BLOCK",
            b"1000",
            b"STREAMS",
            b"s",
            b">",
        ])
    });
    wait(
        || matches!(c.call(&[b"XINFO",b"CONSUMERS",b"s",b"g"]),Reply::Array(Some(rows)) if !rows.is_empty()),
    );
    c.call(&[b"XADD", b"s", b"1-0", b"f", b"v"]);
    assert_eq!(worker.join().unwrap(), delivered(vec![entry(b"1-0", b"v")]));
    let started = Instant::now();
    assert_eq!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"alice",
            b"BLOCK",
            b"50",
            b"STREAMS",
            b"s",
            b">"
        ]),
        Reply::Array(None)
    );
    assert!(started.elapsed() >= Duration::from_millis(40));
    c.call(&[b"MULTI"]);
    assert_eq!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"alice",
            b"BLOCK",
            b"0",
            b"STREAMS",
            b"s",
            b">"
        ]),
        queued()
    );
    assert_eq!(c.call(&[b"EXEC"]), array(vec![Reply::Array(None)]));
    let port = server.port;
    let worker = std::thread::spawn(move || {
        let mut c = Client::on_port(port);
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"bob",
            b"BLOCK",
            b"0",
            b"STREAMS",
            b"s",
            b">",
        ])
    });
    wait(
        || matches!(c.call(&[b"XINFO",b"CONSUMERS",b"s",b"g"]),Reply::Array(Some(rows)) if rows.len()==2),
    );
    c.call(&[b"XGROUP", b"DESTROY", b"s", b"g"]);
    assert!(matches!(worker.join().unwrap(),Reply::Error(e) if e.starts_with(b"NOGROUP")));
}

#[test]
fn multistream_validation_memory_rollback_and_watches_cover_pending_metadata() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut watcher = Client::new(&server);
    seed(&mut c);
    assert!(
        matches!(c.call(&[b"XREADGROUP",b"GROUP",b"g",b"alice",b"STREAMS",b"s",b"missing",b">",b">"]),Reply::Error(e) if e.starts_with(b"NOGROUP"))
    );
    assert_eq!(c.call(&[b"XINFO", b"CONSUMERS", b"s", b"g"]), array(vec![]));
    watcher.call(&[b"WATCH", b"s"]);
    c.call(&[b"CONFIG", b"SET", b"maxmemory", b"1"]);
    assert!(matches!(read(&mut c,b"alice",b">",b"1"),Reply::Error(e) if e.starts_with(b"OOM")));
    assert_eq!(c.call(&[b"XINFO", b"CONSUMERS", b"s", b"g"]), array(vec![]));
    watcher.call(&[b"MULTI"]);
    watcher.call(&[b"XLEN", b"s"]);
    assert_eq!(watcher.call(&[b"EXEC"]), array(vec![integer(3)]));
    c.call(&[b"CONFIG", b"SET", b"maxmemory", b"0"]);
    watcher.call(&[b"WATCH", b"s"]);
    read(&mut c, b"alice", b">", b"1");
    watcher.call(&[b"MULTI"]);
    watcher.call(&[b"XLEN", b"s"]);
    assert_eq!(watcher.call(&[b"EXEC"]), Reply::Array(None));
}

#[test]
fn snapshots_aof_and_rewrite_preserve_groups_deleted_pending_and_empty_streams() {
    for mode in ["--snapshot", "--appendonly"] {
        let path = common::temp_path("reru-groups", "");
        let filename = path.to_str().unwrap();
        {
            let server = Server::start_with(&[mode, filename]);
            let mut c = Client::new(&server);
            seed(&mut c);
            read(&mut c, b"alice", b">", b"2");
            c.call(&[b"XDEL", b"s", b"1-0"]);
            c.call(&[
                b"XCLAIM",
                b"s",
                b"g",
                b"bob",
                b"0",
                b"2-0",
                b"RETRYCOUNT",
                b"9",
                b"JUSTID",
            ]);
            c.call(&[b"XGROUP", b"CREATE", b"empty", b"temp", b"0", b"MKSTREAM"]);
            c.call(&[b"XGROUP", b"DESTROY", b"empty", b"temp"]);
            if mode == "--appendonly" {
                c.call(&[b"BGREWRITEAOF"]);
                wait(
                    || matches!(c.call(&[b"INFO",b"persistence"]),Reply::Bulk(Some(bytes)) if String::from_utf8_lossy(&bytes).contains("aof_rewrites:1\r\n")),
                );
            }
        }
        {
            let server = Server::start_with(&[mode, filename]);
            let mut c = Client::new(&server);
            assert_eq!(
                c.call(&[b"XPENDING", b"s", b"g"]),
                summary(2, b"1-0", b"2-0", &[(b"alice", b"1"), (b"bob", b"1")])
            );
            assert_eq!(
                read(&mut c, b"alice", b"0", b"10"),
                delivered(vec![array(vec![bulk(b"1-0"), Reply::Array(None)])])
            );
            let Reply::Array(Some(rows)) = c.call(&[b"XPENDING", b"s", b"g", b"2-0", b"2-0", b"1"])
            else {
                panic!()
            };
            let Reply::Array(Some(row)) = &rows[0] else {
                panic!()
            };
            assert_eq!(row[3], integer(9));
            assert_eq!(
                read(&mut c, b"carol", b">", b"10"),
                delivered(vec![entry(b"3-0", b"3-0")])
            );
            assert_eq!(
                c.call(&[b"XADD", b"empty", b"0-1", b"f", b"v"]),
                bulk(b"0-1")
            );
            assert_eq!(c.call(&[b"XADD", b"s", b"3-*", b"f", b"v"]), bulk(b"3-1"));
        }
        std::fs::remove_file(&path).unwrap();
        if mode == "--snapshot" {
            std::fs::remove_file(path.with_extension("bak")).ok();
        }
    }
}

#[test]
fn replica_observes_group_and_pending_changes_and_rejects_delivery_writes() {
    let primary = Server::start();
    let mut c = Client::new(&primary);
    seed(&mut c);
    read(&mut c, b"alice", b">", b"2");
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &primary.port.to_string()]);
    let mut r = Client::new(&replica);
    wait(|| r.call(&[b"XPENDING", b"s", b"g"]) == summary(2, b"1-0", b"2-0", &[(b"alice", b"2")]));
    assert!(matches!(read(&mut r,b"bob",b">",b"1"),Reply::Error(e) if e.starts_with(b"READONLY")));
    c.call(&[b"XACK", b"s", b"g", b"1-0"]);
    wait(|| r.call(&[b"XPENDING", b"s", b"g"]) == summary(1, b"2-0", b"2-0", &[(b"alice", b"1")]));
}

fn field<'a>(reply: &'a Reply, name: &[u8]) -> &'a Reply {
    let Reply::Array(Some(fields)) = reply else {
        panic!("expected map: {reply:?}")
    };
    &fields
        .as_chunks::<2>()
        .0
        .iter()
        .find(|pair| pair[0] == bulk(name))
        .unwrap()[1]
}
fn rows(reply: &Reply) -> &[Reply] {
    let Reply::Array(Some(rows)) = reply else {
        panic!("expected array: {reply:?}")
    };
    rows
}

#[test]
fn stream_diagnostics_include_pending_owners_limits_and_deleted_metadata() {
    let server = Server::start();
    let mut c = Client::new(&server);
    seed(&mut c);
    read(&mut c, b"alice", b">", b"2");
    read(&mut c, b"bob", b">", b"1");
    c.call(&[b"XDEL", b"s", b"1-0"]);
    c.call(&[b"WATCH", b"s"]);
    let info = c.call(&[b"XINFO", b"STREAM", b"s"]);
    assert_eq!(field(&info, b"length"), &integer(2));
    assert_eq!(field(&info, b"entries-added"), &integer(3));
    assert_eq!(field(&info, b"max-deleted-entry-id"), &bulk(b"1-0"));
    assert_eq!(field(&info, b"first-entry"), &entry(b"2-0", b"2-0"));
    assert_eq!(field(&info, b"last-entry"), &entry(b"3-0", b"3-0"));
    let full = c.call(&[b"XINFO", b"STREAM", b"s", b"FULL", b"COUNT", b"1"]);
    assert_eq!(rows(field(&full, b"entries")).len(), 1);
    let group = &rows(field(&full, b"groups"))[0];
    assert_eq!(field(group, b"pel-count"), &integer(3));
    assert_eq!(rows(field(group, b"pending")).len(), 1);
    assert_eq!(rows(&rows(field(group, b"pending"))[0])[0], bulk(b"1-0"));
    let consumers = rows(field(group, b"consumers"));
    assert_eq!(consumers.len(), 2);
    assert_eq!(field(&consumers[0], b"name"), &bulk(b"alice"));
    assert_eq!(field(&consumers[0], b"pel-count"), &integer(2));
    assert_eq!(rows(field(&consumers[0], b"pending")).len(), 1);
    let full = c.call(&[b"XINFO", b"STREAM", b"s", b"FULL", b"COUNT", b"0"]);
    assert_eq!(rows(field(&full, b"entries")).len(), 2);
    assert_eq!(
        rows(field(&rows(field(&full, b"groups"))[0], b"pending")).len(),
        3
    );
    assert!(matches!(
        c.call(&[b"XINFO", b"STREAM", b"s", b"COUNT", b"1"]),
        Reply::Error(_)
    ));
    let full = c.call(&[b"XINFO", b"STREAM", b"s", b"FULL", b"COUNT", b"-1"]);
    assert_eq!(rows(field(&full, b"entries")).len(), 2);
    let full = c.call(&[
        b"XINFO",
        b"STREAM",
        b"s",
        b"FULL\x00junk",
        b"COUNT\x00junk",
        b"1",
    ]);
    assert_eq!(rows(field(&full, b"entries")).len(), 1);
    c.call(&[b"MULTI"]);
    c.call(&[b"XLEN", b"s"]);
    assert_eq!(c.call(&[b"EXEC"]), array(vec![integer(2)]));
}

#[test]
fn reset_ids_and_trimmed_pending_entries_survive_persistence_and_rewrite() {
    for mode in ["--snapshot", "--appendonly"] {
        let path = common::temp_path("reru-groups", "");
        let filename = path.to_str().unwrap();
        {
            let server = Server::start_with(&[mode, filename]);
            let mut c = Client::new(&server);
            seed(&mut c);
            read(&mut c, b"alice", b">", b"3");
            assert_eq!(c.call(&[b"XTRIM", b"s", b"MAXLEN", b"0"]), integer(3));
            assert_eq!(c.call(&[b"XSETID", b"s", b"0-0"]), ok());
            assert_eq!(c.call(&[b"XADD", b"s", b"0-1", b"f", b"new"]), bulk(b"0-1"));
            c.call(&[b"XADD", b"deleted", b"9-0", b"f", b"v"]);
            c.call(&[b"XDEL", b"deleted", b"9-0"]);
            assert!(matches!(
                c.call(&[b"XSETID", b"deleted", b"1-0"]),
                Reply::Error(_)
            ));
            assert!(matches!(
                c.call(&[b"XSETID", b"deleted", b"1-0", b"MAXDELETEDID", b"0-0"]),
                Reply::Error(_)
            ));
            assert_eq!(
                c.call(&[b"XSETID", b"deleted", b"9-0", b"MAXDELETEDID", b"0-0"]),
                ok()
            );
            if mode == "--appendonly" {
                c.call(&[b"BGREWRITEAOF"]);
                wait(
                    || matches!(c.call(&[b"INFO", b"persistence"]), Reply::Bulk(Some(bytes)) if String::from_utf8_lossy(&bytes).contains("aof_rewrites:1\r\n")),
                );
            }
        }
        {
            let server = Server::start_with(&[mode, filename]);
            let mut c = Client::new(&server);
            assert_eq!(
                c.call(&[b"XPENDING", b"s", b"g"]),
                summary(3, b"1-0", b"3-0", &[(b"alice", b"3")])
            );
            assert_eq!(
                c.call(&[b"XRANGE", b"s", b"-", b"+"]),
                array(vec![entry(b"0-1", b"new")])
            );
            let info = c.call(&[b"XINFO", b"STREAM", b"s"]);
            assert_eq!(field(&info, b"entries-added"), &integer(4));
            assert_eq!(field(&info, b"last-generated-id"), &bulk(b"0-1"));
            assert_eq!(field(&info, b"max-deleted-entry-id"), &bulk(b"0-0"));
            let deleted = c.call(&[b"XINFO", b"STREAM", b"deleted"]);
            assert_eq!(field(&deleted, b"max-deleted-entry-id"), &bulk(b"9-0"));
            assert_eq!(
                read(&mut c, b"alice", b"0", b"10"),
                delivered(vec![
                    array(vec![bulk(b"1-0"), Reply::Array(None)]),
                    array(vec![bulk(b"2-0"), Reply::Array(None)]),
                    array(vec![bulk(b"3-0"), Reply::Array(None)]),
                ])
            );
        }
        std::fs::remove_file(&path).unwrap();
        if mode == "--snapshot" {
            std::fs::remove_file(path.with_extension("bak")).ok();
        }
    }
}

#[test]
fn competing_blocked_consumers_deliver_each_entry_once() {
    let server = Server::start();
    let mut c = Client::new(&server);
    c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0", b"MKSTREAM"]);
    let handles: Vec<_> = (0..4)
        .map(|n| {
            let port = server.port;
            std::thread::spawn(move || {
                let mut client = Client::on_port(port);
                client.call(&[
                    b"XREADGROUP",
                    b"GROUP",
                    b"g",
                    n.to_string().as_bytes(),
                    b"COUNT",
                    b"1",
                    b"BLOCK",
                    b"1500",
                    b"STREAMS",
                    b"s",
                    b">",
                ])
            })
        })
        .collect();
    wait(|| rows(&c.call(&[b"XINFO", b"CONSUMERS", b"s", b"g"])).len() == 4);
    for n in 1..=4 {
        c.call(&[b"XADD", b"s", format!("{n}-0").as_bytes(), b"f", b"v"]);
    }
    let mut ids = Vec::new();
    for handle in handles {
        let result = handle.join().unwrap();
        let stream = &rows(&result)[0];
        let entry = &rows(&rows(stream)[1])[0];
        let Reply::Bulk(Some(id)) = &rows(entry)[0] else {
            panic!()
        };
        ids.push(id.clone());
    }
    ids.sort();
    assert_eq!(
        ids,
        vec![
            b"1-0".to_vec(),
            b"2-0".to_vec(),
            b"3-0".to_vec(),
            b"4-0".to_vec()
        ]
    );
    assert_eq!(rows(&c.call(&[b"XPENDING", b"s", b"g"]))[0], integer(4));
}

#[test]
fn consumer_group_sequences_match_reference_redis() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    let key = b"reru-diff:consumer-groups";
    ours.call(&[b"DEL", key]);
    redis.call(&[b"DEL", key]);
    let commands: Vec<Vec<&[u8]>> = vec![
        vec![b"XGROUP", b"CREATE", key, b"g", b"0", b"MKSTREAM"],
        vec![b"XINFO", b"GROUPS", key],
        vec![b"XADD", key, b"1-0", b"f", b"v"],
        vec![b"XADD", key, b"2-0", b"f", b"w"],
        vec![
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"alice",
            b"COUNT",
            b"1",
            b"STREAMS",
            key,
            b">",
        ],
        vec![b"XPENDING", key, b"g"],
        vec![b"XINFO", b"GROUPS", key],
        vec![
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"alice",
            b"NOACK",
            b"STREAMS",
            key,
            b">",
        ],
        vec![b"XCLAIM", key, b"g", b"bob", b"0", b"1-0", b"JUSTID"],
        vec![b"XPENDING", key, b"g"],
        vec![b"XREADGROUP", b"GROUP", b"g", b"bob", b"STREAMS", key, b"0"],
        vec![b"XDEL", key, b"1-0"],
        vec![b"XREADGROUP", b"GROUP", b"g", b"bob", b"STREAMS", key, b"0"],
        vec![b"XAUTOCLAIM", key, b"g", b"carol", b"0", b"0-0"],
        vec![b"XPENDING", key, b"g"],
        vec![b"XGROUP", b"SETID", key, b"g", b"0"],
        vec![b"XINFO", b"GROUPS", key],
        vec![b"XGROUP", b"CREATECONSUMER", key, b"g", b"explicit"],
        vec![b"XGROUP", b"CREATECONSUMER", key, b"g", b"explicit"],
        vec![b"XGROUP", b"DELCONSUMER", key, b"g", b"explicit"],
        vec![b"XACK", key, b"g", b"2-0"],
        vec![b"XGROUP", b"DESTROY", key, b"g"],
        vec![b"XGROUP", b"DESTROY", key, b"g"],
        vec![
            b"XADD",
            key,
            b"NOMKSTREAM",
            b"MAXLEN",
            b"=",
            b"1",
            b"3-0",
            b"f",
            b"v",
        ],
        vec![b"XRANGE", key, b"-", b"+"],
        vec![b"XADD", key, b"MINID", b"4", b"4", b"f", b"w"],
        vec![b"XRANGE", key, b"-", b"+"],
        vec![b"XTRIM", key, b"MAXLEN", b"0"],
        vec![b"XSETID", key, b"1-0"],
        vec![b"DEL", key],
        vec![b"XADD", key, b"NOMKSTREAM", b"*", b"f", b"v"],
        vec![b"XGROUP", b"DESTROY", key, b"g"],
        vec![b"SET", key, b"string"],
        vec![b"XGROUP", b"DESTROY", key, b"g"],
        vec![b"DEL", key],
    ];
    for command in commands {
        assert_eq!(ours.call(&command), redis.call(&command), "{command:?}");
    }
}

#[test]
fn xautoclaim_counts_tombstone_deletions_against_count() {
    let server = Server::start();
    let mut c = Client::new(&server);
    for index in 1..=5 {
        let id = format!("{index}-{index}");
        let value = format!("v{index}");
        assert_eq!(
            c.call(&[b"XADD", b"ac", id.as_bytes(), b"f", value.as_bytes()]),
            bulk(id.as_bytes())
        );
    }
    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"ac", b"g", b"0"]), ok());
    assert!(matches!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"c1",
            b"COUNT",
            b"5",
            b"STREAMS",
            b"ac",
            b">"
        ]),
        Reply::Array(Some(_))
    ));
    assert_eq!(c.call(&[b"XDEL", b"ac", b"2-2"]), integer(1));
    assert_eq!(
        c.call(&[
            b"XAUTOCLAIM",
            b"ac",
            b"g",
            b"c2",
            b"0",
            b"0-0",
            b"COUNT",
            b"2"
        ]),
        array(vec![
            bulk(b"3-3"),
            array(vec![entry(b"1-1", b"v1")]),
            array(vec![bulk(b"2-2")]),
        ])
    );

    for index in 1..=3 {
        let id = format!("{index}-{index}");
        let value = format!("v{index}");
        assert_eq!(
            c.call(&[b"XADD", b"ac2", id.as_bytes(), b"f", value.as_bytes()]),
            bulk(id.as_bytes())
        );
    }
    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"ac2", b"g", b"0"]), ok());
    assert!(matches!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"c1",
            b"COUNT",
            b"3",
            b"STREAMS",
            b"ac2",
            b">"
        ]),
        Reply::Array(Some(_))
    ));
    assert_eq!(c.call(&[b"XDEL", b"ac2", b"1-1"]), integer(1));
    assert_eq!(
        c.call(&[
            b"XAUTOCLAIM",
            b"ac2",
            b"g",
            b"c2",
            b"0",
            b"0-0",
            b"COUNT",
            b"1"
        ]),
        array(vec![bulk(b"2-2"), array(vec![]), array(vec![bulk(b"1-1")]),])
    );

    // A budget that ends on the last pending entry returns the zero cursor,
    // and JUSTID with tombstones keeps the deleted list.
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"ac3", b"g", b"0", b"MKSTREAM"]),
        ok()
    );
    for index in 1..=3 {
        let id = format!("{index}-{index}");
        assert_eq!(
            c.call(&[b"XADD", b"ac3", id.as_bytes(), b"f", b"v"]),
            bulk(id.as_bytes())
        );
    }
    assert!(matches!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"c1",
            b"STREAMS",
            b"ac3",
            b">"
        ]),
        Reply::Array(Some(_))
    ));
    assert_eq!(c.call(&[b"XDEL", b"ac3", b"1-1"]), integer(1));
    assert_eq!(
        c.call(&[
            b"XAUTOCLAIM",
            b"ac3",
            b"g",
            b"c2",
            b"0",
            b"0-0",
            b"COUNT",
            b"3",
            b"JUSTID"
        ]),
        array(vec![
            bulk(b"0-0"),
            array(vec![bulk(b"2-2"), bulk(b"3-3")]),
            array(vec![bulk(b"1-1")]),
        ])
    );
}

#[test]
fn xclaim_and_xautoclaim_register_consumers_without_claims() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert!(matches!(
        c.call(&[b"XADD", b"s", b"1-0", b"f", b"v"]),
        Reply::Bulk(Some(_))
    ));
    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]), ok());

    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"ghost", b"0", b"9-9"]),
        array(vec![])
    );
    let Reply::Array(Some(rows)) = c.call(&[b"XINFO", b"CONSUMERS", b"s", b"g"]) else {
        panic!("XINFO CONSUMERS must return an array")
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(field(&rows[0], b"name"), &bulk(b"ghost"));
    assert_eq!(field(&rows[0], b"pending"), &integer(0));

    assert_eq!(
        c.call(&[b"XAUTOCLAIM", b"s", b"g", b"newbie", b"0", b"0-0"]),
        array(vec![bulk(b"0-0"), array(vec![]), array(vec![])])
    );
    let Reply::Array(Some(groups)) = c.call(&[b"XINFO", b"GROUPS", b"s"]) else {
        panic!("XINFO GROUPS must return an array")
    };
    assert_eq!(field(&groups[0], b"consumers"), &integer(2));
}

#[test]
fn empty_claim_consumer_survives_an_aof_restart() {
    let path = common::temp_path("stream-consumer", ".aof");
    let filename = path.to_str().unwrap().to_owned();
    {
        let server = Server::start_with(&["--appendonly", &filename]);
        let mut c = Client::new(&server);
        assert!(matches!(
            c.call(&[b"XADD", b"s", b"1-0", b"f", b"v"]),
            Reply::Bulk(Some(_))
        ));
        assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]), ok());
        assert_eq!(
            c.call(&[b"XCLAIM", b"s", b"g", b"ghost", b"0", b"9-9"]),
            array(vec![])
        );
    }
    {
        let server = Server::start_with(&["--appendonly", &filename]);
        let mut c = Client::new(&server);
        let Reply::Array(Some(rows)) = c.call(&[b"XINFO", b"CONSUMERS", b"s", b"g"]) else {
            panic!("XINFO CONSUMERS must return an array")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(field(&rows[0], b"name"), &bulk(b"ghost"));
        assert_eq!(field(&rows[0], b"pending"), &integer(0));
    }
    let _ = std::fs::remove_file(path);
}

#[test]
fn count_zero_means_unlimited_for_reads() {
    let server = Server::start();
    let mut c = Client::new(&server);
    for index in 1..=3 {
        let id = format!("{index}-0");
        assert!(matches!(
            c.call(&[b"XADD", b"s", id.as_bytes(), b"f", b"v"]),
            Reply::Bulk(Some(_))
        ));
    }
    let all = || {
        delivered(vec![
            entry(b"1-0", b"v"),
            entry(b"2-0", b"v"),
            entry(b"3-0", b"v"),
        ])
    };

    assert_eq!(
        c.call(&[b"XREAD", b"COUNT", b"0", b"STREAMS", b"s", b"0-0"]),
        all()
    );
    assert_eq!(
        c.call(&[b"XREAD", b"COUNT", b"-1", b"STREAMS", b"s", b"0-0"]),
        all()
    );

    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]), ok());
    assert_eq!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"consumer",
            b"COUNT",
            b"0",
            b"STREAMS",
            b"s",
            b">",
        ]),
        all()
    );
    let Reply::Array(Some(pending)) = c.call(&[b"XPENDING", b"s", b"g"]) else {
        panic!("XPENDING must return an array")
    };
    assert_eq!(pending[0], integer(3));

    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"noack", b"0"]), ok());
    assert_eq!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"noack",
            b"worker",
            b"COUNT",
            b"0",
            b"NOACK",
            b"STREAMS",
            b"s",
            b">",
        ]),
        all()
    );
    let Reply::Array(Some(pending)) = c.call(&[b"XPENDING", b"s", b"noack"]) else {
        panic!("XPENDING must return an array")
    };
    assert_eq!(pending[0], integer(0));

    assert!(matches!(
        c.call(&[b"XAUTOCLAIM", b"s", b"g", b"c", b"0", b"0-0", b"COUNT", b"0"]),
        Reply::Error(message) if message.starts_with(b"ERR COUNT must be > 0")
    ));
}

#[test]
fn negative_counts_are_unlimited_and_block_errors_match_redis() {
    let server = Server::start();
    let mut c = Client::new(&server);
    for index in 1..=3 {
        let id = format!("{index}-0");
        assert!(matches!(
            c.call(&[b"XADD", b"s", id.as_bytes(), b"f", b"v"]),
            Reply::Bulk(Some(_))
        ));
    }
    let all = || {
        delivered(vec![
            entry(b"1-0", b"v"),
            entry(b"2-0", b"v"),
            entry(b"3-0", b"v"),
        ])
    };

    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"neg", b"0"]), ok());
    assert_eq!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"neg",
            b"c",
            b"COUNT",
            b"-1",
            b"STREAMS",
            b"s",
            b">",
        ]),
        all()
    );

    let negative = Reply::Error(b"ERR timeout is negative".to_vec());
    assert_eq!(
        c.call(&[b"XREAD", b"BLOCK", b"-1", b"STREAMS", b"s", b"$"]),
        negative
    );
    assert_eq!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"neg",
            b"c",
            b"BLOCK",
            b"-1",
            b"STREAMS",
            b"s",
            b">",
        ]),
        negative
    );

    let overflow = Reply::Error(b"ERR timeout is out of range".to_vec());
    assert_eq!(
        c.call(&[
            b"XREAD",
            b"BLOCK",
            b"9223372036854775807",
            b"STREAMS",
            b"s",
            b"$",
        ]),
        overflow
    );
    assert_eq!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"neg",
            b"c",
            b"BLOCK",
            b"9223372036854775807",
            b"STREAMS",
            b"s",
            b">",
        ]),
        overflow
    );
}

#[test]
fn stream_commands_look_up_keys_and_groups_before_parsing_ids() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"DEL", b"missing"]), integer(0));
    assert_eq!(c.call(&[b"XACK", b"missing", b"g", b"abc"]), integer(0));
    assert_eq!(c.call(&[b"XDEL", b"missing", b"abc"]), integer(0));

    assert_eq!(c.call(&[b"SET", b"wrong", b"string"]), ok());
    let wrong = || {
        Reply::Error(b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec())
    };
    assert_eq!(c.call(&[b"XACK", b"wrong", b"g", b"abc"]), wrong());
    assert_eq!(c.call(&[b"XDEL", b"wrong", b"abc"]), wrong());

    // XRANGE parses bounds before the lookup, so a bad ID still errors.
    assert_eq!(
        c.call(&[b"XRANGE", b"missing", b"abc", b"+"]),
        Reply::Error(b"ERR Invalid stream ID specified as stream command argument".to_vec())
    );
}

#[test]
fn xautoclaim_signed_min_idle_and_count_validation() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert!(matches!(
        c.call(&[b"XADD", b"s", b"1-0", b"f", b"v"]),
        Reply::Bulk(Some(_))
    ));
    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]), ok());

    let count_error = || Reply::Error(b"ERR COUNT must be > 0".to_vec());
    for count in [
        b"-1".as_slice(),
        b"0",
        b"abc",
        b"+1",
        b"010",
        b"9223372036854775807",
        b"922337203685477580",
        b"922337203685477579",
        b"576460752303423488",
        b"\xff",
    ] {
        assert_eq!(
            c.call(&[
                b"XAUTOCLAIM",
                b"s",
                b"g",
                b"c",
                b"0",
                b"0-0",
                b"COUNT",
                count
            ]),
            count_error()
        );
    }
    assert_eq!(
        c.call(&[
            b"XAUTOCLAIM",
            b"s",
            b"g",
            b"c",
            b"0",
            b"0-0",
            b"COUNT",
            b"10000000000"
        ]),
        array(vec![bulk(b"0-0"), array(vec![]), array(vec![])])
    );
    // The accept-side boundary is one less than the i64::MAX/16 cap.
    assert_eq!(
        c.call(&[
            b"XAUTOCLAIM",
            b"s",
            b"g",
            b"c",
            b"0",
            b"0-0",
            b"COUNT",
            b"576460752303423487",
        ]),
        array(vec![bulk(b"0-0"), array(vec![]), array(vec![])])
    );

    let min_idle_error =
        || Reply::Error(b"ERR Invalid min-idle-time argument for XAUTOCLAIM".to_vec());
    assert_eq!(
        c.call(&[b"XAUTOCLAIM", b"s", b"g", b"c", b"abc", b"0-0"]),
        min_idle_error()
    );
    assert_eq!(
        c.call(&[b"XAUTOCLAIM", b"s", b"g", b"c", b"010", b"0-0"]),
        min_idle_error()
    );
    assert_eq!(
        c.call(&[b"XAUTOCLAIM", b"s", b"g", b"c", b"+1", b"0-0"]),
        min_idle_error()
    );
    assert_eq!(
        c.call(&[b"XAUTOCLAIM", b"s", b"g", b"c", b"-0", b"0-0"]),
        min_idle_error()
    );
    assert_eq!(
        c.call(&[b"XAUTOCLAIM", b"s", b"g", b"c", b"\xff", b"0-0"]),
        min_idle_error()
    );

    // A negative minimum idle claims like zero.
    assert!(matches!(
        c.call(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"reader",
            b"STREAMS",
            b"s",
            b">"
        ]),
        Reply::Array(Some(_))
    ));
    assert_eq!(
        c.call(&[b"XAUTOCLAIM", b"s", b"g", b"c", b"-1", b"0-0"]),
        array(vec![
            bulk(b"0-0"),
            array(vec![entry(b"1-0", b"v")]),
            array(vec![])
        ])
    );
    assert_eq!(
        c.call(&[
            b"XAUTOCLAIM",
            b"s",
            b"g",
            b"d",
            b"-9223372036854775808",
            b"0-0",
        ]),
        array(vec![
            bulk(b"0-0"),
            array(vec![entry(b"1-0", b"v")]),
            array(vec![])
        ])
    );

    // XCLAIM accepts the same signed minimum idle but rejects non-canonical text.
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"e", b"-1", b"1-0"]),
        array(vec![entry(b"1-0", b"v")])
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"e", b"-9223372036854775808", b"1-0"]),
        array(vec![entry(b"1-0", b"v")])
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"e", b"010", b"1-0"]),
        Reply::Error(b"ERR Invalid min-idle-time argument for XCLAIM".to_vec())
    );
}

#[test]
fn xclaim_option_errors_use_redis_text() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert!(matches!(
        c.call(&[b"XADD", b"s", b"1-0", b"f", b"v"]),
        Reply::Bulk(Some(_))
    ));
    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]), ok());
    assert!(matches!(
        c.call(&[b"XREADGROUP", b"GROUP", b"g", b"r", b"STREAMS", b"s", b">"]),
        Reply::Array(Some(_))
    ));

    let option_error = |option: &str| {
        Reply::Error(format!("ERR Invalid {option} option argument for XCLAIM").into_bytes())
    };
    for (option, value) in [("IDLE", b"abc".as_slice()), ("IDLE", b"010")] {
        assert_eq!(
            c.call(&[
                b"XCLAIM",
                b"s",
                b"g",
                b"c",
                b"0",
                b"1-0",
                option.as_bytes(),
                value,
            ]),
            option_error(option)
        );
    }
    for (option, value) in [("TIME", b"abc".as_slice()), ("TIME", b"010")] {
        assert_eq!(
            c.call(&[
                b"XCLAIM",
                b"s",
                b"g",
                b"c",
                b"0",
                b"1-0",
                option.as_bytes(),
                value,
            ]),
            option_error(option)
        );
    }
    for (option, value) in [("RETRYCOUNT", b"abc".as_slice()), ("RETRYCOUNT", b"010")] {
        assert_eq!(
            c.call(&[
                b"XCLAIM",
                b"s",
                b"g",
                b"c",
                b"0",
                b"1-0",
                option.as_bytes(),
                value,
            ]),
            option_error(option)
        );
    }
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"1-0", b"IDLE", b"-1"]),
        array(vec![entry(b"1-0", b"v")])
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"1-0", b"TIME", b"-1"]),
        array(vec![entry(b"1-0", b"v")])
    );
    assert_eq!(
        c.call(&[
            b"XCLAIM",
            b"s",
            b"g",
            b"c",
            b"0",
            b"1-0",
            b"RETRYCOUNT",
            b"-1"
        ]),
        array(vec![entry(b"1-0", b"v")])
    );

    assert_eq!(
        c.call(&[b"XSETID", b"s", b"5-0", b"ENTRIESADDED", b"-1"]),
        Reply::Error(b"ERR entries_added must be positive".to_vec())
    );
    assert_eq!(
        c.call(&[b"XSETID", b"s", b"5-0", b"ENTRIESADDED", b"010"]),
        Reply::Error(b"ERR value is not an integer or out of range".to_vec())
    );
    assert_eq!(
        c.call(&[b"XSETID", b"s", b"5-0", b"ENTRIESADDED", b"10"]),
        ok()
    );
}

#[test]
fn xclaim_negative_options_keep_redis_pending_state() {
    fn pending(c: &mut Client) -> (i64, i64) {
        let Reply::Array(Some(rows)) = c.call(&[b"XPENDING", b"s", b"g", b"-", b"+", b"1"]) else {
            panic!("XPENDING must return an array")
        };
        let Reply::Array(Some(fields)) = &rows[0] else {
            panic!("XPENDING entry must be an array")
        };
        match (&fields[2], &fields[3]) {
            (Reply::Integer(idle), Reply::Integer(deliveries)) => (*idle, *deliveries),
            _ => panic!("XPENDING fields must be integers"),
        }
    }

    let server = Server::start();
    let mut c = Client::new(&server);
    assert!(matches!(
        c.call(&[b"XADD", b"s", b"1-0", b"f", b"v"]),
        Reply::Bulk(Some(_))
    ));
    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]), ok());
    assert!(matches!(
        c.call(&[b"XREADGROUP", b"GROUP", b"g", b"r", b"STREAMS", b"s", b">"]),
        Reply::Array(Some(_))
    ));
    assert_eq!(pending(&mut c).1, 1);

    // A negative retry count is "not given": the claim still increments.
    assert!(matches!(
        c.call(&[
            b"XCLAIM",
            b"s",
            b"g",
            b"c",
            b"0",
            b"1-0",
            b"RETRYCOUNT",
            b"-1"
        ]),
        Reply::Array(Some(_))
    ));
    assert_eq!(pending(&mut c).1, 2);
    assert!(matches!(
        c.call(&[
            b"XCLAIM",
            b"s",
            b"g",
            b"c",
            b"0",
            b"1-0",
            b"RETRYCOUNT",
            b"7"
        ]),
        Reply::Array(Some(_))
    ));
    assert_eq!(pending(&mut c).1, 7);
    // A later negative retry count resets the override to "not given".
    assert!(matches!(
        c.call(&[
            b"XCLAIM",
            b"s",
            b"g",
            b"c",
            b"0",
            b"1-0",
            b"RETRYCOUNT",
            b"5",
            b"RETRYCOUNT",
            b"-1",
        ]),
        Reply::Array(Some(_))
    ));
    assert_eq!(pending(&mut c).1, 8);

    // Negative or oversized delivery times clamp to now, so idle stays small.
    assert!(matches!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"1-0", b"TIME", b"-1"]),
        Reply::Array(Some(_))
    ));
    assert!(pending(&mut c).0 < 5_000);
    assert!(matches!(
        c.call(&[
            b"XCLAIM",
            b"s",
            b"g",
            b"c",
            b"0",
            b"1-0",
            b"IDLE",
            b"2000000000000"
        ]),
        Reply::Array(Some(_))
    ));
    assert!(pending(&mut c).0 < 5_000);
    assert!(matches!(
        c.call(&[
            b"XCLAIM",
            b"s",
            b"g",
            b"c",
            b"0",
            b"1-0",
            b"IDLE",
            b"9223372036854775807",
        ]),
        Reply::Array(Some(_))
    ));
    assert!(pending(&mut c).0 < 5_000);

    // Remaining integer boundaries for XSETID.
    let positive = Reply::Error(b"ERR entries_added must be positive".to_vec());
    assert_eq!(
        c.call(&[
            b"XSETID",
            b"s",
            b"5-0",
            b"ENTRIESADDED",
            b"-9223372036854775808"
        ]),
        positive
    );
    assert_eq!(
        c.call(&[
            b"XSETID",
            b"s",
            b"5-0",
            b"ENTRIESADDED",
            b"9223372036854775808"
        ]),
        Reply::Error(b"ERR value is not an integer or out of range".to_vec())
    );
}

#[test]
fn xclaim_resolves_key_and_group_before_parsing() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert!(matches!(
        c.call(&[b"XADD", b"s", b"1-0", b"f", b"v"]),
        Reply::Bulk(Some(_))
    ));
    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]), ok());
    assert!(matches!(
        c.call(&[b"XREADGROUP", b"GROUP", b"g", b"r", b"STREAMS", b"s", b">"]),
        Reply::Array(Some(_))
    ));
    assert_eq!(c.call(&[b"SET", b"str", b"v"]), ok());

    let nogroup = || Reply::Error(b"NOGROUP No such key 's' or consumer group 'nogroup'".to_vec());
    assert_eq!(
        c.call(&[b"XCLAIM", b"nokey", b"g", b"c", b"0", b"bad"]),
        Reply::Error(b"NOGROUP No such key 'nokey' or consumer group 'g'".to_vec())
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"nogroup", b"c", b"abc", b"1-0"]),
        nogroup()
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"nogroup", b"c", b"0", b"1-0", b"IDLE", b"abc"]),
        nogroup()
    );

    let wrong_type = || {
        Reply::Error(b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec())
    };
    assert_eq!(
        c.call(&[b"XCLAIM", b"str", b"g", b"c", b"0", b"bad"]),
        wrong_type()
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"str", b"g", b"c", b"abc", b"1-0"]),
        wrong_type()
    );

    let unrecognized = |token: &str| {
        Reply::Error(format!("ERR Unrecognized XCLAIM option '{token}'").into_bytes())
    };
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"bad"]),
        unrecognized("bad")
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"1-0", b"BOGUS"]),
        unrecognized("BOGUS")
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"1-0", b"IDLE"]),
        unrecognized("IDLE")
    );
    // Control characters are sanitized and NUL truncates, so one command can
    // never inject a second reply frame.
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"1-0", b"BAD\r\n+X"]),
        unrecognized("BAD  +X")
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"1-0", b"BAD\0MORE"]),
        unrecognized("BAD")
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"1-0", b"LASTID", b"bad"]),
        Reply::Error(b"ERR Invalid stream ID specified as stream command argument".to_vec())
    );

    // With no IDs, XCLAIM claims nothing but still validates its options.
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"FORCE"]),
        array(vec![])
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"IDLE", b"5"]),
        array(vec![])
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"IDLE", b"abc"]),
        Reply::Error(b"ERR Invalid IDLE option argument for XCLAIM".to_vec())
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"1-0", b"FORCE"]),
        array(vec![entry(b"1-0", b"v")])
    );
}

#[test]
fn stream_arity_and_xgroup_precedence_match_redis() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let arity = |name: &str| {
        Reply::Error(format!("ERR wrong number of arguments for '{name}' command").into_bytes())
    };

    assert_eq!(c.call(&[b"XACK"]), arity("xack"));
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"s"]),
        arity("xgroup|create")
    );
    assert_eq!(c.call(&[b"XINFO", b"STREAM"]), arity("xinfo|stream"));
    assert_eq!(
        c.call(&[b"XGROUP", b"BOGUS", b"x"]),
        Reply::Error(b"ERR unknown subcommand 'BOGUS'. Try XGROUP HELP.".to_vec())
    );
    assert_eq!(
        c.call(&[b"XINFO", b"BOGUS", b"x"]),
        Reply::Error(b"ERR unknown subcommand 'BOGUS'. Try XINFO HELP.".to_vec())
    );
    // The echoed token stops at a NUL, while the match itself stays exact.
    assert_eq!(
        c.call(&[b"XINFO", b"STREAM\x00x", b"s"]),
        Reply::Error(b"ERR unknown subcommand 'STREAM'. Try XINFO HELP.".to_vec())
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"BOGUS\x00x", b"y"]),
        Reply::Error(b"ERR unknown subcommand 'BOGUS'. Try XGROUP HELP.".to_vec())
    );

    let requires_key = || {
        Reply::Error(b"ERR The XGROUP subcommand requires the key to exist. Note that for CREATE you may want to use the MKSTREAM option to create an empty stream automatically.".to_vec())
    };
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"nokey", b"g", b"0"]),
        requires_key()
    );
    // The key check precedes ID parsing.
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"nokey", b"g", b"abc"]),
        requires_key()
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"nokey", b"g", b"abc", b"MKSTREAM"]),
        Reply::Error(b"ERR Invalid stream ID specified as stream command argument".to_vec())
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"nokey", b"g", b"0", b"BOGUS"]),
        Reply::Error(
            b"ERR unknown subcommand or wrong number of arguments for 'CREATE'. Try XGROUP HELP."
                .to_vec()
        )
    );

    assert_eq!(c.call(&[b"SET", b"wrong", b"x"]), ok());
    let wrong_type = || {
        Reply::Error(b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec())
    };
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"wrong", b"g", b"0"]),
        wrong_type()
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"wrong", b"g", b"abc"]),
        wrong_type()
    );
}

#[test]
fn xclaim_option_names_are_c_strings() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert!(matches!(
        c.call(&[b"XADD", b"s", b"1-0", b"f", b"v"]),
        Reply::Bulk(Some(_))
    ));
    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]), ok());
    assert!(matches!(
        c.call(&[b"XREADGROUP", b"GROUP", b"g", b"r", b"STREAMS", b"s", b">"]),
        Reply::Array(Some(_))
    ));
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"1-0", b"JUSTID\x00x"]),
        array(vec![bulk(b"1-0")])
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"2-0", b"FORCE\x00x"]),
        array(vec![])
    );
    assert_eq!(
        c.call(&[b"XCLAIM", b"s", b"g", b"c", b"0", b"2-0", b"FORCE"]),
        array(vec![])
    );
}

#[test]
fn stream_group_texts_name_the_group_and_xinfo_stream_shapes() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert!(matches!(
        c.call(&[b"XADD", b"s", b"1-0", b"f", b"v"]),
        Reply::Bulk(Some(_))
    ));
    assert_eq!(c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]), ok());

    let missing_group =
        || Reply::Error(b"NOGROUP No such consumer group 'nogrp' for key name 's'".to_vec());
    assert_eq!(
        c.call(&[b"XGROUP", b"SETID", b"s", b"nogrp", b"0"]),
        missing_group()
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATECONSUMER", b"s", b"nogrp", b"c"]),
        missing_group()
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"DELCONSUMER", b"s", b"nogrp", b"c"]),
        missing_group()
    );
    assert_eq!(
        c.call(&[b"XINFO", b"CONSUMERS", b"s", b"nogrp"]),
        missing_group()
    );
    assert_eq!(
        c.call(&[b"XPENDING", b"s", b"nogrp"]),
        Reply::Error(b"NOGROUP No such key 's' or consumer group 'nogrp'".to_vec())
    );

    let shape = |token: &str| {
        Reply::Error(
            format!(
                "ERR unknown subcommand or wrong number of arguments for '{token}'. Try XINFO HELP."
            )
            .into_bytes(),
        )
    };
    assert_eq!(
        c.call(&[b"XINFO", b"STREAM", b"s", b"COUNT", b"1"]),
        shape("STREAM")
    );
    assert_eq!(
        c.call(&[b"XINFO", b"stream", b"s", b"count", b"1"]),
        shape("stream")
    );
    assert_eq!(
        c.call(&[b"XINFO", b"STREAM", b"s", b"FULL", b"COUNT", b"1", b"x"]),
        shape("STREAM")
    );
    assert_eq!(
        c.call(&[b"XINFO", b"STREAM", b"s", b"FULL", b"BAD"]),
        shape("STREAM")
    );
    assert_eq!(
        c.call(&[b"XINFO", b"STREAM", b"s", b"COUNT"]),
        shape("STREAM")
    );

    // The key and type are checked before the shape.
    assert_eq!(
        c.call(&[b"XINFO", b"STREAM", b"missing", b"COUNT", b"1"]),
        Reply::Error(b"ERR no such key".to_vec())
    );
    assert_eq!(
        c.call(&[b"XINFO", b"STREAM", b"missing", b"FULL", b"COUNT", b"abc"]),
        Reply::Error(b"ERR no such key".to_vec())
    );
    assert_eq!(c.call(&[b"SET", b"str", b"x"]), ok());
    assert_eq!(
        c.call(&[b"XINFO", b"STREAM", b"str", b"FULL", b"BAD"]),
        Reply::Error(b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec())
    );

    // SETID resolves the group before parsing the ID; CREATE parses first.
    assert_eq!(
        c.call(&[b"XGROUP", b"SETID", b"s", b"nogrp", b"badid"]),
        missing_group()
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"SETID", b"s", b"g", b"badid"]),
        Reply::Error(b"ERR Invalid stream ID specified as stream command argument".to_vec())
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"badid"]),
        Reply::Error(b"ERR Invalid stream ID specified as stream command argument".to_vec())
    );
    assert_eq!(
        c.call(&[
            b"XGROUP",
            b"CREATE",
            b"absent",
            b"g2",
            b"badid",
            b"MKSTREAM"
        ]),
        Reply::Error(b"ERR Invalid stream ID specified as stream command argument".to_vec())
    );

    // Non-UTF-8 names are echoed as raw bytes, and NUL-suffixed subcommands are unknown.
    assert_eq!(
        c.call(&[b"XGROUP", b"SETID", b"s", b"no\xffgrp", b"0"]),
        Reply::Error(b"NOGROUP No such consumer group 'no\xffgrp' for key name 's'".to_vec())
    );
    assert_eq!(
        c.call(&[b"XINFO", b"stream\x00", b"s", b"COUNT", b"1"]),
        Reply::Error(b"ERR unknown subcommand 'stream'. Try XINFO HELP.".to_vec())
    );
}

#[test]
fn xinfo_stream_count_zero_is_unlimited_and_negative_uses_the_default() {
    let server = Server::start();
    let mut c = Client::new(&server);
    for index in 1..=11 {
        let id = format!("{index}-0");
        assert!(matches!(
            c.call(&[b"XADD", b"big", id.as_bytes(), b"f", b"v"]),
            Reply::Bulk(Some(_))
        ));
    }

    for count in [b"-1".as_slice(), b"-100", b"-9223372036854775808"] {
        let full = c.call(&[b"XINFO", b"STREAM", b"big", b"FULL", b"COUNT", count]);
        assert_eq!(
            rows(field(&full, b"entries")).len(),
            10,
            "{count:?} must fall back to the default count"
        );
    }
    for count in [b"0".as_slice(), b"9223372036854775807"] {
        let full = c.call(&[b"XINFO", b"STREAM", b"big", b"FULL", b"COUNT", count]);
        assert_eq!(rows(field(&full, b"entries")).len(), 11, "{count:?}");
    }
    assert_eq!(
        c.call(&[
            b"XINFO",
            b"STREAM",
            b"big",
            b"FULL",
            b"COUNT",
            b"9223372036854775808",
        ]),
        Reply::Error(b"ERR value is not an integer or out of range".to_vec())
    );
}

fn lines(values: &[&str]) -> Reply {
    array(
        values
            .iter()
            .map(|value| Reply::Simple(value.as_bytes().to_vec()))
            .collect(),
    )
}

#[test]
fn stream_help_lists_supported_syntax_without_a_key() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let xgroup = lines(&[
        "XGROUP HELP",
        "XGROUP CREATE <key> <group> <id|$> [MKSTREAM] [ENTRIESREAD <n>]",
        "XGROUP SETID <key> <group> <id|$> [ENTRIESREAD <n>]",
        "XGROUP DESTROY <key> <group>",
        "XGROUP CREATECONSUMER <key> <group> <consumer>",
        "XGROUP DELCONSUMER <key> <group> <consumer>",
    ]);
    let xinfo = lines(&[
        "XINFO HELP",
        "XINFO STREAM <key> [FULL [COUNT <count>]]",
        "XINFO GROUPS <key>",
        "XINFO CONSUMERS <key> <group>",
    ]);
    assert_eq!(c.call(&[b"XGROUP", b"HELP"]), xgroup);
    assert_eq!(c.call(&[b"xinfo", b"help"]), xinfo);
    for (parent, name) in [("XGROUP", "xgroup|help"), ("XINFO", "xinfo|help")] {
        let Reply::Array(Some(entries)) = c.call(&[b"COMMAND", b"INFO", name.as_bytes()]) else {
            panic!("expected command metadata for {name}");
        };
        let [Reply::Array(Some(metadata))] = entries.as_slice() else {
            panic!("missing command metadata for {name}");
        };
        assert_eq!(metadata[0], bulk(name.as_bytes()));
        assert_eq!(metadata[1], integer(2));
        assert_eq!(metadata[3..6], [integer(0), integer(0), integer(0)]);
        let extra_argument = [parent.as_bytes(), b"HELP", b"extra"];
        let wrong_arity = Reply::Error(
            format!("ERR wrong number of arguments for '{name}' command").into_bytes(),
        );
        assert_eq!(c.call(&extra_argument), wrong_arity);
        assert_eq!(c.call(&[b"MULTI"]), ok());
        assert_eq!(c.call(&extra_argument), wrong_arity);
        assert_eq!(
            c.call(&[b"EXEC"]),
            Reply::Error(b"EXECABORT Transaction discarded because of previous errors.".to_vec())
        );
    }
    assert_eq!(c.call(&[b"DBSIZE"]), integer(0));

    assert_eq!(c.call(&[b"MULTI"]), ok());
    assert_eq!(c.call(&[b"XGROUP", b"HELP"]), queued());
    assert_eq!(c.call(&[b"XINFO", b"HELP"]), queued());
    assert_eq!(c.call(&[b"EXEC"]), array(vec![xgroup, xinfo]));
}

#[test]
fn stream_help_works_on_a_read_only_replica() {
    let primary = Server::start();
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &primary.port.to_string()]);
    let mut c = Client::new(&replica);
    for parent in [b"XGROUP".as_slice(), b"XINFO"] {
        assert!(matches!(c.call(&[parent, b"HELP"]), Reply::Array(Some(_))));
    }
}

#[test]
fn xgroup_destroy_requires_existing_stream_key() {
    let server = Server::start();
    let mut c = Client::new(&server);

    assert_eq!(
        c.call(&[b"XGROUP", b"DESTROY", b"nokey", b"g"]),
        Reply::Error(
            b"ERR The XGROUP subcommand requires the key to exist. Note that for CREATE you may want to use the MKSTREAM option to create an empty stream automatically."
                .to_vec()
        )
    );
    assert_eq!(c.call(&[b"EXISTS", b"nokey"]), integer(0));

    assert_eq!(
        c.call(&[b"XGROUP", b"CREATE", b"s", b"g", b"0", b"MKSTREAM"]),
        ok()
    );
    assert_eq!(
        c.call(&[b"XGROUP", b"DESTROY", b"s", b"missing"]),
        integer(0)
    );
    assert_eq!(c.call(&[b"XGROUP", b"DESTROY", b"s", b"g"]), integer(1));
    assert_eq!(c.call(&[b"XGROUP", b"DESTROY", b"s", b"g"]), integer(0));
    assert_eq!(c.call(&[b"EXISTS", b"s"]), integer(1));

    assert_eq!(c.call(&[b"SET", b"str", b"v"]), ok());
    assert_eq!(
        c.call(&[b"XGROUP", b"DESTROY", b"str", b"g"]),
        Reply::Error(b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec())
    );
}
