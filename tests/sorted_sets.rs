#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
mod client;
mod common;
use client::{array, integer, ok, queued, Client, Reply};

fn bulk(bytes: &[u8]) -> Reply {
    Reply::Bulk(Some(bytes.to_vec()))
}
fn values(bytes: &[&[u8]]) -> Reply {
    array(bytes.iter().map(|value| bulk(value)).collect())
}

#[test]
fn rank_withscore_returns_rank_and_score_or_null_array() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"board", b"-1.5", b"a\0", b"-1.5", b"b", b"8", b"c"]),
        integer(3)
    );
    assert_eq!(c.call(&[b"SET", b"string", b"value"]), ok());

    for (command, rank) in [(b"ZRANK".as_slice(), 0), (b"ZREVRANK".as_slice(), 2)] {
        assert_eq!(c.call(&[command, b"board", b"a\0"]), integer(rank));
        for option in [b"wItHsCoRe".as_slice(), b"WITHSCORE\0suffix"] {
            assert_eq!(
                c.call(&[command, b"board", b"a\0", option]),
                array(vec![integer(rank), bulk(b"-1.5")])
            );
        }
        for (key, member) in [
            (b"board".as_slice(), b"unknown".as_slice()),
            (b"absent", b"a\0"),
        ] {
            assert_eq!(c.call(&[command, key, member]), Reply::Bulk(None));
            assert_eq!(
                c.call(&[command, key, member, b"WITHSCORE"]),
                Reply::Array(None)
            );
        }
        assert_eq!(
            c.call(&[command, b"string", b"a\0", b"WITHSCORE"]),
            Reply::Error(
                b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec()
            )
        );
        assert_eq!(
            c.call(&[command, b"string", b"a\0", b"WITHSCORES"]),
            Reply::Error(b"ERR syntax error".to_vec())
        );
    }
}

#[test]
fn rank_withscore_executes_inside_a_transaction() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"MULTI"]), ok());
    for command in [
        [b"ZADD".as_slice(), b"board", b"25", b"ben"].as_slice(),
        &[b"ZRANK", b"board", b"ben", b"WITHSCORE"],
        &[b"ZREVRANK", b"board", b"ben", b"WITHSCORE"],
        &[b"ZRANK", b"board", b"absent", b"WITHSCORE"],
        &[b"ZREVRANK", b"board", b"ben", b"WITHSCORES"],
    ] {
        assert_eq!(c.call(command), queued());
    }
    assert_eq!(
        c.call(&[b"EXEC"]),
        array(vec![
            integer(1),
            array(vec![integer(0), bulk(b"25")]),
            array(vec![integer(0), bulk(b"25")]),
            Reply::Array(None),
            Reply::Error(b"ERR syntax error".to_vec()),
        ])
    );
}

fn scan_page(reply: Reply) -> (Vec<u8>, Vec<Reply>) {
    let Reply::Array(Some(mut parts)) = reply else {
        panic!("expected two-part scan reply");
    };
    assert_eq!(parts.len(), 2);
    let Reply::Bulk(Some(cursor)) = parts.remove(0) else {
        panic!("expected cursor bulk string");
    };
    let Reply::Array(Some(values)) = parts.remove(0) else {
        panic!("expected scan members");
    };
    (cursor, values)
}

#[test]
fn sorted_set_scan_and_multi_score_handle_missing_members_and_binary_names() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZMSCORE", b"missing", b"a"]),
        array(vec![Reply::Bulk(None)])
    );
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"3", b"c", b"1", b"a", b"2", b"b\0"]),
        integer(3)
    );
    assert_eq!(
        c.call(&[b"ZMSCORE", b"z", b"b\0", b"none", b"a"]),
        array(vec![bulk(b"2"), Reply::Bulk(None), bulk(b"1")])
    );
    let (cursor, values) =
        scan_page(c.call(&[b"ZSCAN", b"z", b"0", b"COUNT", b"1", b"MATCH", b"b*"]));
    assert_eq!(cursor, b"1");
    assert!(values.is_empty());
    let (cursor, values) =
        scan_page(c.call(&[b"ZSCAN", b"z", &cursor, b"COUNT", b"2", b"MATCH", b"b*"]));
    assert_eq!(cursor, b"0");
    assert_eq!(values, vec![bulk(b"b\0"), bulk(b"2")]);
    assert!(matches!(
        c.call(&[b"ZSCAN", b"z", b"oops"]),
        Reply::Error(_)
    ));
    assert!(matches!(
        c.call(&[b"ZSCAN", b"z", b"0", b"COUNT", b"0"]),
        Reply::Error(_)
    ));
}

