#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
mod client;
mod common;

use client::{array, integer, ok, queued, Client, Reply};
use std::time::{Duration, Instant};

fn bulk(value: &[u8]) -> Reply {
    Reply::Bulk(Some(value.to_vec()))
}

fn error(value: &[u8]) -> Reply {
    Reply::Error(value.to_vec())
}

fn nil() -> Reply {
    Reply::Bulk(None)
}

fn eventually(mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < until, "timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs `command` while `watcher` watches its key. Returns the reply, and
/// whether the watcher's transaction failed because of it.
fn call_watched(client: &mut Client, watcher: &mut Client, command: &[&[u8]]) -> (Reply, bool) {
    assert_eq!(watcher.call(&[b"WATCH", command[1]]), ok());
    let reply = client.call(command);
    assert_eq!(watcher.call(&[b"MULTI"]), ok());
    assert_eq!(watcher.call(&[b"PING"]), queued());
    (reply, watcher.call(&[b"EXEC"]) == Reply::Array(None))
}

#[test]
fn vector_create_query_update_remove_and_errors_match_redis() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"VCARD", b"missing"]), integer(0));
    assert_eq!(
        c.call(&[b"VDIM", b"missing"]),
        error(b"ERR key does not exist")
    );
    assert_eq!(c.call(&[b"VEMB", b"missing", b"a"]), Reply::Array(None));
    assert_eq!(c.call(&[b"VREM", b"missing", b"a"]), integer(0));
    assert_eq!(
        c.call(&[b"VSIM", b"missing", b"ELE", b"a", b"TRUTH"]),
        array(vec![])
    );
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"TYPE", b"v"]),
        Reply::Simple(b"vectorset".to_vec())
    );
    assert_eq!(c.call(&[b"VCARD", b"v"]), integer(1));
    assert_eq!(c.call(&[b"VDIM", b"v"]), integer(2));
    assert_eq!(
        c.call(&[b"VEMB", b"v", b"a"]),
        array(vec![bulk(b"1"), bulk(b"0")])
    );
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"0", b"1", b"b"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"-1", b"0", b"c"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a"]),
        integer(0)
    );
    assert_eq!(
        c.call(&[b"VSIM", b"v", b"ELE", b"a", b"WITHSCORES", b"TRUTH"]),
        array(vec![
            bulk(b"a"),
            bulk(b"1"),
            bulk(b"b"),
            bulk(b"0.5"),
            bulk(b"c"),
            bulk(b"0")
        ])
    );
    assert_eq!(
        c.call(&[b"VSIM", b"v", b"ELE", b"absent", b"TRUTH"]),
        error(b"ERR element not found in set")
    );
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"3", b"1", b"0", b"0", b"d"]),
        error(b"ERR Vector dimension mismatch - got 3 but set has 2")
    );
    assert_eq!(c.call(&[b"VCARD", b"v"]), integer(3));
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"nan", b"0", b"d"]),
        error(b"ERR invalid vector specification")
    );
    assert_eq!(c.call(&[b"VREM", b"v", b"a"]), integer(1));
    assert_eq!(c.call(&[b"VREM", b"v", b"a"]), integer(0));
    assert_eq!(c.call(&[b"SET", b"s", b"x"]), ok());
    let commands: &[&[&[u8]]] = &[
        &[b"VCARD".as_slice(), b"s"],
        &[b"VDIM", b"s"],
        &[b"VEMB", b"s", b"a"],
        &[b"VREM", b"s", b"a"],
        &[b"VSIM", b"s", b"ELE", b"a", b"TRUTH"],
        &[b"VADD", b"s", b"VALUES", b"2", b"1", b"0", b"a"],
    ];
    for cmd in commands {
        assert_eq!(
            c.call(cmd),
            error(b"WRONGTYPE Operation against a key holding the wrong kind of value")
        );
    }
}

