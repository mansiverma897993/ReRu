#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
mod client;
mod common;

use client::{array, integer, ok, queued, Client};

fn compare(ours: &mut Client, redis: &mut Client, command: &[&[u8]]) {
    let actual = ours.call(command);
    let expected = redis.call(command);
    assert_eq!(actual, expected, "reply mismatch for {command:?}");
}

#[test]
fn hash_getdel_and_set_cardinality_match_redis_8_10() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    if redis.call(&[b"COMMAND", b"INFO", b"SDIFFCARD"]) == array(vec![client::Reply::Bulk(None)]) {
        return;
    }
    let (hash, set_a, set_b, string) = (
        b"diff:cards:hash".as_slice(),
        b"diff:cards:a".as_slice(),
        b"diff:cards:b".as_slice(),
        b"diff:cards:str".as_slice(),
    );
    let reset = &[b"DEL".as_slice(), hash, set_a, set_b, string];
    redis.call(reset);
    for command in [
        &[b"HSET".as_slice(), hash, b"f\0", b"v\0", b"f2", b"v2"][..],
        &[b"HGETDEL", hash, b"NOPE", b"1", b"f\0"],
        &[b"HGETDEL", hash, b"FIELDS", b"0", b"f\0"],
        &[b"HGETDEL", hash, b"FIELDS", b"2", b"f\0"],
        &[
            b"HGETDEL", hash, b"FIELDS", b"3", b"f\0", b"f\0", b"missing",
        ],
        &[b"HGETDEL", hash, b"fields", b"1", b"f2"],
        &[b"HGETDEL", hash, b"FIELDS", b"1", b"f2"],
        &[b"SADD", set_a, b"1", b"2", b"3"],
        &[b"SADD", set_b, b"3", b"4"],
        &[b"SET", string, b"x"],
        &[b"HGETDEL", string, b"NOPE", b"0", b"f"],
    ] {
        compare(&mut ours, &mut redis, command);
    }
    for name in [b"SUNIONCARD".as_slice(), b"SDIFFCARD"] {
        for command in [
            &[name, b"2", set_a, set_b][..],
            &[name, b"2", set_a, set_b, b"LIMIT", b"1"],
            &[name, b"2", set_a, string, b"LIMIT", b"1"],
            &[name, b"3", set_a, set_b],
            &[name, b"0", set_a],
            &[name, b"1", set_a, b"LIMIT", b"-1"],
        ] {
            compare(&mut ours, &mut redis, command);
        }
    }
    redis.call(reset);
}

fn compare_command_metadata(entry: &client::Reply, redis: &mut Client) {
    let client::Reply::Array(Some(fields)) = entry else {
        panic!("invalid COMMAND entry: {entry:?}")
    };
    let client::Reply::Bulk(Some(name)) = &fields[0] else {
        panic!("missing command name: {entry:?}")
    };
    let response = redis.call(&[b"COMMAND", b"INFO", name]);
    let client::Reply::Array(Some(entries)) = response else {
        panic!("invalid Redis COMMAND INFO reply for {name:?}")
    };
    let client::Reply::Array(Some(expected)) = &entries[0] else {
        panic!("Redis does not recognize {name:?}")
    };
    for index in [1, 3, 4, 5] {
        assert_eq!(
            fields[index], expected[index],
            "metadata for {name:?}, field {index}"
        );
    }
    let client::Reply::Array(Some(children)) = &fields[9] else {
        panic!("missing subcommands for {name:?}")
    };
    for child in children {
        compare_command_metadata(child, redis);
    }
}

#[test]
fn command_arity_and_key_positions_match_redis_8() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    let client::Reply::Array(Some(probe)) = redis.call(&[b"COMMAND", b"INFO", b"HSETEX"]) else {
        panic!("invalid Redis COMMAND INFO probe")
    };
    if matches!(probe.first(), Some(client::Reply::Bulk(None))) {
        return; // Older Redis releases do not expose the Redis 8 command set.
    }
    let client::Reply::Array(Some(entries)) = ours.call(&[b"COMMAND"]) else {
        panic!("invalid ReRu COMMAND reply")
    };
    for entry in &entries {
        compare_command_metadata(entry, &mut redis);
    }
}

#[test]
fn hash_field_expiration_matches_redis_8() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    let key = b"reru-diff:hash-field-expiry";
    let probe = redis.call(&[b"HEXPIRE", key, b"1", b"FIELDS", b"1", b"missing"]);
    if matches!(probe, client::Reply::Error(_)) {
        return;
    } // Redis 7 predates field TTL.
    let _ = redis.call(&[b"DEL", key]);
    let _ = ours.call(&[b"DEL", key]);
    let at = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        + 100_000)
        .to_string();
    for command in [
        &[b"HSET".as_slice(), key, b"a", b"1", b"b", b"2"] as &[&[u8]],
        &[b"HPEXPIREAT", key, at.as_bytes(), b"FIELDS", b"1", b"a"],
        &[b"HPEXPIRETIME", key, b"FIELDS", b"1", b"a"],
        &[b"HEXPIRE", key, b"60", b"NX", b"FIELDS", b"2", b"a", b"b"],
        &[b"HINCRBY", key, b"a", b"1"],
        &[b"HPEXPIRETIME", key, b"FIELDS", b"1", b"a"],
        &[b"HSET", key, b"a", b"new"],
        &[b"HTTL", key, b"FIELDS", b"1", b"a"],
        &[b"HPEXPIRE", key, b"0", b"FIELDS", b"1", b"b"],
        &[b"HGETALL", key],
        &[
            b"HSETEX",
            key,
            b"EXAT",
            b"2000000000",
            b"FIELDS",
            b"2",
            b"c",
            b"3",
            b"d",
            b"4",
        ],
        &[
            b"HGETEX", key, b"PERSIST", b"FIELDS", b"3", b"c", b"d", b"missing",
        ],
        &[
            b"HSETEX", key, b"FNX", b"FIELDS", b"2", b"c", b"wrong", b"e", b"5",
        ],
        &[
            b"HSETEX", key, b"FXX", b"KEEPTTL", b"FIELDS", b"2", b"c", b"6", b"d", b"7",
        ],
        &[b"HPERSIST", key, b"FIELDS", b"2", b"c", b"absent"],
        &[b"HDEL", key, b"c"],
        &[b"HPTTL", key, b"FIELDS", b"1", b"c"],
        &[b"HEXPIRE", key, b"bad", b"FIELDS", b"1", b"d"],
        &[b"HEXPIRE", key, b"10", b"NX", b"XX", b"FIELDS", b"1", b"d"],
        &[b"HEXPIRE", key, b"10", b"FIELDS", b"2", b"d"],
        &[
            b"HGETEX", key, b"PERSIST", b"EX", b"10", b"FIELDS", b"1", b"d",
        ],
        &[b"HSETEX", key, b"FNX", b"FXX", b"FIELDS", b"1", b"d", b"x"],
        &[
            b"HSETEX", key, b"EX", b"5", b"KEEPTTL", b"FIELDS", b"1", b"d", b"x",
        ],
        &[b"HGETEX", key, b"FIELDS", b"2", b"d"],
    ] {
        compare(&mut ours, &mut redis, command);
    }
}