#[test]
fn sorted_set_pop_orders_scores_removes_empty_key_and_retains_expiry() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"ZPOPMIN", b"missing"]), array(vec![]));
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"1", b"a", b"2", b"b", b"2", b"c"]),
        integer(3)
    );
    assert_eq!(c.call(&[b"PEXPIRE", b"z", b"60000"]), integer(1));
    assert_eq!(
        c.call(&[b"ZPOPMAX", b"z", b"2"]),
        values(&[b"c", b"2", b"b", b"2"])
    );
    assert_eq!(c.call(&[b"ZCARD", b"z"]), integer(1));
    assert!(matches!(c.call(&[b"PTTL", b"z"]), Reply::Integer(value) if value > 0));
    assert_eq!(c.call(&[b"ZPOPMIN", b"z"]), values(&[b"a", b"1"]));
    assert_eq!(c.call(&[b"TYPE", b"z"]), Reply::Simple(b"none".to_vec()));
    assert!(matches!(
        c.call(&[b"ZPOPMAX", b"z", b"-1"]),
        Reply::Error(_)
    ));
}

#[test]
fn score_range_supports_exclusive_bounds_reverse_and_pagination() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"1", b"a", b"2", b"b", b"2", b"c", b"3", b"d"]),
        integer(4)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"(1", b"3", b"BYSCORE"]),
        values(&[b"b", b"c", b"d"])
    );
    assert_eq!(
        c.call(&[
            b"ZRANGE",
            b"z",
            b"3",
            b"(1",
            b"BYSCORE",
            b"REV",
            b"LIMIT",
            b"1",
            b"1",
            b"WITHSCORES"
        ]),
        values(&[b"c", b"2"])
    );
    assert_eq!(
        c.call(&[b"ZRANGEBYSCORE", b"z", b"-inf", b"2", b"LIMIT", b"1", b"2"]),
        values(&[b"b", b"c"])
    );
    assert_eq!(
        c.call(&[b"ZREVRANGEBYSCORE", b"z", b"+inf", b"(1", b"WITHSCORES"]),
        values(&[b"d", b"3", b"c", b"2", b"b", b"2"])
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"0", b"-1"]),
        values(&[b"a", b"b", b"c", b"d"])
    );
    assert!(matches!(
        c.call(&[b"ZRANGE", b"z", b"0", b"-1", b"LIMIT", b"0", b"1"]),
        Reply::Error(message)
            if message
                == b"ERR syntax error, LIMIT is only supported in combination with either BYSCORE or BYLEX"
    ));
}

#[test]
fn sorted_set_range_removal_updates_indexes_and_deletes_empty_key() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"1", b"a", b"2", b"b", b"2", b"c", b"3", b"d"]),
        integer(4)
    );
    assert_eq!(
        c.call(&[b"ZREMRANGEBYSCORE", b"z", b"(1", b"2"]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"0", b"-1"]),
        values(&[b"a", b"d"])
    );
    assert_eq!(
        c.call(&[b"ZREMRANGEBYRANK", b"z", b"-1", b"-1"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"d"]), Reply::Bulk(None));
    assert_eq!(c.call(&[b"ZREMRANGEBYRANK", b"z", b"0", b"-1"]), integer(1));
    assert_eq!(c.call(&[b"TYPE", b"z"]), Reply::Simple(b"none".to_vec()));
    assert_eq!(
        c.call(&[b"ZREMRANGEBYSCORE", b"missing", b"-inf", b"+inf"]),
        integer(0)
    );
    assert!(matches!(
        c.call(&[b"ZREMRANGEBYRANK", b"missing", b"bad", b"1"]),
        Reply::Error(_)
    ));
}

