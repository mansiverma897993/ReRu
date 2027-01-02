#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, queued, Client, Reply};
use common::Server;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn directory() -> PathBuf {
    let path = common::temp_path("reru-rdb", "");
    std::fs::create_dir(&path).unwrap();
    path
}

fn payload(reply: Reply) -> Vec<u8> {
    match reply {
        Reply::Bulk(Some(value)) => value,
        other => panic!("expected payload, got {other:?}"),
    }
}

const YEAR_2100: i64 = 4_102_444_800_000;

// DUMP of one hash from Redis 8.10.2 as a hashtable (type 24) and as a
// listpackex (type 25). Its deadlines need every width of the length encoding.
const HASH_24: &[u8] = b"\
    \x18\x00\xd8\xc3,\xbb\x03\x00\x00\x05\x80\x00\x01\x11q\x01c\x00S\x89\x01b\xc1\xd4\
    \xfe\x00\x04none\xc0\x01\x81\x00\x00\x00\x02\x00\x00\x00\x01\x02\x00\xff\x02\x0d\x0a\
    \x01\x01a\x04text\x0f\x00G\xbb\\b\x1c\xf6d]";
const HASH_25: &[u8] = b"\
    \x19\x00\xd8\xc3,\xbb\x03\x00\x00\xc3@L@U\x1fU\x00\x00\x00\x0f\x00\x81a\x02\x84text\
    \x05\xf4\x00\xd8\xc3,\xbb\x03\x00\x00\x09\x81b\x02\xde\xd4\x02\xf4\x01\x88\xeb\xc0\
    \x0f\x07c\x02\x80\x01\xf4p\xe9\xc4\x80\x1e\x07\x82\x00\xff\x03\x82\x0d\x0a\x03`0\x00\
    \xbd@0\x0a\x84none\x05\x01\x01\x00\x01\xff\x0f\x00\xb1|\xceb\xb1)\x86\x80";
// The same hash after the deadlines of "a" and "c" passed.
const EXPIRED_24: &[u8] = b"\
    \x18f\x83D\xbd\xa2\x01\x00\x00\x05\x01\x01c\x00\x81\x00\x00\x02\x18o\x7fh#\x01b\xc1\
    \xd4\xfe\x00\x04none\xc0\x01\x81\x00\x00\x02\x1ao\x7fT\x9b\x02\x00\xff\x02\x0d\x0a\
    \x01\x01a\x04text\x0f\x00\xff\x8d\x0b\x16\xcaIu\xa3";
const EXPIRED_25: &[u8] = b"\
    \x19\xb6\x83D\xbd\xa2\x01\x00\x00\xc3@N@U\x1dU\x00\x00\x00\x0f\x00\x81c\x02\x80\x01\
    \xf4\xb6\x83D\xbd\xa2\x01\x00\x00\x09\x81a\x02\x84text\x05\xe0\x02\x12\x0bb\x02\xde\
    \xd4\x02\xf4\x88\xeb\xc3,\xbb\x03\x20\"\x0d\x82\x00\xff\x03\x82\x0d\x0a\x03\xf4\x00\
    \xd8\xc3,\xbd@\x11\x0a\x84none\x05\x01\x01\x00\x01\xff\x0f\x00R\xb9\x1a\xed\xce\x07\
    \x0f\xff";
// A hash without deadlines, as a listpack (type 16) and as a hashtable (type 4).
const HASH_16: &[u8] = b"\
    \x10\x12\x12\x00\x00\x00\x04\x00\x81a\x02\x01\x01\x81b\x02\x81x\x02\xff\x0f\x00c\x83\
    )gw{\xf8\xe7";
const HASH_4: &[u8] = b"\
    \x04\x02\x01b\x01x\x01a\xc0\x01\x0f\x00\x10\x9f\xb1\x83\x0e[p\x03";

type Fields = Vec<(Vec<u8>, Vec<u8>, i64)>;

