// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, Client, Reply};
use common::Server;
use std::time::{SystemTime, UNIX_EPOCH};

fn path() -> std::path::PathBuf {
    common::temp_path("reru-aof", ".aof")
}

fn bulk(value: &[u8]) -> Reply {
    Reply::Bulk(Some(value.to_vec()))
}

fn persistence_info(client: &mut Client) -> String {
    match client.call(&[b"INFO", b"PERSISTENCE"]) {
        Reply::Bulk(Some(value)) => String::from_utf8(value).unwrap(),
        reply => panic!("expected INFO bulk reply, got {reply:?}"),
    }
}

fn info_has(info: &str, field: &str, value: impl std::fmt::Display) {
    assert!(
        info.lines().any(|line| line == format!("{field}:{value}")),
        "INFO did not contain {field}:{value}\n{info}"
    );
}

#[test]
fn aof_restores_types_binary_values_and_absolute_expiry() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"s", b"a\0b", b"PX", b"60000"]), ok());
        assert_eq!(client.call(&[b"RPUSH", b"l", b"a", b"b"]), integer(2));
        assert_eq!(client.call(&[b"HSET", b"h", b"f", b"v"]), integer(1));
        assert_eq!(client.call(&[b"SADD", b"members", b"a", b"b"]), integer(2));
        assert_eq!(client.call(&[b"ZADD", b"z", b"2", b"item"]), integer(1));
        assert_eq!(
            client.call(&[b"XADD", b"stream", b"1-0", b"field", b"value"]),
            bulk(b"1-0")
        );
        assert_eq!(client.call(&[b"SETBIT", b"bitmap", b"1", b"1"]), integer(0));
        assert_eq!(client.call(&[b"SET", b"gone", b"x"]), ok());
        assert_eq!(client.call(&[b"DEL", b"gone"]), integer(1));
    }
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes.starts_with(b"*1\r\n$5\r\nMULTI\r\n"));
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"s"]), bulk(b"a\0b"));
        assert!(
            matches!(client.call(&[b"PTTL", b"s"]), Reply::Integer(value) if value > 0 && value <= 60000)
        );
        assert_eq!(
            client.call(&[b"LRANGE", b"l", b"0", b"-1"]),
            array(vec![bulk(b"a"), bulk(b"b")])
        );
        assert_eq!(client.call(&[b"HGET", b"h", b"f"]), bulk(b"v"));
        assert_eq!(client.call(&[b"SCARD", b"members"]), integer(2));
        assert_eq!(client.call(&[b"ZSCORE", b"z", b"item"]), bulk(b"2"));
        assert_eq!(client.call(&[b"XLEN", b"stream"]), integer(1));
        assert_eq!(client.call(&[b"GETBIT", b"bitmap", b"1"]), integer(1));
        assert_eq!(client.call(&[b"GET", b"gone"]), Reply::Bulk(None));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn aof_discards_incomplete_final_transaction() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"good", b"kept"]), ok());
    }
    let complete_len = std::fs::metadata(&path).unwrap().len();
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b"*1\r\n$5\r\nMULTI\r\n*3\r\n$3\r\nSET\r\n$3\r\nbad\r\n$4\r\nnope\r\n")
        .unwrap();
    drop(file);
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"good"]), bulk(b"kept"));
        assert_eq!(client.call(&[b"GET", b"bad"]), Reply::Bulk(None));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), complete_len);
        assert_eq!(client.call(&[b"SET", b"after", b"works"]), ok());
    }
    let after_length = std::fs::metadata(&path).unwrap().len();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(
        b"*1\r\n$5\r\nMULTI\r\n*3\r\n$3\r\nSET\r\n$4\r\nhalf\r\n$7\r\npartial\r\n*1\r\n$4\r\nEX",
    )
    .unwrap();
    drop(file);
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"after"]), bulk(b"works"));
        assert_eq!(client.call(&[b"GET", b"bad"]), Reply::Bulk(None));
        assert_eq!(client.call(&[b"GET", b"half"]), Reply::Bulk(None));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), after_length);
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn pexpireat_uses_unix_milliseconds() {
    let server = Server::start();
    let mut client = Client::new(&server);
    let future = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
        + 60000;
    let future = future.to_string();
    assert_eq!(client.call(&[b"SET", b"key", b"value"]), ok());
    assert_eq!(
        client.call(&[b"PEXPIREAT", b"key", future.as_bytes()]),
        integer(1)
    );
    assert!(
        matches!(client.call(&[b"PTTL", b"key"]), Reply::Integer(value) if value > 0 && value <= 60000)
    );
    assert_eq!(client.call(&[b"PEXPIREAT", b"key", b"1"]), integer(1));
    assert_eq!(client.call(&[b"GET", b"key"]), Reply::Bulk(None));
}