#[test]
fn lexicographic_ranges_count_page_and_remove_binary_members() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"lex", b"0", b"a", b"0", b"b\0", b"0", b"c", b"0", b"d"]),
        integer(4)
    );
    assert_eq!(c.call(&[b"ZLEXCOUNT", b"lex", b"(a", b"[c"]), integer(2));
    assert_eq!(
        c.call(&[b"ZRANGEBYLEX", b"lex", b"-", b"+"]),
        values(&[b"a", b"b\0", b"c", b"d"])
    );
    assert_eq!(
        c.call(&[b"ZRANGEBYLEX", b"lex", b"-", b"+", b"LIMIT", b"1", b"2"]),
        values(&[b"b\0", b"c"])
    );
    assert_eq!(
        c.call(&[b"ZREVRANGEBYLEX", b"lex", b"+", b"[b", b"LIMIT", b"0", b"2"]),
        values(&[b"d", b"c"])
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"lex", b"[b", b"+", b"BYLEX", b"LIMIT", b"1", b"2"]),
        values(&[b"c", b"d"])
    );
    assert!(matches!(
        c.call(&[b"ZRANGE", b"lex", b"[b", b"+", b"BYLEX", b"WITHSCORES"]),
        Reply::Error(_)
    ));
    assert_eq!(
        c.call(&[b"ZRANGE", b"lex", b"+", b"[b", b"BYLEX", b"REV"]),
        values(&[b"d", b"c", b"b\0"])
    );
    assert_eq!(
        c.call(&[b"ZREMRANGEBYLEX", b"lex", b"[b", b"(d"]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"lex", b"0", b"-1"]),
        values(&[b"a", b"d"])
    );
    assert!(matches!(
        c.call(&[b"ZLEXCOUNT", b"lex", b"a", b"z"]),
        Reply::Error(_)
    ));
}

#[test]
fn score_order_uses_binary_member_ties_and_negative_indexes() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"2", b"b", b"1", b"a\0", b"2", b"a", b"-inf", b"first"]),
        integer(4)
    );
    assert_eq!(c.call(&[b"TYPE", b"z"]), Reply::Simple(b"zset".to_vec()));
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"0", b"-1"]),
        values(&[b"first", b"a\0", b"a", b"b"])
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"-3", b"-1", b"WITHSCORES"]),
        values(&[b"a\0", b"1", b"a", b"2", b"b", b"2"])
    );
    assert_eq!(
        c.call(&[b"ZREVRANGE", b"z", b"0", b"1"]),
        values(&[b"b", b"a"])
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"0", b"1", b"REV"]),
        values(&[b"b", b"a"])
    );
    assert_eq!(c.call(&[b"ZRANK", b"z", b"a\0"]), integer(1));
    assert_eq!(c.call(&[b"ZREVRANK", b"z", b"b"]), integer(0));
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"first"]), bulk(b"-inf"));
    assert_eq!(c.call(&[b"ZCARD", b"z"]), integer(4));
    assert_eq!(c.call(&[b"ZRANGE", b"z", b"4", b"9"]), array(vec![]));
}

#[test]
fn add_flags_count_new_or_changed_members_and_reject_conflicts() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"ZADD", b"z", b"1", b"a"]), integer(1));
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"NX", b"2", b"a", b"2", b"b"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"XX", b"3", b"a", b"3", b"missing"]),
        integer(0)
    );
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"CH", b"GT", b"2", b"a", b"4", b"b"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"CH", b"LT", b"2", b"a", b"5", b"b"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"a"]), bulk(b"2"));
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"b"]), bulk(b"4"));
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"XX", b"INCR", b"5", b"missing"]),
        Reply::Bulk(None)
    );
    assert_eq!(c.call(&[b"ZADD", b"z", b"INCR", b"2", b"a"]), bulk(b"4"));
    assert_eq!(c.call(&[b"ZINCRBY", b"z", b"-1", b"a"]), bulk(b"3"));
}

#[test]
fn zadd_option_errors_preserve_members_and_scores() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"ZADD", b"z", b"7", b"a"]), integer(1));

    let nx_xx = "ERR XX and NX options at the same time are not compatible";
    let comparison = "ERR GT, LT, and/or NX options at the same time are not compatible";
    let incr = "ERR INCR option supports a single increment-element pair";
    for (command, expected) in [
        ("ZADD z NX XX 1 a", nx_xx),
        ("ZADD z NX GT 1 a", comparison),
        ("ZADD z NX LT 1 a", comparison),
        ("ZADD z GT LT 1 a", comparison),
        ("ZADD z INCR 1 a 2 b", incr),
        ("ZADD z NX XX 1", "ERR syntax error"),
        ("ZADD z NX XX GT 1 a", nx_xx),
        ("ZADD z NX GT INCR bad a 2 b", comparison),
        ("ZADD z INCR bad a 2 b", incr),
    ] {
        let args: Vec<_> = command
            .split_ascii_whitespace()
            .map(str::as_bytes)
            .collect();
        assert_eq!(
            c.call(&args),
            Reply::Error(expected.as_bytes().to_vec()),
            "{command}"
        );
        assert_eq!(
            c.call(&[b"ZRANGE", b"z", b"0", b"-1", b"WITHSCORES"]),
            array(vec![bulk(b"a"), bulk(b"7")])
        );
    }
}