fn redis_fields() -> Fields {
    let field = |name: &[u8], value: &[u8], time| (name.to_vec(), value.to_vec(), time);
    vec![
        field(b"\0\xff", b"\r\n", YEAR_2100 + (1 << 33)),
        field(b"a", b"text", YEAR_2100),
        field(b"b", b"-300", YEAR_2100 + 5_000),
        field(b"c", b"", YEAR_2100 + 70_000),
        field(b"none", b"1", -1),
    ]
}

fn unexpired_redis_fields() -> Fields {
    let mut fields = redis_fields();
    fields.retain(|(name, ..)| name != b"a" && name != b"c");
    fields
}

/// Every field with its value and absolute deadline, or -1 without one.
fn fields(c: &mut Client, key: &[u8]) -> Fields {
    let Reply::Array(Some(items)) = c.call(&[b"HGETALL", key]) else {
        panic!("expected a hash")
    };
    let mut items = items.into_iter().map(payload);
    let mut fields = Vec::new();
    while let Some(name) = items.next() {
        let value = items.next().unwrap();
        let time = match c.call(&[b"HPEXPIRETIME", key, b"FIELDS", b"1", &name]) {
            Reply::Array(Some(times)) if times.len() == 1 => match times[0] {
                Reply::Integer(time) => time,
                ref other => panic!("expected a time, got {other:?}"),
            },
            other => panic!("expected one time, got {other:?}"),
        };
        fields.push((name, value, time));
    }
    fields.sort();
    fields
}

/// Adds the version and checksum that end a DUMP payload.
fn sealed(mut body: Vec<u8>) -> Vec<u8> {
    body.extend(12u16.to_le_bytes());
    let mut crc = 0u64;
    for byte in &body {
        crc ^= u64::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ ((crc & 1) * 0x95ac_9329_ac4b_c9b5);
        }
    }
    body.extend(crc.to_le_bytes());
    body
}

fn hash_24(earliest: i64, fields: &[(u64, &[u8])]) -> Vec<u8> {
    let mut body = vec![24];
    body.extend(earliest.to_le_bytes());
    body.push(fields.len() as u8);
    for (number, name) in fields {
        body.push(0x81);
        body.extend(number.to_be_bytes());
        body.push(name.len() as u8);
        body.extend(*name);
        body.extend(b"\x01v");
    }
    body
}

fn text(value: &[u8]) -> Vec<u8> {
    let length = value.len() as u8;
    [&[0x80 | length], value, &[length + 1]].concat()
}

fn number(value: i64) -> Vec<u8> {
    [&[0xf4], value.to_le_bytes().as_slice(), &[9]].concat()
}

fn hash_25(earliest: i64, items: &[Vec<u8>]) -> Vec<u8> {
    let entries = items.concat();
    let size = entries.len() + 7;
    let mut body = vec![25];
    body.extend(earliest.to_le_bytes());
    body.extend([0x40, size as u8]);
    body.extend((size as u32).to_le_bytes());
    body.extend((items.len() as u16).to_le_bytes());
    body.extend(entries);
    body.push(255);
    body
}

