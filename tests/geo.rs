#![forbid(unsafe_code)]
// SPDX-License-Identifier: AGPL-3.0-only
#[path = "common/client.rs"]
#[allow(dead_code)]
mod client;
#[allow(dead_code)]
mod common;

use client::{array, integer, ok, Client, Reply};
use common::Server;

#[test]
fn legacy_radius_readonly_variants_work_on_replicas() {
    let primary = Server::start();
    let replica = Server::start_with(&["--replicaof", "127.0.0.1", &primary.port.to_string()]);
    let mut c = Client::new(&replica);
    for name in [b"GEORADIUS".as_slice(), b"GEORADIUS_RO"] {
        let expected = if name.ends_with(b"_RO") {
            array(vec![])
        } else {
            Reply::Error(b"READONLY You can't write against a read only replica.".to_vec())
        };
        assert_eq!(
            c.call(&[name, b"missing", b"0", b"0", b"1", b"km"]),
            expected
        );
    }
    for name in [b"GEORADIUSBYMEMBER".as_slice(), b"GEORADIUSBYMEMBER_RO"] {
        let expected = if name.ends_with(b"_RO") {
            array(vec![])
        } else {
            Reply::Error(b"READONLY You can't write against a read only replica.".to_vec())
        };
        assert_eq!(
            c.call(&[name, b"missing", b"member", b"1", b"km"]),
            expected
        );
    }
}

#[test]
fn legacy_radius_store_respects_noeviction() {
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut watcher = Client::new(&server);
    assert_eq!(
        c.call(&[b"GEOADD", b"cities", b"13", b"38", b"center"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"CONFIG", b"SET", b"maxmemory", b"1"]), ok());
    assert_eq!(watcher.call(&[b"WATCH", b"out"]), ok());
    assert_eq!(
        c.call(&[
            b"GEORADIUSBYMEMBER",
            b"cities",
            b"center",
            b"1",
            b"km",
            b"STORE",
            b"out"
        ]),
        Reply::Error(b"OOM command not allowed when used memory > 'maxmemory'.".to_vec())
    );
    assert_eq!(c.call(&[b"EXISTS", b"out"]), integer(0));
    assert_eq!(
        c.call(&[b"GEORADIUSBYMEMBER_RO", b"cities", b"center", b"1", b"km"]),
        array(vec![bulk(b"center")])
    );
    assert_eq!(watcher.call(&[b"MULTI"]), ok());
    assert_eq!(watcher.call(&[b"GET", b"out"]), client::queued());
    assert_eq!(watcher.call(&[b"EXEC"]), array(vec![Reply::Bulk(None)]));
}