#[test]
fn count_remove_missing_and_wrong_type_behave_consistently() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"ZCARD", b"missing"]), integer(0));
    assert_eq!(c.call(&[b"ZSCORE", b"missing", b"a"]), Reply::Bulk(None));
    assert_eq!(c.call(&[b"ZRANK", b"missing", b"a"]), Reply::Bulk(None));
    assert_eq!(c.call(&[b"ZRANGE", b"missing", b"0", b"-1"]), array(vec![]));
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"1", b"a", b"2", b"b", b"3", b"c"]),
        integer(3)
    );
    assert_eq!(c.call(&[b"ZCOUNT", b"z", b"(1", b"3"]), integer(2));
    assert_eq!(c.call(&[b"ZCOUNT", b"z", b"2", b"(3"]), integer(1));
    assert_eq!(
        c.call(&[b"ZREM", b"z", b"a", b"a", b"not-there"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"ZREM", b"z", b"b", b"c"]), integer(2));
    assert_eq!(c.call(&[b"TYPE", b"z"]), Reply::Simple(b"none".to_vec()));
    assert_eq!(c.call(&[b"SET", b"string", b"value"]), ok());
    for args in [
        &[b"ZADD".as_slice(), b"string", b"1", b"x"][..],
        &[b"ZRANGE".as_slice(), b"string", b"0", b"-1"][..],
        &[b"ZREM".as_slice(), b"string", b"x"][..],
    ] {
        assert!(matches!(c.call(args), Reply::Error(_)));
    }
}

#[test]
fn malformed_scores_are_atomic_and_expiry_survives_updates() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert!(matches!(
        c.call(&[b"ZADD", b"z", b"1", b"a", b"NaN", b"b"]),
        Reply::Error(_)
    ));
    assert_eq!(c.call(&[b"EXISTS", b"z"]), integer(0));
    assert_eq!(c.call(&[b"ZADD", b"z", b"1", b"a"]), integer(1));
    assert_eq!(c.call(&[b"EXPIRE", b"z", b"100"]), integer(1));
    assert!(matches!(
        c.call(&[b"ZADD", b"z", b"2", b"a", b"invalid", b"b"]),
        Reply::Error(_)
    ));
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"a"]), bulk(b"1"));
    assert_eq!(c.call(&[b"ZINCRBY", b"z", b"2", b"a"]), bulk(b"3"));
    assert_eq!(c.call(&[b"TTL", b"z"]), integer(100));
    assert!(matches!(
        c.call(&[b"ZADD", b"z", b"+inf", b"infinite"]),
        Reply::Integer(1)
    ));
    assert!(matches!(
        c.call(&[b"ZINCRBY", b"z", b"-inf", b"infinite"]),
        Reply::Error(_)
    ));
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"infinite"]), bulk(b"inf"));
}

#[test]
fn sorted_sets_work_in_transactions_and_watch_tracks_real_changes() {
    let server = common::Server::start();
    let mut watcher = Client::new(&server);
    let mut writer = Client::new(&server);
    assert_eq!(writer.call(&[b"ZADD", b"z", b"1", b"a"]), integer(1));
    assert_eq!(watcher.call(&[b"WATCH", b"z"]), ok());
    assert_eq!(writer.call(&[b"ZADD", b"z", b"NX", b"2", b"a"]), integer(0));
    assert_eq!(writer.call(&[b"ZREM", b"z", b"missing"]), integer(0));
    assert_eq!(watcher.call(&[b"MULTI"]), ok());
    assert_eq!(watcher.call(&[b"EXEC"]), array(vec![]));
    assert_eq!(watcher.call(&[b"WATCH", b"z"]), ok());
    assert_eq!(writer.call(&[b"ZADD", b"z", b"CH", b"2", b"a"]), integer(1));
    assert_eq!(watcher.call(&[b"MULTI"]), ok());
    assert_eq!(watcher.call(&[b"EXEC"]), Reply::Array(None));
    assert_eq!(writer.call(&[b"MULTI"]), ok());
    assert_eq!(writer.call(&[b"ZADD", b"z", b"3", b"b"]), queued());
    assert_eq!(writer.call(&[b"ZRANGE", b"z", b"0", b"-1"]), queued());
    assert_eq!(
        writer.call(&[b"EXEC"]),
        array(vec![integer(1), values(&[b"a", b"b"])])
    );
}