#[test]
fn hash_field_deadlines_from_redis_survive_restore_and_dump() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let expires = (YEAR_2100 + 1).to_string();
    for bytes in [HASH_24, HASH_25] {
        assert_eq!(
            c.call(&[b"RESTORE", b"h", b"0", bytes, b"REPLACE"]),
            ok(),
            "type {}",
            bytes[0]
        );
        assert_eq!(fields(&mut c, b"h"), redis_fields());
        assert!(
            matches!(c.call(&[b"HPTTL", b"h", b"FIELDS", b"1", b"a"]), Reply::Array(Some(ttl)) if matches!(ttl[..], [Reply::Integer(n)] if n > 0 && n < YEAR_2100))
        );
        let ours = payload(c.call(&[b"DUMP", b"h"]));
        assert_eq!((ours[0], ours[ours.len() - 10]), (24, 12));
        assert_eq!(
            c.call(&[
                b"RESTORE",
                b"copy",
                expires.as_bytes(),
                &ours,
                b"ABSTTL",
                b"REPLACE"
            ]),
            ok()
        );
        assert_eq!(fields(&mut c, b"copy"), redis_fields());
        assert_eq!(c.call(&[b"PEXPIRETIME", b"copy"]), integer(YEAR_2100 + 1));
        assert_eq!(payload(c.call(&[b"DUMP", b"copy"])), ours);
    }
    // Like Redis, take fields in any order and a leading time that is not theirs.
    for body in [
        hash_25(
            7,
            &[
                text(b"none"),
                text(b"v"),
                number(0),
                text(b"later"),
                text(b"v"),
                number(YEAR_2100 + 9),
                text(b"first"),
                text(b"v"),
                number(YEAR_2100),
            ],
        ),
        hash_24(
            YEAR_2100 - 5,
            &[(0, b"none"), (15, b"later"), (6, b"first")],
        ),
    ] {
        let bytes = sealed(body);
        assert_eq!(
            c.call(&[b"RESTORE", b"h", b"0", &bytes, b"REPLACE"]),
            ok(),
            "type {}",
            bytes[0]
        );
        let times: Vec<_> = fields(&mut c, b"h").into_iter().map(|(.., t)| t).collect();
        assert_eq!(times, [YEAR_2100, YEAR_2100 + 9, -1]);
    }
    assert_eq!(
        c.call(&[b"HPERSIST", b"h", b"FIELDS", b"2", b"first", b"later"]),
        array(vec![integer(1), integer(1)])
    );
    let plain = payload(c.call(&[b"DUMP", b"h"]));
    assert_eq!((plain[0], plain[plain.len() - 10]), (4, 10));
}

#[test]
fn restore_drops_expired_hash_fields() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut watcher = Client::new(&server);
    for bytes in [EXPIRED_24, EXPIRED_25] {
        assert_eq!(c.call(&[b"RESTORE", b"h", b"0", bytes, b"REPLACE"]), ok());
        assert_eq!(c.call(&[b"HLEN", b"h"]), integer(3));
        assert_eq!(fields(&mut c, b"h"), unexpired_redis_fields());
    }
    for body in [
        hash_24(1, &[(1, b"a"), (2, b"b")]),
        hash_25(1, &[text(b"a"), text(b"v"), number(1)]),
    ] {
        let bytes = sealed(body);
        assert_eq!(c.call(&[b"RESTORE", b"new", b"0", &bytes]), ok());
        assert_eq!(c.call(&[b"EXISTS", b"new"]), integer(0));
        assert_eq!(c.call(&[b"SET", b"old", b"value"]), ok());
        assert!(
            matches!(c.call(&[b"RESTORE", b"old", b"0", &bytes]), Reply::Error(e) if e.starts_with(b"BUSYKEY"))
        );
        assert_eq!(
            c.call(&[b"GET", b"old"]),
            Reply::Bulk(Some(b"value".to_vec()))
        );
        assert_eq!(watcher.call(&[b"WATCH", b"old"]), ok());
        assert_eq!(
            c.call(&[b"RESTORE", b"old", b"0", &bytes, b"REPLACE"]),
            ok()
        );
        assert_eq!(c.call(&[b"EXISTS", b"old"]), integer(0));
        assert_eq!(watcher.call(&[b"MULTI"]), ok());
        assert_eq!(watcher.call(&[b"PING"]), queued());
        assert_eq!(watcher.call(&[b"EXEC"]), Reply::Array(None));
    }
}

