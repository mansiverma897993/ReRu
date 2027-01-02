#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
mod client;
mod common;

use client::{array, integer, ok, queued, Client, Reply};
use std::fs;
use std::net::TcpStream;
use std::process::Command;
use std::sync::atomic::{AtomicU16, Ordering};

const FIRST_ID: &str = "1111111111111111111111111111111111111111";

#[test]
fn sparse_array_migration_preserves_cursor_and_ttl() {
    let first_state = common::temp_path("reru-array-cluster-first", ".state");
    let second_state = common::temp_path("reru-array-cluster-second", ".state");
    let (a, b) = configured_pair(
        &["--cluster-state", first_state.to_str().unwrap()],
        &["--cluster-state", second_state.to_str().unwrap()],
    );
    let mut source = Client::new(&a);
    let mut target = Client::new(&b);
    let key = b"{bar}array\0";
    assert_eq!(
        source.call(&[b"ARSET", key, b"4294967296", b"value\0"]),
        integer(1)
    );
    assert_eq!(source.call(&[b"ARSEEK", key, b"99"]), integer(1));
    assert_eq!(source.call(&[b"PEXPIRE", key, b"60000"]), integer(1));
    assert_eq!(
        source.call(&[
            b"CLUSTER",
            b"SETSLOT",
            b"5061",
            b"MIGRATING",
            SECOND_ID.as_bytes()
        ]),
        ok()
    );
    assert_eq!(
        target.call(&[
            b"CLUSTER",
            b"SETSLOT",
            b"5061",
            b"IMPORTING",
            FIRST_ID.as_bytes()
        ]),
        ok()
    );
    assert_eq!(
        source.call(&[
            b"MIGRATE",
            b"127.0.0.1",
            b.port.to_string().as_bytes(),
            key,
            b"0",
            b"2000"
        ]),
        ok()
    );
    assert_eq!(
        source.call(&[
            b"CLUSTER",
            b"SETSLOT",
            b"5061",
            b"NODE",
            SECOND_ID.as_bytes()
        ]),
        ok()
    );
    assert_eq!(
        target.call(&[
            b"CLUSTER",
            b"SETSLOT",
            b"5061",
            b"NODE",
            SECOND_ID.as_bytes()
        ]),
        ok()
    );
    assert_eq!(target.call(&[b"ARNEXT", key]), integer(99));
    assert_eq!(
        target.call(&[b"ARGET", key, b"4294967296"]),
        Reply::Bulk(Some(b"value\0".to_vec()))
    );
    assert!(matches!(target.call(&[b"PTTL",key]),Reply::Integer(value) if value>0 && value<=60000));
    drop(a);
    drop(b);
    std::fs::remove_file(first_state).unwrap();
    std::fs::remove_file(second_state).unwrap();
}

#[test]
fn legacy_geo_store_routes_source_and_destination_keys() {
    let (a, _b) = pair();
    let mut c = Client::new(&a);
    assert_eq!(
        c.call(&[b"GEOADD", b"{bar}geo", b"13", b"38", b"STORE"]),
        integer(1)
    );
    for name in [b"GEORADIUS".as_slice(), b"GEORADIUSBYMEMBER"] {
        let mut query: Vec<&[u8]> = if name == b"GEORADIUS" {
            vec![name, b"{bar}geo", b"13", b"38", b"1", b"km"]
        } else {
            vec![name, b"{bar}geo", b"STORE", b"1", b"km"]
        };
        query.extend([b"STORE".as_slice(), b"{foo}out"]);
        assert_eq!(
            c.call(&query),
            Reply::Error(b"CROSSSLOT Keys in request don't hash to the same slot".to_vec())
        );
        *query.last_mut().unwrap() = b"{bar}out";
        assert_eq!(c.call(&query), integer(1));
    }
    assert_eq!(c.call(&[b"ZCARD", b"{bar}out"]), integer(1));
}

#[test]
fn sort_store_routes_source_and_destination_keys() {
    let (a, _b) = pair();
    let mut c = Client::new(&a);
    assert_eq!(
        c.call(&[b"RPUSH", b"{bar}list", b"2", b"1", b"3"]),
        integer(3)
    );
    let mut query: Vec<&[u8]> = vec![b"SORT", b"{bar}list", b"DESC", b"STORE", b"{foo}out"];
    assert_eq!(
        c.call(&query),
        Reply::Error(b"CROSSSLOT Keys in request don't hash to the same slot".to_vec())
    );
    *query.last_mut().unwrap() = b"{bar}out";
    assert_eq!(c.call(&query), integer(3));
    assert_eq!(
        c.call(&[b"LINDEX", b"{bar}out", b"0"]),
        Reply::Bulk(Some(b"3".to_vec()))
    );
    for name in [b"SORT".as_slice(), b"SORT_RO"] {
        assert!(
            matches!(c.call(&[name, b"{foo}list"]), Reply::Error(message) if message.starts_with(b"MOVED "))
        );
    }
}

#[test]
fn sort_patterns_have_to_stay_in_the_slot_of_the_key() {
    let (a, _b) = pair();
    let mut c = Client::new(&a);
    assert_eq!(c.call(&[b"RPUSH", b"{bar}list", b"1", b"2"]), integer(2));
    assert_eq!(
        c.call(&[b"MSET", b"{bar}w_1", b"4", b"{bar}w_2", b"3"]),
        ok()
    );
    let denied = |option: &str| {
        Reply::Error(
            format!(
                "ERR {option} option of SORT denied in Cluster mode when keys formed by the \
                 pattern may be in different slots."
            )
            .into_bytes(),
        )
    };
    let values = |values: &[&str]| {
        let bulk = |value: &&str| Reply::Bulk(Some(value.as_bytes().to_vec()));
        array(values.iter().map(bulk).collect())
    };
    for name in [b"SORT".as_slice(), b"SORT_RO"] {
        let mut sort = |options: &[&[u8]]| c.call(&[&[name, b"{bar}list"], options].concat());
        // Only a complete hash tag in front of the `*` keeps all keys together.
        for pattern in [
            b"w_*".as_slice(),
            b"bar*",
            b"*{bar}",
            b"{bar*}",
            b"{bar*",
            b"{}{bar}*",
            b"{foo}{bar}*",
            b"w_*->{bar}",
        ] {
            assert_eq!(sort(&[b"BY", pattern]), denied("BY"), "{pattern:?}");
            assert_eq!(sort(&[b"GET", pattern]), denied("GET"), "{pattern:?}");
        }
        assert_eq!(sort(&[b"BY", b"{bar}w_*"]), values(&["2", "1"]));
        assert_eq!(sort(&[b"GET", b"{bar}w_*"]), values(&["4", "3"]));
        assert_eq!(sort(&[b"DESC", b"GET", b"#"]), values(&["2", "1"]));
        // Without a `*` nothing is looked up. BY takes any such pattern, but
        // GET still wants the slot of the key.
        assert_eq!(sort(&[b"BY", b"nosort"]), values(&["1", "2"]));
        assert_eq!(sort(&[b"GET", b"plain"]), denied("GET"));
        assert_eq!(
            sort(&[b"GET", b"plain{bar}"]),
            array(vec![Reply::Bulk(None), Reply::Bulk(None)])
        );
        // Options are read from left to right, and the first error counts.
        assert_eq!(sort(&[b"BY", b"w_*", b"NOPE"]), denied("BY"));
        assert_eq!(
            sort(&[b"NOPE", b"BY", b"w_*"]),
            Reply::Error(b"ERR syntax error".to_vec())
        );
    }
}