#[test]
fn range_store_mirrors_zrange_for_rank_score_and_lex_ranges() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"src", b"1", b"a", b"2", b"b", b"2", b"c", b"3", b"d",]),
        integer(4)
    );
    assert_eq!(
        c.call(&[b"ZADD", b"lex", b"0", b"a", b"0", b"b", b"0", b"c", b"0", b"d"]),
        integer(4)
    );

    // Rank range.
    assert_eq!(
        c.call(&[b"ZRANGESTORE", b"rank-out", b"src", b"1", b"2"]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"rank-out", b"0", b"-1", b"WITHSCORES"]),
        c.call(&[b"ZRANGE", b"src", b"1", b"2", b"WITHSCORES"])
    );

    // Rank range, reversed: only the top ranks are stored.
    assert_eq!(
        c.call(&[b"ZRANGESTORE", b"rev-out", b"src", b"0", b"1", b"REV"]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"rev-out", b"0", b"-1", b"REV"]),
        values(&[b"d", b"c"])
    );

    // Score range with pagination.
    assert_eq!(
        c.call(&[
            b"ZRANGESTORE",
            b"score-out",
            b"src",
            b"(1",
            b"3",
            b"BYSCORE",
            b"LIMIT",
            b"1",
            b"2",
        ]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"score-out", b"0", b"-1", b"WITHSCORES"]),
        c.call(&[
            b"ZRANGE",
            b"src",
            b"(1",
            b"3",
            b"BYSCORE",
            b"LIMIT",
            b"1",
            b"2",
            b"WITHSCORES",
        ])
    );

    // Score range, reversed: the highest two scores are stored.
    assert_eq!(
        c.call(&[
            b"ZRANGESTORE",
            b"rev-score-out",
            b"src",
            b"+inf",
            b"-inf",
            b"BYSCORE",
            b"REV",
            b"LIMIT",
            b"0",
            b"2",
        ]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"rev-score-out", b"0", b"-1", b"REV"]),
        values(&[b"d", b"c"])
    );

    // Lex range with a count.
    assert_eq!(
        c.call(&[
            b"ZRANGESTORE",
            b"lex-out",
            b"lex",
            b"-",
            b"+",
            b"BYLEX",
            b"LIMIT",
            b"1",
            b"2",
        ]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"lex-out", b"0", b"-1"]),
        values(&[b"b", b"c"])
    );

    // Lex range, reversed: the last two members are stored.
    assert_eq!(
        c.call(&[
            b"ZRANGESTORE",
            b"rev-lex-out",
            b"lex",
            b"+",
            b"-",
            b"BYLEX",
            b"REV",
            b"LIMIT",
            b"0",
            b"2",
        ]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"rev-lex-out", b"0", b"-1", b"REV"]),
        values(&[b"d", b"c"])
    );
}

#[test]
fn range_store_stores_atomically_and_does_not_inherit_the_source_ttl() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"src", b"1", b"a", b"2", b"b", b"3", b"c"]),
        integer(3)
    );
    assert_eq!(c.call(&[b"EXPIRE", b"src", b"100"]), integer(1));

    // The destination is overwritten and keeps no TTL, unlike the source.
    assert_eq!(c.call(&[b"ZADD", b"dst", b"9", b"old"]), integer(1));
    assert_eq!(c.call(&[b"EXPIRE", b"dst", b"100"]), integer(1));
    assert_eq!(
        c.call(&[b"ZRANGESTORE", b"dst", b"src", b"0", b"0"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"dst", b"0", b"-1", b"WITHSCORES"]),
        values(&[b"a", b"1"])
    );
    assert_eq!(c.call(&[b"TTL", b"dst"]), integer(-1));

    // The source is untouched, TTL included.
    assert_eq!(c.call(&[b"ZCARD", b"src"]), integer(3));
    assert_eq!(c.call(&[b"TTL", b"src"]), integer(100));

    // Storing into the source itself keeps only the selected members.
    assert_eq!(
        c.call(&[b"ZRANGESTORE", b"src", b"src", b"0", b"0"]),
        integer(1)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"src", b"0", b"-1", b"WITHSCORES"]),
        values(&[b"a", b"1"])
    );
}

#[test]
fn range_store_deletes_the_destination_when_nothing_matches() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"src", b"1", b"a", b"2", b"b"]),
        integer(2)
    );
    // A destination that had a TTL is deleted, not left expired.
    assert_eq!(c.call(&[b"ZADD", b"dst", b"1", b"x"]), integer(1));
    assert_eq!(c.call(&[b"EXPIRE", b"dst", b"100"]), integer(1));
    assert_eq!(
        c.call(&[b"ZRANGESTORE", b"dst", b"src", b"5", b"9"]),
        integer(0)
    );
    assert_eq!(c.call(&[b"EXISTS", b"dst"]), integer(0));

    // A missing source is the same as an empty result.
    assert_eq!(c.call(&[b"ZADD", b"dst", b"1", b"x"]), integer(1));
    assert_eq!(
        c.call(&[b"ZRANGESTORE", b"dst", b"missing", b"0", b"-1"]),
        integer(0)
    );
    assert_eq!(c.call(&[b"EXISTS", b"dst"]), integer(0));

    // Nothing to delete is not a modification, so WATCH stays intact.
    assert_eq!(c.call(&[b"WATCH", b"dst"]), ok());
    assert_eq!(
        c.call(&[b"ZRANGESTORE", b"dst", b"missing", b"0", b"-1"]),
        integer(0)
    );
    assert_eq!(c.call(&[b"MULTI"]), ok());
    assert_eq!(c.call(&[b"EXEC"]), array(vec![]));
}

