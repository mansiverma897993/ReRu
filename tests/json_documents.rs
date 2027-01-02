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

fn bulk(bytes: &[u8]) -> Reply {
    Reply::Bulk(Some(bytes.to_vec()))
}

fn simple(bytes: &[u8]) -> Reply {
    Reply::Simple(bytes.to_vec())
}

fn error(bytes: &[u8]) -> Reply {
    Reply::Error(bytes.to_vec())
}

fn eventually(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !done() {
        assert!(Instant::now() < deadline, "condition did not complete");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn check_root_replies(client: &mut Client) {
    let key = b"reru-diff:json:root";
    let string = b"reru-diff:json:string";
    let nil = || Reply::Bulk(None);
    let wrong_type = || error(b"Existing key has wrong Redis type");
    client.call(&[b"DEL", key, string]);
    let cases: &[(&[&[u8]], Reply)] = &[
        (&[b"JSON.GET", key], nil()),
        (&[b"JSON.GET", key, b"$"], nil()),
        (&[b"JSON.DEL", key], integer(0)),
        (&[b"JSON.SET", key, b"$", b"null", b"XX"], nil()),
        (&[b"JSON.SET", key, b"$", b"null", b"nx"], ok()),
        (&[b"TYPE", key], simple(b"ReJSON-RL")),
        (&[b"OBJECT", b"ENCODING", key], bulk(b"raw")),
        (&[b"JSON.GET", key], bulk(b"null")),
        (&[b"JSON.GET", key, b"."], bulk(b"null")),
        (&[b"JSON.GET", key, b"$"], bulk(b"[null]")),
        (&[b"JSON.SET", key, b"$", b"true", b"NX"], nil()),
        (
            &[b"JSON.SET", key, b"$", b"{", b"NX"],
            error(b"EOF while parsing an object at line 1 column 1"),
        ),
        (&[b"JSON.GET", key, b"$"], bulk(b"[null]")),
        (
            &[
                b"JSON.SET",
                key,
                b"$",
                " {\"é\":1,\"emoji\":\"\\ud83d\\ude00\",\"é\":4} ".as_bytes(),
                b"XX",
            ],
            ok(),
        ),
        (
            &[b"JSON.GET", key],
            bulk("{\"é\":4,\"emoji\":\"😀\"}".as_bytes()),
        ),
        (
            &[
                b"JSON.SET",
                key,
                b".",
                br#"["\/\b\u0000\u000b\r\n\t\f", true, 1.0, -0, 1e-6, 18446744073709551615]"#,
            ],
            ok(),
        ),
        (
            &[b"JSON.GET", key, b"$"],
            bulk(br#"[["/\b\u0000\u000b\r\n\t\f",true,1.0,-0.0,1e-6,18446744073709551615]]"#),
        ),
        (
            &[b"JSON.SET", key, b"$", b"{\"x\":\n nope}"],
            error(b"expected ident at line 2 column 3"),
        ),
        (
            &[b"JSON.SET", key, b"$", b"\"\xff\""],
            error(b"Couldn't parse as UTF-8 string"),
        ),
        (
            &[b"JSON.SET", key, b"$", br#""\uDC00""#],
            error(b"lone leading surrogate in hex escape at line 1 column 7"),
        ),
        (
            &[b"JSON.SET", key, b"$", b"1e309"],
            error(b"number out of range at line 1 column 5"),
        ),
        (
            &[b"JSON.SET", key, b"$", b"true", b"NX", b"XX"],
            error(b"ERR syntax error"),
        ),
        (&[b"JSON.SET", key, b"$", b"0"], ok()),
        (&[b"SET", string, b"document-looking"], ok()),
        (&[b"JSON.GET", string], wrong_type()),
        (&[b"JSON.SET", string, b"$", b"{", b"NX"], wrong_type()),
        (&[b"JSON.DEL", string, b"$"], wrong_type()),
        (&[b"JSON.DEL", key, b"$"], integer(1)),
        (&[b"JSON.GET", key], nil()),
        (&[b"JSON.DEL", key, b"$"], integer(0)),
        (&[b"JSON.SET", key, b"$", b"false"], ok()),
        (&[b"JSON.DEL", key], integer(1)),
        (
            &[b"JSON.GET"],
            error(b"ERR wrong number of arguments for 'json.get' command"),
        ),
        (
            &[b"JSON.SET", key, b"$"],
            error(b"ERR wrong number of arguments for 'json.set' command"),
        ),
        (
            &[b"JSON.DEL"],
            error(b"ERR wrong number of arguments for 'json.del' command"),
        ),
    ];
    for (command, expected) in cases {
        assert_eq!(&client.call(command), expected, "{command:?}");
    }
    client.call(&[b"DEL", key, string]);
}

#[test]
fn root_json_replies_and_errors_match_redis_with_json() {
    let server = Server::start();
    let mut ours = Client::new(&server);
    check_root_replies(&mut ours);
    if let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") {
        let mut reference = Client::on_port(port.parse().unwrap());
        check_root_replies(&mut reference);
        let key = b"reru-diff:json:dump";
        reference.call(&[b"DEL", key]);
        assert_eq!(reference.call(&[b"JSON.SET", key, b"$", b"{}"]), ok());
        let Reply::Bulk(Some(payload)) = reference.call(&[b"DUMP", key]) else {
            panic!("Redis should export its own JSON module value");
        };
        assert_eq!(
            ours.call(&[b"RESTORE", key, b"0", &payload]),
            error(b"ERR RDB module values, including JSON, are not supported yet")
        );
        assert_eq!(ours.call(&[b"EXISTS", key]), integer(0));
        reference.call(&[b"DEL", key]);
    }
}

#[test]
fn json_limits_and_unsupported_options_preserve_the_document() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let max_bytes = 1024 * 1024;
    let mut sized = vec![b'x'; max_bytes];
    sized[0] = b'"';
    sized[max_bytes - 1] = b'"';
    assert_eq!(c.call(&[b"JSON.SET", b"k", b"$", &sized]), ok());
    sized.push(b' ');
    assert_eq!(
        c.call(&[b"JSON.SET", b"k", b"$", &sized]),
        error(b"ERR JSON document exceeds ReRu's 1048576-byte limit")
    );

    let expands = format!("[{}1e-5]", "1e-5,".repeat(150_000));
    assert_eq!(
        c.call(&[b"JSON.SET", b"k", b"$", expands.as_bytes()]),
        error(b"ERR JSON document exceeds ReRu's 1048576-byte limit")
    );

    let bounded = format!("{}null{}", "[".repeat(64), "]".repeat(64));
    assert_eq!(c.call(&[b"JSON.SET", b"k", b"$", bounded.as_bytes()]), ok());
    let too_deep = format!("[{bounded}]");
    assert_eq!(
        c.call(&[b"JSON.SET", b"k", b"$", too_deep.as_bytes()]),
        error(b"ERR JSON document exceeds ReRu's 64-container depth limit")
    );
    for command in [
        &[b"JSON.SET".as_slice(), b"k", b"$.child", b"0"][..],
        &[b"JSON.GET", b"k", b"$.child"],
        &[b"JSON.GET", b"k", b"INDENT", b" "],
        &[b"JSON.DEL", b"k", b"$", b"."],
    ] {
        assert_eq!(
            c.call(command),
            error(b"ERR ReRu JSON commands support only one root path ($ or .)")
        );
    }
    assert_eq!(c.call(&[b"JSON.GET", b"k"]), bulk(bounded.as_bytes()));
}

#[test]
fn json_ttl_copy_rename_delete_and_transactions() {
    let server = Server::start();
    let mut first = Client::new(&server);
    let mut other = Client::new(&server);
    let key = b"json\0key";
    assert_eq!(first.call(&[b"JSON.SET", key, b"$", b"\"text\""]), ok());
    assert_eq!(first.call(&[b"PEXPIRE", key, b"30000"]), integer(1));
    let deadline = first.call(&[b"PEXPIRETIME", key]);
    assert!(matches!(deadline, Reply::Integer(at) if at > 0));
    assert_eq!(first.call(&[b"JSON.SET", key, b"$", b"{}"]), ok());
    assert_eq!(first.call(&[b"PEXPIRETIME", key]), deadline);
    assert_eq!(first.call(&[b"COPY", key, b"copy"]), integer(1));
    assert_eq!(first.call(&[b"RENAME", b"copy", b"moved"]), ok());
    assert_eq!(first.call(&[b"PEXPIRETIME", b"moved"]), deadline);

    assert_eq!(first.call(&[b"WATCH", key]), ok());
    assert_eq!(
        other.call(&[b"JSON.SET", key, b"$", b"null", b"NX"]),
        Reply::Bulk(None)
    );
    assert_eq!(first.call(&[b"MULTI"]), ok());
    assert_eq!(first.call(&[b"JSON.GET", key]), queued());
    assert_eq!(first.call(&[b"EXEC"]), array(vec![bulk(b"{}")]));

    assert_eq!(first.call(&[b"WATCH", key]), ok());
    assert_eq!(other.call(&[b"MULTI"]), ok());
    assert_eq!(other.call(&[b"JSON.SET", key, b"$", b"null"]), queued());
    assert_eq!(other.call(&[b"JSON.GET", key, b"$"]), queued());
    assert_eq!(other.call(&[b"EXEC"]), array(vec![ok(), bulk(b"[null]")]));
    assert_eq!(first.call(&[b"MULTI"]), ok());
    assert_eq!(first.call(&[b"JSON.DEL", key]), queued());
    assert_eq!(first.call(&[b"EXEC"]), Reply::Array(None));

    assert_eq!(first.call(&[b"JSON.GET", b"moved"]), bulk(b"{}"));
    assert_eq!(first.call(&[b"DEL", b"moved"]), integer(1));
    assert_eq!(first.call(&[b"PEXPIRE", key, b"40"]), integer(1));
    eventually(|| first.call(&[b"JSON.GET", key]) == Reply::Bulk(None));
    assert_eq!(first.call(&[b"TYPE", key]), simple(b"none"));
}

#[test]
fn json_oom_rejection_keeps_ttl_content_and_watch_state() {
    let server = Server::start_with(&["--maxmemory", "256", "--maxmemory-policy", "noeviction"]);
    let mut c = Client::new(&server);
    let mut watch = Client::new(&server);
    assert_eq!(c.call(&[b"JSON.SET", b"doc", b"$", b"[1]"]), ok());
    assert_eq!(c.call(&[b"PEXPIRE", b"doc", b"20000"]), integer(1));
    let deadline = c.call(&[b"PEXPIRETIME", b"doc"]);
    let large = format!("\"{}\"", "x".repeat(512));
    assert_eq!(watch.call(&[b"WATCH", b"doc"]), ok());
    let oom = error(b"OOM command not allowed when used memory > 'maxmemory'.");
    assert_eq!(c.call(&[b"JSON.SET", b"doc", b"$", large.as_bytes()]), oom);
    assert_eq!(c.call(&[b"JSON.SET", b"new", b"$", large.as_bytes()]), oom);
    assert_eq!(c.call(&[b"TYPE", b"new"]), simple(b"none"));
    assert_eq!(c.call(&[b"PEXPIRETIME", b"doc"]), deadline);
    assert_eq!(watch.call(&[b"MULTI"]), ok());
    assert_eq!(watch.call(&[b"JSON.GET", b"doc"]), queued());
    assert_eq!(watch.call(&[b"EXEC"]), array(vec![bulk(b"[1]")]));
}

fn assert_stored(client: &mut Client, deadline: &Reply) {
    assert_eq!(client.call(&[b"TYPE", b"doc"]), simple(b"ReJSON-RL"));
    assert_eq!(
        client.call(&[b"JSON.GET", b"doc", b"$"]),
        bulk(br#"[{"a":[true,null]}]"#)
    );
    assert_eq!(client.call(&[b"PEXPIRETIME", b"doc"]), *deadline);
}

#[test]
fn json_survives_snapshot_aof_replay_and_rewrite() {
    for mode in ["--snapshot", "--appendonly"] {
        let path = common::temp_path("reru-json", ".data");
        let args = [mode, path.to_str().unwrap()];
        let deadline;
        {
            let server = Server::start_with(&args);
            let mut c = Client::new(&server);
            assert_eq!(
                c.call(&[b"JSON.SET", b"doc", b"$", br#"{"a": [true, null]}"#]),
                ok()
            );
            assert_eq!(c.call(&[b"PEXPIRE", b"doc", b"60000"]), integer(1));
            deadline = c.call(&[b"PEXPIRETIME", b"doc"]);
        }
        {
            let server = Server::start_with(&args);
            let mut c = Client::new(&server);
            assert_stored(&mut c, &deadline);
            if mode == "--appendonly" {
                assert_eq!(
                    c.call(&[b"BGREWRITEAOF"]),
                    simple(b"Background append only file rewriting started")
                );
                eventually(|| {
                    let Reply::Bulk(Some(report)) = c.call(&[b"INFO", b"persistence"]) else {
                        panic!("expected INFO bulk string");
                    };
                    let report = String::from_utf8(report).unwrap();
                    report.contains("aof_rewrite_in_progress:0\r\n")
                        && report.contains("aof_rewrites:1\r\n")
                });
            }
        }
        {
            let server = Server::start_with(&args);
            let mut c = Client::new(&server);
            assert_stored(&mut c, &deadline);
            assert_eq!(c.call(&[b"JSON.DEL", b"doc"]), integer(1));
        }
        let server = Server::start_with(&args);
        assert_eq!(
            Client::new(&server).call(&[b"JSON.GET", b"doc"]),
            Reply::Bulk(None)
        );
        drop(server);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn json_replicates_full_sync_updates_and_deletes() {
    let primary = Server::start();
    let mut c = Client::new(&primary);
    assert_eq!(c.call(&[b"JSON.SET", b"doc", b"$", b"null"]), ok());
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &primary.port.to_string()]);
    let mut reader = Client::new(&replica);
    eventually(|| reader.call(&[b"JSON.GET", b"doc"]) == bulk(b"null"));
    assert_eq!(
        reader.call(&[b"JSON.DEL", b"doc"]),
        error(b"READONLY You can't write against a read only replica.")
    );
    assert_eq!(c.call(&[b"JSON.SET", b"doc", b"$", b"[1,2]"]), ok());
    eventually(|| reader.call(&[b"JSON.GET", b"doc", b"$"]) == bulk(b"[[1,2]]"));
    assert_eq!(c.call(&[b"PEXPIRE", b"doc", b"60000"]), integer(1));
    let deadline = c.call(&[b"PEXPIRETIME", b"doc"]);
    eventually(|| reader.call(&[b"PEXPIRETIME", b"doc"]) == deadline);
    assert_eq!(c.call(&[b"JSON.DEL", b"doc", b"$"]), integer(1));
    eventually(|| reader.call(&[b"JSON.GET", b"doc"]) == Reply::Bulk(None));
}

#[test]
fn json_rdb_export_is_explicitly_rejected() {
    let dir = common::temp_path("reru-json-rdb", "");
    std::fs::create_dir(&dir).unwrap();
    let server = Server::start_with(&["--dir", dir.to_str().unwrap()]);
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"JSON.SET", b"k", b"$", b"{}"]), ok());
    let unsupported = error(b"ERR RDB JSON documents are not supported yet");
    assert_eq!(c.call(&[b"DUMP", b"k"]), unsupported);
    assert_eq!(c.call(&[b"SAVE"]), unsupported);
    assert_eq!(c.call(&[b"BGSAVE"]), unsupported);
    assert_eq!(c.call(&[b"JSON.GET", b"k"]), bulk(b"{}"));
    drop(server);
    std::fs::remove_dir(dir).unwrap();
}