#[test]
fn legacy_geo_radius_queries_and_errors() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[
            b"GEOADD",
            b"cities",
            b"13.361389",
            b"38.115556",
            b"Palermo",
            b"15.087269",
            b"37.502669",
            b"Catania"
        ]),
        integer(2)
    );
    let expected = array(vec![bulk(b"Palermo"), bulk(b"Catania")]);
    for name in [b"GEORADIUS".as_slice(), b"GEORADIUS_RO"] {
        assert_eq!(
            c.call(&[name, b"cities", b"13", b"38", b"200", b"km", b"ASC"]),
            expected
        );
        assert_eq!(
            c.call(&[
                name, b"cities", b"13", b"38", b"200", b"km", b"DESC", b"COUNT", b"1", b"ANY"
            ]),
            array(vec![bulk(b"Catania")])
        );
        assert_eq!(
            c.call(&[name, b"cities", b"13", b"38", b"bad", b"km"]),
            Reply::Error(b"ERR need numeric radius".to_vec())
        );
        assert_eq!(
            c.call(&[name, b"cities", b"13", b"38", b"-1", b"km"]),
            Reply::Error(b"ERR radius cannot be negative".to_vec())
        );
        assert_eq!(
            c.call(&[name, b"cities", b"13", b"38", b"200", b"bad"]),
            Reply::Error(b"ERR unsupported unit provided. please use M, KM, FT, MI".to_vec())
        );
        assert_eq!(
            c.call(&[name, b"cities", b"13", b"38", b"200", b"km", b"COUNT", b"0"]),
            Reply::Error(b"ERR COUNT must be > 0".to_vec())
        );
    }
    for name in [b"GEORADIUSBYMEMBER".as_slice(), b"GEORADIUSBYMEMBER_RO"] {
        assert_eq!(
            c.call(&[name, b"cities", b"Palermo", b"200", b"km", b"ASC"]),
            expected
        );
        assert_eq!(
            c.call(&[name, b"cities", b"Palermo", b"0", b"m"]),
            array(vec![bulk(b"Palermo")])
        );
        assert_eq!(
            c.call(&[name, b"cities", b"missing", b"200", b"km"]),
            Reply::Error(b"ERR could not decode requested zset member".to_vec())
        );
        assert_eq!(
            c.call(&[name, b"missing", b"missing", b"200", b"km"]),
            array(vec![])
        );
    }
    assert_eq!(
        c.call(&[
            b"GEORADIUS_RO",
            b"cities",
            b"13",
            b"38",
            b"200",
            b"km",
            b"STORE",
            b"out"
        ]),
        Reply::Error(b"ERR syntax error".to_vec())
    );
    assert_eq!(c.call(&[b"GEORADIUS", b"cities", b"13", b"38", b"200", b"km", b"WITHDIST", b"STORE", b"out"]), Reply::Error(b"ERR STORE option in GEORADIUS is not compatible with WITHDIST, WITHHASH and WITHCOORD options".to_vec()));
    assert_eq!(c.call(&[b"SET", b"string", b"value"]), ok());
    assert_eq!(
        c.call(&[b"GEORADIUS", b"string", b"13", b"38", b"200", b"km"]),
        Reply::Error(b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec())
    );
}