#[test]
fn range_store_runs_inside_transactions_and_accepts_options_in_any_order() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"src", b"1", b"a", b"2", b"b", b"3", b"c"]),
        integer(3)
    );

    // Redis accepts LIMIT before the BY* option; the result must not change.
    assert_eq!(
        c.call(&[b"ZRANGE", b"src", b"-inf", b"+inf", b"LIMIT", b"1", b"2", b"BYSCORE"]),
        c.call(&[b"ZRANGE", b"src", b"-inf", b"+inf", b"BYSCORE", b"LIMIT", b"1", b"2"])
    );
    assert_eq!(
        c.call(&[
            b"ZRANGESTORE",
            b"out",
            b"src",
            b"-inf",
            b"+inf",
            b"LIMIT",
            b"1",
            b"2",
            b"BYSCORE",
        ]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"out", b"0", b"-1"]),
        values(&[b"b", b"c"])
    );

    assert_eq!(c.call(&[b"MULTI"]), ok());
    assert_eq!(
        c.call(&[b"ZRANGESTORE", b"out", b"src", b"0", b"0"]),
        queued()
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"out", b"0", b"-1", b"WITHSCORES"]),
        queued()
    );
    assert_eq!(
        c.call(&[b"EXEC"]),
        array(vec![integer(1), values(&[b"a", b"1"])])
    );
}

#[test]
fn range_store_rejects_bad_arity_syntax_and_wrong_types() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"ZADD", b"src", b"1", b"a"]), integer(1));
    assert_eq!(c.call(&[b"SET", b"string", b"value"]), ok());

    assert_eq!(
        c.call(&[b"ZRANGESTORE", b"dst", b"src", b"0"]),
        Reply::Error(b"ERR wrong number of arguments for 'zrangestore' command".to_vec())
    );
    assert!(matches!(
        c.call(&[
            b"ZRANGESTORE",
            b"dst",
            b"src",
            b"0",
            b"-1",
            b"LIMIT",
            b"0",
            b"1"
        ]),
        Reply::Error(message)
            if message
                == b"ERR syntax error, LIMIT is only supported in combination with either BYSCORE or BYLEX"
    ));
    assert!(matches!(
        c.call(&[b"ZRANGESTORE", b"dst", b"src", b"0", b"-1", b"WITHSCORES"]),
        Reply::Error(_)
    ));
    assert!(matches!(
        c.call(&[b"ZRANGESTORE", b"dst", b"src", b"0", b"-1", b"NOPE"]),
        Reply::Error(_)
    ));
    assert_eq!(
        c.call(&[b"ZRANGESTORE", b"dst", b"string", b"0", b"-1"]),
        Reply::Error(b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec())
    );

    // A rejected command must leave an existing destination unchanged.
    assert_eq!(c.call(&[b"ZADD", b"dst", b"5", b"keep"]), integer(1));
    assert!(matches!(
        c.call(&[b"ZRANGESTORE", b"dst", b"src", b"0", b"-1", b"NOPE"]),
        Reply::Error(_)
    ));
    assert_eq!(
        c.call(&[b"ZRANGE", b"dst", b"0", b"-1", b"WITHSCORES"]),
        values(&[b"keep", b"5"])
    );
}