#[test]
fn damaged_hash_field_deadlines_leave_the_key_alone() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"RESTORE", b"h", b"0", HASH_24]), ok());
    let year = YEAR_2100;
    let valid_24 = hash_24(year, &[(1, b"a")]);
    let valid_25 = hash_25(year, &[text(b"a"), text(b"v"), number(year)]);
    let count = |n: u8| {
        let mut body = valid_24.clone();
        body[9] = n;
        body
    };
    let item = |value: Vec<u8>| hash_25(year, &[text(b"a"), text(b"v"), value]);
    let mut damaged = vec![
        ("count too big", count(2)),
        ("count far too big", count(63)),
        ("no fields", hash_24(year, &[])),
        ("trailing data", [valid_24.as_slice(), b"\0"].concat()),
        ("duplicate", hash_24(year, &[(1, b"a"), (0, b"a")])),
        ("expired duplicate", hash_24(1, &[(1, b"a"), (0, b"a")])),
        ("time overflow", hash_24(year, &[(u64::MAX, b"a")])),
        (
            "later than any command allows",
            hash_24(1 << 46, &[(1, b"a")]),
        ),
        ("empty listpack", hash_25(year, &[])),
        ("two items", hash_25(year, &[text(b"a"), text(b"v")])),
        (
            "four items",
            hash_25(year, &[text(b"a"), text(b"v"), number(0), text(b"b")]),
        ),
        ("negative", item(number(-5))),
        ("no number", item(text(b"soon"))),
        ("later than any command allows", item(number(1 << 46))),
        (
            "expired duplicate",
            hash_25(
                1,
                &[
                    text(b"a"),
                    text(b"v"),
                    number(1),
                    text(b"a"),
                    text(b"v"),
                    number(0),
                ],
            ),
        ),
    ];
    for bytes in [HASH_24, HASH_25] {
        damaged.extend((1..bytes.len() - 10).map(|end| ("truncated", bytes[..end].to_vec())));
    }
    for (name, body) in damaged {
        let kind = body[0];
        assert_eq!(
            c.call(&[b"RESTORE", b"h", b"0", &sealed(body), b"REPLACE"]),
            Reply::Error(b"ERR DUMP payload version or checksum are wrong".to_vec()),
            "type {kind}: {name}"
        );
    }
    assert_eq!(fields(&mut c, b"h"), redis_fields());
    // The builders above are only useful if they can also make a valid payload.
    for body in [valid_24, valid_25, hash_24((1 << 46) - 1, &[(1, b"a")])] {
        assert_eq!(
            c.call(&[b"RESTORE", b"h", b"0", &sealed(body), b"REPLACE"]),
            ok()
        );
    }
}