#[test]
fn aof_restores_transaction_results_and_eviction() {
    let path = path();
    let filename = path.to_str().unwrap();
    let value = vec![b'x'; 100];
    {
        let server = Server::start_with(&[
            "--appendonly",
            filename,
            "--maxmemory",
            "330",
            "--maxmemory-policy",
            "allkeys-lru",
        ]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"MULTI"]), ok());
        assert_eq!(
            client.call(&[b"SET", b"a", &value]),
            Reply::Simple(b"QUEUED".to_vec())
        );
        assert_eq!(
            client.call(&[b"SET", b"b", &value]),
            Reply::Simple(b"QUEUED".to_vec())
        );
        assert_eq!(client.call(&[b"EXEC"]), array(vec![ok(), ok()]));
        assert_eq!(client.call(&[b"SET", b"c", &value]), ok());
        assert_eq!(client.call(&[b"GET", b"a"]), Reply::Bulk(None));
    }
    {
        let server = Server::start_with(&[
            "--appendonly",
            filename,
            "--maxmemory",
            "330",
            "--maxmemory-policy",
            "allkeys-lru",
        ]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"a"]), Reply::Bulk(None));
        assert_eq!(client.call(&[b"GET", b"b"]), bulk(&value));
        assert_eq!(client.call(&[b"GET", b"c"]), bulk(&value));
    }
    std::fs::remove_file(path).unwrap();
}

#[cfg(unix)]
#[test]
fn aof_write_failure_returns_misconf_and_keeps_the_connection() {
    use std::os::unix::fs::PermissionsExt;

    let path = path();
    let filename = path.to_str().unwrap().to_owned();
    let server = Server::start_with(&["--appendonly", &filename]);
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"SET", b"before", b"1"]), ok());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();

    assert!(matches!(
        client.call(&[b"SET", b"after", b"2"]),
        Reply::Error(message) if message.starts_with(b"MISCONF")
    ));
    assert_eq!(client.call(&[b"GET", b"after"]), bulk(b"2"));
    assert!(matches!(
        client.call(&[b"SET", b"again", b"3"]),
        Reply::Error(message) if message.starts_with(b"MISCONF")
    ));

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn empty_aof_frames_are_skipped_during_replay() {
    let path = path();
    std::fs::write(
        &path,
        b"*1\r\n$5\r\nMULTI\r\n*0\r\n*3\r\n$3\r\nSET\r\n$1\r\na\r\n$1\r\n1\r\n*1\r\n$4\r\nEXEC\r\n",
    )
    .unwrap();
    let server = Server::start_with(&["--appendonly", path.to_str().unwrap()]);
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"GET", b"a"]), bulk(b"1"));
    drop(server);
    let _ = std::fs::remove_file(path);
}

#[test]
fn hgetex_options_after_fields_survive_a_restart() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"HSET", b"h", b"f", b"v"]), integer(1));
        assert_eq!(
            client.call(&[b"HGETEX", b"h", b"FIELDS", b"1", b"f", b"EX", b"100"]),
            array(vec![bulk(b"v")])
        );
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert!(matches!(
            client.call(&[b"HTTL", b"h", b"FIELDS", b"1", b"f"]),
            Reply::Array(Some(rows)) if matches!(rows[0], Reply::Integer(ttl) if ttl > 0)
        ));
    }
    let _ = std::fs::remove_file(path);
}