#[test]
fn legacy_geo_radius_store_is_durable_and_invalidates_watches() {
    let path = common::temp_path("reru-radius", ".aof");
    {
        let server = Server::start_with(&["--appendonly", path.to_str().unwrap()]);
        let mut c = Client::new(&server);
        let mut watcher = Client::new(&server);
        assert_eq!(
            c.call(&[
                b"GEOADD",
                b"cities",
                b"13.361389",
                b"38.115556",
                b"Pa\0lermo",
                b"15.087269",
                b"37.502669",
                b"Catania"
            ]),
            integer(2)
        );
        assert_eq!(c.call(&[b"SET", b"out", b"old", b"EX", b"60"]), ok());
        assert_eq!(watcher.call(&[b"WATCH", b"out"]), ok());
        assert_eq!(
            c.call(&[
                b"GEORADIUSBYMEMBER",
                b"cities",
                b"Pa\0lermo",
                b"200",
                b"km",
                b"ASC",
                b"STOREDIST",
                b"out"
            ]),
            integer(2)
        );
        assert_eq!(c.call(&[b"TTL", b"out"]), integer(-1));
        assert_eq!(watcher.call(&[b"MULTI"]), ok());
        assert_eq!(watcher.call(&[b"EXEC"]), Reply::Array(None));
        assert_eq!(
            c.call(&[b"ZSCORE", b"out", b"Catania"]),
            bulk(b"166.27415156960032")
        );
        assert_eq!(
            c.call(&[
                b"GEORADIUSBYMEMBER",
                b"cities",
                b"Pa\0lermo",
                b"200",
                b"km",
                b"STORE",
                b"cities"
            ]),
            integer(2)
        );
        assert_eq!(
            c.call(&[
                b"GEORADIUS",
                b"missing",
                b"0",
                b"0",
                b"1",
                b"km",
                b"STORE",
                b"out"
            ]),
            integer(0)
        );
        assert_eq!(c.call(&[b"EXISTS", b"out"]), integer(0));
        assert_eq!(c.call(&[b"MULTI"]), ok());
        assert_eq!(
            c.call(&[
                b"GEORADIUSBYMEMBER",
                b"cities",
                b"Pa\0lermo",
                b"200",
                b"km",
                b"STORE",
                b"saved\0key"
            ]),
            client::queued()
        );
        assert_eq!(c.call(&[b"EXEC"]), array(vec![integer(2)]));
    }
    {
        let server = Server::start_with(&["--appendonly", path.to_str().unwrap()]);
        let mut c = Client::new(&server);
        assert_eq!(
            c.call(&[b"ZRANGE", b"saved\0key", b"0", b"-1"]),
            array(vec![bulk(b"Pa\0lermo"), bulk(b"Catania")])
        );
        assert_eq!(c.call(&[b"EXISTS", b"out"]), integer(0));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn legacy_geo_radius_matches_redis_reference() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut reference = Client::on_port(port.parse().unwrap());
    let setup: &[&[u8]] = &[
        b"GEOADD",
        b"radius-reference",
        b"13.361389",
        b"38.115556",
        b"Palermo",
        b"15.087269",
        b"37.502669",
        b"Catania",
    ];
    reference.call(&[b"DEL", b"radius-reference"]);
    assert_eq!(c.call(setup), reference.call(setup));
    for name in [
        b"GEORADIUS".as_slice(),
        b"GEORADIUS_RO",
        b"GEORADIUSBYMEMBER",
        b"GEORADIUSBYMEMBER_RO",
    ] {
        let member = name.starts_with(b"GEORADIUSBYMEMBER");
        let base: Vec<&[u8]> = if member {
            vec![name, b"radius-reference", b"Palermo", b"200", b"km"]
        } else {
            vec![name, b"radius-reference", b"13", b"38", b"200", b"km"]
        };
        for options in [
            vec![b"ASC".as_slice()],
            vec![b"DESC".as_slice(), b"COUNT", b"1"],
            vec![b"ASC".as_slice(), b"COUNT", b"2", b"ANY"],
            vec![b"ASC".as_slice(), b"WITHDIST", b"WITHHASH", b"WITHCOORD"],
            vec![b"WITHDIST".as_slice(), b"WITHDIST", b"DESC", b"ASC"],
            vec![b"COUNT".as_slice(), b"0"],
            vec![b"COUNT".as_slice(), b"x"],
            vec![b"STORE".as_slice(), b"radius-store"],
            vec![b"STOREDIST".as_slice(), b"radius-store", b"WITHHASH"],
            vec![b"STORE".as_slice()],
            vec![b"ANY".as_slice()],
            vec![b"ANY".as_slice(), b"COUNT", b"2", b"ASC"],
            vec![b"COUNT".as_slice(), b"2", b"ASC", b"ANY"],
            vec![b"COUNT".as_slice(), b"1", b"COUNT", b"2"],
            vec![
                b"STORE".as_slice(),
                b"radius-store",
                b"STOREDIST",
                b"radius-store",
            ],
        ] {
            let mut args = base.clone();
            args.extend(options);
            assert_eq!(c.call(&args), reference.call(&args), "{args:?}");
        }
        for radius in [b"0".as_slice(), b"-1", b"nan", b"inf", b"bad"] {
            let mut args = base.clone();
            let radius_at = args.len() - 2;
            args[radius_at] = radius;
            args.push(b"ASC");
            assert_eq!(c.call(&args), reference.call(&args), "{args:?}");
        }
        assert_eq!(c.call(&base[..2]), reference.call(&base[..2]));
    }
    reference.call(&[b"DEL", b"radius-reference", b"radius-store"]);
}

fn bulk(value: &[u8]) -> Reply {
    Reply::Bulk(Some(value.to_vec()))
}

#[test]
fn geo_hash_and_position_accept_a_key_without_members() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"GEOADD", b"cities", b"13", b"38", b"Palermo"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"SET", b"wrong", b"value"]), ok());

    for (name, arity_error) in [
        (
            b"GEOHASH".as_slice(),
            b"ERR wrong number of arguments for 'geohash' command".as_slice(),
        ),
        (
            b"GEOPOS".as_slice(),
            b"ERR wrong number of arguments for 'geopos' command".as_slice(),
        ),
    ] {
        assert_eq!(c.call(&[name, b"missing"]), array(vec![]));
        assert_eq!(c.call(&[name, b"cities"]), array(vec![]));
        assert_eq!(
            c.call(&[name, b"wrong"]),
            Reply::Error(
                b"WRONGTYPE Operation against a key holding the wrong kind of value".to_vec()
            )
        );
        assert_eq!(c.call(&[name]), Reply::Error(arity_error.to_vec()));
    }
}