#[test]
fn binary_fp32_and_rejected_options_are_explicit() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    let fp32 = [1f32.to_le_bytes(), 0f32.to_le_bytes()].concat();
    assert_eq!(
        c.call(&[b"VADD", b"raw", b"FP32", &fp32, b"a\0", b"NOQUANT"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"VEMB", b"raw", b"a\0"]),
        array(vec![bulk(b"1"), bulk(b"0")])
    );
    assert_eq!(
        c.call(&[b"VEMB", b"raw", b"a\0", b"RAW"]),
        array(vec![
            Reply::Simple(b"f32".to_vec()),
            bulk(&fp32),
            bulk(b"1")
        ])
    );
    assert_eq!(
        c.call(&[b"VADD", b"raw", b"FP32", b"bad", b"b", b"NOQUANT"]),
        error(b"ERR invalid vector specification")
    );
    assert_eq!(
        c.call(&[b"VADD", b"raw", b"VALUES", b"2", b"0", b"1", b"b"]),
        error(b"ERR asked quantization mismatch with existing vector set")
    );
    assert_eq!(
        c.call(&[b"VSIM", b"raw", b"FP32", &fp32, b"WITHSCORES", b"TRUTH"]),
        array(vec![bulk(b"a\0"), bulk(b"1")])
    );
    assert_eq!(
        c.call(&[b"VSIM", b"raw", b"ELE", b"a\0"]),
        error(b"ERR approximate vector search is not supported; use TRUTH")
    );
    assert_eq!(
        c.call(&[b"VSIM", b"raw", b"ELE", b"a\0", b"FILTER", b"x", b"TRUTH"]),
        error(b"ERR unsupported VSIM option")
    );
    assert_eq!(
        c.call(&[b"VADD", b"raw", b"VALUES", b"2", b"0", b"1", b"b", b"SETATTR", b"{}"]),
        error(b"ERR unsupported VADD option")
    );
    assert_eq!(c.call(&[b"VCARD", b"raw"]), integer(1));
}

#[test]
fn noquant_truth_search_scores_and_raw_q8_encoding_match_reference() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"VADD", b"n", b"VALUES", b"2", b"1", b"1", b"a", b"NOQUANT"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"VADD", b"n", b"VALUES", b"2", b"0", b"1", b"b", b"NOQUANT"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"VSIM", b"n", b"ELE", b"a", b"WITHSCORES", b"TRUTH"]),
        array(vec![
            bulk(b"a"),
            bulk(b"1"),
            bulk(b"b"),
            bulk(b"0.8535534143447876")
        ])
    );
    assert_eq!(
        c.call(&[b"VADD", b"q", b"VALUES", b"2", b"1", b"0", b"a"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"VEMB", b"q", b"a", b"RAW"]),
        array(vec![
            Reply::Simple(b"int8".to_vec()),
            bulk(&[127, 0]),
            bulk(b"1"),
            bulk(b"1")
        ])
    );
    assert_eq!(c.call(&[b"VREM", b"n", b"a"]), integer(1));
    assert_eq!(c.call(&[b"VREM", b"n", b"b"]), integer(1));
    assert_eq!(c.call(&[b"TYPE", b"n"]), Reply::Simple(b"none".to_vec()));
}

#[test]
fn vectors_participate_in_copy_ttl_watch_and_transactions() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    let mut watcher = Client::new(&server);
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"PEXPIRE", b"v", b"30000"]), integer(1));
    assert_eq!(c.call(&[b"COPY", b"v", b"copy"]), integer(1));
    assert_eq!(
        c.call(&[b"TYPE", b"copy"]),
        Reply::Simple(b"vectorset".to_vec())
    );
    assert_eq!(
        c.call(&[b"VEMB", b"copy", b"a"]),
        array(vec![bulk(b"1"), bulk(b"0")])
    );
    assert_eq!(watcher.call(&[b"WATCH", b"v"]), ok());
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"0", b"1", b"b"]),
        integer(1)
    );
    assert_eq!(watcher.call(&[b"MULTI"]), ok());
    assert_eq!(watcher.call(&[b"VCARD", b"v"]), queued());
    assert_eq!(watcher.call(&[b"EXEC"]), Reply::Array(None));
    assert_eq!(c.call(&[b"MULTI"]), ok());
    assert_eq!(c.call(&[b"VREM", b"v", b"b"]), queued());
    assert_eq!(c.call(&[b"VCARD", b"v"]), queued());
    assert_eq!(c.call(&[b"EXEC"]), array(vec![integer(1), integer(1)]));
    let Reply::Integer(ttl) = c.call(&[b"PTTL", b"v"]) else {
        panic!("expected TTL")
    };
    assert!((0..=30000).contains(&ttl));
    assert_eq!(c.call(&[b"DEL", b"copy"]), integer(1));
    assert_eq!(c.call(&[b"PEXPIRE", b"v", b"0"]), integer(1));
    assert_eq!(c.call(&[b"TYPE", b"v"]), Reply::Simple(b"none".to_vec()));
}

#[test]
fn noeviction_rolls_back_vector_growth_and_watch_state() {
    let server =
        common::Server::start_with(&["--maxmemory", "240", "--maxmemory-policy", "noeviction"]);
    let mut c = Client::new(&server);
    let mut watcher = Client::new(&server);
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a"]),
        integer(1)
    );
    assert_eq!(watcher.call(&[b"WATCH", b"v"]), ok());
    let huge = vec![b'x'; 180];
    assert!(
        matches!(c.call(&[b"VADD", b"v", b"VALUES", b"2", b"0", b"1", &huge]), Reply::Error(e) if e.starts_with(b"OOM "))
    );
    assert_eq!(c.call(&[b"VCARD", b"v"]), integer(1));
    assert_eq!(watcher.call(&[b"MULTI"]), ok());
    assert_eq!(watcher.call(&[b"VCARD", b"v"]), queued());
    assert_eq!(watcher.call(&[b"EXEC"]), array(vec![integer(1)]));
}

