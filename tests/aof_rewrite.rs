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

fn path() -> std::path::PathBuf {
    common::temp_path("reru-aof-rewrite", ".aof")
}
fn bulk(bytes: &[u8]) -> Reply {
    Reply::Bulk(Some(bytes.to_vec()))
}
fn info(c: &mut Client) -> String {
    let Reply::Bulk(Some(bytes)) = c.call(&[b"INFO", b"persistence"]) else {
        panic!("expected INFO bulk string")
    };
    String::from_utf8(bytes).unwrap()
}
fn start(c: &mut Client) {
    assert_eq!(
        c.call(&[b"BGREWRITEAOF"]),
        Reply::Simple(b"Background append only file rewriting started".to_vec())
    );
}
fn wait(c: &mut Client, completed: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let report = info(c);
        if report.contains("aof_rewrite_in_progress:0\r\n") {
            assert!(
                report.contains("aof_last_bgrewrite_status:ok\r\n"),
                "{report}"
            );
            assert!(
                report.contains(&format!("aof_rewrites:{completed}\r\n")),
                "{report}"
            );
            return;
        }
        assert!(Instant::now() < deadline, "rewrite did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "uses two 256 MiB hash values and a 512 MiB AOF"]
fn rewrite_replays_large_hash_after_copy_and_rename() {
    let path = path();
    let filename = path.to_str().unwrap();
    // HSET + k + f leaves exactly this much room in a client command.
    let len = reru::protocol::MAX_BULK - 6;
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::with_read_timeout(&server, Duration::from_secs(60));
        assert_eq!(c.call(&[b"HSET", b"k", b"f", &vec![b'x'; len]]), integer(1));
        assert_eq!(c.call(&[b"COPY", b"k", b"copy"]), integer(1));
        assert_eq!(c.call(&[b"RENAME", b"k", b"kk"]), ok());
        start(&mut c);
        wait(&mut c, 1);
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        assert_eq!(c.call(&[b"EXISTS", b"k"]), integer(0));
        for key in [b"copy".as_slice(), b"kk"] {
            assert_eq!(c.call(&[b"HSTRLEN", key, b"f"]), integer(len as i64));
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn rewrite_compacts_history_and_restores_all_types_expiry_and_stream_last_id() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        for _ in 0..40 {
            assert_eq!(c.call(&[b"SET", b"history", &[b'x'; 4096]]), ok());
        }
        c.call(&[b"DEL", b"history"]);
        c.call(&[b"SET", b"s\0", b"v\xff\r\n", b"PX", b"60000"]);
        c.call(&[b"RPUSH", b"list", b"a", b"b"]);
        c.call(&[b"HSET", b"hash", b"f", b"v"]);
        c.call(&[b"SADD", b"set", b"one", b"two"]);
        c.call(&[b"ZADD", b"zset", b"1.5", b"member"]);
        c.call(&[b"XADD", b"stream", b"5-0", b"f", b"v"]);
        c.call(&[b"XDEL", b"stream", b"5-0"]);
        let old_size = std::fs::metadata(&path).unwrap().len();
        start(&mut c);
        wait(&mut c, 1);
        assert!(std::fs::metadata(&path).unwrap().len() < old_size / 10);
        assert_eq!(c.call(&[b"GET", b"s\0"]), bulk(b"v\xff\r\n"));
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        assert_eq!(c.call(&[b"GET", b"history"]), Reply::Bulk(None));
        assert_eq!(c.call(&[b"GET", b"s\0"]), bulk(b"v\xff\r\n"));
        assert!(matches!(c.call(&[b"PTTL", b"s\0"]), Reply::Integer(n) if n > 0 && n <= 60000));
        assert_eq!(
            c.call(&[b"LRANGE", b"list", b"0", b"-1"]),
            array(vec![bulk(b"a"), bulk(b"b")])
        );
        assert_eq!(c.call(&[b"HGET", b"hash", b"f"]), bulk(b"v"));
        assert_eq!(c.call(&[b"SCARD", b"set"]), integer(2));
        assert_eq!(c.call(&[b"ZSCORE", b"zset", b"member"]), bulk(b"1.5"));
        assert_eq!(c.call(&[b"XLEN", b"stream"]), integer(0));
        assert_eq!(
            c.call(&[b"XADD", b"stream", b"4-0", b"f", b"v"]),
            Reply::Error(
                b"ERR The ID specified in XADD is equal or smaller than the target stream top item"
                    .to_vec()
            )
        );
        assert_eq!(
            c.call(&[b"XADD", b"stream", b"6-0", b"f", b"v"]),
            bulk(b"6-0")
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn writes_transactions_flush_and_expiry_survive_rewrite_and_restart() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        for i in 0..20 {
            c.call(&[b"SET", format!("large-{i}").as_bytes(), &[b'x'; 65536]]);
        }
        start(&mut c);
        assert_eq!(c.call(&[b"FLUSHDB"]), ok());
        for _ in 0..20 {
            c.call(&[b"MULTI"]);
            c.call(&[b"INCR", b"count"]);
            c.call(&[b"RPUSH", b"list", b"v"]);
            assert!(matches!(c.call(&[b"EXEC"]), Reply::Array(Some(_))));
        }
        c.call(&[b"SET", b"expire", b"v", b"PX", b"100"]);
        wait(&mut c, 1);
        std::thread::sleep(Duration::from_millis(250));
        start(&mut c);
        wait(&mut c, 2);
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        assert_eq!(c.call(&[b"GET", b"count"]), bulk(b"20"));
        assert_eq!(c.call(&[b"LLEN", b"list"]), integer(20));
        assert_eq!(c.call(&[b"DBSIZE"]), integer(2));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn absolute_expiry_milliseconds_survive_rewrite_exactly() {
    let path = path();
    let filename = path.to_str().unwrap();
    let deadline = ((std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        / 1000)
        + 300)
        * 1000
        + 321;
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        assert_eq!(
            c.call(&[
                b"SET",
                b"key",
                b"v",
                b"PXAT",
                deadline.to_string().as_bytes()
            ]),
            ok()
        );
        start(&mut c);
        wait(&mut c, 1);
        assert_eq!(c.call(&[b"PEXPIRETIME", b"key"]), integer(deadline));
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        assert_eq!(c.call(&[b"PEXPIRETIME", b"key"]), integer(deadline));
        assert_eq!(c.call(&[b"EXPIRETIME", b"key"]), integer(deadline / 1000));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn list_chunks_survive_aof_rewrite_and_restart() {
    // The rewrite emits RPUSH in chunks of 1022 elements, so a list longer than
    // one chunk must survive the boundary without losing or repeating members.
    let path = path();
    let filename = path.to_str().unwrap();
    let members: Vec<Vec<u8>> = (0..2045).map(|i| format!("v{i}").into_bytes()).collect();
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        let mut pushed = 0i64;
        for batch in members.chunks(900) {
            let mut command: Vec<&[u8]> = vec![b"RPUSH", b"list"];
            command.extend(batch.iter().map(Vec::as_slice));
            pushed += batch.len() as i64;
            assert_eq!(c.call(&command), integer(pushed));
        }
        start(&mut c);
        wait(&mut c, 1);
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        assert_eq!(c.call(&[b"LLEN", b"list"]), integer(2045));
        assert_eq!(
            c.call(&[b"LRANGE", b"list", b"0", b"2"]),
            array(vec![bulk(b"v0"), bulk(b"v1"), bulk(b"v2")])
        );
        assert_eq!(
            c.call(&[b"LRANGE", b"list", b"-3", b"-1"]),
            array(vec![bulk(b"v2042"), bulk(b"v2043"), bulk(b"v2044")])
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn rewrite_errors_preserve_data_and_allow_retry() {
    let disabled = Server::start();
    let mut c = Client::new(&disabled);
    assert!(info(&mut c).contains("aof_enabled:0\r\n"));
    assert_eq!(
        c.call(&[b"CONFIG", b"GET", b"appendonly", b"appendfsync"]),
        array(vec![
            bulk(b"appendonly"),
            bulk(b"no"),
            bulk(b"appendfsync"),
            bulk(b"always")
        ])
    );
    assert_eq!(
        c.call(&[b"BGREWRITEAOF"]),
        Reply::Error(b"ERR BGREWRITEAOF requires --appendonly FILE in ReRu".to_vec())
    );
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::new(&server);
        c.call(&[b"SET", b"keep", b"value"]);
        assert_eq!(
            c.call(&[b"CONFIG", b"GET", b"appendonly"]),
            array(vec![bulk(b"appendonly"), bulk(b"yes")])
        );
        assert_eq!(
            c.call(&[b"BGREWRITEAOF", b"extra"]),
            Reply::Error(b"ERR wrong number of arguments for 'bgrewriteaof' command".to_vec())
        );
        c.call(&[b"MULTI"]);
        assert_eq!(
            c.call(&[b"BGREWRITEAOF"]),
            Reply::Error(b"ERR Command not allowed inside a transaction".to_vec())
        );
        assert_eq!(
            c.call(&[b"EXEC"]),
            Reply::Error(b"EXECABORT Transaction discarded because of previous errors.".to_vec())
        );
        let backup = path.with_extension("backup");
        std::fs::rename(&path, &backup).unwrap();
        start(&mut c);
        wait(&mut c, 1);
        std::fs::remove_file(backup).unwrap();
        start(&mut c);
        wait(&mut c, 2);
        assert_eq!(c.call(&[b"GET", b"keep"]), bulk(b"value"));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn rewrite_recovers_a_missing_aof_with_or_without_a_refused_write() {
    for refused_write in [false, true] {
        let path = path();
        let filename = path.to_str().unwrap();
        {
            let server = Server::start_with(&["--appendonly", filename]);
            let mut c = Client::new(&server);
            assert_eq!(c.call(&[b"SET", b"old", b"value", b"PX", b"60000"]), ok());
            std::fs::remove_file(&path).unwrap();

            if refused_write {
                let error = std::fs::metadata(&path).unwrap_err();
                assert_eq!(
                    c.call(&[b"SET", b"refused", b"write"]),
                    Reply::Error(
                        format!("MISCONF Errors persisting the dataset: {error}").into_bytes()
                    )
                );
            }

            start(&mut c);
            wait(&mut c, 1);
            assert_eq!(c.call(&[b"SET", b"new", b"write"]), ok());
        }
        {
            let server = Server::start_with(&["--appendonly", filename]);
            let mut c = Client::new(&server);
            assert_eq!(c.call(&[b"GET", b"old"]), bulk(b"value"));
            assert!(matches!(
                c.call(&[b"PTTL", b"old"]),
                Reply::Integer(ttl) if ttl > 0 && ttl <= 60_000
            ));
            assert_eq!(c.call(&[b"GET", b"new"]), bulk(b"write"));
            assert_eq!(c.call(&[b"GET", b"refused"]), Reply::Bulk(None));
        }
        std::fs::remove_file(path).unwrap();
    }
}

struct RemoveOnDrop(std::path::PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn chunked_strings_survive_rewrite_expiry_and_setrange() {
    let path = path();
    let _cleanup = RemoveOnDrop(path.clone());
    let filename = path.to_str().unwrap();
    let size = 40 * 1024 * 1024usize;
    let head = vec![b'x'; 32 * 1024 * 1024];
    let tail = vec![b'y'; 8 * 1024 * 1024];
    let timeout = Duration::from_secs(30);
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::with_read_timeout(&server, timeout);
        assert_eq!(
            c.call(&[b"APPEND", b"grown", &head]),
            integer(head.len() as i64)
        );
        assert_eq!(c.call(&[b"APPEND", b"grown", &tail]), integer(size as i64));
        assert_eq!(c.call(&[b"PEXPIRE", b"grown", b"600000"]), integer(1));
        assert_eq!(c.call(&[b"SET", b"ranged", b""]), ok());
        assert_eq!(
            c.call(&[
                b"SETRANGE",
                b"ranged",
                (size - 1).to_string().as_bytes(),
                b"z",
            ]),
            integer(size as i64)
        );
        let before = std::fs::metadata(&path).unwrap().len();
        start(&mut c);
        wait(&mut c, 1);
        // The rewrite compacts the re-encoded history into a chunked image.
        assert!(std::fs::metadata(&path).unwrap().len() < before);
        let base = std::fs::read(&path).unwrap();
        assert!(
            base.windows(b"APPEND".len())
                .any(|window| window == b"APPEND"),
            "rewritten base is not chunked"
        );
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::with_read_timeout(&server, timeout);
        assert_eq!(c.call(&[b"STRLEN", b"grown"]), integer(size as i64));
        // The first chunk boundary is 32 MiB; the two fills make order visible.
        assert_eq!(c.call(&[b"GETRANGE", b"grown", b"0", b"0"]), bulk(b"x"));
        assert_eq!(
            c.call(&[b"GETRANGE", b"grown", b"33554431", b"33554432"]),
            bulk(b"xy")
        );
        assert_eq!(c.call(&[b"GETRANGE", b"grown", b"-1", b"-1"]), bulk(b"y"));
        assert!(
            matches!(c.call(&[b"PTTL", b"grown"]), Reply::Integer(ttl) if ttl > 0 && ttl <= 600_000)
        );

        assert_eq!(c.call(&[b"STRLEN", b"ranged"]), integer(size as i64));
        assert_eq!(
            c.call(&[b"GETRANGE", b"ranged", b"33554431", b"33554432"]),
            bulk(b"\0\0")
        );
        assert_eq!(c.call(&[b"GETRANGE", b"ranged", b"-1", b"-1"]), bulk(b"z"));
    }
}

#[test]
fn chunked_string_tail_replays_without_rewrite() {
    let path = path();
    let _cleanup = RemoveOnDrop(path.clone());
    let filename = path.to_str().unwrap();
    let head = vec![b'x'; 32 * 1024 * 1024];
    let tail = vec![b'y'; 8 * 1024 * 1024];
    let timeout = Duration::from_secs(30);
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::with_read_timeout(&server, timeout);
        assert_eq!(
            c.call(&[b"APPEND", b"grown", &head]),
            integer(head.len() as i64)
        );
        assert_eq!(
            c.call(&[b"APPEND", b"grown", &tail]),
            integer((head.len() + tail.len()) as i64)
        );
        assert_eq!(c.call(&[b"PEXPIRE", b"grown", b"600000"]), integer(1));
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut c = Client::with_read_timeout(&server, timeout);
        assert_eq!(
            c.call(&[b"STRLEN", b"grown"]),
            integer((head.len() + tail.len()) as i64)
        );
        assert_eq!(
            c.call(&[b"GETRANGE", b"grown", b"33554431", b"33554432"]),
            bulk(b"xy")
        );
        assert!(
            matches!(c.call(&[b"PTTL", b"grown"]), Reply::Integer(ttl) if ttl > 0 && ttl <= 600_000)
        );
    }
}