#[test]
fn geo_empty_members_match_redis_reference() {
    let Ok(port) = std::env::var("RERU_REDIS_REFERENCE_PORT") else {
        return;
    };
    let server = Server::start();
    let mut c = Client::new(&server);
    let mut reference = Client::on_port(port.parse().unwrap());
    let prefix = format!("reru-geo-empty-{}", std::process::id());
    let cities = format!("{prefix}-cities");
    let wrong = format!("{prefix}-wrong");
    let missing = format!("{prefix}-missing");
    let setup: &[&[u8]] = &[b"GEOADD", cities.as_bytes(), b"13", b"38", b"Palermo"];
    assert_eq!(c.call(setup), reference.call(setup));
    let set: &[&[u8]] = &[b"SET", wrong.as_bytes(), b"value"];
    assert_eq!(c.call(set), reference.call(set));
    for name in [b"GEOHASH".as_slice(), b"GEOPOS".as_slice()] {
        assert_eq!(c.call(&[name]), reference.call(&[name]));
        for key in [missing.as_bytes(), cities.as_bytes(), wrong.as_bytes()] {
            assert_eq!(c.call(&[name, key]), reference.call(&[name, key]));
        }
    }
    reference.call(&[b"DEL", cities.as_bytes(), wrong.as_bytes()]);
}

#[test]
fn geo_scores_positions_hashes_and_distances_match_redis_examples() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[
            b"GEOADD",
            b"cities",
            b"13.361389",
            b"38.115556",
            b"Palermo",
            b"15.087269",
            b"37.502669",
            b"Catania"
        ]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"TYPE", b"cities"]),
        Reply::Simple(b"zset".to_vec())
    );
    assert_eq!(
        c.call(&[b"ZSCORE", b"cities", b"Palermo"]),
        bulk(b"3479099956230698")
    );
    assert_eq!(
        c.call(&[b"GEOPOS", b"cities", b"Palermo", b"Catania", b"missing"]),
        array(vec![
            array(vec![bulk(b"13.361389338970184"), bulk(b"38.1155563954963")]),
            array(vec![
                bulk(b"15.087267458438873"),
                bulk(b"37.50266842333162")
            ]),
            Reply::Bulk(None),
        ])
    );
    assert_eq!(
        c.call(&[b"GEOHASH", b"cities", b"Palermo", b"Catania", b"missing"]),
        array(vec![
            bulk(b"sqc8b49rny0"),
            bulk(b"sqdtr74hyu0"),
            Reply::Bulk(None)
        ])
    );
    assert_eq!(
        c.call(&[b"GEODIST", b"cities", b"Palermo", b"Catania"]),
        bulk(b"166274.1516")
    );
    assert_eq!(
        c.call(&[b"GEODIST", b"cities", b"Palermo", b"Catania", b"km"]),
        bulk(b"166.2742")
    );
    assert_eq!(
        c.call(&[b"GEODIST", b"cities", b"Palermo", b"missing"]),
        Reply::Bulk(None)
    );
}

#[test]
fn geo_add_conditions_expiry_and_invalid_coordinates() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[b"GEOADD", b"cities", b"XX", b"0", b"0", b"none"]),
        integer(0)
    );
    assert_eq!(
        c.call(&[b"TYPE", b"cities"]),
        Reply::Simple(b"none".to_vec())
    );
    assert_eq!(
        c.call(&[b"GEOADD", b"cities", b"0", b"0", b"origin"]),
        integer(1)
    );
    assert_eq!(c.call(&[b"PEXPIRE", b"cities", b"60000"]), integer(1));
    assert_eq!(
        c.call(&[b"GEOADD", b"cities", b"NX", b"1", b"1", b"origin"]),
        integer(0)
    );
    assert_eq!(
        c.call(&[b"GEOADD", b"cities", b"XX", b"CH", b"1", b"1", b"origin"]),
        integer(1)
    );
    assert!(matches!(c.call(&[b"PTTL", b"cities"]), Reply::Integer(ttl) if ttl > 0));
    assert!(matches!(
        c.call(&[b"GEOADD", b"cities", b"0", b"91", b"bad"]),
        Reply::Error(_)
    ));
    assert_eq!(c.call(&[b"ZCARD", b"cities"]), integer(1));
    assert_eq!(c.call(&[b"SET", b"wrong", b"x"]), ok());
    assert!(matches!(
        c.call(&[b"GEOPOS", b"wrong", b"point"]),
        Reply::Error(_)
    ));
    assert_eq!(
        c.call(&[b"GEOHASH", b"missing", b"point"]),
        array(vec![Reply::Bulk(None)])
    );
}