#[test]
fn vectors_survive_snapshot_aof_rewrite_and_replication() {
    for mode in ["--snapshot", "--appendonly"] {
        let path = common::temp_path(
            "reru-vector",
            if mode == "--snapshot" {
                ".snap"
            } else {
                ".aof"
            },
        );
        let filename = path.to_str().unwrap();
        {
            let primary = common::Server::start_with(&[mode, filename]);
            let mut c = Client::new(&primary);
            assert_eq!(
                c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a\0"]),
                integer(1)
            );
            assert_eq!(
                c.call(&[b"VADD", b"v", b"VALUES", b"2", b"0", b"1", b"b"]),
                integer(1)
            );
            assert_eq!(c.call(&[b"PEXPIRE", b"v", b"30000"]), integer(1));
            assert_eq!(
                c.call(&[b"VADD", b"precise", b"VALUES", b"2", b"1", b"0", b"a", b"NOQUANT"]),
                integer(1)
            );
            let port = primary.port.to_string();
            let replica = common::Server::start_with(&["--replicaof", "127.0.0.1", &port]);
            let mut rc = Client::new(&replica);
            let until = Instant::now() + Duration::from_secs(3);
            while rc.call(&[b"VCARD", b"v"]) != integer(2) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(rc.call(&[b"VCARD", b"v"]), integer(2));
            assert_eq!(rc.call(&[b"VCARD", b"precise"]), integer(1));
            assert_eq!(c.call(&[b"VREM", b"v", b"b"]), integer(1));
            let until = Instant::now() + Duration::from_secs(3);
            while rc.call(&[b"VCARD", b"v"]) != integer(1) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                rc.call(&[b"VEMB", b"v", b"a\0"]),
                array(vec![bulk(b"1"), bulk(b"0")])
            );
            if mode == "--appendonly" {
                assert_eq!(
                    c.call(&[b"BGREWRITEAOF"]),
                    Reply::Simple(b"Background append only file rewriting started".to_vec())
                );
                let until = Instant::now() + Duration::from_secs(5);
                loop {
                    let Reply::Bulk(Some(info)) = c.call(&[b"INFO", b"persistence"]) else {
                        panic!("missing INFO")
                    };
                    if info
                        .windows(b"aof_rewrites:1\r\n".len())
                        .any(|s| s == b"aof_rewrites:1\r\n")
                    {
                        break;
                    }
                    assert!(Instant::now() < until, "AOF rewrite did not finish");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        {
            let server = common::Server::start_with(&[mode, filename]);
            let mut c = Client::new(&server);
            assert_eq!(c.call(&[b"VCARD", b"v"]), integer(1));
            assert_eq!(c.call(&[b"VDIM", b"v"]), integer(2));
            assert_eq!(c.call(&[b"VDIM", b"precise"]), integer(2));
            assert_eq!(
                c.call(&[b"VADD", b"precise", b"VALUES", b"2", b"0", b"1", b"b"]),
                error(b"ERR asked quantization mismatch with existing vector set")
            );
            assert_eq!(
                c.call(&[b"VADD", b"precise", b"VALUES", b"2", b"0", b"1", b"b", b"NOQUANT"]),
                integer(1)
            );
            assert_eq!(
                c.call(&[b"VEMB", b"v", b"a\0"]),
                array(vec![bulk(b"1"), bulk(b"0")])
            );
            let Reply::Integer(ttl) = c.call(&[b"PTTL", b"v"]) else {
                panic!("expected TTL")
            };
            assert!((0..=30000).contains(&ttl));
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn redis_rdb_export_rejects_vectors_explicitly() {
    let dir = common::temp_path("reru-vector-rdb", "");
    std::fs::create_dir(&dir).unwrap();
    let server =
        common::Server::start_with(&["--dir", dir.to_str().unwrap(), "--dbfilename", "vector.rdb"]);
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a"]),
        integer(1)
    );
    assert!(
        matches!(c.call(&[b"SAVE"]), Reply::Error(e) if e.windows(b"vector sets".len()).any(|s| s == b"vector sets"))
    );
    assert!(
        matches!(c.call(&[b"BGSAVE"]), Reply::Error(e) if e.windows(b"vector sets".len()).any(|s| s == b"vector sets"))
    );
    assert!(
        matches!(c.call(&[b"DUMP", b"v"]), Reply::Error(e) if e.windows(b"vector sets".len()).any(|s| s == b"vector sets"))
    );
    assert!(!dir.join("vector.rdb").exists());
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn attributes_are_stored_as_given_and_removed_by_an_empty_string() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"a\0", b"{}"]), integer(0));
    assert_eq!(c.call(&[b"VGETATTR", b"v", b"a\0"]), nil());
    assert_eq!(c.call(&[b"EXISTS", b"v"]), integer(0));
    for member in [b"a\0".as_slice(), b"b"] {
        assert_eq!(
            c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", member]),
            integer(1)
        );
        assert_eq!(c.call(&[b"VGETATTR", b"v", member]), nil());
    }
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"missing", b"{}"]), integer(0));
    assert_eq!(c.call(&[b"VGETATTR", b"v", b"missing"]), nil());
    assert_eq!(c.call(&[b"VCARD", b"v"]), integer(2));
    // Redis does not check the JSON either.
    for text in [
        br#"{"year":1999}"#.as_slice(),
        b"not json",
        br#"{"year":"#,
        b"12",
        b"\0\x01\r\n\xff",
    ] {
        assert_eq!(c.call(&[b"VSETATTR", b"v", b"a\0", text]), integer(1));
        assert_eq!(c.call(&[b"VGETATTR", b"v", b"a\0"]), bulk(text));
        assert_eq!(c.call(&[b"VGETATTR", b"v", b"b"]), nil());
    }
    // The second round has nothing to remove and still replies 1.
    for _ in 0..2 {
        assert_eq!(c.call(&[b"vsetattr", b"v", b"a\0", b""]), integer(1));
        assert_eq!(c.call(&[b"vgetattr", b"v", b"a\0"]), nil());
    }
}