#[test]
fn representative_resp2_sequences_match_a_real_redis_server() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let port: u16 = port.parse().expect("reference port must be numeric");
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port);
    for command in [
        vec![b"AUTH".as_slice(), b"unused"],
        vec![b"AUTH", b"default", b"unused"],
        vec![b"AUTH", b"Default", b"unused"],
        vec![b"ACL", b"WHOAMI"],
    ] {
        compare(&mut ours, &mut redis, &command);
    }
    let keys = [
        b"reru-diff:string".as_slice(),
        b"reru-diff:number",
        b"reru-diff:float",
        b"reru-diff:list",
        b"reru-diff:list2",
        b"reru-diff:hash",
        b"reru-diff:set",
        b"reru-diff:set2",
        b"reru-diff:zset",
        b"reru-diff:zlex",
        b"reru-diff:stream",
        b"reru-diff:copy",
        b"reru-diff:bitfield",
        b"reru-diff:list-more",
        b"reru-diff:list-more-dest",
        b"reru-diff:missing-list",
        b"reru-diff:zalg-a",
        b"reru-diff:zalg-b",
        b"reru-diff:zalg-out",
        b"reru-diff:zstore-src",
        b"reru-diff:zstore-lex",
        b"reru-diff:zstore-out",
        b"reru-diff:zstore-missing",
        b"reru-diff:zpop",
        b"reru-diff:zpop-missing",
        b"reru-diff:geo",
        b"reru-diff:geo-near",
    ];
    let mut reset = vec![b"DEL".as_slice()];
    reset.extend(keys);
    let _ = redis.call(&reset);

    for command in [
        &[b"SET".as_slice(), b"reru-diff:string", b"ab"] as &[&[u8]],
        &[b"GET", b"reru-diff:string"],
        &[b"SETNX", b"reru-diff:string", b"ignored"],
        &[b"GETSET", b"reru-diff:string", b"abc"],
        &[b"APPEND", b"reru-diff:string", b"de"],
        &[b"STRLEN", b"reru-diff:string"],
        &[b"GETRANGE", b"reru-diff:string", b"-3", b"-1"],
        &[b"SUBSTR", b"reru-diff:string", b"-3", b"-1"],
        &[b"SETRANGE", b"reru-diff:string", b"1", b"Z"],
        &[b"GET", b"reru-diff:string"],
        &[b"INCRBY", b"reru-diff:number", b"5"],
        &[b"DECR", b"reru-diff:number"],
        &[b"DECRBY", b"reru-diff:number", b"-3"],
        &[b"GET", b"reru-diff:number"],
        &[b"INCRBYFLOAT", b"reru-diff:float", b"10.5"],
        &[b"INCRBYFLOAT", b"reru-diff:float", b"0.1"],
        &[b"GET", b"reru-diff:float"],
        &[b"TYPE", b"reru-diff:string"],
        &[b"COPY", b"reru-diff:string", b"reru-diff:copy"],
        &[b"GET", b"reru-diff:copy"],
        &[b"PERSIST", b"reru-diff:string"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[b"RPUSH".as_slice(), b"reru-diff:list", b"a", b"b", b"c"] as &[&[u8]],
        &[b"LPUSH", b"reru-diff:list", b"first"],
        &[b"LLEN", b"reru-diff:list"],
        &[b"LINDEX", b"reru-diff:list", b"-1"],
        &[b"LSET", b"reru-diff:list", b"1", b"A"],
        &[b"LRANGE", b"reru-diff:list", b"0", b"-1"],
        &[b"LPOS", b"reru-diff:list", b"A"],
        &[b"LREM", b"reru-diff:list", b"1", b"b"],
        &[b"RPOP", b"reru-diff:list"],
        &[
            b"LMOVE",
            b"reru-diff:list",
            b"reru-diff:list2",
            b"RIGHT",
            b"LEFT",
        ],
        &[b"BRPOP", b"reru-diff:list2", b"0.1"],
        &[b"LRANGE", b"reru-diff:list", b"0", b"-1"],
        &[b"LRANGE", b"reru-diff:list2", b"0", b"-1"],
        &[b"LPOP", b"reru-diff:list", b"00"],
        &[b"LPOP", b"reru-diff:list", b"9223372036854775808"],
        &[b"RPOP", b"reru-diff:list2", b"-1"],
        &[b"LPOS", b"reru-diff:list", b"a", b"RANK", b"0"],
        &[b"LPOS", b"reru-diff:list", b"a", b"RANK", b"01"],
        &[b"LPOS", b"reru-diff:list", b"a", b"COUNT", b"-1"],
        &[b"LPOS", b"reru-diff:list", b"a", b"RANK"],
        &[
            b"BLMOVE",
            b"reru-diff:missing-list",
            b"reru-diff:list2",
            b"LEFT",
            b"RIGHT",
            b"0.1",
        ],
        &[
            b"BRPOPLPUSH",
            b"reru-diff:missing-list",
            b"reru-diff:list2",
            b"0.1",
        ],
        &[b"LLEN", b"reru-diff:list"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[
            b"RPUSH".as_slice(),
            b"reru-diff:list-more",
            b"a",
            b"b",
            b"c",
            b"d",
        ] as &[&[u8]],
        &[
            b"LMPOP",
            b"2",
            b"reru-diff:missing-list",
            b"reru-diff:list-more",
            b"LEFT",
            b"COUNT",
            b"2",
        ],
        &[
            b"BLMOVE",
            b"reru-diff:list-more",
            b"reru-diff:list-more-dest",
            b"RIGHT",
            b"LEFT",
            b"0.05",
        ],
        &[
            b"BRPOPLPUSH",
            b"reru-diff:list-more",
            b"reru-diff:list-more-dest",
            b"0.05",
        ],
        &[b"BLMPOP", b"0.01", b"1", b"reru-diff:list-more", b"RIGHT"],
        &[b"LRANGE", b"reru-diff:list-more-dest", b"0", b"-1"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[
            b"HSET".as_slice(),
            b"reru-diff:hash",
            b"a",
            b"10",
            b"b",
            b"hi",
        ] as &[&[u8]],
        &[b"HGET", b"reru-diff:hash", b"b"],
        &[b"HSTRLEN", b"reru-diff:hash", b"b"],
        &[b"HINCRBY", b"reru-diff:hash", b"a", b"-4"],
        &[b"HINCRBYFLOAT", b"reru-diff:hash", b"a", b"0.5"],
        &[b"HMGET", b"reru-diff:hash", b"a", b"b", b"missing"],
        &[b"HEXISTS", b"reru-diff:hash", b"missing"],
        &[b"HLEN", b"reru-diff:hash"],
        &[b"HDEL", b"reru-diff:hash", b"b"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[
            b"ZADD".as_slice(),
            b"reru-diff:zpop",
            b"1",
            b"a",
            b"2",
            b"b",
            b"3",
            b"c",
        ] as &[&[u8]],
        &[
            b"ZMPOP",
            b"2",
            b"reru-diff:zpop-missing",
            b"reru-diff:zpop",
            b"MIN",
            b"COUNT",
            b"2",
        ],
        &[b"BZMPOP", b"0.05", b"1", b"reru-diff:zpop", b"MAX"],
        &[b"BZPOPMIN", b"reru-diff:zpop", b"0.01"],
        &[b"ZADD", b"reru-diff:zpop", b"4", b"last"],
        &[b"BZPOPMAX", b"reru-diff:zpop", b"0.05"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[
            b"GEOADD".as_slice(),
            b"reru-diff:geo",
            b"13.361389",
            b"38.115556",
            b"Palermo",
            b"15.087269",
            b"37.502669",
            b"Catania",
        ] as &[&[u8]],
        &[b"ZSCORE", b"reru-diff:geo", b"Palermo"],
        &[b"GEOPOS", b"reru-diff:geo", b"Palermo", b"Catania"],
        &[b"GEOHASH", b"reru-diff:geo", b"Palermo", b"Catania"],
        &[b"GEODIST", b"reru-diff:geo", b"Palermo", b"Catania", b"km"],
        &[
            b"GEOADD",
            b"reru-diff:geo",
            b"XX",
            b"CH",
            b"13.5",
            b"38.2",
            b"Palermo",
        ],
        &[
            b"GEOSEARCH",
            b"reru-diff:geo",
            b"FROMMEMBER",
            b"Palermo",
            b"BYRADIUS",
            b"200",
            b"km",
            b"ASC",
            b"WITHDIST",
            b"WITHHASH",
            b"WITHCOORD",
        ],
        &[
            b"GEOSEARCH",
            b"reru-diff:geo",
            b"FROMLONLAT",
            b"13",
            b"38",
            b"BYBOX",
            b"500",
            b"500",
            b"km",
            b"ASC",
            b"COUNT",
            b"1",
        ],
        &[
            b"GEOSEARCHSTORE",
            b"reru-diff:geo-near",
            b"reru-diff:geo",
            b"FROMMEMBER",
            b"Palermo",
            b"BYRADIUS",
            b"200",
            b"km",
            b"ASC",
            b"STOREDIST",
        ],
        &[b"ZSCORE", b"reru-diff:geo-near", b"Catania"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[b"SADD".as_slice(), b"reru-diff:set", b"a", b"b", b"c"] as &[&[u8]],
        &[b"SADD", b"reru-diff:set2", b"b", b"d"],
        &[b"SISMEMBER", b"reru-diff:set", b"a"],
        &[b"SMISMEMBER", b"reru-diff:set", b"a", b"missing", b"b"],
        &[b"SCARD", b"reru-diff:set"],
        &[b"SMOVE", b"reru-diff:set", b"reru-diff:set2", b"a"],
        &[b"SISMEMBER", b"reru-diff:set2", b"a"],
        &[b"SREM", b"reru-diff:set2", b"d"],
        &[b"SINTERCARD", b"2", b"reru-diff:set", b"reru-diff:set2"],
        &[
            b"SINTERCARD",
            b"2",
            b"reru-diff:set",
            b"reru-diff:set2",
            b"LIMIT",
            b"1",
        ],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[
            b"ZADD".as_slice(),
            b"reru-diff:zset",
            b"1",
            b"a",
            b"2",
            b"b",
            b"3",
            b"c",
        ] as &[&[u8]],
        &[b"ZRANGE", b"reru-diff:zset", b"0", b"-1", b"WITHSCORES"],
        &[b"ZMSCORE", b"reru-diff:zset", b"c", b"missing", b"a"],
        &[b"ZRANGEBYSCORE", b"reru-diff:zset", b"(1", b"+inf"],
        &[b"ZRANGE", b"reru-diff:zset", b"3", b"1", b"BYSCORE", b"REV"],
        &[b"ZCOUNT", b"reru-diff:zset", b"-inf", b"2"],
        &[b"ZPOPMAX", b"reru-diff:zset", b"1"],
        &[b"ZREMRANGEBYRANK", b"reru-diff:zset", b"0", b"0"],
        &[b"ZCARD", b"reru-diff:zset"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[
            b"ZADD".as_slice(),
            b"reru-diff:zlex",
            b"0",
            b"a",
            b"0",
            b"b",
            b"0",
            b"c",
        ] as &[&[u8]],
        &[b"ZLEXCOUNT", b"reru-diff:zlex", b"[a", b"(c"],
        &[
            b"ZRANGEBYLEX",
            b"reru-diff:zlex",
            b"-",
            b"+",
            b"LIMIT",
            b"1",
            b"1",
        ],
        &[
            b"ZREVRANGEBYLEX",
            b"reru-diff:zlex",
            b"+",
            b"-",
            b"LIMIT",
            b"0",
            b"2",
        ],
        &[
            b"ZRANGE",
            b"reru-diff:zlex",
            b"[a",
            b"+",
            b"BYLEX",
            b"WITHSCORES",
        ],
        &[b"ZREMRANGEBYLEX", b"reru-diff:zlex", b"[b", b"+"],
        &[b"ZRANGE", b"reru-diff:zlex", b"0", b"-1"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[
            b"ZADD".as_slice(),
            b"reru-diff:zstore-src",
            b"1",
            b"a",
            b"2",
            b"b",
            b"2",
            b"c",
            b"3",
            b"d",
        ] as &[&[u8]],
        &[
            b"ZADD",
            b"reru-diff:zstore-lex",
            b"0",
            b"a",
            b"0",
            b"b",
            b"0",
            b"c",
            b"0",
            b"d",
        ],
        &[
            b"ZRANGESTORE",
            b"reru-diff:zstore-out",
            b"reru-diff:zstore-src",
            b"1",
            b"2",
        ],
        &[
            b"ZRANGE",
            b"reru-diff:zstore-out",
            b"0",
            b"-1",
            b"WITHSCORES",
        ],
        &[
            b"ZRANGESTORE",
            b"reru-diff:zstore-out",
            b"reru-diff:zstore-src",
            b"0",
            b"1",
            b"REV",
        ],
        &[b"ZRANGE", b"reru-diff:zstore-out", b"0", b"-1", b"REV"],
        &[
            b"ZRANGESTORE",
            b"reru-diff:zstore-out",
            b"reru-diff:zstore-src",
            b"+inf",
            b"-inf",
            b"BYSCORE",
            b"REV",
            b"LIMIT",
            b"0",
            b"2",
        ],
        &[
            b"ZRANGE",
            b"reru-diff:zstore-out",
            b"0",
            b"-1",
            b"WITHSCORES",
        ],
        &[
            b"ZRANGESTORE",
            b"reru-diff:zstore-out",
            b"reru-diff:zstore-lex",
            b"-",
            b"+",
            b"BYLEX",
            b"LIMIT",
            b"1",
            b"2",
        ],
        &[b"ZRANGE", b"reru-diff:zstore-out", b"0", b"-1"],
        &[
            b"ZRANGESTORE",
            b"reru-diff:zstore-out",
            b"reru-diff:zstore-src",
            b"5",
            b"9",
        ],
        &[b"EXISTS", b"reru-diff:zstore-out"],
        &[
            b"ZRANGESTORE",
            b"reru-diff:zstore-out",
            b"reru-diff:zstore-src",
            b"0",
            b"-1",
            b"LIMIT",
            b"0",
            b"1",
        ],
        &[
            b"ZRANGESTORE",
            b"reru-diff:zstore-out",
            b"reru-diff:zstore-src",
            b"0",
            b"-1",
            b"WITHSCORES",
        ],
        &[
            b"ZRANGESTORE",
            b"reru-diff:zstore-out",
            b"reru-diff:zstore-src",
            b"0",
        ],
        &[
            b"ZRANGESTORE",
            b"reru-diff:zstore-out",
            b"reru-diff:zstore-missing",
            b"0",
            b"-1",
        ],
        &[
            b"ZRANGE",
            b"reru-diff:zstore-src",
            b"-inf",
            b"+inf",
            b"BYSCORE",
            b"LIMIT",
            b"-1",
            b"2",
        ],
        &[
            b"ZRANGE",
            b"reru-diff:zstore-lex",
            b"-",
            b"+",
            b"BYLEX",
            b"LIMIT",
            b"-1",
            b"2",
        ],
        &[
            b"ZRANGESTORE",
            b"reru-diff:zstore-out",
            b"reru-diff:zstore-src",
            b"-inf",
            b"+inf",
            b"BYSCORE",
            b"LIMIT",
            b"-1",
            b"2",
        ],
        &[b"ZRANGE", b"reru-diff:zstore-src", b"bad", b"3", b"BYSCORE"],
        &[b"ZCOUNT", b"reru-diff:zstore-src", b"bad", b"3"],
        &[b"ZREMRANGEBYSCORE", b"reru-diff:zstore-src", b"bad", b"3"],
        &[b"ZRANGE", b"reru-diff:zstore-src", b"", b"2", b"BYSCORE"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[
            b"ZADD".as_slice(),
            b"reru-diff:zalg-a",
            b"1",
            b"one",
            b"2",
            b"two",
        ] as &[&[u8]],
        &[b"ZADD", b"reru-diff:zalg-b", b"3", b"one", b"4", b"three"],
        &[
            b"ZUNION",
            b"2",
            b"reru-diff:zalg-a",
            b"reru-diff:zalg-b",
            b"WITHSCORES",
        ],
        &[
            b"ZUNION",
            b"2",
            b"reru-diff:zalg-a",
            b"reru-diff:set",
            b"WITHSCORES",
        ],
        &[
            b"ZINTER",
            b"2",
            b"reru-diff:zalg-a",
            b"reru-diff:zalg-b",
            b"WEIGHTS",
            b"2",
            b"3",
            b"AGGREGATE",
            b"MAX",
            b"WITHSCORES",
        ],
        &[b"ZDIFF", b"2", b"reru-diff:zalg-a", b"reru-diff:zalg-b"],
        &[
            b"ZINTERCARD",
            b"2",
            b"reru-diff:zalg-a",
            b"reru-diff:zalg-b",
            b"LIMIT",
            b"1",
        ],
        &[
            b"ZUNIONSTORE",
            b"reru-diff:zalg-out",
            b"2",
            b"reru-diff:zalg-a",
            b"reru-diff:zalg-b",
        ],
        &[b"ZRANGE", b"reru-diff:zalg-out", b"0", b"-1", b"WITHSCORES"],
        &[
            b"ZINTERSTORE",
            b"reru-diff:zalg-out",
            b"2",
            b"reru-diff:zalg-a",
            b"reru-diff:zalg-b",
        ],
        &[
            b"ZDIFFSTORE",
            b"reru-diff:zalg-out",
            b"2",
            b"reru-diff:zalg-a",
            b"reru-diff:zalg-b",
        ],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[
            b"BITFIELD".as_slice(),
            b"reru-diff:bitfield",
            b"GET",
            b"i8",
            b"#0",
        ] as &[&[u8]],
        &[
            b"BITFIELD",
            b"reru-diff:bitfield",
            b"SET",
            b"i8",
            b"#0",
            b"127",
        ],
        &[
            b"BITFIELD",
            b"reru-diff:bitfield",
            b"INCRBY",
            b"i8",
            b"#0",
            b"1",
        ],
        &[b"BITFIELD_RO", b"reru-diff:bitfield", b"GET", b"i8", b"#0"],
        &[
            b"BITFIELD",
            b"reru-diff:bitfield",
            b"OVERFLOW",
            b"SAT",
            b"INCRBY",
            b"i8",
            b"#0",
            b"-10",
            b"GET",
            b"u4",
            b"4",
        ],
        &[
            b"BITFIELD",
            b"reru-diff:bitfield",
            b"OVERFLOW",
            b"FAIL",
            b"INCRBY",
            b"u2",
            b"#4",
            b"-1",
        ],
        &[
            b"BITFIELD",
            b"reru-diff:bitfield",
            b"OVERFLOW",
            b"SAT",
            b"SET",
            b"u2",
            b"#4",
            b"9",
        ],
        &[
            b"BITFIELD",
            b"reru-diff:bitfield",
            b"OVERFLOW",
            b"FAIL",
            b"INCRBY",
            b"u2",
            b"#4",
            b"1",
        ],
        &[
            b"BITFIELD",
            b"reru-diff:bitfield",
            b"SET",
            b"u5",
            b"7",
            b"23",
        ],
        &[b"GET", b"reru-diff:bitfield"],
        &[b"BITFIELD_RO", b"reru-diff:bitfield", b"GET", b"u5", b"7"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[b"XADD".as_slice(), b"reru-diff:stream", b"1-0", b"f", b"a"] as &[&[u8]],
        &[b"XADD", b"reru-diff:stream", b"1-1", b"f", b"b"],
        &[b"XADD", b"reru-diff:stream", b"2-0", b"f", b"c"],
        &[b"XRANGE", b"reru-diff:stream", b"-", b"+"],
        &[
            b"XREVRANGE",
            b"reru-diff:stream",
            b"+",
            b"-",
            b"COUNT",
            b"2",
        ],
        &[b"XREVRANGE", b"reru-diff:stream", b"(2-0", b"1-0"],
        &[b"XDEL", b"reru-diff:stream", b"2-0"],
        &[b"XTRIM", b"reru-diff:stream", b"MAXLEN", b"0"],
        &[b"XLEN", b"reru-diff:stream"],
        &[b"TYPE", b"reru-diff:stream"],
        &[b"XADD", b"reru-diff:stream", b"2-*", b"f", b"d"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    assert_eq!(ours.call(&[b"EXISTS", b"reru-diff:copy"]), integer(1));
    assert_eq!(redis.call(&[b"EXISTS", b"reru-diff:copy"]), integer(1));
    assert_eq!(ours.call(&[b"MULTI"]), ok());
    assert_eq!(redis.call(&[b"MULTI"]), ok());
    assert_eq!(
        ours.call(&[b"SET", b"reru-diff:copy", b"transaction"]),
        queued()
    );
    assert_eq!(
        redis.call(&[b"SET", b"reru-diff:copy", b"transaction"]),
        queued()
    );
    assert_eq!(ours.call(&[b"EXEC"]), array(vec![ok()]));
    assert_eq!(redis.call(&[b"EXEC"]), array(vec![ok()]));
    let _ = redis.call(&reset);
}

fn compare_owned(ours: &mut Client, redis: &mut Client, args: &[Vec<u8>]) {
    let actual = ours.call_many(args);
    let expected = redis.call_many(args);
    assert_eq!(actual, expected, "reply mismatch for {args:?}");
}

#[test]
fn geo_positions_and_storedist_match_redis_8() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    let mut delete = vec![b"DEL".to_vec()];
    for key in [b"reru-diff:geo:s".as_slice(), b"reru-diff:geo:d"] {
        delete.push(key.to_vec());
    }
    compare_owned(&mut ours, &mut redis, &delete);
    for command in [
        &[
            b"GEOADD".as_slice(),
            b"reru-diff:geo:s",
            b"13.361389",
            b"38.115556",
            b"Palermo",
            b"15.087269",
            b"37.502669",
            b"Catania",
        ] as &[&[u8]],
        &[
            b"GEOSEARCHSTORE",
            b"reru-diff:geo:d",
            b"reru-diff:geo:s",
            b"FROMMEMBER",
            b"Palermo",
            b"BYRADIUS",
            b"200",
            b"km",
            b"ASC",
            b"STOREDIST",
        ],
    ] {
        compare(&mut ours, &mut redis, command);
    }
    for command in [
        &[b"GEOPOS".as_slice(), b"reru-diff:geo:s", b"Palermo"] as &[&[u8]],
        &[b"GEOPOS", b"reru-diff:geo:s", b"Catania"],
        &[b"GEODIST", b"reru-diff:geo:d", b"Palermo", b"Catania"],
        &[
            b"GEOSEARCH",
            b"reru-diff:geo:d",
            b"FROMMEMBER",
            b"Palermo",
            b"BYRADIUS",
            b"200",
            b"km",
            b"ASC",
        ],
        &[b"ZRANGE", b"reru-diff:geo:d", b"0", b"-1", b"WITHSCORES"],
        &[b"GEOPOS", b"reru-diff:geo:d", b"Catania"],
    ] {
        compare(&mut ours, &mut redis, command);
    }
    compare_owned(&mut ours, &mut redis, &delete);
}

#[test]
fn object_encoding_and_refcount_match_redis_8() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());

    let keys: Vec<Vec<u8>> = [
        b"int".as_slice(),
        b"zero",
        b"leading",
        b"plus",
        b"empty",
        b"long",
        b"list",
        b"quicklist",
        b"hash",
        b"bighash",
        b"intset",
        b"set",
        b"bigset",
        b"wideset",
        b"zset",
        b"bigzset",
        b"stream",
        b"missing",
        b"ttlhash",
        b"boundarylist",
    ]
    .iter()
    .map(|key| [b"reru-diff:object:".as_slice(), key].concat())
    .collect();
    // The reference server keeps keys between runs, so start from a known state.
    let mut delete = vec![b"DEL".to_vec()];
    delete.extend(keys.iter().cloned());
    compare_owned(&mut ours, &mut redis, &delete);

    let long = vec![b'x'; 45];
    let huge = vec![b'y'; 9000];
    let long_member = vec![b'm'; 65];
    for command in [
        &[b"SET".as_slice(), keys[0].as_slice(), b"12345"] as &[&[u8]],
        &[b"SET", &keys[1], b"0"],
        &[b"SET", &keys[2], b"0123"],
        &[b"SET", &keys[3], b"+42"],
        &[b"SET", &keys[4], b""],
        &[b"SET", &keys[5], &long],
        &[b"RPUSH", &keys[6], b"a", b"b"],
        &[b"RPUSH", &keys[7], &huge],
        &[b"HSET", &keys[8], b"field", b"value"],
        &[b"HSET", &keys[9], b"field", &long_member],
        &[b"SADD", &keys[10], b"1", b"2"],
        &[b"SADD", &keys[11], b"a", b"b"],
        &[b"SADD", &keys[12], &long_member],
        &[b"ZADD", &keys[14], b"1", b"a"],
        &[b"ZADD", &keys[15], b"1", &long_member],
        &[b"XADD", &keys[16], b"1-0", b"f", b"v"],
        &[b"HSET", &keys[18], b"field", b"value"],
        &[b"HEXPIRE", &keys[18], b"100", b"FIELDS", b"1", b"field"],
        &[b"RPUSH", &keys[19], &vec![b'z'; 8190]],
    ] {
        compare(&mut ours, &mut redis, command);
    }
    let mut wide_set = vec![b"SADD".to_vec(), keys[13].clone()];
    wide_set.extend((1..=129).map(|value| value.to_string().into_bytes()));
    compare_owned(&mut ours, &mut redis, &wide_set);

    for key in &keys {
        compare(&mut ours, &mut redis, &[b"OBJECT", b"ENCODING", key]);
        compare(&mut ours, &mut redis, &[b"OBJECT", b"REFCOUNT", key]);
    }

    for command in [
        &[b"OBJECT".as_slice()] as &[&[u8]],
        &[b"OBJECT", b"ENCODING"],
        &[b"OBJECT", b"REFCOUNT", &keys[0], b"extra"],
        &[b"OBJECT", b"FOO"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    compare_owned(&mut ours, &mut redis, &delete);
}

#[test]
fn lcs_matches_redis_8() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    let keys: Vec<Vec<u8>> = [
        b"a".as_slice(),
        b"b",
        b"tied-a",
        b"tied-b",
        b"bin-a",
        b"bin-b",
        b"list",
    ]
    .iter()
    .map(|key| [b"reru-diff:lcs:".as_slice(), key].concat())
    .collect();
    let mut delete = vec![b"DEL".to_vec()];
    delete.extend(keys.iter().cloned());
    compare_owned(&mut ours, &mut redis, &delete);

    for command in [
        &[b"SET".as_slice(), keys[0].as_slice(), b"ohmytext"] as &[&[u8]],
        &[b"SET", &keys[1], b"mynewtext"],
        &[b"SET", &keys[2], b"abc"],
        &[b"SET", &keys[3], b"bac"],
        &[b"SET", &keys[4], b"\x00\xffA\x00B"],
        &[b"SET", &keys[5], b"\x00\xffA\x00C"],
        &[b"RPUSH", &keys[6], b"x"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    for command in [
        &[b"LCS".as_slice(), keys[0].as_slice(), keys[1].as_slice()] as &[&[u8]],
        &[b"LCS", &keys[0], &keys[1], b"LEN"],
        &[b"LCS", &keys[0], &keys[1], b"IDX"],
        &[b"LCS", &keys[0], &keys[1], b"IDX", b"WITHMATCHLEN"],
        &[
            b"LCS",
            &keys[0],
            &keys[1],
            b"IDX",
            b"MINMATCHLEN",
            b"2",
            b"WITHMATCHLEN",
        ],
        &[b"LCS", &keys[0], &keys[1], b"WITHMATCHLEN"],
        &[b"LCS", &keys[2], &keys[3], b"IDX"],
        &[b"LCS", &keys[4], &keys[5], b"IDX"],
        &[b"LCS", &keys[0], &keys[1], b"LEN", b"IDX"],
        &[b"LCS", &keys[0], &keys[1], b"FOO"],
        &[b"LCS", &keys[0], &keys[1], b"IDX", b"MINMATCHLEN"],
        &[b"LCS", &keys[0], &keys[1], b"IDX", b"MINMATCHLEN", b"x"],
        &[b"LCS", &keys[0], &keys[1], b"IDX", b"MINMATCHLEN", b"-1"],
        &[
            b"LCS",
            &keys[0],
            &keys[1],
            b"IDX",
            b"MINMATCHLEN",
            b"6",
            b"MINMATCHLEN",
            b"0",
        ],
        &[
            b"LCS",
            &keys[0],
            &keys[1],
            b"IDX",
            b"MINMATCHLEN",
            b"0",
            b"MINMATCHLEN",
            b"6",
        ],
        &[b"LCS", &keys[0], &keys[6]],
        &[b"LCS", &keys[0], &keys[6], b"FOO"],
        &[b"LCS", &keys[6], &keys[0], b"LEN", b"IDX"],
        &[b"LCS", &keys[6], &keys[0], b"IDX", b"MINMATCHLEN", b"x"],
        &[b"LCS", &keys[0]],
        &[
            b"LCS",
            b"reru-diff:lcs:missing-a",
            b"reru-diff:lcs:missing-b",
        ],
        &[
            b"LCS",
            b"reru-diff:lcs:missing-a",
            b"reru-diff:lcs:missing-b",
            b"IDX",
        ],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    compare_owned(&mut ours, &mut redis, &delete);
}

#[test]
fn sort_matches_redis_8() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    let client::Reply::Array(Some(entries)) =
        ours.call(&[b"COMMAND", b"INFO", b"SORT", b"SORT_RO"])
    else {
        panic!("invalid ReRu COMMAND INFO reply")
    };
    for entry in &entries {
        compare_command_metadata(entry, &mut redis);
    }

    let (list, words, set, zset, string, out) = (
        b"reru-diff:sort:list".as_slice(),
        b"reru-diff:sort:words".as_slice(),
        b"reru-diff:sort:set".as_slice(),
        b"reru-diff:sort:zset".as_slice(),
        b"reru-diff:sort:string".as_slice(),
        b"reru-diff:sort:out".as_slice(),
    );
    let reset = &[b"DEL".as_slice(), list, words, set, zset, string, out];
    redis.call(reset);
    for command in [
        &[
            b"RPUSH".as_slice(),
            list,
            b"10",
            b"1.0",
            b"-inf",
            b"01",
            b"0x10",
            b"-0",
            b"1",
            b"1e1",
            b"0",
            b"Infinity",
            b"1",
        ] as &[&[u8]],
        &[
            b"RPUSH",
            words,
            b"b\0",
            b"a\0b",
            b"B",
            b"a\0a",
            b"",
            b"\xc3\xa9",
            b"a",
            b"\xff",
        ],
        &[b"SADD", set, b"3", b"+1", b"1", b"01", b"20", b"-7.5"],
        &[
            b"ZADD", zset, b"3", b"1", b"2", b"1.0", b"1", b"20", b"0", b"3",
        ],
        &[b"SET", string, b"x"],
    ] {
        compare(&mut ours, &mut redis, command);
    }

    let options: &[&[&[u8]]] = &[
        &[],
        &[b"DESC"],
        &[b"ALPHA"],
        &[b"alpha", b"desc"],
        &[b"DESC", b"ASC"],
        &[b"LIMIT", b"0", b"3"],
        &[b"LIMIT", b"2", b"4", b"DESC"],
        &[b"ALPHA", b"LIMIT", b"2", b"3"],
        &[b"ALPHA", b"DESC", b"LIMIT", b"1", b"-1"],
        &[b"LIMIT", b"-2", b"3"],
        &[b"LIMIT", b"0", b"0"],
        &[b"LIMIT", b"99", b"1"],
        &[b"LIMIT", b"0", b"1", b"LIMIT", b"1", b"2"],
        &[b"ALPHA\0x"],
        &[b"NOPE"],
        &[b"LIMIT"],
        &[b"LIMIT", b"0"],
        &[b"LIMIT", b"x", b"1", b"NOPE"],
        &[b"LIMIT", b"0", b"+1"],
        &[b"STORE"],
    ];
    for key in [
        list,
        words,
        set,
        zset,
        string,
        b"reru-diff:sort:missing".as_slice(),
    ] {
        for options in options {
            for name in [b"SORT".as_slice(), b"SORT_RO"] {
                let mut command = vec![name, key];
                command.extend(*options);
                compare(&mut ours, &mut redis, &command);
                command.extend([b"STORE".as_slice(), out]);
                compare(&mut ours, &mut redis, &command);
                compare(&mut ours, &mut redis, &[b"LRANGE", out, b"0", b"-1"]);
            }
        }
    }
    for name in [b"SORT".as_slice(), b"SORT_RO"] {
        compare(&mut ours, &mut redis, &[name]);
        compare(&mut ours, &mut redis, &[name, list, b"BY"]);
        compare(&mut ours, &mut redis, &[name, list, b"GET"]);
    }
    redis.call(reset);
}

#[test]
fn sort_by_and_get_match_redis_8() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    // With this many commands, one can take longer on a busy machine.
    let patience = std::time::Duration::from_secs(30);
    let mut ours = Client::on_port_with_read_timeout(server.port, patience);
    let mut redis = Client::on_port_with_read_timeout(port.parse().unwrap(), patience);
    // Commands are written as one line, with `~` for the prefix of every key.
    let words = |line: &str| -> Vec<Vec<u8>> {
        let words = line.split(' ');
        words
            .map(|word| word.replace('~', "reru-diff:sort-by:").into_bytes())
            .collect()
    };
    let reset = "DEL ~list ~set ~zset ~string ~out ~w_10 ~w_1.0 ~w_3 ~w_01 ~w_-7 ~w_-7-> \
                 ~s_10 ~s_1.0 ~s_3 ~s_01 ~s_-7 ~s_1 ~h_10 ~h_1.0 ~h_3 ~h_-7 ~x_10 ~w";
    redis.call_many(&words(reset));
    let mut both = |line: &str| compare_owned(&mut ours, &mut redis, &words(line));
    for line in [
        "RPUSH ~list 10 1.0 3 01 3 -7 1",
        "SADD ~set 10 1.0 3 01 -7 1",
        "ZADD ~zset 5 10 4 1.0 4 3 2 01 1 -7 0 1",
        "SET ~string x",
        // Numbers with a tie, and none for 1. Then strings that all differ.
        "MSET ~w_10 2 ~w_1.0 2 ~w_3 -1.5 ~w_01 0x10 ~w_-7 inf ~w_-7-> arrow",
        "MSET ~s_10 b ~s_1.0 a ~s_3 10 ~s_01 B ~s_-7 9 ~s_1 aa",
        "HSET ~h_10 f 1 g->g x",
        "HSET ~h_1.0 f 3",
        "HSET ~h_3 f 2 g y",
        "HSET ~h_-7 g z",
        "MSET ~x_10 abc ~w never",
    ] {
        both(line);
    }

    let everywhere = [
        "BY ~w_*",
        "BY ~w_* DESC",
        "BY ~w_* LIMIT 1 3",
        "DESC LIMIT 2 9 BY ~w_*",
        "BY ~w_* LIMIT 0 0",
        "BY ~none_*",
        "BY ~none_* DESC LIMIT 1 2",
        "BY ~h_*->f",
        "BY ~h_*->f DESC GET ~h_*->g GET # GET ~w_*",
        "BY ~s_* ALPHA",
        "BY ~s_* ALPHA DESC LIMIT 1 3 GET ~s_*",
        "GET #",
        "GET # GET # LIMIT 0 2",
        "GET ~w_* LIMIT 1 4",
        "GET ~h_*->g->g GET ~w_*-> GET ~h_* GET ~w_*->f",
        "GET ~w GET ~h_10->f GET #x LIMIT 0 1",
        // A weight that is no number.
        "BY ~x_*",
        "BY ~x_* LIMIT 0 0",
        "BY ~s_* GET #",
        "BY ~x_* BY ~w_*",
        // Errors.
        "BY",
        "GET",
        "BY ~w_* NOPE",
        "NOPE BY ~w_*",
    ];
    let unsorted = [
        "BY nosort",
        "BY nosort DESC",
        "BY nosort LIMIT 1 3",
        "BY nosort DESC LIMIT -1 2 GET # GET ~w_*",
        "BY nosort->f BY ~x_*",
        "BY ~x_* BY # ALPHA",
    ];
    // Equal strings keep the order of a list, unless LIMIT leaves some out.
    let ties = [
        "BY ~none_* ALPHA",
        "BY ~w_* ALPHA DESC",
        "BY ~w_* ALPHA LIMIT 0 99",
    ];
    for key in ["~list", "~set", "~zset", "~string", "~missing"] {
        let mut check = |options: &str, returned: bool| {
            for name in ["SORT", "SORT_RO"] {
                if returned {
                    both(&format!("{name} {key} {options}"));
                }
                both(&format!("{name} {key} {options} STORE ~out"));
                both("LRANGE ~out 0 -1");
            }
        };
        for options in everywhere {
            check(options, true);
        }
        // Redis returns an unsorted set in the order of its table.
        for options in unsorted {
            check(options, key != "~set");
        }
        if key == "~list" {
            for options in ties {
                check(options, true);
            }
        }
    }
    both(reset);
}

#[test]
fn info_keyspace_row_shape_matches_redis_8_10() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    let client::Reply::Array(Some(probe)) = redis.call(&[b"COMMAND", b"INFO", b"HSETEX"]) else {
        panic!("invalid Redis COMMAND INFO probe")
    };
    if matches!(probe.first(), Some(client::Reply::Bulk(None))) {
        return;
    }

    let empty_ours = match ours.call(&[b"INFO", b"keyspace"]) {
        client::Reply::Bulk(Some(bytes)) => String::from_utf8(bytes).unwrap(),
        other => panic!("unexpected ReRu INFO keyspace reply: {other:?}"),
    };
    assert_eq!(empty_ours, "# Keyspace\r\n");

    let key = b"reru-diff:info-keyspace:hash";
    assert_eq!(redis.call(&[b"HSET", key, b"f1", b"v1"]), integer(1));
    assert_eq!(ours.call(&[b"HSET", key, b"f1", b"v1"]), integer(1));
    let redis_info = match redis.call(&[b"INFO", b"keyspace"]) {
        client::Reply::Bulk(Some(bytes)) => String::from_utf8(bytes).unwrap(),
        other => panic!("unexpected Redis INFO keyspace reply: {other:?}"),
    };
    let ours_info = match ours.call(&[b"INFO", b"keyspace"]) {
        client::Reply::Bulk(Some(bytes)) => String::from_utf8(bytes).unwrap(),
        other => panic!("unexpected ReRu INFO keyspace reply: {other:?}"),
    };
    let field_names = |info: &str| -> Vec<String> {
        let row = info
            .lines()
            .find_map(|line| line.strip_prefix("db0:"))
            .unwrap_or_else(|| panic!("missing db0 row in {info:?}"));
        row.split(',')
            .map(|pair| pair.split('=').next().unwrap().to_owned())
            .collect()
    };
    assert!(redis_info.starts_with("# Keyspace\r\n"));
    assert!(ours_info.starts_with("# Keyspace\r\n"));
    assert_eq!(field_names(&ours_info), field_names(&redis_info));

    redis.call(&[b"DEL", key]);
    ours.call(&[b"DEL", key]);
}

// Only requests that leave a primary a primary: the reference must stay clean
// for the other tests that share it.
#[test]
fn replicaof_replies_on_a_primary_match_redis_8() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    for command in [
        &[b"REPLICAOF".as_slice(), b"NO", b"ONE"][..],
        &[b"replicaof", b"no", b"one"],
        &[b"REPLICAOF"],
        &[b"REPLICAOF", b"NO"],
        &[b"REPLICAOF", b"a", b"1", b"b"],
        &[b"REPLICAOF", b"127.0.0.1", b"abc"],
        &[b"REPLICAOF", b"127.0.0.1", b"-1"],
        &[b"REPLICAOF", b"127.0.0.1", b"65536"],
        &[b"REPLICAOF", b"127.0.0.1", b"+1"],
        &[b"REPLICAOF", b"127.0.0.1", b"01"],
        &[b"REPLICAOF", b"NO", b"TWO"],
        &[b"MULTI"],
        &[b"REPLICAOF", b"NO", b"ONE"],
        &[b"EXEC"],
    ] {
        compare(&mut ours, &mut redis, command);
    }
}

#[test]
fn unknown_command_errors_match_redis_8() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = common::Server::start();
    let mut ours = Client::new(&server);
    let mut redis = Client::on_port(port.parse().unwrap());
    let long_name = [b'A'; 129];
    let long_arg = [b'x'; 130];
    let arg70_a = [b'a'; 70];
    let arg70_b = [b'b'; 70];
    let arg124 = [b'a'; 124];
    let arg125 = [b'a'; 125];
    for command in [
        &[b"FOO".as_slice()][..],
        &[b""],
        &[b"FOO", b"a", b"b"],
        &[b"FOO", b"", b"a"],
        &[&long_name],
        &[b"FOO", &long_arg],
        &[b"FOO", &arg70_a, &arg70_b],
        &[b"FOO", &arg124, b"xyz"],
        &[b"FOO", &arg125, b"xyz"],
        &[b"FOO\r\nBAR"],
        &[b"FOO", b"a\r\nb", b"c\nd"],
        &[b"F\xffO", b"a\xfe\xfdb"],
        &[b"F\x00O", b"a\x00b", b"c"],
    ] {
        compare(&mut ours, &mut redis, command);
    }
    for command in [
        &[b"MULTI".as_slice()][..],
        &[b"FOO", b"a", b"b"],
        &[b"EXEC"],
    ] {
        compare(&mut ours, &mut redis, command);
    }
}