#[test]
fn score_bounds_and_negative_limit_offsets_match_redis() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"1", b"a", b"2", b"b", b"3", b"c", b"4", b"d",]),
        integer(4)
    );
    assert_eq!(
        c.call(&[b"ZADD", b"lex", b"0", b"a", b"0", b"b", b"0", b"c"]),
        integer(3)
    );

    // A negative LIMIT offset selects nothing instead of failing.
    for command in [
        &[
            b"ZRANGE".as_slice(),
            b"z",
            b"-inf",
            b"+inf",
            b"BYSCORE",
            b"LIMIT",
            b"-1",
            b"2",
        ] as &[&[u8]],
        &[
            b"ZRANGE", b"z", b"+inf", b"-inf", b"BYSCORE", b"REV", b"LIMIT", b"-1", b"2",
        ],
        &[
            b"ZRANGEBYSCORE",
            b"z",
            b"-inf",
            b"+inf",
            b"LIMIT",
            b"-3",
            b"2",
        ],
        &[
            b"ZRANGE", b"lex", b"-", b"+", b"BYLEX", b"LIMIT", b"-1", b"2",
        ],
        &[b"ZRANGEBYLEX", b"lex", b"-", b"+", b"LIMIT", b"-2", b"1"],
    ] {
        assert_eq!(c.call(command), array(vec![]), "{command:?}");
    }
    assert_eq!(
        c.call(&[
            b"ZRANGESTORE",
            b"out",
            b"z",
            b"-inf",
            b"+inf",
            b"BYSCORE",
            b"LIMIT",
            b"-1",
            b"2",
        ]),
        integer(0)
    );

    // ZRANGESTORE deletes the destination, as for any empty selection.
    assert_eq!(c.call(&[b"ZADD", b"out", b"1", b"keep"]), integer(1));
    assert_eq!(
        c.call(&[
            b"ZRANGESTORE",
            b"out",
            b"z",
            b"-inf",
            b"+inf",
            b"BYSCORE",
            b"LIMIT",
            b"-1",
            b"2",
        ]),
        integer(0)
    );
    assert_eq!(c.call(&[b"EXISTS", b"out"]), integer(0));

    // Positive offsets and negative counts still work.
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"-inf", b"+inf", b"BYSCORE", b"LIMIT", b"1", b"2",]),
        values(&[b"b", b"c"])
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"-inf", b"+inf", b"BYSCORE", b"LIMIT", b"2", b"-1",]),
        values(&[b"c", b"d"])
    );

    // Score-bound errors use the Redis text on every command that takes them.
    for command in [
        &[b"ZRANGE".as_slice(), b"z", b"bad", b"3", b"BYSCORE"] as &[&[u8]],
        &[b"ZRANGEBYSCORE", b"z", b"bad", b"3"],
        &[b"ZREVRANGEBYSCORE", b"z", b"3", b"(bad"],
        &[b"ZCOUNT", b"z", b"bad", b"3"],
        &[b"ZREMRANGEBYSCORE", b"z", b"bad", b"3"],
        &[b"ZRANGESTORE", b"out", b"z", b"bad", b"3", b"BYSCORE"],
    ] {
        assert_eq!(
            c.call(command),
            Reply::Error(b"ERR min or max is not a float".to_vec()),
            "{command:?}"
        );
    }

    // Score arguments keep their own message.
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"bad", b"m"]),
        Reply::Error(b"ERR value is not a valid float".to_vec())
    );
    assert_eq!(
        c.call(&[b"ZINCRBY", b"z", b"bad", b"a"]),
        Reply::Error(b"ERR value is not a valid float".to_vec())
    );

    // An empty bound reads as zero; an empty score argument does not.
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"", b"2", b"BYSCORE"]),
        values(&[b"a", b"b"])
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"(", b"2", b"BYSCORE"]),
        values(&[b"a", b"b"])
    );
    assert_eq!(c.call(&[b"ZCOUNT", b"z", b"", b"2"]), integer(2));
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"", b"m"]),
        Reply::Error(b"ERR value is not a valid float".to_vec())
    );

    // Non-integer LIMIT operands keep the integer message.
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"-inf", b"+inf", b"BYSCORE", b"LIMIT", b"x", b"1",]),
        Reply::Error(b"ERR value is not an integer or out of range".to_vec())
    );
    assert_eq!(
        c.call(&[b"ZRANGE", b"z", b"-inf", b"+inf", b"BYSCORE", b"LIMIT", b"0", b"x",]),
        Reply::Error(b"ERR value is not an integer or out of range".to_vec())
    );
}

#[test]
fn zadd_gt_lt_incr_compares_the_resulting_score() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"ZADD", b"z", b"10", b"m"]), integer(1));
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"GT", b"INCR", b"5", b"m"]),
        bulk(b"15")
    );
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"m"]), bulk(b"15"));
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"LT", b"INCR", b"5", b"m"]),
        Reply::Bulk(None)
    );
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"m"]), bulk(b"15"));
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"LT", b"INCR", b"-10", b"m"]),
        bulk(b"5")
    );
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"GT", b"INCR", b"-10", b"m"]),
        Reply::Bulk(None)
    );
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"m"]), bulk(b"5"));
}