#[test]
fn attribute_commands_reject_wrong_types_and_wrong_arity() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"SET", b"s", b"x"]), ok());
    for command in [
        &[b"VSETATTR".as_slice(), b"s", b"a", b"{}"][..],
        &[b"VGETATTR", b"s", b"a"],
    ] {
        assert_eq!(
            c.call(command),
            error(b"WRONGTYPE Operation against a key holding the wrong kind of value")
        );
    }
    for command in [
        &[b"VSETATTR".as_slice(), b"v", b"a"][..],
        &[b"VSETATTR", b"v", b"a", b"{}", b"more"],
        &[b"VGETATTR", b"v"],
        &[b"VGETATTR", b"v", b"a", b"more"],
    ] {
        let name = String::from_utf8_lossy(command[0]);
        let expected = format!("ERR wrong number of arguments for '{name}' command");
        assert_eq!(c.call(command), error(expected.as_bytes()));
        assert_eq!(c.call(&[b"MULTI"]), ok());
        assert!(matches!(c.call(command), Reply::Error(_)));
        assert_eq!(
            c.call(&[b"EXEC"]),
            error(b"EXECABORT Transaction discarded because of previous errors.")
        );
    }
}

#[test]
fn attributes_follow_vadd_vrem_rename_and_copy() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    let add = |c: &mut Client, key: &[u8], x: &[u8], y: &[u8]| {
        c.call(&[b"VADD", key, b"VALUES", b"2", x, y, b"a"])
    };
    assert_eq!(add(&mut c, b"v", b"1", b"0"), integer(1));
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"a", b"one"]), integer(1));
    assert_eq!(add(&mut c, b"v", b"0", b"1"), integer(0));
    assert_eq!(
        c.call(&[b"VEMB", b"v", b"a"]),
        array(vec![bulk(b"0"), bulk(b"1")])
    );
    assert_eq!(c.call(&[b"VGETATTR", b"v", b"a"]), bulk(b"one"));

    assert_eq!(c.call(&[b"RENAME", b"v", b"renamed"]), ok());
    assert_eq!(c.call(&[b"VGETATTR", b"v", b"a"]), nil());
    assert_eq!(c.call(&[b"COPY", b"renamed", b"copy"]), integer(1));
    assert_eq!(c.call(&[b"VGETATTR", b"copy", b"a"]), bulk(b"one"));
    assert_eq!(c.call(&[b"VSETATTR", b"copy", b"a", b"two"]), integer(1));
    assert_eq!(c.call(&[b"VGETATTR", b"renamed", b"a"]), bulk(b"one"));

    assert_eq!(
        c.call(&[b"VADD", b"copy", b"VALUES", b"2", b"1", b"0", b"b"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"VREM", b"copy", b"a"]), integer(1));
    assert_eq!(c.call(&[b"VGETATTR", b"copy", b"a"]), nil());
    assert_eq!(add(&mut c, b"copy", b"0", b"1"), integer(1));
    assert_eq!(c.call(&[b"VGETATTR", b"copy", b"a"]), nil());
}