#[test]
fn aof_clamps_legacy_out_of_range_field_deadlines() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"HSET", b"h", b"f", b"v"]), integer(1));
    }
    // A build that predates the deadline cap could append this value.
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(
        b"*1\r\n$5\r\nMULTI\r\n*6\r\n$10\r\nHPEXPIREAT\r\n$1\r\nh\r\n$15\r\n101795017799627\r\n$6\r\nFIELDS\r\n$1\r\n1\r\n$1\r\nf\r\n*1\r\n$4\r\nEXEC\r\n",
    )
    .unwrap();
    file.write_all(
        b"*1\r\n$5\r\nMULTI\r\n*6\r\n$9\r\nHEXPIREAT\r\n$1\r\nh\r\n$15\r\n101795017799627\r\n$6\r\nFIELDS\r\n$1\r\n1\r\n$1\r\nf\r\n*1\r\n$4\r\nEXEC\r\n",
    )
    .unwrap();
    drop(file);
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"HEXISTS", b"h", b"f"]), integer(1));
        assert!(matches!(
            client.call(&[b"HTTL", b"h", b"FIELDS", b"1", b"f"]),
            Reply::Array(Some(rows)) if matches!(rows[0], Reply::Integer(ttl) if ttl > 0)
        ));
    }
    let _ = std::fs::remove_file(path);
}