const SECOND_ID: &str = "2222222222222222222222222222222222222222";

/// Cluster nodes must know both ports before they start, so they cannot use
/// `--port 0`. Take ports below the range that the system hands out for it.
///
/// Check a port by connecting, not by binding it. On macOS, a server that another
/// test starts at that moment can inherit the bound socket and keep the port.
fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    const FIRST: u16 = 20_000;
    const COUNT: u16 = 10_000;
    // Keep test processes that run at the same time well apart.
    let start = (std::process::id() % 100) as u16 * 100;
    loop {
        let offset = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(offset < COUNT, "no free port for a cluster node");
        let port = FIRST + (start + offset) % COUNT;
        if TcpStream::connect(("127.0.0.1", port)).is_err() {
            return port;
        }
    }
}

fn pair() -> (common::Server, common::Server) {
    configured_pair(&[], &[])
}

fn configured_pair(
    first_extra: &[&str],
    second_extra: &[&str],
) -> (common::Server, common::Server) {
    let first_port = free_port();
    let mut second_port = free_port();
    while first_port == second_port {
        second_port = free_port();
    }
    let first = format!("{FIRST_ID}@127.0.0.1:{first_port}@0-8191");
    let second = format!("{SECOND_ID}@127.0.0.1:{second_port}@8192-16383");
    let a = common::Server::start_with(
        &[
            &[
                "--port",
                &first_port.to_string(),
                "--cluster-node",
                &first,
                "--cluster-node",
                &second,
            ][..],
            first_extra,
        ]
        .concat(),
    );
    let b = common::Server::start_with(
        &[
            &[
                "--port",
                &second_port.to_string(),
                "--cluster-node",
                &first,
                "--cluster-node",
                &second,
            ][..],
            second_extra,
        ]
        .concat(),
    );
    (a, b)
}