#[test]
fn attributes_run_in_transactions_and_touch_watch() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    let mut watcher = Client::new(&server);
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"MULTI"]), ok());
    for command in [
        &[b"VSETATTR".as_slice(), b"v", b"a", b"one"][..],
        &[b"VGETATTR", b"v", b"a"],
        &[b"VSETATTR", b"v", b"a", b""],
        &[b"VGETATTR", b"v", b"a"],
    ] {
        assert_eq!(c.call(command), queued());
    }
    assert_eq!(
        c.call(&[b"EXEC"]),
        array(vec![integer(1), bulk(b"one"), integer(1), nil()])
    );
    // Redis 8.10.2 fails a WATCH on every VSETATTR, even if nothing changed.
    let set = b"VSETATTR".as_slice();
    for (command, reply, touched) in [
        (&[set, b"v", b"a", b"one"][..], integer(1), true),
        (&[set, b"v", b"a", b"one"], integer(1), true),
        (&[set, b"v", b"a", b""], integer(1), true),
        (&[set, b"v", b"a", b""], integer(1), true),
        (&[set, b"v", b"missing", b"one"], integer(0), true),
        (&[set, b"missing", b"a", b"one"], integer(0), true),
        (&[b"VGETATTR", b"v", b"a"], nil(), false),
    ] {
        assert_eq!(
            call_watched(&mut c, &mut watcher, command),
            (reply, touched),
            "{command:?}"
        );
    }
}

#[test]
fn attributes_count_as_memory_and_roll_back_on_oom() {
    let server =
        common::Server::start_with(&["--maxmemory", "240", "--maxmemory-policy", "noeviction"]);
    let mut c = Client::new(&server);
    let mut watcher = Client::new(&server);
    let usage = |c: &mut Client| match c.call(&[b"MEMORY", b"USAGE", b"v"]) {
        Reply::Integer(bytes) => bytes,
        reply => panic!("unexpected reply {reply:?}"),
    };
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a"]),
        integer(1)
    );
    let plain = usage(&mut c);
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"a", &[b'x'; 40]]), integer(1));
    let long = usage(&mut c);
    assert!(long >= plain + 40, "{plain} to {long}");
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"a", b"short"]), integer(1));
    assert_eq!(usage(&mut c), long - 35);

    let (reply, touched) = call_watched(
        &mut c,
        &mut watcher,
        &[b"VSETATTR", b"v", b"a", &[b'x'; 180]],
    );
    assert!(matches!(reply, Reply::Error(e) if e.starts_with(b"OOM ")));
    assert!(!touched);
    assert_eq!(c.call(&[b"VGETATTR", b"v", b"a"]), bulk(b"short"));
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"a", b""]), integer(1));
    assert_eq!(usage(&mut c), plain);
}

#[test]
fn attributes_survive_restart_and_rewrite_and_stay_removed() {
    for mode in ["--snapshot", "--appendonly"] {
        let path = common::temp_path("reru-vector-attributes", ".data");
        let filename = path.to_str().unwrap();
        {
            let server = common::Server::start_with(&[mode, filename]);
            let mut c = Client::new(&server);
            for member in [b"kept".as_slice(), b"never", b"removed"] {
                assert_eq!(
                    c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", member]),
                    integer(1)
                );
            }
            assert_eq!(
                c.call(&[b"VADD", b"f32", b"VALUES", b"2", b"1", b"0", b"a", b"NOQUANT"]),
                integer(1)
            );
            for (key, member, text) in [
                (
                    b"v".as_slice(),
                    b"kept".as_slice(),
                    b"{\"n\":1}\0".as_slice(),
                ),
                (b"v", b"removed", b"gone soon"),
                (b"v", b"removed", b""),
                (b"f32", b"a", b"first"),
                (b"f32", b"a", b"second"),
            ] {
                assert_eq!(c.call(&[b"VSETATTR", key, member, text]), integer(1));
            }
        }
        // The first start replays what the commands wrote, the second one what
        // the rewrite left.
        for start in 0..2 {
            let server = common::Server::start_with(&[mode, filename]);
            let mut c = Client::new(&server);
            assert_eq!(c.call(&[b"VCARD", b"v"]), integer(3));
            for (key, member, expected) in [
                (b"v".as_slice(), b"kept".as_slice(), bulk(b"{\"n\":1}\0")),
                (b"v", b"never", nil()),
                (b"v", b"removed", nil()),
                (b"f32", b"a", bulk(b"second")),
            ] {
                assert_eq!(
                    c.call(&[b"VGETATTR", key, member]),
                    expected,
                    "{mode}, start {start}"
                );
            }
            if mode == "--appendonly" && start == 0 {
                assert_eq!(
                    c.call(&[b"BGREWRITEAOF"]),
                    Reply::Simple(b"Background append only file rewriting started".to_vec())
                );
                eventually(|| {
                    let Reply::Bulk(Some(info)) = c.call(&[b"INFO", b"persistence"]) else {
                        panic!("missing INFO")
                    };
                    String::from_utf8(info)
                        .unwrap()
                        .contains("aof_rewrites:1\r\n")
                });
                let rewritten = std::fs::read(&path).unwrap();
                assert!(!rewritten.windows(9).any(|bytes| bytes == b"gone soon"));
            }
        }
        std::fs::remove_file(&path).unwrap();
        let _ = std::fs::remove_file(path.with_extension("bak"));
    }
}