#[test]
fn start_up_loads_every_hash_type_and_drops_expired_fields() {
    let dir = directory();
    let gone = sealed(hash_24(1, &[(1, b"a")]));
    let mut file = b"REDIS0015\xfe\0".to_vec();
    for (key, bytes, expires) in [
        ("4", HASH_4, None),
        ("16", HASH_16, None),
        ("24", HASH_24, None),
        ("25", HASH_25, Some(YEAR_2100 + 1)),
        ("expired 24", EXPIRED_24, None),
        ("expired 25", EXPIRED_25, None),
        // Its own expiry must not move on to the next key.
        ("gone", &gone, Some(YEAR_2100 + 2)),
        ("last", HASH_24, None),
    ] {
        if let Some(time) = expires {
            file.push(252);
            file.extend(time.to_le_bytes());
        }
        file.extend([bytes[0], key.len() as u8]);
        file.extend(key.as_bytes());
        file.extend(&bytes[1..bytes.len() - 10]);
    }
    // A checksum of zero means that there is none.
    file.push(255);
    file.extend([0; 8]);
    std::fs::write(dir.join("hashes.rdb"), file).unwrap();
    let server =
        Server::start_with(&["--dir", dir.to_str().unwrap(), "--dbfilename", "hashes.rdb"]);
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"DBSIZE"]), integer(7));
    // Background expiry knows the five hashes that still have deadlines.
    let info = payload(c.call(&[b"INFO", b"memory"]));
    assert!(String::from_utf8_lossy(&info).contains("reru_expiry_index_keys:5\r\n"));
    let plain = vec![
        (b"a".to_vec(), b"1".to_vec(), -1),
        (b"b".to_vec(), b"x".to_vec(), -1),
    ];
    for (key, expected, expires) in [
        ("4", &plain, -1),
        ("16", &plain, -1),
        ("24", &redis_fields(), -1),
        ("25", &redis_fields(), YEAR_2100 + 1),
        ("expired 24", &unexpired_redis_fields(), -1),
        ("expired 25", &unexpired_redis_fields(), -1),
        ("last", &redis_fields(), -1),
    ] {
        assert_eq!(&fields(&mut c, key.as_bytes()), expected, "{key}");
        assert_eq!(
            c.call(&[b"PEXPIRETIME", key.as_bytes()]),
            integer(expires),
            "{key}"
        );
    }
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn hash_field_deadlines_survive_save_and_background_save() {
    let dir = directory();
    let path = dir.join("fields.rdb");
    let start =
        || Server::start_with(&["--dir", dir.to_str().unwrap(), "--dbfilename", "fields.rdb"]);
    let expires = (YEAR_2100 + 1).to_string();
    let mut expected = redis_fields();
    {
        let server = start();
        let mut c = Client::new(&server);
        assert_eq!(
            c.call(&[b"RESTORE", b"h", expires.as_bytes(), HASH_25, b"ABSTTL"]),
            ok()
        );
        // A plain key after the hash must not lower the version again.
        assert_eq!(c.call(&[b"SET", b"plain", b"value"]), ok());
        assert_eq!(c.call(&[b"SAVE"]), ok());
        assert!(std::fs::read(&path).unwrap().starts_with(b"REDIS0012"));
    }
    {
        let server = start();
        let mut c = Client::new(&server);
        assert_eq!(fields(&mut c, b"h"), expected);
        assert_eq!(c.call(&[b"PEXPIRETIME", b"h"]), integer(YEAR_2100 + 1));
        // HSET clears the deadline of the field.
        assert_eq!(c.call(&[b"HSET", b"h", b"a", b"new"]), integer(0));
        expected[1] = (b"a".to_vec(), b"new".to_vec(), -1);
        background_save(&mut c);
    }
    {
        let server = start();
        let mut c = Client::new(&server);
        assert_eq!(fields(&mut c, b"h"), expected);
        assert!(matches!(
            c.call(&[b"HPERSIST", b"h", b"FIELDS", b"3", b"b", b"c", b"\0\xff"]),
            Reply::Array(Some(_))
        ));
        assert_eq!(c.call(&[b"SAVE"]), ok());
        assert!(std::fs::read(&path).unwrap().starts_with(b"REDIS0010"));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn restored_hash_fields_expire_without_a_read() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let bytes = sealed(hash_24(now.as_millis() as i64 + 2000, &[(1, b"a")]));
    assert_eq!(c.call(&[b"RESTORE", b"h", b"0", &bytes]), ok());
    // The key goes with its last field, and only the background worker counts it.
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let info = payload(c.call(&[b"INFO", b"stats"]));
        if String::from_utf8_lossy(&info).contains("reru_active_expired_keys:1\r\n") {
            break;
        }
        assert!(Instant::now() < until, "the field did not expire");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn hash_field_deadlines_interoperate_with_redis() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let mut redis = Client::on_port(port.parse().unwrap());
    let server = Server::start();
    let mut ours = Client::new(&server);
    let key = format!("reru-rdb-fields:{}", std::process::id());
    let key = key.as_bytes();
    // Redis turns a hash with a value above 64 bytes into a hashtable.
    let long = vec![b'x'; 100];
    for (kind, value) in [(25, b"short".as_slice()), (24, &long)] {
        redis.call(&[b"DEL", key]);
        assert_eq!(
            redis.call(&[b"HSET", key, b"none", b"1", b"a", value, b"\0\xff", b"", b"b", b"-300"]),
            integer(4)
        );
        for (name, time) in [
            (b"a".as_slice(), YEAR_2100 + 90_000),
            (b"\0\xff", YEAR_2100),
            (b"b", (1 << 46) - 1),
        ] {
            assert_eq!(
                redis.call(&[
                    b"HPEXPIREAT",
                    key,
                    time.to_string().as_bytes(),
                    b"FIELDS",
                    b"1",
                    name
                ]),
                array(vec![integer(1)])
            );
        }
        let expected = fields(&mut redis, key);
        let from_redis = payload(redis.call(&[b"DUMP", key]));
        assert_eq!(from_redis[0], kind);
        assert_eq!(
            ours.call(&[b"RESTORE", key, b"0", &from_redis, b"REPLACE"]),
            ok(),
            "Redis payload: {from_redis:?}"
        );
        assert_eq!(fields(&mut ours, key), expected);
        let from_ours = payload(ours.call(&[b"DUMP", key]));
        assert_eq!(
            redis.call(&[b"RESTORE", key, b"0", &from_ours, b"REPLACE"]),
            ok(),
            "ReRu payload: {from_ours:?}"
        );
        assert_eq!(fields(&mut redis, key), expected);
    }
    redis.call(&[b"DEL", key]);
}

fn seed(c: &mut Client) {
    assert_eq!(c.call(&[b"SET", b"binary", b"\0\xff\r\n"]), ok());
    assert_eq!(
        c.call(&[b"RPUSH", b"list", b"1", b"\0", b"-32769"]),
        integer(3)
    );
    assert_eq!(
        c.call(&[b"HSET", b"hash", b"f", b"v", b"empty", b""]),
        integer(2)
    );
    assert_eq!(c.call(&[b"SADD", b"set", b"a", b"b"]), integer(2));
    assert_eq!(
        c.call(&[b"ZADD", b"zset", b"1.25", b"a", b"inf", b"b"]),
        integer(2)
    );
}

fn verify(c: &mut Client) {
    assert_eq!(payload(c.call(&[b"GET", b"binary"])), b"\0\xff\r\n");
    assert_eq!(c.call(&[b"LLEN", b"list"]), integer(3));
    assert_eq!(payload(c.call(&[b"LINDEX", b"list", b"2"])), b"-32769");
    assert_eq!(payload(c.call(&[b"HGET", b"hash", b"empty"])), b"");
    assert_eq!(c.call(&[b"SCARD", b"set"]), integer(2));
    assert_eq!(payload(c.call(&[b"ZSCORE", b"zset", b"b"])), b"inf");
}

#[test]
fn dump_restore_all_supported_types_and_validate_payload_before_replacing() {
    let server = Server::start();
    let mut c = Client::new(&server);
    seed(&mut c);
    for key in [b"binary".as_slice(), b"list", b"hash", b"set", b"zset"] {
        let bytes = payload(c.call(&[b"DUMP", key]));
        assert!(
            matches!(c.call(&[b"RESTORE", key, b"0", &bytes]), Reply::Error(e) if e.starts_with(b"BUSYKEY"))
        );
        assert_eq!(c.call(&[b"RESTORE", key, b"0", &bytes, b"REPLACE"]), ok());
        let mut corrupt = bytes.clone();
        corrupt[1] ^= 1;
        assert!(matches!(
            c.call(&[b"RESTORE", key, b"0", &corrupt, b"REPLACE"]),
            Reply::Error(_)
        ));
        assert_eq!(payload(c.call(&[b"DUMP", key])), bytes);
    }
    verify(&mut c);
    assert_eq!(c.call(&[b"DUMP", b"missing"]), Reply::Bulk(None));
    assert!(matches!(
        c.call(&[b"RESTORE", b"new", b"-1", b"invalid"]),
        Reply::Error(_)
    ));
    assert!(matches!(
        c.call(&[b"RESTORE", b"new", b"0", b"invalid", b"unknown"]),
        Reply::Error(_)
    ));
}

#[test]
fn restore_expiry_watch_transactions_and_memory_rejection() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut watcher = Client::new(&server);
    c.call(&[b"SET", b"source", b"value"]);
    let bytes = payload(c.call(&[b"DUMP", b"source"]));
    assert_eq!(watcher.call(&[b"WATCH", b"new"]), ok());
    assert_eq!(c.call(&[b"MULTI"]), ok());
    assert_eq!(c.call(&[b"RESTORE", b"new", b"60000", &bytes]), queued());
    assert_eq!(c.call(&[b"EXEC"]), array(vec![ok()]));
    assert!(matches!(c.call(&[b"PTTL", b"new"]), Reply::Integer(n) if n > 0 && n <= 60000));
    watcher.call(&[b"MULTI"]);
    watcher.call(&[b"GET", b"new"]);
    assert_eq!(watcher.call(&[b"EXEC"]), Reply::Array(None));
    assert_eq!(
        c.call(&[b"RESTORE", b"new", b"1", &bytes, b"REPLACE", b"ABSTTL"]),
        ok()
    );
    assert_eq!(c.call(&[b"EXISTS", b"new"]), integer(0));
    let deadline = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
        + 60000)
        .to_string();
    assert_eq!(
        c.call(&[b"RESTORE", b"new", deadline.as_bytes(), &bytes, b"ABSTTL"]),
        ok()
    );
    assert!(matches!(c.call(&[b"PTTL", b"new"]), Reply::Integer(n) if n > 0 && n <= 60000));
    assert_eq!(
        c.call(&[b"PEXPIRETIME", b"new"]),
        integer(deadline.parse::<i64>().unwrap())
    );
    let bounded = Server::start_with(&["--maxmemory", "1"]);
    let mut limited = Client::new(&bounded);
    assert!(
        matches!(limited.call(&[b"RESTORE", b"key", b"0", &bytes]), Reply::Error(e) if e.starts_with(b"OOM"))
    );
    assert_eq!(limited.call(&[b"EXISTS", b"key"]), integer(0));
}

