#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, queued, Client, Reply};
use common::Server;

fn bulk(value: &[u8]) -> Reply {
    Reply::Bulk(Some(value.to_vec()))
}

#[test]
fn flush_clears_all_types_and_invalidates_watches() {
    let server = Server::start();
    let mut watched = Client::new(&server);
    let mut writer = Client::new(&server);
    assert_eq!(writer.call(&[b"SET", b"string", b"value"]), ok());
    assert_eq!(writer.call(&[b"RPUSH", b"list", b"item"]), integer(1));
    assert_eq!(
        writer.call(&[b"GEOADD", b"geo", b"0", b"0", b"origin"]),
        integer(1)
    );
    assert_eq!(watched.call(&[b"WATCH", b"string", b"missing"]), ok());
    assert_eq!(writer.call(&[b"FLUSHDB", b"SYNC"]), ok());
    assert_eq!(writer.call(&[b"DBSIZE"]), integer(0));
    assert_eq!(watched.call(&[b"MULTI"]), ok());
    assert_eq!(watched.call(&[b"GET", b"string"]), queued());
    assert_eq!(watched.call(&[b"EXEC"]), Reply::Array(None));
    assert_eq!(writer.call(&[b"SET", b"after", b"value"]), ok());
    assert_eq!(writer.call(&[b"FLUSHALL", b"ASYNC"]), ok());
    assert_eq!(writer.call(&[b"DBSIZE"]), integer(0));
    assert!(matches!(
        writer.call(&[b"FLUSHDB", b"invalid"]),
        Reply::Error(_)
    ));
}

#[test]
fn flush_executes_in_transactions_and_survives_aof_restart() {
    let path = common::temp_path("reru-flush", ".aof");
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        assert_eq!(c.call(&[b"SET", b"old", b"value"]), ok());
        assert_eq!(c.call(&[b"MULTI"]), ok());
        assert_eq!(c.call(&[b"FLUSHDB"]), queued());
        assert_eq!(c.call(&[b"GET", b"old"]), queued());
        assert_eq!(c.call(&[b"EXEC"]), array(vec![ok(), Reply::Bulk(None)]));
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        assert_eq!(c.call(&[b"DBSIZE"]), integer(0));
        assert_eq!(c.call(&[b"GET", b"old"]), Reply::Bulk(None));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn every_flush_mode_keeps_keys_written_afterwards() {
    let path = common::temp_path("reru-flush-modes", ".aof");
    let filename = path.to_str().unwrap();
    let modes: [&[&[u8]]; 6] = [
        &[b"FLUSHDB"],
        &[b"FLUSHDB", b"SYNC"],
        &[b"FLUSHDB", b"ASYNC"],
        &[b"FLUSHALL"],
        &[b"FLUSHALL", b"SYNC"],
        &[b"FLUSHALL", b"async"],
    ];
    for flush in modes {
        {
            let server = Server::start_with(&["--appendonly", filename]);
            let mut watcher = Client::new(&server);
            let mut c = Client::new(&server);
            assert_eq!(c.call(&[b"SADD", b"kept", b"old", b"older"]), integer(2));
            assert_eq!(c.call(&[b"HSET", b"gone", b"field", b"value"]), integer(1));
            assert_eq!(c.call(&[b"PEXPIRE", b"gone", b"600000"]), integer(1));
            assert_eq!(watcher.call(&[b"WATCH", b"gone"]), ok());
            assert!(info(&mut c).contains("reru_expiry_index_keys:1\r\n"));

            // Pipelined, so the write arrives right behind the flush.
            c.send_pipeline(&[flush, &[b"SADD", b"kept", b"new"]]);
            assert_eq!(c.read(), ok());
            assert_eq!(c.read(), integer(1));

            assert_eq!(c.call(&[b"DBSIZE"]), integer(1));
            assert_eq!(c.call(&[b"EXISTS", b"gone"]), integer(0));
            assert!(info(&mut c).contains("reru_expiry_index_keys:0\r\n"));
            assert_eq!(
                c.call(&[b"SCAN", b"0"]),
                array(vec![bulk(b"0"), array(vec![bulk(b"kept")])])
            );
            assert_eq!(watcher.call(&[b"MULTI"]), ok());
            assert_eq!(watcher.call(&[b"PING"]), queued());
            assert_eq!(watcher.call(&[b"EXEC"]), Reply::Array(None));
        }
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        assert_eq!(c.call(&[b"DBSIZE"]), integer(1));
        assert_eq!(
            c.call(&[b"SMEMBERS", b"kept"]),
            array(vec![bulk(b"new")]),
            "after {flush:?}"
        );
        drop(server);
        std::fs::remove_file(&path).unwrap();
    }
}

fn info(client: &mut Client) -> String {
    match client.call(&[b"INFO"]) {
        Reply::Bulk(Some(text)) => String::from_utf8(text).unwrap(),
        other => panic!("unexpected INFO reply: {other:?}"),
    }
}