#[test]
fn sets_without_attributes_keep_the_old_snapshot_format() {
    // What a build without attributes writes for VADD v VALUES 2 1 0 a.
    let old = [
        b"RERUSNP1".as_slice(),
        &1u64.to_be_bytes(),
        &1u64.to_be_bytes(),
        b"v",
        &u64::MAX.to_be_bytes(),
        &[10],
        &2u64.to_be_bytes(),
        &[0],
        &1u64.to_be_bytes(),
        &1u64.to_be_bytes(),
        b"a",
        &8u64.to_be_bytes(),
        &1f32.to_le_bytes(),
        &0f32.to_le_bytes(),
    ]
    .concat();
    let path = common::temp_path("reru-vector-old", ".snap");
    std::fs::write(&path, &old).unwrap();
    let server = common::Server::start_with(&["--snapshot", path.to_str().unwrap()]);
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"VEMB", b"v", b"a"]),
        array(vec![bulk(b"1"), bulk(b"0")])
    );
    assert_eq!(c.call(&[b"VGETATTR", b"v", b"a"]), nil());
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"a", b"{}"]), integer(1));
    assert_ne!(std::fs::read(&path).unwrap(), old);
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"a", b""]), integer(1));
    assert_eq!(std::fs::read(&path).unwrap(), old);
    drop(server);
    std::fs::remove_file(&path).unwrap();
    let _ = std::fs::remove_file(path.with_extension("bak"));
}

#[test]
fn replicas_follow_attribute_changes_and_refuse_writes() {
    let primary = common::Server::start();
    let mut c = Client::new(&primary);
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"a", b"first"]), integer(1));
    let port = primary.port.to_string();
    let replica = common::Server::start_with(&["--replicaof", "127.0.0.1", &port]);
    let mut r = Client::new(&replica);
    let get = [b"VGETATTR".as_slice(), b"v", b"a"];
    eventually(|| r.call(&get) == bulk(b"first"));
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"a", b"second"]), integer(1));
    eventually(|| r.call(&get) == bulk(b"second"));
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"a", b""]), integer(1));
    eventually(|| r.call(&get) == nil());
    assert_eq!(r.call(&[b"VCARD", b"v"]), integer(1));
    assert_eq!(
        r.call(&[b"VSETATTR", b"v", b"a", b"third"]),
        error(b"READONLY You can't write against a read only replica.")
    );
}