fn background_save(c: &mut Client) {
    assert_eq!(
        c.call(&[b"BGSAVE"]),
        Reply::Simple(b"Background saving started".to_vec())
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let info = payload(c.call(&[b"INFO", b"persistence"]));
        if String::from_utf8_lossy(&info).contains("rdb_bgsave_in_progress:0") {
            assert!(String::from_utf8_lossy(&info).contains("rdb_last_bgsave_status:ok"));
            break;
        }
        assert!(Instant::now() < deadline, "background save timeout");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn save_and_background_save_survive_restart_with_expiry() {
    let dir = directory();
    let path = dir.to_str().unwrap();
    {
        let server = Server::start_with(&["--dir", path, "--dbfilename", "test.rdb"]);
        let mut c = Client::new(&server);
        seed(&mut c);
        assert_eq!(c.call(&[b"SET", b"expires", b"yes", b"PX", b"60000"]), ok());
        assert_eq!(c.call(&[b"SAVE"]), ok());
        assert!(std::fs::read(dir.join("test.rdb"))
            .unwrap()
            .starts_with(b"REDIS0010"));
        assert!(matches!(c.call(&[b"LASTSAVE"]), Reply::Integer(n) if n > 0));
        assert_eq!(
            c.call(&[b"CONFIG", b"GET", b"dbfilename"]),
            array(vec![
                Reply::Bulk(Some(b"dbfilename".to_vec())),
                Reply::Bulk(Some(b"test.rdb".to_vec()))
            ])
        );
        c.call(&[b"SET", b"background", b"saved"]);
        background_save(&mut c);
    }
    {
        let server = Server::start_with(&["--dir", path, "--dbfilename", "test.rdb"]);
        let mut c = Client::new(&server);
        verify(&mut c);
        assert_eq!(payload(c.call(&[b"GET", b"background"])), b"saved");
        assert!(matches!(c.call(&[b"PTTL", b"expires"]), Reply::Integer(n) if n > 0 && n < 60000));
        let before = std::fs::read(dir.join("test.rdb")).unwrap();
        c.call(&[b"XADD", b"stream", b"1-0", b"f", b"v"]);
        assert!(matches!(c.call(&[b"SAVE"]), Reply::Error(_)));
        assert_eq!(std::fs::read(dir.join("test.rdb")).unwrap(), before);
        assert!(matches!(c.call(&[b"DUMP", b"stream"]), Reply::Error(_)));
        c.call(&[b"MULTI"]);
        assert!(matches!(c.call(&[b"SAVE"]), Reply::Error(_)));
        assert!(matches!(c.call(&[b"EXEC"]), Reply::Error(e) if e.starts_with(b"EXECABORT")));
    }
    std::fs::remove_file(dir.join("test.rdb")).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn restored_data_survives_aof_replay() {
    let source = Server::start();
    let mut c = Client::new(&source);
    seed(&mut c);
    let bytes = payload(c.call(&[b"DUMP", b"zset"]));
    let dir = directory();
    let aof = dir.join("test.aof");
    {
        let server = Server::start_with(&["--appendonly", aof.to_str().unwrap()]);
        let mut c = Client::new(&server);
        assert_eq!(c.call(&[b"RESTORE", b"z", b"0", &bytes]), ok());
        assert_eq!(c.call(&[b"RESTORE", b"h", b"0", HASH_24]), ok());
    }
    {
        let server = Server::start_with(&["--appendonly", aof.to_str().unwrap()]);
        let mut c = Client::new(&server);
        assert_eq!(payload(c.call(&[b"ZSCORE", b"z", b"a"])), b"1.25");
        assert_eq!(fields(&mut c, b"h"), redis_fields());
    }
    std::fs::remove_file(aof).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn redis_dump_restore_interoperability() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let mut redis = Client::on_port(port.parse().unwrap());
    let server = Server::start();
    let mut ours = Client::new(&server);
    let key = format!("reru-rdb-test:{}", std::process::id());
    let key = key.as_bytes();
    let compressed = vec![b'x'; 20000];
    let commands: Vec<Vec<&[u8]>> = vec![
        vec![b"SET", key, b"\0\xff"],
        vec![b"SET", key, b"-120"],
        vec![b"SET", key, b"-30000"],
        vec![b"SET", key, b"-2000000000"],
        vec![b"SET", key, &compressed],
        vec![
            b"RPUSH",
            key,
            b"127",
            b"-4096",
            b"4095",
            b"32767",
            b"-32768",
            b"8388607",
            b"-8388608",
            b"2147483647",
            b"-9223372036854775808",
            b"hello\0",
        ],
        vec![b"SADD", key, b"-32769", b"1", b"9223372036854775807"],
        vec![b"SADD", key, b"a", b"b"],
        vec![b"HSET", key, b"field", b"value", b"number", b"42"],
        vec![b"ZADD", key, b"1.25", b"a", b"-inf", b"b"],
    ];
    for command in commands {
        redis.call(&[b"DEL", key]);
        ours.call(&[b"DEL", key]);
        assert_eq!(redis.call(&command), ours.call(&command));
        let from_redis = payload(redis.call(&[b"DUMP", key]));
        assert_eq!(
            ours.call(&[b"RESTORE", key, b"0", &from_redis, b"REPLACE"]),
            ok(),
            "Redis payload: {from_redis:?}"
        );
        let from_ours = payload(ours.call(&[b"DUMP", key]));
        assert_eq!(
            redis.call(&[b"RESTORE", key, b"0", &from_ours, b"REPLACE"]),
            ok()
        );
        let query: Vec<&[u8]> = match command[0] {
            b"SET" => vec![b"GET", key],
            b"RPUSH" => vec![b"LRANGE", key, b"0", b"-1"],
            b"SADD" => vec![b"SMISMEMBER", key, b"1", b"a", b"9223372036854775807"],
            b"HSET" => vec![b"HMGET", key, b"field", b"number"],
            _ => vec![b"ZRANGE", key, b"0", b"-1", b"WITHSCORES"],
        };
        assert_eq!(ours.call(&query), redis.call(&query));
    }
    redis.call(&[b"DEL", key]);
}