#[test]
fn geo_search_returns_sorted_nearby_members_and_stores_results() {
    let server = Server::start();
    let mut c = Client::new(&server);
    assert_eq!(
        c.call(&[
            b"GEOADD",
            b"cities",
            b"13.361389",
            b"38.115556",
            b"Palermo",
            b"15.087269",
            b"37.502669",
            b"Catania"
        ]),
        integer(2)
    );
    assert_eq!(
        c.call(&[
            b"GEOSEARCH",
            b"cities",
            b"FROMMEMBER",
            b"Palermo",
            b"BYRADIUS",
            b"200",
            b"km",
            b"ASC"
        ]),
        array(vec![bulk(b"Palermo"), bulk(b"Catania")])
    );
    assert_eq!(
        c.call(&[
            b"GEOSEARCH",
            b"cities",
            b"FROMLONLAT",
            b"13",
            b"38",
            b"BYBOX",
            b"500",
            b"500",
            b"km",
            b"ASC",
            b"COUNT",
            b"1"
        ]),
        array(vec![bulk(b"Palermo")])
    );
    assert_eq!(
        c.call(&[
            b"GEOSEARCH",
            b"cities",
            b"FROMMEMBER",
            b"Palermo",
            b"BYRADIUS",
            b"200",
            b"km",
            b"ASC",
            b"WITHDIST",
            b"WITHHASH",
            b"WITHCOORD"
        ]),
        array(vec![
            array(vec![
                bulk(b"Palermo"),
                bulk(b"0.0000"),
                integer(3479099956230698),
                array(vec![bulk(b"13.361389338970184"), bulk(b"38.1155563954963")])
            ]),
            array(vec![
                bulk(b"Catania"),
                bulk(b"166.2742"),
                integer(3479447370796909),
                array(vec![
                    bulk(b"15.087267458438873"),
                    bulk(b"37.50266842333162")
                ])
            ]),
        ])
    );
    assert_eq!(
        c.call(&[
            b"GEOSEARCHSTORE",
            b"near",
            b"cities",
            b"FROMMEMBER",
            b"Palermo",
            b"BYRADIUS",
            b"200",
            b"km",
            b"ASC",
            b"STOREDIST"
        ]),
        integer(2)
    );
    assert_eq!(
        c.call(&[b"ZSCORE", b"near", b"Catania"]),
        bulk(b"166.27415156960032")
    );
    // Fractional STOREDIST scores remain readable by GEO commands.
    assert_eq!(
        c.call(&[b"GEODIST", b"near", b"Palermo", b"Catania"]),
        bulk(b"0.8750")
    );
    assert_eq!(
        c.call(&[
            b"GEOSEARCH",
            b"near",
            b"FROMMEMBER",
            b"Palermo",
            b"BYRADIUS",
            b"200",
            b"km",
            b"ASC"
        ]),
        array(vec![bulk(b"Palermo"), bulk(b"Catania")])
    );
    assert_eq!(
        c.call(&[b"GEOPOS", b"near", b"Catania"]),
        array(vec![array(vec![
            bulk(b"-179.9999275803566"),
            bulk(b"-85.0511224431971"),
        ])])
    );
    assert_eq!(c.call(&[b"PEXPIRE", b"near", b"60000"]), integer(1));
    assert_eq!(
        c.call(&[
            b"GEOSEARCHSTORE",
            b"near",
            b"cities",
            b"FROMMEMBER",
            b"Palermo",
            b"BYRADIUS",
            b"1",
            b"m"
        ]),
        integer(1)
    );
    assert_eq!(c.call(&[b"TTL", b"near"]), integer(-1));
    assert_eq!(c.call(&[b"ZCARD", b"near"]), integer(1));
}