#[test]
fn attributes_match_redis_reference() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let port = port.parse().unwrap();
    let server = common::Server::start();
    let mut ours = [Client::new(&server), Client::new(&server)];
    let mut redis = [Client::on_port(port), Client::on_port(port)];
    if redis[0].call(&[b"COMMAND", b"INFO", b"VSETATTR"]) == array(vec![nil()]) {
        return; // Vector sets came with Redis 8.
    }
    let (v, moved, string, missing) = (
        b"reru-diff:attributes".as_slice(),
        b"reru-diff:attributes:moved".as_slice(),
        b"reru-diff:attributes:string".as_slice(),
        b"reru-diff:attributes:missing".as_slice(),
    );
    let reset = [b"DEL".as_slice(), v, moved, string, missing];
    redis[0].call(&reset);
    // Compare the replies, and which calls fail a WATCH on the key.
    for command in [
        &[b"VSETATTR".as_slice(), missing, b"a", b"{}"][..],
        &[b"VGETATTR", missing, b"a"],
        &[b"VADD", v, b"VALUES", b"2", b"1", b"0", b"a"],
        &[b"VADD", v, b"VALUES", b"2", b"0", b"1", b"b"],
        &[b"VGETATTR", v, b"a"],
        &[b"VSETATTR", v, b"missing", b"{}"],
        &[b"VGETATTR", v, b"missing"],
        &[b"VSETATTR", v, b"a", br#"{"year":1999}"#],
        &[b"VSETATTR", v, b"a", br#"{"year":1999}"#],
        &[b"VGETATTR", v, b"a"],
        &[b"VSETATTR", v, b"a", br#"{"year":"#],
        &[b"VGETATTR", v, b"a"],
        &[b"VSETATTR", v, b"a", b"\0\x01\r\n\xff"],
        &[b"VGETATTR", v, b"a"],
        &[b"VADD", v, b"VALUES", b"2", b"1", b"1", b"a"],
        &[b"VGETATTR", v, b"a"],
        &[b"RENAME", v, moved],
        &[b"VGETATTR", moved, b"a"],
        &[b"VGETATTR", v, b"a"],
        &[b"VREM", moved, b"a"],
        &[b"VGETATTR", moved, b"a"],
        &[b"VADD", moved, b"VALUES", b"2", b"1", b"1", b"a"],
        &[b"VGETATTR", moved, b"a"],
        &[b"VSETATTR", moved, b"a", b""],
        &[b"VSETATTR", moved, b"a", b"12"],
        &[b"VSETATTR", moved, b"a", b""],
        &[b"VGETATTR", moved, b"a"],
    ] {
        let [client, watcher] = &mut ours;
        let actual = call_watched(client, watcher, command);
        let [client, watcher] = &mut redis;
        assert_eq!(
            actual,
            call_watched(client, watcher, command),
            "{command:?}"
        );
    }
    for command in [
        &[b"SET".as_slice(), string, b"x"][..],
        &[b"VSETATTR", string, b"a", b"{}"],
        &[b"VGETATTR", string, b"a"],
        &[b"VSETATTR", moved, b"a"],
        &[b"VSETATTR", moved, b"a", b"{}", b"more"],
        &[b"VGETATTR", moved],
        &[b"VGETATTR", moved, b"a", b"more"],
        &[b"MULTI"],
        &[b"VSETATTR", moved, b"a", b"queued"],
        &[b"VGETATTR", moved, b"a"],
        &[b"EXEC"],
    ] {
        assert_eq!(ours[0].call(command), redis[0].call(command), "{command:?}");
    }
    redis[0].call(&reset);
}

fn vinfo(quantization: &str, dimensions: i64, size: i64, attributes: i64) -> Reply {
    let name = |text: &str| Reply::Simple(text.as_bytes().to_vec());
    array(vec![
        name("quant-type"),
        name(quantization),
        name("vector-dim"),
        integer(dimensions),
        name("size"),
        integer(size),
        name("attributes-count"),
        integer(attributes),
    ])
}

fn members(reply: Reply) -> Vec<Vec<u8>> {
    let Reply::Array(Some(items)) = reply else {
        panic!("expected array, got {reply:?}")
    };
    items
        .into_iter()
        .map(|item| match item {
            Reply::Bulk(Some(member)) => member,
            other => panic!("expected member, got {other:?}"),
        })
        .collect()
}

#[test]
fn vinfo_vismember_and_vrandmember_match_redis() {
    let server = common::Server::start();
    let mut c = Client::new(&server);

    assert_eq!(c.call(&[b"VINFO", b"missing"]), Reply::Array(None));
    assert_eq!(c.call(&[b"VISMEMBER", b"missing", b"a"]), integer(0));
    assert_eq!(c.call(&[b"VRANDMEMBER", b"missing"]), nil());
    for count in ["0", "3", "-3", "9223372036854775807"] {
        assert_eq!(
            c.call(&[b"VRANDMEMBER", b"missing", count.as_bytes()]),
            array(vec![])
        );
    }

    let stored: [&[u8]; 3] = [b"a\0\r\n", b"b", b"\xff"];
    for member in stored {
        assert_eq!(
            c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", member]),
            integer(1)
        );
    }
    assert_eq!(c.call(&[b"VINFO", b"v"]), vinfo("int8", 2, 3, 0));
    assert_eq!(c.call(&[b"VSETATTR", b"v", b"b", b"{}"]), integer(1));
    assert_eq!(c.call(&[b"vinfo", b"v"]), vinfo("int8", 2, 3, 1));
    assert_eq!(
        c.call(&[b"VADD", b"f", b"VALUES", b"3", b"1", b"0", b"0", b"a", b"NOQUANT"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"VINFO", b"f"]), vinfo("f32", 3, 1, 0));

    for member in stored {
        assert_eq!(c.call(&[b"VISMEMBER", b"v", member]), integer(1));
    }
    assert_eq!(c.call(&[b"vismember", b"v", b"a"]), integer(0));

    let mut all: Vec<Vec<u8>> = stored.iter().map(|member| member.to_vec()).collect();
    all.sort();
    let Reply::Bulk(Some(member)) = c.call(&[b"VRANDMEMBER", b"v"]) else {
        panic!("expected one member")
    };
    assert!(all.contains(&member));
    assert_eq!(c.call(&[b"vrandmember", b"v", b"0"]), array(vec![]));
    let mut two = members(c.call(&[b"VRANDMEMBER", b"v", b"2"]));
    assert_eq!(two.len(), 2);
    two.sort();
    two.dedup();
    assert_eq!(two.len(), 2);
    assert!(two.iter().all(|member| all.contains(member)));
    for count in ["3", "10", "9223372036854775807"] {
        let mut picked = members(c.call(&[b"VRANDMEMBER", b"v", count.as_bytes()]));
        picked.sort();
        assert_eq!(picked, all);
    }
    let repeated = members(c.call(&[b"VRANDMEMBER", b"v", b"-10"]));
    assert_eq!(repeated.len(), 10);
    assert!(repeated.iter().all(|member| all.contains(member)));
}

#[test]
fn vector_inspection_errors_match_redis() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"SET", b"s", b"value"]), ok());
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a"]),
        integer(1)
    );

    let wrong_type = error(b"WRONGTYPE Operation against a key holding the wrong kind of value");
    for command in [
        &[b"VINFO".as_slice(), b"s"][..],
        &[b"VISMEMBER", b"s", b"a"],
        &[b"VRANDMEMBER", b"s"],
        &[b"VRANDMEMBER", b"s", b"1"],
        &[b"VRANDMEMBER", b"s", b"-1"],
    ] {
        assert_eq!(c.call(command), wrong_type);
    }
    // Redis answers a zero count before it looks at the key.
    assert_eq!(c.call(&[b"VRANDMEMBER", b"s", b"0"]), array(vec![]));

    // A bad count is reported before the key's type.
    for count in ["", "x", "1.5", "+1", "01", "-0", "9223372036854775808"] {
        for key in [b"v".as_slice(), b"s", b"missing"] {
            assert_eq!(
                c.call(&[b"VRANDMEMBER", key, count.as_bytes()]),
                error(b"ERR COUNT value is not an integer")
            );
        }
    }
    assert_eq!(
        c.call(&[b"VRANDMEMBER", b"s", b"-9223372036854775808"]),
        error(b"ERR COUNT value is out of range")
    );
    assert_eq!(
        c.call(&[b"VRANDMEMBER", b"v", b"-1000001"]),
        error(b"ERR count exceeds ReRu limit")
    );

    for command in [
        &[b"VINFO".as_slice()][..],
        &[b"VINFO", b"v", b"x"],
        &[b"VISMEMBER", b"v"],
        &[b"VISMEMBER", b"v", b"a", b"x"],
        &[b"VRANDMEMBER"],
        &[b"VRANDMEMBER", b"v", b"1", b"x"],
    ] {
        let expected = format!(
            "ERR wrong number of arguments for '{}' command",
            String::from_utf8_lossy(command[0])
        );
        assert_eq!(c.call(command), error(expected.as_bytes()));
    }
}