#[test]
fn zset_scores_reject_out_of_range_floats_but_accept_infinity_literals() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    assert_eq!(c.call(&[b"ZADD", b"z", b"1", b"m"]), integer(1));
    for command in [
        &[b"ZADD".as_slice(), b"z", b"1e400", b"x"] as &[&[u8]],
        &[b"ZINCRBY", b"z", b"1e400", b"m"],
        &[b"ZUNIONSTORE", b"d", b"1", b"z", b"WEIGHTS", b"1e400"],
    ] {
        assert_eq!(
            c.call(command),
            Reply::Error(b"ERR value is not a valid float".to_vec())
        );
    }
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"m"]), bulk(b"1"));
    assert_eq!(c.call(&[b"ZADD", b"z", b"inf", b"a"]), integer(1));
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"a"]), bulk(b"inf"));
    assert_eq!(c.call(&[b"ZADD", b"z", b"-infinity", b"b"]), integer(1));
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"b"]), bulk(b"-inf"));
}

#[test]
fn score_replies_use_redis_number_formatting() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    let cases: &[(&[u8], &[u8])] = &[
        (b"1e300", b"1e+300"),
        (b"1e-300", b"1e-300"),
        (b"1e-7", b"1e-7"),
        (b"-1e-7", b"-1e-7"),
        (b"1e20", b"1e+20"),
        (b"1e19", b"1e+19"),
        (b"1e18", b"1000000000000000000"),
        (b"1.5e16", b"15000000000000000"),
        (b"0.0000123", b"1.23e-5"),
        (b"0.000001", b"0.000001"),
        (b"1e-8", b"1e-8"),
        (b"1.1000000000000001", b"1.1"),
        (b"0.30000000000000004", b"0.30000000000000004"),
        (b"1234567890123456789", b"1234567890123456768"),
        (b"9223372036854775807", b"9223372036854776000"),
        (b"4611686018427387904", b"4611686018427387904"),
        (b"5e-324", b"5e-324"),
        (b"1.7976931348623157e308", b"1.7976931348623157e+308"),
    ];
    for (score, expected) in cases {
        let _ = c.call(&[b"DEL", b"z"]);
        assert_eq!(
            c.call(&[b"ZADD", b"z", score, b"m"]),
            integer(1),
            "{score:?}"
        );
        assert_eq!(
            c.call(&[b"ZSCORE", b"z", b"m"]),
            bulk(expected),
            "{score:?}"
        );
        assert_eq!(
            c.call(&[b"ZRANGE", b"z", b"0", b"-1", b"WITHSCORES"]),
            array(vec![bulk(b"m"), bulk(expected)]),
            "{score:?}"
        );
    }

    let _ = c.call(&[b"DEL", b"z"]);
    assert_eq!(c.call(&[b"ZINCRBY", b"z", b"1e300", b"m"]), bulk(b"1e+300"));
    assert_eq!(
        c.call(&[b"ZADD", b"z", b"INCR", b"-1e300", b"m"]),
        bulk(b"0")
    );
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"m"]), bulk(b"0"));
    assert_eq!(c.call(&[b"ZADD", b"z", b"inf", b"a"]), integer(1));
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"a"]), bulk(b"inf"));
    assert_eq!(c.call(&[b"ZADD", b"z", b"-inf", b"b"]), integer(1));
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"b"]), bulk(b"-inf"));
}

#[test]
fn score_formatting_known_grisu_differences_are_pinned() {
    let server = common::Server::start();
    let mut c = Client::new(&server);
    // Redis's Grisu2 digits can differ from Rust's shortest round-trip digits
    // or keep fixed form where this implementation uses an exponent.
    let cases: &[(&[u8], &[u8])] = &[
        (b"1234567890123456.7", b"1234567890123456.8"),
        (b"1e23", b"1e+23"),
        (b"5e22", b"5e+22"),
        (b"1.0000001e-6", b"1.0000001e-6"),
    ];
    for (score, expected) in cases {
        let _ = c.call(&[b"DEL", b"z"]);
        assert_eq!(c.call(&[b"ZADD", b"z", score, b"m"]), integer(1));
        assert_eq!(c.call(&[b"ZSCORE", b"z", b"m"]), bulk(expected));
    }
    // Negative zero from an increment is printed as zero, as on main.
    let _ = c.call(&[b"DEL", b"z"]);
    assert_eq!(c.call(&[b"ZADD", b"z", b"INCR", b"-0", b"m"]), bulk(b"0"));
    assert_eq!(c.call(&[b"ZSCORE", b"z", b"m"]), bulk(b"0"));
}