#[test]
fn live_slot_migration_preserves_binary_keys_ttl_and_restart_topology() {
    let first_port = free_port();
    let second_port = free_port();
    let first = format!("{FIRST_ID}@127.0.0.1:{first_port}@0-8191");
    let second = format!("{SECOND_ID}@127.0.0.1:{second_port}@8192-16383");
    let first_state = common::temp_path("reru-cluster-first", ".state");
    let second_state = common::temp_path("reru-cluster-second", ".state");
    let first_data = common::temp_path("reru-cluster-first", ".snap");
    let second_data = common::temp_path("reru-cluster-second", ".snap");
    let first_args = [
        "--port",
        &first_port.to_string(),
        "--cluster-node",
        &first,
        "--cluster-node",
        &second,
        "--cluster-state",
        first_state.to_str().unwrap(),
        "--snapshot",
        first_data.to_str().unwrap(),
    ];
    let second_args = [
        "--port",
        &second_port.to_string(),
        "--cluster-node",
        &first,
        "--cluster-node",
        &second,
        "--cluster-state",
        second_state.to_str().unwrap(),
        "--snapshot",
        second_data.to_str().unwrap(),
    ];
    let key = b"{bar}:binary\0";
    let target = format!("127.0.0.1:{second_port}");
    {
        let a = common::Server::start_with(&first_args);
        let b = common::Server::start_with(&second_args);
        let mut source = Client::new(&a);
        let mut dest = Client::new(&b);
        assert_eq!(source.call(&[b"SET", key, b"\0\xff\r\n"]), ok());
        assert_eq!(source.call(&[b"PEXPIRE", key, b"30000"]), integer(1));
        assert_eq!(
            source.call(&[b"RPUSH", b"{bar}:list", b"a", b"b"]),
            integer(2)
        );
        assert_eq!(
            source.call(&[b"HSET", b"{bar}:hash", b"f", b"v"]),
            integer(1)
        );
        assert_eq!(
            source.call(&[b"ZADD", b"{bar}:zset", b"1", b"m"]),
            integer(1)
        );
        assert_eq!(
            source.call(&[b"VADD", b"{bar}:vector", b"VALUES", b"2", b"1", b"0", b"m"]),
            integer(1)
        );
        assert_eq!(
            source.call(&[b"VADD", b"{bar}:attr", b"VALUES", b"2", b"1", b"0", b"m"]),
            integer(1)
        );
        assert_eq!(
            source.call(&[b"VSETATTR", b"{bar}:attr", b"m", b"{\"n\":1}\0"]),
            integer(1)
        );
        assert!(matches!(
            source.call(&[b"XADD", b"{bar}:stream", b"*", b"f", b"v"]),
            Reply::Bulk(Some(_))
        ));
        assert_eq!(source.call(&[b"SET", b"{bar}:race", b"0"]), ok());
        assert_eq!(source.call(&[b"SET", b"{bar}:conflict", b"source"]), ok());
        assert_eq!(
            source.call(&[b"CLUSTER", b"SETSLOT", b"16384", b"STABLE"]),
            Reply::Error(b"ERR Invalid or out of range slot".to_vec())
        );
        assert_eq!(
            source.call(&[b"CLUSTER", b"SETSLOT", b"5061", b"BAD"]),
            Reply::Error(
                b"ERR Invalid CLUSTER SETSLOT action or number of arguments. Try CLUSTER HELP"
                    .to_vec()
            )
        );
        assert_eq!(
            source.call(&[b"CLUSTER", b"SETSLOT", b"5061", b"MIGRATING", b"not-a-node"]),
            Reply::Error(b"ERR I don't know about node not-a-node".to_vec())
        );
        assert_eq!(
            dest.call(&[
                b"CLUSTER",
                b"SETSLOT",
                b"5061",
                b"IMPORTING",
                FIRST_ID.as_bytes()
            ]),
            ok()
        );
        assert_eq!(
            source.call(&[
                b"CLUSTER",
                b"SETSLOT",
                b"5061",
                b"MIGRATING",
                SECOND_ID.as_bytes()
            ]),
            ok()
        );
        let writer = std::thread::spawn(move || {
            let mut client = Client::on_port(first_port);
            let mut last = b"0".to_vec();
            for number in 1..=100 {
                let value = number.to_string().into_bytes();
                match client.call(&[b"SET", b"{bar}:race", &value]) {
                    reply if reply == ok() => last = value,
                    Reply::Error(error) if error.starts_with(b"ASK 5061 ") => break,
                    reply => panic!("unexpected concurrent write reply: {reply:?}"),
                }
            }
            last
        });
        assert_eq!(
            source.call(&[
                b"MIGRATE",
                b"127.0.0.1",
                second_port.to_string().as_bytes(),
                b"{bar}:race",
                b"0",
                b"1000"
            ]),
            ok()
        );
        let last_write = writer.join().unwrap();
        assert_eq!(dest.call(&[b"ASKING"]), ok());
        assert_eq!(
            dest.call(&[b"GET", b"{bar}:race"]),
            Reply::Bulk(Some(last_write))
        );
        assert_eq!(dest.call(&[b"ASKING"]), ok());
        assert_eq!(dest.call(&[b"SET", b"{bar}:conflict", b"target"]), ok());
        assert_eq!(
            source.call(&[
                b"MIGRATE",
                b"127.0.0.1",
                second_port.to_string().as_bytes(),
                b"{bar}:conflict",
                b"0",
                b"1000"
            ]),
            Reply::Error(b"BUSYKEY Target key name already exists.".to_vec())
        );
        assert_eq!(
            source.call(&[b"GET", b"{bar}:conflict"]),
            Reply::Bulk(Some(b"source".to_vec()))
        );
        assert_eq!(dest.call(&[b"ASKING"]), ok());
        assert_eq!(dest.call(&[b"DEL", b"{bar}:conflict"]), integer(1));
        assert_eq!(
            source.call(&[
                b"MIGRATE",
                b"127.0.0.1",
                second_port.to_string().as_bytes(),
                b"{bar}:conflict",
                b"0",
                b"1000"
            ]),
            ok()
        );
        assert_eq!(
            source.call(&[b"GET", b"{bar}:absent"]),
            Reply::Error(format!("ASK 5061 {target}").into_bytes())
        );
        assert_eq!(
            dest.call(&[b"GET", key]),
            Reply::Error(format!("MOVED 5061 127.0.0.1:{first_port}").into_bytes())
        );
        assert_eq!(dest.call(&[b"ASKING"]), ok());
        assert_eq!(dest.call(&[b"MULTI"]), ok());
        assert_eq!(dest.call(&[b"GET", key]), queued());
        assert_eq!(dest.call(&[b"EXEC"]), array(vec![Reply::Bulk(None)]));
        assert_eq!(
            dest.call(&[b"GET", key]),
            Reply::Error(format!("MOVED 5061 127.0.0.1:{first_port}").into_bytes())
        );
        assert_eq!(dest.call(&[b"ASKING"]), ok());
        assert_eq!(dest.call(&[b"GET", key]), Reply::Bulk(None));
        assert_eq!(
            dest.call(&[b"GET", key]),
            Reply::Error(format!("MOVED 5061 127.0.0.1:{first_port}").into_bytes())
        );
        assert_eq!(
            source.call(&[b"MGET", key, b"{bar}:absent"]),
            Reply::Error(b"TRYAGAIN Multiple keys request during rehashing of slot".to_vec())
        );
        assert_eq!(
            source.call(&[
                b"MIGRATE",
                b"127.0.0.1",
                second_port.to_string().as_bytes(),
                b"{bar}:missing",
                b"0",
                b"1000"
            ]),
            Reply::Simple(b"NOKEY".to_vec())
        );
        assert_eq!(
            source.call(&[b"MIGRATE", b"127.0.0.1", b"bad", key, b"0", b"1000"]),
            Reply::Error(b"ERR invalid target port".to_vec())
        );
        assert_eq!(
            source.call(&[b"MIGRATE", b"127.0.0.1", b"1234", key, b"1", b"1000"]),
            Reply::Error(b"ERR MIGRATE only supports database 0".to_vec())
        );
        assert_eq!(source.call(&[b"MULTI"]), ok());
        assert_eq!(
            source.call(&[b"GET", b"{bar}:absent"]),
            Reply::Error(format!("ASK 5061 {target}").into_bytes())
        );
        assert_eq!(
            source.call(&[b"EXEC"]),
            Reply::Error(b"EXECABORT Transaction discarded because of previous errors.".to_vec())
        );
        drop(dest);
        drop(b);
        assert_eq!(
            source.call(&[
                b"MIGRATE",
                b"127.0.0.1",
                second_port.to_string().as_bytes(),
                key,
                b"0",
                b"100"
            ]),
            Reply::Error(b"IOERR error or timeout writing to target instance".to_vec())
        );
        assert_eq!(
            source.call(&[b"GET", key]),
            Reply::Bulk(Some(b"\0\xff\r\n".to_vec()))
        );
        let b = common::Server::start_with(&second_args);
        let mut dest = Client::new(&b);
        assert_eq!(
            dest.call(&[
                b"CONFIG",
                b"SET",
                b"maxmemory",
                b"1",
                b"maxmemory-policy",
                b"allkeys-random"
            ]),
            ok()
        );
        assert_eq!(
            source.call(&[
                b"MIGRATE",
                b"127.0.0.1",
                second_port.to_string().as_bytes(),
                key,
                b"0",
                b"1000"
            ]),
            Reply::Error(b"OOM command not allowed when used memory > 'maxmemory'.".to_vec())
        );
        assert_eq!(
            source.call(&[b"GET", key]),
            Reply::Bulk(Some(b"\0\xff\r\n".to_vec()))
        );
        assert_eq!(dest.call(&[b"CONFIG", b"SET", b"maxmemory", b"0"]), ok());
        drop(dest);
        assert_eq!(
            source.call(&[
                b"MIGRATE",
                b"127.0.0.1",
                second_port.to_string().as_bytes(),
                key,
                b"0",
                b"1000"
            ]),
            ok()
        );
        assert_eq!(
            source.call(&[b"GET", key]),
            Reply::Error(format!("ASK 5061 {target}").into_bytes())
        );
        drop(b);
        let b = common::Server::start_with(&second_args);
        let mut dest = Client::new(&b);
        for other in [
            b"{bar}:list".as_slice(),
            b"{bar}:hash",
            b"{bar}:zset",
            b"{bar}:vector",
            b"{bar}:attr",
            b"{bar}:stream",
        ] {
            assert_eq!(
                source.call(&[
                    b"MIGRATE",
                    b"127.0.0.1",
                    second_port.to_string().as_bytes(),
                    other,
                    b"0",
                    b"1000"
                ]),
                ok()
            );
        }
        assert_eq!(dest.call(&[b"ASKING"]), ok());
        assert_eq!(
            dest.call(&[b"GET", key]),
            Reply::Bulk(Some(b"\0\xff\r\n".to_vec()))
        );
        assert_eq!(
            dest.call(&[
                b"CLUSTER",
                b"SETSLOT",
                b"5061",
                b"NODE",
                SECOND_ID.as_bytes()
            ]),
            ok()
        );
        assert_eq!(
            source.call(&[
                b"CLUSTER",
                b"SETSLOT",
                b"5061",
                b"NODE",
                SECOND_ID.as_bytes()
            ]),
            ok()
        );
        assert_eq!(
            source.call(&[b"GET", key]),
            Reply::Error(format!("MOVED 5061 {target}").into_bytes())
        );
        for c in [&mut source, &mut dest] {
            let Reply::Array(Some(ranges)) = c.call(&[b"CLUSTER", b"SLOTS"]) else {
                panic!("expected SLOTS array")
            };
            assert_eq!(ranges.len(), 4);
            let Reply::Array(Some(moved)) = &ranges[1] else {
                panic!("expected migrated slot")
            };
            assert_eq!(moved[0], integer(5061));
            assert_eq!(moved[1], integer(5061));
            let Reply::Array(Some(node)) = &moved[2] else {
                panic!("expected node")
            };
            assert_eq!(node[2], Reply::Bulk(Some(SECOND_ID.as_bytes().to_vec())));
        }
        let Reply::Integer(ttl) = dest.call(&[b"PTTL", key]) else {
            panic!("expected TTL")
        };
        assert!((1..=30000).contains(&ttl));
        assert_eq!(
            dest.call(&[b"LRANGE", b"{bar}:list", b"0", b"-1"]),
            array(vec![
                Reply::Bulk(Some(b"a".to_vec())),
                Reply::Bulk(Some(b"b".to_vec()))
            ])
        );
        assert_eq!(
            dest.call(&[b"HGET", b"{bar}:hash", b"f"]),
            Reply::Bulk(Some(b"v".to_vec()))
        );
        assert_eq!(
            dest.call(&[b"ZSCORE", b"{bar}:zset", b"m"]),
            Reply::Bulk(Some(b"1".to_vec()))
        );
        assert_eq!(
            dest.call(&[b"TYPE", b"{bar}:vector"]),
            Reply::Simple(b"vectorset".to_vec())
        );
        assert_eq!(
            dest.call(&[b"VGETATTR", b"{bar}:attr", b"m"]),
            Reply::Bulk(Some(b"{\"n\":1}\0".to_vec()))
        );
        assert_eq!(dest.call(&[b"XLEN", b"{bar}:stream"]), integer(1));
    }
    {
        let a = common::Server::start_with(&first_args);
        let b = common::Server::start_with(&second_args);
        let mut source = Client::new(&a);
        let mut dest = Client::new(&b);
        assert_eq!(
            source.call(&[b"GET", key]),
            Reply::Error(format!("MOVED 5061 {target}").into_bytes())
        );
        assert_eq!(
            dest.call(&[b"GET", key]),
            Reply::Bulk(Some(b"\0\xff\r\n".to_vec()))
        );
        assert_eq!(
            dest.call(&[b"HGET", b"{bar}:hash", b"f"]),
            Reply::Bulk(Some(b"v".to_vec()))
        );
        assert_eq!(
            dest.call(&[b"TYPE", b"{bar}:vector"]),
            Reply::Simple(b"vectorset".to_vec())
        );
        assert_eq!(
            dest.call(&[b"VGETATTR", b"{bar}:attr", b"m"]),
            Reply::Bulk(Some(b"{\"n\":1}\0".to_vec()))
        );
        assert_eq!(dest.call(&[b"XLEN", b"{bar}:stream"]), integer(1));
    }
    for path in [first_state, second_state, first_data, second_data] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn standalone_mode_is_unchanged() {
    let server = common::Server::start();
    let mut client = Client::new(&server);
    assert_eq!(client.call(&[b"SET", b"foo", b"standalone"]), ok());
    assert_eq!(
        client.call(&[b"GET", b"foo"]),
        Reply::Bulk(Some(b"standalone".to_vec()))
    );
    assert_eq!(
        client.call(&[b"CLUSTER", b"KEYSLOT", b"foo"]),
        Reply::Error(b"ERR This instance has cluster support disabled".to_vec())
    );
}

#[test]
fn slots_and_binary_hash_tags_match_redis_vectors() {
    let (a, _) = pair();
    let mut client = Client::new(&a);
    assert_eq!(
        client.call(&[b"CLUSTER", b"KEYSLOT", b"foo"]),
        integer(12182)
    );
    assert_eq!(
        client.call(&[b"CLUSTER", b"KEYSLOT", b"bar"]),
        integer(5061)
    );
    assert_eq!(
        client.call(&[b"CLUSTER", b"KEYSLOT", b"{user1000}.following"]),
        integer(3443)
    );
    assert_eq!(
        client.call(&[b"CLUSTER", b"KEYSLOT", b"{user1000}.followers"]),
        integer(3443)
    );
    assert_eq!(
        client.call(&[b"CLUSTER", b"KEYSLOT", b"a\0b"]),
        integer(8383)
    );
    assert_eq!(
        client.call(&[b"CLUSTER", b"KEYSLOT"]),
        Reply::Error(b"ERR wrong number of arguments for 'cluster|keyslot' command".to_vec())
    );
    assert_eq!(
        client.call(&[b"CLUSTER", b"BOGUS"]),
        Reply::Error(b"ERR unknown subcommand 'BOGUS'. Try CLUSTER HELP.".to_vec())
    );
}

#[test]
fn static_nodes_route_keys_and_reject_cross_slot_writes() {
    let (a, b) = pair();
    let mut left = Client::new(&a);
    let mut right = Client::new(&b);
    let left_endpoint = format!("127.0.0.1:{}", a.port);
    let right_endpoint = format!("127.0.0.1:{}", b.port);

    assert_eq!(left.call(&[b"SET", b"bar", b"left"]), ok());
    assert_eq!(left.call(&[b"SET", b"{bar}:other", b"same-slot"]), ok());
    assert_eq!(right.call(&[b"SET", b"foo", b"right"]), ok());
    assert_eq!(
        left.call(&[b"GET", b"foo"]),
        Reply::Error(format!("MOVED 12182 {right_endpoint}").into_bytes())
    );
    assert_eq!(
        right.call(&[b"GET", b"bar"]),
        Reply::Error(format!("MOVED 5061 {left_endpoint}").into_bytes())
    );
    assert_eq!(
        left.call(&[b"OBJECT", b"ENCODING", b"foo"]),
        Reply::Error(format!("MOVED 12182 {right_endpoint}").into_bytes())
    );
    assert_eq!(
        right.call(&[b"OBJECT", b"REFCOUNT", b"bar"]),
        Reply::Error(format!("MOVED 5061 {left_endpoint}").into_bytes())
    );
    assert_eq!(
        left.call(&[b"LMOVEM", b"bar", b"foo", b"LEFT", b"LEFT"]),
        Reply::Error(b"CROSSSLOT Keys in request don't hash to the same slot".to_vec())
    );
    assert_eq!(
        left.call(&[b"LMOVEM", b"{bar}:from", b"{bar}:to", b"LEFT", b"LEFT"]),
        Reply::Array(None)
    );
    assert_eq!(
        left.call(&[b"LCS", b"bar", b"foo"]),
        Reply::Error(b"CROSSSLOT Keys in request don't hash to the same slot".to_vec())
    );
    assert!(matches!(
        left.call(&[b"LCS", b"bar", b"{bar}:other"]),
        Reply::Bulk(Some(_))
    ));
    assert_eq!(
        left.call(&[b"MGET", b"bar", b"foo"]),
        Reply::Error(b"CROSSSLOT Keys in request don't hash to the same slot".to_vec())
    );
    assert_eq!(
        left.call(&[b"MSET", b"bar", b"changed", b"foo", b"bad"]),
        Reply::Error(b"CROSSSLOT Keys in request don't hash to the same slot".to_vec())
    );
    assert_eq!(
        left.call(&[b"WATCH", b"foo"]),
        Reply::Error(format!("MOVED 12182 {right_endpoint}").into_bytes())
    );
    assert_eq!(left.call(&[b"SELECT", b"0"]), ok());
    assert_eq!(
        left.call(&[b"SELECT", b"1"]),
        Reply::Error(b"ERR SELECT is not allowed in cluster mode".to_vec())
    );
    assert_eq!(
        left.call(&[b"GET", b"bar"]),
        Reply::Bulk(Some(b"left".to_vec()))
    );
    assert_eq!(
        right.call(&[b"GET", b"foo"]),
        Reply::Bulk(Some(b"right".to_vec()))
    );
}

#[test]
fn transaction_cross_slot_is_rejected_before_any_write() {
    let (a, b) = pair();
    let mut client = Client::new(&a);
    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(client.call(&[b"SET", b"bar", b"one"]), queued());
    assert_eq!(client.call(&[b"SET", b"abc", b"two"]), queued());
    assert_eq!(
        client.call(&[b"EXEC"]),
        Reply::Error(b"CROSSSLOT Keys in request don't hash to the same slot".to_vec())
    );
    assert_eq!(client.call(&[b"GET", b"bar"]), Reply::Bulk(None));
    assert_eq!(client.call(&[b"MULTI"]), ok());
    assert_eq!(
        client.call(&[b"SET", b"foo", b"remote"]),
        Reply::Error(format!("MOVED 12182 127.0.0.1:{}", b.port).into_bytes())
    );
    assert_eq!(
        client.call(&[b"EXEC"]),
        Reply::Error(b"EXECABORT Transaction discarded because of previous errors.".to_vec())
    );
}

#[test]
fn topology_replies_report_both_slot_owners() {
    let (a, b) = pair();
    let mut client = Client::new(&a);
    let node = |server: &common::Server, id: &str| {
        array(vec![
            Reply::Bulk(Some(b"127.0.0.1".to_vec())),
            integer(i64::from(server.port)),
            Reply::Bulk(Some(id.as_bytes().to_vec())),
            array(vec![]),
        ])
    };
    assert_eq!(
        client.call(&[b"CLUSTER", b"SLOTS"]),
        array(vec![
            array(vec![integer(0), integer(8191), node(&a, FIRST_ID)]),
            array(vec![integer(8192), integer(16383), node(&b, SECOND_ID)]),
        ])
    );
    let shard = |start: i64, end: i64, server: &common::Server, id: &str| {
        array(vec![
            Reply::Bulk(Some(b"slots".to_vec())),
            array(vec![integer(start), integer(end)]),
            Reply::Bulk(Some(b"nodes".to_vec())),
            array(vec![array(vec![
                Reply::Bulk(Some(b"id".to_vec())),
                Reply::Bulk(Some(id.as_bytes().to_vec())),
                Reply::Bulk(Some(b"port".to_vec())),
                integer(i64::from(server.port)),
                Reply::Bulk(Some(b"ip".to_vec())),
                Reply::Bulk(Some(b"127.0.0.1".to_vec())),
                Reply::Bulk(Some(b"endpoint".to_vec())),
                Reply::Bulk(Some(b"127.0.0.1".to_vec())),
                Reply::Bulk(Some(b"role".to_vec())),
                Reply::Bulk(Some(b"master".to_vec())),
                Reply::Bulk(Some(b"replication-offset".to_vec())),
                integer(0),
                Reply::Bulk(Some(b"health".to_vec())),
                Reply::Bulk(Some(b"online".to_vec())),
            ])]),
        ])
    };
    assert_eq!(
        client.call(&[b"CLUSTER", b"SHARDS"]),
        array(vec![
            shard(0, 8191, &a, FIRST_ID),
            shard(8192, 16383, &b, SECOND_ID)
        ])
    );
    let Reply::Array(Some(hello)) = client.call(&[b"HELLO", b"2"]) else {
        panic!("expected HELLO array");
    };
    assert!(hello.windows(2).any(|pair| {
        pair == [
            Reply::Bulk(Some(b"mode".to_vec())),
            Reply::Bulk(Some(b"cluster".to_vec())),
        ]
    }));
}

#[test]
fn invalid_or_incomplete_static_maps_fail_at_startup() {
    let examples = [
        (
            format!("{FIRST_ID}@127.0.0.1:7001@0-8191"),
            format!("{SECOND_ID}@127.0.0.1:7002@8191-16383"),
        ),
        (
            format!("{FIRST_ID}@127.0.0.1:7001@0-8190"),
            format!("{SECOND_ID}@127.0.0.1:7002@8192-16383"),
        ),
        (
            format!("{FIRST_ID}@127.0.0.1:7001@0-8191"),
            format!("{FIRST_ID}@127.0.0.1:7002@8192-16383"),
        ),
    ];
    for (first, second) in examples {
        let output = Command::new(env!("CARGO_BIN_EXE_reru"))
            .args([
                "--port",
                "0",
                "--cluster-node",
                &first,
                "--cluster-node",
                &second,
            ])
            .output()
            .unwrap();
        assert!(!output.status.success(), "invalid map was accepted");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("cluster slots must be complete and disjoint with unique nodes"),
            "unexpected error: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn persisted_keys_outside_the_local_slots_are_rejected() {
    let path = common::temp_path("reru-cluster", ".snap");
    let path_str = path.to_str().unwrap();
    {
        let server = common::Server::start_with(&["--snapshot", path_str]);
        let mut client = Client::new(&server);
        assert_eq!(client.call(&[b"SET", b"foo", b"remote"]), ok());
    }
    let port = free_port();
    let first = format!("{FIRST_ID}@127.0.0.1:{port}@0-8191");
    let second = format!("{SECOND_ID}@127.0.0.1:1@8192-16383");
    let output = Command::new(env!("CARGO_BIN_EXE_reru"))
        .args([
            "--port",
            &port.to_string(),
            "--snapshot",
            path_str,
            "--cluster-node",
            &first,
            "--cluster-node",
            &second,
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("persisted dataset contains a key outside local cluster slots"));
    fs::remove_file(path).unwrap();
}

#[test]
fn commandstats_counts_redirects_as_rejected_calls() {
    let (a, _b) = configured_pair(&[], &[]);
    let mut client = Client::new(&a);
    for (command, prefix) in [
        (&[b"GET".as_slice(), b"foo"][..], b"MOVED ".as_slice()),
        (&[b"MGET", b"foo", b"bar"], b"CROSSSLOT "),
    ] {
        let reply = client.call(command);
        assert!(
            matches!(&reply, Reply::Error(message) if message.starts_with(prefix)),
            "{reply:?}"
        );
    }
    let Reply::Bulk(Some(report)) = client.call(&[b"INFO", b"commandstats"]) else {
        panic!("expected an INFO report")
    };
    let report = String::from_utf8(report).unwrap();
    for name in ["get", "mget"] {
        let row = format!(
            "cmdstat_{name}:calls=0,usec=0,usec_per_call=0.00,rejected_calls=1,failed_calls=0\r\n"
        );
        assert!(report.contains(&row), "{report}");
    }
}

/// Members of an array reply as a sorted list, because Redis leaves the order
/// of `CLUSTER GETKEYSINSLOT` unspecified.
fn sorted_bulks(reply: Reply) -> Vec<Vec<u8>> {
    let Reply::Array(Some(items)) = reply else {
        panic!("expected an array, got {reply:?}");
    };
    let mut keys: Vec<Vec<u8>> = items
        .into_iter()
        .map(|item| match item {
            Reply::Bulk(Some(key)) => key,
            other => panic!("expected a bulk string, got {other:?}"),
        })
        .collect();
    keys.sort();
    keys
}

#[test]
fn keys_in_slot_count_and_list_live_local_keys() {
    let (a, b) = pair();
    let mut owner = Client::new(&a);
    let mut other = Client::new(&b);
    // {bar} hashes to slot 5061, owned by the first node.
    for command in [
        &[b"CLUSTER".as_slice(), b"COUNTKEYSINSLOT", b"5061"][..],
        &[b"CLUSTER", b"GETKEYSINSLOT", b"5061", b"10"],
    ] {
        let empty = if command.len() == 3 {
            integer(0)
        } else {
            array(vec![])
        };
        assert_eq!(owner.call(command), empty, "empty slot: {command:?}");
    }
    let binary = b"{bar}\0\xff\n".as_slice();
    for key in [b"{bar}a".as_slice(), b"{bar}b", binary] {
        assert_eq!(owner.call(&[b"SET", key, b"v"]), ok());
    }
    assert_eq!(
        owner.call(&[b"SET", b"{bar}ttl", b"v", b"PX", b"100000"]),
        ok()
    );
    assert_eq!(owner.call(&[b"SET", b"{bar}gone", b"v", b"PX", b"1"]), ok());
    std::thread::sleep(std::time::Duration::from_millis(20));
    // A key in another slot on the same node is not counted.
    assert_eq!(owner.call(&[b"SET", b"{user1000}x", b"v"]), ok());

    assert_eq!(
        owner.call(&[b"CLUSTER", b"COUNTKEYSINSLOT", b"5061"]),
        integer(4)
    );
    let mut expected = vec![
        b"{bar}a".to_vec(),
        b"{bar}b".to_vec(),
        binary.to_vec(),
        b"{bar}ttl".to_vec(),
    ];
    expected.sort();
    assert_eq!(
        sorted_bulks(owner.call(&[b"CLUSTER", b"GETKEYSINSLOT", b"5061", b"10"])),
        expected
    );
    let first_two = sorted_bulks(owner.call(&[b"CLUSTER", b"GETKEYSINSLOT", b"5061", b"2"]));
    assert_eq!(first_two.len(), 2);
    assert!(first_two.iter().all(|key| expected.contains(key)));
    assert_eq!(
        owner.call(&[b"CLUSTER", b"GETKEYSINSLOT", b"5061", b"0"]),
        array(vec![])
    );
    assert_eq!(
        sorted_bulks(owner.call(&[
            b"CLUSTER",
            b"GETKEYSINSLOT",
            b"5061",
            b"9223372036854775807"
        ])),
        expected
    );
    // The node that does not own the slot stores none of its keys.
    assert_eq!(
        other.call(&[b"CLUSTER", b"COUNTKEYSINSLOT", b"5061"]),
        integer(0)
    );
    assert_eq!(
        other.call(&[b"CLUSTER", b"GETKEYSINSLOT", b"5061", b"10"]),
        array(vec![])
    );
}

#[test]
fn keys_in_slot_reject_malformed_input_like_redis() {
    let (a, _) = pair();
    let mut client = Client::new(&a);
    let not_integer = || Reply::Error(b"ERR value is not an integer or out of range".to_vec());
    for (command, reply) in [
        (
            &[b"CLUSTER".as_slice(), b"COUNTKEYSINSLOT"][..],
            Reply::Error(
                b"ERR wrong number of arguments for 'cluster|countkeysinslot' command".to_vec(),
            ),
        ),
        (
            &[b"CLUSTER", b"COUNTKEYSINSLOT", b"1", b"2"],
            Reply::Error(
                b"ERR wrong number of arguments for 'cluster|countkeysinslot' command".to_vec(),
            ),
        ),
        (&[b"CLUSTER", b"COUNTKEYSINSLOT", b"abc"], not_integer()),
        (&[b"CLUSTER", b"COUNTKEYSINSLOT", b"01"], not_integer()),
        (
            &[b"CLUSTER", b"COUNTKEYSINSLOT", b"99999999999999999999"],
            not_integer(),
        ),
        (
            &[b"CLUSTER", b"COUNTKEYSINSLOT", b"-1"],
            Reply::Error(b"ERR Invalid slot".to_vec()),
        ),
        (
            &[b"CLUSTER", b"COUNTKEYSINSLOT", b"16384"],
            Reply::Error(b"ERR Invalid slot".to_vec()),
        ),
        (
            &[b"CLUSTER", b"GETKEYSINSLOT", b"1"],
            Reply::Error(
                b"ERR wrong number of arguments for 'cluster|getkeysinslot' command".to_vec(),
            ),
        ),
        (
            &[b"CLUSTER", b"GETKEYSINSLOT", b"1", b"1", b"x"],
            Reply::Error(
                b"ERR wrong number of arguments for 'cluster|getkeysinslot' command".to_vec(),
            ),
        ),
        (&[b"CLUSTER", b"GETKEYSINSLOT", b"abc", b"1"], not_integer()),
        (&[b"CLUSTER", b"GETKEYSINSLOT", b"1", b"abc"], not_integer()),
        (
            &[b"CLUSTER", b"GETKEYSINSLOT", b"1", b"-1"],
            Reply::Error(b"ERR Invalid slot or number of keys".to_vec()),
        ),
        (
            &[b"CLUSTER", b"GETKEYSINSLOT", b"16384", b"1"],
            Reply::Error(b"ERR Invalid slot or number of keys".to_vec()),
        ),
        (
            &[b"CLUSTER", b"GETKEYSINSLOT", b"-1", b"1"],
            Reply::Error(b"ERR Invalid slot or number of keys".to_vec()),
        ),
        (&[b"cluster", b"countkeysinslot", b"100"], integer(0)),
    ] {
        assert_eq!(client.call(command), reply, "{command:?}");
    }
    let server = common::Server::start();
    let mut standalone = Client::new(&server);
    for command in [
        &[b"CLUSTER".as_slice(), b"COUNTKEYSINSLOT", b"1"][..],
        &[b"CLUSTER", b"GETKEYSINSLOT", b"1", b"1"],
    ] {
        assert_eq!(
            standalone.call(command),
            Reply::Error(b"ERR This instance has cluster support disabled".to_vec())
        );
    }
}

#[test]
fn keys_in_slot_drive_a_whole_slot_migration() {
    let first_state = common::temp_path("reru-keysinslot-first", ".state");
    let second_state = common::temp_path("reru-keysinslot-second", ".state");
    let (a, b) = configured_pair(
        &["--cluster-state", first_state.to_str().unwrap()],
        &["--cluster-state", second_state.to_str().unwrap()],
    );
    let mut source = Client::new(&a);
    let mut target = Client::new(&b);
    let keys = [
        b"{bar}one".as_slice(),
        b"{bar}two",
        b"{bar}three",
        b"{bar}\0binary",
    ];
    for key in keys {
        assert_eq!(source.call(&[b"SET", key, b"v"]), ok());
    }
    assert_eq!(
        target.call(&[
            b"CLUSTER",
            b"SETSLOT",
            b"5061",
            b"IMPORTING",
            FIRST_ID.as_bytes()
        ]),
        ok()
    );
    assert_eq!(
        source.call(&[
            b"CLUSTER",
            b"SETSLOT",
            b"5061",
            b"MIGRATING",
            SECOND_ID.as_bytes()
        ]),
        ok()
    );
    // An importing node counts and lists keys written to it with ASKING.
    assert_eq!(target.call(&[b"ASKING"]), ok());
    assert_eq!(target.call(&[b"SET", b"{bar}new", b"v"]), ok());
    assert_eq!(
        target.call(&[b"CLUSTER", b"COUNTKEYSINSLOT", b"5061"]),
        integer(1)
    );
    assert_eq!(
        sorted_bulks(target.call(&[b"CLUSTER", b"GETKEYSINSLOT", b"5061", b"10"])),
        vec![b"{bar}new".to_vec()]
    );
    // Move the slot in batches of two, as redis-cli --cluster reshard does.
    let port = b.port.to_string();
    loop {
        let batch = sorted_bulks(source.call(&[b"CLUSTER", b"GETKEYSINSLOT", b"5061", b"2"]));
        if batch.is_empty() {
            break;
        }
        for key in batch {
            assert_eq!(
                source.call(&[
                    b"MIGRATE",
                    b"127.0.0.1",
                    port.as_bytes(),
                    &key,
                    b"0",
                    b"1000"
                ]),
                ok(),
                "migrating {key:?}"
            );
        }
    }
    assert_eq!(
        source.call(&[b"CLUSTER", b"COUNTKEYSINSLOT", b"5061"]),
        integer(0)
    );
    assert_eq!(
        target.call(&[b"CLUSTER", b"COUNTKEYSINSLOT", b"5061"]),
        integer(5)
    );
    for node in [&mut source, &mut target] {
        assert_eq!(
            node.call(&[
                b"CLUSTER",
                b"SETSLOT",
                b"5061",
                b"NODE",
                SECOND_ID.as_bytes()
            ]),
            ok()
        );
    }
    for key in keys {
        assert_eq!(
            target.call(&[b"GET", key]),
            Reply::Bulk(Some(b"v".to_vec()))
        );
    }
}

#[test]
fn cluster_info_and_nodes_report_both_nodes_and_slot_migrations() {
    let first_state = common::temp_path("reru-cluster-nodes-first", ".state");
    let second_state = common::temp_path("reru-cluster-nodes-second", ".state");
    let (a, b) = configured_pair(
        &["--cluster-state", first_state.to_str().unwrap()],
        &["--cluster-state", second_state.to_str().unwrap()],
    );
    let mut left = Client::new(&a);
    let mut right = Client::new(&b);
    let left_addr = format!("127.0.0.1:{}@0", a.port);
    let right_addr = format!("127.0.0.1:{}@0", b.port);

    let expected_info = concat!(
        "cluster_state:ok\r\n",
        "cluster_slots_assigned:16384\r\n",
        "cluster_slots_ok:16384\r\n",
        "cluster_slots_pfail:0\r\n",
        "cluster_slots_fail:0\r\n",
        "cluster_known_nodes:2\r\n",
        "cluster_size:2\r\n",
        "cluster_current_epoch:0\r\n",
        "cluster_my_epoch:0\r\n",
    );
    assert_eq!(
        left.call(&[b"CLUSTER", b"INFO"]),
        Reply::Bulk(Some(expected_info.as_bytes().to_vec()))
    );
    assert_eq!(
        right.call(&[b"CLUSTER", b"INFO"]),
        Reply::Bulk(Some(expected_info.as_bytes().to_vec()))
    );

    let expected_left_initial = format!(
        "{FIRST_ID} {left_addr} myself,master - 0 0 0 connected 0-8191\n\
         {SECOND_ID} {right_addr} master - 0 0 0 connected 8192-16383\n"
    );
    let expected_right_initial = format!(
        "{FIRST_ID} {left_addr} master - 0 0 0 connected 0-8191\n\
         {SECOND_ID} {right_addr} myself,master - 0 0 0 connected 8192-16383\n"
    );
    assert_eq!(
        left.call(&[b"CLUSTER", b"NODES"]),
        Reply::Bulk(Some(expected_left_initial.into_bytes()))
    );
    assert_eq!(
        right.call(&[b"CLUSTER", b"NODES"]),
        Reply::Bulk(Some(expected_right_initial.into_bytes()))
    );

    // Arity errors directly and at MULTI queue time.
    assert_eq!(
        left.call(&[b"CLUSTER", b"INFO", b"extra"]),
        Reply::Error(b"ERR wrong number of arguments for 'cluster|info' command".to_vec())
    );
    assert_eq!(
        left.call(&[b"CLUSTER", b"NODES", b"extra"]),
        Reply::Error(b"ERR wrong number of arguments for 'cluster|nodes' command".to_vec())
    );
    assert_eq!(left.call(&[b"MULTI"]), ok());
    assert_eq!(
        left.call(&[b"CLUSTER", b"INFO", b"extra"]),
        Reply::Error(b"ERR wrong number of arguments for 'cluster' command".to_vec())
    );
    assert_eq!(
        left.call(&[b"EXEC"]),
        Reply::Error(b"EXECABORT Transaction discarded because of previous errors.".to_vec())
    );

    // Mark slot 5061 as migrating on node A and importing on node B.
    assert_eq!(
        left.call(&[
            b"CLUSTER",
            b"SETSLOT",
            b"5061",
            b"MIGRATING",
            SECOND_ID.as_bytes()
        ]),
        ok()
    );
    assert_eq!(
        right.call(&[
            b"CLUSTER",
            b"SETSLOT",
            b"5061",
            b"IMPORTING",
            FIRST_ID.as_bytes()
        ]),
        ok()
    );

    let expected_left_migrating = format!(
        "{FIRST_ID} {left_addr} myself,master - 0 0 0 connected 0-8191 [5061->-{SECOND_ID}]\n\
         {SECOND_ID} {right_addr} master - 0 0 0 connected 8192-16383\n"
    );
    let expected_right_importing = format!(
        "{FIRST_ID} {left_addr} master - 0 0 0 connected 0-8191\n\
         {SECOND_ID} {right_addr} myself,master - 0 0 0 connected 8192-16383 [5061-<-{FIRST_ID}]\n"
    );
    assert_eq!(
        left.call(&[b"CLUSTER", b"NODES"]),
        Reply::Bulk(Some(expected_left_migrating.into_bytes()))
    );
    assert_eq!(
        right.call(&[b"CLUSTER", b"NODES"]),
        Reply::Bulk(Some(expected_right_importing.into_bytes()))
    );

    // STABLE clears migrating state without changing ownership.
    assert_eq!(
        left.call(&[b"CLUSTER", b"SETSLOT", b"5061", b"STABLE"]),
        ok()
    );
    let expected_left_stable = format!(
        "{FIRST_ID} {left_addr} myself,master - 0 0 0 connected 0-8191\n\
         {SECOND_ID} {right_addr} master - 0 0 0 connected 8192-16383\n"
    );
    assert_eq!(
        left.call(&[b"CLUSTER", b"NODES"]),
        Reply::Bulk(Some(expected_left_stable.into_bytes()))
    );

    // Transfer ownership of slot 5061 to node B on both nodes.
    assert_eq!(
        left.call(&[
            b"CLUSTER",
            b"SETSLOT",
            b"5061",
            b"NODE",
            SECOND_ID.as_bytes()
        ]),
        ok()
    );
    assert_eq!(
        right.call(&[
            b"CLUSTER",
            b"SETSLOT",
            b"5061",
            b"NODE",
            SECOND_ID.as_bytes()
        ]),
        ok()
    );

    let expected_left_transferred = format!(
        "{FIRST_ID} {left_addr} myself,master - 0 0 0 connected 0-5060 5062-8191\n\
         {SECOND_ID} {right_addr} master - 0 0 0 connected 5061 8192-16383\n"
    );
    let expected_right_transferred = format!(
        "{FIRST_ID} {left_addr} master - 0 0 0 connected 0-5060 5062-8191\n\
         {SECOND_ID} {right_addr} myself,master - 0 0 0 connected 5061 8192-16383\n"
    );
    assert_eq!(
        left.call(&[b"CLUSTER", b"NODES"]),
        Reply::Bulk(Some(expected_left_transferred.into_bytes()))
    );
    assert_eq!(
        right.call(&[b"CLUSTER", b"NODES"]),
        Reply::Bulk(Some(expected_right_transferred.into_bytes()))
    );
    assert_eq!(
        left.call(&[b"CLUSTER", b"INFO"]),
        Reply::Bulk(Some(expected_info.as_bytes().to_vec()))
    );

    drop(a);
    drop(b);
    fs::remove_file(first_state).unwrap();
    fs::remove_file(second_state).unwrap();
}

#[test]
fn cluster_info_and_nodes_disabled_in_standalone_mode() {
    let server = common::Server::start();
    let mut client = Client::new(&server);
    for sub in [b"INFO".as_slice(), b"NODES"] {
        assert_eq!(
            client.call(&[b"CLUSTER", sub]),
            Reply::Error(b"ERR This instance has cluster support disabled".to_vec())
        );
    }
}