#[test]
fn vector_inspection_works_on_a_read_only_replica() {
    let primary = common::Server::start();
    let mut c = Client::new(&primary);
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", b"a\0"]),
        integer(1)
    );
    let port = primary.port.to_string();
    let replica = common::Server::start_with(&["--replicaof", "127.0.0.1", &port]);
    let mut rc = Client::new(&replica);
    eventually(|| rc.call(&[b"VCARD", b"v"]) == integer(1));
    assert!(matches!(
        rc.call(&[b"VREM", b"v", b"a\0"]),
        Reply::Error(e) if e.starts_with(b"READONLY ")
    ));
    assert_eq!(rc.call(&[b"VINFO", b"v"]), vinfo("int8", 2, 1, 0));
    assert_eq!(rc.call(&[b"VISMEMBER", b"v", b"a\0"]), integer(1));
    assert_eq!(rc.call(&[b"VRANDMEMBER", b"v"]), bulk(b"a\0"));
    assert_eq!(
        rc.call(&[b"VRANDMEMBER", b"v", b"-2"]),
        array(vec![bulk(b"a\0"), bulk(b"a\0")])
    );
}

#[test]
fn vrandmember_refuses_a_reply_over_the_byte_limit() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    let member = vec![b'm'; 1024];
    assert_eq!(
        c.call(&[b"VADD", b"v", b"VALUES", b"2", b"1", b"0", &member]),
        integer(1)
    );
    // Within the count cap, but about 300 MB once encoded.
    assert_eq!(
        c.call(&[b"VRANDMEMBER", b"v", b"-300000"]),
        error(b"ERR reply exceeds ReRu limit")
    );
    assert_eq!(
        c.call(&[b"VRANDMEMBER", b"v", b"-2"]),
        array(vec![bulk(&member), bulk(&member)])
    );
}