#[test]
fn short_write_keeps_memory_and_restart_discards_the_partial_transaction() {
    let path = path();
    let filename = path.to_str().unwrap();
    let safe_length;
    {
        let server = Server::start_with_env(
            &["--appendonly", filename],
            &[("RERU_AOF_FAULTS", "short_write=2,truncate=1")],
        );
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"a", b"1", b"PX", b"60000"]), ok());
        safe_length = std::fs::metadata(&path).unwrap().len();

        assert!(matches!(
            client.call(&[b"SET", b"b", b"2"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));
        assert_eq!(client.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
        assert_eq!(client.call(&[b"GET", b"b"]), bulk(b"2"));
        assert!(std::fs::metadata(&path).unwrap().len() > safe_length);

        let info = persistence_info(&mut client);
        info_has(&info, "aof_last_write_status", "err");
        info_has(&info, "aof_write_state", "repairable");
        info_has(&info, "aof_write_failures", 1);
        info_has(&info, "aof_last_synced_size", safe_length);
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"a"]), bulk(b"1"));
        assert!(
            matches!(client.call(&[b"PTTL", b"a"]), Reply::Integer(ttl) if ttl > 0 && ttl <= 60000)
        );
        assert_eq!(client.call(&[b"GET", b"b"]), Reply::Bulk(None));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn failed_sync_repairs_on_the_next_write_and_requeues_the_failed_key() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with_env(
            &["--appendonly", filename],
            &[("RERU_AOF_FAULTS", "sync=2")],
        );
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"a", b"1"]), ok());
        let safe_length = std::fs::metadata(&path).unwrap().len();
        assert!(matches!(
            client.call(&[b"SET", b"b", b"2"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), safe_length);
        assert_eq!(client.call(&[b"SET", b"c", b"3"]), ok());
        let info = persistence_info(&mut client);
        info_has(&info, "aof_last_write_status", "ok");
        info_has(&info, "aof_write_state", "ok");
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"a"]), bulk(b"1"));
        assert_eq!(client.call(&[b"GET", b"b"]), bulk(b"2"));
        assert_eq!(client.call(&[b"GET", b"c"]), bulk(b"3"));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn expiry_while_aof_failed_does_not_append_after_unverified_tail() {
    let path = path();
    let filename = path.to_str().unwrap();
    let safe_length;
    let unverified_length;
    {
        let server = Server::start_with_env(
            &["--appendonly", filename],
            &[("RERU_AOF_FAULTS", "sync=3,truncate=1")],
        );
        let mut client = Client::new(&server);
        assert_eq!(
            client.call(&[b"SET", b"expired", b"short", b"PX", b"250"]),
            ok()
        );
        assert_eq!(
            client.call(&[b"SET", b"keeper", b"live", b"PX", b"60000"]),
            ok()
        );
        safe_length = std::fs::metadata(&path).unwrap().len();
        assert!(matches!(
            client.call(&[b"SET", b"failed", b"visible"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));
        unverified_length = std::fs::metadata(&path).unwrap().len();
        assert!(unverified_length > safe_length);

        std::thread::sleep(std::time::Duration::from_millis(350));
        assert_eq!(client.call(&[b"GET", b"expired"]), Reply::Bulk(None));
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), unverified_length);
        let info = persistence_info(&mut client);
        info_has(&info, "aof_write_state", "repairable");
        info_has(&info, "aof_last_synced_size", safe_length);

        assert_eq!(client.call(&[b"SET", b"recovered", b"yes"]), ok());
        let info = persistence_info(&mut client);
        info_has(&info, "aof_write_state", "ok");
        info_has(&info, "aof_write_failures", 1);
        let bytes = std::fs::read(&path).unwrap();
        let deletion = b"*2\r\n$3\r\nDEL\r\n$7\r\nexpired\r\n";
        assert_eq!(
            bytes
                .windows(deletion.len())
                .filter(|window| *window == deletion)
                .count(),
            2
        );
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"expired"]), Reply::Bulk(None));
        assert_eq!(client.call(&[b"GET", b"keeper"]), bulk(b"live"));
        assert!(
            matches!(client.call(&[b"PTTL", b"keeper"]), Reply::Integer(ttl) if ttl > 0 && ttl <= 60000)
        );
        assert_eq!(client.call(&[b"GET", b"recovered"]), bulk(b"yes"));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn failed_exec_with_expire_commands_is_all_or_nothing_after_restart() {
    let path = path();
    let filename = path.to_str().unwrap();
    let safe_length;
    {
        let server = Server::start_with_env(
            &["--appendonly", filename],
            &[("RERU_AOF_FAULTS", "sync=2,truncate=1")],
        );
        let mut client = Client::new(&server);
        assert_eq!(
            client.call(&[b"SET", b"acknowledged", b"prefix", b"PX", b"60000"]),
            ok()
        );
        safe_length = std::fs::metadata(&path).unwrap().len();
        assert_eq!(client.call(&[b"MULTI"]), ok());
        assert_eq!(
            client.call(&[b"SET", b"k", b"v"]),
            Reply::Simple(b"QUEUED".to_vec())
        );
        assert_eq!(
            client.call(&[b"PEXPIRE", b"k", b"60000"]),
            Reply::Simple(b"QUEUED".to_vec())
        );
        assert_eq!(
            client.call(&[b"SET", b"j", b"w"]),
            Reply::Simple(b"QUEUED".to_vec())
        );
        assert!(matches!(
            client.call(&[b"EXEC"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));
        assert_eq!(client.call(&[b"GET", b"k"]), bulk(b"v"));
        assert_eq!(client.call(&[b"GET", b"j"]), bulk(b"w"));
        assert!(std::fs::metadata(&path).unwrap().len() > safe_length);
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"k"]), Reply::Bulk(None));
        assert_eq!(client.call(&[b"GET", b"j"]), Reply::Bulk(None));
        assert_eq!(client.call(&[b"GET", b"acknowledged"]), bulk(b"prefix"));
        assert!(
            matches!(client.call(&[b"PTTL", b"acknowledged"]), Reply::Integer(ttl) if ttl > 0 && ttl <= 60000)
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), safe_length);
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn reads_stay_available_while_failed() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with_env(
            &["--appendonly", filename],
            &[("RERU_AOF_FAULTS", "short_write=2,truncate=20")],
        );
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"old", b"original"]), ok());
        assert!(matches!(
            client.call(&[b"SET", b"failed", b"visible"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));

        assert_eq!(client.call(&[b"GET", b"old"]), bulk(b"original"));
        assert_eq!(client.call(&[b"EXISTS", b"old"]), integer(1));
        assert_eq!(client.call(&[b"TTL", b"old"]), integer(-1));
        assert_eq!(client.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
        let info = persistence_info(&mut client);
        info_has(&info, "aof_write_state", "repairable");

        for command in [
            &[b"SET".as_slice(), b"old", b"changed"][..],
            &[b"INCR".as_slice(), b"counter"][..],
            &[b"HSET".as_slice(), b"hash", b"field", b"value"][..],
            &[b"LPUSH".as_slice(), b"list", b"value"][..],
            &[b"SADD".as_slice(), b"set", b"value"][..],
            &[b"ZADD".as_slice(), b"zset", b"1", b"member"][..],
            &[b"XADD".as_slice(), b"stream", b"1-0", b"field", b"value"][..],
            &[b"EXPIRE".as_slice(), b"old", b"60"][..],
            &[b"DEL".as_slice(), b"old"][..],
        ] {
            assert!(matches!(
                client.call(command),
                Reply::Error(message) if message.starts_with(b"MISCONF")
            ));
        }

        assert_eq!(client.call(&[b"GET", b"old"]), bulk(b"original"));
        assert_eq!(client.call(&[b"TTL", b"old"]), integer(-1));
        assert_eq!(client.call(&[b"EXISTS", b"counter"]), integer(0));
        assert_eq!(client.call(&[b"HLEN", b"hash"]), integer(0));
        assert_eq!(client.call(&[b"LLEN", b"list"]), integer(0));
        assert_eq!(client.call(&[b"SCARD", b"set"]), integer(0));
        assert_eq!(client.call(&[b"ZCARD", b"zset"]), integer(0));
        assert_eq!(client.call(&[b"XLEN", b"stream"]), integer(0));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn recovery_resumes_writes_after_successful_repair() {
    let path = path();
    let filename = path.to_str().unwrap();
    let recovered_length;
    {
        let server = Server::start_with_env(
            &["--appendonly", filename],
            &[("RERU_AOF_FAULTS", "sync=2,truncate=1")],
        );
        let mut client = Client::new(&server);
        assert_eq!(
            client.call(&[b"SET", b"acknowledged", b"prefix", b"PX", b"60000"]),
            ok()
        );
        assert!(matches!(
            client.call(&[b"SET", b"unacknowledged", b"visible"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));
        let info = persistence_info(&mut client);
        info_has(&info, "aof_write_state", "repairable");
        info_has(&info, "aof_write_failures", 1);

        assert_eq!(client.call(&[b"INCR", b"counter"]), integer(1));
        let info = persistence_info(&mut client);
        info_has(&info, "aof_write_state", "ok");
        info_has(&info, "aof_write_failures", 1);
        recovered_length = std::fs::metadata(&path).unwrap().len();
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"acknowledged"]), bulk(b"prefix"));
        assert!(
            matches!(client.call(&[b"PTTL", b"acknowledged"]), Reply::Integer(ttl) if ttl > 0 && ttl <= 60000)
        );
        assert_eq!(client.call(&[b"GET", b"unacknowledged"]), bulk(b"visible"));
        assert_eq!(client.call(&[b"GET", b"counter"]), bulk(b"1"));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), recovered_length);
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn repeated_failures_do_not_grow_the_file() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with_env(
            &["--appendonly", filename],
            &[("RERU_AOF_FAULTS", "short_write=2,truncate=20")],
        );
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"safe", b"prefix"]), ok());
        let safe_length = std::fs::metadata(&path).unwrap().len();
        let mut unverified_length = None;
        for index in 0..8 {
            let key = format!("failed-{index}");
            assert!(matches!(
                client.call(&[b"SET", key.as_bytes(), b"value"]),
                Reply::Error(message) if message.starts_with(b"MISCONF")
            ));
            let length = std::fs::metadata(&path).unwrap().len();
            assert!(length > safe_length);
            if let Some(first_length) = unverified_length {
                assert_eq!(length, first_length);
            } else {
                unverified_length = Some(length);
            }
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn unverified_batch_is_rejected_on_restart_when_sync_and_rollback_both_fail() {
    let path = path();
    let filename = path.to_str().unwrap();
    let safe_length;
    {
        let server = Server::start_with_env(
            &["--appendonly", filename],
            &[("RERU_AOF_FAULTS", "sync=2,truncate=1")],
        );
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"a", b"1", b"PX", b"60000"]), ok());
        safe_length = std::fs::metadata(&path).unwrap().len();
        assert_eq!(client.call(&[b"MULTI"]), ok());
        assert_eq!(
            client.call(&[b"SET", b"b", b"2"]),
            Reply::Simple(b"QUEUED".to_vec())
        );
        assert!(matches!(
            client.call(&[b"EXEC"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));
        assert_eq!(client.call(&[b"GET", b"b"]), bulk(b"2"));
        assert!(std::fs::metadata(&path).unwrap().len() > safe_length);
        let info = persistence_info(&mut client);
        info_has(&info, "aof_write_state", "repairable");
        info_has(&info, "aof_last_synced_size", safe_length);
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"a"]), bulk(b"1"));
        assert!(
            matches!(client.call(&[b"PTTL", b"a"]), Reply::Integer(ttl) if ttl > 0 && ttl <= 60000)
        );
        assert_eq!(client.call(&[b"GET", b"b"]), Reply::Bulk(None));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), safe_length);
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn failed_truncation_blocks_mutations_until_repair_succeeds() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with_env(
            &["--appendonly", filename],
            &[("RERU_AOF_FAULTS", "short_write=2,truncate=4")],
        );
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"a", b"1"]), ok());
        assert!(matches!(
            client.call(&[b"SET", b"b", b"2"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));
        for command in [
            &[b"SET".as_slice(), b"c", b"3"][..],
            &[b"DEL".as_slice(), b"a"][..],
            &[b"INCR".as_slice(), b"counter"][..],
        ] {
            assert!(matches!(
                client.call(command),
                Reply::Error(message) if message.starts_with(b"MISCONF")
            ));
        }
        assert_eq!(client.call(&[b"PING"]), Reply::Simple(b"PONG".to_vec()));
        assert_eq!(client.call(&[b"GET", b"c"]), Reply::Bulk(None));
        assert_eq!(client.call(&[b"GET", b"a"]), bulk(b"1"));
        assert_eq!(client.call(&[b"EXISTS", b"counter"]), integer(0));
        let info = persistence_info(&mut client);
        info_has(&info, "aof_last_write_status", "err");
        info_has(&info, "aof_write_state", "repairable");
        assert_eq!(client.call(&[b"SET", b"d", b"4"]), ok());
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"a"]), bulk(b"1"));
        assert_eq!(client.call(&[b"GET", b"b"]), bulk(b"2"));
        assert_eq!(client.call(&[b"GET", b"c"]), Reply::Bulk(None));
        assert_eq!(client.call(&[b"GET", b"d"]), bulk(b"4"));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn failed_aof_gates_exec_and_blocking_pop_before_mutation() {
    let path = path();
    let filename = path.to_str().unwrap();
    let server = Server::start_with_env(
        &["--appendonly", filename],
        &[("RERU_AOF_FAULTS", "short_write=2,truncate=3")],
    );
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"RPUSH", b"list", b"item"]), integer(1));
    assert!(matches!(
        client.call(&[b"SET", b"failed", b"value"]),
        Reply::Error(message) if message.starts_with(b"MISCONF")
    ));

    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(
        client.call(&[b"SET", b"queued", b"value"]),
        Reply::Simple(b"QUEUED".to_vec())
    );
    assert!(matches!(
        client.call(&[b"EXEC"]),
        Reply::Error(message) if message.starts_with(b"MISCONF")
    ));
    assert_eq!(client.call(&[b"GET", b"queued"]), Reply::Bulk(None));
    assert!(matches!(
        client.call(&[b"BLPOP", b"list", b"0"]),
        Reply::Error(message) if message.starts_with(b"MISCONF")
    ));
    assert_eq!(client.call(&[b"LLEN", b"list"]), integer(1));
    drop(server);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn failed_aof_gates_blocking_stream_group_before_delivery() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with_env(
            &["--appendonly", filename],
            &[("RERU_AOF_FAULTS", "short_write=4,truncate=10")],
        );
        let mut client = Client::new(&server);
        assert_eq!(
            client.call(&[b"XADD", b"stream", b"1-0", b"field", b"value"]),
            bulk(b"1-0")
        );
        assert_eq!(
            client.call(&[b"XGROUP", b"CREATE", b"stream", b"group", b"0"]),
            ok()
        );
        assert_eq!(client.call(&[b"SET", b"safe", b"prefix"]), ok());
        assert!(matches!(
            client.call(&[b"SET", b"failed", b"value"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));

        assert!(matches!(
            client.call(&[
                b"XREADGROUP",
                b"GROUP",
                b"group",
                b"consumer",
                b"BLOCK",
                b"0",
                b"STREAMS",
                b"stream",
                b">",
            ]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));
        let Reply::Array(Some(pending)) = client.call(&[b"XPENDING", b"stream", b"group"]) else {
            panic!("expected XPENDING summary")
        };
        assert_eq!(pending[0], integer(0));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn shortened_aof_requires_rewrite_before_writes_resume() {
    let path = path();
    let filename = path.to_str().unwrap();
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"old", b"kept"]), ok());
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(5)
            .unwrap();
        assert!(matches!(
            client.call(&[b"SET", b"blocked", b"1"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));
        assert!(matches!(
            client.call(&[b"SET", b"blocked-again", b"2"]),
            Reply::Error(message) if message.starts_with(b"MISCONF")
        ));
        assert_eq!(client.call(&[b"GET", b"old"]), bulk(b"kept"));
        assert_eq!(
            client.call(&[b"BGREWRITEAOF"]),
            Reply::Simple(b"Background append only file rewriting started".to_vec())
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let info = persistence_info(&mut client);
            if info.contains("aof_rewrite_in_progress:0")
                && info.contains("aof_rewrites:1")
                && info.contains("aof_last_write_status:ok")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "rewrite timed out:\n{info}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(client.call(&[b"SET", b"new", b"works"]), ok());
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"GET", b"old"]), bulk(b"kept"));
        assert_eq!(client.call(&[b"GET", b"new"]), bulk(b"works"));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn invalid_debug_fault_settings_are_ignored() {
    let path = path();
    let filename = path.to_str().unwrap();
    let server = Server::start_with_env(
        &["--appendonly", filename],
        &[("RERU_AOF_FAULTS", "bogus=1,short_write=x")],
    );
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"SET", b"normal", b"works"]), ok());
    let info = persistence_info(&mut client);
    info_has(&info, "aof_write_failures", 0);
    info_has(&info, "aof_last_write_status", "ok");
    drop(server);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn grown_strings_above_the_bulk_limit_survive_restart() {
    let path = path();
    let filename = path.to_str().unwrap();
    let first = vec![b'x'; 130 * 1024 * 1024];
    let second = vec![b'y'; 130 * 1024 * 1024];
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::with_read_timeout(&server, std::time::Duration::from_secs(30));
        assert_eq!(
            client.call(&[b"APPEND", b"gk", &first]),
            integer(130 * 1024 * 1024)
        );
        assert_eq!(
            client.call(&[b"APPEND", b"gk", &second]),
            integer(260 * 1024 * 1024)
        );
    }
    {
        let server = Server::start_with(&["--appendonly", filename]);
        let mut client = Client::with_read_timeout(&server, std::time::Duration::from_secs(30));
        assert_eq!(client.call(&[b"STRLEN", b"gk"]), integer(260 * 1024 * 1024));
        // Bytes and chunk order survive the split image.
        assert_eq!(
            client.call(&[b"GETRANGE", b"gk", b"136314878", b"136314881"]),
            bulk(b"xxyy")
        );
        assert_eq!(client.call(&[b"GETRANGE", b"gk", b"0", b"0"]), bulk(b"x"));
        assert_eq!(client.call(&[b"GETRANGE", b"gk", b"-1", b"-1"]), bulk(b"y"));
    }
    let _ = std::fs::remove_file(path);
}
